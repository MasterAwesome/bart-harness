use super::tasks::{Kind, OpenFrom, Ticket};
use super::viewer::Viewer;
use super::{HostEffect, UiEvent};
use super::{
    composer::Composer,
    mention, paste,
    picker::{Choice, Picker},
    progress,
    transcript::Transcript,
};
use crate::tui::MAX_DRAFT_BYTES;
use crate::tui::picker::{self, Purpose};
use crate::tui::status::Kind as StatusKind;
use crate::tui::text::Clean;
use crate::tui::widgets::confirm::{Actions, Confirm, Outcome as ConfirmOutcome};
use crate::tui::{Screen, synchronized};
use crate::tui::{
    input::ReadEvent,
    tasks::{Done, Task, TaskResult},
};
use crate::{
    agent::{INPUT_FULL, Input, InputId, InputSize, RejectedInput, Settings, Submission},
    history::InlineMedia,
    provider::Model,
    tool::Confinement,
};
use crate::{
    agent::{Session, SessionSource, View as SessionView},
    preferences::Change,
    provider::Provider,
};
use bart_core::session::{Command, Delivery as Dispatch};
use keys::parse_slash;
use ratatui::text::Text;
use std::sync::Arc;
use std::{
    io,
    path::PathBuf,
    time::{Duration, Instant},
};
use termina::event::{Event, KeyEventKind};
use termina::event::{KeyCode, KeyEvent, Modifiers};

const MAX_COMPOSER_ROWS: usize = 6;
const QUIT_WINDOW: Duration = Duration::from_secs(2);
const SETTINGS_COMMAND: &str = "/settings";

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Delivery {
    Send,
    Queue,
}

pub(super) struct PreparedInput {
    pub(super) text: String,
    pub(super) skills: Vec<crate::history::Skill>,
}

pub(super) struct Preparation {
    pub(super) previews: super::paste::Previews,
    pub(super) draft: super::composer::Draft,
    pub(super) delivery: Delivery,
    pub(super) result: Result<PreparedInput, String>,
}

struct Approval {
    delegated: bool,
    answer: crate::approval::Answer,
    confirm: Confirm,
    command: Option<String>,
}

pub(super) struct App {
    shared: Arc<bart_core::Runtime>,
    directory: Clean,
    skills: Vec<crate::agent::SkillSummary>,
    size: ratatui::layout::Size,
    work: Work,
    effects: Vec<Effect>,
    first_run: bool,
    active: Active,
}

#[derive(PartialEq, Eq)]
enum Switching {
    Idle,
    Pending,
    Cancelling,
}

struct Active {
    switching: Switching,
    view: Option<SessionView>,
    info: SessionInfo,
    turn: Option<Turn>,
    drafts: Drafts,
    transcript: Transcript,
    scrollback: super::scrollback::Scrollback,
    agents: Option<Box<super::agents::AgentsPane>>,
    surface: Option<Surface>,
    status: super::status::Status,
    paint: Paint,
    pending_change: Option<(Ticket, Change)>,
    quit_armed: Option<Instant>,
}
struct SessionInfo {
    settings: Settings,
    preferences: Arc<crate::preferences::Current>,
    accounting: crate::agent::Accounting,
    limits: Option<crate::provider::Limits>,
    name: Option<Clean>,
    recording_stopped: bool,
    confinement: Option<Confinement>,
    mcp_retry: Option<Change>,
}
struct Turn {
    waiting: Option<crate::approval::Answer>,
    start_input: Option<u64>,
    progress: progress::Progress,
    started: Instant,
    animation: Animation,
}
impl Turn {
    fn new() -> Self {
        Self {
            waiting: None,
            start_input: None,
            progress: progress::Progress::default(),
            started: Instant::now(),
            animation: Animation::default(),
        }
    }
}
struct Animation {
    tick: usize,
    started: Instant,
    visible: bool,
}
impl Default for Animation {
    fn default() -> Self {
        Self {
            tick: 0,
            started: Instant::now(),
            visible: false,
        }
    }
}
pub(super) struct PendingInput<T = Input> {
    input: T,
    order: u64,
}
impl PendingInput {
    pub(super) fn submit(
        self,
        enqueue: impl FnOnce(Input) -> Result<Submission, RejectedInput>,
    ) -> Result<PendingInput<Submission>, (Self, String)> {
        let Self { input, order } = self;
        enqueue(input)
            .map(|input| PendingInput { input, order })
            .map_err(|RejectedInput { input, reason }| (Self { input, order }, reason.to_string()))
    }
}
struct FileMenu {
    index: Option<Box<mention::Index>>,
    query: tokio::sync::watch::Sender<String>,
    deferred: Vec<Event>,
}

struct Drafts {
    composer: Composer,
    returned: Vec<PendingInput>,
    submitted: Vec<PendingInput<Submission>>,
    next_pending: u64,
    media: Vec<InlineMedia>,
    next_image: usize,
    sent: Vec<String>,
    browsing: Option<(usize, Composer)>,
    pastes: Option<crate::tool::Artifacts>,
    next_paste: usize,
    menu: usize,
    files: Option<FileMenu>,
    mention_closed: bool,
}
impl Drafts {
    fn clear_command(&mut self) {
        self.composer.clear();
        self.media.clear();
        self.browsing = None;
        self.menu = 0;
    }

    fn pending(&mut self, input: Input) -> PendingInput {
        let order = self.next_pending;
        self.next_pending += 1;
        PendingInput { input, order }
    }

    fn has_pending(&self) -> bool {
        !self.returned.is_empty() || !self.submitted.is_empty()
    }

    fn inputs(&self) -> impl Iterator<Item = &Input> {
        self.returned
            .iter()
            .map(|pending| &pending.input)
            .chain(self.submitted.iter().map(|pending| &*pending.input))
    }

    fn take_submission(&mut self, id: &InputId) -> Option<PendingInput<Submission>> {
        let at = self
            .submitted
            .iter()
            .position(|pending| id.matches(&pending.input))?;
        Some(self.submitted.remove(at))
    }

    fn restored_composer(&self, text: &str) -> io::Result<Composer> {
        if let Some(artifacts) = &self.pastes {
            Composer::restore(text, artifacts)
        } else {
            let mut composer = Composer::default();
            if composer.set(text.to_owned()) {
                Ok(composer)
            } else {
                Err(io::Error::other(
                    "draft limit is 1 MiB; draft replacement refused",
                ))
            }
        }
    }
}

impl Default for Drafts {
    fn default() -> Self {
        Self {
            composer: Composer::default(),
            returned: Vec::new(),
            submitted: Vec::new(),
            next_pending: 0,
            media: Vec::new(),
            next_image: 1,
            sent: Vec::new(),
            browsing: None,
            pastes: None,
            next_paste: 1,
            menu: 0,
            files: None,
            mention_closed: false,
        }
    }
}
#[derive(Default)]
struct Paint {
    refresh: bool,
    logo: ratatui::layout::Rect,
    last: Option<view::Painted>,
    seq: u64,
    idle_animation: Animation,
    resized_at: Option<Instant>,
    conversation: ratatui::layout::Rect,
}
#[derive(Default)]
struct Work {
    pending: std::collections::HashMap<Kind, Ticket>,
    next_ticket: u64,
    on_open: Option<KeyEvent>,
}

impl Work {
    fn ticket(&mut self, kind: Kind) -> Ticket {
        let ticket = Ticket {
            kind,
            seq: self.next_ticket,
        };
        self.next_ticket += 1;
        ticket
    }
    fn take_current(&mut self, ticket: Ticket) -> Option<Ticket> {
        if self
            .pending
            .get(&ticket.kind)
            .is_some_and(|pending| *pending == ticket)
        {
            self.pending.remove(&ticket.kind)
        } else {
            None
        }
    }
}
impl Paint {
    fn record(&mut self, painted: Option<view::Painted>) {
        if let Some(painted) = &painted {
            self.seq = painted.stamp.seq;
        }
        self.last = painted;
    }
}
impl Animation {
    fn advance(&mut self) {
        self.tick = (self.started.elapsed().as_millis() / 100) as usize;
    }
}

#[derive(Clone, Copy)]
pub(super) enum CatalogUse {
    Picker,
    Effort,
    Step { up: bool },
}

mod events;
mod input;
mod keys;
mod paint;
mod results;
mod view;

enum Surface {
    Picker(Picker),
    Viewer {
        viewer: Box<Viewer>,
        picker: Option<Picker>,
    },
    Approval(Approval),
}

pub(in crate::tui) enum Msg {
    Input(ReadEvent),
    Events(Vec<UiEvent>),
    Done(Done),
    Timer,
    PrepareFrame,
    Painted(Option<view::Painted>),
    Wake,
    RegistryChanged,
    AgentsChanged,
    Size(ratatui::layout::Size),
    Clipboard(io::Result<String>),
    Begin(SessionSource),
    CommandRefused(Command),
    Recalled(InputId, Option<Composer>),
    Submitted {
        result: Result<PendingInput<Submission>, (PendingInput, String)>,
        delivery: Dispatch,
    },
}

pub(in crate::tui) enum Effect {
    Send(Command),
    CancelSwitch,
    Interrupt {
        resend: bool,
    },
    Approve {
        answer: crate::approval::Answer,
        allow: bool,
    },
    Enqueue {
        pending: PendingInput,
        delivery: Dispatch,
    },
    Recall {
        id: InputId,
        composer: Composer,
    },
    Spawn(Ticket, Task),
    Cancel(Kind),
    Host(HostEffect),
    RebindRegistry,
    Open {
        next: Box<Session>,
        close: Ticket,
        delete_previous: Option<String>,
    },
}

impl Active {
    fn interruptible(&self) -> bool {
        self.turn.is_some() || self.switching != Switching::Idle
    }

