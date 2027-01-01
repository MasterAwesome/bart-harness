use std::{
    collections::{HashMap, HashSet},
    sync::{Arc, Mutex, MutexGuard},
};

use futures_util::{StreamExt, stream::FuturesUnordered};
use regex::Regex;
use serde::{Deserialize, Serialize};
use serde_json::Value;

use tokio::sync::{Notify, watch};
use tokio_util::sync::CancellationToken;

use crate::{
    agent::supervisor::{Notice, swarm::Batch},
    history::{JobOutcome, Notification, NotificationKind},
};

mod report;
use report::{Finished, Pending};

use super::{
    Context,
    output::{CommandOutput, SaveProblem},
    process::{ProgramResult, Scope},
};

const MAX_PROCESSES: usize = 16;
const MAX_OUTSTANDING_JOBS: usize = 2 * MAX_PROCESSES;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Cleanup {
    Settled,
    Unconfirmed,
}

impl Cleanup {
    pub fn notice(self) -> &'static str {
        match self {
            Self::Settled => "background jobs stopped",
            Self::Unconfirmed => "background jobs told to stop, some may remain",
        }
    }
}

pub struct Jobs {
    state: Mutex<State>,
    process_done: Notify,
    reapers: watch::Sender<()>,
    notice_ready: Notify,
}

#[derive(Default)]
struct State {
    next_id: u32,
    running: HashMap<u32, Running>,
    observer: Option<Arc<Notify>>,
    notifications: Vec<Pending>,
}

impl State {
    fn at_capacity(&self, limit: usize) -> bool {
        if self.running.len() + self.notifications.len() < limit {
            return false;
        }
        self.running
            .keys()
            .copied()
            .chain(self.notifications.iter().filter_map(|event| match event {
                Pending::Matched { id, .. } => Some(*id),
                Pending::Finished(job) => Some(job.id),
                Pending::Plain(note) => note.terminal_job(),
                Pending::Agent(_) => None,
            }))
            .collect::<HashSet<_>>()
            .len()
            >= limit
    }
}

pub(super) struct Request {
    command: super::execution::Argv,
    pattern: Option<Regex>,
    pub(super) outside: Option<String>,
}

impl Request {
    pub(super) fn parse(arguments: Value, escape: super::Escape) -> Result<Self, String> {
        #[derive(Deserialize)]
        #[serde(deny_unknown_fields)]
        struct Wire {
            argv: Vec<String>,
            notify: Option<String>,
            #[serde(default)]
            env: std::collections::BTreeMap<String, String>,
            cwd: Option<String>,
            #[serde(default = "super::execution::sandbox_default")]
            sandbox: bool,
            reason: Option<String>,
        }
        let wire: Wire = serde_json::from_value(arguments)
            .map_err(|error| format!("invalid bg_run request: {error}"))?;
        let (command, outside) = super::execution::Argv::validated(
            wire.argv,
            wire.env,
            wire.cwd,
            escape,
            wire.sandbox,
            wire.reason,
        )?;
        let pattern = wire.notify.map(|pattern| {
            if pattern.len() > super::execution::COMMAND_BYTES {
                return Err("notify pattern must be at most 32 KiB".to_owned());
            }
            Regex::new(&pattern).map_err(|error| format!("invalid notify regex: {error}; use Rust regex syntax (no look-around or backreferences)"))
        }).transpose()?;
        Ok(Self {
            command,
            pattern,
            outside,
        })
    }

    pub(super) fn review_label(&self) -> String {
        self.command.review_label()
    }
}

pub(super) enum HandoffResult {
    Detached,
    Finished,
    Failed(String),
}

pub(super) type Handoff = tokio::sync::oneshot::Sender<HandoffResult>;
const HANDOFF_TIMEOUT: std::time::Duration = crate::supervise::CLEANUP.saturating_mul(2);

pub(super) struct Capture {
    pub(super) output: crate::history::SavedArtifact,
    pub(super) streams: [super::output::SavedStream; 3],
}

pub(super) enum Snapshot {
    Running(Arc<Capture>),
    Finished(Box<ProgramResult>),
}

struct Running {
    cancel: CancellationToken,
    command: super::execution::Argv,
    capture: Option<Arc<Capture>>,
    handoff: Option<tokio::sync::oneshot::Sender<Handoff>>,
}

const MATCHED_LINE_BYTES: usize = 200;
const COMBINED_EXCERPT_BYTES: usize = 8 * 1024;

#[derive(Serialize)]
pub(super) struct Started {
    pub(super) id: u32,
    command: String,
}

