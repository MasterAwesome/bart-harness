use std::{
    ops::ControlFlow,
    pin::pin,
    process::Stdio,
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    time::Duration,
};

use tokio::{
    io::BufReader,
    process::ChildStderr,
    sync::{Mutex, OwnedMutexGuard},
    time,
};

use super::{
    Arguments, CANCELLED, CellReview, INTERRUPTED,
    capture::Capture,
    helper_configuration,
    helpers::{Work, finish, prepare},
    jsonl,
    protocol::{Helper, HostMessage, PythonMessage},
    transport::{CellOutput, Channel, Exchange, transition},
};
use crate::tool::{Context, Run, output::CellFiles};

const HARNESS: &str = include_str!("harness.py");

const INTERRUPT_GRACE: Duration = Duration::from_secs(3);

#[derive(Default)]
pub(in crate::tool) struct Interpreter {
    slot: Arc<Mutex<Slot>>,
    stopped: Arc<AtomicBool>,
    reset: AtomicBool,
}

#[derive(Default)]
pub(super) struct Slot {
    state: State,
}

#[derive(Default)]
enum State {
    #[default]
    Empty,
    Stopped(&'static str),
    Ready(Box<Running>),
    Waiting(Box<Running>, Busy),
    Interrupting(Box<Running>, Box<Capture>),
    Settled(Option<Box<Running>>, Outcome),
}

const LOST: &str = "interpreter had stopped; earlier Python state is gone";
const REWOUND: &str = "interpreter reset; earlier Python state is gone";

impl Interpreter {
    pub(in crate::tool) fn unused(&self) -> bool {
        self.slot
            .try_lock()
            .is_ok_and(|slot| matches!(slot.state, State::Empty))
    }

    pub(in crate::tool) fn inventory(&self) -> String {
        self.with_inventory(|cell, value| format!(
            "Python namespace at the last settled cell {cell:?} (not restored state; background mutations may occur): {value}"
        ))
    }

    pub(in crate::tool) fn snapshot(&self) -> String {
        self.with_inventory(|cell, value| {
            let mut text = format!("Python live at bart.cells[{cell}].");
            let Some(bindings) = value["bindings"].as_array() else {
                return format!("{text} Inventory unavailable.");
            };
            let mut left = 2_000;
            let mut omitted = value["omitted"].as_u64().unwrap_or_default() > 0;
            for entry in bindings {
                let (Some(name), Some(kind)) = (entry["name"].as_str(), entry["kind"].as_str())
                else {
                    continue;
                };
                if kind == "module"
                    || name.len() > 40
                    || kind.len() > 16
                    || !name
                        .chars()
                        .chain(kind.chars())
                        .all(|c| c.is_alphanumeric() || c == '_')
                {
                    continue;
                }
                let mut item = format!("{name}:{kind}");
                if kind == "function"
                    && let Some(cell) = entry["source"]
                        .as_str()
                        .and_then(|s| s.strip_prefix("bart.cells["))
                        .and_then(|s| s.strip_suffix("].code"))
                        .and_then(|s| s.parse::<u64>().ok())
                {
                    use std::fmt::Write as _;
                    let _ = write!(item, "@bart.cells[{cell}]");
                }
                let size = item.chars().count() + 2;
                if size > left {
                    omitted = true;
                    break;
                }
                text.push_str(if left == 2_000 { "\n" } else { ", " });
                text.push_str(&item);
                left -= size;
            }
            if omitted {
                text.push_str("; other bindings omitted");
            }
            text
        })
    }

    fn with_inventory(&self, render: impl FnOnce(u64, &serde_json::Value) -> String) -> String {
        if self.is_stopped() || self.reset.load(Ordering::Acquire) {
            return "Python inventory unavailable: interpreter stopped or reset.".into();
        }
        let Ok(slot) = self.slot.try_lock() else {
            return "Python inventory unavailable: a cell is running.".into();
        };
        let running = match &slot.state {
            State::Ready(running) | State::Settled(Some(running), ..) => running,
            State::Waiting(..) | State::Interrupting(..) => {
                return "Python inventory unavailable: a cell is still running.".into();
            }
            State::Stopped(_) => {
                return "Python inventory unavailable: interpreter reset; previous bindings lost."
                    .into();
            }
            State::Empty | State::Settled(None, ..) => {
                return "Python inventory unavailable: no live interpreter.".into();
            }
        };
        match (running.inventory_cell, &running.channel.inventory) {
            (Some(cell), Some(value)) => render(cell, value),
            _ => "Python inventory unavailable: no settled cell.".into(),
        }
    }