    fn viewer(&mut self) -> Option<(&mut Viewer, &Transcript, &mut super::status::Status)> {
        let Surface::Viewer { viewer, .. } = self.surface.as_mut()? else {
            return None;
        };
        let transcript = self
            .agents
            .as_ref()
            .map_or(&self.transcript, |pane| &pane.view.transcript);
        Some((viewer, transcript, &mut self.status))
    }

    fn new(settings: Settings, preferences: Arc<crate::preferences::Current>) -> Self {
        Self {
            switching: Switching::Idle,
            view: None,
            info: SessionInfo {
                settings,
                preferences,
                accounting: crate::agent::Accounting::default(),
                limits: None,
                name: None,
                recording_stopped: false,
                confinement: None,
                mcp_retry: None,
            },
            turn: None,
            drafts: Drafts::default(),
            agents: None,
            transcript: Transcript::default(),
            scrollback: super::scrollback::Scrollback::default(),
            surface: None,
            status: super::status::Status::default(),
            paint: Paint::default(),
            pending_change: None,
            quit_armed: None,
        }
    }
}

impl App {
    pub(super) fn new(
        settings: Settings,
        preferences: crate::preferences::Current,
        shared: Arc<bart_core::Runtime>,
        size: ratatui::layout::Size,
        first_run: bool,
    ) -> Self {
        let directory = shared
            .cwd()
            .file_name()
            .map_or_else(Clean::default, |name| {
                Clean::new(&crate::terminal_text::safe_text(
                    &name.to_string_lossy(),
                    crate::terminal_text::TextMode::Diagnostic,
                ))
            });
        Self {
            shared,
            directory,
            skills: Vec::new(),
            size,
            work: Work::default(),
            effects: Vec::new(),
            first_run,
            active: Active::new(settings, Arc::new(preferences)),
        }
    }

    pub(in crate::tui) fn update(&mut self, msg: Msg) -> Vec<Effect> {
        let surface = self.active.surface.as_ref().map(std::mem::discriminant);
        match msg {
            Msg::Input(ReadEvent::Terminal(event)) => self.input(event),
            Msg::Input(ReadEvent::Theme(theme)) => {
                let _ = super::THEME.set(*theme);
            }
            Msg::Input(ReadEvent::Refused(reason)) => self.set_status(StatusKind::Info, reason),
            Msg::Input(ReadEvent::Resized) => self.resize_pending(),
            Msg::Input(ReadEvent::Terminate) => self.effects.push(Effect::Host(HostEffect::Quit)),
            Msg::Input(ReadEvent::Suspend) => self.effects.push(Effect::Host(HostEffect::Suspend)),
            Msg::Input(ReadEvent::Continued) => {
                self.effects.push(Effect::Host(HostEffect::Reassert));
            }
            Msg::Events(batch) => {
                for event in batch {
                    let text = self.agent_event(event, self.size.width);
                    self.append_display(text);
                }
                if !self.live_visible() && self.active.transcript.flush_due() {
                    self.flush_transcript();
                }
            }
            Msg::Done(done) => self.task_done(done),
            Msg::Timer => self.active.status.expire(),
            Msg::PrepareFrame => self.prepare_frame(),
            Msg::Painted(painted) => self.painted(painted),
            Msg::Wake => {}
            Msg::AgentsChanged => self.sync_agents(0),
            Msg::RegistryChanged => {
                if let Some(Surface::Picker(picker)) = &mut self.active.surface {
                    picker.registry_changed();
                }
            }
            Msg::Recalled(id, composer) => {
                if let Some(pending) = self.active.drafts.take_submission(&id) {
                    if let Some(composer) = composer {
                        if self.active.turn.as_ref().and_then(|turn| turn.start_input)
                            == Some(pending.order)
                        {
                            self.active.turn = None;
                        }
                        self.restore_pending(composer, pending.input.into_input().media);
                    } else {
                        self.set_status(StatusKind::Info, "input already received by the agent");
                    }
                }
            }
            Msg::Submitted { result, delivery } => match result {
                Ok(pending) => {
                    if delivery == Dispatch::Send
                        && let Some(turn) = &mut self.active.turn
                    {
                        turn.start_input = Some(pending.order);
                    }
                    self.active.drafts.submitted.push(pending);
                }
                Err((pending, reason)) => {
                    if delivery == Dispatch::Send {
                        self.active.turn = None;
                    }
                    if self.restore_draft(&pending.input.text) {
                        self.active.drafts.media = pending.input.media;
                    } else {
                        self.active.drafts.returned.insert(0, pending);
                    }
                    self.set_status(StatusKind::Info, reason);
                }
            },
            Msg::Clipboard(result) => match result {
                Ok(text) => self.set_status(StatusKind::Info, text),
                Err(error) => self.set_status(StatusKind::Error, error.to_string()),
            },
            Msg::Size(size) => self.resized(size),
            Msg::CommandRefused(command) => {
                match command {
                    Command::Switch(_) => self.active.switching = Switching::Idle,
                    Command::Compact => self.active.turn = None,
                    _ => {}
                }
                self.set_status(
                    StatusKind::Info,
                    "agent command queue is full or closed; command refused",
                );
            }
            Msg::Begin(source) => {
                self.load_skills();
                if self.first_run {
                    self.set_picker(Some(Picker::providers(Vec::new(), false)));
                    self.load_providers(None);
                } else {
                    self.open(self.active.info.settings.clone(), OpenFrom::Start(source));
                }
            }
        }
        if matches!(&self.active.surface, Some(Surface::Approval(approval)) if !approval.answer.pending())
        {
            self.active.surface = None;
        }
        if self.active.surface.is_none()
            && let Some(answer) = self
                .active
                .turn
                .as_mut()
                .and_then(|turn| turn.waiting.take())
            && answer.pending()
        {
            self.set_approval(answer, None);
        }
        if matches!(
            self.active.surface,
            None | Some(Surface::Viewer { picker: None, .. })
        ) && !self
            .effects
            .iter()
            .any(|effect| matches!(effect, Effect::Approve { .. }))
            && let Some((origin, answer)) = self
                .active
                .view
                .as_ref()
                .and_then(SessionView::agents)
                .and_then(|agents| agents.approval())
        {
            self.set_approval(answer, Some(&origin));
        }
        if surface != self.active.surface.as_ref().map(std::mem::discriminant) {
            self.sync_agents(0);
            self.invalidate_paint();
        }
        std::mem::take(&mut self.effects)
    }

    fn load_settings_model(&mut self) {
        if let Some(Surface::Picker(Picker::Settings(picker))) = &self.active.surface
            && picker.needs_context()
            && !self.active_task(Kind::SettingsModel)
        {
            self.start_task(Task::SettingsModel(
                self.shared.clone(),
                self.active.info.settings.clone(),
            ));
        }
    }

    fn cancel_picker_tasks(&mut self) {
        for kind in [
            Kind::Catalog,
            Kind::SettingsModel,
            Kind::Providers,
            Kind::Sessions,
            Kind::Resume,
        ] {
            self.cancel_task(kind);
        }
    }

    fn set_picker(&mut self, picker: Option<Picker>) {
        self.active.status.clear();
        self.cancel_picker_tasks();
        self.cancel_task(Kind::Image);
        self.cancel_task(Kind::Prepare);
        self.active.surface = picker.map(Surface::Picker);
        self.load_settings_model();
    }

    fn replace_transcript(&mut self, transcript: super::transcript::Transcript) {
        self.active.transcript = transcript;
        self.active.scrollback = super::scrollback::Scrollback::default();
        self.invalidate_paint();
    }

    fn append_display(&mut self, texts: impl IntoIterator<Item = super::transcript::Block>) {
        let removed = self
            .active
            .transcript
            .append(texts, self.active.scrollback.protected());
        self.active.scrollback.evicted(&removed);
    }

    fn set_status(&mut self, kind: StatusKind, text: impl AsRef<str>) {
        let text = Clean::new(text.as_ref());
        if kind != StatusKind::Info {
            self.active.transcript.ui_notice(kind, &text);
        }
        let persistent = kind != StatusKind::Info
            && matches!(&self.active.surface, Some(Surface::Picker(picker)) if !picker.confirmation_active());
        let duration = (!persistent).then(|| {
            Duration::from_secs(if matches!(self.active.surface, Some(Surface::Picker(_))) {
                4
            } else {
                3
            })
        });
        self.active.status.set(kind, text, duration);
    }

    fn clear_picker_feedback(&mut self) {
        if matches!(self.active.surface, Some(Surface::Picker(_)))
            || self.active.status.persistent()
        {
            self.active.status.clear();
        }
    }

    fn set_approval(&mut self, answer: crate::approval::Answer, origin: Option<&str>) {
        self.cancel_task(Kind::Image);
        self.active.status.clear();
        let text = Clean::new(answer.prompt());
        self.cancel_picker_tasks();
        let mut confirm = Confirm::new(
            &text,
            if answer.python_install() {
                Actions::PythonInstall
            } else {
                Actions::Approve
            },
        );
        if let Some(code) = answer.code() {
            let prompt = &text;
            let mut lines: Vec<_> = prompt[..code.start]
                .lines()
                .map(|l| ratatui::text::Line::from(l.to_owned()))
                .collect();
            lines.extend(crate::tui::highlight::python(
                &crate::tui::highlight::statements(&prompt[code.clone()]),
            ));
            lines.extend(
                prompt[code.end..]
                    .trim_start_matches('\n')
                    .lines()
                    .map(|l| ratatui::text::Line::from(l.to_owned())),
            );
            confirm.review = lines.into();
        }
        confirm.title = text
            .lines()
            .next()
            .unwrap_or_default()
            .trim_end_matches(':')
            .into();
        if let Some(label) = origin {
            confirm.title = format!("{label} · {}", confirm.title);
        }
        if !confirm.review.lines.is_empty() {
            confirm.review.lines.remove(0);
        }
        let draft = self.active.drafts.composer.text();
        let command = if self.active.drafts.media.is_empty()
            && draft.starts_with('/')
            && SETTINGS_COMMAND.starts_with(draft)
        {
            let prefix = draft.to_owned();
            self.active.drafts.clear_command();
            Some(prefix)
        } else {
            None
        };
        self.active.surface = Some(Surface::Approval(Approval {
            delegated: origin.is_some(),
            answer,
            confirm,
            command,
        }));
    }

