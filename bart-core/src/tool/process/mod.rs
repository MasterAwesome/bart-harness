use std::{
    fmt::Write as _,
    io,
    os::fd::OwnedFd,
    os::unix::process::ExitStatusExt as _,
    process::ExitStatus,
    time::{Duration, Instant},
};

use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::unix::pipe,
    time,
};

use crate::{
    child::Prepared as Command,
    confinement::{Descendants, Place, launch},
    history::{JobOutcome, SavedArtifact},
};

use super::output::{CaptureFailure, CommandOutput, JobReport, SavedStream};

use super::{Confinement, Context, Run, live::Progress};

#[derive(Default)]
struct Observation {
    timed_out: bool,
    cleanup_error: Option<String>,
}

const DRAIN: Duration = Duration::from_millis(200);

struct Input {
    sender: pipe::Sender,
    bytes: io::Cursor<std::sync::Arc<[u8]>>,
}

pub(super) struct Process {
    input: Option<Input>,
    child: crate::child::Owner,
    pipe: pipe::Receiver,
    stderr: pipe::Receiver,
    started: Instant,
    reservation: Option<super::jobs::Reservation>,
    jobs: std::sync::Arc<super::Jobs>,
    live: std::sync::Arc<super::Live>,
    stream: Option<super::live::Stream>,
    exited: Option<ExitStatus>,
    ended: [bool; 2],
}

#[derive(Debug, serde::Serialize, serde::Deserialize)]
pub(in crate::tool) struct ProgramResult {
    #[serde(rename = "return_code")]
    pub(in crate::tool) code: i32,
    pub(in crate::tool) output_file: SavedArtifact,
    pub(in crate::tool) stdout_file: SavedStream,
    pub(in crate::tool) stderr_file: SavedStream,
    combined_file: SavedStream,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    packed: Option<usize>,
    pub(in crate::tool) outcome: JobOutcome,
    pub(in crate::tool) timed_out: bool,
    pub(in crate::tool) cleanup_error: Option<String>,
    #[serde(rename = "retained_job")]
    pub(in crate::tool) adopted: Option<u32>,
}

pub(super) const RUNNING: &str = "running";

pub(super) enum Launch {
    Session,
    SessionInput(std::sync::Arc<[u8]>),
    Outside(crate::approval::Outside),
}

impl Process {
    pub(super) async fn spawn(
        command: &super::execution::Argv,
        context: &Context,
        within: Launch,
    ) -> Result<Self, String> {
        let reservation = context.jobs.reserve(command)?;
        let mut process = Self::spawn_command(command, context, within).await?;
        process.reservation = Some(reservation);
        Ok(process)
    }

    pub(super) async fn spawn_background(
        command: &super::execution::Argv,
        context: &Context,
        within: Launch,
    ) -> Result<Self, String> {
        Self::spawn_command(command, context, within).await
    }

    async fn spawn_command(
        command: &super::execution::Argv,
        context: &Context,
        within: Launch,
    ) -> Result<Self, String> {
        let (confinement, bytes) = match within {
            Launch::Session => (context.confinement(), None),
            Launch::SessionInput(data) => (context.confinement(), Some(data)),
            Launch::Outside(_) => (Confinement::Unrestricted, None),
        };
        let started = Instant::now();
        let failed = |error: io::Error| {
            format!(
                "cannot start program {:?}: {}",
                command.args()[0],
                crate::terminal_text::io_reason(&error)
            )
        };
        let (stdin, input) = if let Some(bytes) = bytes {
            let (reader, writer) = io::pipe().map_err(failed)?;
            let sender = pipe::Sender::from_owned_fd(writer.into()).map_err(failed)?;
            (
                reader.into(),
                Some(Input {
                    sender,
                    bytes: io::Cursor::new(bytes),
                }),
            )
        } else {
            (std::process::Stdio::null(), None)
        };
        let (reader, writer) = io::pipe().map_err(failed)?;
        let (err_reader, err_writer) = io::pipe().map_err(failed)?;
        let mut program = launch(
            &command.args()[0],
            &Place {
                confinement,
                ..context.place()
            },
            command.env(),
            &command.cwd(&context.cwd),
            Descendants::Retain,
        )?;
        program.exit_on_exec();
        program
            .args(&command.args()[1..])
            .stdin(stdin)
            .stdout(writer)
            .stderr(err_writer);
        let child = crate::child::Owner::spawn(&mut program)
            .await
            .map_err(failed)?;
        let pipe = pipe::Receiver::from_owned_fd(OwnedFd::from(reader)).map_err(failed)?;
        Ok(Self {
            input,
            child,
            pipe,
            stderr: pipe::Receiver::from_owned_fd(OwnedFd::from(err_reader)).map_err(failed)?,
            started,
            reservation: None,
            jobs: std::sync::Arc::clone(&context.jobs),
            live: std::sync::Arc::clone(&context.live),
            stream: None,
            exited: None,
            ended: [false; 2],
        })
    }

