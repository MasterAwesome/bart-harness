use super::tasks::Ticket;
use super::transcript::Transcript;
use crate::agent::Reporter as _;
use crate::{
    agent::{
        Event as AgentEvent, Inbox, Input, InputId, RejectedInput, Session, Settings, Submission,
    },
    preferences::Change,
    provider::Delta,
};
use crate::{
    history::Notification,
    tool::{Diff, Status},
};
use std::time::Duration;
use std::{io, sync::Arc};
use tokio::sync::mpsc;

#[derive(Clone)]
pub(super) struct Control {
    signal: tokio::sync::watch::Sender<Option<Signal>>,
}

#[derive(Clone, Copy)]
enum Signal {
    Interrupt { resend: bool },
    Quit,
}

pub(super) fn enqueue(
    inbox: &Inbox,
    commands: &mpsc::Sender<Command>,
    input: Input,
    start: bool,
) -> Result<Submission, RejectedInput> {
    let permit = if start {
        let Ok(permit) = commands.try_reserve() else {
            return Err(input.reject("cannot start a turn while the session is busy"));
        };
        Some(permit)
    } else {
        None
    };
    let submitted = inbox.push(input)?;
    if let Some(permit) = permit {
        permit.send(Command::StartTurn(submitted.id()));
    }
    Ok(submitted)
}

impl Control {
    fn new() -> Self {
        Self {
            signal: tokio::sync::watch::channel(None).0,
        }
    }
    pub(super) fn interrupt(&self, resend: bool) {
        self.signal.send_replace(Some(Signal::Interrupt { resend }));
    }
    pub(super) fn quit(&self) {
        self.signal.send_replace(Some(Signal::Quit));
    }
}

pub(super) enum Command {
    StartTurn(InputId),
    Compact,
    Rename(String),
    Switch(Settings),
    Prefer(Change, Ticket),
    Messages,
    Rewind(usize),
}

pub(super) type PreferenceResult = Result<Option<String>, String>;

pub(super) enum UiEvent {
    SkillAttached,
    RegistryReplaced,
    Started(Option<InputId>),
    Accounting(crate::agent::Accounting),
    Limits(crate::provider::Limits),
    Renamed(String),
    Switched(Result<Settings, String>),
    Preferred(Ticket, PreferenceResult),
    Notice(String),
    Ended {
        ack: tokio::sync::oneshot::Sender<()>,
        error: Option<String>,
        recover_input: bool,
        rejected: Vec<Input>,
    },
    WindowUnknown,
    Interrupted {
        resend: bool,
        rejected: Vec<Input>,
        ack: tokio::sync::oneshot::Sender<()>,
    },
    Delivering {
        text: String,
        skills: Vec<crate::history::Skill>,
    },
    Messages(Vec<(usize, Arc<str>)>),
    Rewound(Result<(String, Box<Transcript>, crate::agent::Accounting), String>),

    MessageBoundary,
    Review(crate::history::Review),
    Approval(crate::approval::Answer),
    Reasoning(String),
    Text(String),
    ToolBytes(usize),
    Generating(crate::provider::Generation),
    Media {
        path: std::path::PathBuf,
        label: String,
    },
    ToolStarted {
        id: String,
        name: String,
        arguments: crate::history::Arguments,
        live: Option<u64>,
    },
    ToolFinished {
        id: String,
        output: Arc<str>,
        status: Status,
        jobs: Vec<u32>,
        elapsed: Option<Duration>,
        diffs: Vec<Diff>,
    },
    Compacting,
    CompactingBytes(usize),
    CompactionStage(usize, usize),
    CompactionText(String),
    CompactionStageDone,
    CompactionNoop,
    Compacted(String),
    Responded,
    Notification(Notification),
    Steered(Submission),
    WaitingForReset {
        message: String,
        delay: Duration,
    },
    Retrying {
        message: String,
        delay: Duration,
        discarded: bool,
    },
    RecordingStopped(String),
}

