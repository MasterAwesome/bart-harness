use super::*;
use crate::tui::agents::AgentAction;
use crate::tui::{transcript::AnswerLookupError, viewer::Action as ViewerAction};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Slash {
    New,
    Fork,
    Rename,
    Attach,
    Resume,
    Delete,
    Settings,
    Model,
    Effort,
    Copy,
    Mcps,
    Compact,
    Rewind,
    Agents,
    Swarm,
    Quit,
}
pub(super) const COMMANDS: [(Slash, &str, &str); 16] = [
    (Slash::Attach, "attach", "attach a file (/attach PATH)"),
    (Slash::New, "new", "start a new session"),
    (Slash::Fork, "fork", "branch this session into a new one"),
    (Slash::Rename, "rename", "name this session"),
    (Slash::Resume, "resume", "continue an earlier session"),
    (Slash::Delete, "delete", "delete a session"),
    (Slash::Settings, "settings", "change Bart preferences"),
    (Slash::Model, "model", "choose the provider and model"),
    (Slash::Effort, "effort", "choose the reasoning effort"),
    (
        Slash::Copy,
        "copy",
        "copy an answer as markdown (/copy [N])",
    ),
    (
        Slash::Mcps,
        "mcps",
        "MCP servers and their tools; enable or disable one",
    ),
    (
        Slash::Compact,
        "compact",
        "compact context and retain Python state",
    ),
    (
        Slash::Rewind,
        "rewind",
        "remove a message you sent, and what followed it",
    ),
    (
        Slash::Agents,
        "agents",
        "show agents, swarm boards and transcripts",
    ),
    (
        Slash::Swarm,
        "swarm",
        "coordinate agents on a shared board (/swarm PROMPT)",
    ),
    (Slash::Quit, "quit", "leave bart"),
];

