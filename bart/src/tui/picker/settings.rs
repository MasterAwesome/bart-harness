mod controls;
use crate::tui::tasks::Ticket;
use crate::tui::text::Clean;
use crate::tui::widgets::confirm::FrameStamp;
use crate::tui::widgets::{
    confirm::{Actions, Confirm, Outcome},
    field::{Field, Outcome as FieldOutcome},
    menu::{Hint, Menu, Row, Section, State as RowState, row},
};
use controls::Toggle;

use termina::event::{KeyCode, KeyEvent};

use super::{Choice, DEFAULT_EFFORT, Entry, Route, models::ModelPicker};
use crate::{
    approval::Mode,
    preferences::{
        Capabilities, Change, ContextWindow, InputMode, Preferences, Python, ReasoningText,
    },
    provider::{Capability, Generation, Generator, Modalities, Model, Provider, ServiceTier},
    tool::Network,
};

const REASONING: &str = "Reasoning text";
const PYTHON: &str = "Python interpreter";
const CONTEXT: &str = "Context window";
const COMPACTION: &str = "Compaction threshold";
const TOOL_INPUT: &str = "Tool input";
const TIER: &str = "Service tier";
const SEARCH: &str = "Web search";
const CAPABILITIES: &str = "Capabilities";
const CAPABILITY_CHOICES: [Option<bool>; 3] = [None, Some(true), Some(false)];

fn tool_route(label: &str) -> Option<Route> {
    match label {
        SEARCH => Some(Route::Search),
        _ => Generation::ALL
            .into_iter()
            .find(|kind| kind.label() == label)
            .map(Route::Generator),
    }
}

const RETRY_MCP: &str = "MCP restart";

struct Target {
    route: Provider,
    tiers: Vec<Option<ServiceTier>>,
    model: String,
    catalog: Option<Model>,
}

impl Target {
    fn context_change(&self, tokens: Option<ContextWindow>) -> Choice {
        Choice::Prefer(Change::ContextWindow {
            provider: self.route.name().into(),
            model: self.model.clone(),
            tokens,
        })
    }
}

enum Interaction {
    Browsing,
    Confirming(Change, Confirm),
    Editing(Editor),
    Interpreter(String, Option<Ticket>),
    Routing(Box<ModelPicker>),
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum WindowChoice {
    Default,
    Max(u64),
    Configure,
}

#[derive(Default)]
struct Editor {
    field: Field,
    pending: Option<Ticket>,
}
#[derive(Clone, Copy, PartialEq, Eq)]
enum Setup {
    Route(Route),
    Window,
}

impl Setup {
    fn row(self) -> &'static str {
        match self {
            Self::Window => CONTEXT,
            Self::Route(Route::Reviewer) => "Approval",
            Self::Route(Route::Search) => SEARCH,
            Self::Route(Route::Generator(kind)) => kind.label(),
        }
    }
}
pub(in crate::tui) struct SettingsPicker {
    preferences: Preferences,
    mcp_retry: Option<Change>,
    mode: Interaction,
    menu: Menu,
    context: Option<Target>,
    setup: Option<Setup>,
    capabilities_open: bool,
    prompting: bool,
    running: bool,
    pub(super) first_run: bool,
}

impl SettingsPicker {
    pub(super) fn new(preferences: Preferences, mcp_retry: Option<Change>) -> Self {
        Self::scoped(preferences, mcp_retry, false)
    }

    pub(super) fn scoped(
        preferences: Preferences,
        mcp_retry: Option<Change>,
        running: bool,
    ) -> Self {
        let select_retry = !running && mcp_retry.is_some();
        let mut picker = Self {
            preferences,
            mcp_retry,
            mode: Interaction::Browsing,
            menu: Menu::default(),
            context: None,
            setup: None,
            capabilities_open: false,
            prompting: false,
            running,
            first_run: false,
        };
        picker.refresh();
        if select_retry {
            picker.menu.select_key(RETRY_MCP);
            picker.refresh_hints();
        }
        picker
    }

    pub(super) fn interpreter(preferences: Preferences, mcp_retry: Option<Change>) -> Self {
        let mut picker = Self::new(preferences, mcp_retry);
        picker.menu.filter = PYTHON.into();
        picker.mode = Interaction::Interpreter(String::new(), None);
        picker.refresh();
        picker
    }

    pub(super) fn window(preferences: Preferences, mcp_retry: Option<Change>) -> Self {
        let mut picker = Self::new(preferences, mcp_retry);
        picker.menu.filter = CONTEXT.into();
        picker.refresh();
        picker.prompting = true;
        picker
    }

    pub(super) fn route(&mut self, route: Route, entries: Vec<Entry>) {
        self.setup = None;
        let picker = ModelPicker::providers(entries, true, Some(route));
        self.mode = Interaction::Routing(Box::new(picker));
    }

    pub(super) fn routing(&mut self) -> Option<&mut ModelPicker> {
        match &mut self.mode {
            Interaction::Routing(picker) => Some(&mut **picker),
            _ => None,
        }
    }

    pub(in crate::tui) fn set_running(&mut self, running: bool) {
        if self.running == running {
            return;
        }
        self.running = running;
        if running
            && !matches!(&self.mode, Interaction::Routing(picker) if picker.route == Some(Route::Reviewer))
        {
            self.mode = Interaction::Browsing;
            self.setup = None;
            self.menu = Menu::default();
        }
        self.refresh();
    }

    pub(in crate::tui) fn switched(&mut self, preferences: &Preferences) {
        self.preferences.clone_from(preferences);
        self.context = None;
        self.refresh();
    }

    pub(in crate::tui) fn needs_context(&self) -> bool {
        !self.running && self.context.is_none()
    }

    pub(in crate::tui) fn context_loaded(
        &mut self,
        provider: &Provider,
        model: String,
        catalog: Option<Model>,
    ) {
        let advertised = provider.service_tiers(catalog.as_ref());
        let tiers = if advertised.is_empty() {
            Vec::new()
        } else {
            std::iter::once(None)
                .chain(advertised.iter().cloned().map(Some))
                .collect()
        };
        self.context = Some(Target {
            route: provider.clone(),
            tiers,
            model,
            catalog,
        });
        if self.prompting
            && matches!(self.mode, Interaction::Browsing)
            && self.menu.selected_key() == Some(CONTEXT)
        {
            self.mode = Interaction::Editing(Editor::default());
        }
        self.refresh();
    }

