use crate::tui::palette::Ink;
use crate::{agent::Settings, preferences::Current, provider::Provider, record::Sessions};

use bart_core::session::{self, Event as UiEvent};
use ratatui::crossterm::{self, execute, terminal};
use ratatui::{Terminal, style::Color};
use std::{
    collections::VecDeque,
    io::{self, IsTerminal as _, Stdout},
    ops::ControlFlow,
    path::Path,
    sync::Arc,
    time::{Duration, Instant},
};
use termina::Event;

mod agents;
mod app;
mod clipboard;
mod composer;
mod highlight;
mod input;
mod links;
mod markdown;
mod mention;
mod palette;
mod paste;
mod picker;
mod progress;
mod scrollback;
mod search;
mod selection;
mod status;
mod tasks;
mod text;
mod transcript;

mod viewer;
mod widgets;

use app::{App, Effect, Msg};
use tasks::Tasks;
enum Next {
    Quit(String),
    Exec(crate::relaunch::Plan),
}
pub(crate) use input::restore_after_panic;
use input::{InputReader, ReadEvent, start};

const STREAM_INTERVAL: Duration = Duration::from_millis(16);
const INPUT_INTERVAL: Duration = Duration::from_millis(4);
const SPIN_INTERVAL: Duration = Duration::from_millis(100);
const LOGO_GLIDE_INTERVAL: Duration = Duration::from_millis(1600);
const SPIN: [&str; 10] = ["⠋", "⠙", "⠹", "⠸", "⠼", "⠴", "⠦", "⠧", "⠇", "⠏"];

const MAX_DRAFT_BYTES: usize = 1024 * 1024;

type ScreenBackend = ratatui::backend::CrosstermBackend<Stdout>;
type Screen = Terminal<ScreenBackend>;

static THEME: std::sync::OnceLock<palette::Theme> = std::sync::OnceLock::new();

fn theme() -> palette::Theme {
    THEME.get().copied().unwrap_or_default()
}

fn brand() -> Color {
    theme().color(Ink::Brand)
}

pub(crate) async fn run(
    runtime: bart_core::Runtime,
    launch: Option<bart_core::runtime::Launch>,
    preferences: Current,
    terminations: crate::signals::Terminations,
) -> Result<(), String> {
    let failed = |error: io::Error| format!("terminal error: {error}");
    let job_control = crate::signals::JobControl::listen().map_err(failed)?;
    let (mut screen, input_mode) = start().map_err(failed)?;
    let mut input = match InputReader::new(terminations, job_control) {
        Ok(input) => input,
        Err(error) => {
            finish(screen);
            return Err(failed(error));
        }
    };
    let runtime = Arc::new(runtime);
    let result = launched(
        &mut screen,
        &mut input,
        runtime.clone(),
        launch,
        preferences,
    )
    .await;
    drop(input);
    finish(screen);
    drop(input_mode);
    match result? {
        Some(Next::Exec(plan)) => {
            if runtime.is_temporary() {
                return Err("cannot switch directories in a temporary run".into());
            }
            runtime.services().drain().await;
            Err(format!("cannot switch session: {}", plan.execute()))
        }
        exit @ (Some(Next::Quit(_)) | None) => {
            if runtime.is_temporary() {
                return Ok(());
            }
            if let Some(Next::Quit(id)) = exit {
                resume_command(format_args!("$ bart --session {id}"));
            } else {
                crate::terminal_text::stdout_line(format_args!(
                    "To resume the latest session in {}:",
                    runtime.cwd().display()
                ));
                resume_command(format_args!("$ bart --resume"));
            }
            Ok(())
        }
    }
}

fn resume_command(command: std::fmt::Arguments<'_>) {
    let styled = io::stdout().is_terminal()
        && std::env::var_os("NO_COLOR").is_none()
        && std::env::var_os("TERM").is_some_and(|term| term != "dumb");
    if styled {
        let _ = execute!(
            io::stdout(),
            crossterm::style::SetAttribute(crossterm::style::Attribute::Italic)
        );
    }
    crate::terminal_text::stdout_line(command);
    if styled {
        let _ = execute!(
            io::stdout(),
            crossterm::style::SetAttribute(crossterm::style::Attribute::NoItalic)
        );
    }
}