fn match_excerpt(line: &str, range: std::ops::Range<usize>, limit: usize) -> &str {
    if line.len() <= limit {
        return line;
    }
    let (start, end) = if range.end <= limit {
        (0, line.floor_char_boundary(limit))
    } else if range.len() <= limit {
        let extra = limit - range.len();
        let mut start = range.start.saturating_sub(extra / 2);
        let mut end = (start + limit).min(line.len());
        if end == line.len() {
            start = end.saturating_sub(limit);
        }
        start = line.ceil_char_boundary(start).min(range.start);
        end = line.floor_char_boundary(end).max(range.end);
        (start, end)
    } else {
        (range.start, line.floor_char_boundary(range.start + limit))
    };
    &line[start..end]
}

impl super::Context {
    pub(super) async fn spawn(
        &self,
        command: &mut crate::child::Prepared,
    ) -> std::io::Result<crate::child::Owner> {
        command.sink.clone_from(&self.sink);
        crate::child::Owner::spawn_tracked(command, Some(self.jobs.reapers.clone())).await
    }
}

impl Jobs {
    pub fn after(highest: u32) -> Self {
        Self {
            state: Mutex::new(State {
                next_id: highest.saturating_add(1),
                ..State::default()
            }),
            process_done: Notify::new(),
            reapers: watch::channel(()).0,
            notice_ready: Notify::new(),
        }
    }

    pub(crate) fn observe(&self, changed: Arc<Notify>) {
        self.state().observer = Some(changed);
    }

    pub(super) fn reserve(
        self: &Arc<Self>,
        command: &super::execution::Argv,
    ) -> Result<Reservation, String> {
        self.reserve_with_limit(command, MAX_OUTSTANDING_JOBS + MAX_PROCESSES)
    }

    fn reserve_with_limit(
        self: &Arc<Self>,
        command: &super::execution::Argv,
        backlog_limit: usize,
    ) -> Result<Reservation, String> {
        let mut state = self.state();
        if state.running.len() >= MAX_PROCESSES {
            return Err(format!(
                "{MAX_PROCESSES} background jobs are running; stop one or wait before starting more"
            ));
        }
        if state.at_capacity(backlog_limit) {
            return Err(
                "job reports are waiting; finish this cell before starting more commands".into(),
            );
        }
        let id = state.next_id;
        state.next_id = id
            .checked_add(1)
            .ok_or("background job IDs are exhausted; start a new session")?;
        let cancel = CancellationToken::new();
        state.running.insert(
            id,
            Running {
                cancel: cancel.clone(),
                command: command.clone(),
                capture: None,
                handoff: None,
            },
        );
        Ok(Reservation {
            jobs: Arc::clone(self),
            id,
            cancel,
        })
    }

    pub(super) async fn start_command(
        self: &Arc<Self>,
        request: Request,
        context: &Context,
        launch: super::process::Launch,
    ) -> Result<Started, String> {
        let Request {
            command, pattern, ..
        } = request;
        let reservation = self.reserve_with_limit(&command, MAX_OUTSTANDING_JOBS)?;
        let id = reservation.id;
        let mut collector = CommandOutput::open_job(context.output_budget, &context.artifacts, id)
            .await
            .map_err(|error| {
                let reason = report::storage_reason(SaveProblem::Io(error.kind()));
                format!("job not started; cannot create output log: {reason}")
            })?;
        let process = match Scope::spawn(&command, context, launch).await {
            Ok(process) => process,
            Err(error) => {
                collector.discard();
                return Err(error);
            }
        };
        let background = reservation
            .background(&process, &mut collector, None)
            .map_err(|_| "job reservation no longer active")?;
        Ok(background.launch(process, collector, &context.live, pattern))
    }

    pub(super) async fn snapshot(&self, id: u32, context: &Context) -> Result<Snapshot, String> {
        if let Some(job) = self.state().running.get(&id) {
            return job
                .capture
                .clone()
                .map(Snapshot::Running)
                .ok_or_else(|| format!("bart.jobs[{id}] is not ready"));
        }
        Self::read_result(id, context).await.map(Snapshot::Finished)
    }

    pub(super) async fn wait(
        &self,
        id: u32,
        timeout: std::time::Duration,
        context: &Context,
    ) -> Result<Box<ProgramResult>, String> {
        if tokio::time::timeout(timeout, self.wait_for(id))
            .await
            .is_err()
            && self.state().running.contains_key(&id)
        {
            return Err(format!(
                "bart.jobs[{id}] is still running after {}s; call bart.jobs[{id}].wait() again to continue waiting",
                timeout.as_secs_f64()
            ));
        }
        Self::read_result(id, context).await
    }