    pub(super) fn preference_accepted(&mut self, change: &Change, ticket: Ticket) {
        if matches!(change, Change::Python(Python::Custom(_)))
            && let Interaction::Interpreter(_, pending) = &mut self.mode
        {
            *pending = Some(ticket);
        }
        if matches!(change, Change::ContextWindow { .. })
            && let Interaction::Editing(editor) = &mut self.mode
        {
            editor.pending = Some(ticket);
        }
    }
    pub(super) fn preference_failed(&mut self) {
        if let Interaction::Interpreter(_, pending) = &mut self.mode {
            *pending = None;
        }
        if let Interaction::Editing(editor) = &mut self.mode {
            editor.pending = None;
        }
    }
    pub(super) fn preferences_saved(
        &mut self,
        preferences: &Preferences,
        mcp_retry: Option<Change>,
        ticket: Ticket,
    ) -> (bool, bool) {
        self.setup = self.setup.filter(|setup| match setup {
            Setup::Window => true,
            Setup::Route(Route::Reviewer) => {
                self.preferences.permissions.approval == preferences.permissions.approval
            }
            Setup::Route(Route::Search) => self.preferences.search == preferences.search,
            Setup::Route(Route::Generator(kind)) => {
                self.preferences.generation.get(kind) == preferences.generation.get(kind)
            }
        });
        self.preferences.clone_from(preferences);
        let retry_added = self.mcp_retry.is_none() && mcp_retry.is_some();
        self.mcp_retry = mcp_retry;
        let owned = matches!(&self.mode, Interaction::Editing(editor) if editor.pending == Some(ticket))
            || matches!(&self.mode, Interaction::Interpreter(_, Some(pending)) if *pending == ticket);
        if owned {
            self.mode = Interaction::Browsing;
        }
        self.refresh();
        if retry_added && matches!(self.mode, Interaction::Browsing) {
            self.menu.select_key(RETRY_MCP);
            self.refresh();
        }
        (
            owned && self.prompting,
            matches!(self.mode, Interaction::Editing(_)),
        )
    }

    fn tier_choices(&self) -> Option<(&[Option<ServiceTier>], usize)> {
        let tiers = &self.context.as_ref()?.tiers;
        if tiers.len() < 2 {
            return None;
        }
        let index = tiers
            .iter()
            .position(|t| {
                t.as_ref().map(|tier| tier.id.as_str()) == self.preferences.service_tier.as_deref()
            })
            .unwrap_or(0);
        Some((tiers, index))
    }

    fn cycle_tier(&self, backwards: bool) -> Choice {
        let Some((tiers, index)) = self.tier_choices() else {
            return Choice::Stay;
        };
        let step = if backwards { tiers.len() - 1 } else { 1 };
        Choice::Prefer(Change::ServiceTier(
            tiers[(index + step) % tiers.len()]
                .as_ref()
                .map(|tier| tier.id.clone()),
        ))
    }

    fn sections(&self) -> Vec<Section> {
        let p = &self.preferences;
        let section = |title, rows| Section {
            title: Clean::literal(title),
            rows,
        };
        if self.running {
            let mut approval = approval_row(p, self.setup);
            let hint = if p.permissions.sandbox.enabled {
                "none runs a waiting cell · sandbox stays on"
            } else {
                "none skips cell approval, including a waiting cell"
            };
            approval.detail = if approval.detail.is_empty() {
                Clean::literal(hint)
            } else {
                Clean::new(&format!("{} · {hint}", approval.detail))
            };
            return vec![
                section("Permissions", vec![approval]),
                section("UI", vec![Toggle::diffs(p).row()]),
            ];
        }
        let capabilities = self.capabilities();
        vec![
            section("UI", ui_rows(p)),
            section("Tools", self.tools_rows(capabilities.as_ref())),
            section("Provider", self.provider_rows()),
            section("Model", self.model_rows(capabilities.as_ref())),
            section("Permissions", permissions_rows(p, self.setup)),
        ]
    }

    pub(in crate::tui) fn interpreter_draft(&self) -> Option<(&str, bool)> {
        match &self.mode {
            Interaction::Interpreter(path, ticket) => Some((path, ticket.is_some())),
            _ => None,
        }
    }