async fn launched(
    screen: &mut Screen,
    input: &mut InputReader,
    runtime: Arc<bart_core::Runtime>,
    launch: Option<bart_core::runtime::Launch>,
    preferences: Current,
) -> Result<Option<Next>, String> {
    let failed = |error: io::Error| format!("terminal error: {error}");
    let first_run = launch.is_none();
    let (settings, source) = match launch {
        Some(launch) => (launch.settings, launch.source),
        None => (
            Settings {
                provider: Provider::named("chatgpt", Path::new(""))
                    .map_err(io::Error::other)
                    .map_err(failed)?,
                model: String::new(),
                reasoning_effort: None,
            },
            crate::agent::SessionSource::New,
        ),
    };
    let mut app = App::new(
        settings,
        preferences,
        runtime,
        screen.get_frame().area().as_size(),
        first_run,
    );
    let effects = app.update(Msg::Begin(source));
    interact(screen, app, input, effects).await.map_err(failed)
}

struct Running {
    driver: session::Driver,
    handle: session::Handle,
}

enum HostEffect {
    CopyToTerminal { text: String, what: String },
    Suspend,
    Reassert,
    Quit,
    Exec(crate::relaunch::Plan),
}

struct Frontend {
    tasks: Tasks,
    running: Option<Running>,
    events: session::Receiver,
    registry_changes: Option<tokio::sync::watch::Receiver<()>>,
    sessions: Sessions,
}

impl Frontend {
    fn new(sessions: Sessions) -> Self {
        Self {
            tasks: Tasks::default(),
            running: None,
            events: session::empty_receiver(),
            registry_changes: None,
            sessions,
        }
    }

    fn next_effect(&mut self, app: &mut App, effects: &mut VecDeque<Effect>) -> Option<HostEffect> {
        while let Some(effect) = effects.pop_front() {
            if let Some(host) = self.apply(app, effect, effects) {
                return Some(host);
            }
        }
        None
    }

    fn apply(
        &mut self,
        app: &mut App,
        effect: Effect,
        effects: &mut VecDeque<Effect>,
    ) -> Option<HostEffect> {
        match effect {
            Effect::Spawn(ticket, task) => self.tasks.start(
                ticket,
                task,
                self.running.as_ref().map(|active| &active.handle),
            ),
            Effect::Cancel(kind) => self.tasks.cancel(kind),
            Effect::Send(command) => {
                let refused = match &self.running {
                    Some(active) => active
                        .handle
                        .send(command)
                        .err()
                        .map(|failed| failed.command),
                    None => Some(command),
                };
                if let Some(command) = refused {
                    effects.extend(app.update(Msg::CommandRefused(command)));
                }
            }
            Effect::Approve { answer, allow } => answer.send(allow),
            Effect::Enqueue { pending, delivery } => {
                let result = pending.submit(|input| {
                    let Some(active) = &self.running else {
                        return Err(input.reject(crate::agent::InputError::Closed));
                    };
                    active.handle.submit(input, delivery)
                });
                effects.extend(app.update(Msg::Submitted { result, delivery }));
            }
            Effect::Recall { id, composer } => {
                let removed = self
                    .running
                    .as_ref()
                    .is_some_and(|active| active.handle.withdraw(&id));
                effects.extend(app.update(Msg::Recalled(id, removed.then_some(composer))));
            }
            Effect::CancelSwitch => {
                if let Some(active) = &self.running {
                    active.handle.cancel_switch();
                }
            }
            Effect::Interrupt { resend } => {
                if let Some(active) = &self.running {
                    active.handle.interrupt(resend);
                }
            }
            Effect::RebindRegistry => {
                self.registry_changes = app.session_view().map(|s| s.registry().changes());
            }
            Effect::Open {
                next,
                close: ticket,
                delete_previous,
            } => {
                let (driver, handle, updates) = session::spawn(*next);
                self.events = updates;
                if let Some(old) = self.running.replace(Running { driver, handle }) {
                    let id = old.handle.state().id();
                    self.tasks.start(
                        ticket,
                        tasks::Task::Close {
                            ticket,
                            driver: old.driver,
                            sessions: self.sessions.clone(),
                            delete: delete_previous.as_deref() == Some(id),
                            id: id.to_owned(),
                        },
                        None,
                    );
                }

                self.registry_changes = app.session_view().map(|s| s.registry().changes());
            }
            Effect::Host(host) => return Some(host),
        }
        None
    }
}

