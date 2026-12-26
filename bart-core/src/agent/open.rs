use std::path::PathBuf;

use reqwest::Client;

use super::{Session, Settings, journal::Restored};
use crate::{
    mcp,
    preferences::State,
    record::{ForkGuard, Resumed, Sessions},
    runtime::{Services, StartError, check_directory},
    tool::{self, Context},
};

#[derive(Clone)]
pub(crate) struct Opener {
    pub sessions: Sessions,
    pub cwd: PathBuf,
    pub client: Client,
    pub(crate) services: Services,
    pub(crate) drivers: crate::session::Drivers,
}

pub struct SessionPlan {
    opener: Opener,
    settings: Settings,
    preferences: State,
    catalog: super::routing::Catalog,
}

pub enum SessionSource {
    New,
    Resume(Box<Resumed>),
    Fork(String),
}

struct LiveFork {
    source: ForkGuard,
    _workers: Option<tokio::sync::OwnedRwLockWriteGuard<()>>,
}

impl Session {
    pub async fn fork(&mut self, mut plan: SessionPlan) -> Result<Session, StartError> {
        self.journal.settle_recording().await;
        if let Some(reason) = self.journal.recording_warning() {
            return Err(StartError::Failed(format!("cannot fork: {reason}")));
        }
        let recorder = self.journal.recorder().ok_or_else(|| {
            StartError::Failed("cannot fork without an open session record".into())
        })?;
        let id = self.id();
        let source = recorder.fork_guard().await;
        if self.context.cwd != plan.opener.cwd || !source.locate_in(&mut plan.opener.sessions) {
            return Err(StartError::Configuration(
                "cannot fork a session from a different project".into(),
            ));
        }
        let workers = self
            .context
            .agents()
            .map(|agents| agents.guard_fork())
            .transpose()
            .map_err(StartError::Busy)?;
        if self.context.jobs.any() {
            return Err(StartError::Busy(
                "wait for background jobs to finish before forking".into(),
            ));
        }
        plan.open_in(
            SessionSource::Fork(id.to_owned()),
            None,
            Some(LiveFork {
                source,
                _workers: workers,
            }),
        )
        .await
    }
}

impl Opener {
    pub(crate) async fn plan(
        self,
        settings: Settings,
        preferences: State,
        requested_tier: Option<&str>,
    ) -> Result<SessionPlan, String> {
        let catalog = super::routing::Catalog::prepare(
            &self.client,
            &self.services,
            &settings,
            requested_tier,
        )
        .await?;
        Ok(SessionPlan {
            opener: self,
            settings,
            preferences,
            catalog,
        })
    }
}