    pub(in crate::tool) fn reset(&self) {
        self.reset.store(true, Ordering::Release);
        if let Ok(mut slot) = self.slot.try_lock() {
            self.apply_reset(&mut slot);
        }
    }

    pub(in crate::tool) async fn clear(&self) {
        self.acquire().await.state = State::Empty;
    }

    pub(super) async fn acquire(&self) -> OwnedMutexGuard<Slot> {
        let mut slot = Arc::clone(&self.slot).lock_owned().await;
        self.apply_reset(&mut slot);
        slot
    }

    pub(super) fn is_stopped(&self) -> bool {
        self.stopped.load(Ordering::Acquire)
    }

    fn apply_reset(&self, slot: &mut Slot) {
        if self.reset.swap(false, Ordering::AcqRel) && !matches!(slot.state, State::Empty) {
            slot.state = State::Stopped(REWOUND);
        }
    }

    pub(in crate::tool) fn stop(&self) {
        self.stopped.store(true, Ordering::Release);
        if let Ok(mut slot) = self.slot.try_lock() {
            slot.state = State::Empty;
        }
    }
}

struct Active {
    slot: OwnedMutexGuard<Slot>,
    running: Box<Running>,
    capture: Box<Capture>,
}

pub(super) struct Outcome {
    pub(super) capture: Box<Capture>,
    pub(super) end: End,
}

impl Active {
    fn interrupt(mut self, stopped: Arc<AtomicBool>) {
        if stopped.load(Ordering::Acquire) {
            return;
        }
        if let Ok(runtime) = tokio::runtime::Handle::try_current() {
            runtime.spawn(async move {
                if stopped.load(Ordering::Acquire) {
                    return;
                }
                let end = self.running.settle(&mut self.capture).await;
                if stopped.load(Ordering::Acquire) {
                    return;
                }
                let capture = self.capture;
                self.slot.state = match end {
                    End::TimedOut => State::Interrupting(self.running, capture),
                    End::Cancelled | End::Done { .. } => {
                        self.running.inventory_cell = Some(capture.cell);
                        State::Settled(Some(self.running), Outcome { capture, end })
                    }
                    _ => State::Settled(None, Outcome { capture, end }),
                };
            });
        }
    }