    async fn read_result(id: u32, context: &Context) -> Result<Box<ProgramResult>, String> {
        let path = context.spill_dir.join(format!("job-{id}.json"));
        tokio::task::spawn_blocking(move || {
            let bytes = crate::persist::read(&path, 64 * 1024)
                .map_err(|_| format!("cannot read bart.jobs[{id}] result"))?
                .ok_or_else(|| format!("bart.jobs[{id}] has no retained result; it may be unknown or lost during session shutdown"))?;
            serde_json::from_slice(&bytes)
                .map_err(|_| format!("bart.jobs[{id}] result is incomplete or invalid"))
        }).await.map_err(|_| format!("cannot retrieve bart.jobs[{id}] result; outcome unknown"))?
    }

    pub(super) async fn kill(&self, id: u32) -> Result<Option<String>, String> {
        let requested = {
            let state = self.state();
            let Some(job) = state.running.get(&id) else {
                return if id > 0 && id < state.next_id {
                    Ok(None)
                } else {
                    Err(format!("no job {id}"))
                };
            };
            let requested = !job.cancel.is_cancelled();
            job.cancel.cancel();
            requested
        };
        tokio::time::timeout(
            crate::supervise::CLEANUP + std::time::Duration::from_secs(2),
            self.wait_for(id),
        )
        .await
        .map_err(|_| format!("job {id} cleanup deadline exceeded; descendants may remain"))?;
        Ok(requested.then(|| format!("cancellation requested for job {id}; effects unknown")))
    }

    pub fn running_ids(&self) -> Vec<u32> {
        let state = self.state();
        let mut ids: Vec<u32> = state
            .running
            .iter()
            .filter(|(_, job)| job.capture.is_some() && !job.cancel.is_cancelled())
            .map(|(id, _)| *id)
            .collect();
        ids.sort_unstable();
        ids
    }

    pub fn running_count(&self) -> usize {
        let state = self.state();
        state
            .running
            .values()
            .filter(|job| job.capture.is_some() && !job.cancel.is_cancelled())
            .count()
    }

    #[must_use]
    pub fn any(&self) -> bool {
        let state = self.state();
        !state.running.is_empty() || !state.notifications.is_empty()
    }

    #[must_use]
    pub(crate) fn agent_wake(&self) -> bool {
        self.state()
            .notifications
            .iter()
            .any(|item| matches!(item, Pending::Agent(_)))
    }

    #[must_use]
    pub fn has_notifications(&self) -> bool {
        !self.state().notifications.is_empty()
    }

    pub(crate) fn inventory(&self) -> Option<String> {
        let state = self.state();
        let mut active: Vec<_> = state
            .running
            .iter()
            .filter(|(_, job)| job.capture.is_some())
            .map(|(&id, job)| (id, &job.command))
            .collect();
        if active.is_empty() {
            return None;
        }
        active.sort_unstable_by_key(|(id, _)| *id);
        let mut text = String::from("Running:");
        for (id, command) in active {
            use std::fmt::Write as _;
            let _ = write!(text, " bart.jobs[{id}]");
            if let Some(label) = command
                .args()
                .first()
                .and_then(|arg| std::path::Path::new(arg).file_name())
                .and_then(|name| name.to_str())
                .filter(|name| {
                    name.len() <= 20
                        && name
                            .bytes()
                            .all(|b| b.is_ascii_alphanumeric() || b"-_.+".contains(&b))
                })
            {
                let _ = write!(text, " {label}");
            }
        }
        Some(text)
    }

    pub async fn wake_ready(&self) {
        self.wait_while(&self.notice_ready, |state| state.notifications.is_empty())
            .await;
    }

    fn notify(&self, notice: Pending) {
        self.state().notifications.push(notice);
        self.notice_ready.notify_waiters();
    }

    pub(crate) fn post(&self, notice: Notice) {
        self.notify(Pending::Agent(notice));
    }

    pub(crate) fn take_swarm_batch(&self) -> Option<Batch> {
        let mut state = self.state();
        let index = state
            .notifications
            .iter()
            .position(|item| matches!(item, Pending::Agent(Notice::SwarmFinished(_))))?;
        match state.notifications.remove(index) {
            Pending::Agent(Notice::SwarmFinished(completion)) => Some(completion),
            _ => None,
        }
    }

    pub(crate) fn dismiss_notifications(&self) {
        self.state().notifications.clear();
    }

    pub fn take_notifications(&self) -> Vec<Notification> {
        let pending = std::mem::take(&mut self.state().notifications);
        report::render_batch(pending)
    }

