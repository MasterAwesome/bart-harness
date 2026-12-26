use rustix::process::{Pid, Signal, kill_process};
use serde::{Deserialize, Serialize};
use std::{
    io::{self, Read, Write},
    os::{
        fd::{AsFd, BorrowedFd},
        unix::{net::UnixStream, process::CommandExt},
    },
    process::{ExitCode, Stdio},
    time::{Duration, Instant},
};
#[cfg(target_os = "linux")]
mod linux;
#[cfg(target_os = "macos")]
mod macos;
#[cfg(target_os = "linux")]
use linux as sys;
#[cfg(target_os = "macos")]
use macos as sys;
#[cfg(not(any(target_os = "linux", target_os = "macos")))]
compile_error!("process supervision supports only Linux and macOS");

pub(crate) mod handoff;

pub(crate) const MODE: &str = "--bart-process-supervisor";
const DETACHED_MODE: &str = "--bart-detached";

pub(crate) const DETACHED_EXEC_FAILED: &str = "bart: cannot execute detached process: ";

pub fn dispatch() -> Option<ExitCode> {
    match std::env::args_os().nth(1)?.to_str()? {
        MODE => Some(supervise()),
        DETACHED_MODE => Some(detached_main()),
        _ => None,
    }
}

pub fn detached_via(
    executable: impl AsRef<std::ffi::OsStr>,
    program: impl AsRef<std::ffi::OsStr>,
) -> std::process::Command {
    let mut command = std::process::Command::new(executable);
    command.arg(DETACHED_MODE).arg(program);
    command
}

pub(crate) fn kill_group(id: Option<u32>) {
    if let Some(pid) = id.and_then(|id| Pid::from_raw(id.cast_signed())) {
        let _ = rustix::process::kill_process_group(pid, Signal::KILL);
    }
}

fn detached_error(args: std::fmt::Arguments<'_>) {
    use std::io::IsTerminal as _;
    let mut output = io::stderr().lock();
    crate::terminal_text::Display::new(output.is_terminal()).push(&format!("{args}\n"), |text| {
        let _ = output.write_all(text.as_bytes());
    });
}

fn detached_main() -> ExitCode {
    if let Err(error) = rustix::process::setsid() {
        detached_error(format_args!("bart: cannot detach process: {error}"));
        return ExitCode::FAILURE;
    }
    let mut args = std::env::args_os().skip(2);
    let Some(program) = args.next() else {
        return ExitCode::FAILURE;
    };
    let error = std::process::Command::new(program).args(args).exec();
    detached_error(format_args!("{DETACHED_EXEC_FAILED}{error}"));
    ExitCode::from(127)
}

pub(crate) const FRAME_BYTES: usize = 4096;
pub(crate) const CLEANUP: Duration = Duration::from_secs(5);
const EXEC_DIAGNOSTIC_NAME_BYTES: usize = 1024;

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) enum Request {
    Start { exit_on_exec: bool },
    Interrupt {},
    Kill {},
    Detach {},
}
#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) enum Event {
    Started {},
    SpawnFailed { reason: String },
    Detaching {},
    Detached {},
    TargetExited { status: i32, survivors: bool },
    Empty {},
    Failed { reason: String },
}
fn report(control: &mut UnixStream, event: Event) -> io::Result<()> {
    let mut bytes = serde_json::to_vec(&event)?;
    if bytes.len() >= FRAME_BYTES {
        return Err(io::Error::other("process monitor event exceeds limit"));
    }
    bytes.push(b'\n');
    write_nonblocking(control, &bytes, Duration::from_secs(10))
}

fn write_nonblocking(
    control: &mut UnixStream,
    mut remaining: &[u8],
    timeout: Duration,
) -> io::Result<()> {
    use rustix::event::{PollFd, PollFlags, Timespec, poll};
    let deadline = Instant::now() + timeout;
    while !remaining.is_empty() {
        match control.write(remaining) {
            Ok(0) => return Err(io::Error::from(io::ErrorKind::WriteZero)),
            Ok(written) => remaining = &remaining[written..],
            Err(error) if error.kind() == io::ErrorKind::Interrupted => {}
            Err(error) if error.kind() == io::ErrorKind::WouldBlock => {
                let Some(wait) = deadline.checked_duration_since(Instant::now()) else {
                    return Err(io::Error::from(io::ErrorKind::TimedOut));
                };
                let timeout = Timespec::try_from(wait).map_err(io::Error::other)?;
                let mut fds = [PollFd::new(control, PollFlags::OUT)];
                match poll(&mut fds, Some(&timeout)) {
                    Ok(0) => return Err(io::Error::from(io::ErrorKind::TimedOut)),
                    Ok(_) | Err(rustix::io::Errno::INTR) => {}
                    Err(error) => return Err(error.into()),
                }
            }
            Err(error) => return Err(error),
        }
    }
    Ok(())
}