async fn stop(driver: &mut session::Driver) -> Result<(), String> {
    let finish = driver.stop().await.map_err(|error| error.to_string())?;
    crate::report_finish(finish)
}

async fn interact(
    screen: &mut Screen,
    mut app: App,
    input: &mut InputReader,
    effects: Vec<Effect>,
) -> io::Result<Option<Next>> {
    let mut runtime = Frontend::new(app.sessions());
    let mut result = {
        let run = event_loop(screen, &mut app, input, &mut runtime, effects.into());
        tokio::pin!(run);
        tokio::select! {
            biased;
            result = &mut run => result,
            () = links::init() => run.await,
        }
    };
    let mut failures = Vec::new();
    let mut closed = None;
    runtime.tasks.cancel(tasks::Kind::Copy);
    if let Some(active) = &mut runtime.running {
        let id = active.handle.state().id();
        match stop(&mut active.driver).await {
            Ok(()) => closed = Some(id),
            Err(error) => failures.push(format!("session {id}: {error}")),
        }
    }
    failures.extend(runtime.tasks.finish(app.sessions()).await);
    if let Ok(Some(Next::Quit(id))) = &result
        && closed == Some(id.as_str())
    {
        match tasks::delete_if_empty(runtime.sessions, id).await {
            Ok(false) => result = Ok(None),
            Ok(true) => {}
            Err(error) => failures.push(error),
        }
    }
    if failures.is_empty() {
        result
    } else {
        if let Err(error) = result {
            failures.insert(0, error.to_string());
        }
        Err(io::Error::other(failures.join("; ")))
    }
}

async fn event_loop(
    screen: &mut Screen,
    app: &mut App,
    input: &mut InputReader,
    runtime: &mut Frontend,
    mut effects: VecDeque<Effect>,
) -> io::Result<Option<Next>> {
    enum Redraw {
        Normal,
        Input,
    }
    let mut pending = Some(Redraw::Normal);
    let mut next_frame = Instant::now();
    let mut next_input = next_frame;
    let mut next_spin = next_frame;
    let mut title = String::new();
    loop {
        if let ControlFlow::Break(next) = run_effects(screen, app, runtime, &mut effects)? {
            return Ok(next);
        }
        if Instant::now() >= next_frame
            && let Some(redraw) = pending.take()
        {
            paint_frame(screen, app, &mut effects, &mut title)?;
            let painted = Instant::now();
            next_frame = painted + STREAM_INTERVAL;
            if matches!(redraw, Redraw::Input) {
                next_input = painted + INPUT_INTERVAL;
            }
            if !effects.is_empty() {
                continue;
            }
        }
        let now = Instant::now();
        if app.spinning() && next_spin <= now {
            next_spin = now + SPIN_INTERVAL;
        }
        let dirty = pending.is_some();
        let deadline = app.deadline(dirty, next_frame, next_spin);
        let live_visible = app.live_visible();
        let msg = tokio::select! {
            () = crate::terminal_text::line_ready() => Msg::Wake,
            () = async {
                match app.visible_live() {
                    Some(live) => live.changed().await,
                    None => std::future::pending().await,
                }
            }, if !dirty && live_visible => Msg::Wake,
            event = input.recv() => Msg::Input(event?),
            () = async {
                match app.session_view().and_then(crate::agent::View::agents) {
                    Some(agents) => agents.changed().await,
                    None => std::future::pending().await,
                }
            } => Msg::AgentsChanged,
            Some(batch) = runtime.events.recv(), if !app.active_task(tasks::Kind::Rewind) => Msg::Events(batch),
            Some(done) = runtime.tasks.next() => match done {
                tasks::Done {
                    ticket: tasks::Ticket { kind: tasks::Kind::Open | tasks::Kind::Validate, .. },
                    result: tasks::TaskResult::Opened(Err(error)) | tasks::TaskResult::Failed(error),
                } if app.starting() => return Err(io::Error::other(error)),
                done => Msg::Done(done),
            },
            changed = async {
                match &mut runtime.registry_changes {
                    Some(changes) => changes.changed().await,
                    None => std::future::pending().await,
                }
            } => {
                if changed.is_err() {
                    runtime.registry_changes = None;
                }
                Msg::RegistryChanged
            },
            () = async {
                match deadline {
                    Some(at) => tokio::time::sleep_until(at.into()).await,
                    None => std::future::pending().await,
                }
            } => Msg::Timer,
            () = tokio::time::sleep(LOGO_GLIDE_INTERVAL), if !dirty && app.ambient_glide() => {
                app.glide_logo(screen)?;
                continue;
            },
            error = async {
                match &mut runtime.running {
                    Some(active) => active.driver.ended().await,
                    None => std::future::pending().await,
                }
            } => return Err(error),
        };
        match &msg {
            Msg::Input(ReadEvent::Terminal(Event::Key(_) | Event::Paste(_))) => {
                next_frame = next_frame.min(next_input);
                pending = Some(Redraw::Input);
            }
            Msg::Done(tasks::Done {
                result: tasks::TaskResult::Opened(_) | tasks::TaskResult::FilesIndexed(_),
                ..
            })
            | Msg::Input(ReadEvent::Theme(_)) => {
                next_frame = Instant::now();
                pending.get_or_insert(Redraw::Normal);
            }
            Msg::Events(batch) if !live_visible && batch.iter().all(is_delta) => {}
            _ => {
                pending.get_or_insert(Redraw::Normal);
            }
        }
        effects.extend(app.update(msg));
    }
}

