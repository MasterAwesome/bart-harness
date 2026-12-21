use crate::tui::palette::Ink;
use crate::{
    agent::Settings,
    choice,
    preferences::Current,
    provider::Provider,
    record::{Resumed, Sessions},
};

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
use tokio::sync::mpsc;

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
mod session;
mod status;
mod tasks;
mod text;
mod transcript;

mod viewer;
mod widgets;

use app::{App, Effect, InputBoundary, Msg};
pub(crate) use tasks::Shared;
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

pub(crate) struct Launch {
    pub(crate) settings: Option<Settings>,
    pub(crate) preferences: Current,
    pub(crate) resumed: Option<Box<Resumed>>,
    pub(crate) shared: Arc<Shared>,
    pub(crate) temporary: bool,
}

pub(crate) async fn run(
    launch: Launch,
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
    let cwd = launch.shared.cwd.clone();
    let temporary = launch.temporary;
    let result = launched(&mut screen, launch, &mut input).await;
    drop(input);
    finish(screen);
    drop(input_mode);
    match result? {
        Some(Next::Exec(plan)) => {
            if temporary {
                return Err("cannot switch directories in a temporary run".into());
            }
            crate::auth::refresh::drain().await;
            Err(format!("cannot switch session: {}", plan.execute()))
        }
        exit @ (Some(Next::Quit(_)) | None) => {
            if temporary {
                return Ok(());
            }
            if let Some(Next::Quit(id)) = exit {
                resume_command(format_args!("$ bart --session {id}"));
            } else {
                crate::terminal_text::stdout_line(format_args!(
                    "To resume the latest session in {}:",
                    cwd.display()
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
    launch: Launch,
    input: &mut InputReader,
) -> Result<Option<Next>, String> {
    let failed = |error: io::Error| format!("terminal error: {error}");
    let Launch {
        settings,
        preferences,
        resumed,
        shared,
        temporary: _,
    } = launch;
    let first_run = settings.is_none();
    let settings = match settings {
        Some(settings) => settings,
        None => Settings {
            provider: Provider::named("chatgpt", Path::new(""))
                .map_err(io::Error::other)
                .map_err(failed)?,
            model: String::new(),
            reasoning_effort: None,
        },
    };
    let mut app = App::new(
        settings,
        preferences,
        shared,
        screen.get_frame().area().as_size(),
        first_run,
    );
    let effects = app.update(Msg::Begin(resumed));
    interact(screen, app, input, effects).await.map_err(failed)
}

struct Running {
    driver: session::Driver,
    commands: mpsc::Sender<session::Command>,
    control: session::Control,
    id: String,
}

enum HostEffect {
    CopyToTerminal { text: String, what: String },
    Suspend,
    Reassert,
    Quit,
    Exec(crate::relaunch::Plan),
}

struct Runtime {
    tasks: Tasks,
    boundary_acks: Vec<tokio::sync::oneshot::Sender<()>>,
    running: Option<Running>,
    events: session::Receiver,
    registry_changes: Option<tokio::sync::watch::Receiver<()>>,
    sessions: Sessions,
}

impl Runtime {
    fn new(sessions: Sessions) -> Self {
        let (_, events) = session::channel();
        Self {
            tasks: Tasks::default(),
            boundary_acks: Vec::new(),
            running: None,
            events,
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
        // Releasing the driver here also covers effects produced by the boundary,
        // such as enqueueing the next Tab submission or cancelling preparation.
        for ack in self.boundary_acks.drain(..) {
            let _ = ack.send(());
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
            Effect::Spawn(ticket, task) => self.tasks.start(ticket, task),
            Effect::Cancel(kind) => self.tasks.cancel(kind),
            Effect::Send(command) => {
                let refused = match &self.running {
                    Some(active) => active
                        .commands
                        .try_send(command)
                        .err()
                        .map(|error| error.into_inner()),
                    None => Some(command),
                };
                if let Some(command) = refused {
                    effects.extend(app.update(Msg::CommandRefused(command)));
                }
            }
            Effect::Approve { answer, allow } => answer.send(allow),
            Effect::Enqueue { pending, start } => {
                let result = pending.submit(|input| {
                    let Some((active, session)) = self.running.as_ref().zip(app.session_view())
                    else {
                        return Err(input.reject("the session is not running"));
                    };
                    session::enqueue(session.inbox(), &active.commands, input, start)
                });
                effects.extend(app.update(Msg::Steering { result, start }));
            }
            Effect::RecallSteer { id, composer } => {
                let removed = app
                    .session_view()
                    .is_some_and(|session| session.inbox().withdraw(&id));
                effects.extend(app.update(Msg::SteerRecalled(id, removed.then_some(composer))));
            }
            Effect::InputBoundary { next, ack } => {
                let (active, session) = self.running.as_ref().zip(app.session_view())?;
                let inbox = session.inbox();
                match next {
                    InputBoundary::Recover(mut rejected) => {
                        rejected.extend(inbox.take());
                        effects.extend(app.update(Msg::InputRecovered(rejected)));
                    }
                    InputBoundary::Advance | InputBoundary::Resend => {
                        if let Some(first) = inbox.first() {
                            if let Err(error) =
                                active.commands.try_send(session::Command::StartTurn(first))
                            {
                                effects.extend(app.update(Msg::InputRecovered(inbox.take())));
                                effects.extend(app.update(Msg::CommandRefused(error.into_inner())));
                            }
                        } else if matches!(next, InputBoundary::Advance) {
                            effects.extend(app.update(Msg::AdvanceQueue));
                        }
                    }
                }
                self.boundary_acks.push(ack);
            }
            Effect::Interrupt { resend } => {
                if let Some(active) = &self.running {
                    active.control.interrupt(resend);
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
                let old = self.running.take();
                let (commands, receiver) = mpsc::channel(32);
                let (sender, updates) = session::channel();
                self.events = updates;
                let control = sender.control.clone();
                let driver = session::Driver::new(next.0, receiver, sender, app.state_path());
                self.running = Some(Running {
                    driver,
                    commands,
                    control,
                    id: next.1,
                });
                if let Some(old) = old {
                    self.tasks.start(
                        ticket,
                        tasks::Task::Close {
                            ticket,
                            driver: old.driver,
                            sessions: self.sessions.clone(),
                            delete: delete_previous.as_ref() == Some(&old.id),
                            id: old.id,
                        },
                    );
                }

                self.registry_changes = app.session_view().map(|s| s.registry().changes());
            }
            Effect::CopyToTerminal { text, what } => {
                return Some(HostEffect::CopyToTerminal { text, what });
            }
            Effect::Suspend => return Some(HostEffect::Suspend),
            Effect::Reassert => return Some(HostEffect::Reassert),
            Effect::Quit => return Some(HostEffect::Quit),
            Effect::Exec(plan) => return Some(HostEffect::Exec(plan)),
        }
        None
    }
}

async fn interact(
    screen: &mut Screen,
    mut app: App,
    input: &mut InputReader,
    effects: Vec<Effect>,
) -> io::Result<Option<Next>> {
    let mut runtime = Runtime::new(app.sessions());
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
    if let Some(mut active) = runtime.running {
        match active.driver.stop().await {
            Ok(()) => closed = Some(active.id),
            Err(error) => failures.push(format!("session {}: {error}", active.id)),
        }
    }
    failures.extend(runtime.tasks.finish(app.sessions()).await);
    if let Ok(Some(Next::Quit(id))) = &result
        && closed.as_ref() == Some(id)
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
    runtime: &mut Runtime,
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
                match app.session_view().and_then(app::SessionView::agents) {
                    Some(agents) => agents.changed().await,
                    None => std::future::pending().await,
                }
            } => Msg::AgentsChanged,
            Some(batch) = runtime.events.recv() => Msg::Events(batch),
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
            Msg::Events(batch) if !live_visible && batch.iter().all(session::UiEvent::is_delta) => {
            }
            _ => {
                pending.get_or_insert(Redraw::Normal);
            }
        }
        effects.extend(app.update(msg));
    }
}

fn paint_frame(
    screen: &mut Screen,
    app: &mut App,
    effects: &mut VecDeque<Effect>,
    title: &mut String,
) -> io::Result<()> {
    use std::io::Write as _;

    effects.extend(app.update(Msg::Size(input::size()?.into())));
    let jobs = app.session_view().map_or(0, app::SessionView::running_jobs);
    effects.extend(app.update(Msg::PrepareFrame));
    if app.drawable() {
        let painted = app.draw(screen, jobs).inspect_err(|_| {
            app.update(Msg::Painted(None));
        })?;
        effects.extend(app.update(Msg::Painted(Some(painted))));
        crate::terminal_text::line_shown();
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
    runtime: &mut Runtime,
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

async fn remember(state: &Path, settings: &Settings) -> Result<(), String> {
    let state = state.to_owned();
    let choice = settings.choice();
    tokio::task::spawn_blocking(move || choice::save(&state, &choice))
        .await
        .map_err(|error| format!("cannot remember this choice: {error}"))?
        .map_err(remember_warning)
}

fn remember_warning(error: crate::persist::ReplaceError) -> String {
    match error {
        crate::persist::ReplaceError::Unchanged(error) => {
            format!("using this choice now; could not remember it: {error}")
        }
        crate::persist::ReplaceError::Replaced(error) => {
            format!("choice remembered; crash durability is uncertain: {error}")
        }
    }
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