fn exec_failure(
    control: &mut UnixStream,
    null: &std::fs::File,
    program: &std::ffi::OsStr,
    error: &io::Error,
) -> io::Result<()> {
    let name = program.to_string_lossy();
    let (code, reason) = if error.kind() == io::ErrorKind::NotFound {
        let detail = if !program.as_encoded_bytes().contains(&b'/') {
            "command not found".to_owned()
        } else if std::fs::metadata(program).is_ok() {
            "No such file or directory (missing interpreter)".to_owned()
        } else {
            crate::terminal_text::io_reason(error)
        };
        (127, detail)
    } else if error.kind() == io::ErrorKind::PermissionDenied
        && std::fs::metadata(program).is_ok_and(|meta| meta.is_dir())
    {
        (126, "Is a directory".to_owned())
    } else {
        (126, crate::terminal_text::io_reason(error))
    };
    control.set_nonblocking(false)?;
    report(control, Event::Started {})?;
    let shown = crate::detail_excerpt::head(&name, EXEC_DIAGNOSTIC_NAME_BYTES);
    let ellipsis = if shown.len() < name.len() { "..." } else { "" };
    let _ = writeln!(io::stderr(), "{shown}{ellipsis}: {reason}");
    let _ = io::stderr().flush();
    rustix::stdio::dup2_stdin(null)?;
    rustix::stdio::dup2_stdout(null)?;
    rustix::stdio::dup2_stderr(null)?;
    report(
        control,
        Event::TargetExited {
            status: code << 8,
            survivors: false,
        },
    )?;
    report(control, Event::Empty {})
}

fn supervise() -> ExitCode {
    if rustix::process::setsid().is_err() {
        return ExitCode::FAILURE;
    }
    if run().is_ok() {
        ExitCode::SUCCESS
    } else {
        ExitCode::FAILURE
    }
}
fn run() -> io::Result<()> {
    let socket = std::env::var_os("BART_SUPERVISOR_SOCKET")
        .ok_or_else(|| io::Error::other("missing control socket"))?;
    let mut control = UnixStream::connect(socket)?;
    control.set_read_timeout(Some(Duration::from_secs(10)))?;
    let mut frame = Vec::new();
    loop {
        let mut byte = [0];
        control.read_exact(&mut byte)?;
        frame.push(byte[0]);
        if frame.len() > FRAME_BYTES {
            return Err(io::Error::other("process monitor request exceeds limit"));
        }
        if byte[0] == b'\n' {
            break;
        }
    }
    let Request::Start { exit_on_exec } = serde_json::from_slice::<Request>(&frame)? else {
        return Err(io::Error::other("expected process monitor Start"));
    };
    control.set_read_timeout(None)?;
    control.set_nonblocking(true)?;
    let mut tracker = sys::Tracker::new()?;
    let wake = Wake::new()?;
    let null = std::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .open("/dev/null")?;
    let mut args = std::env::args_os().skip(2);
    let program = args
        .next()
        .ok_or_else(|| io::Error::other("missing target"))?;
    let adopt = std::env::var_os("BART_SUPERVISOR_ADOPT").is_some_and(|value| value == "1");
    let target = std::process::Command::new(&program)
        .args(args)
        .env_remove("BART_SUPERVISOR_SOCKET")
        .env_remove("BART_SUPERVISOR_ADOPT")
        .env_remove("BART_SESSION_SETTINGS")
        .stdin(Stdio::inherit())
        .stdout(Stdio::inherit())
        .stderr(Stdio::inherit())
        .process_group(0)
        .spawn();
    let target = match target {
        Ok(child) => Pid::from_raw(child.id().cast_signed()).expect("positive child pid"),
        Err(error) if exit_on_exec => {
            exec_failure(&mut control, &null, &program, &error)?;
            return tracker.release();
        }
        Err(error) => {
            report(
                &mut control,
                Event::SpawnFailed {
                    reason: crate::terminal_text::io_reason(&error),
                },
            )?;
            return tracker.release();
        }
    };
    let mut scope = Scope {
        tracker,
        wake,
        target: Some(target),
        status: None,
        cleanup_deadline: None,
    };
    let result = (|| {
        scope.tracker.start(target)?;
        rustix::stdio::dup2_stdin(&null)?;
        rustix::stdio::dup2_stdout(&null)?;
        rustix::stdio::dup2_stderr(&null)?;
        report(&mut control, Event::Started {})?;
        scope.run(&mut control, adopt)
    })();
    if let Err(error) = result {
        let cleanup = scope.cleanup();
        let release = scope.tracker.release();
        let reason = match cleanup.and(release) {
            Ok(()) => error.to_string(),
            Err(cleanup) => format!("{error}; cleanup failed: {cleanup}"),
        };
        let reason = reason[..reason.floor_char_boundary(FRAME_BYTES / 8)].to_owned();
        let _ = report(
            &mut control,
            Event::Failed {
                reason: reason.clone(),
            },
        );
        return Err(io::Error::other(reason));
    }
    Ok(())
}

