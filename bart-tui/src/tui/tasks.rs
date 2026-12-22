use super::{
    app::{CatalogUse, Delivery, Preparation, PreparedInput},
    clipboard,
    composer::Draft,
    picker::{self, Scope},
};
use crate::{
    agent::{Input, Session, SessionSource, Settings},
    auth::Store,
    history::InlineMedia,
    mcp,
    preferences::Current,
    provider::{self, Auth, Provider},
    record::Sessions,
    tui::text::Clean,
};
use reqwest::Client;
use std::{collections::HashMap, path::PathBuf, sync::Arc};
use tokio::sync::{Mutex, OnceCell, oneshot, watch};
use tokio::task::{AbortHandle, JoinSet};

async fn blocking<T: Send + 'static, E: std::fmt::Display>(
    work: impl FnOnce() -> Result<T, E> + Send + 'static,
) -> Result<T, String> {
    tokio::task::spawn_blocking(move || work().map_err(|error| error.to_string()))
        .await
        .map_err(|error| error.to_string())?
}

pub(crate) struct Shared {
    pub(super) sessions: Sessions,
    pub(super) cwd: PathBuf,
    pub(super) executable: PathBuf,
    pub(super) store: Store,
    client: OnceCell<Client>,
    pub(super) state: PathBuf,
    pub(super) directory: Clean,
}

impl Shared {
    pub(crate) fn new(
        sessions: Sessions,
        cwd: PathBuf,
        executable: PathBuf,
        store: Store,
        state: PathBuf,
    ) -> Arc<Self> {
        let directory = cwd.file_name().map_or_else(Clean::default, |name| {
            Clean::new(&crate::terminal_text::safe_text(
                &name.to_string_lossy(),
                crate::terminal_text::TextMode::Diagnostic,
            ))
        });
        Arc::new(Self {
            sessions,
            cwd,
            executable,
            store,
            client: OnceCell::new(),
            state,
            directory,
        })
    }

    pub(super) async fn client(&self) -> Result<&Client, String> {
        self.client
            .get_or_try_init(|| async {
                let (send, receive) = oneshot::channel();
                std::thread::Builder::new()
                    .spawn(move || {
                        let _ = send.send(crate::http_client::new());
                    })
                    .map_err(|error| format!("cannot start HTTP setup: {error}"))?;
                receive.await.map_err(|_| "HTTP setup stopped")?
            })
            .await
    }

    pub(super) async fn opener(&self) -> Result<crate::agent::Opener, String> {
        Ok(crate::agent::Opener {
            client: self.client().await?.clone(),
            store: self.store.clone(),
            sessions: self.sessions.clone(),
            cwd: self.cwd.clone(),
            executable: self.executable.clone(),
        })
    }

    async fn finish_login(&self, login: crate::auth::chatgpt::BrowserLogin) -> Result<(), String> {
        let client = self.client().await?;
        crate::auth::launch_browser(login.url().as_str());
        let tokens = login
            .finish(client)
            .await
            .map_err(|error| error.to_string())?;
        provider::commit_identity(
            &self.store,
            "chatgpt",
            Some(crate::auth::Credential::Chatgpt(tokens)),
            None,
        )
        .await?;
        Ok(())
    }

    fn entries(&self) -> Result<Vec<picker::Entry>, String> {
        let stored = self.store.load().map_err(|error| error.to_string())?;
        Ok(provider::all(self.store.config_dir())?
            .into_iter()
            .map(|provider| picker::Entry {
                ready: matches!(provider.auth(), Auth::None | Auth::External)
                    || stored.providers.contains_key(provider.name()),
                provider,
            })
            .collect())
    }

    async fn load(&self, provider: &Provider) -> Result<Vec<crate::provider::Model>, String> {
        provider::models(self.client().await?, &self.store, provider)
            .await
            .map_err(|error| error.to_string())
    }
}

#[derive(Clone, Copy, Debug, Hash, PartialEq, Eq)]
pub(super) enum Kind {
    Inspect,
    Catalog,
    Providers,
    Sessions,
    Resume,
    Validate,
    Open,
    Image,
    Files,
    Skills,
    Mcp,
    Prepare,
    Delete,
    Preferences,
    Remember,
    Copy,
    Close(u64),
}