    pub(super) fn saved_streams(&self, collector: &CommandOutput) -> [SavedStream; 3] {
        collector.saved_streams(self.ended)
    }

    pub(super) fn cancellation(&self) -> super::jobs::CommandCancellation {
        self.reservation
            .as_ref()
            .expect("foreground command reserved")
            .cancellation()
    }

    pub(super) async fn finish_watched(
        self,
        handoff: tokio::sync::oneshot::Receiver<super::jobs::Handoff>,
        collector: CommandOutput,
        live: &Progress,
        observe: impl FnMut(&str),
        on_exit: impl FnMut(JobOutcome),
        cancel: tokio_util::sync::CancellationToken,
    ) -> Option<(JobReport, ProgramResult, Completion)> {
        let (mut collector, ended, outcome, completion, observation) = match self
            .collect(
                collector,
                live,
                Collection::Background { handoff, cancel },
                observe,
                on_exit,
            )
            .await
        {
            Collected::Done {
                collector,
                ended,
                outcome,
                completion,
                observation,
            } => (collector, ended, outcome, completion, observation),
            Collected::Detached => return None,
            Collected::Adopt(_) => unreachable!("background collections never adopt"),
        };
        let clean_success = outcome == JobOutcome::Exit(0)
            && !observation.timed_out
            && !completion.cancelled
            && observation.cleanup_error.is_none()
            && completion.status_error.is_none();
        let (report, streams) = tokio::task::spawn_blocking(move || {
            let streams = collector.finish_streams(ended);
            (collector.finish_job(clean_success), streams)
        })
        .await
        .expect("output worker");
        let result = ProgramResult::new(outcome, report.saved.clone(), streams, observation, None);
        Some((report, result, completion))
    }

    pub(super) async fn finish_result(
        self,
        collector: CommandOutput,
        live: &Progress,
        timeout: Duration,
    ) -> ProgramResult {
        let deadline = self.started + timeout;
        let mut result = self
            .collect(
                collector,
                live,
                Collection::Foreground(timeout),
                |_| {},
                |_| {},
            )
            .await;
        let mut adopted = None;
        let (outcome, output_file, streams, observation, packed) = loop {
            match result {
                Collected::Detached => unreachable!("foreground commands cannot detach"),
                Collected::Done {
                    mut collector,
                    ended,
                    outcome,
                    observation,
                    ..
                } => {
                    let (saved, streams, packed) = tokio::task::spawn_blocking(move || {
                        let packed = collector.pack_run();
                        let streams = collector.finish_streams(ended);
                        (collector.finish_run(), streams, packed)
                    })
                    .await
                    .expect("output worker");
                    break (outcome, saved, streams, observation, packed);
                }
                Collected::Adopt(adoption) => {
                    let (mut process, mut collector, outcome) = *adoption;
                    let reservation = process
                        .reservation
                        .take()
                        .expect("foreground slot reserved");
                    let jobs = std::sync::Arc::clone(&process.jobs);
                    let job_live = std::sync::Arc::clone(&process.live);
                    if !collector.persist_until(time::Instant::now() + DRAIN).await {
                        collector.capture_failed(CaptureFailure::DrainDeadline);
                    }
                    let streams = process.saved_streams(&collector);
                    let saved = collector.saved();
                    match jobs.adopt(reservation, process, collector, &job_live, deadline) {
                        Ok(id) => {
                            adopted = Some(id);
                            break (outcome, saved, streams, Observation::default(), None);
                        }
                        Err(rejected) => {
                            let (reservation, mut process, collector) = *rejected;
                            process.reservation = Some(reservation);
                            result = process
                                .collect(
                                    collector,
                                    live,
                                    Collection::Foreground(timeout),
                                    |_| {},
                                    |_| {},
                                )
                                .await;
                        }
                    }
                }
            }
        };
        let mut result = ProgramResult::new(outcome, output_file, streams, observation, adopted);
        result.packed = packed;
        result
    }