    fn capabilities(&self) -> Option<Capabilities<'_>> {
        let t = self.context.as_ref()?;
        Some(
            self.preferences
                .capabilities(&t.route, &t.model, t.catalog.as_ref()),
        )
    }

    fn tools_rows(&self, capabilities: Option<&Capabilities<'_>>) -> Vec<Row> {
        let tool = |route, detail: Option<String>| {
            let setup = Setup::Route(route);
            let label = setup.row();
            let selected = detail.is_some() || self.setup == Some(setup);
            let mut item = row(label, "", true);
            let action = if let Some(detail) = detail {
                item.detail = Clean::new(&detail);
                Clean::literal("on")
            } else {
                Clean::literal("configure")
            };
            item.options = vec![(Clean::literal("off"), !selected), (action, selected)];
            item
        };
        let search = tool(
            Route::Search,
            self.preferences.search.as_ref().map(model_label),
        );
        let mut rows = vec![search, self.python_row()];
        let network = self
            .preferences
            .permissions
            .confinement()
            .map_or(Network::Off, |c| c.network());
        let modes = capabilities.map(|c| c.modalities(network));
        rows.extend(Generation::ALL.map(|kind| {
            let detail = self
                .preferences
                .generation
                .get(&kind)
                .map(|generator| Self::generator_label(kind, generator, network, modes));
            tool(Route::Generator(kind), detail)
        }));
        if let Some(change) = &self.mcp_retry {
            let mut retry = row(RETRY_MCP, "", true);
            retry.options.push((Clean::literal("retry"), true));
            retry.detail = Clean::new(&match target_label(change) {
                Some(target) => format!("shutdown unconfirmed · retry {target}"),
                None => "shutdown unconfirmed · retry restart".into(),
            });
            rows.push(retry);
        }
        rows
    }

    fn generator_label(
        kind: Generation,
        generator: &Generator,
        network: Network,
        modes: Option<Modalities>,
    ) -> String {
        let mode = match modes {
            _ if network == Network::Off => "network off",
            None => "loading model…",
            Some(modes) if modes.turn_output == Some(kind) => "in this turn",
            Some(modes) if modes.functions() => "via function call",
            Some(_) => "needs function calling",
        };
        let mut label = generator.provider().to_owned();
        if let Generator::Model { model, voice, .. } = generator {
            label.push_str(" · ");
            label.push_str(model);
            if let Some(voice) = voice {
                label.push_str(" · ");
                label.push_str(voice);
            }
        }
        format!("{label} · {} · {mode}", generator.method().label())
    }

    fn python_row(&self) -> Row {
        let mut row = row(PYTHON, "", true);
        row.options = vec![
            (
                Clean::literal("system"),
                self.preferences.python == Python::System,
            ),
            (
                Clean::literal("managed"),
                self.preferences.python == Python::Managed,
            ),
            (
                Clean::literal("custom"),
                matches!(self.preferences.python, Python::Custom(_)),
            ),
        ];
        if let Python::Custom(path) = &self.preferences.python {
            row.detail = Clean::new(&path.display().to_string());
        }
        row
    }

    fn provider_rows(&self) -> Vec<Row> {
        let mut rows = Vec::new();
        if let Some(target) = self
            .context
            .as_ref()
            .filter(|t| t.route.capabilities().custom_tool_input)
        {
            let mode = self.preferences.tool_input(target.route.name());
            let mut input = row(TOOL_INPUT, "", true);
            input.options = vec![
                (Clean::new("Function calls"), mode == InputMode::Function),
                (Clean::new("Freeform"), mode == InputMode::Custom),
            ];
            rows.push(input);
        }
        if let Some((tiers, index)) = self.tier_choices() {
            let mut tier = row(TIER, "", true);
            tier.options = tiers
                .iter()
                .enumerate()
                .map(|(i, t)| {
                    (
                        Clean::new(
                            t.as_ref()
                                .map_or("Use provider setting", |tier| tier.id.as_str()),
                        ),
                        i == index,
                    )
                })
                .collect();
            if let Some(description) = tiers[index]
                .as_ref()
                .and_then(|tier| tier.description.as_deref())
            {
                tier.detail = Clean::new(description);
            }
            rows.push(tier);
        }
        rows.push(Toggle::wait_for_reset(&self.preferences).row());
        rows
    }

    fn model_rows(&self, capabilities: Option<&Capabilities<'_>>) -> Vec<Row> {
        let mut rows = vec![self.context_row(), compaction_row(&self.preferences)];
        if let Some(capabilities) = capabilities {
            let mut reported = Vec::new();
            let mut assumed = Vec::new();
            let mut overrides = Vec::new();
            let mut children = Vec::new();
            for key in capabilities.controls() {
                let support = capabilities.get(key);
                let setting = support.setting;
                let available = support.editable();
                let name = match key {
                    Capability::Image => "images",
                    Capability::Audio => "audio",
                    Capability::Video => "video",
                    Capability::Pdf => "PDF",
                    Capability::Document => "documents",
                    Capability::FunctionCalling => "functions",
                    _ => key.label(),
                };
                if support.detected == Some(true) {
                    reported.push(name);
                } else if support.assumed() {
                    assumed.push(name);
                }
                if available && let Some(on) = setting {
                    overrides.push(format!("{name} {}", on_off(on)));
                }
                if !self.capabilities_open && self.menu.filter.is_empty() {
                    continue;
                }
                let mut item = row(
                    key.label(),
                    if available { "" } else { "Unavailable" },
                    available || setting.is_some(),
                );
                if available {
                    item.options = CAPABILITY_CHOICES
                        .into_iter()
                        .map(|value| {
                            let label = match value {
                                None if support.automatic == Some(true) => "auto (on)",
                                None => "auto (off)",
                                Some(true) => "on",
                                Some(false) => "off",
                            };
                            (Clean::literal(label), setting == value)
                        })
                        .collect();
                }
                children.push(item);
            }
            rows.push(capabilities_header(
                self.capabilities_open,
                &reported,
                &assumed,
                &overrides,
            ));
            rows.extend(children);
        }
        rows
    }

    fn context_row(&self) -> Row {
        let Some(Target {
            route,
            model,
            catalog,
            ..
        }) = &self.context
        else {
            if let Interaction::Editing(editor) = &self.mode {
                return row(CONTEXT, &format!("{}▏", editor.field.digits), true);
            }
            return row(CONTEXT, "loading catalog…", false);
        };
        let preferences = &self.preferences;
        let provider = route.name();
        let error = preferences.window(provider, model, catalog.as_ref()).err();
        let current = preferences
            .context_override(provider, model)
            .map(ContextWindow::get);
        let default = catalog.as_ref().and_then(|m| m.context_window);
        let maximum = maximum(catalog.as_ref());
        let custom = current.filter(|&value| Some(value) != maximum);
        let configuring =
            self.setup == Some(Setup::Window) || matches!(self.mode, Interaction::Editing(_));
        let mut row = row(CONTEXT, "", true);
        if let Some(error) = error {
            row.detail = Clean::new(&error);
        }
        row.options.push((
            Clean::new(&default.map_or_else(
                || "default".to_owned(),
                |n| format!("{} default", tokens(n)),
            )),
            !configuring && current.is_none(),
        ));
        if let Some(max) = maximum {
            row.options.push((
                Clean::new(&format!("{} max", tokens(max))),
                !configuring && current == Some(max),
            ));
        }
        row.options.push(match &self.mode {
            Interaction::Editing(editor) => {
                (Clean::new(&format!("{}▏", editor.field.digits)), true)
            }
            _ => (
                Clean::new(&custom.map_or_else(
                    || "configure…".to_owned(),
                    |n| format!("{} custom", tokens(n)),
                )),
                self.setup == Some(Setup::Window) || custom.is_some(),
            ),
        });
        row
    }

    pub(super) fn routed(&mut self, choice: Choice) -> Choice {
        match choice {
            Choice::Cancelled => {
                self.mode = Interaction::Browsing;
                Choice::Back
            }
            Choice::Prefer(change) => {
                self.mode = Interaction::Browsing;
                self.propose(change)
            }
            step => step,
        }
    }

    pub(super) fn key(&mut self, key: KeyEvent, frame: Option<FrameStamp>) -> Choice {
        let navigating = matches!(self.mode, Interaction::Browsing)
            && self.setup.is_none()
            && matches!(
                key.code,
                KeyCode::Up | KeyCode::Down | KeyCode::PageUp | KeyCode::PageDown
            );
        let choice = self.handle_key(key, frame);
        if navigating {
            self.refresh_hints();
        } else if !matches!(self.mode, Interaction::Routing(_)) {
            self.refresh();
        }
        choice
    }

    fn handle_key(&mut self, key: KeyEvent, frame: Option<FrameStamp>) -> Choice {
        if let Interaction::Routing(picker) = &mut self.mode {
            if matches!(key.code, KeyCode::Right | KeyCode::Tab) {
                return Choice::Stay;
            }
            let choice = picker.key(key);
            return self.routed(choice);
        }
        if let Interaction::Interpreter(input, pending) = &mut self.mode {
            if pending.is_some() {
                return Choice::Stay;
            }
            match key.code {
                KeyCode::Escape => self.mode = Interaction::Browsing,
                KeyCode::Enter => {
                    return Choice::Prefer(Change::Python(Python::Custom(input.as_str().into())));
                }
                KeyCode::Backspace => {
                    input.pop();
                }
                KeyCode::Char(c) if !c.is_control() && input.len() + c.len_utf8() <= 4096 => {
                    input.push(c);
                }
                _ => (),
            }
            return Choice::Stay;
        }
        if matches!(self.mode, Interaction::Editing(_)) {
            return self.edit_context(key);
        }
        if let Interaction::Confirming(change, confirm) = &self.mode {
            return match confirm.key(key, frame) {
                Outcome::Accept => {
                    let change = change.clone();
                    self.mode = Interaction::Browsing;
                    Choice::Prefer(change)
                }
                Outcome::Cancel => {
                    self.mode = Interaction::Browsing;
                    Choice::Back
                }
                _ => Choice::Stay,
            };
        }
        self.browse(key)
    }

    fn browse(&mut self, key: KeyEvent) -> Choice {
        if key.code == KeyCode::Tab {
            return Choice::Stay;
        }
        let setup = self.setup.take();
        let selected = self.menu.selected_key();
        let space_toggle = key.code == KeyCode::Char(' ')
            && key.modifiers.is_empty()
            && self.menu.filter.is_empty();
        if selected == Some(CAPABILITIES)
            && (space_toggle || matches!(key.code, KeyCode::Enter | KeyCode::Left | KeyCode::Right))
        {
            self.capabilities_open = match key.code {
                KeyCode::Left => false,
                KeyCode::Right => true,
                _ => !self.capabilities_open,
            };
            self.menu.filter.clear();
            return Choice::Stay;
        }
        if (key.code == KeyCode::Enter || space_toggle)
            && let Some(toggle) = selected.and_then(|key| Toggle::find(&self.preferences, key))
        {
            return self.propose(toggle.change);
        }
        if space_toggle {
            return self.cycle_setting(false, setup);
        }
        match key.code {
            KeyCode::Enter => match selected {
                Some("Approval")
                    if setup == Some(Setup::Route(Route::Reviewer))
                        || self.preferences.permissions.approval.mode() == Mode::Auto =>
                {
                    Choice::Route(Route::Reviewer)
                }
                Some(label) if let Some(route) = tool_route(label) => Choice::Route(route),
                Some(PYTHON) if let Python::Custom(path) = &self.preferences.python => {
                    self.mode = Interaction::Interpreter(path.display().to_string(), None);
                    Choice::Stay
                }
                Some(RETRY_MCP) => self.mcp_retry.clone().map_or(Choice::Stay, Choice::Prefer),
                Some(CONTEXT)
                    if self.context.is_some()
                        && (setup == Some(Setup::Window) || self.custom_window().is_some()) =>
                {
                    self.mode = Interaction::Editing(Editor {
                        pending: None,
                        field: Field {
                            digits: self
                                .custom_window()
                                .map_or_else(String::new, |v| v.to_string()),
                        },
                    });
                    Choice::Stay
                }
                _ => Choice::Stay,
            },
            KeyCode::Left | KeyCode::Right => self.cycle_setting(key.code == KeyCode::Left, setup),
            _ => match self.menu.key(key).into() {
                Choice::Back => Choice::Cancelled,
                other => other,
            },
        }
    }

    fn cycle_setting(&mut self, backwards: bool, setup: Option<Setup>) -> Choice {
        let Some(key) = self.menu.selected_key() else {
            return Choice::Stay;
        };
        if let Some(route) = tool_route(key) {
            let disable = match route {
                Route::Search if self.preferences.search.is_some() => Some(Change::Search(None)),
                Route::Generator(kind) if self.preferences.generation.contains_key(&kind) => {
                    Some(Change::Generator(kind, None))
                }
                _ => None,
            };
            if let Some(change) = disable {
                return self.propose(change);
            }
            if setup.is_none() {
                self.setup = Some(Setup::Route(route));
            }
            return Choice::Stay;
        }
        if let Some(caps) = self.capabilities()
            && let Some(cap) = caps.controls().find(|cap| cap.label() == key)
        {
            let support = caps.get(cap);
            let current = support.setting;
            let setting = if !support.editable() {
                if current.is_none() {
                    return Choice::Stay;
                }
                None
            } else {
                let choices = CAPABILITY_CHOICES;
                let index = choices
                    .iter()
                    .position(|&choice| choice == current)
                    .unwrap_or_default();
                let step = if backwards { choices.len() - 1 } else { 1 };
                choices[(index + step) % choices.len()]
            };
            return self.propose(caps.change(cap, setting));
        }
        let change = match key {
            PYTHON => {
                let current = match self.preferences.python {
                    Python::Custom(_) => 2,
                    Python::Managed => 1,
                    Python::System => 0,
                };
                match (current + if backwards { 2 } else { 1 }) % 3 {
                    0 => Some(Change::Python(Python::System)),
                    1 => Some(Change::Python(Python::Managed)),
                    _ => {
                        self.mode = Interaction::Interpreter(String::new(), None);
                        return Choice::Stay;
                    }
                }
            }
            TOOL_INPUT => self.context.as_ref().map(|target| Change::ToolInput {
                provider: target.route.name().into(),
                mode: match self.preferences.tool_input(target.route.name()) {
                    InputMode::Function => InputMode::Custom,
                    InputMode::Custom => InputMode::Function,
                },
            }),
            TIER => return self.cycle_tier(backwards),
            CONTEXT => {
                return self.next_context_choice(backwards, setup == Some(Setup::Window));
            }
            "Approval" => {
                let current = if setup == Some(Setup::Route(Route::Reviewer)) {
                    Mode::Auto
                } else {
                    self.preferences.permissions.approval.mode()
                };
                let next = if backwards {
                    current.next().next()
                } else {
                    current.next()
                };
                if next == Mode::Auto {
                    self.setup = Some(Setup::Route(Route::Reviewer));
                    return Choice::Stay;
                }
                Some(Change::Approval(next))
            }
            REASONING => Some(Change::ReasoningSummaries(
                match (self.preferences.reasoning_summaries, backwards) {
                    (ReasoningText::Inline, false) | (ReasoningText::Off, true) => {
                        ReasoningText::Details
                    }
                    (ReasoningText::Details, false) | (ReasoningText::Inline, true) => {
                        ReasoningText::Off
                    }
                    (ReasoningText::Off, false) | (ReasoningText::Details, true) => {
                        ReasoningText::Inline
                    }
                },
            )),
            COMPACTION => {
                let next = self.preferences.compaction_threshold.step(backwards);
                (next != self.preferences.compaction_threshold)
                    .then_some(Change::CompactionThreshold(next))
            }
            _ => None,
        };
        change.map_or(Choice::Stay, |change| self.propose(change))
    }

    fn propose(&mut self, change: Change) -> Choice {
        if change.live() {
            return Choice::Prefer(change);
        }
        let mut next = self.preferences.clone();
        if change.apply(&mut next).is_ok()
            && next.permissions.confinement() != self.preferences.permissions.confinement()
        {
            match review_text(&change) {
                Some(review) => {
                    self.mode = Interaction::Confirming(
                        change,
                        Confirm::new(&review, Actions::Accept("restart")),
                    );
                    Choice::Stay
                }
                None => {
                    Choice::Refused("cannot display this settings change for confirmation".into())
                }
            }
        } else {
            Choice::Prefer(change)
        }
    }

    fn next_context_choice(&mut self, backwards: bool, configuring: bool) -> Choice {
        use WindowChoice::{Configure, Default, Max};
        let Some(target) = &self.context else {
            return Choice::Stay;
        };
        let current = self
            .preferences
            .context_override(target.route.name(), &target.model)
            .map(ContextWindow::get);
        let maximum = maximum(target.catalog.as_ref());
        let current = match current {
            _ if configuring => Configure,
            None => Default,
            Some(n) if Some(n) == maximum => Max(n),
            Some(_) => Configure,
        };
        let next = match (current, backwards) {
            (Default, false) => maximum.map_or(Configure, Max),
            (Configure, true) => maximum.map_or(Default, Max),
            (Max(_), false) | (Default, true) => Configure,
            (Max(_), true) | (Configure, false) => Default,
        };
        self.setup = (next == Configure).then_some(Setup::Window);
        match next {
            Configure => Choice::Stay,
            Default => target.context_change(None),
            Max(value) => match ContextWindow::try_from(value) {
                Ok(value) => target.context_change(Some(value)),
                Err(error) => Choice::Refused(error),
            },
        }
    }

    fn custom_window(&self) -> Option<u64> {
        let target = self.context.as_ref()?;
        self.preferences
            .context_override(target.route.name(), &target.model)
            .map(ContextWindow::get)
            .filter(|v| Some(*v) != maximum(target.catalog.as_ref()))
    }

    pub(super) fn paste(&mut self, text: &str) -> Result<(), &'static str> {
        match &mut self.mode {
            Interaction::Browsing => {
                self.setup = None;
                self.menu.paste(text)
            }
            Interaction::Routing(picker) => picker.paste(text),
            Interaction::Confirming(..) => Err("paste refused during confirmation"),
            Interaction::Interpreter(input, pending) => {
                if pending.is_some()
                    || text.chars().any(char::is_control)
                    || input.len() + text.len() > 4096
                {
                    return Err("paste refused: enter one filesystem path");
                }
                input.push_str(text);
                Ok(())
            }
            Interaction::Editing(editor) => {
                editor.field.paste(text)?;
                editor.pending = None;
                Ok(())
            }
        }
    }
    fn edit_context(&mut self, key: KeyEvent) -> Choice {
        let Interaction::Editing(editor) = &mut self.mode else {
            return Choice::Stay;
        };
        match editor.field.key(key) {
            FieldOutcome::Edited => {
                editor.pending = None;
                Choice::Stay
            }
            FieldOutcome::Cancel => {
                self.mode = Interaction::Browsing;
                Choice::Stay
            }
            FieldOutcome::Save(tokens) => match &self.context {
                Some(target) => target.context_change(Some(tokens)),
                None => Choice::Refused("wait for model settings to load".into()),
            },
            FieldOutcome::Invalid(error) => Choice::Refused(error),
            FieldOutcome::Stay => Choice::Stay,
        }
    }

    pub(super) fn confirm(&self) -> Option<&Confirm> {
        match &self.mode {
            Interaction::Confirming(_, confirm) => Some(confirm),
            _ => None,
        }
    }
    pub(super) fn confirm_mut(&mut self) -> Option<&mut Confirm> {
        match &mut self.mode {
            Interaction::Confirming(_, confirm) => Some(confirm),
            _ => None,
        }
    }
    pub(super) fn menu(&self) -> &Menu {
        match &self.mode {
            Interaction::Routing(picker) => picker.menu(),
            _ => &self.menu,
        }
    }
    pub(super) fn refresh(&mut self) {
        let selected = self.menu.selected_key().map(str::to_owned);
        self.setup = self
            .setup
            .filter(|setup| selected.as_deref() == Some(setup.row()));
        self.menu.title = if self.running {
            "settings · live"
        } else if self.first_run {
            "first run: check these settings"
        } else {
            "settings"
        }
        .into();
        self.menu.set_sections(self.sections());
        if let Some(key) = selected {
            self.menu.select_key(&key);
        }
        self.refresh_hints();
    }

    fn refresh_hints(&mut self) {
        let ready = self
            .menu
            .selected_row()
            .is_some_and(|row| row.state == RowState::Ready);
        self.menu.hints = match self.menu.selected_key() {
            _ if matches!(self.mode, Interaction::Interpreter(..)) => &[],
            _ if !ready => &[
                Hint::Back("back"),
                Hint::Rows("↑↓", "move"),
                Hint::Always("Type", "filter"),
            ],
            Some(CAPABILITIES) => &[
                Hint::Rows("Enter", "expand/collapse"),
                Hint::Back("back"),
                Hint::Rows("↑↓", "move"),
            ],
            Some(RETRY_MCP) => &[
                Hint::Rows("Enter", "retry"),
                Hint::Back("back"),
                Hint::Rows("↑↓", "move"),
            ],
            Some(name) if Toggle::find(&self.preferences, name).is_some() => &[
                Hint::Rows("Space/Enter", "toggle"),
                Hint::Always("Type", "filter"),
                Hint::Back("back"),
            ],
            Some(PYTHON) if matches!(self.preferences.python, Python::Custom(_)) => {
                &[Hint::Rows("Enter", "edit path"), Hint::Rows("←→", "switch")]
            }
            Some(CONTEXT) if matches!(self.mode, Interaction::Editing(_)) => &[
                Hint::Rows("Enter", "save tokens"),
                Hint::Always("Esc", "cancel"),
            ],
            Some(CONTEXT)
                if self.setup == Some(Setup::Window) || self.custom_window().is_some() =>
            {
                &[
                    Hint::Rows("Enter", "edit tokens"),
                    Hint::Rows("←→", "switch"),
                    Hint::Back("back"),
                ]
            }
            Some(CONTEXT) => &[
                Hint::Back("back"),
                Hint::Rows("←→", "switch"),
                Hint::Rows("↑↓", "move"),
            ],
            Some("Approval")
                if self.setup == Some(Setup::Route(Route::Reviewer))
                    || self.preferences.permissions.approval.mode() == Mode::Auto =>
            {
                &[
                    Hint::Rows("Enter", "configure auto"),
                    Hint::Rows("←→", "mode"),
                    Hint::Back("back"),
                    Hint::Rows("↑↓", "move"),
                ]
            }
            Some("Approval") => &[
                Hint::Rows("←→", "mode"),
                Hint::Back("back"),
                Hint::Rows("↑↓", "move"),
            ],
            Some(label) if tool_route(label).is_some() => &[
                Hint::Rows("Enter", "configure"),
                Hint::Rows("←→", "switch"),
                Hint::Back("back"),
                Hint::Rows("↑↓", "move"),
            ],
            _ => &[
                Hint::Rows("←→", "change"),
                Hint::Back("back"),
                Hint::Rows("↑↓", "move"),
                Hint::Always("Type", "filter"),
            ],
        };
    }
}

