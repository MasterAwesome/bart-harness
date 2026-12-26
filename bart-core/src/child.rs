use crate::supervise::{CLEANUP, Event, FRAME_BYTES, Request};
use std::{
    io,
    ops::{Deref, DerefMut},
    os::unix::{fs::DirBuilderExt, net::UnixListener},
    path::{Path, PathBuf},
    process::ExitStatus,
    time::{Duration, Instant},
};
use tokio::{
    io::{AsyncBufReadExt, BufReader},
    net::UnixStream,
    process::{Child, ChildStderr, ChildStdin, ChildStdout, Command},
    sync::watch,
};

pub(crate) enum DetachOutcome {
    Detached,
    Finished,
}

pub(crate) struct Prepared {
    pub(crate) sink: crate::diagnostics::Sink,
    command: Command,
    listener: UnixListener,
    directory: PathBuf,
    retain_descendants: bool,
    exit_on_exec: bool,
    #[cfg(target_os = "linux")]
    argument_file: Option<std::fs::File>,
}
impl Prepared {
    pub(crate) fn new(executable: &Path, program: impl AsRef<std::ffi::OsStr>) -> io::Result<Self> {
        let mut command = Command::new(executable);
        command.arg(crate::supervise::MODE).arg(program);
        Self::from_command(command)
    }
    pub(crate) fn from_command(command: Command) -> io::Result<Self> {
        let directory = std::env::temp_dir().join(format!(
            "bart-{:032x}",
            u128::from_ne_bytes(crate::random::bytes()?)
        ));
        std::fs::DirBuilder::new().mode(0o700).create(&directory)?;
        let listener = match UnixListener::bind(directory.join("control")) {
            Ok(listener) => listener,
            Err(error) => {
                let _ = std::fs::remove_dir(&directory);
                return Err(error);
            }
        };
        listener.set_nonblocking(true)?;
        Ok(Self {
            sink: crate::diagnostics::Sink::default(),
            command,
            listener,
            directory,
            retain_descendants: false,
            exit_on_exec: false,
            #[cfg(target_os = "linux")]
            argument_file: None,
        })
    }
    pub(crate) fn retain_descendants(&mut self) {
        self.retain_descendants = true;
    }

    pub(crate) fn exit_on_exec(&mut self) {
        self.exit_on_exec = true;
    }

    #[cfg(target_os = "linux")]
    pub(crate) fn argument_file(&mut self, file: std::fs::File) {
        self.argument_file = Some(file);
    }

    pub(crate) fn socket(&self) -> PathBuf {
        self.directory.join("control")
    }
}
impl Deref for Prepared {
    type Target = Command;
    fn deref(&self) -> &Command {
        &self.command
    }
}
impl DerefMut for Prepared {
    fn deref_mut(&mut self) -> &mut Command {
        &mut self.command
    }
}
impl Drop for Prepared {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(self.socket());
        let _ = std::fs::remove_dir(&self.directory);
    }
}

#[derive(Clone, Copy)]
pub(crate) struct TargetExit {
    pub(crate) status: ExitStatus,
    pub(crate) survivors: bool,
}
pub(crate) struct Empty;

#[derive(Clone, Copy)]
enum Phase {
    Starting,
    Running,
    Exited(TargetExit),
    Empty(TargetExit),
    SpawnFailed,
}

impl Phase {
    fn empty(self) -> bool {
        matches!(self, Self::Empty(_) | Self::SpawnFailed)
    }
}

pub(crate) struct Owner {
    sink: crate::diagnostics::Sink,
    child: Option<Child>,
    control: Option<BufReader<UnixStream>>,
    phase: Phase,
    task: Option<tokio::task::JoinHandle<()>>,
    frame: Vec<u8>,
    failure: Option<String>,
    reapers: Option<watch::Sender<()>>,
}
impl Owner {
    #[cfg(test)]
    pub(crate) async fn spawn(command: &mut Prepared) -> io::Result<Self> {
        Self::spawn_tracked(command, None).await
    }

