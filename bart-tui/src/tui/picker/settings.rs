use crate::tui::tasks::Ticket;
use crate::tui::text::Clean;
use crate::tui::widgets::confirm::FrameStamp;
use crate::tui::widgets::{
    confirm::{Actions, Confirm, Outcome},
    field::{Field, Outcome as FieldOutcome},
    menu::{Hint, Menu, Row, Section, State as RowState, row},
};

use crossterm::event::{KeyCode, KeyEvent};

use super::{Choice, DEFAULT_EFFORT, Entry, Route, models::ModelPicker};
use crate::{
    approval::Mode,
    preferences::{Change, ContextWindow, Preferences},
    provider::{Model, Provider, ServiceTier},
    tool::Network,
};

const CONTEXT: &str = "Context window";
const TIER: &str = "Service tier";
const SEARCH: &str = "Web search";
const RETRY_MCP: &str = "MCP restart";

struct Target {
    tiers: Vec<Option<ServiceTier>>,
    provider: String,
    model: String,
    catalog: Option<Model>,
}

enum Interaction {
    Browsing,
    Confirming(Change, Confirm),
    Editing(Editor),
    Routing(Route, Box<ModelPicker>),
}

enum Editor {
    Draft(Field),
    Saving { field: Field, ticket: Ticket },
    Changed(Field),
}
impl Editor {
    fn field(&self) -> &Field {
        match self {
            Self::Draft(field) | Self::Saving { field, .. } | Self::Changed(field) => field,
        }
    }
    fn digits(&self) -> &str {
        &self.field().digits
    }
    fn change(&mut self, digits: String) {
        let field = Field { digits };
        *self = match self {
            Self::Draft(_) => Self::Draft(field),
            Self::Saving { .. } | Self::Changed(_) => Self::Changed(field),
        };
    }
}
pub(in crate::tui) struct SettingsPicker {
    preferences: Preferences,
    mcp_retry: Option<Change>,
    mode: Interaction,
    menu: Menu,
    context: Option<Target>,
    prompting: bool,
    pub(super) first_run: bool,
}

impl SettingsPicker {
    pub(super) fn new(preferences: Preferences, mcp_retry: Option<Change>) -> Self {
        let select_retry = mcp_retry.is_some();
        let mut picker = Self {
            preferences,
            mcp_retry,
            mode: Interaction::Browsing,
            menu: Menu::default(),
            context: None,
            prompting: false,
            first_run: false,
        };
        picker.refresh();
        if select_retry {
            picker.menu.select_key(RETRY_MCP);
            picker.refresh();
        }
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
        self.mode =
            Interaction::Routing(route, Box::new(ModelPicker::providers(entries, true, true)));
    }

    pub(super) fn routing(&mut self) -> Option<&mut ModelPicker> {
        match &mut self.mode {
            Interaction::Routing(_, picker) => Some(&mut **picker),
            _ => None,
        }
    }

    pub(super) fn needs_context(&self) -> bool {
        !matches!(self.mode, Interaction::Routing(..)) && self.context.is_none()
    }