fn maximum(catalog: Option<&Model>) -> Option<u64> {
    catalog.and_then(|m| {
        m.max_context_window
            .filter(|&max| Some(max) != m.context_window)
    })
}

fn tokens(n: u64) -> String {
    if n.is_multiple_of(1000) {
        format!("{}k", n / 1000)
    } else {
        n.to_string()
    }
}

fn on_off(on: bool) -> String {
    if on { "on" } else { "off" }.into()
}

fn capabilities_header(
    open: bool,
    reported: &[&str],
    assumed: &[&str],
    overrides: &[String],
) -> Row {
    let action = if open { "▾ Collapse" } else { "▸ Expand" };
    let mut header = row(CAPABILITIES, "", true);
    header.options.push((Clean::literal(action), true));
    if !overrides.is_empty() {
        header.note = Clean::new(&format!("Manual: {}", overrides.join(", ")));
    }
    let mut summary = Vec::new();
    if !reported.is_empty() {
        summary.push(format!("Detected: {}", reported.join(", ")));
    }
    if !assumed.is_empty() {
        summary.push(format!("Assumed: {}", assumed.join(", ")));
    }
    if !summary.is_empty() {
        header.detail = Clean::new(&summary.join(" · "));
    }
    header
}

fn approval_row(preferences: &Preferences, setup: Option<Setup>) -> Row {
    let permissions = &preferences.permissions;
    let mut approval = row("Approval", "", true);
    approval.options = [Mode::None, Mode::Manual, Mode::Auto]
        .into_iter()
        .map(|mode| {
            (
                Clean::literal(
                    if mode == Mode::Auto && permissions.approval.reviewer().is_none() {
                        "configure auto…"
                    } else {
                        mode.name()
                    },
                ),
                if setup == Some(Setup::Route(Route::Reviewer)) {
                    mode == Mode::Auto
                } else {
                    mode == permissions.approval.mode()
                },
            )
        })
        .collect();
    if let Some(reviewer) = permissions.approval.reviewer() {
        approval.detail = Clean::new(&model_label(reviewer));
    }
    approval
}