    pub fn dismiss_finished(&self, ids: &[u32]) {
        if ids.is_empty() {
            return;
        }
        self.state().notifications.retain(|notice| match notice {
            Pending::Finished(job) => !ids.contains(&job.id),
            Pending::Matched { id, .. }
            | Pending::Plain(Notification {
                kind:
                    NotificationKind::JobCommandExited { id, .. }
                    | NotificationKind::JobFinished { id, .. },
                ..
            }) => !ids.contains(id),
            _ => true,
        });
    }

    pub(crate) async fn keep_background(&self) -> Result<(), String> {
        let pending: Vec<_> = self
            .state()
            .running
            .iter_mut()
            .filter_map(|(&id, job)| job.handoff.take().map(|send| (id, send)))
            .collect();
        let deadline = tokio::time::Instant::now() + HANDOFF_TIMEOUT;
        let mut replies = FuturesUnordered::new();
        for (id, send) in pending {
            let (reply, received) = tokio::sync::oneshot::channel();
            if send.send(reply).is_ok() {
                replies
                    .push(async move { (id, tokio::time::timeout_at(deadline, received).await) });
            }
        }
        let mut failure = None;
        while let Some((id, result)) = replies.next().await {
            let result = match result {
                Ok(Ok(result)) => result,
                Ok(Err(_)) => {
                    HandoffResult::Failed("collector closed without a handoff result".into())
                }
                Err(_) => HandoffResult::Failed("handoff timed out".into()),
            };
            match result {
                HandoffResult::Detached => {
                    self.notify(Pending::Plain(Notification {
                        text: format!(r#"<job id="{id}" state="detached">caller owns cleanup; subsequent stdout/stderr are discarded</job>"#).into(),
                        kind: NotificationKind::JobDetached { id },
                    }));
                }
                HandoffResult::Finished => {}
                HandoffResult::Failed(reason) => {
                    failure.get_or_insert_with(|| format!("cannot keep bart.jobs[{id}]: {reason}"));
                }
            }
        }
        if let Some(error) = failure {
            return Err(error);
        }
        match self.settled().await {
            Cleanup::Settled => Ok(()),
            Cleanup::Unconfirmed => {
                Err("job cleanup deadline exceeded; descendants may remain".into())
            }
        }
    }

    pub fn stop_all(&self) {
        let state = self.state();
        for job in state.running.values() {
            job.cancel.cancel();
        }
    }

    pub async fn settled(&self) -> Cleanup {
        if tokio::time::timeout(
            crate::supervise::CLEANUP + std::time::Duration::from_secs(2),
            async {
                self.wait_all().await;
                self.reapers.closed().await;
            },
        )
        .await
        .is_err()
        {
            Cleanup::Unconfirmed
        } else {
            Cleanup::Settled
        }
    }

    #[cfg(any(test, feature = "test-support"))]
    pub fn hold_for_test(self: &Arc<Self>) -> impl Drop + use<> {
        self.reserve(&super::execution::Argv::parse(vec!["held-job".into()]).unwrap())
            .unwrap()
    }

    pub(crate) async fn wait_all(&self) {
        self.wait_while(&self.process_done, |state| !state.running.is_empty())
            .await;
    }

    async fn wait_for(&self, id: u32) {
        self.wait_while(&self.process_done, |state| state.running.contains_key(&id))
            .await;
    }

    async fn wait_while(&self, signal: &Notify, pending: impl Fn(&State) -> bool) {
        loop {
            let changed = signal.notified();
            tokio::pin!(changed);
            changed.as_mut().enable();
            if !pending(&self.state()) {
                return;
            }
            changed.await;
        }
    }

    fn state(&self) -> MutexGuard<'_, State> {
        self.state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }
}

impl Drop for Jobs {
    fn drop(&mut self) {
        self.stop_all();
    }
}

pub(super) struct Reservation {
    jobs: Arc<Jobs>,
    pub(super) id: u32,
    pub(super) cancel: CancellationToken,
}
impl Drop for Reservation {
    fn drop(&mut self) {
        let mut state = self.jobs.state();
        state.running.remove(&self.id);
        if let Some(observer) = &state.observer {
            observer.notify_one();
        }
        drop(state);
        self.jobs.process_done.notify_waiters();
    }
}

pub(super) struct Background {
    reservation: Reservation,
    display: String,
    handoff: tokio::sync::oneshot::Receiver<Handoff>,
    capture: Arc<Capture>,
}

