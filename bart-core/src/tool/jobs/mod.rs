use std::{
    collections::{HashMap, HashSet},
    sync::{
        Arc, Mutex, MutexGuard,
        atomic::{AtomicU32, Ordering},
    },
};

use futures_util::{StreamExt, stream::FuturesUnordered};
use regex::Regex;
use serde::{Deserialize, Serialize};
use serde_json::Value;

use tokio::sync::Notify;
use tokio_util::sync::CancellationToken;

use crate::history::{Notification, NotificationKind};

mod report;
use report::Finished;

use super::{
    Context,
    output::{CommandOutput, SaveProblem},
    process::Process,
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
    next_id: AtomicU32,
    state: Mutex<State>,
    changed: Notify,
}

#[derive(Default)]
struct State {
    running: HashMap<u32, Running>,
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
            }))
            .collect::<HashSet<_>>()
            .len()
            >= limit
    }
}

enum Pending {
    Plain(Notification),
    Matched {
        id: u32,
        heading: String,
        body: String,
        bytes: usize,
    },
    Finished(Box<Finished>),
}

impl Pending {
    fn render(self, grant: usize) -> Notification {
        match self {
            Self::Plain(note) => note,
            Self::Matched {
                id,
                heading,
                body,
                bytes,
            } => {
                let body = if grant < bytes {
                    bart!(Output, "preview omitted")
                } else {
                    body
                };
                Notification {
                    text: format!("{heading}\n{body}").into(),
                    kind: NotificationKind::JobMatched { id },
                }
            }
            Self::Finished(job) => job.render(grant),
        }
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
        let outside = super::execution::outside(escape, wire.sandbox, wire.reason)?;
        let command = super::execution::Argv::parse(wire.argv)?
            .with_env(wire.env)?
            .with_cwd(wire.cwd)?;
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

struct Running {
    background: bool,
    cancel: CancellationToken,
    command: super::execution::Argv,
    capture: Option<Value>,
    handoff: Option<tokio::sync::oneshot::Sender<Handoff>>,
}

const MATCHED_LINE_BYTES: usize = 200;
const COMBINED_EXCERPT_BYTES: usize = 8 * 1024;

#[derive(Serialize)]
pub(super) struct Started {
    pub(super) id: u32,
    command: String,
}

async fn save_result(
    storage: Arc<super::output::Storage>,
    id: u32,
    result: &super::process::ProgramResult,
) -> Result<(), (SaveProblem, std::io::Error)> {
    let bytes = serde_json::to_vec(result)
        .map_err(|error| (SaveProblem::Other, std::io::Error::other(error)))?;
    tokio::task::spawn_blocking(move || {
        super::output::save_classified(&storage, super::output::Name::JobResult(id), &bytes)
            .map(|_| ())
    })
    .await
    .map_err(|error| (SaveProblem::Other, std::io::Error::other(error)))?
}

fn render_batch(pending: Vec<Pending>) -> Vec<Notification> {
    let mut priority = Vec::new();
    let mut successes = Vec::new();
    for (index, item) in pending.iter().enumerate() {
        match item {
            Pending::Plain(_) => (),
            Pending::Matched { bytes, .. } => priority.push((*bytes, index)),
            Pending::Finished(job) => {
                let group = if job.report.priority || job.result_problem.is_some() {
                    &mut priority
                } else {
                    &mut successes
                };
                group.push((job.report.excerpt.len(), index));
            }
        }
    }
    let mut remaining = COMBINED_EXCERPT_BYTES;
    let mut grants = vec![0; pending.len()];
    for mut group in [priority, successes] {
        group.sort_unstable();
        for (pos, &(need, index)) in group.iter().enumerate() {
            let grant = need.min(remaining / (group.len() - pos));
            grants[index] = grant;
            remaining -= grant;
        }
    }
    pending
        .into_iter()
        .zip(grants)
        .map(|(item, grant)| item.render(grant))
        .collect()
}

fn match_excerpt(line: &str, range: std::ops::Range<usize>, limit: usize) -> (&str, usize, usize) {
    if line.len() <= limit {
        return (line, 0, 0);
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
    let omitted_before = line[..start].chars().count();
    let omitted_after = line[end..].chars().count();
    (&line[start..end], omitted_before, omitted_after)
}

impl Jobs {
    pub fn after(highest: u32) -> Self {
        Self {
            next_id: AtomicU32::new(highest.saturating_add(1)),
            state: Mutex::default(),
            changed: Notify::new(),
        }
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
        let id = self
            .next_id
            .try_update(Ordering::Relaxed, Ordering::Relaxed, |id| id.checked_add(1))
            .map_err(|_| "background job IDs are exhausted; start a new session".to_owned())?;
        let cancel = CancellationToken::new();
        state.running.insert(
            id,
            Running {
                background: false,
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

    pub(super) fn adopt(
        self: &Arc<Self>,
        reservation: Reservation,
        process: Process,
        mut collector: CommandOutput,
        live: &Arc<super::Live>,
        deadline: std::time::Instant,
    ) -> Result<u32, Box<(Reservation, Process, CommandOutput)>> {
        let state = self.state();
        if reservation.cancel.is_cancelled() || std::time::Instant::now() >= deadline {
            return Err(Box::new((reservation, process, collector)));
        }
        let id = reservation.id;
        if collector.link(id).is_err() {
            return Err(Box::new((reservation, process, collector)));
        }
        collector.line(concat!(
            "\n",
            bart!(const Job, "command exited; child process output follows")
        ));
        self.launch(state, reservation, process, collector, live, None);
        Ok(id)
    }

    fn launch(
        self: &Arc<Self>,
        mut state: MutexGuard<'_, State>,
        reservation: Reservation,
        process: Process,
        collector: CommandOutput,
        live: &Arc<super::Live>,
        mut pattern: Option<Regex>,
    ) {
        let id = reservation.id;
        let (send, receive) = tokio::sync::oneshot::channel();
        let job = state.running.get_mut(&id).expect("reserved job slot");
        let command = job.command.clone();
        job.handoff = Some(send);
        job.background = true;
        let [stdout_file, stderr_file, combined_file] = process.saved_streams(&collector);
        job.capture = Some(serde_json::json!({
            "return_code": null, "outcome": null, "timed_out": false, "state": super::process::RUNNING,
            "reference": super::output::CommandName::Job(id).reference(),
            "cleanup_error": null, "retained_job": null,
            "output_file": collector.saved(), "stdout_file": stdout_file, "stderr_file": stderr_file, "combined_file": combined_file,
        }));
        let display = command.display();
        let mut run = live.start(&format!("job {id}: {display}"), &display, Some(id));
        run.progress().file(collector.path());
        let jobs = Arc::downgrade(self);
        let cancel = reservation.cancel.clone();
        let artifacts_storage = Arc::clone(collector.storage());
        tokio::spawn(async move {
            let Some((report, result, completion)) = process
                .finish_watched(
                    receive,
                    collector,
                    run.progress(),
                    |line| {
                        if let Some(jobs) = jobs.upgrade() {
                            jobs.matched(id, &mut pattern, line);
                        }
                    },
                    |outcome| {
                        if let Some(jobs) = jobs.upgrade() {
                            let mut state = jobs.state();
                            state.notifications.push(Pending::Plain(Notification {
                                text: bart!(
                                    Ref,
                                    "job[{id}] command {}; child processes still run",
                                    outcome.label()
                                )
                                .into(),
                                kind: NotificationKind::JobCommandExited {
                                    id,
                                    outcome,
                                    command: command.label(),
                                },
                            }));
                            jobs.changed.notify_waiters();
                        }
                    },
                    cancel,
                )
                .await
            else {
                return;
            };
            let failure = save_result(artifacts_storage, id, &result).await.err();
            completion.finish_live(&result, &mut run, failure.as_ref().map(|(_, error)| error));
            let mut state = reservation.jobs.state();
            if let Some(job) = state.running.remove(&id) {
                state
                    .notifications
                    .push(Pending::Finished(Box::new(Finished {
                        id,
                        command: job.command,
                        status: completion.status(&result),
                        report,
                        result_problem: failure.map(|(problem, _)| problem),
                    })));
            }
            drop(state);
            reservation.jobs.changed.notify_waiters();
        });
    }

    fn matched(&self, id: u32, pattern: &mut Option<Regex>, line: &str) {
        let Some(range) = pattern
            .as_ref()
            .and_then(|regex| regex.find(line))
            .map(|found| found.range())
        else {
            return;
        };
        let Some(regex) = pattern.take() else {
            return;
        };
        let (excerpt, omitted_before, omitted_after) =
            match_excerpt(line, range, MATCHED_LINE_BYTES);
        let before = if omitted_before > 0 {
            format!("[… {} chars] ", crate::tool::thousands(omitted_before))
        } else {
            String::new()
        };
        let after = if omitted_after > 0 {
            format!(" [… {} more chars]", crate::tool::thousands(omitted_after))
        } else {
            String::new()
        };
        self.state().notifications.push(Pending::Matched {
            id,
            heading: bart!(Ref, "job[{id}] matched {:?}", regex.as_str()),
            body: format!("{before}{excerpt}{after}"),
            bytes: excerpt.len(),
        });
        self.changed.notify_waiters();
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
        let collector = CommandOutput::open_job(context.output_budget, &context.artifacts, id)
            .await
            .map_err(|error| {
                let reason = report::storage_reason(SaveProblem::Io(error.kind()));
                format!("job not started; cannot create output log: {reason}")
            })?;
        let process = match Process::spawn_background(&command, context, launch).await {
            Ok(process) => process,
            Err(error) => {
                collector.discard();
                return Err(error);
            }
        };
        self.launch(
            self.state(),
            reservation,
            process,
            collector,
            &context.live,
            pattern,
        );
        Ok(Started {
            id,
            command: command.display(),
        })
    }

    pub(super) async fn snapshot(&self, id: u32, context: &Context) -> Result<Value, String> {
        if let Some(job) = self.state().running.get(&id) {
            return job
                .capture
                .clone()
                .ok_or_else(|| format!("job[{id}] is not ready"));
        }
        let path = context.spill_dir.join(format!("job-{id}.json"));
        tokio::task::spawn_blocking(move || {
            let bytes = crate::persist::read(&path, 64 * 1024)
                .map_err(|_| format!("cannot read job[{id}] result"))?
                .ok_or_else(|| format!("job[{id}] has no retained result; it may be unknown or lost during session shutdown"))?;
            let result: super::process::ProgramResult = serde_json::from_slice(&bytes)
                .map_err(|_| format!("job[{id}] result is incomplete or invalid"))?;
            Ok(result.payload(super::output::CommandName::Job(id)))
        }).await.map_err(|_| format!("cannot retrieve job[{id}] result; outcome unknown"))?
    }

    pub(super) async fn wait(
        &self,
        id: u32,
        timeout: std::time::Duration,
        context: &Context,
    ) -> Result<Value, String> {
        let running = self.state().running.contains_key(&id);
        if running
            && tokio::time::timeout(timeout, self.wait_for(Some(id)))
                .await
                .is_err()
            && self.state().running.contains_key(&id)
        {
            return Err(format!(
                "job[{id}] is still running after {}s; call job[{id}].wait() again to continue waiting",
                timeout.as_secs_f64()
            ));
        }
        self.snapshot(id, context).await
    }

    pub(super) async fn kill(&self, id: u32) -> Result<Option<String>, String> {
        let requested = {
            let state = self.state();
            let Some(job) = state.running.get(&id) else {
                return if id > 0 && id < self.next_id.load(Ordering::Relaxed) {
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
            self.wait_for(Some(id)),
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
            .filter(|(_, job)| job.background && !job.cancel.is_cancelled())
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
            .filter(|job| job.background && !job.cancel.is_cancelled())
            .count()
    }

    #[must_use]
    pub fn any(&self) -> bool {
        let state = self.state();
        !state.running.is_empty() || !state.notifications.is_empty()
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
            .filter(|(_, job)| job.background)
            .map(|(&id, job)| (id, &job.command))
            .collect();
        if active.is_empty() {
            return None;
        }
        active.sort_unstable_by_key(|(id, _)| *id);
        let mut text = String::from("Running:");
        for (id, command) in active {
            use std::fmt::Write as _;
            let _ = write!(text, " job[{id}]");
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
        loop {
            let changed = self.changed.notified();
            tokio::pin!(changed);
            changed.as_mut().enable();
            if !self.state().notifications.is_empty() {
                return;
            }
            changed.await;
        }
    }

    pub fn take_notifications(&self) -> Vec<Notification> {
        let pending = std::mem::take(&mut self.state().notifications);
        render_batch(pending)
    }

    pub fn dismiss_finished(&self, ids: &[u32]) {
        if ids.is_empty() {
            return;
        }
        self.state().notifications.retain(|notice| match notice {
            Pending::Finished(job) => !ids.contains(&job.id),
            Pending::Matched { id, .. }
            | Pending::Plain(Notification {
                kind: NotificationKind::JobCommandExited { id, .. },
                ..
            }) => !ids.contains(id),
            _ => true,
        });
    }

    pub async fn keep_background(&self) -> Result<(), String> {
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
                    self.state().notifications.push(Pending::Plain(Notification {
                        text: bart!(Ref, "job[{id}] kept running after session exit; caller owns cleanup; subsequent stdout/stderr are discarded").into(),
                        kind: NotificationKind::JobDetached { id },
                    }));
                }
                HandoffResult::Finished => {}
                HandoffResult::Failed(reason) => {
                    failure.get_or_insert_with(|| format!("cannot keep job[{id}]: {reason}"));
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
            self.wait_for(None),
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

    async fn wait_for(&self, id: Option<u32>) {
        loop {
            let changed = self.changed.notified();
            tokio::pin!(changed);
            changed.as_mut().enable();
            if !self
                .state()
                .running
                .keys()
                .any(|key| id.is_none_or(|id| *key == id))
            {
                return;
            }
            changed.await;
        }
    }

    fn state(&self) -> MutexGuard<'_, State> {
        self.state.lock().expect(crate::NOT_POISONED)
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
        self.jobs.state().running.remove(&self.id);
        self.jobs.changed.notify_waiters();
    }
}

pub(super) struct CommandCancellation {
    jobs: Arc<Jobs>,
    id: u32,
}
impl CommandCancellation {
    pub(super) fn cancel(self) {
        let state = self.jobs.state();
        if let Some(command) = state.running.get(&self.id) {
            command.cancel.cancel();
        }
    }
}
impl Reservation {
    pub(super) fn cancellation(&self) -> CommandCancellation {
        CommandCancellation {
            jobs: Arc::clone(&self.jobs),
            id: self.id,
        }
    }
}

#[cfg(test)]
mod tests;