    pub(crate) async fn spawn_tracked(
        command: &mut Prepared,
        reapers: Option<watch::Sender<()>>,
    ) -> io::Result<Self> {
        let mut slot = None;
        Self::start(command, &mut slot, reapers).await?;
        slot.ok_or_else(|| io::Error::other("missing process monitor"))
    }

    // Publish ownership before awaiting the handshake: an error after spawn
    // still leaves a process for the caller to settle.
    pub(crate) async fn spawn_into(
        command: &mut Prepared,
        slot: &mut Option<Self>,
    ) -> io::Result<()> {
        Self::start(command, slot, None).await
    }

    async fn start(
        command: &mut Prepared,
        slot: &mut Option<Self>,
        reapers: Option<watch::Sender<()>>,
    ) -> io::Result<()> {
        let socket = command.socket();
        let retain = if command.retain_descendants { "1" } else { "0" };
        let exit_on_exec = command.exit_on_exec;
        command
            .env("BART_SUPERVISOR_SOCKET", socket)
            .env("BART_SUPERVISOR_ADOPT", retain);
        let listener = tokio::net::UnixListener::from_std(command.listener.try_clone()?)?;
        let owner = slot.insert(Self {
            sink: command.sink.clone(),
            child: Some(command.spawn()?),
            control: None,
            phase: Phase::Starting,
            task: None,
            frame: Vec::new(),
            failure: None,
            reapers,
        });
        let start = async {
            let child = owner
                .child
                .as_mut()
                .ok_or_else(|| io::Error::other("missing process monitor"))?;
            let stdin = child.stdin.take();
            let (socket, _) = tokio::select! {
                connected = listener.accept() => connected?,
                exited = child.wait() => {
                    let status = exited?;
                    let mut diagnostic = Vec::new();
                    if let Some(stderr) = child.stderr.take() {
                        use tokio::io::AsyncReadExt as _;
                        let _ = tokio::time::timeout(Duration::from_millis(100), stderr.take(FRAME_BYTES as u64).read_to_end(&mut diagnostic)).await;
                    }
                    owner.child = None;
                    return Err(io::Error::other(format!("process monitor exited: {status}: {}", crate::terminal_text::safe_text(&String::from_utf8_lossy(&diagnostic), crate::terminal_text::TextMode::Diagnostic))));
                }
            };
            child.stdin = stdin;
            owner.control = Some(BufReader::new(socket));
            owner.request(Request::Start { exit_on_exec })?;
            owner.event().await?;
            if !matches!(owner.phase, Phase::Running) {
                return Err(io::Error::other("process monitor did not start target"));
            }
            io::Result::Ok(())
        };
        tokio::time::timeout(Duration::from_secs(10), start)
            .await
            .map_err(|_| {
                io::Error::new(
                    io::ErrorKind::TimedOut,
                    "process monitor startup deadline exceeded",
                )
            })?
    }
    pub(crate) async fn settle(mut self) -> io::Result<()> {
        tokio::time::timeout(CLEANUP + Duration::from_secs(1), async {
            if self.control.is_none() {
                if let Some(reaper) = self.stop() {
                    tokio::spawn(reaper.wait())
                        .await
                        .map_err(io::Error::other)?;
                }
                return Err(io::Error::other("process monitor did not connect"));
            }
            self.kill();
            self.empty().await.map(drop)
        })
        .await
        .map_err(|_| io::Error::new(io::ErrorKind::TimedOut, "process monitor cleanup timed out"))?
    }