impl UiEvent {
    pub(super) fn media(file: &crate::history::Media) -> Self {
        Self::Media {
            path: file.path.clone(),
            label: format!("media[{}] · {}", file.number, file.media_type),
        }
    }

    pub(super) fn is_delta(&self) -> bool {
        matches!(
            self,
            Self::Text(_)
                | Self::Reasoning(_)
                | Self::ToolBytes(_)
                | Self::Generating(_)
                | Self::CompactingBytes(_)
                | Self::CompactionText(_)
        )
    }
}

#[derive(Clone)]
pub(super) struct Sender {
    pub(super) control: Control,
    queue: mpsc::Sender<Vec<UiEvent>>,
}
pub(super) type Receiver = mpsc::Receiver<Vec<UiEvent>>;

pub(super) fn channel() -> (Sender, Receiver) {
    let (queue, receiver) = mpsc::channel(8);
    (
        Sender {
            control: Control::new(),
            queue,
        },
        receiver,
    )
}
impl Sender {
    // The UI can still accept steering until it observes the outcome. Do not let
    // another wake or turn consume that input before the UI applies the boundary.
    async fn boundary(
        &self,
        event: impl FnOnce(tokio::sync::oneshot::Sender<()>) -> UiEvent,
    ) -> Option<()> {
        let (ack, applied) = tokio::sync::oneshot::channel();
        self.send(event(ack)).await;
        applied.await.ok()
    }

    async fn send(&self, event: UiEvent) {
        let _ = self.queue.send(vec![event]).await;
    }
}

struct Reporter<'a> {
    updates: &'a Sender,
    pending: Vec<UiEvent>,
    rejected: Vec<Input>,
}
impl<'a> Reporter<'a> {
    fn new(updates: &'a Sender) -> Self {
        Self {
            updates,
            pending: Vec::new(),
            rejected: Vec::new(),
        }
    }

    async fn interrupted(mut self, session: &mut Session, resend: bool) -> Option<()> {
        session.interrupt(&mut self).await;
        (&mut self).flush().await;
        self.updates
            .boundary(|ack| UiEvent::Interrupted {
                resend,
                rejected: self.rejected,
                ack,
            })
            .await
    }

    async fn ended(mut self, error: Option<crate::agent::Error>) -> Option<()> {
        if matches!(error, Some(crate::agent::Error::UnknownWindow(_))) {
            self.pending.push(UiEvent::WindowUnknown);
        }
        (&mut self).flush().await;
        self.updates
            .boundary(|ack| UiEvent::Ended {
                ack,
                recover_input: error.is_some() || !self.rejected.is_empty(),
                error: error.map(|error| error.to_string()),
                rejected: self.rejected,
            })
            .await
    }
}
impl crate::agent::Reporter for &mut Reporter<'_> {
    fn event(&mut self, event: AgentEvent<'_>) {
        if let AgentEvent::InputRejected(input) = event {
            self.rejected.push(input.clone());
            return;
        }
        let Some(event) = ui_event(event) else {
            return;
        };
        match (self.pending.last_mut(), event) {
            (Some(UiEvent::Text(before)), UiEvent::Text(text))
            | (Some(UiEvent::Reasoning(before)), UiEvent::Reasoning(text))
            | (Some(UiEvent::CompactionText(before)), UiEvent::CompactionText(text)) => {
                before.push_str(&text)
            }
            (_, event) => self.pending.push(event),
        }
    }
    async fn flush(&mut self) {
        if !self.pending.is_empty() {
            let _ = self
                .updates
                .queue
                .send(std::mem::take(&mut self.pending))
                .await;
        }
    }
}

