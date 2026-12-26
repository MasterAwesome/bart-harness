use super::{
    app::{CatalogUse, Delivery, Preparation, PreparedInput},
    clipboard,
    composer::Draft,
    picker::{self, Scope},
};
use crate::{
    agent::{Input, Session, SessionSource, Settings},
    history::InlineMedia,
    mcp,
    preferences::Current,
    provider::Provider,
    record::Sessions,
};
use bart_core::{Runtime, runtime::Launch};
use std::{collections::HashMap, path::PathBuf, sync::Arc};
use tokio::sync::{Mutex, watch};
use tokio::task::{AbortHandle, JoinSet};

async fn blocking<T: Send + 'static, E: std::fmt::Display>(
    work: impl FnOnce() -> Result<T, E> + Send + 'static,
) -> Result<T, String> {
    tokio::task::spawn_blocking(move || work().map_err(|error| error.to_string()))
        .await
        .map_err(|error| error.to_string())?
}

#[derive(Clone, Copy, Debug, Hash, PartialEq, Eq)]
pub(super) enum Kind {
    Inspect,
    Catalog,
    SettingsModel,
    Providers,
    Sessions,
    Resume,
    Validate,
    Rewind,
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
            | Self::SettingsModel
            | Self::Providers
            | Self::Sessions
            | Self::Resume
            | Self::Validate
            | Self::Rewind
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
    Preferred(Result<Option<String>, String>),
    Closed,
    Rewound(
        String,
        Box<super::transcript::Transcript>,
        crate::agent::Accounting,
    ),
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
    SettingsModel(Result<Option<crate::provider::Model>, String>),
    Validated(Box<Opening>),
    Opened(Result<Box<Opened>, String>),
    InputPrepared(Box<Preparation>),
    Resumed(Result<Launch, String>),
    Sessions(Scope, Result<Vec<crate::record::Summary>, String>),
    Providers(Option<picker::Route>, Result<Vec<picker::Entry>, String>),
    ImageRead(Result<Option<InlineMedia>, String>),
    FilesIndexed(Result<Box<super::mention::Index>, String>),
    SkillsLoaded(Vec<crate::agent::SkillSummary>),
    McpToggled(String, Result<Option<String>, String>),
    Deleted(String, Result<(), String>),
}
pub(super) struct Opened {
    pub(super) session: Session,
    pub(super) next_paste: Result<usize, String>,
    pub(super) transcript: super::transcript::Transcript,
    pub(super) recent_inputs: Vec<String>,
    pub(super) delete_previous: Option<String>,
}
pub(super) async fn opened(session: Session) -> Result<Box<Opened>, String> {
    tokio::task::spawn_blocking(move || {
        let previews = super::paste::previews(session.view().artifacts().dir());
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
            next_paste,
            transcript,
        })
    })
    .await
    .map_err(|error| format!("cannot load transcript: {error}"))
}
pub(super) enum OpenFrom {
    Start(SessionSource),
    ForkCurrent,
    DeleteCurrent(String),
}

pub(super) struct Opening {
    plan: crate::agent::SessionPlan,
    from: OpenFrom,
}

impl Opening {
    async fn open(self, active: Option<super::session::Handle>) -> Result<Box<Opened>, String> {
        let (source, delete_previous) = match self.from {
            OpenFrom::Start(source) => (source, None),
            OpenFrom::DeleteCurrent(id) => (SessionSource::New, Some(id)),
            OpenFrom::ForkCurrent => {
                let session = active
                    .ok_or("no session to fork")?
                    .fork(self.plan)
                    .await
                    .map_err(|error| error.to_string())?;
                return opened(session).await;
            }
        };
        let session = self
            .plan
            .open(source)
            .await
            .map_err(crate::relaunch::start_error)?;
        let mut opened = opened(session).await?;
        opened.delete_previous = delete_previous;
        Ok(opened)
    }
}