    pub(super) fn context_loaded(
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
            tiers,
            provider: provider.name().into(),
            model,
            catalog,
        });
        self.refresh();
        if self.prompting
            && matches!(self.mode, Interaction::Browsing)
            && self.menu.selected_key() == Some(CONTEXT)
        {
            self.mode = Interaction::Editing(Editor::Draft(Field::default()));
        }
    }

    pub(super) fn preference_accepted(&mut self, change: &Change, ticket: Ticket) {
        if matches!(change, Change::ContextWindow { .. })
            && let Interaction::Editing(editor) = &mut self.mode
        {
            *editor = Editor::Saving {
                field: Field {
                    digits: editor.digits().into(),
                },
                ticket,
            };
        }
    }
    pub(super) fn preference_failed(&mut self) {
        if let Interaction::Editing(editor) = &mut self.mode {
            *editor = Editor::Draft(Field {
                digits: editor.digits().into(),
            });
        }
    }
    pub(super) fn preferences_saved(
        &mut self,
        preferences: &Preferences,
        mcp_retry: Option<Change>,
        ticket: Ticket,
    ) -> (bool, bool) {
        self.preferences.clone_from(preferences);
        let retry_added = self.mcp_retry.is_none() && mcp_retry.is_some();
        self.mcp_retry = mcp_retry;
        let owned = matches!(&self.mode, Interaction::Editing(Editor::Saving { ticket: pending, .. }) if *pending == ticket);
        if owned {
            self.mode = Interaction::Browsing;
        } else if let Interaction::Editing(editor) = &mut self.mode {
            *editor = Editor::Draft(Field {
                digits: editor.digits().into(),
            });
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
        let mut sections = settings_sections(&self.preferences, self.mcp_retry.as_ref());
        let rows = &mut sections.last_mut().expect("settings section").rows;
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
        rows.push(self.context_row());
        sections
    }

    fn context_row(&self) -> Row {
        let Some(Target {
            provider,
            model,
            catalog,
            ..
        }) = &self.context
        else {
            return row(CONTEXT, "loading catalog…", false);
        };
        let preferences = &self.preferences;
        if let Err(error) = preferences.window(provider, model, catalog.as_ref()) {
            return row(CONTEXT, &error, true);
        }
        let current = preferences
            .context_override(provider, model)
            .map(ContextWindow::get);
        let default = catalog.as_ref().and_then(|m| m.context_window);
        let maximum = maximum(catalog.as_ref());
        let custom = current.filter(|&value| Some(value) != maximum);
        let editing = matches!(self.mode, Interaction::Editing(_));
        let mut row = row(CONTEXT, "", true);
        row.options.push((
            Clean::new(&default.map_or_else(
                || "unknown".to_owned(),
                |n| format!("{} default", tokens(n)),
            )),
            !editing && current.is_none(),
        ));
        if let Some(max) = maximum {
            row.options.push((
                Clean::new(&format!("{} max", tokens(max))),
                !editing && current == Some(max),
            ));
        }
        row.options.push(match &self.mode {
            Interaction::Editing(editor) => (Clean::new(&format!("{}▏", editor.digits())), true),
            _ => (
                Clean::new(
                    &custom
                        .map_or_else(|| "custom".to_owned(), |n| format!("{} custom", tokens(n))),
                ),
                custom.is_some(),
            ),
        });
        row
    }

    pub(super) fn key(&mut self, key: KeyEvent, frame: Option<FrameStamp>) -> Choice {
        if let Interaction::Routing(route, picker) = &mut self.mode {
            let route = *route;
            return match picker.key(key) {
                Choice::Cancelled => {
                    self.mode = Interaction::Browsing;
                    Choice::Back
                }
                Choice::Chosen(choice) => {
                    self.mode = Interaction::Browsing;
                    let chosen = choice.choice();
                    self.propose(match route {
                        Route::Reviewer => Change::Reviewer(chosen),
                        Route::Search => Change::Search(Some(chosen)),
                    })
                }
                step => step,
            };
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
        if self.menu.selected_key() == Some("Tool view") {
            match key.code {
                KeyCode::Left => return Choice::Prefer(Change::Ui(crate::preferences::Ui::Cells)),
                KeyCode::Right => {
                    return Choice::Prefer(Change::Ui(crate::preferences::Ui::ToolsOnly));
                }
                _ => {}
            }
        }
        if self.menu.selected_key() == Some("Approval")
            && self.preferences.permissions.approval.mode() == Mode::Auto
            && key.code == KeyCode::Enter
        {
            return Choice::Route(Route::Reviewer);
        }
        if self.menu.selected_key() == Some(SEARCH) {
            match (key.code, self.preferences.search.is_some()) {
                (KeyCode::Left, false) => return Choice::Stay,
                (KeyCode::Left | KeyCode::Tab, true) => {
                    return Choice::Prefer(Change::Search(None));
                }
                (KeyCode::Right | KeyCode::Enter, _) | (KeyCode::Tab, false) => {
                    return Choice::Route(Route::Search);
                }
                _ => {}
            }
        }
        if self.menu.selected_key() == Some(CONTEXT) && self.context.is_some() {
            if matches!(key.code, KeyCode::Tab | KeyCode::Right) {
                return self.next_context_choice(false);
            }
            if key.code == KeyCode::Left {
                return self.next_context_choice(true);
            }
            if let KeyCode::Char(c) = key.code
                && c.is_ascii_digit()
            {
                self.mode = Interaction::Editing(Editor::Draft(Field {
                    digits: c.to_string(),
                }));
                return Choice::Stay;
            }
        }
        if key.code == KeyCode::Left {
            if self.menu.selected_key() == Some(TIER) {
                return self.cycle_tier(true);
            }
            if self.menu.selected_key() == Some("Approval") {
                let approval = &self.preferences.permissions.approval;
                return match approval.mode() {
                    Mode::Auto => self.propose(Change::Approval(Mode::Manual)),
                    Mode::Manual => self.propose(Change::Approval(Mode::None)),
                    Mode::None => match approval.reviewer() {
                        Some(reviewer) => self.propose(Change::Reviewer(reviewer.clone())),
                        None => Choice::Route(Route::Reviewer),
                    },
                };
            }
            return self
                .menu
                .selected_key()
                .map(str::to_owned)
                .map_or(Choice::Stay, |value| {
                    if value == CONTEXT || value == RETRY_MCP {
                        Choice::Stay
                    } else {
                        self.choose(&value)
                    }
                });
        }
        match self.menu.key(key).into() {
            Choice::Back => Choice::Cancelled,
            Choice::Activate(value) => self.choose(&value),
            other => other,
        }
    }

    fn choose(&mut self, value: &str) -> Choice {
        if value == TIER {
            return self.cycle_tier(false);
        }
        if value == RETRY_MCP {
            return self.mcp_retry.clone().map_or(Choice::Stay, Choice::Prefer);
        }
        if value == CONTEXT {
            if self.context.is_some() {
                self.mode = Interaction::Editing(Editor::Draft(Field::default()));
            }
            return Choice::Stay;
        }
        let approval = &self.preferences.permissions.approval;
        if value == "Approval"
            && approval.mode().next() == Mode::Auto
            && approval.reviewer().is_none()
        {
            return Choice::Route(Route::Reviewer);
        }
        let change = setting_change(&self.preferences, value);
        match change {
            Some(change) => self.propose(change),
            None => Choice::Stay,
        }
    }

    fn propose(&mut self, change: Change) -> Choice {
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

    fn next_context_choice(&mut self, backwards: bool) -> Choice {
        let Target {
            provider,
            model,
            catalog,
            ..
        } = self.context.as_ref().expect("catalog loaded");
        let current = self
            .preferences
            .context_override(provider, model)
            .map(ContextWindow::get);
        let maximum = maximum(catalog.as_ref());
        if backwards {
            return match (current, maximum) {
                (None, _) => {
                    self.mode = Interaction::Editing(Editor::Draft(Field::default()));
                    Choice::Stay
                }
                (Some(value), Some(max)) if value != max => match ContextWindow::try_from(max) {
                    Ok(max) => self.context_change(Some(max)),
                    Err(error) => Choice::Refused(error),
                },
                _ => self.context_change(None),
            };
        }
        match (current, maximum) {
            (None, Some(maximum)) => match ContextWindow::try_from(maximum) {
                Ok(maximum) => self.context_change(Some(maximum)),
                Err(error) => Choice::Refused(error),
            },
            (Some(value), maximum) if Some(value) != maximum => self.context_change(None),
            _ => {
                self.mode = Interaction::Editing(Editor::Draft(Field::default()));
                Choice::Stay
            }
        }
    }

    fn context_change(&self, tokens: Option<ContextWindow>) -> Choice {
        let Target {
            provider, model, ..
        } = self.context.as_ref().expect("catalog loaded");
        Choice::Prefer(Change::ContextWindow {
            provider: provider.clone(),
            model: model.clone(),
            tokens,
        })
    }

    pub(super) fn paste(&mut self, text: &str) -> Result<(), &'static str> {
        match &mut self.mode {
            Interaction::Browsing => self.menu.paste(text),
            Interaction::Routing(_, picker) => picker.paste(text),
            Interaction::Confirming(..) => Err("paste refused during confirmation"),
            Interaction::Editing(editor) => {
                let mut field = Field {
                    digits: editor.digits().into(),
                };
                field.paste(text)?;
                editor.change(field.digits);
                Ok(())
            }
        }
    }
    fn edit_context(&mut self, key: KeyEvent) -> Choice {
        let Interaction::Editing(editor) = &mut self.mode else {
            return Choice::Stay;
        };
        let mut field = Field {
            digits: editor.digits().into(),
        };
        let outcome = field.key(key);
        if field.digits != editor.digits() {
            editor.change(field.digits);
        }
        match outcome {
            FieldOutcome::Cancel => {
                self.mode = Interaction::Browsing;
                Choice::Stay
            }
            FieldOutcome::Save(None) if self.prompting => {
                Choice::Refused("enter the model's context window in tokens".into())
            }
            FieldOutcome::Save(tokens) => self.context_change(tokens),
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
            Interaction::Routing(_, picker) => picker.menu(),
            _ => &self.menu,
        }
    }
    pub(super) fn field(&self) -> Option<&Field> {
        match &self.mode {
            Interaction::Editing(editor) => Some(editor.field()),
            _ => None,
        }
    }
    pub(super) fn refresh(&mut self) {
        let selected = self.menu.selected_key().map(str::to_owned);
        self.menu.title = if self.first_run {
            "first run: check these settings"
        } else {
            "settings"
        }
        .into();
        self.menu.set_sections(self.sections());
        if let Some(key) = selected {
            self.menu.select_key(&key);
        }
        let ready = self.menu.selected_key().is_some_and(|key| {
            self.menu
                .sections
                .iter()
                .flat_map(|s| &s.rows)
                .any(|r| r.key == key && r.state == RowState::Ready)
        });
        self.menu.hints = match self.menu.selected_key() {
            _ if !ready => &[
                Hint::Back("Esc back"),
                Hint::Rows("↑↓ move"),
                Hint::Always("Type filter"),
            ],
            Some(RETRY_MCP) => &[
                Hint::Rows("Enter retry"),
                Hint::Back("Esc back"),
                Hint::Rows("↑↓ move"),
            ],
            Some(CONTEXT) => &[
                Hint::Rows("Enter edit"),
                Hint::Back("Esc back"),
                Hint::Rows("←→ switch"),
                Hint::Rows("digits custom"),
                Hint::Rows("↑↓ move"),
            ],
            Some("Approval") if self.preferences.permissions.approval.mode() == Mode::Auto => &[
                Hint::Rows("Enter configure"),
                Hint::Rows("←→ mode"),
                Hint::Back("Esc back"),
                Hint::Rows("↑↓ move"),
            ],
            Some(SEARCH) => &[
                Hint::Rows("Enter configure"),
                Hint::Back("Esc back"),
                Hint::Rows("← off"),
                Hint::Rows("Tab toggle"),
                Hint::Rows("↑↓ move"),
            ],
            _ => &[
                Hint::Rows("Enter/←→ change"),
                Hint::Back("Esc back"),
                Hint::Rows("↑↓ move"),
                Hint::Always("Type filter"),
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

fn setting_change(preferences: &Preferences, key: &str) -> Option<Change> {
    let permissions = &preferences.permissions;
    match key {
        "Approval" => match (
            permissions.approval.mode().next(),
            permissions.approval.reviewer(),
        ) {
            (Mode::Auto, Some(reviewer)) => Some(Change::Reviewer(reviewer.clone())),
            (Mode::Auto, None) => None,
            (mode, _) => Some(Change::Approval(mode)),
        },
        "Sandbox" if cfg!(target_os = "linux") => {
            Some(Change::Sandbox(!permissions.sandbox.enabled))
        }
        "Network" if cfg!(target_os = "linux") && permissions.sandbox.enabled => {
            Some(Change::Network(match permissions.sandbox.network {
                Network::On => Network::Off,
                Network::Off => Network::On,
            }))
        }
        "Diffs" => Some(Change::Diffs(!preferences.diffs)),
        "Wait for quota resets" => Some(Change::WaitForReset(!preferences.wait_for_reset)),
        "Reasoning text" => Some(Change::ReasoningSummaries(!preferences.reasoning_summaries)),
        "Tool view" => Some(Change::Ui(match preferences.ui {
            crate::preferences::Ui::Cells => crate::preferences::Ui::ToolsOnly,
            crate::preferences::Ui::ToolsOnly => crate::preferences::Ui::Cells,
        })),
        _ => None,
    }
}

fn settings_sections(preferences: &Preferences, mcp_retry: Option<&Change>) -> Vec<Section> {
    let permissions = &preferences.permissions;
    let setting = |key, state: String| {
        let mut row = row(key, "", setting_change(preferences, key).is_some());
        row.options.push((Clean::new(&state), true));
        row
    };
    let mut approval = row("Approval", "", true);
    approval.options = [Mode::None, Mode::Manual, Mode::Auto]
        .into_iter()
        .map(|mode| {
            (
                Clean::literal(mode.name()),
                mode == permissions.approval.mode(),
            )
        })
        .collect();
    if let Some(reviewer) = permissions
        .approval
        .reviewer()
        .filter(|_| permissions.approval.mode() == Mode::Auto)
    {
        approval.detail = Clean::new(&model_label(reviewer));
    }
    let mut permissions_rows = vec![approval];
    permissions_rows.extend([
        setting("Sandbox", on_off(permissions.sandbox.enabled)),
        setting(
            "Network",
            if permissions.sandbox.enabled {
                on_off(permissions.sandbox.network == Network::On)
            } else {
                "on · sandbox off".into()
            },
        ),
    ]);
    if let Some(change) = mcp_retry {
        let mut retry = row(RETRY_MCP, "", true);
        retry.options.push((Clean::literal("retry"), true));
        retry.detail = Clean::new(&match target_label(change) {
            Some(target) => format!("shutdown unconfirmed · retry {target}"),
            None => "shutdown unconfirmed · retry restart".into(),
        });
        permissions_rows.push(retry);
    }
    let mut other_rows = vec![
        setting("Diffs", on_off(preferences.diffs)),
        setting("Wait for quota resets", on_off(preferences.wait_for_reset)),
        setting("Reasoning text", on_off(preferences.reasoning_summaries)),
    ];
    let mut ui = row("Tool view", "", true);
    ui.options = vec![
        (
            Clean::literal("cells"),
            preferences.ui == crate::preferences::Ui::Cells,
        ),
        (
            Clean::literal("tools-only"),
            preferences.ui == crate::preferences::Ui::ToolsOnly,
        ),
    ];
    other_rows.push(ui);
    let mut search = row(SEARCH, "", true);
    search.options = vec![
        (Clean::literal("off"), preferences.search.is_none()),
        (Clean::literal("on"), preferences.search.is_some()),
    ];
    if let Some(route) = &preferences.search {
        search.detail = Clean::new(&model_label(route));
    }
    other_rows.push(search);
    vec![
        Section {
            title: Clean::literal("Permissions"),
            rows: permissions_rows,
        },
        Section {
            title: Clean::literal("Other settings"),
            rows: other_rows,
        },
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
        Change::Approval(mode) => format!("Approval: {}", mode.name()),
        Change::Reviewer(choice) => format!("Reviewer: {}", model_label(choice)),
        _ => return None,
    })
}

fn review_text(change: &Change) -> Option<Clean> {
    let target = target_label(change)?;
    Some(Clean::new(&format!(
        "{target}\nPython state lost.\nBackground jobs stop."
    )))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crossterm::event::KeyModifiers;

    fn key(code: KeyCode) -> KeyEvent {
        KeyEvent::new(code, KeyModifiers::NONE)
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
            }
            for (name, route) in [("Approval", Route::Reviewer), (SEARCH, Route::Search)] {
                let mut picker = SettingsPicker::new(preferences.clone(), None);
                picker.menu.paste(name).unwrap();
                picker.refresh();
                assert_eq!(picker.key(key(KeyCode::Enter), None), Choice::Route(route));
                assert_eq!(picker.preferences, preferences);
                picker.route(route, Vec::new());
                assert_eq!(picker.key(key(KeyCode::Esc), None), Choice::Back);
                assert_eq!(picker.preferences, preferences);
                assert_eq!(picker.menu.selected_key(), Some(name));
            }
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
            efforts: Vec::new(),
            default_effort: None,
            summaries: None,
            verbosity: None,
            images: crate::provider::ImageInput::Supported,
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
    fn unrestricted_manual_approval_needs_no_restart_confirmation() {
        let mut picker = SettingsPicker::new(Preferences::default(), None);
        picker.paste("Approval").unwrap();
        assert_eq!(
            picker.key(key(KeyCode::Enter), None),
            Choice::Prefer(Change::Approval(Mode::Manual))
        );
    }

    #[test]
    fn window_prompt_rejects_empty_input_on_tab_as_well_as_enter() {
        let mut picker = SettingsPicker::window(Preferences::default(), None);
        picker.context_loaded(
            &fixture_provider(crate::provider::HttpProtocol::Chat),
            "m".into(),
            None,
        );
        assert_eq!(
            picker.key(key(KeyCode::Tab), None),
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
        assert_eq!(picker.key(key(KeyCode::Left), None), Choice::Stay);
        assert_eq!(
            picker.key(key(KeyCode::Enter), None),
            Choice::Prefer(Change::Sandbox(false))
        );

        picker.preferences_saved(&preferences, None, ticket);
        assert_ne!(picker.menu.selected_key(), Some(RETRY_MCP));
    }
}