    async fn collect(
        mut self,
        mut collector: CommandOutput,
        live: &Progress,
        mode: Collection,
        mut observe: impl FnMut(&str),
        mut on_exit: impl FnMut(JobOutcome),
    ) -> Collected {
        let (timeout, mut handoff, cancel) = match mode {
            Collection::Foreground(timeout) => (
                Some(timeout),
                None,
                tokio_util::sync::CancellationToken::new(),
            ),
            Collection::Background { handoff, cancel } => (None, Some(handoff), cancel),
        };
        let cancel = self
            .reservation
            .as_ref()
            .map_or(cancel, |reservation| reservation.cancel.clone());
        let mut stream = self.stream.take().unwrap_or_else(|| live.stream());
        stream.redirect(live);
        let mut buffer = vec![0; 64 * 1024];
        let mut err_buffer = vec![0; 64 * 1024];
        let mut status: Option<io::Result<ExitStatus>> = self.exited.map(Ok);
        let [mut end_stdout, mut end_stderr] = self.ended;
        let mut scope: Option<Result<crate::child::Empty, String>> = None;
        let mut adopt = false;
        let drain = time::sleep(Duration::MAX);
        tokio::pin!(drain);
        let deadline = time::sleep(timeout.map_or(Duration::MAX, |timeout| {
            timeout.saturating_sub(self.started.elapsed())
        }));
        tokio::pin!(deadline);
        let mut input_error = None;
        let mut timed_out = false;
        let mut cancelled = false;
        let mut lines = Vec::new();
        while !(end_stdout && end_stderr && scope.is_some()) {
            tokio::select! {
                request = async {
                    match &mut handoff {
                        Some(receive) => receive.await.ok(),
                        None => std::future::pending().await,
                    }
                }, if !cancelled && !timed_out => {
                    handoff = None;
                    if let Some(reply) = request {
                        let result = async {
                            use std::os::fd::AsFd;
                            if !collector.persist_until(time::Instant::now() + DRAIN).await {
                                return Err(io::Error::other("cannot flush job output"));
                            }
                            self.child.detach(crate::supervise::handoff::Streams {
                                stdout: self.pipe.as_fd(),
                                stderr: self.stderr.as_fd(),
                            }).await
                        }.await.map_err(|error| error.to_string());
                        match result {
                            Ok(crate::child::DetachOutcome::Detached) => {
                                let _ = reply.send(super::jobs::HandoffResult::Detached);
                                return Collected::Detached;
                            }
                            Ok(crate::child::DetachOutcome::Finished) => {
                                let _ = reply.send(super::jobs::HandoffResult::Finished);
                                scope = Some(Ok(crate::child::Empty));
                                drain.as_mut().reset(time::Instant::now() + DRAIN);
                            }
                            Err(error) => {
                                let _ = reply.send(super::jobs::HandoffResult::Failed(error));
                                self.child.kill();
                                cancelled = true;
                                drain.as_mut().reset(time::Instant::now() + DRAIN);
                            }
                        }
                    }
                },
                result = async {
                    match &mut self.input {
                        Some(stdin) => stdin.sender.write_all_buf(&mut stdin.bytes).await,
                        None => std::future::pending().await,
                    }
                }, if self.input.is_some() && !timed_out && !cancelled => {
                    self.input = None;
                    if let Err(error) = result && error.kind() != io::ErrorKind::BrokenPipe {
                        input_error = Some(format!("cannot write program input: {error}"));
                        self.child.kill();
                        drain.as_mut().reset(time::Instant::now() + DRAIN);
                    }
                }
                (source, read) = async {
                    tokio::select! {
                        read = self.pipe.read(&mut buffer), if !end_stdout => (0, read),
                        read = self.stderr.read(&mut err_buffer), if !end_stderr => (1, read),
                    }
                }, if !(end_stdout && end_stderr) => match read {
                    Ok(0) => if source == 0 { end_stdout = true } else { end_stderr = true },
                    Err(error) => {
                        if source == 0 { end_stdout = true; } else { end_stderr = true; }
                        collector.capture_failed(CaptureFailure::Read(error));
                    },
                    Ok(n) => {
                        let buffer = if source == 0 { &buffer } else { &err_buffer };
                        collector.stream_bytes(source, &buffer[..n]);
                        stream.render(&buffer[..n], |line, end| {
                            if timeout.is_none() { lines.push(line.to_owned()); }
                            collector.part(line, end);
                        });
                        let flush_deadline = if timed_out || cancelled {
                            drain.deadline()
                        } else {
                            deadline.deadline().min(drain.deadline())
                        };
                        if !flush_with_cancel(&mut collector, flush_deadline, &cancel, &mut cancelled,
                            &mut self.child, drain.as_mut(), timeout.is_none()).await {
                            if timed_out || cancelled || status.is_some() {
                                collector.capture_failed(CaptureFailure::DrainDeadline);
                                break;
                            }
                            timed_out = true;
                            self.child.kill();
                            drain.as_mut().reset(time::Instant::now() + DRAIN);
                        }
                        for line in lines.drain(..) {
                            observe(&line);
                        }
                    }
                },
                event = async {
                    if status.is_none() { self.child.target_exit().await.map(Some) }
                    else { self.child.empty().await.map(|_| None) }
                }, if scope.is_none() => {
                    match event {
                        Ok(Some(exit)) => {
                            self.input = None;
                            status = Some(Ok(exit.status));
                            if timeout.is_none() && exit.survivors && !cancelled && !cancel.is_cancelled() {
                                on_exit(exit_outcome(&exit.status));
                            }
                            if timeout.is_some() && time::Instant::now() >= deadline.deadline() {
                                timed_out = true;
                                self.child.kill();
                                drain.as_mut().reset(time::Instant::now() + DRAIN);
                            } else if exit.survivors && input_error.is_none() && timeout.is_some() && !timed_out && !cancelled && !cancel.is_cancelled() {
                                self.exited = Some(exit.status);
                                adopt = true;
                                break;
                            }
                        }
                        Ok(None) => { scope = Some(Ok(crate::child::Empty)); drain.as_mut().reset(time::Instant::now() + DRAIN); }
                        Err(error) => { scope = Some(Err(error.to_string())); self.child.kill(); drain.as_mut().reset(time::Instant::now() + DRAIN); }
                    }
                }
                () = &mut drain => {
                    if !(end_stdout && end_stderr) {
                        collector.capture_failed(CaptureFailure::DrainDeadline);
                    }
                    break;
                },
                () = cancel.cancelled(), if !cancelled => {
                    cancelled = true;
                    self.child.kill();
                    drain.as_mut().reset(time::Instant::now() + DRAIN);
                }
                () = &mut deadline, if !timed_out && scope.is_none() => {
                    timed_out = true;
                    self.child.kill();
                    drain.as_mut().reset(time::Instant::now() + DRAIN);
                },
            }
        }
        if let Some(mut receive) = handoff.take()
            && let Ok(reply) = receive.try_recv()
        {
            let _ = reply.send(super::jobs::HandoffResult::Finished);
        }
        if adopt {
            for (source, (ended, pipe)) in [
                (&mut end_stdout, &self.pipe),
                (&mut end_stderr, &self.stderr),
            ]
            .into_iter()
            .enumerate()
            {
                if *ended {
                    continue;
                }
                for _ in 0..4 {
                    match rustix::io::read(pipe, &mut buffer).map_err(io::Error::from) {
                        Ok(0) => {
                            *ended = true;
                            break;
                        }
                        Ok(n) => {
                            collector.stream_bytes(source, &buffer[..n]);
                            stream.render(&buffer[..n], |line, end| {
                                if timeout.is_none() {
                                    lines.push(line.to_owned());
                                }
                                collector.part(line, end);
                            });
                        }
                        Err(error) if error.kind() == io::ErrorKind::WouldBlock => break,
                        Err(error) => {
                            collector.capture_failed(CaptureFailure::Read(error));
                            break;
                        }
                    }
                }
            }
        } else {
            stream.finish(|line| {
                if timeout.is_none() {
                    lines.push(line.to_owned());
                }
                collector.line(line);
            });
        }
        if adopt {
            let outcome = exit_outcome(self.exited.as_ref().expect("adopted command exited"));
            self.stream = Some(stream);
            self.ended = [end_stdout, end_stderr];
            return Collected::Adopt(Box::new((self, collector, outcome)));
        }
        if scope.is_none() {
            self.child.kill();
            scope = Some(
                match time::timeout(
                    crate::supervise::CLEANUP + Duration::from_secs(1),
                    self.child.empty(),
                )
                .await
                {
                    Ok(Ok(empty)) => Ok(empty),
                    Ok(Err(error)) => Err(error.to_string()),
                    Err(_) => Err("process monitor cleanup deadline exceeded".to_owned()),
                },
            );
        }
        if matches!(scope, Some(Ok(_))) && status.is_none() {
            status = Some(self.child.target_exit().await.map(|exit| exit.status));
        }
        let (mut outcome, completion) =
            termination(status, self.started.elapsed().as_secs_f64(), cancelled);
        if timed_out {
            outcome = JobOutcome::Killed;
        }
        let cleanup_error = match scope {
            Some(Err(error)) => {
                outcome = JobOutcome::Unknown;
                Some(error)
            }
            _ if input_error.is_some() => {
                outcome = JobOutcome::Unknown;
                input_error
            }
            _ => None,
        };
        let observation = Observation {
            timed_out,
            cleanup_error,
        };
        for line in lines {
            observe(&line);
        }
        Collected::Done {
            collector: Box::new(collector),
            ended: [end_stdout, end_stderr],
            outcome,
            completion,
            observation,
        }
    }
}