pub(super) enum Driver {
    Running {
        task: tokio::task::JoinHandle<io::Result<()>>,
        control: Control,
    },
    Stopped,
}
impl Driver {
    pub(super) fn new(
        session: Session,
        commands: mpsc::Receiver<Command>,
        updates: Sender,
        state: std::path::PathBuf,
    ) -> Self {
        let control = updates.control.clone();
        Self::Running {
            task: tokio::spawn(drive(session, commands, updates, state)),
            control,
        }
    }
    pub(super) async fn stop(&mut self) -> io::Result<()> {
        let result = match self {
            Self::Running { task, control } => {
                control.quit();
                task.await
            }
            Self::Stopped => return Ok(()),
        };
        *self = Self::Stopped;
        result.map_err(io::Error::other)?
    }
    pub(super) async fn ended(&mut self) -> io::Error {
        let result = match self {
            Self::Running { task, .. } => task.await,
            Self::Stopped => std::future::pending().await,
        };
        *self = Self::Stopped;
        match result {
            Ok(Ok(())) => io::Error::other("agent session ended unexpectedly"),
            Ok(Err(error)) => error,
            Err(error) => io::Error::other(format!("agent session failed: {error}")),
        }
    }
}
impl Drop for Driver {
    fn drop(&mut self) {
        if let Self::Running { task, .. } = self {
            task.abort();
        }
    }
}

#[derive(Default)]
struct Naming {
    attempted: bool,
    task: tokio::task::JoinSet<Option<String>>,
}

enum Work {
    Turn(InputId),
    Compact,
    Wake,
}

impl Work {
    async fn run(
        self,
        session: &mut Session,
        mut report: &mut Reporter<'_>,
        naming: &mut Naming,
    ) -> Option<Result<(), crate::agent::Error>> {
        if !matches!(self, Self::Turn(_)) {
            report.pending.push(UiEvent::Started(None));
            report.flush().await;
        }
        Some(match self {
            Self::Turn(first) => {
                let turn = session.claim(&first)?;
                report
                    .pending
                    .push(UiEvent::Started(Some(turn.submission().id())));
                let result = turn.run(&mut *report).await;
                if result.is_ok()
                    && report.rejected.is_empty()
                    && !std::mem::replace(&mut naming.attempted, true)
                    && let Some(task) = session.suggest_name()
                {
                    naming.task.spawn(task);
                }
                result
            }
            Self::Compact => session.compact(report).await,
            Self::Wake => session.wake(report).await,
        })
    }
}

enum Outcome {
    Interrupt { resend: bool },
    Ended(Option<crate::agent::Error>),
}

async fn drive(
    mut session: Session,
    commands: mpsc::Receiver<Command>,
    updates: Sender,
    state: std::path::PathBuf,
) -> io::Result<()> {
    let mut shutdown = updates.control.signal.subscribe();
    let drive = async {
        session.prewarm(&mut Reporter::new(&updates)).await;
        drive_session(&mut session, commands, updates, state).await;
    };
    tokio::select! {
        biased;
        _ = shutdown.wait_for(|signal| matches!(signal, Some(Signal::Quit))) => {}
        () = drive => {}
    }
    crate::finish_session(&mut session)
        .await
        .map_err(io::Error::other)
}

async fn drive_session(
    session: &mut Session,
    mut commands: mpsc::Receiver<Command>,
    updates: Sender,
    state: std::path::PathBuf,
) {
    let mut control = updates.control.signal.subscribe();
    control.mark_changed();
    let mut naming = Naming::default();
    while let Some(work) = idle(
        session,
        &mut commands,
        &updates,
        &state,
        &mut control,
        &mut naming,
    )
    .await
    {
        if matches!(*control.borrow(), Some(Signal::Quit)) {
            return;
        }
        let mut report = Reporter::new(&updates);
        let outcome = tokio::select! {
            biased;
            _ = control.changed() => match *control.borrow_and_update() {
                Some(Signal::Interrupt { resend }) => Outcome::Interrupt { resend },
                Some(Signal::Quit) | None => return,
            },
            result = work.run(session, &mut report, &mut naming) => match result {
                Some(result) => Outcome::Ended(result.err()),
                None => continue,
            },
            () = reject_while_busy(&mut commands, &updates) => return,
        };
        let applied = match outcome {
            Outcome::Ended(error) => report.ended(error).await,
            Outcome::Interrupt { resend } => report.interrupted(session, resend).await,
        };
        if applied.is_none() {
            return;
        }
    }
}