impl Kind {
    fn cancel_on_quit(self) -> bool {
        match self {
            Self::Inspect
            | Self::Catalog
            | Self::Providers
            | Self::Sessions
            | Self::Resume
            | Self::Validate
            | Self::Image
            | Self::Files
            | Self::Skills
            | Self::Prepare
            | Self::Copy => true,
            Self::Open
            | Self::Mcp
            | Self::Delete
            | Self::Preferences
            | Self::Remember
            | Self::Close(_) => false,
        }
    }
}
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct Ticket {
    pub(super) kind: Kind,
    pub(super) seq: u64,
}
pub(super) struct Done {
    pub(super) ticket: Ticket,
    pub(super) result: TaskResult,
}
pub(super) enum TaskResult {
    Inspected(Result<super::agents::Loaded, String>),
    LoginStarted(crate::auth::chatgpt::BrowserLogin),
    SignedIn(Result<(), String>),
    Remembered(Result<(), String>),
    Preferred(super::session::PreferenceResult),
    Closed,
    Copied(String),
    CopyToTerminal {
        text: String,
        what: String,
    },
    Failed(String),
    Catalog {
        purpose: CatalogUse,
        name: String,
        result: Result<Vec<crate::provider::Model>, String>,
    },
    Validated(Box<Opening>),
    Opened(Result<Box<Opened>, String>),
    InputPrepared(Box<Preparation>),
    Resumed(Result<Box<Resumed>, String>),
    Sessions(Scope, Result<Vec<crate::record::Summary>, String>),
    Providers(Option<picker::Route>, Result<Vec<picker::Entry>, String>),
    ImageRead(Result<Option<InlineMedia>, String>),
    FilesIndexed(Result<Box<super::mention::Index>, String>),
    SkillsLoaded(Vec<crate::agent::SkillSummary>),
    McpToggled(String, Result<(bool, Option<String>), String>),
    Deleted(String, Result<(), String>),
}
pub(super) struct Opened {
    pub(super) session: Session,
    pub(super) id: String,
    pub(super) next_paste: Result<usize, String>,
    pub(super) transcript: super::transcript::Transcript,
    pub(super) recent_inputs: Vec<String>,
    pub(super) delete_previous: Option<String>,
}
pub(super) struct Resumed {
    pub(super) settings: Settings,
    pub(super) record: crate::record::Resumed,
}
pub(super) async fn opened((session, id): (Session, String)) -> Result<Box<Opened>, String> {
    tokio::task::spawn_blocking(move || {
        let previews = super::paste::previews(session.tool_context().artifacts().dir());
        let next_paste = previews
            .as_ref()
            .map(|items| items.keys().max().copied().unwrap_or(0).saturating_add(1))
            .map_err(ToString::to_string);
        let mut transcript =
            super::transcript::Transcript::with_pastes(previews.unwrap_or_default());
        transcript.configure(session.live(), &session.preferences().effective);
        super::transcript::project(&mut transcript, &session, 120);
        transcript.resumed(session.journal());
        let mut recent_inputs: Vec<_> = session
            .journal()
            .history()
            .iter()
            .rev()
            .filter_map(|message| match message {
                crate::history::Message::User(text) => Some(text.to_string()),
                _ => None,
            })
            .take(64)
            .collect();
        recent_inputs.reverse();
        Box::new(Opened {
            recent_inputs,
            delete_previous: None,
            session,
            id,
            next_paste,
            transcript,
        })
    })
    .await
    .map_err(|error| format!("cannot load transcript: {error}"))
}
pub(super) enum OpenFrom {
    New,
    Fork(String, Arc<crate::tool::Context>),
    Resume(Box<crate::record::Resumed>),
    DeleteCurrent(String),
}

pub(super) struct Opening {
    plan: crate::agent::SessionPlan,
    from: OpenFrom,
}

impl Opening {
    async fn prepare(
        shared: &Shared,
        settings: Settings,
        preferences: Current,
        from: OpenFrom,
    ) -> Result<Box<Self>, String> {
        let plan = shared
            .opener()
            .await?
            .prepare(settings, preferences)
            .await?;
        Ok(Box::new(Self { plan, from }))
    }

    async fn open(self) -> Result<Box<Opened>, String> {
        let (session, delete_previous) = match self.from {
            OpenFrom::New => (self.plan.open(SessionSource::New).await?, None),
            OpenFrom::Resume(record) => {
                (self.plan.open(SessionSource::Resume(record)).await?, None)
            }
            OpenFrom::Fork(id, context) => (self.plan.fork(id, context).await?, None),
            OpenFrom::DeleteCurrent(id) => (self.plan.open(SessionSource::New).await?, Some(id)),
        };
        let mut session = opened(session).await?;
        session.delete_previous = delete_previous;
        Ok(session)
    }
}