pub(super) enum Task {
    Inspect(super::agents::Load),
    SignIn,
    FinishLogin(Arc<Runtime>, crate::auth::chatgpt::BrowserLogin),
    Copy {
        text: String,
        what: String,
    },
    Remember(PathBuf, Settings),
    Prefer(crate::preferences::Change),
    Close {
        ticket: Ticket,
        driver: super::session::Driver,
        delete: bool,
        sessions: Sessions,
        id: String,
    },
    Catalog {
        shared: Arc<Runtime>,
        provider: Provider,
        purpose: CatalogUse,
    },
    SettingsModel(Arc<Runtime>, Settings),
    Providers(Arc<Runtime>, Option<picker::Route>),
    Sessions(Sessions, Scope),
    Resume(Arc<Runtime>, String),
    Validate {
        shared: Arc<Runtime>,
        settings: Settings,
        preferences: Arc<Current>,
        from: OpenFrom,
    },
    Open(Box<Opening>),
    Rewind(
        String,
        Box<bart_core::session::Snapshot>,
        crate::agent::Accounting,
    ),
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

async fn close_session(
    mut driver: super::session::Driver,
    sessions: Sessions,
    id: String,
    delete: bool,
) -> TaskResult {
    if let Err(error) = super::stop(&mut driver).await {
        return TaskResult::Failed(format!("cannot close session {id}: {error}"));
    }
    let result = if delete {
        let target = id.clone();
        blocking(move || sessions.delete(&target))
            .await
            .map_err(|error| format!("cannot delete session {id}: {error}"))
    } else {
        delete_if_empty(sessions, &id).await.map(|_| ())
    };
    match result {
        Ok(()) => TaskResult::Closed,
        Err(error) => TaskResult::Failed(error),
    }
}

impl Preparation {
    fn prepare(mut draft: Draft, artifacts: &crate::tool::Artifacts, delivery: Delivery) -> Self {
        let result = draft
            .save(artifacts)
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
                previews
                    .entry(reference.id)
                    .or_insert_with(|| super::paste::load_preview(artifacts.dir(), reference.id));
            }
        }
        Self {
            previews,
            draft,
            delivery,
            result,
        }
    }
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
            Self::SettingsModel(..) => Kind::SettingsModel,
            Self::Providers(..) => Kind::Providers,
            Self::Sessions(..) => Kind::Sessions,
            Self::Resume(..) => Kind::Resume,
            Self::Validate { .. } => Kind::Validate,
            Self::Open(..) => Kind::Open,
            Self::Rewind(..) => Kind::Rewind,
            Self::Image | Self::Attach(_) => Kind::Image,
            Self::Files(..) | Self::SearchFiles(..) => Kind::Files,
            Self::Skills => Kind::Skills,
            Self::Mcp { .. } => Kind::Mcp,
            Self::Prepare { .. } => Kind::Prepare,
            Self::Delete(..) => Kind::Delete,
        }
    }
    async fn run(self, active: Option<super::session::Handle>) -> TaskResult {
        match self {
            Self::Inspect(load) => TaskResult::Inspected(blocking(move || load.run()).await),
            Self::SignIn => match crate::auth::chatgpt::BrowserLogin::start().await {
                Ok(login) => TaskResult::LoginStarted(login),
                Err(error) => TaskResult::SignedIn(Err(error.to_string())),
            },
            Self::FinishLogin(shared, login) => {
                TaskResult::SignedIn(shared.services().finish_login(login).await)
            }
            Self::Copy { text, what } => {
                if clipboard::copy_native(&text).await {
                    TaskResult::Copied(what)
                } else {
                    TaskResult::CopyToTerminal { text, what }
                }
            }
            Self::Prefer(change) => TaskResult::Preferred(match active {
                Some(handle) => handle.prefer(change).await.map_err(|e| e.to_string()),
                None => Err("no session for settings change".into()),
            }),
            Self::Remember(state, settings) => {
                TaskResult::Remembered(crate::choice::remember(&state, &settings).await)
            }
            Self::Close {
                driver,
                sessions,
                id,
                delete,
                ..
            } => close_session(driver, sessions, id, delete).await,
            Self::Catalog {
                shared,
                provider,
                purpose,
            } => TaskResult::Catalog {
                purpose,
                name: provider.name().to_owned(),
                result: shared
                    .services()
                    .models(&provider)
                    .await
                    .map_err(|error| error.to_string()),
            },
            Self::SettingsModel(shared, settings) => TaskResult::SettingsModel(
                shared
                    .services()
                    .model(&settings.provider, &settings.model)
                    .await
                    .map_err(|error| error.to_string()),
            ),
            Self::Providers(shared, route) => {
                TaskResult::Providers(route, shared.services().providers().await)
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
                shared
                    .resume(id)
                    .await
                    .map_err(crate::relaunch::start_error),
            ),
            Self::Validate {
                shared,
                settings,
                preferences,
                from,
            } => match shared.prepare(settings, preferences).await {
                Ok(plan) => TaskResult::Validated(Box::new(Opening { plan, from })),
                Err(error) => TaskResult::Failed(crate::relaunch::start_error(error)),
            },
            Self::Open(opening) => TaskResult::Opened(opening.open(active).await),
            Self::Rewind(text, snapshot, accounting) => {
                let transcript = super::transcript::project_rewind(&snapshot).await;
                TaskResult::Rewound(text, Box::new(transcript), accounting)
            }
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
                draft,
                artifacts,
                delivery,
            } => match tokio::task::spawn_blocking(move || {
                Preparation::prepare(draft, &artifacts, delivery)
            })
            .await
            {
                Ok(input) => TaskResult::InputPrepared(Box::new(input)),
                Err(error) => TaskResult::Failed(format!("cannot prepare input: {error}")),
            },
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
    pub(super) fn start(
        &mut self,
        ticket: Ticket,
        task: Task,
        handle: Option<&super::session::Handle>,
    ) {
        if ticket.kind == Kind::Copy {
            self.spawn_copy(ticket, task.run(None));
        } else {
            let active = if matches!(task, Task::Open(_) | Task::Prefer(_)) {
                handle.cloned()
            } else {
                None
            };
            self.spawn(ticket, task.run(active));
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
                        failures.push(format!("session {}: {reason}", opened.session.id()));
                    } else if let Err(error) =
                        delete_if_empty(sessions.clone(), opened.session.id()).await
                    {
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
    use crate::{agent::Event, provider};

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
            driver: bart_core::session::Driver::stopped(),
            sessions: sessions.clone(),
            id: "missing-record".into(),
            delete,
        };
        for delete in [false, true] {
            let TaskResult::Failed(error) = close(delete).run(None).await else {
                panic!("missing record reported as closed")
            };
            assert!(error.contains("missing-record"), "{error}");
            let mut tasks = Tasks::default();
            tasks.start(ticket, close(delete), None);
            assert_eq!(tasks.finish(sessions.clone()).await, [error]);
        }
    }

    #[tokio::test]
    async fn quit_reports_errors_from_delete_mcp_toggle_and_remember() {
        let dir = crate::tool::test_support::TempDir::new("quit-errors");
        let (runtime, settings, _) =
            open_fixture(dir.path(), Provider::named("chatgpt", dir.path()).unwrap());
        let not_a_directory = dir.path().join("file");
        std::fs::write(&not_a_directory, "").unwrap();
        let mut tasks = Tasks::default();
        for task in [
            Task::Delete(runtime.sessions().clone(), "missing-session".into()),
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
                None,
            );
        }
        let errors = tokio::time::timeout(
            std::time::Duration::from_secs(5),
            tasks.finish(runtime.sessions().clone()),
        )
        .await
        .unwrap();
        assert_eq!(errors.len(), 3, "{errors:?}");
        for expected in ["missing-session", "missing-server", "remember"] {
            assert!(errors.iter().any(|e| e.contains(expected)), "{errors:?}");
        }
    }

    fn open_fixture(dir: &std::path::Path, provider: Provider) -> (Runtime, Settings, Current) {
        let runtime = Runtime::new(dir.into(), dir.into(), dir.into(), crate::bart_exe());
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
        (runtime, settings, preferences)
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
        let (runtime, settings, prefs) = open_fixture(dir.path(), provider);
        let mut session = runtime
            .open(settings.clone(), prefs.clone(), SessionSource::New)
            .await
            .unwrap();
        let id = session.id().to_owned();
        let ignore = |_: Event<'_>| {};
        for prompt in ["first", "second", "third"] {
            Box::pin(session.turn(prompt.to_owned().into(), ignore))
                .await
                .unwrap();
        }
        crate::finish_session(&mut session).await.unwrap();
        drop(session);

        let record = runtime.sessions().resume(&id).unwrap();
        let mut resumed = opened(
            runtime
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
        let snapshot = bart_core::session::Snapshot::new(&resumed.session);
        let rewound = super::super::transcript::project_rewind(&snapshot).await;
        assert_eq!(rewound.answer(0), Ok(first));
        assert!(rewound.answer(1).is_err());
        crate::finish_session(&mut resumed.session).await.unwrap();
    }

    #[tokio::test]
    async fn explicit_delete_still_requires_the_record_lock_and_handles_an_empty_record() {
        let dir = crate::tool::test_support::TempDir::new("delete-empty");
        let (runtime, settings, preferences) =
            open_fixture(dir.path(), Provider::named("chatgpt", dir.path()).unwrap());
        let sessions = runtime.sessions().clone();
        let mut active = runtime
            .open(settings, preferences, SessionSource::New)
            .await
            .unwrap();
        let id = active.id().to_owned();
        let close = || Task::Close {
            ticket: Ticket {
                kind: Kind::Close(1),
                seq: 1,
            },
            driver: bart_core::session::Driver::stopped(),
            sessions: sessions.clone(),
            id: id.clone(),
            delete: true,
        };
        assert!(
            matches!(close().run(None).await, TaskResult::Failed(error) if error.contains(&id))
        );
        assert!(sessions.dir(&id).is_dir());
        assert_eq!(active.finish().await, Default::default());
        drop(active);
        assert!(matches!(close().run(None).await, TaskResult::Closed));
        assert!(!sessions.dir(&id).exists());
    }

    #[tokio::test(start_paused = true)]
    async fn close_with_delete_keeps_record_and_outputs_when_job_cleanup_is_unconfirmed() {
        let dir = crate::tool::test_support::TempDir::new("delete-unconfirmed-job");
        let (runtime, settings, preferences) =
            open_fixture(dir.path(), Provider::named("chatgpt", dir.path()).unwrap());
        let sessions = runtime.sessions().clone();
        let mut active = runtime
            .open(settings, preferences, SessionSource::New)
            .await
            .unwrap();
        let id = active.id().to_owned();
        active
            .rename("retain this session", |_: Event<'_>| {})
            .await
            .unwrap();
        let output_file = sessions.dir(&id).join("output/retained.txt");
        std::fs::write(&output_file, "still in use").unwrap();
        let hold = active.jobs().hold_for_test();
        let (driver, _handle, _updates) = bart_core::session::spawn(active);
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
        .run(None)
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
        let (runtime, settings, preferences) =
            open_fixture(dir.path(), Provider::named("chatgpt", dir.path()).unwrap());
        let session = runtime
            .open(settings, preferences, SessionSource::New)
            .await
            .unwrap();
        let id = session.id().to_owned();
        let output = runtime.sessions().dir(&id).join("output/retained.txt");
        std::fs::write(&output, "still in use").unwrap();
        let _hold = session.jobs().hold_for_test();
        let mut tasks = Tasks::default();
        tasks.spawn(
            Ticket {
                kind: Kind::Open,
                seq: 1,
            },
            async move { TaskResult::Opened(opened(session).await) },
        );
        let errors = tasks.finish(runtime.sessions().clone()).await;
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
        let (runtime, settings, preferences) = open_fixture(dir.path(), provider);
        let sessions = runtime.sessions().clone();
        let mut prior = runtime
            .open(settings.clone(), preferences.clone(), SessionSource::New)
            .await
            .unwrap();
        let id = prior.id().to_owned();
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
                    plan: runtime
                        .prepare(settings.clone(), Arc::new(preferences.clone()))
                        .await
                        .unwrap(),
                    from: if existing {
                        OpenFrom::Start(SessionSource::Resume(Box::new(
                            sessions.resume(&id).unwrap(),
                        )))
                    } else if stage < 2 {
                        OpenFrom::DeleteCurrent(id.clone())
                    } else {
                        OpenFrom::Start(SessionSource::New)
                    },
                }));
                let (at_gate, waiting) = tokio::sync::oneshot::channel();
                let (release, gate) = tokio::sync::oneshot::channel();
                let (completed, did_open) = tokio::sync::oneshot::channel();
                tasks.spawn(open_ticket, async move {
                    let result = if stage == 0 {
                        at_gate.send(()).unwrap();
                        gate.await.unwrap();
                        task.run(None).await
                    } else {
                        let result = task.run(None).await;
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
                    let (driver, handle, _updates) = bart_core::session::spawn(opened.session);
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
                            id: handle.state().id().to_owned(),
                            delete: false,
                        },
                        None,
                    );
                    assert_eq!(tasks.finish(sessions.clone()).await, Vec::<String>::new());
                    drop(handle);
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
                let mut reopened = runtime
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

        let next = runtime
            .open(settings, preferences, SessionSource::New)
            .await
            .unwrap();
        let empty_id = next.id().to_owned();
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