async fn idle(
    session: &mut Session,
    commands: &mut mpsc::Receiver<Command>,
    updates: &Sender,
    state: &std::path::Path,
    control: &mut tokio::sync::watch::Receiver<Option<Signal>>,
    naming: &mut Naming,
) -> Option<Work> {
    loop {
        let command = tokio::select! {
            biased;
            _ = control.changed() => {
                let signal = *control.borrow_and_update();
                match signal {
                    Some(Signal::Quit) => return None,
                    Some(Signal::Interrupt { resend }) => {
                        Reporter::new(updates).interrupted(session, resend).await?;
                    }
                    None => {}
                }
                continue;
            }
            command = commands.recv() => command?,
            () = session.jobs_ready() => return Some(Work::Wake),
            result = naming.task.join_next(), if !naming.task.is_empty() => {
                if let Some(Ok(Some(title))) = result && session.journal().name().is_none() {
                    let mut report = Reporter::new(updates);
                    let _ = session.rename(&title, &mut report).await;
                    (&mut report).flush().await;
                }
                continue;
            }
        };
        match command {
            Command::StartTurn(first) => return Some(Work::Turn(first)),
            Command::Compact => return Some(Work::Compact),
            Command::Rename(name) => {
                let mut report = Reporter::new(updates);
                match session.rename(&name, &mut report).await {
                    Ok(()) => naming.task.abort_all(),
                    Err(error) => report.pending.push(UiEvent::Notice(error.to_string())),
                }
                (&mut report).flush().await;
            }
            Command::Prefer(change, ticket) => {
                let mut report = Reporter::new(updates);
                let before = session.tool_context().mcp();
                let result = session.prefer(&change, &mut report).await;
                if !Arc::ptr_eq(&before, &session.tool_context().mcp()) {
                    report.pending.push(UiEvent::RegistryReplaced);
                }
                report.pending.push(UiEvent::Preferred(ticket, result));
                (&mut report).flush().await;
            }
            Command::Switch(settings) => switch(session, settings, updates, state).await,
            Command::Messages => {
                let mut report = Reporter::new(updates);
                session.settle_recording(&mut report).await;
                report
                    .pending
                    .push(UiEvent::Messages(session.journal().user_messages()));
                (&mut report).flush().await;
            }
            Command::Rewind(at) => {
                naming.task.abort_all();
                updates.send(rewind(session, at, updates).await).await;
            }
        }
    }
}

async fn switch(
    session: &mut Session,
    settings: Settings,
    updates: &Sender,
    state: &std::path::Path,
) {
    let mut report = Reporter::new(updates);
    if let Err(error) = session.switch(settings.clone(), &mut report).await {
        updates.send(UiEvent::Switched(Err(error))).await;
        return;
    }
    (&mut report).flush().await;
    if let Err(warning) = super::remember(state, &settings).await {
        updates.send(UiEvent::Notice(warning)).await;
    }
    updates.send(UiEvent::Switched(Ok(settings))).await;
}

async fn rewind(session: &mut Session, at: usize, updates: &Sender) -> UiEvent {
    let mut report = Reporter::new(updates);
    let result = session.rewind(at, &mut report).await;
    (&mut report).flush().await;
    match result {
        Ok(text) => {
            let transcript = super::transcript::project_rewind(session).await;
            UiEvent::Rewound(Ok((text, Box::new(transcript), session.accounting())))
        }
        Err(error) => UiEvent::Rewound(Err(error)),
    }
}

async fn reject_while_busy(commands: &mut mpsc::Receiver<Command>, updates: &Sender) {
    while let Some(command) = commands.recv().await {
        if let Some(event) = refused(command) {
            updates.send(event).await;
        }
    }
}