pub(super) enum Task {
    Inspect(super::agents::Load),
    SignIn,
    FinishLogin(Arc<Shared>, crate::auth::chatgpt::BrowserLogin),
    Copy {
        text: String,
        what: String,
    },
    Remember(PathBuf, Settings),
    Prefer(crate::agent::LiveSettings, crate::preferences::Change),
    Close {
        ticket: Ticket,
        driver: super::session::Driver,
        delete: bool,
        sessions: Sessions,
        id: String,
    },
    Catalog {
        shared: Arc<Shared>,
        provider: Provider,
        purpose: CatalogUse,
    },
    Providers(Arc<Shared>, Option<picker::Route>),
    Sessions(Sessions, Scope),
    Resume(Arc<Shared>, String),
    Validate {
        shared: Arc<Shared>,
        settings: Settings,
        preferences: Box<Current>,
        from: OpenFrom,
    },
    Open(Box<Opening>),
    Image,
    Attach(PathBuf),
    Files(PathBuf),
    SearchFiles(Box<super::mention::Index>, watch::Receiver<String>),
    Skills,
    Mcp {
        name: String,
        config: PathBuf,
        registry: std::sync::Arc<mcp::Registry>,
    },
    Prepare {
        draft: Draft,
        artifacts: crate::tool::Artifacts,
        delivery: Delivery,
    },
    Delete(Sessions, String),
}

pub(super) async fn delete_if_empty(sessions: Sessions, id: &str) -> Result<bool, String> {
    let owned = id.to_owned();
    blocking(move || sessions.delete_if_empty(&owned))
        .await
        .map_err(|error| format!("cannot clean up session {id}: {error}"))
}

fn resumed_session(
    record: crate::record::Resumed,
    config: &std::path::Path,
) -> Result<Box<Resumed>, String> {
    let meta = &record.previous;
    let settings = Settings {
        provider: Provider::named(&meta.provider, config)?,
        model: meta.model.clone(),
        reasoning_effort: meta.effort.clone(),
    };
    Ok(Box::new(Resumed { settings, record }))
}