    pub(crate) fn pipes(
        &mut self,
    ) -> (Option<ChildStdin>, Option<ChildStdout>, Option<ChildStderr>) {
        let Some(child) = self.child.as_mut() else {
            return (None, None, None);
        };
        (child.stdin.take(), child.stdout.take(), child.stderr.take())
    }
    pub(crate) fn task(&mut self, task: tokio::task::JoinHandle<()>) {
        self.task = Some(task);
    }
    fn control(&self) -> io::Result<&UnixStream> {
        self.control
            .as_ref()
            .map(BufReader::get_ref)
            .ok_or_else(not_connected)
    }
    fn request(&self, request: Request) -> io::Result<()> {
        let mut bytes = serde_json::to_vec(&request)?;
        bytes.push(b'\n');
        match self.control()?.try_write(&bytes) {
            Ok(n) if n == bytes.len() => Ok(()),
            Ok(_) => Err(io::Error::other("incomplete process monitor request")),
            Err(error) => Err(error),
        }
    }
    pub(crate) async fn detach(
        &mut self,
        streams: crate::supervise::handoff::Streams<'_>,
    ) -> io::Result<DetachOutcome> {
        if self.phase.empty() {
            return Ok(DetachOutcome::Finished);
        }
        if self.request(Request::Detach {}).is_err() {
            self.empty().await?;
            return Ok(DetachOutcome::Finished);
        }
        loop {
            match self.read_event().await? {
                Event::Detaching {} => break,
                event @ Event::TargetExited { .. } => self.accept_event(event)?,
                event @ Event::Empty {} => {
                    self.accept_event(event)?;
                    self.reap().await?;
                    return Ok(DetachOutcome::Finished);
                }
                _ => return Err(io::Error::other("process monitor refused job handoff")),
            }
        }
        crate::supervise::handoff::send(self.control()?, streams)?;
        if !matches!(self.read_event().await?, Event::Detached {}) {
            return Err(io::Error::other(
                "process monitor did not acknowledge job handoff",
            ));
        }
        self.control = None;
        if let Some(mut child) = self.child.take() {
            tokio::spawn(async move {
                let _ = child.wait().await;
            });
        }
        Ok(DetachOutcome::Detached)
    }

    pub(crate) fn interrupt(&self) -> io::Result<()> {
        self.request(Request::Interrupt {})
    }
    pub(crate) fn kill(&self) {
        if let Some(control) = &self.control {
            let _ = self.request(Request::Kill {});
            let _ = rustix::net::shutdown(control.get_ref(), rustix::net::Shutdown::Write);
        }
    }
    async fn read_event(&mut self) -> io::Result<Event> {
        let control = self.control.as_mut().ok_or_else(not_connected)?;
        loop {
            let available = control.fill_buf().await?;
            if available.is_empty() {
                return Err(io::Error::new(
                    io::ErrorKind::UnexpectedEof,
                    "process monitor disconnected",
                ));
            }
            let n = available
                .iter()
                .position(|&byte| byte == b'\n')
                .map_or(available.len(), |n| n + 1);
            if self.frame.len() + n > FRAME_BYTES {
                return Err(io::Error::other("process monitor frame exceeds limit"));
            }
            self.frame.extend_from_slice(&available[..n]);
            control.consume(n);
            if self.frame.last() == Some(&b'\n') {
                let event = serde_json::from_slice(&self.frame)?;
                self.frame.clear();
                return Ok(event);
            }
        }
    }
    fn accept_event(&mut self, event: Event) -> io::Result<()> {
        use std::os::unix::process::ExitStatusExt;
        self.phase = match (self.phase, event) {
            (Phase::Starting, Event::Started {}) => Phase::Running,
            (Phase::Running, Event::TargetExited { status, survivors }) => {
                let exit = ExitStatus::from_raw(status);
                let valid = (status & !0xff00 == 0)
                    || (status & !0xff == 0 && status & 0x7f > 0 && status & 0x7f < 0x7f);
                if !valid || (exit.code().is_none() && exit.signal().is_none()) {
                    return Err(io::Error::other("invalid target exit status"));
                }
                Phase::Exited(TargetExit {
                    status: exit,
                    survivors,
                })
            }
            (Phase::Exited(exit), Event::Empty {}) => Phase::Empty(exit),
            (phase, Event::Failed { reason }) => {
                return Err(io::Error::other(if matches!(phase, Phase::Starting) {
                    reason
                } else {
                    format!("process monitor cleanup failed: {reason}")
                }));
            }
            _ => return Err(io::Error::other("invalid process monitor event ordering")),
        };
        Ok(())
    }