fn permissions_rows(preferences: &Preferences, setup: Option<Setup>) -> Vec<Row> {
    let mut permissions_rows = vec![approval_row(preferences, setup)];
    permissions_rows.extend(Toggle::permissions(preferences).map(|t| t.row()));
    permissions_rows
}

fn compaction_row(preferences: &Preferences) -> Row {
    let mut item = row(
        COMPACTION,
        &preferences
            .compaction_threshold
            .percent()
            .map_or_else(|| "Auto".into(), |n| format!("{n}%")),
        true,
    );
    item.detail =
        Clean::literal("Auto reserves the larger of 15% and 16k, capped at 25%. Or set 40–85%.");
    item
}

fn ui_rows(preferences: &Preferences) -> Vec<Row> {
    let mut reasoning = row(REASONING, "", true);
    reasoning.options = [
        ("inline", ReasoningText::Inline),
        ("details only", ReasoningText::Details),
        ("off", ReasoningText::Off),
    ]
    .map(|(name, mode)| {
        (
            Clean::literal(name),
            mode == preferences.reasoning_summaries,
        )
    })
    .into();
    vec![
        Toggle::diffs(preferences).row(),
        Toggle::subagents(preferences).row(),
        reasoning,
    ]
}

fn model_label(choice: &crate::choice::Choice) -> String {
    format!(
        "{} · {} · {}",
        choice.provider,
        choice.model,
        choice.effort.as_deref().unwrap_or(DEFAULT_EFFORT)
    )
}