    async fn drive(
        self,
        code: Option<&str>,
        review: &mut CellReview<'_, '_>,
    ) -> (OwnedMutexGuard<Slot>, Outcome) {
        let interpreter = &review.context.interpreter;
        let mut active = scopeguard::guard(self, |active| {
            active.interrupt(Arc::clone(&interpreter.stopped));
        });
        let Active {
            running, capture, ..
        } = &mut *active;
        let deadline = time::Instant::now() + review.context.cell_timeout;
        let end = running.cell(code, deadline, capture, review).await;
        let Active {
            mut slot,
            mut running,
            capture,
        } = scopeguard::ScopeGuard::into_inner(active);
        if !interpreter.is_stopped() {
            slot.state = match end {
                End::Done { .. } | End::Cancelled => {
                    running.inventory_cell = Some(capture.cell);
                    State::Ready(running)
                }
                End::TimedOut => State::Waiting(running, Busy::new(&capture)),
                End::Exited | End::Broken(_) | End::Discarded => State::Empty,
            };
        }
        (slot, Outcome { capture, end })
    }
}

struct Running {
    child: crate::child::Owner,
    channel: Channel,
    output: ChildStderr,
    emission: CellOutput,
    inventory_cell: Option<u64>,
    _runtime: Option<std::fs::File>,
}

struct Busy {
    cell: u64,
    processes: u32,
    saved: crate::history::SavedArtifact,
}

impl Busy {
    fn new(capture: &Capture) -> Self {
        Self {
            cell: capture.cell,
            processes: capture.effects.processes,
            saved: capture.collector.saved(),
        }
    }
}

pub(super) enum End {
    Done { failed: bool, interrupted: bool },
    Cancelled,
    TimedOut,
    Exited,
    Broken(std::io::Error),
    Discarded,
}

pub(super) async fn start_cell(
    mut slot: OwnedMutexGuard<Slot>,
    capture: Box<Capture>,
    arguments: &Arguments,
    live: &Run,
    review: &mut CellReview<'_, '_>,
) -> Result<(Outcome, Option<&'static str>), String> {
    let (running, note) = match std::mem::take(&mut slot.state) {
        State::Ready(running) if !arguments.restart => (Some(running), None),
        State::Empty => (None, None),
        State::Stopped(note) => (None, Some(note)),
        State::Ready(_) | State::Waiting(..) if arguments.restart => (
            None,
            Some("interpreter restarted as asked; earlier Python state is gone"),
        ),
        pending => {
            slot.state = pending;
            capture.collector.discard();
            return Err("an earlier cell still needs collecting".into());
        }
    };
    let running = match running {
        Some(running) => running,
        None => match Running::start(review.context, live.progress(), review.gate.as_deref_mut())
            .await
        {
            Ok(running) => Box::new(running),
            Err(error) => {
                capture.collector.discard();
                return Err(error);
            }
        },
    };
    let (_, outcome) = Active {
        slot,
        running,
        capture,
    }
    .drive(Some(&arguments.code), review)
    .await;
    Ok((outcome, note))
}

pub(super) async fn collect(
    mut slot: OwnedMutexGuard<Slot>,
    discard: bool,
    live: &Run,
    review: &mut CellReview<'_, '_>,
) -> Result<(OwnedMutexGuard<Slot>, Option<Outcome>), String> {
    let (running, capture) = match std::mem::take(&mut slot.state) {
        State::Settled(running, mut outcome) => {
            slot.state = running.map_or(State::Stopped(LOST), State::Ready);
            if !discard {
                outcome.capture.stream.redirect(live.progress());
            }
            return Ok((slot, Some(outcome)));
        }
        State::Interrupting(running, mut capture) => {
            if discard {
                slot.state = State::Waiting(running, Busy::new(&capture));
                return Ok((
                    slot,
                    Some(Outcome {
                        capture,
                        end: End::Discarded,
                    }),
                ));
            }
            capture.stream.redirect(live.progress());
            (running, capture)
        }
        State::Waiting(running, busy) if !discard => {
            let held = scopeguard::guard((running, busy), |(running, busy)| {
                slot.state = State::Waiting(running, busy);
            });
            let cell = held.1.cell;
            let files = CellFiles::reopen(
                review.context.output_budget,
                &review.context.artifacts,
                cell,
                held.1.saved.clone(),
            )
            .await
            .map_err(|e| format!("cannot collect bart.cells[{cell}]: {e}"))?;
            let (running, busy) = scopeguard::ScopeGuard::into_inner(held);
            (running, Capture::continuation(files, busy.processes, live))
        }
        other => {
            slot.state = other;
            return Ok((slot, None));
        }
    };
    let (slot, outcome) = Active {
        slot,
        running,
        capture,
    }
    .drive(None, review)
    .await;
    Ok((slot, Some(outcome)))
}

impl Running {
    async fn start(
        context: &Context,
        progress: &crate::tool::live::Progress,
        gate: Option<&mut crate::approval::Gate<'_>>,
    ) -> Result<Self, String> {
        let failed = |error: std::io::Error| {
            format!(
                "cannot start python3: {}",
                crate::terminal_text::io_reason(&error)
            )
        };
        let random = crate::random::bytes::<16>().map_err(failed)?;
        let marker = format!("bart-cell-end-{:032x}", u128::from_ne_bytes(random));
        let (mut command, runtime) = super::runtime::command(context, progress, gate).await?;
        command
            .args([
                "-B",
                "-I",
                "-u",
                "-c",
                "import sys; exec(compile(sys.argv.pop(1), '<bart-harness>', 'exec'))",
                HARNESS,
                &marker,
            ])
            .arg(helper_configuration(context).to_string())
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        let mut child = crate::child::Owner::spawn(&mut command)
            .await
            .map_err(failed)?;
        let (Some(requests), Some(replies), Some(output)) = child.pipes() else {
            return Err("cannot start python3: its pipes are missing".into());
        };
        Ok(Self {
            child,
            channel: Channel {
                requests,
                replies: jsonl::Reader::new(BufReader::new(replies)),
                exchange: Exchange::default(),
                process: None,
                inventory: None,
            },
            output,
            emission: CellOutput::new(marker.as_bytes()),
            inventory_cell: None,
            _runtime: runtime,
        })
    }

    fn prepare_cell(
        &mut self,
        cell: u64,
        code: Option<&str>,
        context: &Context,
    ) -> std::io::Result<()> {
        if let Some(code) = code {
            self.emission.ended = false;
            self.channel.exchange = Exchange::default();
            let preferences = &context.preferences.snapshot().effective;
            self.channel.exchange.queue(&HostMessage::Run {
                cell,
                code,
                helpers: context.optional_helpers(),
                diffs: preferences.diffs,
                escape: context
                    .confinement()
                    .escape(preferences.permissions.approval.mode())
                    == crate::tool::Escape::Offered,
            })?;
        } else if self.channel.exchange.awaiting && self.channel.process.is_none() {
            self.channel
                .exchange
                .queue(&HostMessage::Error(INTERRUPTED))?;
        }
        Ok(())
    }