    async fn event(&mut self) -> io::Result<()> {
        let result = async {
            if let Some(error) = &self.failure {
                return Err(io::Error::other(error.clone()));
            }
            let event = self.read_event().await?;
            if let Event::SpawnFailed { reason } = event {
                if !matches!(self.phase, Phase::Starting) {
                    return Err(io::Error::other("unexpected launch failure after start"));
                }
                // No target existed. Confirm the monitor's exit before treating
                // its scope as empty, while still reporting the launch error.
                self.reap().await?;
                self.phase = Phase::SpawnFailed;
                return Err(io::Error::other(reason));
            }
            self.accept_event(event)?;
            Ok(())
        }
        .await;
        if let Err(error) = &result {
            self.failure = Some(error.to_string());
            self.kill();
            if let Err(cleanup) = self.reap().await {
                return Err(io::Error::other(format!("{error}; {cleanup}")));
            }
        }
        result
    }
    pub(crate) async fn target_exit(&mut self) -> io::Result<TargetExit> {
        loop {
            if let Phase::Exited(exit) | Phase::Empty(exit) = self.phase {
                return Ok(exit);
            }
            self.event().await?;
        }
    }
    async fn reap(&mut self) -> io::Result<()> {
        if let Some(child) = &mut self.child {
            let status = tokio::time::timeout(CLEANUP + Duration::from_secs(1), child.wait())
                .await
                .map_err(|_| {
                    io::Error::new(
                        io::ErrorKind::TimedOut,
                        "process monitor cleanup deadline exceeded",
                    )
                })??;
            self.child = None;
            if !status.success() {
                return Err(io::Error::other(format!(
                    "process monitor exited: {status}"
                )));
            }
        }
        Ok(())
    }
    pub(crate) async fn empty(&mut self) -> io::Result<Empty> {
        while !self.phase.empty() {
            self.event().await?;
        }
        self.reap().await?;
        Ok(Empty)
    }
    pub(crate) async fn wait(&mut self) -> io::Result<ExitStatus> {
        let exit = self.target_exit().await?;
        self.empty().await?;
        Ok(exit.status)
    }

    pub(crate) fn cleanup_lease(&self) -> Option<watch::Receiver<()>> {
        self.reapers.as_ref().map(watch::Sender::subscribe)
    }

    fn stop(&mut self) -> Option<Reaper> {
        if let Some(task) = self.task.take() {
            task.abort();
        }
        self.kill();
        let connected = self.control.take().is_some();
        let mut child = self.child.take()?;
        if !connected {
            let _ = child.start_kill();
        }
        Some(Reaper {
            sink: self.sink.clone(),
            child,
            _lease: self.cleanup_lease(),
        })
    }
}

struct Reaper {
    sink: crate::diagnostics::Sink,
    child: Child,
    _lease: Option<watch::Receiver<()>>,
}

fn not_connected() -> io::Error {
    io::Error::other("process monitor not connected")
}

impl Drop for Owner {
    fn drop(&mut self) {
        if let Some(reaper) = self.stop()
            && let Ok(runtime) = tokio::runtime::Handle::try_current()
        {
            runtime.spawn(reaper.wait());
        }
    }
}

impl Reaper {
    async fn wait(mut self) {
        let result =
            match tokio::time::timeout(CLEANUP + Duration::from_secs(1), self.child.wait()).await {
                Ok(result) => result,
                Err(_) => {
                    self.sink
                        .report(format_args!("bart: supervisor cleanup deadline exceeded"));
                    self.child.wait().await
                }
            };
        self.report(result);
    }