fn target_label(change: &Change) -> Option<String> {
    Some(match change {
        Change::Sandbox(enabled) => format!("Sandbox: {}", on_off(*enabled)),
        Change::Network(network) => format!("Network: {}", on_off(*network == Network::On)),
        _ => return None,
    })
}

fn review_text(change: &Change) -> Option<Clean> {
    let target = target_label(change)?;
    Some(Clean::new(&format!(
        "Apply {target}?\nThis change restarts the tool runtime. Python variables will be lost and running jobs will stop."
    )))
}

#[cfg(test)]
mod tests {
    use super::*;
    use termina::event::Modifiers;

    fn key(code: KeyCode) -> KeyEvent {
        KeyEvent::new(code, Modifiers::NONE)
    }

    #[test]
    fn python_picker_edits_a_path_without_changing_preferences_on_cancel_or_failure() {
        let mut picker = SettingsPicker::new(Preferences::default(), None);
        picker.menu.select_key(PYTHON);
        assert_eq!(
            picker.key(key(KeyCode::Right), None),
            Choice::Prefer(Change::Python(Python::Managed))
        );
        assert_eq!(picker.key(key(KeyCode::Left), None), Choice::Stay);
        picker.paste("/env with spaces/bin/python3").unwrap();
        let choice = Choice::Prefer(Change::Python(Python::Custom(
            "/env with spaces/bin/python3".into(),
        )));
        assert_eq!(picker.key(key(KeyCode::Enter), None), choice);
        picker.preference_failed();
        assert_eq!(picker.key(key(KeyCode::Enter), None), choice);
        assert_eq!(picker.key(key(KeyCode::Escape), None), Choice::Stay);
        assert_eq!(picker.preferences.python, Python::System);
    }

    #[test]
    fn cancelling_route_setup_keeps_the_previous_mode_and_model() {
        for configured in [false, true] {
            let mut preferences = Preferences::default();
            preferences
                .permissions
                .approval
                .set_mode(Mode::Manual)
                .unwrap();
            if configured {
                let choice = crate::choice::Choice {
                    provider: "provider".into(),
                    model: "model".into(),
                    effort: None,
                };
                assert_eq!(model_label(&choice), "provider · model · provider default");
                preferences.permissions.approval.auto(choice.clone());
                preferences.search = Some(choice);
                preferences.generation.insert(
                    Generation::Image,
                    Generator::Hosted {
                        provider: "chatgpt".into(),
                    },
                );
            }
            for (name, route) in [
                ("Approval", Route::Reviewer),
                (SEARCH, Route::Search),
                (
                    Generation::Image.label(),
                    Route::Generator(Generation::Image),
                ),
            ] {
                let mut picker = SettingsPicker::new(preferences.clone(), None);
                picker.menu.paste(name).unwrap();
                picker.refresh();
                if !configured {
                    if route == Route::Reviewer {
                        assert_eq!(picker.key(key(KeyCode::Enter), None), Choice::Stay);
                    }
                    assert_eq!(picker.key(key(KeyCode::Right), None), Choice::Stay);
                    assert_eq!(picker.preferences, preferences);
                }
                assert_eq!(picker.key(key(KeyCode::Enter), None), Choice::Route(route));
                assert_eq!(picker.preferences, preferences);
                picker.route(route, Vec::new());
                assert_eq!(
                    picker.menu().title,
                    format!("{} › choose a provider", route.title())
                );
                assert_eq!(picker.key(key(KeyCode::Escape), None), Choice::Back);
                assert_eq!(picker.preferences, preferences);
                assert_eq!(picker.menu.selected_key(), Some(name));
            }
        }
    }