impl SessionPlan {
    fn construct(
        self,
        source: SessionSource,
        nested: Option<PathBuf>,
        active: Option<&LiveFork>,
    ) -> Result<(Session, Restored), StartError> {
        let Self {
            opener,
            settings,
            preferences,
            catalog,
        } = self;
        let root = nested.is_none().then(|| opener.clone());
        let Opener {
            sessions,
            cwd,
            client,
            services,
            drivers,
        } = opener;
        let confinement = preferences
            .snapshot()
            .effective
            .permissions
            .confinement()
            .map_err(StartError::Configuration)?;
        let config = mcp::Config::load(&mcp::path(services.config_dir()))
            .map_err(StartError::Configuration)?;
        let fork = matches!(source, SessionSource::Fork(_));
        let fresh = matches!(source, SessionSource::New);
        let restore = |resumed: Resumed| {
            let previous = Restored {
                conversation: resumed.conversation,
                name: resumed.name,
                prompt: resumed.prompt,
            };
            (resumed.id, resumed.record, previous)
        };
        let (id, record, restored) = match source {
            SessionSource::New => {
                let (id, record) = sessions
                    .create(&settings.meta(&cwd), &super::prompt::project(&cwd))
                    .map_err(|error| format!("cannot create a session record: {error}"))?;
                (id, record, Restored::default())
            }
            SessionSource::Resume(record) => restore(*record),
            SessionSource::Fork(id) => restore(
                sessions
                    .fork(&id, active.map(|fork| &fork.source))
                    .map_err(|error| match StartError::storage(&id, &error) {
                        StartError::Failed(reason) => {
                            StartError::Failed(format!("cannot fork: {reason}"))
                        }
                        error => error,
                    })?,
            ),
        };
        let dir = nested.unwrap_or_else(|| sessions.dir(&id));
        let place = tool::Place {
            roots: Some(std::sync::Arc::new(crate::runtime::roots(
                &services, &sessions,
            ))),
            cwd,
            executable: services.executable().to_owned(),
            spill_dir: dir.join("output"),
            confinement,
        };
        let cleanup_dir = |record: crate::record::Recorder, error: String| -> String {
            drop(record);
            if fork && let Err(cleanup) = sessions.delete(&id) {
                return format!("{error}; cannot clean up fork: {cleanup}");
            }
            if fresh && let Err(cleanup) = sessions.delete_if_empty(&id) {
                return format!("{error}; cannot clean up session {id}: {cleanup}");
            }
            error
        };
        let setup = Context::open_at(
            place,
            tool::OUTPUT_BUDGET_BYTES,
            Some(record.weak_writer()),
            |place| mcp::Registry::start(&config, place.clone(), &client, &services),
        );
        let mut context = match setup {
            Ok(context) => context,
            Err(error) => {
                return Err(
                    cleanup_dir(record, format!("cannot open saved outputs: {error}")).into(),
                );
            }
        };
        if let Some(opener) = root {
            match super::supervisor::AgentSupervisor::open(
                opener,
                &dir,
                settings.clone(),
                preferences.clone(),
                context.jobs.clone(),
                &restored.conversation,
            ) {
                Ok(supervisor) => context.supervisor = Some(supervisor),
                Err(error) => return Err(cleanup_dir(record, error).into()),
            }
        } else {
            context.set_turn_mode(tool::TurnMode::Subagent);
        }
        let routing = super::Routing::new(
            client,
            services,
            settings,
            preferences,
            context.cwd.clone(),
            catalog,
        );
        let session = Session::new(routing, context, id, Some(record), Some(drivers));
        Ok((session, restored))
    }

    pub async fn open(self, source: SessionSource) -> Result<Session, StartError> {
        self.open_in(source, None, None).await
    }

    pub(super) async fn worker(
        opener: Opener,
        settings: Settings,
        preferences: State,
        dir: PathBuf,
        cancel: &tokio_util::sync::CancellationToken,
    ) -> Result<Session, String> {
        if cancel.is_cancelled() {
            return Err("cancelled".into());
        }
        let sessions = opener.sessions.clone();
        let path = dir.clone();
        let record = tokio::task::spawn_blocking(move || sessions.open_nested(&path).map(Box::new))
            .await
            .map_err(|e| e.to_string())?
            .map_err(|e| format!("cannot resume subagent: {e}"))?;
        if cancel.is_cancelled() {
            drop(record);
            return Err("cancelled".into());
        }
        let plan = tokio::select! {
            biased;
            () = cancel.cancelled() => {
                drop(record);
                return Err("cancelled".into());
            }
            plan = opener.plan(settings, preferences, None) => plan?,
        };
        let mut session = plan
            .open_in(SessionSource::Resume(record), Some(dir), None)
            .await
            .map_err(|error| error.to_string())?;
        if cancel.is_cancelled() {
            let _ = session.finish_runtime().await;
            return Err("cancelled".into());
        }
        Ok(session)
    }

    async fn open_in(
        mut self,
        source: SessionSource,
        nested: Option<PathBuf>,
        fork: Option<LiveFork>,
    ) -> Result<Session, StartError> {
        if let SessionSource::Resume(resumed) = &source
            && nested.is_none()
        {
            check_directory(&resumed.id, &resumed.previous.cwd, &self.opener.cwd)?;
            let writer = resumed.record.fork_guard().await;
            if !writer.locate_in(&mut self.opener.sessions) {
                return Err(StartError::Configuration(
                    "cannot resume a session from a different project".into(),
                ));
            }
        }
        let meta =
            (!matches!(source, SessionSource::New)).then(|| self.settings.meta(&self.opener.cwd));
        let (mut session, restored) =
            tokio::task::spawn_blocking(move || self.construct(source, nested, fork.as_ref()))
                .await
                .map_err(|error| format!("session opening worker failed: {error}"))??;
        session.resume(meta.as_ref(), restored).await;
        Ok(session)
    }
}
