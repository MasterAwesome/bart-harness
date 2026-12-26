use std::path::{Path, PathBuf};
use std::sync::Arc;

use reqwest::Client;
use tokio::{sync::OnceCell, task::spawn_blocking};

use crate::{
    agent::{Opener, Session, SessionPlan, SessionSource, Settings},
    auth,
    choice::{self, Choice},
    confinement::{Confinement, Roots},
    preferences::Current,
    provider::{self, Auth, Provider},
    record::{self, Sessions},
};

#[derive(Clone)]
pub struct Services {
    store: Arc<auth::Store>,
    clients: Arc<Clients>,
    executable: Arc<Path>,
    pub(crate) providers: Arc<provider::Resources>,
    pub(crate) sink: crate::diagnostics::Sink,
    pub(crate) refreshes: tokio::sync::watch::Sender<()>,
}

#[derive(Default)]
struct Clients {
    standard: OnceCell<Client>,
    oauth: OnceCell<Client>,
}

async fn http_client(
    cell: &OnceCell<Client>,
    build: fn() -> Result<Client, String>,
) -> Result<&Client, String> {
    cell.get_or_try_init(|| async {
        spawn_blocking(build)
            .await
            .map_err(|error| format!("cannot start HTTP setup: {error}"))?
    })
    .await
}

impl Services {
    #[must_use]
    pub fn config_dir(&self) -> &Path {
        self.store.config_dir()
    }

    #[must_use]
    pub fn store(&self) -> &auth::Store {
        &self.store
    }

    pub async fn drain(&self) {
        self.refreshes.closed().await;
    }

    pub async fn client(&self) -> Result<&Client, String> {
        http_client(&self.clients.standard, crate::http_client::new).await
    }

    pub async fn available_providers(&self) -> Result<Vec<Provider>, String> {
        let config = self.config_dir().to_owned();
        let mut providers = spawn_blocking(move || provider::all(&config))
            .await
            .map_err(|error| error.to_string())??;
        if !provider::claude_code_available(self).await {
            providers.retain(|provider| provider.auth() != Auth::External);
        }
        Ok(providers)
    }

    pub async fn providers(&self) -> Result<Vec<Entry>, String> {
        let store = self.store.clone();
        let stored = spawn_blocking(move || store.load())
            .await
            .map_err(|error| error.to_string())?
            .map_err(|error| error.to_string())?;
        Ok(self
            .available_providers()
            .await?
            .into_iter()
            .map(|provider| {
                let ready = matches!(provider.auth(), Auth::None | Auth::External)
                    || stored.providers.contains_key(provider.name());
                Entry { provider, ready }
            })
            .collect())
    }

    pub async fn models(
        &self,
        provider: &Provider,
    ) -> Result<Vec<provider::Model>, provider::Error> {
        let client = self.client().await.map_err(provider::Error::Setup)?;
        provider::models(client, self, provider).await
    }

    pub async fn model(
        &self,
        provider: &Provider,
        id: &str,
    ) -> Result<Option<provider::Model>, provider::Error> {
        let client = self.client().await.map_err(provider::Error::Setup)?;
        provider::model(client, self, provider, id).await
    }

    pub(crate) async fn oauth_client(&self) -> Result<&Client, String> {
        http_client(&self.clients.oauth, crate::http_client::oauth).await
    }

    #[cfg(test)]
    pub(crate) fn new(path: PathBuf) -> Self {
        Self::at_path(path, crate::tool::test_support::executable())
    }

    pub async fn finish_login(&self, login: auth::chatgpt::BrowserLogin) -> Result<(), String> {
        let client = self.client().await?;
        auth::launch_browser(self, login.url().as_str());
        let tokens = login
            .finish(client)
            .await
            .map_err(|error| error.to_string())?;
        provider::save_chatgpt(self, tokens).await
    }

    pub fn executable(&self) -> &Path {
        &self.executable
    }

    #[must_use]
    pub fn in_config(config: &Path, executable: PathBuf) -> Self {
        Self::at_path(config.join("auth.json"), executable)
    }