struct Wake {
    signals: UnixStream,
}
impl Wake {
    fn new() -> io::Result<Self> {
        let (signals, notify) = UnixStream::pair()?;
        signals.set_nonblocking(true)?;
        notify.set_nonblocking(true)?;
        signal_hook::low_level::pipe::register(signal_hook::consts::SIGCHLD, notify)?;
        Ok(Self { signals })
    }
    fn drain(&self) -> io::Result<()> {
        let mut bytes = [0; 64];
        loop {
            match (&self.signals).read(&mut bytes) {
                Ok(_) => {}
                Err(error) if error.kind() == io::ErrorKind::WouldBlock => return Ok(()),
                Err(error) if error.kind() == io::ErrorKind::Interrupted => {}
                Err(error) => return Err(error),
            }
        }
    }
    fn wait(
        &self,
        inputs: [Option<BorrowedFd<'_>>; 2],
        timeout: Option<Duration>,
    ) -> io::Result<()> {
        use rustix::event::{PollFd, PollFlags, Timespec, poll};
        let mut fds = std::array::from_fn::<_, 3, _>(|_| PollFd::new(&self.signals, PollFlags::IN));
        for (slot, input) in fds[1..].iter_mut().zip(inputs.iter().flatten()) {
            *slot = PollFd::new(input, PollFlags::IN);
        }
        let timeout = timeout
            .map(Timespec::try_from)
            .transpose()
            .map_err(io::Error::other)?;
        match poll(
            &mut fds[..=inputs.iter().flatten().count()],
            timeout.as_ref(),
        ) {
            Ok(_) | Err(rustix::io::Errno::INTR) => Ok(()),
            Err(error) => Err(error.into()),
        }
    }
}

struct Scope {
    tracker: sys::Tracker,
    wake: Wake,
    target: Option<Pid>,
    status: Option<i32>,
    cleanup_deadline: Option<Instant>,
}
impl Scope {
    fn reap(&mut self) -> io::Result<()> {
        if let Some(status) = self.tracker.reap()? {
            self.status = Some(status);
            self.target = None;
        }
        Ok(())
    }
    fn cleanup(&mut self) -> io::Result<()> {
        let deadline = *self
            .cleanup_deadline
            .get_or_insert_with(|| Instant::now() + CLEANUP);
        let mut failure = None;
        loop {
            if let Some(target) = self.target {
                let _ = kill_process(target, Signal::STOP);
            }
            let attempt = (|| {
                self.wake.drain()?;
                self.tracker.kill()?;
                if let Some(target) = self.target {
                    let _ = kill_process(target, Signal::KILL);
                }
                self.reap()?;
                self.tracker.refresh()?;
                io::Result::Ok(self.target.is_none() && !self.tracker.live()?)
            })();
            match attempt {
                Ok(true) => return Ok(()),
                Ok(false) => {}
                Err(error) => failure = Some(error),
            }
            let now = Instant::now();
            if now >= deadline {
                return Err(failure.unwrap_or_else(|| {
                    io::Error::new(
                        io::ErrorKind::TimedOut,
                        "descendants did not empty before cleanup deadline",
                    )
                }));
            }
            let left = deadline - now;
            let timeout = self
                .tracker
                .timeout()
                .map_or(left, |timeout| timeout.min(left));
            if let Err(error) = self.wake.wait([None, None], Some(timeout)) {
                failure = Some(error);
            }
        }
    }
    fn detached(&mut self, mut streams: [Option<std::os::fd::OwnedFd>; 2]) -> io::Result<()> {
        loop {
            self.wake.drain()?;
            self.reap()?;
            self.tracker.refresh()?;
            for stream in &mut streams {
                handoff::drain(stream)?;
            }
            if self.target.is_none() && !self.tracker.live()? && streams.iter().all(Option::is_none)
            {
                return self.tracker.release();
            }
            self.wake.wait(
                streams
                    .each_ref()
                    .map(|stream| stream.as_ref().map(AsFd::as_fd)),
                self.tracker.timeout(),
            )?;
        }
    }