    fn report(&self, result: io::Result<ExitStatus>) {
        match result {
            Ok(status) if !status.success() => self.sink.report(format_args!(
                "bart: supervisor failed during cleanup: {status}"
            )),
            Err(error) => self
                .sink
                .report(format_args!("bart: cannot reap supervisor: {error}")),
            Ok(_) => {}
        }
    }
}

impl Drop for Reaper {
    fn drop(&mut self) {
        if self.child.id().is_none() {
            return;
        }
        let deadline = Instant::now() + CLEANUP + Duration::from_secs(1);
        loop {
            match self.child.try_wait() {
                Ok(Some(status)) => return self.report(Ok(status)),
                Err(error) => return self.report(Err(error)),
                Ok(None) if Instant::now() < deadline => {
                    std::thread::sleep(Duration::from_millis(10));
                }
                Ok(None) => {
                    self.sink
                        .report(format_args!("bart: supervisor cleanup deadline exceeded"));
                    return;
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    async fn held_monitor() -> (Owner, ChildStdin, watch::Sender<()>) {
        let mut command = Command::new("python3");
        command
            .args([
                "-c",
                r#"
import os, socket, sys
s = socket.socket(socket.AF_UNIX)
s.connect(os.environ['BART_SUPERVISOR_SOCKET'])
s.makefile('rb').readline()
s.sendall(b'{"Started":{}}\n')
sys.stdin.buffer.read(1)
"#,
            ])
            .stdin(std::process::Stdio::piped());
        let mut program = Prepared::from_command(command).unwrap();
        let reapers = watch::channel(()).0;
        let mut owner = Owner::spawn_tracked(&mut program, Some(reapers.clone()))
            .await
            .unwrap();
        let stdin = owner.pipes().0.unwrap();
        (owner, stdin, reapers)
    }

    #[tokio::test]
    async fn cancelling_before_settle_leaves_the_runtime_free_to_release_the_monitor() {
        let (owner, stdin, _) = held_monitor().await;
        let pid = owner.child.as_ref().unwrap().id().unwrap().to_string();
        let started = Instant::now();
        drop(owner);
        drop(stdin);
        assert!(started.elapsed() < CLEANUP);
        crate::tool::test_support::wait_until_dead(&pid).await;
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn current_thread_shutdown_reaps_cancelled_monitors() {
        for yield_first in [false, true] {
            let runtime = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .unwrap();
            let pid = runtime.block_on(async {
                let (owner, stdin, _) = held_monitor().await;
                let pid = owner.child.as_ref().unwrap().id().unwrap();
                drop(owner);
                if yield_first {
                    tokio::task::yield_now().await;
                }
                drop(stdin);
                pid
            });
            drop(runtime);
            assert!(!Path::new(&format!("/proc/{pid}")).exists());
        }
    }

    #[tokio::test]
    async fn settlement_times_out_but_tracks_the_monitor_until_reaped() {
        let (mut owner, stdin, reapers) = held_monitor().await;
        let pid = owner.child.as_ref().unwrap().id().unwrap().to_string();
        let (dropping, dropped_task) = tokio::sync::oneshot::channel::<()>();
        owner.task(tokio::spawn(async move {
            std::future::pending::<()>().await;
            drop(dropping);
        }));
        tokio::time::pause();
        tokio::time::timeout(CLEANUP + Duration::from_secs(2), async {
            assert_eq!(
                owner.settle().await.unwrap_err().kind(),
                io::ErrorKind::TimedOut
            );
            assert!(dropped_task.await.is_err());
        })
        .await
        .unwrap();
        tokio::time::resume();

        assert!(!reapers.is_closed());
        drop(stdin);
        tokio::time::timeout(CLEANUP, reapers.closed())
            .await
            .unwrap();
        crate::tool::test_support::wait_until_dead(&pid).await;
    }
}