#[derive(Clone, Copy)]
pub(super) enum Suggestion<'a> {
    Command(&'static (Slash, &'static str, &'static str)),
    Skill(&'a crate::agent::SkillSummary),
}

impl<'a> Suggestion<'a> {
    pub(super) fn label(self) -> (&'a str, &'a str) {
        match self {
            Self::Command((_, name, about)) => (name, about),
            Self::Skill(skill) => (&skill.name, skill.description.as_deref().unwrap_or("skill")),
        }
    }
}

pub(super) fn parse_slash(text: &str) -> Option<(Slash, Option<String>)> {
    let text = text.strip_prefix('/')?;
    let (name, argument) = text
        .split_once(char::is_whitespace)
        .map_or((text, None), |(name, rest)| {
            (name, (!rest.trim().is_empty()).then(|| rest.to_owned()))
        });
    COMMANDS
        .iter()
        .find(|(_, known, _)| *known == name)
        .map(|(command, _, _)| (*command, argument))
}

impl App {
    pub(super) fn input(&mut self, event: Event) {
        if self.opening() && matches!(event, Event::Key(_) | Event::Paste(_)) {
            if !self.starting() {
                if let Event::Key(key) = event
                    && (key.kind != KeyEventKind::Press || self.global_key(key))
                {
                    return;
                }
                self.set_status(
                    StatusKind::Info,
                    "wait for the session to open before typing",
                );
                return;
            }
            if matches!(event, Event::Key(key) if key.kind != KeyEventKind::Press) {
                return;
            }
            self.work.on_open = None;
            if let Event::Key(key) = event
                && matches!(key.code, KeyCode::Enter | KeyCode::Tab)
                && key.modifiers.is_empty()
                && self.active.drafts.composer.text() != "/quit"
                && self.active.surface.is_none()
                && !self.active.scrollback.search().in_mode()
            {
                self.work.on_open = Some(key);
                return;
            }
        }
        if matches!(event, Event::Key(_) | Event::Paste(_))
            && self.active.surface.is_none()
            && let Some(files) = &mut self.active.drafts.files
            && !files.deferred.is_empty()
        {
            files.deferred.push(event);
            return;
        }
        match event {
            Event::Key(mut key) if key.kind == KeyEventKind::Press => {
                if key.code == KeyCode::Char('[') && key.modifiers.contains(Modifiers::CONTROL) {
                    key.code = KeyCode::Escape;
                    key.modifiers = Modifiers::NONE;
                }
                if self.global_key(key) {
                    return;
                }
                if self.active.surface.is_none() && self.active.agents.is_some() {
                    self.agent_key(key);
                    return;
                }
                if self.active.surface.is_none() {
                    if key.code == KeyCode::End && key.modifiers.contains(Modifiers::CONTROL) {
                        self.active.scrollback.follow();
                        return;
                    }
                    if self.active.scrollback.search_key(key) {
                        self.active.status.clear();
                        return;
                    }
                }
                if key.code == KeyCode::Escape
                    && self.active.surface.is_none()
                    && self
                        .active
                        .turn
                        .as_ref()
                        .is_some_and(|turn| turn.progress.waiting_for_reset())
                {
                    self.set_picker(None);
                    self.interrupt(false);
                    return;
                }
                if let Some((viewer, transcript, status)) = self.active.viewer() {
                    match viewer.key(key, transcript.details(), &transcript.live_tools, status) {
                        Some(ViewerAction::Close) => {
                            self.close_details();
                        }
                        Some(ViewerAction::Copy { text, what }) => {
                            self.copy_text(text, what.into());
                        }
                        None => {}
                    }
                    return;
                }
                if key.code == KeyCode::Escape && self.active.surface.is_none() {
                    self.cancel_picker_tasks();
                }
                if self.active.surface.is_none() {
                    match key.code {
                        KeyCode::PageUp => {
                            self.active.scrollback.scroll(false);
                            return;
                        }
                        KeyCode::PageDown => {
                            self.active.scrollback.scroll(true);
                            return;
                        }
                        _ => {}
                    }
                    self.active.scrollback.clear_selection();
                }
                self.composer_key(key);
                self.sync_file_completions();
            }
            Event::Paste(text) => {
                if let Some(Surface::Viewer { viewer, .. }) = &mut self.active.surface {
                    if let Err(reason) = viewer.paste(&text) {
                        self.set_status(StatusKind::Info, reason);
                    }
                } else if self.active.surface.is_none()
                    && let Some(pane) = &mut self.active.agents
                {
                    if let Err(reason) = pane.paste(&text) {
                        self.set_status(StatusKind::Info, reason);
                    }
                } else if self.active.surface.is_none() && self.active.scrollback.search().in_mode()
                {
                    if self.active.scrollback.search().prompting() {
                        match self.active.scrollback.search_paste(&text) {
                            Ok(()) => self.active.status.clear(),
                            Err(reason) => self.set_status(StatusKind::Info, reason),
                        }
                    }
                } else {
                    self.paste_visible(&text);
                    self.sync_file_completions();
                }
            }
            Event::Mouse(mouse) => {
                self.mouse(mouse);
                if self.active.drafts.files.is_some() {
                    self.sync_file_completions();
                }
            }
            Event::FocusIn => self.refresh_screen(),
            _ => {}
        }
    }

    fn agent_key(&mut self, key: KeyEvent) {
        let Some(pane) = &mut self.active.agents else {
            return;
        };
        let action = pane.key(key);
        self.agent_action(action);
    }

    fn agent_action(&mut self, action: AgentAction) {
        let Some(pane) = &mut self.active.agents else {
            return;
        };
        let agents = self.active.view.as_ref().and_then(SessionView::agents);
        match action {
            AgentAction::Sync(step) => self.sync_agents(step),
            AgentAction::Close => {
                self.active.agents = None;
                self.cancel_task(Kind::Inspect);
            }
            AgentAction::Jump(name) => {
                if let Some(info) = agents
                    .and_then(|a| a.get(&name))
                    .filter(|i| i.member && pane.on_board())
                {
                    pane.jump_to(info);
                    self.sync_agents(0);
                }
            }
            AgentAction::Stop => {
                if let Some(agents) = agents
                    && let Err(reason) = pane.stop(agents)
                {
                    self.sync_agents(0);
                    self.set_status(StatusKind::Info, format!("Stop rejected: {reason}"));
                }
            }
            AgentAction::None => (),
        }
    }

    fn global_key(&mut self, key: KeyEvent) -> bool {
        if !key.modifiers.contains(Modifiers::CONTROL) {
            return false;
        }
        if matches!(key.code, KeyCode::Char('c' | 'C')) && key.modifiers.contains(Modifiers::SHIFT)
        {
            return true;
        }
        match key.code {
            KeyCode::Char('c') => {
                if self
                    .active
                    .quit_armed
                    .is_some_and(|armed| armed.elapsed() < QUIT_WINDOW)
                {
                    self.effects.push(Effect::Host(HostEffect::Quit));
                    return true;
                }
                self.active.quit_armed = Some(Instant::now());
                self.cancel_task(Kind::Catalog);
                if let Some(Surface::Picker(picker)) = &mut self.active.surface {
                    if picker.cancellable() {
                        self.set_picker(None);
                    } else if let Some(models) = picker.model_picker() {
                        models.finish_sign_in(false);
                    }
                } else if self.active.interruptible() {
                    self.interrupt(false);
                } else if self.active.surface.is_none() {
                    if let Some(pane) = &mut self.active.agents {
                        pane.clear_search();
                    } else if self.active.scrollback.search().in_mode() {
                        self.active.scrollback.clear_search();
                    } else {
                        self.cancel_task(Kind::Image);
                        self.active.drafts.composer.clear();
                        self.active.drafts.media.clear();
                        self.active.drafts.browsing = None;
                    }
                }
                self.set_status(StatusKind::Info, "press ctrl+c again to quit");
            }
            KeyCode::Char('s')
                if key.modifiers == Modifiers::CONTROL
                    && self.active.surface.is_none()
                    && self.active.view.is_some()
                    && self.active.agents.as_ref().map_or_else(
                        || !self.active.scrollback.search().in_mode(),
                        |pane| !pane.in_search(),
                    ) =>
            {
                if self.active.agents.is_some() {
                    self.agent_action(AgentAction::Close);
                } else {
                    self.command(Slash::Agents, None);
                }
            }
            KeyCode::Char('o') => {
                if matches!(self.active.surface, Some(Surface::Viewer { .. })) {
                    self.close_details();
                } else if self.active.surface.is_none() {
                    self.open_details(None);
                } else {
                    return false;
                }
            }
            _ => return false,
        }
        true
    }

    fn review_key(&mut self, key: KeyEvent, frame: Option<view::FrameStamp>) -> bool {
        if let Some(Surface::Approval(answer)) = &mut self.active.surface
            && answer.answer.pending()
        {
            if let Some(command) = &mut answer.command {
                match key.code {
                    KeyCode::Escape => answer.command = None,
                    KeyCode::Backspace => {
                        command.pop();
                        if command.is_empty() {
                            answer.command = None;
                        }
                    }
                    KeyCode::Char(c)
                        if !c.is_control() && command.len() <= SETTINGS_COMMAND.len() =>
                    {
                        command.push(c);
                    }
                    KeyCode::Enter | KeyCode::Tab if command == SETTINGS_COMMAND => {
                        self.command(Slash::Settings, None);
                    }
                    _ => {}
                }
                return true;
            }
            if key.modifiers.is_empty() && key.code == KeyCode::Char('/') {
                answer.command = Some("/".into());
                return true;
            }
            match answer.confirm.key(key, frame) {
                outcome @ (ConfirmOutcome::Accept | ConfirmOutcome::Cancel) => {
                    let allow = matches!(outcome, ConfirmOutcome::Accept);
                    self.effects.push(Effect::Approve {
                        answer: answer.answer.clone(),
                        allow,
                    });
                    self.active.surface = None;
                }
                ConfirmOutcome::Configure => {
                    if answer.delegated {
                        self.effects.push(Effect::Approve {
                            answer: answer.answer.clone(),
                            allow: false,
                        });
                    } else {
                        self.interrupt(false);
                    }
                    self.set_picker(Some(Picker::interpreter(
                        self.active.info.preferences.effective.clone(),
                        self.active.info.mcp_retry.clone(),
                    )));
                }
                ConfirmOutcome::Stay => {}
            }
            return key.code != KeyCode::Char('c') || !key.modifiers.contains(Modifiers::CONTROL);
        }

        false
    }

    fn picker_or_command_key(&mut self, key: KeyEvent, frame: Option<view::FrameStamp>) -> bool {
        let control = key.modifiers.contains(Modifiers::CONTROL);
        let alt = key.modifiers.contains(Modifiers::ALT);
        if let Some(Surface::Picker(picker)) = &mut self.active.surface
            && !(control && key.code == KeyCode::Char('c'))
        {
            match picker.key(key, frame) {
                Choice::Stay | Choice::Activate(_) => (),
                Choice::Back => self.cancel_task(Kind::Catalog),
                Choice::Details(error) => self.open_details(Some(error)),
                Choice::Refused(reason) => {
                    self.set_status(StatusKind::Info, reason);
                }
                Choice::Load(provider) => self.load_models(provider, CatalogUse::Picker),
                Choice::Chosen(choice) => {
                    if self.active.view.is_some() {
                        self.set_picker(None);
                    }
                    self.switch(choice)
                }
                Choice::Cancelled => {
                    self.set_picker(None);
                }
                Choice::CopyLoginLink(link) => self.copy_text(link, "sign-in link".into()),
                Choice::SignIn => {
                    self.active.status.clear();
                    self.start_task(Task::SignIn);
                }
                Choice::NeedsLogin(hint) => {
                    self.set_status(
                        StatusKind::Info,
                        format!("not logged in; run `{hint}` in a shell"),
                    );
                }
                Choice::SessionScope => self.load_sessions(),
                Choice::Resume(id, cwd) => {
                    self.set_picker(None);
                    self.select_session(id, cwd)
                }
                Choice::Prefer(preferences) => self.prefer(preferences),
                Choice::Route(route) => self.load_providers(Some(route)),
                Choice::Delete(id) => self.delete(&id),
                Choice::Toggle(name) => self.toggle_mcp(name),
                Choice::Rewind(at) => {
                    self.set_picker(None);
                    self.send_command(Command::Rewind(at))
                }
            };
            return true;
        }
        let menu = self.menu();
        if !menu.is_empty() {
            match key.code {
                KeyCode::Up => {
                    self.active.drafts.menu = self
                        .active
                        .drafts
                        .menu
                        .min(menu.len() - 1)
                        .saturating_sub(1);
                    return true;
                }
                KeyCode::Down => {
                    self.active.drafts.menu = (self.active.drafts.menu + 1).min(menu.len() - 1);
                    return true;
                }
                KeyCode::Enter | KeyCode::Tab
                    if !alt && !key.modifiers.contains(Modifiers::SHIFT) =>
                {
                    let command = match menu[self.active.drafts.menu.min(menu.len() - 1)] {
                        Suggestion::Command((command, name, _)) => {
                            if self.active_task(Kind::Skills) && self.slash_query() != Some(*name) {
                                return true;
                            }
                            *command
                        }
                        Suggestion::Skill(skill) => {
                            let name = &skill.name;
                            let submit = key.code == KeyCode::Enter;
                            let text = format!("/{name}{}", if submit { "" } else { " " });
                            self.active.drafts.composer.set(text);
                            self.active.drafts.menu = 0;
                            return !submit;
                        }
                    };
                    self.cancel_task(Kind::Image);
                    self.active.drafts.clear_command();
                    self.command(command, None);
                    return true;
                }
                _ => {}
            }
        }
        if self.active_task(Kind::Skills)
            && self.slash_query().is_some()
            && matches!(key.code, KeyCode::Enter | KeyCode::Tab)
            && !alt
            && !key.modifiers.contains(Modifiers::SHIFT)
        {
            return true;
        }
        if key.code == KeyCode::Enter
            && !alt
            && !key.modifiers.contains(Modifiers::SHIFT)
            && let Some((command, argument)) = parse_slash(self.active.drafts.composer.text())
            && !(command == Slash::Swarm && argument.is_some())
        {
            self.cancel_task(Kind::Image);
            self.active.drafts.clear_command();
            self.command(command, argument);
            return true;
        }
        self.mention_key(key)
    }

    fn mention_key(&mut self, key: KeyEvent) -> bool {
        let complete = matches!(key.code, KeyCode::Enter | KeyCode::Tab)
            && !key.modifiers.intersects(Modifiers::ALT | Modifiers::SHIFT);
        if self.active.drafts.mention_closed
            || (!complete && !matches!(key.code, KeyCode::Up | KeyCode::Down | KeyCode::Escape))
        {
            return false;
        }
        if let Some(files) = &mut self.active.drafts.files
            && files.index.is_none()
        {
            files.deferred.push(Event::Key(key));
            return true;
        }
        let found = self.mentions();
        let Some(last) = found.len().checked_sub(1) else {
            return false;
        };
        match key.code {
            KeyCode::Up => {
                self.active.drafts.menu = self.active.drafts.menu.min(last).saturating_sub(1);
            }
            KeyCode::Down => self.active.drafts.menu = (self.active.drafts.menu + 1).min(last),
            KeyCode::Escape => self.active.drafts.mention_closed = true,
            KeyCode::Enter | KeyCode::Tab => {
                let path = found[self.active.drafts.menu.min(last)].path.clone();
                if !self.active.drafts.composer.complete_mention(&path) {
                    self.set_status(StatusKind::Info, "draft limit is 1 MiB; completion refused");
                }
                self.active.drafts.menu = 0;
            }
            _ => return false,
        }
        true
    }

    fn composer_key(&mut self, key: KeyEvent) {
        let frame = self
            .confirmation_active()
            .then(|| self.review_stamp())
            .flatten();
        self.clear_picker_feedback();
        if self.review_key(key, frame) {
            return;
        }
        let control = key.modifiers.contains(Modifiers::CONTROL);
        let alt = key.modifiers.contains(Modifiers::ALT);
        if key.code == KeyCode::Up
            && alt
            && !matches!(self.active.surface, Some(Surface::Picker(_)))
            && self.active.drafts.has_pending()
            && !self.active.drafts.composer.is_empty()
        {
            self.set_status(
                StatusKind::Info,
                "finish the current draft before recalling pending input",
            );
            return;
        }
        if self.picker_or_command_key(key, frame) {
            return;
        }
        match key.code {
            KeyCode::Escape if self.active.interruptible() => self.interrupt(true),
            KeyCode::Escape => self.cancel_task(Kind::Catalog),
            KeyCode::Enter if alt || key.modifiers.contains(Modifiers::SHIFT) => {
                self.insert("\n");
            }
            KeyCode::Char('j') if control => self.insert("\n"),
            KeyCode::Char('=' | '+') if alt => {
                self.load_models(
                    self.active.info.settings.provider.clone(),
                    CatalogUse::Step { up: true },
                );
            }
            KeyCode::Char('-') if alt => {
                self.load_models(
                    self.active.info.settings.provider.clone(),
                    CatalogUse::Step { up: false },
                );
            }
            KeyCode::Enter => {
                self.cancel_task(Kind::Catalog);
                if self.active.drafts.composer.is_empty() && self.active.scrollback.in_history() {
                    self.active.scrollback.follow();
                } else {
                    if self.active.turn.is_none() {
                        self.active.scrollback.follow();
                    }
                    self.prepare_or_commit(Delivery::Send);
                }
            }
            KeyCode::Tab
                if self.active.turn.is_some() && !self.active.drafts.composer.is_empty() =>
            {
                self.prepare_or_commit(Delivery::Queue)
            }
            KeyCode::Up
                if (key.modifiers.is_empty() || key.modifiers == Modifiers::ALT)
                    && self.active.drafts.composer.is_empty()
                    && self.active.drafts.has_pending() =>
            {
                self.recall_pending()
            }
            KeyCode::Up if alt => {}
            KeyCode::Up if self.active.drafts.composer.on_first_line() => self.recall(true),
            KeyCode::Down if self.active.drafts.composer.on_last_line() => self.recall(false),
            KeyCode::Up => self.active.drafts.composer.line_up(),
            KeyCode::Down => self.active.drafts.composer.line_down(),
            KeyCode::Char('v') if control => self.paste_image(),
            KeyCode::Char('w') if control => self.active.drafts.composer.delete_to_space(),
            KeyCode::Char('u') if control => self.active.drafts.composer.delete_to_start(),
            KeyCode::Char('k') if control => self.active.drafts.composer.delete_to_end(),
            KeyCode::Char('a') if control => self.active.drafts.composer.home(),
            KeyCode::Char('e') if control => self.active.drafts.composer.end(),
            // Some terminals send ^H for Backspace.
            KeyCode::Char('h') if control => self.active.drafts.composer.backspace(),
            KeyCode::Char('b') if alt => self.active.drafts.composer.word_left(),
            KeyCode::Char('f') if alt => self.active.drafts.composer.word_right(),
            KeyCode::Char('d') if alt => self.active.drafts.composer.delete_word_right(),
            KeyCode::Left if control || alt => self.active.drafts.composer.word_left(),
            KeyCode::Right if control || alt => self.active.drafts.composer.word_right(),
            KeyCode::Backspace if control || alt => self.active.drafts.composer.delete_word_left(),
            KeyCode::Delete if control || alt => self.active.drafts.composer.delete_word_right(),
            KeyCode::Backspace => self.active.drafts.composer.backspace(),
            KeyCode::Delete => self.active.drafts.composer.delete(),
            KeyCode::Left => self.active.drafts.composer.left(),
            KeyCode::Right => self.active.drafts.composer.right(),
            KeyCode::Home => self.active.drafts.composer.home(),
            KeyCode::End => self.active.drafts.composer.end(),
            KeyCode::Char(c) if !control && !alt => {
                self.insert(c.encode_utf8(&mut [0; 4]));
            }
            _ => {}
        }
    }

    fn mouse(&mut self, mouse: termina::event::MouseEvent) {
        match Event::Mouse(mouse) {
            Event::Mouse(mouse) if matches!(self.active.surface, Some(Surface::Viewer { .. })) => {
                let stamp = self.review_stamp();
                let Some(Surface::Viewer { viewer, .. }) = &mut self.active.surface else {
                    return;
                };
                if let Some(text) = viewer.mouse(mouse, stamp) {
                    self.copy_text(text, "the selection".into());
                }
            }
            Event::Mouse(mouse) if self.active.surface.is_none() => {
                use termina::event::{MouseButton, MouseEventKind};
                let painted = self.active.paint.resized_at.is_none() && self.conversation_painted();
                if painted
                    && mouse.kind == MouseEventKind::Down(MouseButton::Left)
                    && let Some(pane) = &mut self.active.agents
                    && pane.sidebar_click(mouse.column, mouse.row)
                {
                    self.sync_agents(0);
                    return;
                }
                if let Some(pane) = &mut self.active.agents
                    && pane.on_board()
                {
                    if painted {
                        let action = pane.board_mouse(mouse);
                        self.agent_action(action);
                    }
                    return;
                }
                let main = self.active.agents.is_none();
                let (scrollback, transcript) = match &mut self.active.agents {
                    Some(pane) => (&mut pane.scrollback, &mut pane.view.transcript),
                    None => (&mut self.active.scrollback, &mut self.active.transcript),
                };
                match mouse.kind {
                    MouseEventKind::Down(MouseButton::Left) => {
                        self.active.drafts.composer.clear_selection();
                        scrollback.clear_selection();
                        if main
                            && painted
                            && self
                                .active
                                .drafts
                                .composer
                                .contains(mouse.column, mouse.row)
                        {
                            scrollback.clear_search();
                            self.active
                                .drafts
                                .composer
                                .select(mouse.column, mouse.row, false);
                            return;
                        }
                    }
                    MouseEventKind::Drag(MouseButton::Left)
                    | MouseEventKind::Up(MouseButton::Left)
                        if main && self.active.drafts.composer.selecting() =>
                    {
                        if mouse.kind == MouseEventKind::Drag(MouseButton::Left) {
                            self.active
                                .drafts
                                .composer
                                .select(mouse.column, mouse.row, true);
                        } else if let Some(text) = self.active.drafts.composer.finish_selection() {
                            self.copy_text(text, "the selection".into());
                        }
                        return;
                    }
                    _ => {}
                }
                let area = self.active.paint.conversation;
                let row = usize::from(mouse.row.saturating_sub(area.y));
                let column = usize::from(mouse.column.saturating_sub(area.x));
                let hit = area.contains((mouse.column, mouse.row).into()) && painted;
                let clickable = mouse.modifiers.is_empty() && painted;
                match mouse.kind {
                    MouseEventKind::ScrollUp => scrollback.scroll_line(false),
                    MouseEventKind::ScrollDown => scrollback.scroll_line(true),
                    MouseEventKind::Moved => {
                        scrollback.hover((hit && clickable).then_some(row));
                    }
                    MouseEventKind::Down(MouseButton::Left) if hit => {
                        scrollback.press(row, column, clickable);
                    }
                    MouseEventKind::Drag(MouseButton::Left) if painted => {
                        if mouse.row < area.y || mouse.row >= area.bottom() {
                            scrollback.select_beyond(mouse.row < area.y, column);
                        } else {
                            scrollback.select(row, column, true);
                        }
                    }
                    MouseEventKind::Up(MouseButton::Left) => {
                        if let Some(detail) = scrollback.release((hit && clickable).then_some(row))
                        {
                            self.open_detail(detail);
                        } else if let Some(text) = scrollback.selected_text(transcript) {
                            let chars = format!("{} chars", text.chars().count());
                            self.copy_text(text, chars);
                        }
                    }
                    _ => {}
                }
            }
            _ => {}
        }
    }

    fn command(&mut self, command: Slash, argument: Option<String>) {
        if self.opening() && command != Slash::Quit {
            self.set_status(StatusKind::Info, "session opening is still running");
            return;
        }
        if self.active.pending_change.is_some() && command != Slash::Quit {
            self.set_status(StatusKind::Info, "wait for settings to finish saving");
            return;
        }
        if argument.is_some()
            && !matches!(
                command,
                Slash::Rename | Slash::Copy | Slash::Attach | Slash::Effort
            )
        {
            self.set_status(StatusKind::Info, "this command takes no argument");
            return;
        }
        self.cancel_picker_tasks();
        match command {
            Slash::Attach => match argument {
                Some(path) => self.start_task(Task::Attach(path.trim().into())),
                None => self.insert("/attach "),
            },
            Slash::Swarm => self.insert("/swarm "),
            Slash::Quit => self.effects.push(Effect::Host(HostEffect::Quit)),
            Slash::Mcps => {
                if let Some(session) = &self.active.view {
                    self.set_picker(Some(Picker::mcps(session.registry())));
                }
            }
            Slash::Copy => self.copy_answer(argument.as_deref()),
            Slash::Agents => {
                self.active.agents = Some(Box::default());
                self.sync_agents(0);
            }
            Slash::Settings => {
                if let Some(Surface::Approval(approval)) = &self.active.surface
                    && !approval.delegated
                    && let Some(turn) = &mut self.active.turn
                {
                    turn.waiting = Some(approval.answer.clone());
                }
                self.set_picker(Some(Picker::settings(
                    self.active.info.preferences.effective.clone(),
                    self.active.info.mcp_retry.clone(),
                    self.active.turn.is_some(),
                )));
            }
            _ if self.active.turn.is_some() => {
                self.set_status(StatusKind::Info, "finish or interrupt the turn first");
            }
            Slash::Rename => match argument {
                Some(name) => self.send_command(Command::Rename(name)),
                None => self.set_status(StatusKind::Info, "type a name after /rename"),
            },
            Slash::Compact => {
                self.send_command(Command::Compact);
                self.active.turn = Some(Turn::new());
            }
            Slash::Rewind => {
                self.active.scrollback.clear_search();
                self.send_command(Command::Messages);
            }
            Slash::New => self.open(
                self.active.info.settings.clone(),
                OpenFrom::Start(SessionSource::New),
            ),
            Slash::Fork => {
                if self.active.info.recording_stopped {
                    self.set_status(
                        StatusKind::Error,
                        "cannot fork: recording stopped; the saved history is incomplete",
                    );
                    return;
                }
                let Some(session) = &self.active.view else {
                    self.set_status(StatusKind::Info, "nothing to fork yet");
                    return;
                };
                if session.has_jobs() {
                    self.set_status(
                        StatusKind::Info,
                        "wait for background jobs to finish before forking",
                    );
                    return;
                }
                self.open(self.active.info.settings.clone(), OpenFrom::ForkCurrent);
            }
            Slash::Resume | Slash::Delete => {
                let purpose = if command == Slash::Resume {
                    Purpose::Resume
                } else {
                    Purpose::Delete
                };
                let current = self.active.view.as_ref().map(|s| s.id().to_owned());
                self.set_picker(Some(Picker::sessions(purpose, current)));
                self.load_sessions();
            }
            Slash::Model => self.load_providers(None),
            Slash::Effort => match argument.as_deref().map(str::trim) {
                None => self.load_models(
                    self.active.info.settings.provider.clone(),
                    CatalogUse::Effort,
                ),
                Some("default") => self.switch(Settings {
                    reasoning_effort: None,
                    ..self.active.info.settings.clone()
                }),
                Some(crate::provider::PERSISTENT)
                    if self
                        .active
                        .info
                        .settings
                        .provider
                        .capabilities()
                        .persistent_reasoning =>
                {
                    self.switch(Settings {
                        reasoning_effort: Some(crate::provider::PERSISTENT.to_owned()),
                        ..self.active.info.settings.clone()
                    });
                }
                Some(_) => self.set_status(
                    StatusKind::Info,
                    "use /effort to choose a supported mode or /effort default to reset",
                ),
            },
        }
    }

    fn copy_answer(&mut self, argument: Option<&str>) {
        let Some(index) = argument.map_or(Some(0), |value| {
            let value = value.trim();
            if !value.is_empty() && value.bytes().all(|byte| byte.is_ascii_digit()) {
                value.parse::<usize>().ok()
            } else {
                None
            }
        }) else {
            self.set_status(StatusKind::Info, "usage: /copy [N] (0 = latest answer)");
            return;
        };
        match self.active.transcript.answer(index) {
            Ok(text) => {
                let what = match index {
                    0 => "the last answer".into(),
                    1 => "the previous answer".into(),
                    n => format!("answer {n} back"),
                };
                self.copy_text(text.to_owned(), what);
            }
            Err(AnswerLookupError::TooLarge) => {
                self.set_status(StatusKind::Info, "answer is too large for the copy history");
            }
            Err(AnswerLookupError::OutOfRange(count)) => {
                let message = match count {
                    0 => "no answer yet".into(),
                    1 => "only 1 answer available (use /copy 0)".into(),
                    n => format!("only {n} answers available (use /copy 0..={})", n - 1),
                };
                self.set_status(StatusKind::Info, message);
            }
        }
    }

    pub(super) fn slash_query(&self) -> Option<&str> {
        let typed = self.active.drafts.composer.text().strip_prefix('/')?;
        (!typed.contains(char::is_whitespace)).then_some(typed)
    }

    pub(super) fn menu(&self) -> Vec<Suggestion<'_>> {
        let Some(typed) = self.slash_query() else {
            return Vec::new();
        };
        let mut matches: Vec<_> = COMMANDS
            .iter()
            .map(Suggestion::Command)
            .chain(self.skills.iter().map(Suggestion::Skill))
            .filter(|item| item.label().0.starts_with(typed))
            .collect();
        if let Some(exact) = matches.iter().position(|item| item.label().0 == typed) {
            matches[..=exact].rotate_right(1);
        }
        matches
    }
}