    fn copy_text(&mut self, text: String, what: String) {
        self.start_task(Task::Copy { text, what });
    }

    fn start_task(&mut self, task: Task) {
        let ticket = self.work.ticket(task.kind());
        self.spawn_task(ticket, task);
    }

    fn spawn_task(&mut self, ticket: Ticket, task: Task) {
        self.work.pending.insert(ticket.kind, ticket);
        self.effects.push(Effect::Spawn(ticket, task));
    }

    fn cancel_task(&mut self, kind: Kind) {
        if self.work.pending.remove(&kind).is_some() {
            self.effects.push(Effect::Cancel(kind));
        }
    }

    fn opening(&self) -> bool {
        self.active_task(Kind::Validate) || self.active_task(Kind::Open)
    }

    pub(in crate::tui) fn starting(&self) -> bool {
        self.active.view.is_none() && !self.first_run && self.opening()
    }

    pub(super) fn active_task(&self, kind: Kind) -> bool {
        self.work.pending.contains_key(&kind)
    }

    fn send_command(&mut self, command: Command) {
        self.effects.push(Effect::Send(command));
    }

    fn sync_agents(&mut self, step: isize) {
        let viewing = match self.active.surface {
            None => false,
            Some(Surface::Viewer { .. }) => true,
            _ => return,
        };
        let busy = self.active_task(Kind::Inspect);
        let Some(pane) = &mut self.active.agents else {
            return;
        };
        let Some(agents) = self.active.view.as_ref().and_then(SessionView::agents) else {
            return;
        };
        if !pane.sync(agents, step, self.size.height, busy, viewing) {
            return;
        }
        let load = pane.load(
            agents.clone(),
            self.active.info.preferences.clone(),
            self.size.width,
        );
        self.cancel_task(Kind::Inspect);
        if let Some(load) = load {
            self.start_task(Task::Inspect(load));
        }
    }

    fn details_source(&self) -> Option<&Transcript> {
        if let Some(pane) = &self.active.agents {
            return (!pane.on_board()).then_some(&pane.view.transcript);
        }
        self.active.view.as_ref().map(|_| &self.active.transcript)
    }

    fn close_details(&mut self) {
        if let Some(Surface::Viewer { picker, .. }) = self.active.surface.take() {
            self.active.surface = picker.map(Surface::Picker);
            self.load_settings_model();
            self.load_sessions();
        }
    }

    fn open_detail(&mut self, detail: super::transcript::DetailSequence) {
        let Some(transcript) = self.details_source() else {
            return;
        };
        let Some(viewer) = Viewer::open_detail(transcript.details(), detail) else {
            self.set_status(StatusKind::Info, "detail is no longer retained");
            return;
        };
        self.show_viewer(viewer);
    }

    fn open_details(&mut self, error: Option<String>) {
        let latest = error.is_some();
        if let Some(error) = error {
            self.active.transcript.note("picker details", &error);
        }
        let Some(transcript) = self.details_source() else {
            return;
        };
        let viewer = Viewer::new(transcript.details(), &transcript.live_tools, latest);
        self.show_viewer(viewer);
    }

    fn show_viewer(&mut self, viewer: Viewer) {
        self.active.scrollback.clear_hover();
        self.active.scrollback.cancel_click();
        if let Some(pane) = &mut self.active.agents {
            pane.scrollback.clear_hover();
            pane.scrollback.cancel_click();
        }
        self.cancel_picker_tasks();
        self.cancel_task(Kind::Image);
        self.cancel_task(Kind::Prepare);
        let picker = match self.active.surface.take() {
            Some(Surface::Picker(picker)) => Some(picker),
            _ => None,
        };
        self.active.surface = Some(Surface::Viewer {
            viewer: Box::new(viewer),
            picker,
        });
    }

    pub(in crate::tui) fn visible_live(&self) -> Option<&crate::tool::Live> {
        Some(&self.details_source()?.live_tools)
    }

    pub(in crate::tui) fn session_view(&self) -> Option<&SessionView> {
        self.active.view.as_ref()
    }

    pub(in crate::tui) fn title(&self) -> &str {
        self.active.info.name.as_deref().unwrap_or(&self.directory)
    }

    pub(super) fn sessions(&self) -> crate::record::Sessions {
        self.shared.sessions().clone()
    }
}

#[cfg(test)]
mod tests {
    mod agents;
    use super::*;
    use crate::{
        history::test_support::{PNG, PNG_BASE64},
        preferences::Current,
        provider::mock::Reply,
        tui::{Frontend, tasks},
    };
    use ratatui::layout::Size;

    fn fixture_runtime(dir: &std::path::Path) -> Arc<bart_core::Runtime> {
        Arc::new(bart_core::Runtime::new(
            dir.into(),
            dir.into(),
            dir.into(),
            crate::bart_exe(),
        ))
    }

    pub(super) fn run_runtime_effects(app: &mut App, runtime: &mut Frontend, initial: Vec<Effect>) {
        let mut effects: std::collections::VecDeque<_> = initial.into();
        while runtime.next_effect(app, &mut effects).is_some() {}
    }

    async fn wait_preferred(app: &mut App, runtime: &mut Frontend) -> bool {
        let mut replaced = false;
        while app.active.pending_change.is_some() {
            let msg = tokio::select! {
                biased;
                Some(batch)=runtime.events.recv()=> {
                    replaced |= batch.iter().any(|event|matches!(event,UiEvent::RegistryReplaced));
                    Msg::Events(batch)
                }
                done=runtime.tasks.next()=>Msg::Done(done.unwrap()),
            };
            let effects = app.update(msg);
            run_runtime_effects(app, runtime, effects);
        }
        replaced
    }

    fn key(app: &mut App, runtime: &mut Frontend, code: KeyCode) {
        let msg = Msg::Input(ReadEvent::Terminal(Event::Key(KeyEvent::new(
            code,
            Modifiers::NONE,
        ))));
        let effects = app.update(msg);
        run_runtime_effects(app, runtime, effects);
    }

    #[tokio::test]
    async fn first_run_can_retry_sign_in_after_ctrl_c() {
        let dir = tempfile::tempdir().unwrap();
        let provider = Provider::named("chatgpt", dir.path()).unwrap();
        let (mut app, mut runtime) = attached_fixture(dir.path(), provider.clone()).await;
        app.set_picker(Some(Picker::providers(
            vec![picker::Entry {
                provider,
                ready: false,
            }],
            false,
        )));
        let key = |app: &mut App, code, modifiers| {
            app.update(Msg::Input(ReadEvent::Terminal(Event::Key(KeyEvent::new(
                code, modifiers,
            )))))
        };
        let enter = |app: &mut App| {
            key(app, KeyCode::Enter, Modifiers::NONE)
                .into_iter()
                .any(|effect| matches!(effect, Effect::Spawn(_, Task::SignIn)))
        };
        assert!(enter(&mut app));
        assert!(
            key(&mut app, KeyCode::Char('c'), Modifiers::CONTROL)
                .into_iter()
                .any(|effect| matches!(effect, Effect::Cancel(Kind::Catalog)))
        );
        assert!(enter(&mut app));
        runtime.running.take().unwrap().driver.stop().await.unwrap();
    }

    #[tokio::test]
    async fn copy_command_uses_raw_answers_and_ignores_stale_clipboard_results() {
        let dir = tempfile::tempdir().unwrap();
        let (provider, _) = crate::provider::mock::serve(dir.path(), vec![]).await;
        let (mut app, mut runtime) = attached_fixture(dir.path(), provider).await;
        let submit = |app: &mut App, command: &str| {
            app.insert(command);
            app.update(Msg::Input(ReadEvent::Terminal(Event::Key(KeyEvent::new(
                KeyCode::Enter,
                Modifiers::NONE,
            )))))
        };
        let copy = |app: &mut App, command, expected_text, expected_what| {
            let effects = submit(app, command);
            assert!(
                matches!(effects.as_slice(), [Effect::Spawn(ticket, Task::Copy { text, what })] if ticket.kind == Kind::Copy && text == expected_text && what == expected_what)
            );
            let Effect::Spawn(ticket, _) = effects[0] else {
                unreachable!();
            };
            ticket
        };
        let status = |app: &mut App, command, expected| {
            assert!(submit(app, command).is_empty());
            assert_eq!(app.active.status.text(), Some(expected));
        };
        status(&mut app, "/copy", "no answer yet");
        for invalid in ["/copy -1", "/copy +1", "/copy word", "/copy 0 1"] {
            status(&mut app, invalid, "usage: /copy [N] (0 = latest answer)");
        }
        let first = "\n    code\n";
        let second = "**answer**  \n";
        app.update(Msg::Events(vec![
            UiEvent::Text(first.into()),
            UiEvent::MessageBoundary,
            UiEvent::Responded(None),
            UiEvent::Text(" \n\t".into()),
            UiEvent::ToolStarted {
                call: crate::history::ToolCall {
                    id: "call".into(),
                    name: "fixture".into(),
                    arguments: serde_json::json!({}).into(),
                },
                live: 1,
            },
            UiEvent::Responded(None),
        ]));
        status(&mut app, "/copy 1", "only 1 answer available (use /copy 0)");
        let stale = copy(&mut app, "/copy", first, "the last answer");
        app.active.turn = Some(Turn::new());
        app.update(Msg::Events(vec![
            UiEvent::Text("**answer".into()),
            UiEvent::Text("**  \n".into()),
        ]));
        copy(&mut app, "/copy  0  ", second, "the last answer");
        let current = copy(&mut app, "/copy 1", first, "the previous answer");
        status(
            &mut app,
            "/copy 2",
            "only 2 answers available (use /copy 0..=1)",
        );
        let result = |ticket| {
            Msg::Done(Done {
                ticket,
                result: TaskResult::CopyToTerminal {
                    text: first.into(),
                    what: "the answer".into(),
                },
            })
        };
        assert!(app.update(result(stale)).is_empty());
        assert!(matches!(app.update(result(current)).as_slice(),
            [Effect::Host(HostEffect::CopyToTerminal { text, .. })] if text == first));
        for code in ['c', 'C'] {
            let effects = app.update(Msg::Input(ReadEvent::Terminal(Event::Key(KeyEvent::new(
                KeyCode::Char(code),
                Modifiers::CONTROL | Modifiers::SHIFT,
            )))));
            assert!(effects.is_empty() && app.active.quit_armed.is_none());
        }
        let effects = app.update(Msg::Input(ReadEvent::Terminal(Event::Key(KeyEvent::new(
            KeyCode::Char('c'),
            Modifiers::CONTROL,
        )))));
        assert!(
            !effects
                .iter()
                .any(|effect| matches!(effect, Effect::Spawn(_, Task::Copy { .. })))
        );
        assert!(app.active.quit_armed.is_some());
        runtime.running.take().unwrap().driver.stop().await.unwrap();
        assert_eq!(
            runtime.tasks.finish(app.sessions()).await,
            [] as [String; 0]
        );
    }

