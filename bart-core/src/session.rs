use crate::{
    agent::{self, HeldInput, Inbox, Input, InputId, RejectedInput, Session, Settings, Submission},
    preferences::Change,
};
use std::{
    io,
    sync::{Arc, Mutex},
};
use tokio::sync::{OwnedSemaphorePermit, Semaphore, mpsc, oneshot, watch};
use tokio_util::sync::CancellationToken;

mod engine;
mod events;
pub use agent::Delivery;
use engine::{Source, drive_session};
pub use events::{Event, PreferenceResult, Receiver, Snapshot};
use events::{Events, Report};

#[cfg(test)]
mod tests;

#[derive(Debug)]
pub enum Command {
    Compact,
    Rename(String),
    Switch(Settings),
    Messages,
    Rewind(usize),
}

#[derive(Debug, PartialEq, Eq)]
pub enum Error {
    Closed,
    Full,
    Busy,
    Start(Box<crate::runtime::StartError>),
    Failed(String),
}

impl std::fmt::Display for Error {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            Self::Closed => "the session is not running",
            Self::Full => "the session command queue is full",
            Self::Busy => "this operation requires an idle session",
            Self::Start(error) => return error.fmt(f),
            Self::Failed(reason) => reason,
        })
    }
}

impl std::error::Error for Error {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Start(error) => Some(error.as_ref()),
            _ => None,
        }
    }
}

#[derive(Debug)]
pub struct RejectedCommand {
    pub command: Command,
    pub reason: Error,
}

type Reply<T> = oneshot::Sender<Result<T, Error>>;

enum Control {
    Command(Command),
    Fork(Box<agent::SessionPlan>, Reply<Session>),
    Prefer(Change, Reply<Option<String>>),
}

pub(crate) enum Incoming {
    Turn(HeldInput),
    Interrupt(bool),
    Control(Envelope),
}

pub(crate) struct Envelope {
    control: Control,
    slot: OwnedSemaphorePermit,
}

impl Envelope {
    pub(crate) fn is_switch(&self) -> bool {
        matches!(self.control, Control::Command(Command::Switch(_)))
    }

    pub(crate) fn is_compact(&self) -> bool {
        matches!(self.control, Control::Command(Command::Compact))
    }
}

struct Lifetime {
    quit: CancellationToken,
    closed: CancellationToken,
}

#[derive(Default, Clone)]
pub(crate) struct Drivers(Arc<Mutex<std::collections::HashMap<Arc<str>, Lifetime>>>);

impl Drivers {
    pub(crate) fn register(
        &self,
        id: Arc<str>,
        quit: CancellationToken,
        closed: CancellationToken,
    ) {
        let mut drivers = self
            .0
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        drivers.retain(|_, driver| !driver.closed.is_cancelled());
        drivers.insert(id, Lifetime { quit, closed });
    }

    pub(crate) async fn settle(&self, id: Option<&str>) {
        let closing: Vec<_> = self
            .0
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .iter()
            .filter(|(key, driver)| {
                id.is_none_or(|id| key.as_ref() == id) && driver.quit.is_cancelled()
            })
            .map(|(_, driver)| driver.closed.clone())
            .collect();
        for closed in closing {
            closed.cancelled().await;
        }
    }
}

const MAX_COMMANDS: usize = 96;

#[derive(Clone)]
pub struct Handle {
    inbox: Inbox,
    commands: Arc<Semaphore>,
    requests: Arc<Semaphore>,
    state: agent::View,
    quit: CancellationToken,
    closed: CancellationToken,
    interrupt: watch::Sender<bool>,
}

impl Handle {
    fn running(&self) -> Result<(), Error> {
        if self.quit.is_cancelled() || self.closed.is_cancelled() {
            return Err(Error::Closed);
        }
        Ok(())
    }

    #[must_use]
    pub fn state(&self) -> &agent::View {
        &self.state
    }

    pub fn submit(&self, input: Input, delivery: Delivery) -> Result<Submission, RejectedInput> {
        if self.running().is_err() {
            return Err(input.reject(agent::InputError::Closed));
        }
        self.inbox.submit(input, delivery)
    }

    #[must_use]
    pub fn withdraw(&self, id: &InputId) -> bool {
        self.inbox.withdraw(id)
    }

    #[must_use]
    pub fn pending(&self) -> Vec<Submission> {
        self.inbox.pending()
    }

    pub fn send(&self, command: Command) -> Result<(), RejectedCommand> {
        let slot = self.running().and_then(|()| {
            self.commands
                .clone()
                .try_acquire_owned()
                .map_err(|_| Error::Full)
        });
        let slot = match slot {
            Ok(slot) => slot,
            Err(reason) => return Err(RejectedCommand { command, reason }),
        };
        self.inbox
            .control(command, |command| Envelope {
                control: Control::Command(command),
                slot,
            })
            .map_err(|command| RejectedCommand {
                command,
                reason: Error::Closed,
            })
    }

    async fn request<T>(&self, make: impl FnOnce(Reply<T>) -> Control) -> Result<T, Error> {
        let slot = tokio::select! {
            biased;
            () = self.quit.cancelled() => return Err(Error::Closed),
            () = self.closed.cancelled() => return Err(Error::Closed),
            slot = self.requests.clone().acquire_owned() => slot.map_err(|_| Error::Closed)?,
        };
        let (tx, rx) = oneshot::channel();
        self.inbox
            .control(tx, |tx| Envelope {
                control: make(tx),
                slot,
            })
            .map_err(|_| Error::Closed)?;
        tokio::select! {
            biased;
            result = rx => result.map_err(|_| Error::Closed)?,
            () = self.quit.cancelled() => Err(Error::Closed),
            () = self.closed.cancelled() => Err(Error::Closed),
        }
    }