    fn run(&mut self, control: &mut UnixStream, adopt: bool) -> io::Result<()> {
        let mut reported = false;
        let mut pending = Vec::new();
        loop {
            self.wake.drain()?;
            self.reap()?;
            let mut input = [0; FRAME_BYTES];
            let mut kill = false;
            loop {
                match control.read(&mut input) {
                    Ok(0) => {
                        kill = true;
                        break;
                    }
                    Ok(n) => {
                        for &byte in &input[..n] {
                            pending.push(byte);
                            if pending.len() > FRAME_BYTES {
                                return Err(io::Error::other(
                                    "process monitor request exceeds limit",
                                ));
                            }
                            if byte == b'\n' {
                                match serde_json::from_slice::<Request>(&pending)? {
                                    Request::Kill {} => kill = true,
                                    Request::Detach {} => {
                                        if kill || !adopt {
                                            return Err(io::Error::other(
                                                "cannot detach this scope",
                                            ));
                                        }
                                        report(control, Event::Detaching {})?;
                                        let streams = handoff::receive(control)?;
                                        report(control, Event::Detached {})?;
                                        return self.detached(streams);
                                    }
                                    Request::Interrupt {} => {
                                        // Only signal the still-unreaped target, in this namespace.
                                        if let Some(target) = self.target {
                                            let _ = kill_process(target, Signal::INT);
                                        }
                                    }
                                    Request::Start { .. } => {
                                        return Err(io::Error::other(
                                            "duplicate process monitor Start",
                                        ));
                                    }
                                }
                                pending.clear();
                            }
                        }
                    }
                    Err(error) if error.kind() == io::ErrorKind::WouldBlock => break,
                    Err(error) if error.kind() == io::ErrorKind::Interrupted => {}
                    Err(error) => return Err(error),
                }
            }
            if kill || (!adopt && self.status.is_some()) {
                self.cleanup()?;
            }
            self.reap()?;
            self.tracker.refresh()?;
            let survivors = self.tracker.live()?;
            if let Some(status) = self.status
                && !reported
            {
                if let Err(error) = report(control, Event::TargetExited { status, survivors }) {
                    if !survivors && self.target.is_none() {
                        return self.tracker.release();
                    }
                    return Err(error);
                }
                reported = true;
            }
            if !survivors && self.target.is_none() {
                self.tracker.release()?;
                let _ = report(control, Event::Empty {});
                return Ok(());
            }
            self.wake
                .wait([Some(control.as_fd()), None], self.tracker.timeout())?;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn report_waits_when_nonblocking_control_socket_is_temporarily_full() {
        let (mut writer, mut reader) = UnixStream::pair().unwrap();
        writer.set_nonblocking(true).unwrap();
        let filler = [b'x'; 4096];
        let mut filled = 0usize;
        loop {
            match writer.write(&filler) {
                Ok(n) => filled += n,
                Err(error) if error.kind() == io::ErrorKind::WouldBlock => break,
                Err(error) => panic!("unexpected fill error: {error}"),
            }
        }
        let drainer = std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(20));
            let mut drained = Vec::new();
            let mut buf = [0u8; 8192];
            while drained.len() < filled || !drained.ends_with(b"\n") {
                let n = reader.read(&mut buf).unwrap();
                if n == 0 {
                    break;
                }
                drained.extend_from_slice(&buf[..n]);
            }
            drained.split_off(filled)
        });
        report(&mut writer, Event::Started {}).expect("report should wait for writable socket");
        let tail = drainer.join().unwrap();
        let event: Event = serde_json::from_slice(&tail).unwrap();
        assert!(matches!(event, Event::Started {}));
    }
}