    async fn cell(
        &mut self,
        code: Option<&str>,
        deadline: time::Instant,
        capture: &mut Capture,
        review: &mut CellReview<'_, '_>,
    ) -> End {
        if let Err(error) = self.prepare_cell(capture.cell, code, review.context) {
            return End::Broken(error);
        }
        let mut timer = CellTimer::new(deadline);
        match time::timeout_at(timer.deadline, self.channel.send()).await {
            Ok(Ok(())) => {}
            Ok(Err(error)) => return End::Broken(error),
            Err(_) => return End::TimedOut,
        }
        let end = loop {
            match flush_output(
                &self.child,
                &mut self.emission,
                &mut capture.collector,
                &mut capture.stream,
                &mut timer,
            )
            .await
            {
                Ok(None) => {}
                Ok(Some(end)) => break end,
                Err(error) => break End::Broken(error),
            }
            if let (Some(failed), true) = (self.channel.exchange.done, self.emission.ended) {
                break if self.channel.exchange.cancelled {
                    End::Cancelled
                } else {
                    End::Done {
                        failed,
                        interrupted: timer.interrupted,
                    }
                };
            }
            let step = if let Some(task) = self.channel.process.take() {
                self.run_work(Work::Resume(task), capture, review, &mut timer)
                    .await
            } else {
                tokio::select! {
                    read = self.emission.read(&mut self.output), if !self.emission.ended => {
                        read.map(|n| (n == 0).then_some(End::Exited))
                    }
                    message = self.channel.replies.peek(), if self.channel.exchange.done.is_none() => {
                        match message {
                            Ok(Some(message)) => self.respond(message, capture, review, &mut timer).await,
                            Ok(None) => Ok(Some(End::Exited)),
                            Err(error) => Err(error),
                        }
                    }
                    () = time::sleep_until(timer.deadline) => {
                        timer.overdue(&self.child).map(|ended| ended.then_some(End::TimedOut))
                    }
                }
            };
            match step {
                Ok(None) => {}
                Ok(Some(end)) => break end,
                Err(error) => break End::Broken(error),
            }
        };
        if matches!(end, End::Exited | End::Broken(_)) {
            self.emission
                .finish(&mut capture.collector, &mut capture.stream);
        }
        capture.stream.finish(|line| capture.collector.line(line));
        end
    }

    async fn respond(
        &mut self,
        message: PythonMessage,
        capture: &mut Capture,
        review: &mut CellReview<'_, '_>,
        timer: &mut CellTimer,
    ) -> std::io::Result<Option<End>> {
        let room = if let PythonMessage::Call(
            Helper::Remaining { barrier, .. } | Helper::Displayed { barrier, .. },
        ) = message
        {
            while self.emission.synchronized < barrier {
                match time::timeout_at(timer.deadline, self.emission.read(&mut self.output)).await {
                    Ok(read) => {
                        if read? == 0 {
                            return Ok(Some(End::Exited));
                        }
                        self.emission
                            .capture(&mut capture.collector, &mut capture.stream);
                    }
                    Err(_) if timer.overdue(&self.child)? => return Ok(Some(End::TimedOut)),
                    Err(_) => {}
                }
            }
            let pending = capture.stream.pending_bytes();
            if let PythonMessage::Call(Helper::Displayed { ref reference, .. }) = message {
                capture.effects.process_summaries.displayed(
                    reference,
                    capture.collector.position().saturating_add(pending),
                );
                0
            } else {
                capture.collector.reserve_page().saturating_sub(pending)
            }
        } else {
            0
        };
        let live = capture.stream.progress();
        let prepared = drive_helper(
            pin!(prepare(
                message,
                &mut self.channel,
                &mut capture.effects,
                capture.cell,
                review,
                &live,
                room,
            )),
            &self.child,
            &mut self.output,
            &mut self.emission,
            &mut capture.collector,
            &mut capture.stream,
            timer,
        )
        .await?;
        match prepared {
            ControlFlow::Continue(None) => Ok(None),
            ControlFlow::Break(end) => Ok(Some(end)),
            ControlFlow::Continue(Some(work)) => self.run_work(work, capture, review, timer).await,
        }
    }