    #[test]
    fn disabling_auto_requires_setup_again_from_either_mode() {
        for (mode, toward_auto) in [(Mode::None, KeyCode::Left), (Mode::Manual, KeyCode::Right)] {
            let mut prefs = Preferences::default();
            prefs.permissions.approval.auto(crate::choice::Choice {
                provider: "provider".into(),
                model: "model".into(),
                effort: None,
            });
            Change::Approval(mode).apply(&mut prefs).unwrap();
            assert!(prefs.permissions.approval.reviewer().is_none());
            let mut picker = SettingsPicker::new(prefs.clone(), None);
            picker.menu.select_key("Approval");
            picker.refresh();
            assert_eq!(picker.key(key(KeyCode::Enter), None), Choice::Stay);
            assert_eq!(picker.key(key(toward_auto), None), Choice::Stay);
            assert_eq!(
                picker.key(key(KeyCode::Enter), None),
                Choice::Route(Route::Reviewer)
            );
            assert_eq!(picker.preferences, prefs);
        }
    }

    fn fixture_provider(protocol: crate::provider::HttpProtocol) -> Provider {
        Provider::custom(
            "fixture",
            &crate::provider::Custom {
                protocol,
                url: "https://fixture.invalid/v1".into(),
                key: false,
            },
        )
        .unwrap()
    }

    #[test]
    fn capabilities_expand_filter_and_reset_for_an_unlisted_model() {
        let mut picker = SettingsPicker::new(Preferences::default(), None);
        let route = fixture_provider(crate::provider::HttpProtocol::Chat);
        picker.context_loaded(&route, "m".into(), None);
        let image = Capability::Image.label();
        assert!(
            !picker
                .model_rows(picker.capabilities().as_ref())
                .iter()
                .any(|row| row.key == image)
        );
        picker.menu.select_key(CAPABILITIES);
        assert_eq!(picker.key(key(KeyCode::Enter), None), Choice::Stay);
        picker.refresh();
        picker.menu.select_key(image);
        for (direction, enabled) in [(KeyCode::Left, false), (KeyCode::Right, true)] {
            let Choice::Prefer(change) = picker.key(key(direction), None) else {
                panic!("expected capability preference")
            };
            change.apply(&mut picker.preferences).unwrap();
            picker.refresh();
            assert_eq!(
                picker
                    .preferences
                    .capabilities(&route, "m", None)
                    .get(Capability::Image)
                    .effective(),
                Some(enabled)
            );
        }
        picker.menu.select_key(CAPABILITIES);
        assert_eq!(picker.key(key(KeyCode::Left), None), Choice::Stay);
        picker.refresh();
        picker.menu.paste(Capability::Audio.label()).unwrap();
        picker.refresh();
        assert_eq!(picker.menu.selected_key(), Some(Capability::Audio.label()));
        assert!(matches!(
            picker.key(key(KeyCode::Right), None),
            Choice::Prefer(Change::Media {
                key: Capability::Audio,
                setting: Some(true),
                ..
            })
        ));
    }

    #[test]
    fn tool_input_is_a_per_provider_responses_setting() {
        let mut picker = SettingsPicker::new(Preferences::default(), None);
        let responses = fixture_provider(crate::provider::HttpProtocol::Responses);
        picker.context_loaded(&responses, "m".into(), None);
        picker.menu.select_key(TOOL_INPUT);
        let Choice::Prefer(change) = picker.key(key(KeyCode::Right), None) else {
            panic!("expected tool input preference")
        };
        change.apply(&mut picker.preferences).unwrap();
        let saved: Preferences =
            serde_json::from_value(serde_json::to_value(&picker.preferences).unwrap()).unwrap();
        assert_eq!(saved.tool_input(responses.name()), InputMode::Custom);
        assert_eq!(saved.tool_input("chatgpt"), InputMode::Function);
        let Choice::Prefer(change) = picker.key(key(KeyCode::Left), None) else {
            panic!("expected tool input preference")
        };
        change.apply(&mut picker.preferences).unwrap();
        assert_eq!(
            picker.preferences.tool_input(responses.name()),
            InputMode::Function
        );
        picker.context_loaded(
            &fixture_provider(crate::provider::HttpProtocol::Chat),
            "m".into(),
            None,
        );
        assert!(
            !picker
                .sections()
                .iter()
                .flat_map(|s| &s.rows)
                .any(|r| r.key == TOOL_INPUT)
        );
    }

    #[test]
    fn service_tier_picker_cycles_only_available_options() {
        let mut picker = SettingsPicker::new(Preferences::default(), None);
        picker.context_loaded(
            &fixture_provider(crate::provider::HttpProtocol::Chat),
            "m".into(),
            None,
        );
        assert!(
            !picker
                .sections()
                .iter()
                .flat_map(|s| &s.rows)
                .any(|r| r.key == TIER)
        );
        let mut model = Model {
            id: "m".into(),
            visibility: crate::provider::Visibility::Listed,
            name: None,
            efforts: None,
            default_effort: None,
            summaries: None,
            verbosity: crate::provider::Verbosity::Unknown,
            image_detail: None,
            media: Default::default(),
            voices: Vec::new(),
            context_window: Some(128_000),
            service_tiers: Vec::new(),
            max_context_window: None,
            max_output_tokens: None,
        };
        let responses = fixture_provider(crate::provider::HttpProtocol::Responses);
        picker.context_loaded(&responses, "m".into(), Some(model.clone()));
        assert!(
            !picker
                .sections()
                .iter()
                .flat_map(|s| &s.rows)
                .any(|r| r.key == TIER)
        );
        picker.context_loaded(&responses, "m".into(), None);
        assert!(
            !picker
                .sections()
                .iter()
                .flat_map(|s| &s.rows)
                .any(|r| r.key == TIER)
        );
        model.service_tiers = vec![
            ServiceTier {
                id: "priority".into(),
                description: Some("1.5x speed".into()),
            },
            ServiceTier {
                id: "turbo".into(),
                description: None,
            },
        ];
        picker.context_loaded(&responses, "m".into(), Some(model));
        picker.menu.select_key(TIER);
        let tier_row = picker
            .sections()
            .into_iter()
            .flat_map(|s| s.rows)
            .find(|r| r.key == TIER)
            .unwrap();
        assert!(tier_row.detail.is_empty());
        assert_eq!(&*tier_row.options[0].0, "Use provider setting");
        assert_eq!(picker.key(key(KeyCode::Enter), None), Choice::Stay);
        assert_eq!(
            picker.key(key(KeyCode::Left), None),
            Choice::Prefer(Change::ServiceTier(Some("turbo".into())))
        );
        assert_eq!(
            picker.key(key(KeyCode::Right), None),
            Choice::Prefer(Change::ServiceTier(Some("priority".into())))
        );
        picker.preferences.service_tier = Some("priority".into());
        assert_eq!(
            &*picker
                .sections()
                .iter()
                .flat_map(|s| &s.rows)
                .find(|r| r.key == TIER)
                .unwrap()
                .detail,
            "1.5x speed"
        );
    }