pub(crate) fn copy_job_result(
    source: &std::path::Path,
    target: &std::path::Path,
    rebase: impl Fn(&mut std::path::PathBuf),
) -> io::Result<()> {
    let mut result: ProgramResult = serde_json::from_slice(&crate::persist::read_to(
        &crate::persist::open(source)?,
        64 * 1024,
    )?)?;
    for path in [
        &mut result.output_file.path,
        &mut result.stdout_file.path,
        &mut result.stderr_file.path,
        &mut result.combined_file.path,
    ] {
        rebase(path);
    }
    std::fs::write(target, serde_json::to_vec(&result)?)
}

impl ProgramResult {
    pub(super) fn state(&self) -> String {
        let mut state = self.outcome.label();
        if self.timed_out {
            state.push_str("; timed out");
        }
        state
    }

    pub(super) fn details(&self) -> Option<String> {
        let mut parts: Vec<_> = [
            ("cleanup failed", &self.cleanup_error),
            ("stdout incomplete", &self.stdout_file.incomplete),
            ("stderr incomplete", &self.stderr_file.incomplete),
            ("combined output incomplete", &self.combined_file.incomplete),
        ]
        .into_iter()
        .filter_map(|(label, reason)| reason.as_ref().map(|reason| format!("{label}: {reason}")))
        .collect();
        if let Some(job) = self.adopted {
            parts.push(format!("left processes running as job[{job}]"));
        }
        (!parts.is_empty()).then(|| parts.join("; "))
    }