    async fn run_work(
        &mut self,
        work: Work,
        capture: &mut Capture,
        review: &mut CellReview<'_, '_>,
        timer: &mut CellTimer,
    ) -> std::io::Result<Option<End>> {
        let saved_remaining = timer.pause(work.watchdog());
        let helper_live = capture.stream.progress();
        let result = drive_helper(
            pin!(finish(
                work,
                &mut self.channel,
                &mut capture.effects,
                review,
                &helper_live,
            )),
            &self.child,
            &mut self.output,
            &mut self.emission,
            &mut capture.collector,
            &mut capture.stream,
            timer,
        )
        .await;
        timer.resume(saved_remaining);
        result.map(ControlFlow::break_value)
    }

    async fn settle(&mut self, capture: &mut Capture) -> End {
        if let Err(error) = self.child.interrupt() {
            return End::Broken(error);
        }
        self.channel.process.take();
        self.channel.exchange.cancelled = true;
        let Capture {
            collector,
            effects,
            stream,
            ..
        } = capture;
        let settled = time::timeout(INTERRUPT_GRACE, async {
            loop {
                if self.channel.exchange.awaiting {
                    self.channel.exchange.queue(&HostMessage::Error(CANCELLED))?;
                }
                self.channel.send().await?;
                self.emission.capture(collector, stream);
                collector.flush().await;
                if self.channel.exchange.done.is_some() && self.emission.ended {
                    return Ok(End::Cancelled);
                }
                tokio::select! {
                    read = self.emission.read(&mut self.output), if !self.emission.ended => {
                        if read? == 0 { return Ok(End::Exited); }
                    }
                    message = self.channel.replies.peek(), if self.channel.exchange.done.is_none() => {
                        let Some(message) = message? else { return Ok(End::Exited); };
                        transition(message, &mut self.channel, effects).await?;
                    }
                }
            }
        }).await;
        match settled {
            Ok(Ok(end)) => end,
            Ok(Err(error)) => End::Broken(error),
            Err(_) => End::TimedOut,
        }
    }
}

async fn drive_helper<T>(
    mut helper: impl Future<Output = std::io::Result<T>> + Unpin,
    child: &crate::child::Owner,
    output: &mut ChildStderr,
    emission: &mut CellOutput,
    collector: &mut crate::tool::output::Collector,
    stream: &mut crate::tool::live::Stream,
    timer: &mut CellTimer,
) -> std::io::Result<ControlFlow<End, T>> {
    loop {
        tokio::select! {
            biased;
            result = &mut helper => return result.map(ControlFlow::Continue),
            () = time::sleep_until(timer.deadline) => {
                if timer.overdue(child)? {
                    return Ok(ControlFlow::Break(End::TimedOut));
                }
            }
            read = emission.read(output), if !emission.ended => {
                let n = read?;
                if n == 0 {
                    return Ok(ControlFlow::Break(End::Exited));
                }
                if let Some(end) = flush_output(child, emission, collector, stream, timer).await? {
                    return Ok(ControlFlow::Break(end));
                }
            }
        }
    }
}

struct CellTimer {
    deadline: time::Instant,
    interrupted: bool,
}

async fn flush_output(
    child: &crate::child::Owner,
    emission: &mut CellOutput,
    collector: &mut crate::tool::output::Collector,
    stream: &mut crate::tool::live::Stream,
    timer: &mut CellTimer,
) -> std::io::Result<Option<End>> {
    emission.capture(collector, stream);
    if !collector.flush_until(timer.deadline).await && timer.overdue(child)? {
        return Ok(Some(End::TimedOut));
    }
    Ok(None)
}

impl CellTimer {
    fn new(deadline: time::Instant) -> Self {
        Self {
            deadline,
            interrupted: false,
        }
    }

    fn overdue(&mut self, child: &crate::child::Owner) -> std::io::Result<bool> {
        if self.interrupted {
            return Ok(true);
        }
        child.interrupt()?;
        self.interrupted = true;
        self.deadline = time::Instant::now() + INTERRUPT_GRACE;
        Ok(false)
    }

    fn pause(&mut self, watchdog: Option<Duration>) -> Option<Duration> {
        if self.interrupted {
            return None;
        }
        let watchdog = watchdog?;
        let remaining = self
            .deadline
            .saturating_duration_since(time::Instant::now());
        self.deadline = time::Instant::now() + watchdog;
        Some(remaining)
    }

    fn resume(&mut self, saved_remaining: Option<Duration>) {
        if !self.interrupted
            && let Some(remaining) = saved_remaining
        {
            self.deadline = time::Instant::now() + remaining;
        }
    }
}