    #[test]
    fn diffs_checkbox_tracks_the_saved_value() {
        use ratatui::{Terminal, backend::TestBackend};

        let mut picker = SettingsPicker::new(
            Preferences {
                diffs: false,
                ..Preferences::default()
            },
            None,
        );
        picker.menu.select_key("Diffs");
        let mut terminal = Terminal::new(TestBackend::new(80, 24)).unwrap();
        for expected in ["[ ]", "[x]"] {
            picker.refresh();
            terminal
                .draw(|frame| picker.menu().draw(frame, frame.area(), None))
                .unwrap();
            let buffer = terminal.backend().buffer();
            assert!(buffer.content.chunks(80).any(|cells| {
                let line: String = cells.iter().map(|cell| cell.symbol()).collect();
                line.split_once("Diffs")
                    .is_some_and(|(_, value)| value.trim() == expected)
            }));
            let Choice::Prefer(change) = picker.key(key(KeyCode::Enter), None) else {
                panic!("expected toggle");
            };
            change.apply(&mut picker.preferences).unwrap();
        }
        assert!(!picker.preferences.diffs);
    }

    #[test]
    fn toggles_and_choices_have_distinct_activation() {
        let mut picker = SettingsPicker::new(Preferences::default(), None);
        picker.menu.select_key(REASONING);
        assert_eq!(picker.key(key(KeyCode::Enter), None), Choice::Stay);
        for mode in [
            ReasoningText::Details,
            ReasoningText::Off,
            ReasoningText::Inline,
        ] {
            let choice = picker.key(key(KeyCode::Right), None);
            assert_eq!(choice, Choice::Prefer(Change::ReasoningSummaries(mode)));
            picker.preferences.reasoning_summaries = mode;
        }
        for setting in ["Wait for quota resets", "Diffs"] {
            picker.menu.select_key(setting);
            assert!(matches!(
                picker.key(key(KeyCode::Enter), None),
                Choice::Prefer(_)
            ));
            assert!(matches!(
                picker.key(key(KeyCode::Char(' ')), None),
                Choice::Prefer(_)
            ));
        }
        for ch in "Wait for quota".chars() {
            assert_eq!(picker.key(key(KeyCode::Char(ch)), None), Choice::Stay);
        }
        assert_eq!(picker.menu.selected_key(), Some("Wait for quota resets"));
        picker.menu.reset();
        picker.menu.select_key(SEARCH);
        assert_eq!(picker.key(key(KeyCode::Right), None), Choice::Stay);
        assert_eq!(
            picker.key(key(KeyCode::Enter), None),
            Choice::Route(Route::Search)
        );
    }

    #[test]
    fn confinement_rows_only_offer_available_controls() {
        for enabled in [false, true] {
            let mut prefs = Preferences::default();
            prefs.permissions.sandbox.enabled = enabled;
            let sections = SettingsPicker::new(prefs, None).sections();
            let visible = |name| sections.iter().flat_map(|s| &s.rows).any(|r| r.key == name);
            assert_eq!(visible("Sandbox"), cfg!(target_os = "linux"));
            assert_eq!(visible("Network"), cfg!(target_os = "linux") && enabled);
        }
    }

    #[test]
    fn configure_edits_and_cancels_in_the_context_row() {
        let mut picker = SettingsPicker::new(Preferences::default(), None);
        picker.context_loaded(
            &fixture_provider(crate::provider::HttpProtocol::Chat),
            "m".into(),
            None,
        );
        picker.menu.select_key(CONTEXT);
        picker.key(key(KeyCode::Right), None);
        picker.key(key(KeyCode::Enter), None);
        picker.paste("64000").unwrap();
        let row = picker.context_row();
        assert!(
            row.options
                .iter()
                .any(|(v, active)| *active && &**v == "64000▏")
        );
        assert!(
            matches!(picker.key(key(KeyCode::Enter), None), Choice::Prefer(Change::ContextWindow { tokens: Some(value), .. }) if value.get() == 64000)
        );
        picker.key(key(KeyCode::Escape), None);
        assert!(picker.context_row().options[0].1);
    }

    #[test]
    fn unrestricted_manual_approval_needs_no_restart_confirmation() {
        let mut picker = SettingsPicker::new(Preferences::default(), None);
        picker.paste("Approval").unwrap();
        assert_eq!(
            picker.key(key(KeyCode::Right), None),
            Choice::Prefer(Change::Approval(Mode::Manual))
        );
    }

    #[test]
    fn window_prompt_rejects_empty_input() {
        let mut picker = SettingsPicker::window(Preferences::default(), None);
        picker.context_loaded(
            &fixture_provider(crate::provider::HttpProtocol::Chat),
            "m".into(),
            None,
        );
        assert_eq!(
            picker.key(key(KeyCode::Enter), None),
            Choice::Refused("enter the model's context window in tokens".into())
        );
    }

    #[test]
    fn mcp_restart_row_retries_failed_setting_without_flipping_permissions() {
        let mut preferences = Preferences::default();
        preferences.permissions.sandbox.enabled = false;
        let ticket = Ticket {
            kind: crate::tui::tasks::Kind::Preferences,
            seq: 1,
        };
        let mut picker = SettingsPicker::new(preferences.clone(), None);
        assert_ne!(picker.menu.selected_key(), Some(RETRY_MCP));

        picker.preferences_saved(&preferences, Some(Change::Sandbox(false)), ticket);
        assert_eq!(picker.menu.selected_key(), Some(RETRY_MCP));
        assert_eq!(picker.key(key(KeyCode::Right), None), Choice::Stay);
        assert_eq!(picker.key(key(KeyCode::Left), None), Choice::Stay);
        assert_eq!(
            picker.key(key(KeyCode::Enter), None),
            Choice::Prefer(Change::Sandbox(false))
        );

        picker.preferences_saved(&preferences, None, ticket);
        assert_ne!(picker.menu.selected_key(), Some(RETRY_MCP));
    }
}