    pub(super) fn payload(self, name: super::output::CommandName) -> serde_json::Value {
        let state = self.state();
        let mut value = serde_json::json!(self);
        value["state"] = state.into();
        value["reference"] = name.reference().into();
        value
    }

    fn new(
        outcome: JobOutcome,
        output_file: SavedArtifact,
        [stdout_file, stderr_file, combined_file]: [SavedStream; 3],
        observation: Observation,
        adopted: Option<u32>,
    ) -> Self {
        let code = match outcome {
            JobOutcome::Exit(code) => code,
            JobOutcome::Signal(signal) => -signal,
            JobOutcome::Killed | JobOutcome::Unknown => -1,
        };
        Self {
            code,
            output_file,
            stdout_file,
            stderr_file,
            combined_file,
            outcome,
            timed_out: observation.timed_out,
            cleanup_error: observation.cleanup_error,
            adopted,
            packed: None,
        }
    }
}

enum Collection {
    Foreground(Duration),
    Background {
        handoff: tokio::sync::oneshot::Receiver<super::jobs::Handoff>,
        cancel: tokio_util::sync::CancellationToken,
    },
}

enum Collected {
    Detached,
    Done {
        collector: Box<CommandOutput>,
        ended: [bool; 2],
        outcome: JobOutcome,
        completion: Completion,
        observation: Observation,
    },
    Adopt(Box<(Process, CommandOutput, JobOutcome)>),
}