    #[must_use]
    pub fn with_diagnostic_sink(
        mut self,
        sink: impl Fn(std::fmt::Arguments<'_>) + Send + Sync + 'static,
    ) -> Self {
        self.sink = crate::diagnostics::Sink::new(sink);
        self
    }

    fn at_path(path: PathBuf, executable: PathBuf) -> Self {
        Self {
            store: Arc::new(auth::Store::new(path)),
            clients: Arc::default(),
            executable: executable.into(),
            providers: Arc::default(),
            sink: crate::diagnostics::Sink::default(),
            refreshes: tokio::sync::watch::Sender::new(()),
        }
    }
}

pub struct Runtime {
    sessions: Sessions,
    cwd: PathBuf,
    services: Services,
    state: PathBuf,
    drivers: crate::session::Drivers,
}

#[derive(Debug, Default, PartialEq, Eq)]
pub enum Resume {
    #[default]
    No,
    Latest,
    Session(String),
}

#[derive(Debug, PartialEq, Eq, thiserror::Error)]
pub enum StartError {
    #[error("{0}")]
    Busy(String),
    #[error("the session is open in another Bart process")]
    Locked { id: String },
    #[error("no session named {id:?}")]
    NotFound { id: String },
    #[error("{0}")]
    Configuration(String),
    #[error("a provider and model are required")]
    NoSelection,
    #[error("session {id} belongs to {cwd}")]
    DifferentDirectory { cwd: PathBuf, id: String },
    #[error("{0}")]
    Failed(String),
}

impl StartError {
    pub(crate) fn storage(id: &str, error: &std::io::Error) -> Self {
        match error.kind() {
            std::io::ErrorKind::WouldBlock => Self::Locked { id: id.to_owned() },
            std::io::ErrorKind::NotFound => Self::NotFound { id: id.to_owned() },
            _ => Self::Failed(error.to_string()),
        }
    }
}

impl From<String> for StartError {
    fn from(reason: String) -> Self {
        Self::Failed(reason)
    }
}

#[derive(Default)]
pub struct Selection {
    pub provider: Option<String>,
    pub model: Option<String>,
    pub reasoning_effort: Option<String>,
}

pub struct Launch {
    pub settings: Settings,
    pub source: SessionSource,
}

pub struct Entry {
    pub provider: Provider,
    pub ready: bool,
}

pub(crate) fn roots(services: &Services, sessions: &Sessions) -> Roots {
    let path = sessions.root();
    Roots {
        config: services.config_dir().to_owned(),
        state: path.parent().unwrap_or(path).to_owned(),
        permanent: sessions.permanent(),
    }
}

impl Runtime {
    #[must_use]
    pub fn new(cwd: PathBuf, config: PathBuf, state: PathBuf, executable: PathBuf) -> Self {
        Self::from_services(cwd, state, Services::in_config(&config, executable))
    }

    #[must_use]
    pub fn from_services(cwd: PathBuf, state: PathBuf, services: Services) -> Self {
        Self {
            sessions: Sessions::new(&state.join("sessions"), &cwd),
            services,
            cwd,
            state,
            drivers: crate::session::Drivers::default(),
        }
    }

    #[must_use]
    pub fn with_temporary_state(mut self, root: Option<&Path>) -> Self {
        if let Some(root) = root {
            let permanent = self.sessions.permanent().unwrap_or(self.state);
            self.sessions =
                Sessions::new(&root.join("sessions"), &self.cwd).with_permanent(permanent);
            self.state = root.to_owned();
        }
        self
    }

    pub fn check(&self, confinement: Confinement) -> Result<(), String> {
        roots(&self.services, &self.sessions).check(&self.cwd, confinement)
    }

    #[must_use]
    pub fn is_temporary(&self) -> bool {
        self.sessions.permanent().is_some()
    }

    pub fn cwd(&self) -> &Path {
        &self.cwd
    }

    #[must_use]
    pub fn services(&self) -> &Services {
        &self.services
    }

    pub fn state(&self) -> &Path {
        &self.state
    }

    pub fn sessions(&self) -> &Sessions {
        &self.sessions
    }

    pub async fn resume(&self, id: String) -> Result<Launch, StartError> {
        self.drivers.settle(Some(&id)).await;
        let sessions = self.sessions.clone();
        let config = self.services.config_dir().to_owned();
        let cwd = self.cwd.clone();
        spawn_blocking(move || {
            let record = resume_session(&sessions, &cwd, &id)?;
            let settings = Choice::from(&record.previous)
                .settings(&config)
                .map_err(StartError::Configuration)?;
            Ok(Launch {
                settings,
                source: SessionSource::Resume(Box::new(record)),
            })
        })
        .await
        .map_err(|error| error.to_string())?
    }

    pub async fn select(
        &self,
        resume: Resume,
        selection: Selection,
        carried: Option<Choice>,
    ) -> Result<Option<Launch>, StartError> {
        match &resume {
            Resume::Session(id) => self.drivers.settle(Some(id)).await,
            Resume::Latest => self.drivers.settle(None).await,
            Resume::No => {}
        }
        let sessions = self.sessions.clone();
        let config = self.services.config_dir().to_owned();
        let state = sessions.permanent().unwrap_or_else(|| self.state.clone());
        let cwd = self.cwd.clone();
        spawn_blocking(move || {
            let last = choice::load(&state)
                .map_err(|error| format!("cannot load last choice: {error}"))?;
            let record = resume_here(&sessions, &cwd, resume)?.map(Box::new);
            let explicit = selection.provider.is_some() || carried.is_some();
            let previous = carried
                .or_else(|| record.as_ref().map(|r| Choice::from(&r.previous)))
                .or(last);
            let Some(choice) = selection.resolve(previous) else {
                return Ok(None);
            };
            let settings = match choice.settings(&config) {
                Ok(settings) => settings,
                Err(error) if explicit => return Err(StartError::Configuration(error)),
                Err(_) => return Ok(None),
            };
            Ok(Some(Launch {
                settings,
                source: record.map_or(SessionSource::New, SessionSource::Resume),
            }))
        })
        .await
        .map_err(|error| error.to_string())?
    }