impl Task {
    pub(super) fn kind(&self) -> Kind {
        match self {
            Self::Inspect(_) => Kind::Inspect,
            Self::Copy { .. } => Kind::Copy,
            Self::Remember(..) => Kind::Remember,
            Self::Prefer(..) => Kind::Preferences,
            Self::Close { ticket, .. } => ticket.kind,
            Self::Catalog { .. } | Self::SignIn | Self::FinishLogin(..) => Kind::Catalog,
            Self::Providers(..) => Kind::Providers,
            Self::Sessions(..) => Kind::Sessions,
            Self::Resume(..) => Kind::Resume,
            Self::Validate { .. } => Kind::Validate,
            Self::Open(..) => Kind::Open,
            Self::Image | Self::Attach(_) => Kind::Image,
            Self::Files(..) | Self::SearchFiles(..) => Kind::Files,
            Self::Skills => Kind::Skills,
            Self::Mcp { .. } => Kind::Mcp,
            Self::Prepare { .. } => Kind::Prepare,
            Self::Delete(..) => Kind::Delete,
        }
    }
    async fn run(self) -> TaskResult {
        match self {
            Self::Inspect(load) => TaskResult::Inspected(blocking(move || load.run()).await),
            Self::SignIn => match crate::auth::chatgpt::BrowserLogin::start().await {
                Ok(login) => TaskResult::LoginStarted(login),
                Err(error) => TaskResult::SignedIn(Err(error.to_string())),
            },
            Self::FinishLogin(shared, login) => {
                TaskResult::SignedIn(shared.finish_login(login).await)
            }
            Self::Copy { text, what } => {
                if clipboard::copy_native(&text).await {
                    TaskResult::Copied(what)
                } else {
                    TaskResult::CopyToTerminal { text, what }
                }
            }
            Self::Prefer(settings, change) => TaskResult::Preferred(settings.prefer(&change).await),
            Self::Remember(state, settings) => {
                TaskResult::Remembered(super::remember(&state, &settings).await)
            }
            Self::Close {
                mut driver,
                sessions,
                id,
                delete,
                ..
            } => {
                if let Err(error) = driver.stop().await {
                    return TaskResult::Failed(format!("cannot close session {id}: {error}"));
                }
                if delete {
                    let target = id.clone();
                    return match blocking(move || sessions.delete(&target)).await {
                        Ok(()) => TaskResult::Closed,
                        Err(error) => {
                            TaskResult::Failed(format!("cannot delete session {id}: {error}"))
                        }
                    };
                }
                match delete_if_empty(sessions, &id).await {
                    Ok(_) => TaskResult::Closed,
                    Err(error) => TaskResult::Failed(error),
                }
            }
            Self::Catalog {
                shared,
                provider,
                purpose,
            } => TaskResult::Catalog {
                purpose,
                name: provider.name().to_owned(),
                result: shared.load(&provider).await,
            },
            Self::Providers(shared, route) => {
                let mut entries = blocking(move || shared.entries()).await;
                if let Ok(entries) = &mut entries
                    && !provider::claude_code_available().await
                {
                    entries.retain(|entry| entry.provider.auth() != Auth::External);
                }
                TaskResult::Providers(route, entries)
            }
            Self::Sessions(sessions, scope) => TaskResult::Sessions(
                scope,
                blocking(move || match scope {
                    Scope::Here => sessions.list_here(),
                    Scope::All => sessions.list_all(),
                })
                .await,
            ),
            Self::Resume(shared, id) => TaskResult::Resumed(
                blocking(move || {
                    let record = shared
                        .sessions
                        .locate(&id)
                        .and_then(|located| located.resume(&id))
                        .map_err(|e| format!("cannot resume: {e}"))?;
                    resumed_session(record, shared.store.config_dir())
                })
                .await,
            ),
            Self::Validate {
                shared,
                settings,
                preferences,
                from,
            } => match Opening::prepare(&shared, settings, *preferences, from).await {
                Ok(plan) => TaskResult::Validated(plan),
                Err(reason) => TaskResult::Failed(reason),
            },
            Self::Open(opening) => TaskResult::Opened(opening.open().await),
            Self::Attach(path) => {
                TaskResult::ImageRead(blocking(move || InlineMedia::read(&path)).await.map(Some))
            }
            Self::Image => TaskResult::ImageRead(clipboard::image().await),
            Self::Files(root) => TaskResult::FilesIndexed(
                tokio::task::spawn_blocking(move || super::mention::index(&root))
                    .await
                    .map_err(|e| format!("cannot index files: {e}")),
            ),
            Self::SearchFiles(mut index, latest) => TaskResult::FilesIndexed(
                tokio::task::spawn_blocking(move || {
                    index.search(latest);
                    index
                })
                .await
                .map_err(|e| format!("cannot search files: {e}")),
            ),
            Self::Skills => TaskResult::SkillsLoaded(
                tokio::task::spawn_blocking(crate::agent::skill_summaries)
                    .await
                    .unwrap_or_default(),
            ),
            Self::Mcp {
                name,
                config,
                registry,
            } => {
                let result = mcp::toggle(&name, &config, &registry).await;
                TaskResult::McpToggled(name, result)
            }
            Self::Prepare {
                mut draft,
                artifacts,
                delivery,
            } => {
                match tokio::task::spawn_blocking(move || {
                    let result = draft
                        .save(&artifacts)
                        .map_err(|e| format!("cannot save paste: {e}"))
                        .and_then(|text| {
                            let mut input = Input::from(text);
                            input.resolve_skill()?;
                            Ok(PreparedInput {
                                text: input.text,
                                skills: input.skills,
                            })
                        });
                    let mut previews = draft.paste_previews();
                    if let Ok(prepared) = &result {
                        for (_, reference) in super::paste::references(&prepared.text) {
                            previews.entry(reference.id).or_insert_with(|| {
                                super::paste::load_preview(artifacts.dir(), reference.id)
                            });
                        }
                    }
                    Preparation {
                        previews,
                        draft,
                        delivery,
                        result,
                    }
                })
                .await
                {
                    Ok(preparation) => TaskResult::InputPrepared(Box::new(preparation)),
                    Err(error) => TaskResult::Failed(format!("cannot prepare input: {error}")),
                }
            }
            Self::Delete(sessions, id) => {
                let deleted = id.clone();
                let result = blocking(move || sessions.locate(&id)?.delete(&id)).await;
                TaskResult::Deleted(deleted, result)
            }
        }
    }
}
#[derive(Default)]
pub(super) struct Tasks {
    set: JoinSet<Done>,
    owner: HashMap<Kind, (Ticket, AbortHandle)>,
    clipboard: Arc<Mutex<()>>,
}
impl Tasks {
    pub(super) fn start(&mut self, ticket: Ticket, task: Task) {
        if ticket.kind == Kind::Copy {
            self.spawn_copy(ticket, task.run());
        } else {
            self.spawn(ticket, task.run());
        }
    }