async fn flush_with_cancel(
    collector: &mut CommandOutput,
    deadline: time::Instant,
    cancel: &tokio_util::sync::CancellationToken,
    cancelled: &mut bool,
    child: &mut crate::child::Owner,
    mut drain: std::pin::Pin<&mut time::Sleep>,
    publish: bool,
) -> bool {
    let flush = async {
        if publish {
            collector.persist_until(deadline).await
        } else {
            collector.flush_until(deadline).await
        }
    };
    tokio::pin!(flush);
    loop {
        tokio::select! {
            result = &mut flush => return result,
            () = cancel.cancelled(), if !*cancelled => {
                *cancelled = true;
                child.kill();
                drain.as_mut().reset(time::Instant::now() + DRAIN);
            }
            () = &mut drain, if *cancelled => return false,
        }
    }
}

fn exit_outcome(status: &ExitStatus) -> JobOutcome {
    status.code().map_or_else(
        || {
            status
                .signal()
                .map_or(JobOutcome::Unknown, JobOutcome::Signal)
        },
        JobOutcome::Exit,
    )
}

pub(super) struct Completion {
    elapsed: f64,
    cancelled: bool,
    status_error: Option<String>,
}

pub(super) struct JobStatus {
    pub(super) outcome: JobOutcome,
    pub(super) elapsed: f64,
    pub(super) timed_out: bool,
    pub(super) cancelled: bool,
    pub(super) cleanup: super::jobs::Cleanup,
    pub(super) status_unavailable: bool,
}

impl Completion {
    pub(super) fn status(&self, result: &ProgramResult) -> JobStatus {
        JobStatus {
            outcome: result.outcome,
            elapsed: self.elapsed,
            timed_out: result.timed_out,
            cancelled: self.cancelled,
            cleanup: if result.cleanup_error.is_some() {
                super::jobs::Cleanup::Unconfirmed
            } else {
                super::jobs::Cleanup::Settled
            },
            status_unavailable: self.status_error.is_some(),
        }
    }

    pub(super) fn finish_live(
        &self,
        result: &ProgramResult,
        live: &mut Run,
        save_error: Option<&io::Error>,
    ) {
        let mut state = format!("{} after {:.1}s", result.state(), self.elapsed);
        if !result.output_file.is_complete() {
            state.push_str("; output incomplete");
        }
        if self.cancelled {
            state.push_str("; cancelled");
        }
        if let Some(details) = result.details() {
            let _ = write!(state, "; {details}");
        }
        if let Some(error) = &self.status_error {
            let _ = write!(state, "; exit status unavailable ({error})");
        }
        if let Some(error) = save_error {
            let _ = write!(state, "; result not saved: {error}");
        }
        live.result(&bart!(Job, "{state}"));
        if !self.cancelled {
            live.finish(if result.outcome == JobOutcome::Exit(0) {
                super::Status::Succeeded
            } else {
                super::Status::Failed
            });
        }
    }
}

fn termination(
    status: Option<io::Result<ExitStatus>>,
    elapsed: f64,
    cancelled: bool,
) -> (JobOutcome, Completion) {
    let outcome = if cancelled {
        JobOutcome::Killed
    } else {
        status
            .as_ref()
            .and_then(|result| result.as_ref().ok())
            .map_or(JobOutcome::Unknown, exit_outcome)
    };
    let completion = Completion {
        elapsed,
        cancelled,
        status_error: status.and_then(Result::err).map(|error| error.to_string()),
    };
    (outcome, completion)
}

pub(super) fn confined(program: &str, context: &Context) -> Result<Command, String> {
    let place = context.place();
    launch(
        program,
        &place,
        &Default::default(),
        &place.cwd,
        Descendants::Reap,
    )
}

#[cfg(test)]
mod tests;