fn is_delta(event: &UiEvent) -> bool {
    matches!(
        event,
        UiEvent::Text(_)
            | UiEvent::Reasoning(_)
            | UiEvent::ToolBytes(_)
            | UiEvent::Generating(_)
            | UiEvent::CompactingBytes(_)
            | UiEvent::CompactionText(_)
    )
}

fn paint_frame(
    screen: &mut Screen,
    app: &mut App,
    effects: &mut VecDeque<Effect>,
    title: &mut String,
) -> io::Result<()> {
    use std::io::Write as _;

    effects.extend(app.update(Msg::Size(input::size()?.into())));
    let jobs = app
        .session_view()
        .map_or(0, crate::agent::View::running_jobs);
    effects.extend(app.update(Msg::PrepareFrame));
    if app.drawable() {
        let diagnostic = app.pending_diagnostic();
        let painted = app.draw(screen, jobs).inspect_err(|_| {
            app.update(Msg::Painted(None));
        })?;
        effects.extend(app.update(Msg::Painted(Some(painted))));
        if let Some(line) = diagnostic {
            crate::terminal_text::line_shown(&line);
        }
    }
    let next = app.title();
    if next != title {
        let mut stdout = io::stdout().lock();
        write!(
            stdout,
            "\x1b]2;bart · {}\x1b\\",
            next.replace(['\n', '\t'], " ")
        )?;
        stdout.flush()?;
        next.clone_into(title);
    }
    Ok(())
}

fn run_effects(
    screen: &mut Screen,
    app: &mut App,
    runtime: &mut Frontend,
    effects: &mut VecDeque<Effect>,
) -> io::Result<ControlFlow<Option<Next>>> {
    while let Some(host) = runtime.next_effect(app, effects) {
        match host {
            HostEffect::CopyToTerminal { text, what } => effects.extend(app.update(
                Msg::Clipboard(clipboard::copy_terminal(screen.backend_mut(), &text, &what)),
            )),
            HostEffect::Suspend => {
                if crate::signals::job_control_available() {
                    input::suspend()?;
                    app.refresh_screen();
                } else {
                    effects.extend(app.update(Msg::Input(ReadEvent::Refused(
                        "not suspended: no shell job control to resume Bart",
                    ))));
                }
            }
            HostEffect::Reassert => {
                input::reassert()?;
                app.refresh_screen();
            }
            HostEffect::Quit => {
                return Ok(ControlFlow::Break(
                    app.session_view()
                        .map(|session| Next::Quit(session.id().to_owned())),
                ));
            }
            HostEffect::Exec(plan) => return Ok(ControlFlow::Break(Some(Next::Exec(plan)))),
        }
    }
    Ok(ControlFlow::Continue(()))
}

fn finish(mut screen: Screen) {
    if screen.show_cursor().is_err() {
        std::mem::forget(screen);
    }
}

fn synchronized<T>(
    screen: &mut Screen,
    draw: impl FnOnce(&mut Screen) -> io::Result<T>,
) -> io::Result<T> {
    execute!(screen.backend_mut(), terminal::BeginSynchronizedUpdate)?;
    let result = draw(screen);
    let end = execute!(screen.backend_mut(), terminal::EndSynchronizedUpdate);
    result.and_then(|value| end.map(|()| value))
}