    fn transcript_copies(app: &App, text: &str) -> usize {
        app.active
            .transcript
            .blocks()
            .iter()
            .flat_map(|entry| entry.block.rows.iter())
            .flat_map(|row| row.project(80))
            .filter(|line| line.to_string().contains(text))
            .count()
    }

    #[tokio::test]
    async fn unknown_window_restores_draft_and_attachment_without_sending_twice() {
        let dir = crate::tool::test_support::TempDir::new("tui-unknown-window");
        let entered = Arc::new(tokio::sync::Notify::new());
        let release = Arc::new(tokio::sync::Notify::new());
        let gates = (entered.clone(), release.clone());
        let mut prewarming = true;
        let (provider, requests) = crate::provider::mock::serve_with(
            dir.path(),
            vec![Reply::text("seen")],
            move |index| {
                let wait = index.is_some() || std::mem::take(&mut prewarming);
                let (entered, release) = gates.clone();
                async move {
                    if wait {
                        entered.notify_one();
                        release.notified().await;
                    }
                }
            },
        )
        .await;
        let settings = Settings {
            provider,
            model: "fixture".into(),
            reasoning_effort: None,
        };
        let shared = fixture_runtime(dir.path());
        let services = shared.services().clone();
        let client = reqwest::Client::new();

        let provider_name = settings.provider.name().to_owned();
        let session = Session::new_ephemeral(
            client,
            services,
            settings.clone(),
            Current::default(),
            crate::tool::test_support::context_with(
                dir.path(),
                crate::bart_exe(),
                Confinement::Unrestricted,
                1000,
            ),
            "fixture".into(),
        );
        let mut app = App::new(
            settings,
            Current::default(),
            shared,
            Size::new(80, 24),
            false,
        );
        let mut runtime = Frontend::new(app.sessions());
        app.attach_session(*tasks::opened(session).await.unwrap());
        let attached = std::mem::take(&mut app.effects);
        run_runtime_effects(&mut app, &mut runtime, attached);

        entered.notified().await;
        let image = InlineMedia::new(PNG.to_vec(), None, "[image #1]".into()).unwrap();
        assert!(app.active.drafts.composer.insert("inspect this [image #1]"));
        app.active.drafts.media.push(image.clone());
        app.prepare_or_commit(Delivery::Send);
        assert!(app.active.drafts.composer.is_empty());
        assert!(app.active.drafts.media.is_empty());
        let effects = std::mem::take(&mut app.effects);
        run_runtime_effects(&mut app, &mut runtime, effects);

        let effects = app.update(Msg::Input(ReadEvent::Terminal(Event::Key(KeyEvent::new(
            KeyCode::Up,
            Modifiers::NONE,
        )))));
        run_runtime_effects(&mut app, &mut runtime, effects);
        assert_eq!(app.active.drafts.composer.text(), "inspect this [image #1]");
        assert_eq!(
            app.active.drafts.media.as_slice(),
            std::slice::from_ref(&image)
        );
        assert!(
            app.active.turn.is_none(),
            "nothing is left to start or end a turn"
        );
        release.notify_one();
        run_runtime_effects(
            &mut app,
            &mut runtime,
            vec![Effect::Send(Command::Messages)],
        );
        let batch = tokio::time::timeout(Duration::from_secs(5), runtime.events.recv())
            .await
            .expect("driver did not publish prewarm accounting")
            .expect("driver exited early");
        assert!(
            matches!(batch.as_slice(), [UiEvent::Accounting(accounting)] if accounting.context_budget.is_none())
        );
        let effects = app.update(Msg::Events(batch));
        run_runtime_effects(&mut app, &mut runtime, effects);
        let batch = tokio::time::timeout(Duration::from_secs(5), runtime.events.recv())
            .await
            .expect("driver did not reach idle after recall")
            .expect("driver exited early");
        assert!(matches!(batch.as_slice(), [UiEvent::Messages(messages)] if messages.is_empty()));
        assert!(requests.lock().unwrap().is_empty());

        app.input(Event::Key(KeyEvent::new(KeyCode::Tab, Modifiers::NONE)));
        assert!(app.active.drafts.returned.is_empty());
        app.input(Event::Key(KeyEvent::new(KeyCode::Enter, Modifiers::NONE)));
        let effects = std::mem::take(&mut app.effects);
        run_runtime_effects(&mut app, &mut runtime, effects);

        let mut saw_window_unknown = false;
        let mut deferred = Vec::new();
        let mut saw_ended_err = false;
        while !saw_ended_err {
            let batch = tokio::time::timeout(Duration::from_secs(5), runtime.events.recv())
                .await
                .expect("timed out waiting for UnknownWindow")
                .expect("driver exited early");
            for event in &batch {
                if matches!(
                    event,
                    UiEvent::Ended {
                        error: Some(crate::agent::Error::UnknownWindow(_)),
                        ..
                    }
                ) {
                    saw_window_unknown = true;
                }
                if matches!(event, UiEvent::Ended { error: Some(_), .. }) {
                    saw_ended_err = true;
                }
            }
            deferred.extend(batch);
        }
        app.insert("late on failed turn");
        app.prepare_or_commit(Delivery::Send);
        let effects = std::mem::take(&mut app.effects);
        run_runtime_effects(&mut app, &mut runtime, effects);
        let effects = app.update(Msg::Events(deferred));
        run_runtime_effects(&mut app, &mut runtime, effects);
        assert!(saw_window_unknown);
        assert_eq!(transcript_copies(&app, "inspect this [image #1]"), 0);
        assert!(
            app.active.turn.is_none(),
            "a rejected idle send must leave the UI idle"
        );
        assert!(requests.lock().unwrap().is_empty());
        assert!(
            runtime
                .running
                .as_ref()
                .unwrap()
                .handle
                .pending()
                .is_empty(),
            "rejected input must not stay queued in inbox"
        );
        assert_eq!(
            app.active.drafts.composer.text(),
            "inspect this [image #1]\nlate on failed turn"
        );
        assert_eq!(app.active.drafts.media, vec![image]);

        while app.active_task(Kind::SettingsModel) {
            let done = runtime.tasks.next().await.unwrap();
            let effects = app.update(Msg::Done(done));
            run_runtime_effects(&mut app, &mut runtime, effects);
        }
        for digit in "100000".chars() {
            key(&mut app, &mut runtime, KeyCode::Char(digit));
        }
        key(&mut app, &mut runtime, KeyCode::Enter);
        wait_preferred(&mut app, &mut runtime).await;
        assert!(app.active.surface.is_none());
        let window = crate::preferences::ContextWindow::try_from(100_000).unwrap();
        assert_eq!(
            app.active
                .info
                .preferences
                .effective
                .context_override(&provider_name, "fixture"),
            Some(window)
        );
        assert_eq!(
            app.active
                .info
                .accounting
                .context_budget
                .map(|budget| (budget.window(), budget.compaction_threshold())),
            Some((100_000, 84_000))
        );

        app.prepare_or_commit(Delivery::Send);
        let effects = std::mem::take(&mut app.effects);
        run_runtime_effects(&mut app, &mut runtime, effects);
        entered.notified().await;
        let effects = app.update(Msg::Input(ReadEvent::Terminal(Event::Key(KeyEvent::new(
            KeyCode::Up,
            Modifiers::NONE,
        )))));
        run_runtime_effects(&mut app, &mut runtime, effects);
        assert!(
            app.active.turn.is_some(),
            "recall after claim cannot cancel real work"
        );
        assert!(app.active.drafts.composer.is_empty());
        app.insert("second unclaimed steer");
        app.prepare_or_commit(Delivery::Send);
        let effects = std::mem::take(&mut app.effects);
        run_runtime_effects(&mut app, &mut runtime, effects);
        let effects = app.update(Msg::Input(ReadEvent::Terminal(Event::Key(KeyEvent::new(
            KeyCode::Up,
            Modifiers::NONE,
        )))));
        run_runtime_effects(&mut app, &mut runtime, effects);
        assert_eq!(app.active.drafts.composer.text(), "second unclaimed steer");
        assert!(
            app.active.turn.is_some(),
            "withdrawing a steer cannot clear the claimed turn"
        );
        release.notify_one();
        loop {
            let batch = tokio::time::timeout(Duration::from_secs(5), runtime.events.recv())
                .await
                .expect("timed out waiting for resent turn")
                .expect("driver exited");
            let done = batch.iter().any(|event| match event {
                UiEvent::Ended { error, .. } => {
                    assert!(error.is_none(), "resend failed: {error:?}");
                    true
                }
                _ => false,
            });
            let effects = app.update(Msg::Events(batch));
            run_runtime_effects(&mut app, &mut runtime, effects);
            if done {
                break;
            }
        }
        if let Some(mut active) = runtime.running.take() {
            active.driver.stop().await.unwrap();
        }
        assert_eq!(
            runtime.tasks.finish(app.sessions()).await,
            Vec::<String>::new()
        );

        assert_eq!(transcript_copies(&app, "inspect this [image #1]"), 1);
        let sent = requests.lock().unwrap();
        assert_eq!(sent.len(), 1, "restored draft must be sent exactly once");
        let serialized = serde_json::to_string(&sent[0]).unwrap();
        assert!(
            serialized.contains("inspect this [image #1]"),
            "{serialized}"
        );
        assert!(serialized.contains(PNG_BASE64), "{serialized}");
    }