    pub(super) fn spawn_copy(
        &mut self,
        ticket: Ticket,
        result: impl Future<Output = TaskResult> + Send + 'static,
    ) {
        let clipboard = Arc::clone(&self.clipboard);
        self.spawn(ticket, async move {
            let _guard = clipboard.lock().await;
            result.await
        });
    }

    fn spawn(&mut self, ticket: Ticket, result: impl Future<Output = TaskResult> + Send + 'static) {
        self.cancel(ticket.kind);
        let handle = self.set.spawn(async move {
            Done {
                ticket,
                result: result.await,
            }
        });
        self.owner.insert(ticket.kind, (ticket, handle));
    }
    pub(super) fn cancel(&mut self, kind: Kind) {
        if let Some((_, handle)) = self.owner.remove(&kind) {
            handle.abort();
        }
    }
    pub(super) async fn next(&mut self) -> Option<Done> {
        loop {
            match self.set.join_next().await? {
                Ok(done) => {
                    if self
                        .owner
                        .get(&done.ticket.kind)
                        .is_some_and(|(ticket, _)| *ticket == done.ticket)
                    {
                        self.owner.remove(&done.ticket.kind);
                    }
                    return Some(done);
                }
                Err(error) if error.is_cancelled() => {}
                Err(error) => {
                    if let Some(ticket) = self
                        .owner
                        .values()
                        .find_map(|(ticket, handle)| (handle.id() == error.id()).then_some(*ticket))
                    {
                        self.owner.remove(&ticket.kind);
                        return Some(Done {
                            ticket,
                            result: TaskResult::Failed(format!("UI task failed: {error}")),
                        });
                    }
                }
            }
        }
    }
    pub(super) async fn finish(mut self, sessions: Sessions) -> Vec<String> {
        let cancel: Vec<_> = self
            .owner
            .keys()
            .copied()
            .filter(|kind| kind.cancel_on_quit())
            .collect();
        for kind in cancel {
            self.cancel(kind);
        }
        let mut failures = Vec::new();
        while let Some(joined) = self.set.join_next().await {
            match joined {
                Ok(Done {
                    result: TaskResult::Opened(Ok(mut opened)),
                    ..
                }) => {
                    if let Err(reason) = crate::finish_session(&mut opened.session).await {
                        failures.push(format!("session {}: {reason}", opened.id));
                    } else if let Err(error) = delete_if_empty(sessions.clone(), &opened.id).await {
                        failures.push(error);
                    }
                }
                Ok(Done {
                    result: TaskResult::Deleted(id, Err(error)),
                    ..
                }) => failures.push(format!("cannot delete session {id}: {error}")),
                Ok(Done {
                    result: TaskResult::McpToggled(name, Err(error)),
                    ..
                }) => failures.push(format!("MCP {name}: {error}")),
                Ok(Done {
                    result:
                        TaskResult::Opened(Err(error))
                        | TaskResult::Remembered(Err(error))
                        | TaskResult::Preferred(Err(error))
                        | TaskResult::Failed(error),
                    ..
                }) => failures.push(error),
                Err(error) if !error.is_cancelled() => {
                    failures.push(format!("UI task failed: {error}"))
                }
                _ => {}
            }
        }
        failures
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::agent::Event;

    #[tokio::test]
    async fn close_reports_record_io_errors() {
        let dir = crate::tool::test_support::TempDir::new("close-error");
        let sessions = Sessions::new(dir.path(), dir.path());
        let ticket = Ticket {
            kind: Kind::Close(1),
            seq: 1,
        };
        let close = |delete| Task::Close {
            ticket,
            driver: super::super::session::Driver::Stopped,
            sessions: sessions.clone(),
            id: "missing-record".into(),
            delete,
        };
        for delete in [false, true] {
            let TaskResult::Failed(error) = close(delete).run().await else {
                panic!("missing record reported as closed")
            };
            assert!(error.contains("missing-record"), "{error}");
            let mut tasks = Tasks::default();
            tasks.start(ticket, close(delete));
            assert_eq!(tasks.finish(sessions.clone()).await, [error]);
        }
    }

    #[tokio::test]
    async fn quit_reports_errors_from_delete_mcp_toggle_and_remember() {
        let dir = crate::tool::test_support::TempDir::new("quit-errors");
        let (opener, settings, _) =
            open_fixture(dir.path(), Provider::named("chatgpt", dir.path()).unwrap());
        let not_a_directory = dir.path().join("file");
        std::fs::write(&not_a_directory, "").unwrap();
        let mut tasks = Tasks::default();
        for task in [
            Task::Delete(opener.sessions.clone(), "missing-session".into()),
            Task::Mcp {
                name: "missing-server".into(),
                config: dir.path().into(),
                registry: Default::default(),
            },
            Task::Remember(not_a_directory.join("choice"), settings),
        ] {
            tasks.start(
                Ticket {
                    kind: task.kind(),
                    seq: 1,
                },
                task,
            );
        }
        let errors = tokio::time::timeout(
            std::time::Duration::from_secs(5),
            tasks.finish(opener.sessions),
        )
        .await
        .unwrap();
        assert_eq!(errors.len(), 3, "{errors:?}");
        for expected in ["missing-session", "missing-server", "remember"] {
            assert!(errors.iter().any(|e| e.contains(expected)), "{errors:?}");
        }
    }

    fn open_fixture(
        dir: &std::path::Path,
        provider: Provider,
    ) -> (crate::agent::Opener, Settings, Current) {
        let sessions = Sessions::new(&dir.join("sessions"), dir);
        let opener = crate::agent::Opener {
            sessions: sessions.clone(),
            cwd: dir.into(),
            executable: crate::bart_exe(),
            client: Client::new(),
            store: Store::new(dir.join("auth.json")),
        };
        let settings = Settings {
            provider,
            model: "m".into(),
            reasoning_effort: None,
        };
        let mut preferences = Current::default();
        preferences
            .apply(&crate::preferences::Change::ContextWindow {
                provider: settings.provider.name().into(),
                model: "m".into(),
                tokens: Some(64_000.try_into().unwrap()),
            })
            .unwrap();
        (opener, settings, preferences)
    }

    #[tokio::test]
    async fn resumed_and_rewound_sessions_restore_raw_answer_history() {
        use crate::provider::mock::{Reply, serve};

        let dir = tempfile::tempdir().unwrap();
        let first = "    indented code\n";
        let second = "**second**  \n";
        let (provider, _) = serve(
            dir.path(),
            vec![
                Reply::text(first),
                Reply::text(" \n\t"),
                Reply::text(second),
            ],
        )
        .await;
        let (opener, settings, prefs) = open_fixture(dir.path(), provider);
        let (mut session, id) = opener
            .clone()
            .open(settings.clone(), prefs.clone(), SessionSource::New)
            .await
            .unwrap();
        let ignore = |_: Event<'_>| {};
        for prompt in ["first", "second", "third"] {
            Box::pin(session.turn(prompt.to_owned().into(), ignore))
                .await
                .unwrap();
        }
        crate::finish_session(&mut session).await.unwrap();
        drop(session);

        let record = opener.sessions.resume(&id).unwrap();
        let mut resumed = opened(
            opener
                .open(settings, prefs, SessionSource::Resume(Box::new(record)))
                .await
                .unwrap(),
        )
        .await
        .unwrap();
        assert_eq!(resumed.transcript.answer(0), Ok(second));
        assert_eq!(resumed.transcript.answer(1), Ok(first));
        assert!(resumed.transcript.answer(2).is_err());

        let (at, _) = resumed.session.journal().user_messages().pop().unwrap();
        resumed.session.rewind(at, ignore).await.unwrap();
        let rewound = super::super::transcript::project_rewind(&resumed.session).await;
        assert_eq!(rewound.answer(0), Ok(first));
        assert!(rewound.answer(1).is_err());
        crate::finish_session(&mut resumed.session).await.unwrap();
    }

    #[tokio::test]
    async fn explicit_delete_still_requires_the_record_lock_and_handles_an_empty_record() {
        let dir = crate::tool::test_support::TempDir::new("delete-empty");
        let (opener, settings, preferences) =
            open_fixture(dir.path(), Provider::named("chatgpt", dir.path()).unwrap());
        let sessions = opener.sessions.clone();
        let (mut active, id) = opener
            .open(settings, preferences, SessionSource::New)
            .await
            .unwrap();
        let close = || Task::Close {
            ticket: Ticket {
                kind: Kind::Close(1),
                seq: 1,
            },
            driver: super::super::session::Driver::Stopped,
            sessions: sessions.clone(),
            id: id.clone(),
            delete: true,
        };
        assert!(matches!(close().run().await, TaskResult::Failed(error) if error.contains(&id)));
        assert!(sessions.dir(&id).is_dir());
        assert_eq!(active.finish().await, Default::default());
        drop(active);
        assert!(matches!(close().run().await, TaskResult::Closed));
        assert!(!sessions.dir(&id).exists());
    }

    #[tokio::test(start_paused = true)]
    async fn close_with_delete_keeps_record_and_outputs_when_job_cleanup_is_unconfirmed() {
        let dir = crate::tool::test_support::TempDir::new("delete-unconfirmed-job");
        let (opener, settings, preferences) =
            open_fixture(dir.path(), Provider::named("chatgpt", dir.path()).unwrap());
        let sessions = opener.sessions.clone();
        let (mut active, id) = opener
            .open(settings, preferences, SessionSource::New)
            .await
            .unwrap();
        active
            .rename("retain this session", |_: Event<'_>| {})
            .await
            .unwrap();
        let output_file = sessions.dir(&id).join("output/retained.txt");
        std::fs::write(&output_file, "still in use").unwrap();
        let hold = active.jobs().hold_for_test();
        let (_commands, rx) = tokio::sync::mpsc::channel(1);
        let (sender, _updates) = super::super::session::channel();
        let driver =
            super::super::session::Driver::new(active, rx, sender, dir.path().join("state"));
        let ticket = Ticket {
            kind: Kind::Close(1),
            seq: 1,
        };
        let result = Task::Close {
            ticket,
            driver,
            sessions: sessions.clone(),
            id: id.clone(),
            delete: true,
        }
        .run()
        .await;
        let TaskResult::Failed(error) = result else {
            panic!("unconfirmed job cleanup must fail close-with-delete");
        };
        assert!(
            error.contains(&id) && error.contains("background jobs"),
            "{error}"
        );
        assert!(sessions.dir(&id).is_dir(), "session record must survive");
        assert_eq!(
            std::fs::read_to_string(&output_file).unwrap(),
            "still in use"
        );
        assert_eq!(
            sessions.resume(&id).unwrap().name.as_deref(),
            Some("retain this session")
        );
        drop(hold);
    }

    #[tokio::test(start_paused = true)]
    async fn quit_preserves_an_empty_session_if_its_close_fails() {
        let dir = crate::tool::test_support::TempDir::new("quit-unconfirmed");
        let (opener, settings, preferences) =
            open_fixture(dir.path(), Provider::named("chatgpt", dir.path()).unwrap());
        let (session, id) = opener
            .clone()
            .open(settings, preferences, SessionSource::New)
            .await
            .unwrap();
        let output = opener.sessions.dir(&id).join("output/retained.txt");
        std::fs::write(&output, "still in use").unwrap();
        let _hold = session.jobs().hold_for_test();
        let mut tasks = Tasks::default();
        tasks.spawn(
            Ticket {
                kind: Kind::Open,
                seq: 1,
            },
            async move { TaskResult::Opened(opened((session, id)).await) },
        );
        let errors = tasks.finish(opener.sessions).await;
        assert!(
            matches!(&errors[..], [error] if error.contains("background jobs")),
            "{errors:?}"
        );
        assert_eq!(std::fs::read_to_string(output).unwrap(), "still in use");
    }

    #[tokio::test]
    async fn quit_settles_the_open_and_keeps_only_nonempty_records() {
        let dir = crate::tool::test_support::TempDir::new("quit-open");
        let (provider, _) =
            provider::mock::serve(dir.path(), vec![provider::mock::Reply::text("saved")]).await;
        let (opener, settings, preferences) = open_fixture(dir.path(), provider);
        let sessions = opener.sessions.clone();
        let (mut prior, id) = opener
            .clone()
            .open(settings.clone(), preferences.clone(), SessionSource::New)
            .await
            .unwrap();
        prior
            .turn(String::from("keep this session").into(), |_: Event<'_>| {})
            .await
            .unwrap();
        assert_eq!(prior.finish().await, Default::default());
        drop(prior);
        let open_ticket = Ticket {
            kind: Kind::Open,
            seq: 1,
        };
        for existing in [false, true] {
            for stage in 0..3 {
                let mut tasks = Tasks::default();
                let task = Task::Open(Box::new(Opening {
                    plan: opener
                        .clone()
                        .prepare(settings.clone(), preferences.clone())
                        .await
                        .unwrap(),
                    from: if existing {
                        OpenFrom::Resume(Box::new(sessions.resume(&id).unwrap()))
                    } else if stage < 2 {
                        OpenFrom::DeleteCurrent(id.clone())
                    } else {
                        OpenFrom::New
                    },
                }));
                let (at_gate, waiting) = tokio::sync::oneshot::channel();
                let (release, gate) = tokio::sync::oneshot::channel();
                let (completed, did_open) = tokio::sync::oneshot::channel();
                tasks.spawn(open_ticket, async move {
                    let result = if stage == 0 {
                        at_gate.send(()).unwrap();
                        gate.await.unwrap();
                        task.run().await
                    } else {
                        let result = task.run().await;
                        at_gate.send(()).unwrap();
                        gate.await.unwrap();
                        result
                    };
                    completed
                        .send(matches!(result, TaskResult::Opened(Ok(_))))
                        .unwrap();
                    result
                });
                waiting.await.unwrap();
                if stage == 2 {
                    release.send(()).unwrap();
                    let TaskResult::Opened(Ok(opened)) = tasks.next().await.unwrap().result else {
                        panic!()
                    };
                    let (commands, rx) = tokio::sync::mpsc::channel(1);
                    let (sender, _updates) = super::super::session::channel();
                    let driver = super::super::session::Driver::new(
                        opened.session,
                        rx,
                        sender,
                        dir.path().join("state"),
                    );
                    let ticket = Ticket {
                        kind: Kind::Close(2),
                        seq: 2,
                    };
                    tasks.start(
                        ticket,
                        Task::Close {
                            ticket,
                            driver,
                            sessions: sessions.clone(),
                            id: opened.id,
                            delete: false,
                        },
                    );
                    assert_eq!(tasks.finish(sessions.clone()).await, Vec::<String>::new());
                    drop(commands);
                } else {
                    let finish = tasks.finish(sessions.clone());
                    tokio::pin!(finish);
                    tokio::select! {biased; _ = &mut finish => panic!("quit abandoned the open"), () = std::future::ready(()) => {}}
                    release.send(()).unwrap();
                    assert_eq!(finish.await, Vec::<String>::new());
                }
                assert!(
                    did_open.await.unwrap(),
                    "open must complete at stage {stage}"
                );
                assert_eq!(sessions.list_all().unwrap().len(), 1);
                assert_eq!(sessions.latest().unwrap().as_ref(), Some(&id));
                let (mut reopened, _) = opener
                    .clone()
                    .open(
                        settings.clone(),
                        preferences.clone(),
                        SessionSource::Resume(Box::new(sessions.resume(&id).unwrap())),
                    )
                    .await
                    .unwrap();
                assert_eq!(
                    reopened.journal().user_messages()[0].1.as_ref(),
                    "keep this session"
                );
                assert_eq!(reopened.finish().await, Default::default());
            }
        }

        let next = opener
            .open(settings, preferences, SessionSource::New)
            .await
            .unwrap();
        let empty_id = next.1.clone();
        let mut tasks = Tasks::default();
        let opened = opened(next).await.unwrap();
        tasks.spawn(open_ticket, async move { TaskResult::Opened(Ok(opened)) });
        let record_dir = sessions.dir(&empty_id);
        let unavailable = dir.path().join("temporarily-unavailable");
        std::fs::rename(&record_dir, &unavailable).unwrap();
        let failures = tasks.finish(sessions.clone()).await;
        std::fs::rename(&unavailable, &record_dir).unwrap();
        assert!(
            matches!(&failures[..], [error] if error.contains(&empty_id)),
            "{failures:?}"
        );
        assert!(!sessions.delete_if_empty(&empty_id).unwrap());
    }
}
