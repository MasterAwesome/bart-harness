use super::{Screen, ScreenBackend, palette};
use crate::signals::{JobControl, Terminations};
use decode::Decoder;
use ratatui::crossterm::{
    cursor,
    event::{
        DisableBracketedPaste, DisableFocusChange, DisableMouseCapture, EnableBracketedPaste,
        EnableFocusChange, EnableMouseCapture, KeyboardEnhancementFlags,
        PopKeyboardEnhancementFlags, PushKeyboardEnhancementFlags,
    },
    execute,
    terminal::{self, EnterAlternateScreen, LeaveAlternateScreen},
};
use std::{
    io::{self, Stdout, Write as _, stdout},
    os::fd::AsRawFd as _,
    sync::{
        Arc,
        atomic::{AtomicU8, Ordering},
    },
};
use termina::Event;
use tokio::{
    signal::unix::{Signal, SignalKind, signal},
    sync::Notify,
};

mod decode;

const RAW: u8 = 1;
const TITLE: u8 = 2;
const KEYS: u8 = 4;
const SCREEN: u8 = 8;
const MOUSE: u8 = 16;
const FOCUS: u8 = 32;

static OWNED: AtomicU8 = AtomicU8::new(0);

pub(super) fn size() -> io::Result<(u16, u16)> {
    let window = rustix::termios::tcgetwinsize(stdout())?;
    Ok((window.ws_col, window.ws_row))
}

pub(super) fn start() -> io::Result<(Screen, InputMode)> {
    let (width, height) = size()?;
    if height < 3 {
        return Err(io::Error::other(
            "the interactive terminal needs at least three rows",
        ));
    }
    crate::terminal_text::install_sink();
    let input_mode = InputMode(stdout());
    enter()?;
    let screen = ratatui::Terminal::with_options(
        ScreenBackend::new(stdout()),
        ratatui::TerminalOptions {
            viewport: ratatui::Viewport::Fixed(ratatui::layout::Rect::new(0, 0, width, height)),
        },
    )?;
    Ok((screen, input_mode))
}

fn enter() -> io::Result<()> {
    terminal::enable_raw_mode()?;
    OWNED.fetch_or(RAW, Ordering::SeqCst);
    reassert()?;
    let mut output = stdout().lock();
    execute!(output, EnableBracketedPaste)?;
    write!(output, "\x1b[22;2t")?;
    OWNED.fetch_or(TITLE, Ordering::SeqCst);
    execute!(output, EnterAlternateScreen)?;
    OWNED.fetch_or(SCREEN, Ordering::SeqCst);
    execute!(
        output,
        PushKeyboardEnhancementFlags(KeyboardEnhancementFlags::DISAMBIGUATE_ESCAPE_CODES)
    )?;
    OWNED.fetch_or(KEYS, Ordering::SeqCst);
    execute!(output, EnableMouseCapture)?;
    OWNED.fetch_or(MOUSE, Ordering::SeqCst);
    execute!(output, EnableFocusChange)?;
    OWNED.fetch_or(FOCUS, Ordering::SeqCst);
    Ok(())
}

pub(super) fn suspend() -> io::Result<()> {
    restore_input(&mut stdout());
    crate::signals::stop_job()?;
    enter()
}

pub(super) fn reassert() -> io::Result<()> {
    use rustix::termios::{self, OptionalActions, SpecialCodeIndex};
    let input = io::stdin();
    let mut mode = termios::tcgetattr(&input)?;
    mode.make_raw();
    mode.special_codes[SpecialCodeIndex::VMIN] = 0;
    mode.special_codes[SpecialCodeIndex::VTIME] = 0;
    Ok(termios::tcsetattr(&input, OptionalActions::Now, &mode)?)
}

pub(super) struct InputMode(Stdout);

impl Drop for InputMode {
    fn drop(&mut self) {
        restore_input(&mut self.0);
        crate::terminal_text::remove_sink();
    }
}

pub(crate) fn restore_after_panic() {
    let mut output = stdout();
    if OWNED.load(Ordering::SeqCst) & SCREEN != 0 {
        let _ = execute!(output, terminal::EndSynchronizedUpdate);
    }
    restore_input(&mut output);
    crate::terminal_text::remove_sink();
}