impl Background {
    pub(super) fn launch(
        self,
        process: Scope,
        collector: CommandOutput,
        live: &Arc<super::Live>,
        pattern: Option<Regex>,
    ) -> Started {
        let Self {
            reservation,
            display,
            handoff: receive,
            capture,
        } = self;
        let id = reservation.id;
        let title = format!("job {id}: {}", display.replace('\n', " ⏎ "));
        let mut run = live.start(&title, &display, Some(id));
        run.progress().file(collector.path());
        tokio::spawn(async move {
            if let Err(error) = process
                .run_job(
                    receive,
                    collector,
                    &mut run,
                    &reservation,
                    Watch::new(pattern),
                )
                .await
            {
                use crate::history::{ArtifactOmission, Completeness};
                run.result(&error);
                run.finish(super::Status::Failed);
                let mut capture = capture.output.clone();
                capture.completeness =
                    Completeness::Incomplete(ArtifactOmission::CaptureFailed(error.clone()));
                let outcome = JobOutcome::Unknown;
                let attrs = super::output::CommandName::Job(id).attributes(outcome);
                reservation.finish(|job| {
                    Pending::Plain(Notification {
                        text: format!("<job {attrs}>\n{}\n</job>", crate::xml::text(&error)).into(),
                        kind: NotificationKind::JobFinished {
                            id,
                            outcome,
                            command: job.command.label(),
                            capture,
                        },
                    })
                });
            }
        });
        Started {
            id,
            command: display,
        }
    }
}

impl Reservation {
    pub(super) fn completed(
        &self,
        status: super::process::JobStatus,
        report: super::output::JobReport,
        result_problem: Option<SaveProblem>,
    ) {
        self.finish(|job| {
            Pending::Finished(Box::new(Finished {
                id: self.id,
                command: job.command,
                status,
                report,
                result_problem,
            }))
        });
    }

    fn finish(&self, notice: impl FnOnce(Running) -> Pending) {
        let mut state = self.jobs.state();
        if let Some(job) = state.running.remove(&self.id) {
            state.notifications.push(notice(job));
        }
        drop(state);
        self.jobs.notice_ready.notify_waiters();
    }

    pub(super) fn background(
        self,
        process: &Scope,
        collector: &mut CommandOutput,
        deadline: Option<std::time::Instant>,
    ) -> Result<Background, Self> {
        let mut state = self.jobs.state();
        let Some(job) = state.running.get_mut(&self.id) else {
            drop(state);
            return Err(self);
        };
        if let Some(deadline) = deadline
            && (self.cancel.is_cancelled()
                || std::time::Instant::now() >= deadline
                || collector.link(self.id).is_err())
        {
            drop(state);
            return Err(self);
        }
        let display = job.command.display();
        let (send, handoff) = tokio::sync::oneshot::channel();
        job.handoff = Some(send);
        let capture = Arc::new(Capture {
            output: collector.saved(),
            streams: process.saved_streams(collector),
        });
        job.capture = Some(capture.clone());
        if let Some(observer) = &state.observer {
            observer.notify_one();
        }
        drop(state);
        Ok(Background {
            reservation: self,
            display,
            handoff,
            capture,
        })
    }

    pub(super) fn command_exited(&self, outcome: JobOutcome) {
        let id = self.id;
        let mut state = self.jobs.state();
        let Some(command) = state.running.get(&id).map(|job| job.command.label()) else {
            return;
        };
        state.notifications.push(Pending::Plain(Notification {
            text: format!(
                r#"<job id="{id}" state="running">command {}; child processes still run</job>"#,
                outcome.label()
            )
            .into(),
            kind: NotificationKind::JobCommandExited {
                id,
                outcome,
                command,
            },
        }));
        self.jobs.notice_ready.notify_waiters();
    }
}

#[derive(Default)]
pub(super) enum Watch {
    #[default]
    Off,
    Waiting(Regex),
    Matched {
        body: String,
        partial: bool,
    },
}

impl Watch {
    fn new(pattern: Option<Regex>) -> Self {
        pattern.map_or(Self::Off, Self::Waiting)
    }

    pub(super) fn observe(&mut self, line: &str) {
        if let Self::Waiting(pattern) = self
            && let Some(found) = pattern.find(line)
        {
            let excerpt = match_excerpt(line, found.range(), MATCHED_LINE_BYTES);
            *self = Self::Matched {
                body: excerpt.to_owned(),
                partial: excerpt.len() != line.len(),
            };
        }
    }

    pub(super) fn publish(&mut self, reservation: &Reservation) {
        if let Self::Matched { body, partial } = self {
            reservation.jobs.notify(Pending::Matched {
                id: reservation.id,
                body: std::mem::take(body),
                partial: *partial,
            });
            *self = Self::Off;
        }
    }
}

#[cfg(test)]
mod tests;