fn refused(command: Command) -> Option<UiEvent> {
    Some(match command {
        Command::StartTurn(_) => return None,
        Command::Rename(_) => UiEvent::Notice("cannot rename during a turn".into()),
        Command::Compact => UiEvent::Notice(
            "cannot compact while the model is running; interrupt it and try again".into(),
        ),
        Command::Rewind(_) => UiEvent::Rewound(Err(
            "cannot rewind while the model is running; interrupt it and try again".into(),
        )),
        Command::Prefer(_, ticket) => UiEvent::Preferred(
            ticket,
            Err("cannot change settings during a turn; Esc cancels the wait".into()),
        ),
        Command::Switch(_) => UiEvent::Switched(Err(
            "cannot switch models while the model is running; interrupt it and try again".into(),
        )),
        Command::Messages => UiEvent::Notice(
            "cannot open rewind while the model is running; interrupt it and try again".into(),
        ),
    })
}

fn ui_event(event: AgentEvent<'_>) -> Option<UiEvent> {
    Some(match event {
        AgentEvent::InputAccepted(input) => UiEvent::Delivering {
            text: input.text.clone(),
            skills: input.skills.clone(),
        },
        AgentEvent::Renamed(name) => UiEvent::Renamed(name.to_owned()),
        AgentEvent::SkillAttached(_) => UiEvent::SkillAttached,
        AgentEvent::Accounting(value) => UiEvent::Accounting(value),
        AgentEvent::ProviderObservation(crate::provider::Observation::Limits(value)) => {
            UiEvent::Limits(value)
        }
        AgentEvent::Review(review) => UiEvent::Review(review.clone()),
        AgentEvent::Media(file) => UiEvent::media(file),
        AgentEvent::Approval(answer) => UiEvent::Approval(answer.clone()),
        AgentEvent::Delta(Delta::MessageBoundary) => UiEvent::MessageBoundary,
        AgentEvent::Delta(Delta::Text(text)) => UiEvent::Text(text.to_owned()),
        AgentEvent::Delta(Delta::Reasoning(text)) => UiEvent::Reasoning(text.to_owned()),
        AgentEvent::Delta(Delta::ToolBytes(bytes)) => UiEvent::ToolBytes(bytes),
        AgentEvent::Delta(Delta::Generating(kind)) => UiEvent::Generating(kind),
        AgentEvent::ToolStarted { call, live } => UiEvent::ToolStarted {
            id: call.id.clone(),
            name: call.name.clone(),
            arguments: call.arguments.clone(),
            live: Some(live),
        },
        AgentEvent::ToolFinished {
            call,
            result,
            text,
            elapsed,
        } => UiEvent::ToolFinished {
            id: call.id.clone(),
            output: text.into(),
            status: if result.is_error {
                Status::Failed
            } else {
                Status::Succeeded
            },
            jobs: result.jobs.clone(),
            elapsed: Some(elapsed),
            diffs: result.diffs.clone(),
        },
        AgentEvent::Compacting => UiEvent::Compacting,
        AgentEvent::CompactingBytes(bytes) => UiEvent::CompactingBytes(bytes),
        AgentEvent::CompactionStage { index, total } => UiEvent::CompactionStage(index, total),
        AgentEvent::CompactionStageDone => UiEvent::CompactionStageDone,
        AgentEvent::CompactionNoop => UiEvent::CompactionNoop,
        AgentEvent::CompactionText(text) => UiEvent::CompactionText(text.to_owned()),
        AgentEvent::Compacted { summary, .. } => UiEvent::Compacted(summary.to_owned()),
        AgentEvent::Responded(_) => UiEvent::Responded,
        AgentEvent::Notification(notification) => UiEvent::Notification(notification.clone()),
        AgentEvent::Steered(text) => UiEvent::Steered(text.to_owned()),
        AgentEvent::InputRejected(_) => return None,
        AgentEvent::RecordingStopped(reason) => UiEvent::RecordingStopped(reason.to_owned()),
        AgentEvent::WaitingForReset { error, delay } => UiEvent::WaitingForReset {
            message: error.to_string(),
            delay,
        },
        AgentEvent::Retrying {
            error,
            delay,
            discarded,
        } => UiEvent::Retrying {
            message: error.to_string(),
            delay,
            discarded,
        },
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn interrupt_before_input_acceptance_only_commits_the_retry() {
        tokio::time::timeout(Duration::from_secs(5), async {
            let dir = crate::tool::test_support::TempDir::new("tui-resend-before-accept");
            let (entered, release) = (
                Arc::new(tokio::sync::Notify::new()),
                Arc::new(tokio::sync::Notify::new()),
            );
            let gates = (entered.clone(), release.clone());
            let mut first = true;
            let (provider, requests) = crate::provider::mock::serve_with(
                dir.path(),
                vec![crate::provider::mock::Reply::text("answer")],
                move |index| {
                    let wait = index.is_none() && std::mem::take(&mut first);
                    let (entered, release) = gates.clone();
                    async move {
                        if wait {
                            entered.notify_one();
                            release.notified().await;
                        }
                    }
                },
            )
            .await;
            let mut session = Session::new_ephemeral(
                reqwest::Client::new(),
                crate::auth::Store::new(dir.path().join("auth.json")),
                Settings {
                    provider,
                    model: "m".into(),
                    reasoning_effort: None,
                },
                crate::preferences::Current::default(),
                crate::tool::test_support::context_with(
                    dir.path(),
                    crate::bart_exe(),
                    crate::tool::Confinement::Unrestricted,
                    1000,
                ),
                "fixture".into(),
            );
            let inbox = session.inbox();
            let (sender, mut events) = channel();
            let control = sender.control.clone();
            let (commands, receiver) = mpsc::channel(4);
            let state = dir.path().join("state.json");
            let task = tokio::spawn(async move {
                drive_session(&mut session, receiver, sender, state).await;
                session.journal().user_messages()
            });

            enqueue(&inbox, &commands, "same prompt".to_owned().into(), true).unwrap();
            entered.notified().await;
            enqueue(&inbox, &commands, "same prompt".to_owned().into(), false).unwrap();
            control.interrupt(true);
            let interrupted = loop {
                let batch = events.recv().await.unwrap();
                let mut interrupted = None;
                for event in batch {
                    match event {
                        UiEvent::Delivering { .. } => {
                            panic!("unaccepted input reached the transcript")
                        }
                        UiEvent::Interrupted {
                            resend: true,
                            ack,
                            rejected,
                        } => {
                            assert!(rejected.is_empty());
                            interrupted = Some(ack);
                        }
                        _ => {}
                    }
                }
                if let Some(ack) = interrupted {
                    break ack;
                }
            };
            assert!(requests.lock().unwrap().is_empty());
            let first = inbox.first().expect("interrupted input must be requeued");
            commands.try_send(Command::StartTurn(first)).unwrap();
            interrupted.send(()).unwrap();
            release.notify_one();

            let mut delivered = Vec::new();
            let mut steered = Vec::new();
            let ended = loop {
                let mut ended = None;
                for event in events.recv().await.unwrap() {
                    match event {
                        UiEvent::Delivering { text, .. } => delivered.push(text),
                        UiEvent::Steered(input) => steered.push(input.text.clone()),
                        UiEvent::Ended { ack, error, .. } => {
                            assert!(error.is_none(), "{error:?}");
                            ended = Some(ack);
                        }
                        _ => {}
                    }
                }
                if let Some(ack) = ended {
                    break ack;
                }
            };
            assert_eq!(delivered, ["same prompt"]);
            assert_eq!(steered, ["same prompt"]);
            control.quit();
            drop(ended);
            let history = task.await.unwrap();
            assert_eq!(history.len(), 2);
            assert!(history.iter().all(|(_, text)| &**text == "same prompt"));
            assert_eq!(requests.lock().unwrap().len(), 1);
        })
        .await
        .unwrap();
    }
}