fn restore_input(output: &mut impl io::Write) {
    let owned = OWNED.swap(0, Ordering::SeqCst);
    if owned == 0 {
        return;
    }
    if owned & FOCUS != 0 {
        let _ = execute!(output, DisableFocusChange);
    }
    if owned & MOUSE != 0 {
        let _ = execute!(output, DisableMouseCapture);
    }
    if owned & KEYS != 0 {
        let _ = execute!(output, PopKeyboardEnhancementFlags);
    }
    if owned & SCREEN != 0 {
        let _ = execute!(output, LeaveAlternateScreen);
    }
    if owned & TITLE != 0 {
        let _ = write!(output, "\x1b[23;2t");
    }
    let _ = execute!(output, DisableBracketedPaste, cursor::Show);
    let _ = terminal::disable_raw_mode();
}

#[derive(Debug)]
pub(super) enum ReadEvent {
    Terminal(Event),
    Theme(Box<palette::Theme>),
    Refused(&'static str),
    Suspend,
    Continued,
    Terminate,
    Resized,
}

pub(super) struct InputReader {
    stdin: Stdin,
    decoder: Decoder,
    resize: Signal,
    terminations: Option<Terminations>,
    job_control: JobControl,
}

impl InputReader {
    pub(super) fn new(terminations: Terminations, job_control: JobControl) -> io::Result<Self> {
        Ok(Self {
            resize: signal(SignalKind::window_change())?,
            stdin: Stdin::new()?,
            decoder: Decoder::new(),
            terminations: Some(terminations),
            job_control,
        })
    }

    pub(super) async fn recv(&mut self) -> io::Result<ReadEvent> {
        let termination = async {
            match &mut self.terminations {
                Some(terminations) => terminations.requested().await,
                None => std::future::pending().await,
            }
        };
        tokio::select! {
            biased;
            _ = termination => {
                self.terminations = None;
                Ok(ReadEvent::Terminate)
            }
            Some(()) = self.job_control.stop.recv() => Ok(ReadEvent::Suspend),
            Some(()) = self.job_control.continued.recv() => Ok(ReadEvent::Continued),
            Some(()) = self.resize.recv() => Ok(ReadEvent::Resized),
            event = self.decoder.recv(&mut self.stdin) => event,
        }
    }
}

struct Readiness {
    input: Notify,
    stop: mio::Waker,
}

struct Stdin {
    ready: Arc<Readiness>,
    driver: tokio::task::JoinHandle<io::Result<()>>,
}

impl Stdin {
    fn new() -> io::Result<Self> {
        use mio::{Events, Interest, Poll, Token, Waker, unix::SourceFd};

        const INPUT: Token = Token(0);
        const STOP: Token = Token(1);

        let mut poll = Poll::new()?;
        let mut input = SourceFd(&io::stdin().as_raw_fd());
        poll.registry()
            .register(&mut input, INPUT, Interest::READABLE)?;
        let ready = Arc::new(Readiness {
            input: Notify::new(),
            stop: Waker::new(poll.registry(), STOP)?,
        });
        let listener = ready.clone();
        let driver = tokio::task::spawn_blocking(move || {
            let mut events = Events::with_capacity(2);
            loop {
                match poll.poll(&mut events, None) {
                    Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
                    other => other?,
                }
                for event in &events {
                    if event.token() == STOP {
                        return Ok(());
                    }
                    if event.is_read_closed() || event.is_error() {
                        return Err(io::Error::new(
                            io::ErrorKind::BrokenPipe,
                            "the terminal closed",
                        ));
                    }
                    listener.input.notify_one();
                }
            }
        });
        Ok(Self { ready, driver })
    }

    async fn read(&mut self, data: &mut Vec<u8>) -> io::Result<()> {
        data.reserve(4096);
        loop {
            match rustix::io::retry_on_intr(|| {
                rustix::io::read(io::stdin(), rustix::buffer::spare_capacity(data))
            }) {
                Ok(0) | Err(rustix::io::Errno::AGAIN) => tokio::select! {
                    result = &mut self.driver => return result?,
                    () = self.ready.input.notified() => {}
                },
                Ok(_) => return Ok(()),
                Err(e) => return Err(e.into()),
            }
        }
    }
}

impl Drop for Stdin {
    fn drop(&mut self) {
        let _ = self.ready.stop.wake();
    }
}