    pub async fn fork(&self, plan: agent::SessionPlan) -> Result<Session, Error> {
        self.request(|reply| Control::Fork(Box::new(plan), reply))
            .await
    }

    pub async fn prefer(&self, change: Change) -> PreferenceResult {
        if change.live() {
            self.running()?;
            return self
                .state
                .settings
                .prefer(&change)
                .await
                .map_err(Error::Failed);
        }
        self.request(|reply| Control::Prefer(change, reply)).await
    }

    pub async fn closed(&self) {
        self.closed.cancelled().await;
    }

    pub fn cancel_switch(&self) {
        self.inbox.cancel_switch();
    }

    pub fn interrupt(&self, resend: bool) {
        self.inbox.interrupt(resend, &self.interrupt);
    }
}

#[must_use = "retain the session driver and await stop() before reopening the session"]
pub struct Driver {
    task: Option<tokio::task::JoinHandle<agent::Finish>>,
    quit: CancellationToken,
}

impl Driver {
    pub fn stopped() -> Self {
        Self {
            task: None,
            quit: CancellationToken::new(),
        }
    }

    pub async fn stop(&mut self) -> io::Result<agent::Finish> {
        self.quit.cancel();
        let Some(task) = &mut self.task else {
            return Ok(agent::Finish::default());
        };
        let result = task.await;
        self.task = None;
        result.map_err(io::Error::other)
    }

    pub async fn ended(&mut self) -> io::Error {
        let Some(task) = &mut self.task else {
            return std::future::pending().await;
        };
        let result = task.await;
        self.task = None;
        match result {
            Ok(finish) => io::Error::other(
                finish
                    .cleanup_error
                    .or(finish.recording_notice)
                    .unwrap_or_else(|| "agent session ended unexpectedly".into()),
            ),
            Err(error) => io::Error::other(format!("agent session failed: {error}")),
        }
    }
}

impl Drop for Driver {
    fn drop(&mut self) {
        self.quit.cancel();
    }
}

fn connect(
    session: &Session,
    quit: CancellationToken,
    closed: CancellationToken,
) -> (Handle, watch::Receiver<bool>) {
    let (interrupt, signal) = watch::channel(false);
    let handle = Handle {
        quit,
        closed,
        interrupt,
        inbox: session.inbox(),
        state: session.view(),
        commands: Arc::new(Semaphore::new(MAX_COMMANDS)),
        requests: Arc::new(Semaphore::new(MAX_COMMANDS)),
    };
    (handle, signal)
}

pub fn spawn(mut session: Session) -> (Driver, Handle, Receiver) {
    session.interactive();
    let (queue, events) = Events::channel();
    let quit = CancellationToken::new();
    let closed = CancellationToken::new();
    let (handle, signal) = connect(&session, quit.clone(), closed.clone());
    session.track_driver(quit.clone(), closed.clone());
    let guard = closed.drop_guard();
    let stop = quit.clone();
    let task = tokio::spawn(async move {
        let drive = async {
            let mut report = Report::interactive(&queue);
            session.prewarm(&mut report).await;
            drive_session(
                &mut session,
                Source::Interactive(&queue),
                Some(signal),
                &mut report,
            )
            .await
        };
        tokio::select! {
            biased;
            () = stop.cancelled() => {}
            () = queue.closed() => {}
            _ = drive => {}
        }
        stop.cancel();
        session.inbox().close();
        let finish = session.finish().await;
        drop(session);
        drop(guard);
        finish
    });
    (
        Driver {
            task: Some(task),
            quit,
        },
        handle,
        events,
    )
}

#[must_use]
pub fn empty_receiver() -> Receiver {
    Events::channel().1
}

pub trait Script: Send {
    fn next(&mut self) -> impl Future<Output = Result<Option<Request>, String>> + Send;
    fn rejected(&mut self, request: Cause, reason: &str) -> Result<(), String>;
}

pub enum Request {
    User(Input),
    Compact,
    Interrupt,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, serde::Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Cause {
    User,
    Compact,
    Job,
    Agent,
}

#[derive(Debug)]
pub enum Completion {
    Completed,
    Failed(agent::Error),
    Interrupted,
}

pub enum Update<'a> {
    Started(Cause),
    Event(agent::Event<'a>),
    Done {
        outcome: Completion,
        jobs_running: Vec<u32>,
        agents_active: usize,
    },
}

pub async fn script(
    session: &mut Session,
    script: &mut impl Script,
    mut update: impl FnMut(Update<'_>) -> Result<(), String> + Send,
) -> Result<(), String> {
    let _pending = scopeguard::guard(session.inbox(), |inbox| drop(inbox.take()));
    let failed = tokio::sync::Notify::new();
    let source = Source::Script {
        reader: script,
        failed: &failed,
    };
    let mut report = Report::script(&mut update, &failed);
    let result = drive_session(session, source, None, &mut report).await;
    if result.is_err() {
        session.interrupt(|_: agent::Event<'_>| {}).await;
    }
    result
}