    #[tokio::test]
    async fn steer_after_model_refusal_waits_for_an_explicit_resubmit() {
        let dir = crate::tool::test_support::TempDir::new("late-steer");
        let refusal = Reply::refusal("No");
        let (provider, requests) =
            crate::provider::mock::serve(dir.path(), vec![refusal, Reply::text("accepted")]).await;
        let (mut app, mut runtime) = attached_fixture(dir.path(), provider).await;
        let enter = |app: &mut App, runtime: &mut Frontend| {
            app.input(Event::Key(KeyEvent::new(KeyCode::Enter, Modifiers::NONE)));
            let effects = std::mem::take(&mut app.effects);
            run_runtime_effects(app, runtime, effects);
        };
        app.insert("first");
        enter(&mut app, &mut runtime);
        let image = InlineMedia::new(PNG.to_vec(), None, "[image #1]".into()).unwrap();
        loop {
            let events = tokio::time::timeout(Duration::from_secs(5), runtime.events.recv())
                .await
                .unwrap()
                .unwrap();
            let refused = events.iter().any(|e| matches!(e, UiEvent::Ended { error: Some(reason), .. } if matches!(reason, crate::agent::Error::Refused)));
            if refused {
                assert!(app.active.turn.is_some());
                app.insert("late [image #1]");
                app.active.drafts.media.push(image.clone());
                enter(&mut app, &mut runtime);
                assert_eq!(app.active.drafts.composer.text(), "late [image #1]");
            }
            let effects = app.update(Msg::Events(events));
            run_runtime_effects(&mut app, &mut runtime, effects);
            if refused {
                break;
            }
        }
        assert_eq!(app.active.drafts.composer.text(), "late [image #1]");
        assert_eq!(app.active.drafts.media, [image]);
        assert!(
            runtime
                .running
                .as_ref()
                .unwrap()
                .handle
                .pending()
                .is_empty()
        );
        assert_eq!(requests.lock().unwrap().len(), 1);
        enter(&mut app, &mut runtime);
        loop {
            let events = tokio::time::timeout(Duration::from_secs(5), runtime.events.recv())
                .await
                .unwrap()
                .unwrap();
            if events
                .iter()
                .any(|e| matches!(e, UiEvent::Text(t) if t == "accepted"))
            {
                break;
            }
            let effects = app.update(Msg::Events(events));
            run_runtime_effects(&mut app, &mut runtime, effects);
        }
        runtime.running.take().unwrap().driver.stop().await.unwrap();
        assert!(runtime.tasks.finish(app.sessions()).await.is_empty());
        let sent = requests.lock().unwrap();
        assert_eq!(sent.len(), 2);
        let body = sent[1].to_string();
        assert_eq!(body.matches("late [image #1]").count(), 1);
        assert!(body.contains(PNG_BASE64));
    }

    #[tokio::test]
    async fn tab_submissions_remain_separate_turns() {
        tab_turns(false).await;
    }

    #[tokio::test]
    async fn recall_restores_the_newer_tab_submission() {
        tab_turns(true).await;
    }

    async fn tab_turns(recall: bool) {
        let dir = crate::tool::test_support::TempDir::new("tab-turns");
        let release = Arc::new(tokio::sync::Notify::new());
        let gate = release.clone();
        let (provider, requests) = crate::provider::mock::serve_with(
            dir.path(),
            ["first answer", "answer A", "answer B"]
                .map(Reply::text)
                .into(),
            move |index| {
                let gate = gate.clone();
                async move {
                    if recall && index == Some(1) {
                        gate.notified().await;
                    }
                }
            },
        )
        .await;
        let (mut app, mut runtime) = attached_fixture(dir.path(), provider).await;
        app.insert("first");
        app.prepare_or_commit(Delivery::Send);
        for (text, label) in [
            ("queued A [image #1]", "[image #1]"),
            ("queued B [image #2]", "[image #2]"),
        ] {
            app.insert(text);
            app.active
                .drafts
                .media
                .push(InlineMedia::new(PNG.to_vec(), None, label.into()).unwrap());
            app.input(Event::Key(KeyEvent::new(KeyCode::Tab, Modifiers::NONE)));
        }
        let effects = std::mem::take(&mut app.effects);
        run_runtime_effects(&mut app, &mut runtime, effects);
        tokio::time::timeout(Duration::from_secs(5), async {
            let mut started = 0;
            loop {
                let batch = runtime.events.recv().await.unwrap();
                started += batch.iter().filter(|e| matches!(e, UiEvent::Started(_))).count();
                if batch
                    .iter()
                    .any(|e| matches!(e, UiEvent::Text(t) if t == "answer A"))
                {
                    let sent = requests.lock().unwrap();
                    assert!(
                        !sent[1].to_string().contains("queued B"),
                        "B arrived before A was answered"
                    );
                }
                let done = batch
                    .iter()
                    .any(|e| matches!(e, UiEvent::Text(t) if t == if recall { "answer A" } else { "answer B" }));
                let effects = app.update(Msg::Events(batch));
                run_runtime_effects(&mut app, &mut runtime, effects);
                if recall && started == 2 && app.active.drafts.composer.is_empty() {
                    let handle = &runtime.running.as_ref().unwrap().handle;
                    let queued = handle.pending();
                    assert_eq!(queued.len(), 1);
                    assert_eq!(queued[0].text, "queued B [image #2]");
                    assert_eq!(queued[0].delivery(), Dispatch::FollowUp);
                    key(&mut app, &mut runtime, KeyCode::Up);
                    assert!(runtime.running.as_ref().unwrap().handle.pending().is_empty());
                    assert_eq!(app.active.drafts.composer.text(), "queued B [image #2]");
                    assert_eq!(app.active.drafts.media, [InlineMedia::new(PNG.to_vec(), None, "[image #2]".into()).unwrap()]);
                    release.notify_one();
                }
                if done { break; }
            }
        })
        .await
        .unwrap();
        runtime.running.take().unwrap().driver.stop().await.unwrap();
        assert!(runtime.tasks.finish(app.sessions()).await.is_empty());
        let sent = requests.lock().unwrap();
        assert_eq!(sent.len(), if recall { 2 } else { 3 });
        for (request, text) in sent[1..]
            .iter()
            .zip(["queued A [image #1]", "queued B [image #2]"])
        {
            let messages = request["messages"].as_array().unwrap();
            let new_turn = &messages[messages.len() - 2..];
            assert!(new_turn[0].to_string().contains(text));
            assert_eq!(new_turn[1].to_string().matches(PNG_BASE64).count(), 1);
        }
    }

    fn fixture_app(dir: &std::path::Path, provider: Provider) -> App {
        let mut preferences = Current::default();
        preferences
            .apply(&Change::ContextWindow {
                provider: provider.name().to_owned(),
                model: "fixture".into(),
                tokens: Some(crate::preferences::ContextWindow::try_from(100_000).unwrap()),
            })
            .unwrap();
        let settings = Settings {
            provider,
            model: "fixture".into(),
            reasoning_effort: None,
        };
        let shared = fixture_runtime(dir);
        App::new(settings, preferences, shared, Size::new(80, 24), false)
    }