    pub async fn prepare(
        &self,
        settings: Settings,
        preferences: Arc<Current>,
    ) -> Result<SessionPlan, StartError> {
        let confinement = preferences
            .effective
            .permissions
            .confinement()
            .map_err(StartError::Configuration)?;
        if confinement.jailed() {
            let roots = roots(&self.services, &self.sessions);
            let cwd = self.cwd.clone();
            spawn_blocking(move || roots.check(&cwd, confinement))
                .await
                .map_err(|error| error.to_string())?
                .map_err(StartError::Configuration)?;
        }
        self.plan(settings, preferences).await
    }

    async fn plan(
        &self,
        settings: Settings,
        preferences: Arc<Current>,
    ) -> Result<SessionPlan, StartError> {
        let opener = Opener {
            drivers: self.drivers.clone(),
            client: self.services.client().await?.clone(),
            services: self.services.clone(),
            sessions: self.sessions.clone(),
            cwd: self.cwd.clone(),
        };
        let tier = preferences.effective.service_tier.as_deref();
        opener
            .plan(settings, preferences.clone().into(), tier)
            .await
            .map_err(StartError::Configuration)
    }

    pub async fn open(
        &self,
        settings: Settings,
        preferences: impl Into<Arc<Current>>,
        source: SessionSource,
    ) -> Result<Session, StartError> {
        self.prepare(settings, preferences.into())
            .await?
            .open(source)
            .await
    }

    pub async fn start(&self, resume: Resume, selection: Selection) -> Result<Session, StartError> {
        let services = self.services.clone();
        let sessions = self.sessions.clone();
        let cwd = self.cwd.clone();
        let preferences = spawn_blocking(move || {
            let preferences = Current::load(services.config_dir())
                .map_err(|error| format!("cannot read settings: {error}"))?;
            roots(&services, &sessions)
                .check(&cwd, preferences.effective.permissions.confinement()?)?;
            Ok::<_, String>(preferences)
        })
        .await
        .map_err(|e| e.to_string())?
        .map_err(StartError::Configuration)?;
        let launch = self
            .select(resume, selection, None)
            .await?
            .ok_or(StartError::NoSelection)?;
        self.plan(launch.settings, preferences.into())
            .await?
            .open(launch.source)
            .await
    }
}

impl Selection {
    fn resolve(self, previous: Option<Choice>) -> Option<Choice> {
        let Some(mut choice) = previous else {
            return Some(Choice {
                provider: self.provider?,
                model: self.model?,
                effort: self.reasoning_effort,
            });
        };
        let changed = self
            .provider
            .as_ref()
            .is_some_and(|p| *p != choice.provider)
            || self.model.as_ref().is_some_and(|m| *m != choice.model);
        if changed && choice.effort.as_deref() == Some(provider::PERSISTENT) {
            choice.effort = None;
        }
        Some(Choice {
            provider: self.provider.unwrap_or(choice.provider),
            model: self.model.unwrap_or(choice.model),
            effort: self.reasoning_effort.or(choice.effort),
        })
    }
}

fn resume_here(
    sessions: &Sessions,
    current: &Path,
    resume: Resume,
) -> Result<Option<record::Resumed>, StartError> {
    match resume {
        Resume::No => Ok(None),
        Resume::Latest => {
            let id = sessions
                .latest()
                .map_err(|error| format!("cannot list sessions: {error}"))?
                .ok_or_else(|| {
                    StartError::Failed("no earlier session ran in this directory".into())
                })?;
            resume_session(sessions, current, &id).map(Some)
        }
        Resume::Session(id) => resume_session(sessions, current, &id).map(Some),
    }
}

fn resume_session(
    sessions: &Sessions,
    current: &Path,
    id: &str,
) -> Result<record::Resumed, StartError> {
    let located = sessions
        .locate(id)
        .map_err(|error| StartError::storage(id, &error))?;
    if located.dir(id) != sessions.dir(id) {
        let cwd = located
            .directory(id)
            .map_err(|error| StartError::storage(id, &error))?;
        check_directory(id, &cwd, current)?;
    }
    let resumed = located
        .resume(id)
        .map_err(|error| StartError::storage(id, &error))?;
    check_directory(&resumed.id, &resumed.previous.cwd, current)?;
    Ok(resumed)
}

pub(crate) fn check_directory(id: &str, cwd: &Path, current: &Path) -> Result<(), StartError> {
    if cwd == current {
        Ok(())
    } else {
        Err(StartError::DifferentDirectory {
            cwd: cwd.to_owned(),
            id: id.to_owned(),
        })
    }
}