    pub(super) async fn attached_fixture(
        dir: &std::path::Path,
        provider: Provider,
    ) -> (App, Frontend) {
        let mut app = fixture_app(dir, provider);
        let mut session = Session::new_ephemeral(
            app.shared.services().client().await.unwrap().clone(),
            app.shared.services().clone(),
            app.active.info.settings.clone(),
            app.active.info.preferences.as_ref().clone(),
            crate::tool::test_support::context_with(
                dir,
                crate::bart_exe(),
                Confinement::Unrestricted,
                1000,
            ),
            "fixture".into(),
        );
        session
            .rename("fixture", |_: crate::agent::Event<'_>| {})
            .await
            .unwrap();
        let mut runtime = Frontend::new(app.sessions());
        app.attach_session(*tasks::opened(session).await.unwrap());
        let attached = std::mem::take(&mut app.effects);
        run_runtime_effects(&mut app, &mut runtime, attached);

        (app, runtime)
    }

    #[tokio::test]
    async fn a_returned_paste_keeps_its_contents_when_it_cannot_fit_beside_the_draft() {
        let dir = crate::tool::test_support::TempDir::new("tui-returned-paste");
        let (provider, _) = crate::provider::mock::serve(dir.path(), vec![]).await;
        let (mut app, mut runtime) = attached_fixture(dir.path(), provider).await;
        let artifacts = app.session_view().unwrap().artifacts();
        let text = "界".repeat(250_000);
        app.paste_visible(&text);
        app.insert(" end");
        let mut saving = app.active.drafts.composer.draft().clone();
        app.active.drafts.composer.left();
        let sent = saving.save(&artifacts).unwrap();
        assert!(app.active.drafts.composer.prepared(saving));
        app.insert("!");
        assert!(app.active.drafts.composer.text().ends_with(" en!d"));

        let next = "a".repeat(400_000);
        assert!(app.active.drafts.composer.set(next.clone()));
        app.restore_steers(vec![Input::from(sent.clone())]);
        assert_eq!(app.active.drafts.composer.text(), next);
        app.active.drafts.composer.clear();
        let recall = Event::Key(KeyEvent::new(KeyCode::Up, Modifiers::ALT));
        let effects = app.update(Msg::Input(ReadEvent::Terminal(recall)));
        run_runtime_effects(&mut app, &mut runtime, effects);
        assert_eq!(app.active.drafts.composer.pasted_bytes(), text.len());
        assert_eq!(app.active.drafts.composer.draft().ready(), Some(sent));
        runtime.running.take().unwrap().driver.stop().await.unwrap();
        assert!(runtime.tasks.finish(app.sessions()).await.is_empty());
    }

    #[tokio::test]
    async fn a_late_receipt_cannot_hide_an_identical_pending_steer() {
        tokio::time::timeout(Duration::from_secs(10), async {
            let dir = crate::tool::test_support::TempDir::new("tui-repeat-input");
            let entered = Arc::new(tokio::sync::Notify::new());
            let release = Arc::new(tokio::sync::Notify::new());
            let gate = (entered.clone(), release.clone());
            let (provider, requests) = crate::provider::mock::serve_with(
                dir.path(),
                vec![Reply::text("done")],
                move |index| {
                    let (entered, release) = gate.clone();
                    async move {
                        if index == Some(0) {
                            entered.notify_one();
                            release.notified().await;
                        }
                    }
                },
            )
            .await;
            let (mut app, mut runtime) = attached_fixture(dir.path(), provider).await;
            app.insert("repeat");
            key(&mut app, &mut runtime, KeyCode::Enter);
            entered.notified().await;
            key(&mut app, &mut runtime, KeyCode::Up);
            assert!(app.active.drafts.composer.is_empty());
            app.insert("repeat");
            key(&mut app, &mut runtime, KeyCode::Enter);
            loop {
                let batch = runtime.events.recv().await.unwrap();
                let started = batch
                    .iter()
                    .any(|event| matches!(event, UiEvent::Started(_)));
                let effects = app.update(Msg::Events(batch));
                run_runtime_effects(&mut app, &mut runtime, effects);
                if started {
                    break;
                }
            }
            let recall = Event::Key(KeyEvent::new(KeyCode::Up, Modifiers::ALT));
            let effects = app.update(Msg::Input(ReadEvent::Terminal(recall)));
            run_runtime_effects(&mut app, &mut runtime, effects);
            assert_eq!(app.active.drafts.composer.text(), "repeat");
            release.notify_one();
            loop {
                let batch = runtime.events.recv().await.unwrap();
                let ended = batch
                    .iter()
                    .any(|event| matches!(event, UiEvent::Ended { .. }));
                let effects = app.update(Msg::Events(batch));
                run_runtime_effects(&mut app, &mut runtime, effects);
                if ended {
                    break;
                }
            }
            assert_eq!(requests.lock().unwrap().len(), 1);
            assert_eq!(app.active.drafts.composer.text(), "repeat");
            runtime.running.take().unwrap().driver.stop().await.unwrap();
            assert!(runtime.tasks.finish(app.sessions()).await.is_empty());
        })
        .await
        .unwrap();
    }

    #[tokio::test]
    async fn fork_enters_a_separate_session_with_the_same_transcript() {
        let dir = tempfile::tempdir().unwrap();
        let (provider, _) =
            crate::provider::mock::serve(dir.path(), vec![Reply::text("original answer")]).await;
        let mut app = fixture_app(dir.path(), provider);
        let mut runtime = Frontend::new(app.sessions());
        let mut source = app
            .shared
            .open(
                app.active.info.settings.clone(),
                app.active.info.preferences.clone(),
                crate::agent::SessionSource::New,
            )
            .await
            .unwrap();
        source
            .turn(
                "original question".to_owned().into(),
                |_: crate::agent::Event<'_>| {},
            )
            .await
            .unwrap();
        let id = source.id().to_owned();
        app.attach_session(*tasks::opened(source).await.unwrap());
        let attached = std::mem::take(&mut app.effects);
        run_runtime_effects(&mut app, &mut runtime, attached);
        app.insert("/fork");
        let effects = app.update(Msg::Input(ReadEvent::Terminal(Event::Key(KeyEvent::new(
            KeyCode::Enter,
            Modifiers::NONE,
        )))));
        run_runtime_effects(&mut app, &mut runtime, effects);
        tokio::time::timeout(Duration::from_secs(5), async {
            while app.active.view.as_ref().unwrap().id() == id {
                let done = runtime.tasks.next().await.unwrap();
                let effects = app.update(Msg::Done(done));
                run_runtime_effects(&mut app, &mut runtime, effects);
            }
        })
        .await
        .unwrap();
        assert_eq!(app.active.transcript.answer(0), Ok("original answer"));
        runtime.running.take().unwrap().driver.stop().await.unwrap();
        let failures = runtime.tasks.finish(app.sessions()).await;
        assert!(failures.is_empty(), "task cleanup failed: {failures:?}");
        assert!(app.sessions().resume(&id).is_ok());
    }

    #[tokio::test]
    async fn escape_cancels_model_switch_without_sending_the_draft() {
        use crate::provider::mock;

        tokio::time::timeout(Duration::from_secs(5), async {
            let dir = tempfile::tempdir().unwrap();
            let (original, requests) = mock::serve(dir.path(), vec![Reply::text("unused")]).await;
            let (mut app, mut runtime) = attached_fixture(dir.path(), original.clone()).await;
            let lookup = Arc::new(tokio::sync::Notify::new());
            let started = lookup.clone();
            let (provider, _) =
                mock::serve_with(dir.path(), vec![Reply::text("unused")], move |_| {
                    started.notify_one();
                    std::future::pending()
                })
                .await;
            app.switch(Settings {
                provider,
                ..app.active.info.settings.clone()
            });
            let effects = std::mem::take(&mut app.effects);
            run_runtime_effects(&mut app, &mut runtime, effects);
            lookup.notified().await;
            app.insert("for the new provider");
            key(&mut app, &mut runtime, KeyCode::Escape);
            key(&mut app, &mut runtime, KeyCode::Enter);
            loop {
                let batch = runtime.events.recv().await.unwrap();
                let cancelled = batch
                    .iter()
                    .any(|event| matches!(event, UiEvent::Switched(Err(_))));
                let effects = app.update(Msg::Events(batch));
                run_runtime_effects(&mut app, &mut runtime, effects);
                if cancelled {
                    break;
                }
            }
            assert_eq!(app.active.info.settings.provider, original);
            assert_eq!(app.active.drafts.composer.text(), "for the new provider");
            assert!(requests.lock().unwrap().is_empty());
            runtime.running.take().unwrap().driver.stop().await.unwrap();
            assert_eq!(
                runtime.tasks.finish(app.sessions()).await,
                Vec::<String>::new()
            );
        })
        .await
        .unwrap();
    }

    #[tokio::test]
    async fn provider_switch_before_submit_routes_prompt_to_new_provider() {
        tokio::time::timeout(Duration::from_secs(5), async {
            let dir = crate::tool::test_support::TempDir::new("tui-switch-order");
            let dir_a = dir.path().join("a");
            let dir_b = dir.path().join("b");
            std::fs::create_dir_all(&dir_a).unwrap();
            std::fs::create_dir_all(&dir_b).unwrap();
            let entered = Arc::new(tokio::sync::Notify::new());
            let release = Arc::new(tokio::sync::Notify::new());
            let gate = (entered.clone(), release.clone());
            let mut prewarm = true;
            let (provider_a, requests_a) = crate::provider::mock::serve_with(
                &dir_a,
                vec![Reply::text("wrong-provider")],
                move |index| {
                    let wait = index.is_none() && std::mem::take(&mut prewarm);
                    let (entered, release) = gate.clone();
                    async move {
                        if wait {
                            entered.notify_one();
                            release.notified().await;
                        }
                    }
                },
            )
            .await;
            let (provider_b, requests_b) =
                crate::provider::mock::serve(&dir_b, vec![Reply::text("from-b")]).await;
            let (mut app, mut runtime) = attached_fixture(dir.path(), provider_a).await;

            // Hold the driver in prewarm so switch and submit are pending together
            // when idle() first polls, and also verify a recalled prompt before the
            // switch cannot let a stale start token overtake the switch.
            entered.notified().await;
            app.insert("recalled-before-switch");
            app.prepare_or_commit(Delivery::Send);
            let effects = std::mem::take(&mut app.effects);
            run_runtime_effects(&mut app, &mut runtime, effects);
            let effects = app.update(Msg::Input(ReadEvent::Terminal(Event::Key(KeyEvent::new(
                KeyCode::Up,
                Modifiers::NONE,
            )))));
            run_runtime_effects(&mut app, &mut runtime, effects);
            assert_eq!(app.active.drafts.composer.text(), "recalled-before-switch");
            app.active.drafts.composer.clear();

            app.switch(Settings {
                provider: provider_b,
                model: "fixture".into(),
                reasoning_effort: None,
            });
            app.insert("for-provider-b");
            app.prepare_or_commit(Delivery::Send);
            let effects = std::mem::take(&mut app.effects);
            run_runtime_effects(&mut app, &mut runtime, effects);
            release.notify_one();

            loop {
                let batch = runtime.events.recv().await.unwrap();
                let done = batch
                    .iter()
                    .any(|e| matches!(e, UiEvent::Text(text) if text.contains("from-b")));
                let effects = app.update(Msg::Events(batch));
                run_runtime_effects(&mut app, &mut runtime, effects);
                if done {
                    break;
                }
            }
            runtime.running.take().unwrap().driver.stop().await.unwrap();
            assert!(runtime.tasks.finish(app.sessions()).await.is_empty());

            assert!(
                requests_a.lock().unwrap().is_empty(),
                "provider A must not receive a prompt submitted after switching to B"
            );
            let sent_b = requests_b.lock().unwrap();
            assert!(!sent_b.is_empty(), "provider B must receive the prompt");
            assert_eq!(
                sent_b
                    .iter()
                    .filter(|req| req.to_string().contains("for-provider-b"))
                    .count(),
                1
            );
        })
        .await
        .unwrap();
    }

    #[tokio::test]
    async fn rewind_before_submit_sends_rewound_history() {
        tokio::time::timeout(Duration::from_secs(5), async {
            let dir = crate::tool::test_support::TempDir::new("tui-rewind-order");
            let (provider, requests) = crate::provider::mock::serve(
                dir.path(),
                vec![
                    Reply::text("reply-1"),
                    Reply::text("reply-2"),
                    Reply::text("reply-after-rewind"),
                ],
            )
            .await;
            let (mut app, mut runtime) = attached_fixture(dir.path(), provider).await;

            for (prompt, expected) in [("first-kept", "reply-1"), ("second-removed", "reply-2")] {
                app.insert(prompt);
                app.prepare_or_commit(Delivery::Send);
                let effects = std::mem::take(&mut app.effects);
                run_runtime_effects(&mut app, &mut runtime, effects);
                let mut saw_reply = false;
                loop {
                    let batch = runtime.events.recv().await.unwrap();
                    if batch
                        .iter()
                        .any(|e| matches!(e, UiEvent::Text(text) if text.contains(expected)))
                    {
                        saw_reply = true;
                    }
                    let ended = batch.iter().any(|e| matches!(e, UiEvent::Ended { .. }));
                    let effects = app.update(Msg::Events(batch));
                    run_runtime_effects(&mut app, &mut runtime, effects);
                    if saw_reply && ended {
                        break;
                    }
                }
            }

            run_runtime_effects(
                &mut app,
                &mut runtime,
                vec![Effect::Send(Command::Rewind(2))],
            );
            app.insert("after-rewind");
            app.prepare_or_commit(Delivery::Send);
            let effects = std::mem::take(&mut app.effects);
            run_runtime_effects(&mut app, &mut runtime, effects);

            loop {
                let batch = runtime.events.recv().await.unwrap();
                let done = batch.iter().any(
                    |e| matches!(e, UiEvent::Text(text) if text.contains("reply-after-rewind")),
                );
                let effects = app.update(Msg::Events(batch));
                run_runtime_effects(&mut app, &mut runtime, effects);
                while app.active_task(Kind::Rewind) {
                    let done = runtime.tasks.next().await.unwrap();
                    let effects = app.update(Msg::Done(done));
                    run_runtime_effects(&mut app, &mut runtime, effects);
                }
                if done {
                    break;
                }
            }
            assert_eq!(app.active.transcript.answer(0), Ok("reply-after-rewind"));
            assert_eq!(app.active.transcript.answer(1), Ok("reply-1"));
            assert!(app.active.transcript.answer(2).is_err());
            runtime.running.take().unwrap().driver.stop().await.unwrap();
            assert!(runtime.tasks.finish(app.sessions()).await.is_empty());

            let sent = requests.lock().unwrap();
            assert_eq!(sent.len(), 3);
            let final_req = sent[2].to_string();
            assert!(final_req.contains("first-kept"), "{final_req}");
            assert!(final_req.contains("after-rewind"), "{final_req}");
            assert!(
                !final_req.contains("second-removed"),
                "submit overtook rewind and sent removed history: {final_req}"
            );
        })
        .await
        .unwrap();
    }

    #[cfg(target_os = "linux")]
    #[tokio::test]
    async fn settings_picker_recovers_mcp_after_unconfirmed_shutdown_without_flipping_permissions()
    {
        use tokio::io::{AsyncBufReadExt as _, AsyncReadExt as _, BufReader};

        tokio::time::timeout(Duration::from_secs(30), async {
            let dir = crate::tool::test_support::TempDir::new("tui-mcp-retry");
            let config = dir.path().join("config");
            let project = dir.path().join("project");
            std::fs::create_dir_all(&config).unwrap();
            std::fs::create_dir_all(&project).unwrap();

            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let held_url = format!("http://{}/mcp", listener.local_addr().unwrap());
            let old_config = crate::mcp::Config::parse(
                &serde_json::json!({"mcpServers": {"fx": {"url": held_url}}}).to_string(),
            )
            .unwrap();
            let shared = Arc::new(bart_core::Runtime::new(project.clone(), config.clone(), dir.path().into(), crate::bart_exe()));
            let services = shared.services().clone();
            let client = reqwest::Client::new();
            let mut preferences = Current::default();
            preferences.apply(&Change::Sandbox(true)).unwrap();
            let initial = preferences.effective.permissions.confinement().unwrap();
            let old_registry = crate::mcp::Registry::start(
                &old_config,
                crate::confinement::Place {
                    cwd: project.clone(),
                    executable: crate::bart_exe(),
                    spill_dir: dir.path().join("output"),
                    confinement: initial,
                    roots: None,
                },
                &client,
                &services,
            );

            let (stream, _) = tokio::time::timeout(Duration::from_secs(5), listener.accept())
                .await
                .unwrap()
                .unwrap();
            let mut socket = BufReader::new(stream);
            let mut length = 0usize;
            loop {
                let mut line = String::new();
                assert_ne!(socket.read_line(&mut line).await.unwrap(), 0);
                if line == "\r\n" {
                    break;
                }
                if let Some(value) = line.to_ascii_lowercase().strip_prefix("content-length:") {
                    length = value.trim().parse().unwrap();
                }
            }
            let mut body = vec![0; length];
            socket.read_exact(&mut body).await.unwrap();

            let marker = dir.path().join("replacement-started");
            let fixture = include_str!("../../../bart-core/src/mcp/fixtures/server.py");
            let script = format!(
                "import pathlib; pathlib.Path({:?}).write_text('started')\n{fixture}",
                marker.to_str().unwrap()
            );
            let next_config = serde_json::json!({
                "mcpServers": {"fx": {"command": "python3", "args": ["-c", script]}}
            })
            .to_string();
            std::fs::write(crate::mcp::path(&config), next_config).unwrap();

            let context = crate::tool::Context::new(
                project.clone(),
                crate::bart_exe(),
                dir.path().join("output"),
                10_000,
                initial,
                Arc::clone(&old_registry),
            )
            .unwrap();
            let (provider, requests) = crate::provider::mock::serve(
                dir.path(),
                vec![
                    Reply::python(
                        "call_work",
                        &serde_json::json!({
                            "code": "intervening_value = 42\nkept_job = bg_run(['python3', '-c', 'import time; time.sleep(30)'])\nprint('started', intervening_value)"
                        }),
                    ),
                    Reply::text("work-done"),
                    Reply::python(
                        "call_verify",
                        &serde_json::json!({
                            "code": "assert intervening_value == 42\nassert kept_job.outcome is None\nprint('SURVIVED:' + str(intervening_value) + ':running')\nmcp.find('fx')"
                        }),
                    ),
                    Reply::text("verified-after-retry"),
                ],
            )
            .await;
            preferences
                .apply(&Change::ContextWindow {
                    provider: provider.name().to_owned(),
                    model: "fixture".into(),
                    tokens: Some(crate::preferences::ContextWindow::try_from(100_000).unwrap()),
                })
                .unwrap();
            let settings = Settings {
                provider,
                model: "fixture".into(),
                reasoning_effort: None,
            };
            let mut session = Session::new_ephemeral(
                client.clone(),
                services.clone(),
                settings.clone(),
                preferences.clone(),
                context,
                "tui-mcp-retry".into(),
            );
            session.rename("fixture", |_: crate::agent::Event<'_>| {}).await.unwrap();
            let mut app = App::new(settings, preferences, shared, Size::new(80, 24), false);
            let mut runtime = Frontend::new(app.sessions());
            app.attach_session(*tasks::opened(session).await.unwrap());
        let attached = std::mem::take(&mut app.effects);
            run_runtime_effects(&mut app, &mut runtime, attached);

            let key = |code| KeyEvent::new(code, Modifiers::NONE);
            let open_settings = |app: &mut App, runtime: &mut Frontend| {
                app.insert("/settings");
                let effects = app.update(Msg::Input(ReadEvent::Terminal(Event::Key(key(
                    KeyCode::Enter,
                )))));
                run_runtime_effects(app, runtime, effects);
            };
            open_settings(&mut app, &mut runtime);
            for event in [Event::Paste("Sandbox".into()), Event::Key(key(KeyCode::Enter))] {
                let effects = app.update(Msg::Input(ReadEvent::Terminal(event)));
                run_runtime_effects(&mut app, &mut runtime, effects);
            }
            let Some(Surface::Picker(picker)) = &mut app.active.surface else {
                panic!("settings picker should be open");
            };
            let stamp = view::FrameStamp {
                seq: 1,
                size: (80, 24),
            };
            picker.confirm_mut().expect("restart confirmation").painted = Some(stamp);
            let Choice::Prefer(change) = picker.key(key(KeyCode::Enter), Some(stamp)) else {
                panic!("expected a sandbox change");
            };
            assert_eq!(change, Change::Sandbox(false));
            app.prefer(change);
            let effects = std::mem::take(&mut app.effects);
            run_runtime_effects(&mut app, &mut runtime, effects);

            assert!(!wait_preferred(&mut app, &mut runtime).await);
            let warning = app.active.status.text().expect("expected shutdown warning");
            assert!(warning.contains("shutdown unconfirmed"), "{warning}");
            assert!(warning.contains("MCP restart"), "{warning}");
            assert!(!marker.exists());
            assert!(Arc::ptr_eq(
                &app.active.view.as_ref().unwrap().registry(),
                &old_registry
            ));
            assert!(!app.active.info.preferences.effective.permissions.sandbox.enabled);
            assert_eq!(
                app.active.info.preferences.effective.permissions.sandbox.network,
                crate::confinement::Network::On
            );
            assert_eq!(app.active.info.mcp_retry, Some(Change::Sandbox(false)));
            let Some(Surface::Picker(picker)) = &app.active.surface else {
                panic!("settings picker should remain open");
            };
            assert_eq!(picker.menu().selected_key(), Some("MCP restart"));

            let effects = app.update(Msg::Input(ReadEvent::Terminal(Event::Key(key(
                KeyCode::Escape,
            )))));
            run_runtime_effects(&mut app, &mut runtime, effects);
            let effects = app.update(Msg::Input(ReadEvent::Terminal(Event::Key(key(
                KeyCode::Escape,
            )))));
            run_runtime_effects(&mut app, &mut runtime, effects);
            assert!(app.active.surface.is_none());

            let run_turn = async |app: &mut App, runtime: &mut Frontend, prompt: &str, expected: &str| {
                app.insert(prompt);
                app.prepare_or_commit(Delivery::Send);
                let effects = std::mem::take(&mut app.effects);
                run_runtime_effects(app, runtime, effects);
                let mut saw_reply = false;
                loop {
                    let batch = runtime.events.recv().await.unwrap();
                    let mut ended = false;
                    for event in &batch {
                        match event {
                            UiEvent::Text(text) => saw_reply |= text.contains(expected),
                            UiEvent::Approval(_) => panic!("unexpected approval for {prompt}"),
                            UiEvent::Ended { error, .. } => {
                                assert!(error.is_none(), "{error:?}");
                                ended = true;
                            }
                            _ => {}
                        }
                    }
                    let effects = app.update(Msg::Events(batch));
                    run_runtime_effects(app, runtime, effects);
                    if ended {
                        assert!(saw_reply, "turn ended without {expected}");
                        break;
                    }
                }
            };
            run_turn(&mut app, &mut runtime, "do intervening work", "work-done").await;
            assert_eq!(app.active.view.as_ref().unwrap().running_jobs(), 1);

            open_settings(&mut app, &mut runtime);
            let Some(Surface::Picker(picker)) = &app.active.surface else {
                panic!("settings picker should reopen");
            };
            assert_eq!(picker.menu().selected_key(), Some("MCP restart"));

            drop(socket);
            let effects = app.update(Msg::Input(ReadEvent::Terminal(Event::Key(key(
                KeyCode::Enter,
            )))));
            run_runtime_effects(&mut app, &mut runtime, effects);
            assert!(wait_preferred(&mut app, &mut runtime).await);

            assert!(app.active.status.text().is_none(), "{:?}", app.active.status.text());
            assert!(app.active.info.mcp_retry.is_none());
            assert!(!app.active.info.preferences.effective.permissions.sandbox.enabled);
            assert_eq!(
                app.active.info.preferences.effective.permissions.sandbox.network,
                crate::confinement::Network::On
            );
            let Some(Surface::Picker(picker)) = &app.active.surface else {
                panic!("settings picker should stay open after recovery");
            };
            assert_ne!(picker.menu().selected_key(), Some("MCP restart"));

            assert_eq!(
                app.active.view.as_ref().unwrap().running_jobs(),
                1,
                "MCP-only retry must not stop intervening background jobs"
            );

            let recovered = app.active.view.as_ref().unwrap().registry();
            assert!(!Arc::ptr_eq(&recovered, &old_registry));
            let tools =
                tokio::time::timeout(Duration::from_secs(10), recovered.find(Some("fx"), None))
                    .await
                    .unwrap()
                    .unwrap();
            assert!(tools.contains("echo"), "{tools}");
            assert!(marker.exists());

            let effects = app.update(Msg::Input(ReadEvent::Terminal(Event::Key(key(
                KeyCode::Escape,
            )))));
            run_runtime_effects(&mut app, &mut runtime, effects);
            assert!(app.active.surface.is_none());
            run_turn(
                &mut app,
                &mut runtime,
                "verify surviving work and recovered mcp",
                "verified-after-retry",
            )
            .await;
            let final_request = requests.lock().unwrap().last().unwrap().to_string();
            assert!(
                final_request.contains("SURVIVED:42:running"),
                "{final_request}"
            );
            assert!(final_request.contains("echo"), "{final_request}");

            runtime.running.take().unwrap().driver.stop().await.unwrap();
            assert!(runtime.tasks.finish(app.sessions()).await.is_empty());
        })
        .await
        .unwrap();
    }

    #[tokio::test]
    async fn delete_completion_keeps_unrelated_resume_pending() {
        let dir = tempfile::tempdir().unwrap();
        let (provider, _) = crate::provider::mock::serve(dir.path(), vec![]).await;
        let mut app = fixture_app(dir.path(), provider);
        app.delete("old");
        app.select_session("other".into(), dir.path().to_owned());
        let [
            Effect::Spawn(delete, Task::Delete(..)),
            Effect::Spawn(resume, Task::Resume(..)),
        ] = app.effects.as_slice()
        else {
            panic!("expected delete and resume tasks");
        };
        let (delete, resume) = (*delete, *resume);
        app.update(Msg::Done(Done {
            ticket: delete,
            result: TaskResult::Deleted("old".into(), Ok(())),
        }));
        app.update(Msg::Done(Done {
            ticket: resume,
            result: TaskResult::Resumed(Err("resume failed".into())),
        }));
        assert_eq!(app.active.status.text(), Some("resume failed"));
    }

    #[tokio::test]
    async fn delete_completion_updates_picker_behind_viewer_and_cancels_stale_scope_load() {
        let dir = tempfile::tempdir().unwrap();
        let (provider, _) = crate::provider::mock::serve(dir.path(), vec![]).await;
        let (mut app, mut runtime) = attached_fixture(dir.path(), provider).await;
        let summary = |id: &str, here, unreadable| crate::record::Summary {
            id: id.to_owned(),
            here,
            in_use: false,
            modified: std::time::SystemTime::now(),
            description: if unreadable {
                Err("bad record".into())
            } else {
                Ok(crate::record::Description {
                    meta: crate::record::Meta {
                        cwd: dir.path().to_path_buf(),
                        provider: "p".into(),
                        model: "m".into(),
                        effort: None,
                    },
                    preview: id.into(),
                })
            },
        };
        let key = |code, modifiers| {
            Msg::Input(ReadEvent::Terminal(Event::Key(KeyEvent::new(
                code, modifiers,
            ))))
        };
        let paint = |app: &mut App| {
            let mut terminal =
                ratatui::Terminal::new(ratatui::backend::TestBackend::new(80, 24)).unwrap();
            let painted = app.render_frame(&mut terminal, 0).unwrap();
            app.update(Msg::Painted(Some(painted)));
        };

        app.insert("/delete");
        let effects = app.update(key(KeyCode::Enter, Modifiers::NONE));
        let here_ticket = effects
            .iter()
            .find_map(|effect| match effect {
                Effect::Spawn(ticket, Task::Sessions(_, picker::Scope::Here)) => Some(*ticket),
                _ => None,
            })
            .expect("opening /delete should load Scope::Here");
        app.update(Msg::Done(Done {
            ticket: here_ticket,
            result: TaskResult::Sessions(
                picker::Scope::Here,
                Ok(vec![summary("a", true, false), summary("b", true, true)]),
            ),
        }));

        let effects = app.update(key(KeyCode::Tab, Modifiers::NONE));
        assert!(effects.iter().any(|effect| matches!(
            effect,
            Effect::Spawn(_, Task::Sessions(_, picker::Scope::All))
        )));
        app.update(key(KeyCode::Tab, Modifiers::NONE));

        let effects = app.update(key(KeyCode::Enter, Modifiers::NONE));
        assert!(effects.is_empty());
        paint(&mut app);
        let effects = app.update(key(KeyCode::Enter, Modifiers::NONE));
        let delete_ticket = effects
            .iter()
            .find_map(|effect| match effect {
                Effect::Spawn(ticket, Task::Delete(_, id)) if id == "a" => Some(*ticket),
                _ => None,
            })
            .expect("confirming delete should spawn Task::Delete");

        app.update(key(KeyCode::Down, Modifiers::NONE));
        app.update(key(KeyCode::Char('o'), Modifiers::CONTROL));
        assert!(matches!(app.active.surface, Some(Surface::Viewer { .. })));

        app.update(Msg::Done(Done {
            ticket: delete_ticket,
            result: TaskResult::Deleted("a".into(), Ok(())),
        }));

        app.update(key(KeyCode::Escape, Modifiers::NONE));
        let Some(Surface::Picker(picker)) = &app.active.surface else {
            panic!("closing details should restore the sessions picker");
        };
        assert_eq!(picker.menu().selected_key(), Some("b"));

        let effects = app.update(key(KeyCode::Tab, Modifiers::NONE));
        let stale_all_ticket = effects
            .iter()
            .find_map(|effect| match effect {
                Effect::Spawn(ticket, Task::Sessions(_, picker::Scope::All)) => Some(*ticket),
                _ => None,
            })
            .expect("Tab should load Scope::All");
        app.update(key(KeyCode::Tab, Modifiers::NONE));
        let effects = app.update(key(KeyCode::Enter, Modifiers::NONE));
        assert!(effects.is_empty());
        paint(&mut app);
        let effects = app.update(key(KeyCode::Enter, Modifiers::NONE));
        let delete_b = effects
            .iter()
            .find_map(|effect| match effect {
                Effect::Spawn(ticket, Task::Delete(_, id)) if id == "b" => Some(*ticket),
                _ => None,
            })
            .expect("confirming delete of b should spawn Task::Delete");
        let effects = app.update(Msg::Done(Done {
            ticket: delete_b,
            result: TaskResult::Deleted("b".into(), Ok(())),
        }));
        assert!(
            effects
                .iter()
                .any(|effect| matches!(effect, Effect::Cancel(Kind::Sessions))),
            "deleting while Scope::All is in flight must cancel the stale scan"
        );
        app.update(Msg::Done(Done {
            ticket: stale_all_ticket,
            result: TaskResult::Sessions(picker::Scope::All, Ok(vec![summary("b", true, true)])),
        }));
        let Some(Surface::Picker(picker)) = &app.active.surface else {
            panic!("picker should remain open for Tab scope after deleting last local session");
        };
        assert_eq!(picker.menu().selected_key(), None);

        runtime.running.take().unwrap().driver.stop().await.unwrap();
    }
}
