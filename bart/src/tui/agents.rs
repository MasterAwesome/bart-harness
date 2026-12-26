mod board;

use std::{collections::VecDeque, fmt::Write as _, sync::Arc};
use termina::event::{KeyCode, KeyEvent, Modifiers};

use super::{
    palette::Ink,
    scrollback::Scrollback,
    text::{Clean, clip_end, width},
    theme,
    transcript::{self, Transcript},
};
use crate::{
    agent::supervisor::{
        AgentInfo, AgentRow, AgentSupervisor, BoardCursor, BoardPage, Inspection, InspectionScope,
    },
    tool::Live,
};
use ratatui::{
    Frame,
    layout::{Constraint, Layout, Rect},
    text::{Line, Span},
    widgets::Paragraph,
};

#[derive(Default)]
pub(super) struct View {
    history: Option<Inspection>,
    pub transcript: Transcript,
}

#[derive(Default)]
pub(super) struct AgentsPane {
    roster: Vec<AgentRow>,
    requested: u64,
    cache: VecDeque<(String, usize, View)>,
    jump: Option<AgentRow>,
    sidebar: Rect,
    height: u16,
    hits: Vec<Option<usize>>,
    board: board::Board,
    selected: usize,
    stop_stale: bool,
    total: usize,
    pub scrollback: Scrollback,
    pub view: View,
    pub error: Option<String>,
    reading: bool,
}

pub(super) enum AgentAction {
    Sync(isize),
    Jump(String),
    Close,
    Stop,
    None,
}

pub(super) enum Loaded {
    Board(board::Content),
    Agent {
        view: Box<View>,
        expanded: bool,
    },
    Append {
        history: Inspection,
        live: Arc<Live>,
        preferences: Arc<crate::preferences::Current>,
        width: u16,
        finished: bool,
    },
}

pub(super) enum Load {
    Board {
        agents: Arc<AgentSupervisor>,
        topic: Option<Arc<str>>,
        cursor: BoardCursor,
        query: String,
        width: u16,
        height: u16,
    },
    Agent {
        history: Option<Inspection>,
        scope: InspectionScope,
        agents: Arc<AgentSupervisor>,
        info: Box<AgentInfo>,
        preferences: Arc<crate::preferences::Current>,
        width: u16,
    },
}

impl Load {
    pub(super) fn run(self) -> Result<Loaded, String> {
        match self {
            Self::Board {
                agents,
                topic,
                cursor,
                query,
                width,
                height,
            } => {
                let page = agents.board_page(topic.as_deref(), cursor, &query)?;
                Ok(Loaded::Board(board::Content::new(
                    page,
                    pane_width(width),
                    height,
                    cursor,
                )))
            }
            Self::Agent {
                agents,
                info,
                history,
                preferences,
                width,
                scope,
            } => {
                let expanded = history.as_ref().is_some_and(Inspection::partial)
                    && matches!(scope, InspectionScope::Full);
                let (history, live) = agents.inspect(&info, history, scope)?;
                let finished = info.task.is_none();
                let width = pane_width(width);
                if history.appended().is_some() {
                    return Ok(Loaded::Append {
                        history,
                        live,
                        preferences,
                        width,
                        finished,
                    });
                }
                let mut transcript = Transcript::default();
                transcript.configure(live, &preferences.effective);
                transcript::project_entries(
                    &mut transcript,
                    history.entries(),
                    history.reviews(),
                    width,
                    finished,
                    transcript::Projection::Replay,
                );
                Ok(Loaded::Agent {
                    view: Box::new(View {
                        history: Some(history),
                        transcript,
                    }),
                    expanded,
                })
            }
        }
    }
}

fn divider_height(height: u16) -> u16 {
    u16::from(height >= 4)
}

fn pane_width(width: u16) -> u16 {
    if width < 64 { width } else { width - 26 }
}

impl AgentsPane {
    fn row(&self) -> Option<&AgentRow> {
        self.roster.get(self.selected)
    }

    fn current(&self) -> Option<&AgentInfo> {
        match self.row()? {
            AgentRow::Agent(info) => Some(info),
            AgentRow::Board { .. } => None,
        }
    }

    pub(super) fn stop(&self, agents: &AgentSupervisor) -> Result<(), String> {
        if self.stop_stale {
            return Err("selection or assignment changed".into());
        }
        if let Some(info) = self.current().filter(|info| info.can_stop()) {
            agents.stop_observed(info)?;
        }
        Ok(())
    }

    pub(super) fn on_board(&self) -> bool {
        matches!(self.row(), Some(AgentRow::Board { .. }))
    }

    pub(super) fn in_search(&self) -> bool {
        if self.on_board() {
            self.board.search.in_mode()
        } else {
            self.scrollback.search().in_mode()
        }
    }

    pub(super) fn clear_search(&mut self) -> bool {
        if self.on_board() && self.board.search.in_mode() {
            self.board.search.clear();
            true
        } else if !self.on_board() && self.scrollback.search().in_mode() {
            self.scrollback.clear_search();
            true
        } else {
            false
        }
    }

    pub(super) fn prepare(&mut self, width: u16, tick: usize, status: &mut super::status::Status) {
        if self.on_board() {
            return;
        }
        let width = pane_width(width);
        self.view.transcript.prepare_tail(width, tick);
        self.scrollback.prepare(width, &self.view.transcript);
        self.scrollback
            .prepare_search(&self.view.transcript, status);
    }

    pub(super) fn resize(&mut self, width: u16) {
        if !self.on_board() {
            self.scrollback
                .resize(pane_width(width), &self.view.transcript);
        }
    }

    pub(super) fn receive(&mut self, view: Loaded) {
        match view {
            Loaded::Board(content) => self.board.receive(content),
            Loaded::Agent { view, expanded } => {
                let prepend = if expanded {
                    view.transcript
                        .next()
                        .saturating_sub(self.view.transcript.next())
                } else {
                    0
                };
                self.scrollback.replace_history(prepend);
                self.view = *view;
            }
            Loaded::Append {
                history,
                live,
                preferences,
                width,
                finished,
            } => {
                let transcript = &mut self.view.transcript;
                transcript.configure(live, &preferences.effective);
                let delta = history
                    .appended()
                    .unwrap_or_default()
                    .iter()
                    .map(crate::history::Entry::Message);
                let evicted = transcript::project_entries(
                    transcript,
                    delta,
                    history.reviews(),
                    width,
                    finished,
                    transcript::Projection::Append {
                        protected: self.scrollback.protected(),
                    },
                );
                self.scrollback.evicted(&evicted);
                self.view.history = Some(history);
            }
        }
        self.error = None;
    }

    pub(super) fn needs_history(&self) -> bool {
        self.view.history.as_ref().is_some_and(Inspection::partial)
            && (self.scrollback.in_history() || self.scrollback.search().in_mode())
    }

    fn switch_view(&mut self, next: Option<&AgentRow>) {
        const CACHE_BYTES: usize = 16 * 1024 * 1024;
        let previous = std::mem::take(&mut self.view);
        if let Some(AgentRow::Agent(info)) = next
            && let Some(i) = self
                .cache
                .iter()
                .position(|(key, _, _)| key == &info.generation)
            && let Some((_, _, view)) = self.cache.remove(i)
        {
            self.view = view;
        }
        if let Some(history) = &previous.history
            && let Some(info) = self.current()
        {
            let charge = history.bytes().saturating_mul(2) + previous.transcript.cached_bytes();
            if charge <= CACHE_BYTES {
                self.cache
                    .push_front((info.generation.clone(), charge, previous));
                let mut total = self.cache.iter().map(|(_, bytes, _)| bytes).sum::<usize>();
                while self.cache.len() > 8 || total > CACHE_BYTES {
                    let Some((_, bytes, _)) = self.cache.pop_back() else {
                        break;
                    };
                    total -= bytes;
                }
            }
        }
    }

    pub(super) fn sync(
        &mut self,
        agents: &AgentSupervisor,
        step: isize,
        height: u16,
        busy: bool,
        viewing: bool,
    ) -> bool {
        let jump = self.jump.take();
        let old = self.row();
        let (roster, index, total) =
            agents.agent_rows(jump.as_ref().or(old), usize::from(height).max(1));
        let index = index
            .saturating_add_signed(step)
            .min(roster.len().saturating_sub(1));
        let next = roster.get(index);
        let (switched, changed, stop_changed) = match (old, next) {
            (Some(AgentRow::Agent(a)), Some(AgentRow::Agent(b))) => (
                a.generation != b.generation,
                !busy && (self.requested != b.revision || self.needs_history()),
                a.revision != b.revision
                    || a.task != b.task
                    || a.status != b.status
                    || a.jobs_running != b.jobs_running,
            ),
            (
                Some(AgentRow::Board { topic, .. }),
                Some(AgentRow::Board {
                    topic: next,
                    revision,
                    ..
                }),
            ) => (
                topic != next,
                self.board.reload
                    || (!busy && self.board.following() && *revision != self.board.requested),
                false,
            ),
            (None, None) => (false, false, false),
            _ => (true, true, true),
        };
        if switched && viewing {
            return false;
        }
        self.stop_stale |= switched || stop_changed;
        if switched {
            self.switch_view(next);
            self.board = board::Board::default();
            self.scrollback = Scrollback::default();
            self.error = None;
            self.reading = false;
        }
        self.height = height;
        self.total = total;
        self.selected = index;
        self.roster = roster;
        switched || changed
    }

    pub(super) fn load(
        &mut self,
        agents: Arc<AgentSupervisor>,
        preferences: Arc<crate::preferences::Current>,
        width: u16,
    ) -> Option<Load> {
        match self.roster.get(self.selected)? {
            AgentRow::Board {
                topic,
                revision,
                posts,
            } => {
                self.board.requested = *revision;
                self.board.requested_posts = *posts;
                self.board.reload = false;
                Some(Load::Board {
                    agents,
                    topic: topic.clone(),
                    cursor: self.board.cursor,
                    query: self.board.query.clone(),
                    height: self.height.saturating_sub(2 + divider_height(self.height)),
                    width,
                })
            }
            AgentRow::Agent(info) => {
                self.requested = info.revision;
                Some(Load::Agent {
                    scope: if self.needs_history() {
                        InspectionScope::Full
                    } else {
                        InspectionScope::Recent
                    },
                    agents,
                    preferences,
                    width,
                    info: Box::new(info.clone()),
                    history: self.view.history.take(),
                })
            }
        }
    }

    pub(super) fn jump_to(&mut self, info: AgentInfo) {
        self.jump = Some(AgentRow::Agent(info));
    }

    pub(super) fn paste(&mut self, text: &str) -> Result<(), &'static str> {
        if self.board.search.prompting() {
            self.board.search.paste(text)
        } else if self.scrollback.search().prompting() {
            self.scrollback.search_paste(text)
        } else {
            Ok(())
        }
    }

    pub(super) fn sidebar_click(&mut self, x: u16, y: u16) -> bool {
        if !self.sidebar.contains((x, y).into()) {
            return false;
        }
        let Some(Some(index)) = self.hits.get(usize::from(y - self.sidebar.y)) else {
            return false;
        };
        self.jump = self.roster.get(*index).cloned();
        self.reading = false;
        self.jump.is_some()
    }

    pub(super) fn board_mouse(&mut self, mouse: termina::event::MouseEvent) -> AgentAction {
        use termina::event::{MouseButton, MouseEventKind};
        match mouse.kind {
            MouseEventKind::ScrollUp => self.board.scroll(false, false),
            MouseEventKind::ScrollDown => self.board.scroll(true, false),
            MouseEventKind::Down(MouseButton::Left) => {
                if let Some(name) = self.board.click(mouse.column, mouse.row) {
                    return AgentAction::Jump(name);
                }
            }
            _ => return AgentAction::None,
        }
        self.board.action()
    }

    pub(super) fn key(&mut self, key: KeyEvent) -> AgentAction {
        if self.on_board() {
            if let Some(action) = self.board.key(key, self.reading) {
                return action;
            }
        } else if self.scrollback.search_key(key) {
            return AgentAction::None;
        }
        match key.code {
            KeyCode::Escape => return AgentAction::Close,
            KeyCode::Char('q') if key.modifiers.is_empty() => return AgentAction::Close,
            KeyCode::Right if self.on_board() => self.reading = true,
            KeyCode::Left
                if !self.reading
                    && (self.current().is_some_and(|a| a.member) || self.on_board()) =>
            {
                self.jump = Some(AgentRow::Board {
                    topic: None,
                    posts: 0,
                    revision: 0,
                });
                return AgentAction::Sync(0);
            }
            KeyCode::Tab | KeyCode::Enter => self.reading = !self.reading,
            KeyCode::Char('s') if key.modifiers == Modifiers::NONE => return AgentAction::Stop,
            KeyCode::PageUp => self.scrollback.scroll(false),
            KeyCode::PageDown => self.scrollback.scroll(true),
            KeyCode::End => self.scrollback.follow(),
            KeyCode::Char('j') | KeyCode::Down
                if self.reading && (key.code == KeyCode::Down || key.modifiers.is_empty()) =>
            {
                self.scrollback.scroll_line(true);
            }
            KeyCode::Char('k') | KeyCode::Up
                if self.reading && (key.code == KeyCode::Up || key.modifiers.is_empty()) =>
            {
                self.scrollback.scroll_line(false);
            }
            KeyCode::Char('j') | KeyCode::Down
                if key.code == KeyCode::Down || key.modifiers.is_empty() =>
            {
                return AgentAction::Sync(1);
            }
            KeyCode::Char('k') | KeyCode::Up
                if key.code == KeyCode::Up || key.modifiers.is_empty() =>
            {
                return AgentAction::Sync(-1);
            }
            _ => (),
        }
        AgentAction::None
    }

    fn draw_roster(&mut self, frame: &mut Frame, tree: Rect) {
        self.hits.clear();
        let t = theme();
        let mut lines = Vec::new();
        let mut previous = None;
        let mut focus = 0;
        for (index, row) in self.roster.iter().enumerate() {
            let section = match row {
                AgentRow::Board { .. } => "Topics",
                AgentRow::Agent(info) if info.member => "Members",
                AgentRow::Agent(_) => "Agents",
            };
            if previous != Some(section) {
                if previous.is_some() {
                    lines.push(Line::default());
                    self.hits.push(None);
                }
                let title = if section == "Agents" && previous.is_none() {
                    format!(" Agents ({})", self.total)
                } else {
                    format!(" {section}")
                };
                lines.push(Line::styled(title, t.style(Ink::Secondary).bold()));
                self.hits.push(None);
                previous = Some(section);
            }
            let mut line = roster_line(row);
            if index == self.selected {
                focus = lines.len();
                line = line.style(t.selection().bold());
            }
            self.hits.push(Some(index));
            lines.push(line);
        }
        let height = usize::from(tree.height);
        let offset = focus
            .saturating_sub(height / 2)
            .min(lines.len().saturating_sub(height));
        self.hits.drain(..offset);
        let lines: Vec<_> = lines.into_iter().skip(offset).take(height).collect();
        frame.render_widget(Paragraph::new(lines), tree);
        for y in tree.y..tree.bottom() {
            frame.render_widget(
                Paragraph::new("│").style(t.style(Ink::Decoration)),
                Rect::new(tree.right() - 1, y, 1, 1),
            );
        }
    }

    pub(super) fn draw(
        &mut self,
        frame: &mut Frame,
        area: Rect,
        loading: bool,
        feedback: Option<(&str, ratatui::style::Color)>,
    ) -> Rect {
        let [body, divider, footer] = Layout::vertical([
            Constraint::Fill(1),
            Constraint::Length(divider_height(area.height)),
            Constraint::Length(1),
        ])
        .areas(area);
        if !divider.is_empty() {
            frame.render_widget(
                Line::styled(
                    "─".repeat(usize::from(divider.width)),
                    theme().style(Ink::Decoration),
                ),
                divider,
            );
        }
        let [tree, right] = Layout::horizontal([
            Constraint::Fill(1),
            Constraint::Length(pane_width(area.width)),
        ])
        .areas(body);
        let [title, content] =
            Layout::vertical([Constraint::Length(1), Constraint::Fill(1)]).areas(right);
        self.stop_stale = false;
        self.sidebar = tree;
        if tree.width > 0 {
            self.draw_roster(frame, tree);
        }
        if let Some(AgentRow::Board { topic, posts, .. }) = self.roster.get(self.selected) {
            let t = theme();
            let state = if self.board.following() {
                "live"
            } else if *posts > self.board.shown_posts {
                "new posts · End live"
            } else {
                "paused"
            };
            let filter = if self.board.query.is_empty() {
                String::new()
            } else {
                format!(" · /{}", self.board.query)
            };
            let topic = topic.as_ref().map_or_else(
                || "All messages".to_owned(),
                |topic| format!("#{}", Clean::new(topic)),
            );
            let prefix = if title.width >= 42 {
                "  Message board  /  "
            } else {
                "  "
            };
            let space = usize::from(title.width).saturating_sub(width(prefix) + width(state) + 4);
            let name = clip_end(&topic, space.max(4));
            let label = format!("{prefix}{name} · {state}{filter}");
            frame.render_widget(
                Paragraph::new(Line::styled(
                    clip_end(&label, title.width.into()),
                    t.style(Ink::Accent).bold(),
                )),
                title,
            );
            if self.board.empty() || self.error.is_some() {
                let empty = if loading {
                    " Loading…"
                } else if self.board.query.is_empty() {
                    " No messages yet"
                } else {
                    " No matching posts"
                };
                frame.render_widget(
                    Paragraph::new(self.error.as_deref().unwrap_or(empty))
                        .style(t.style(Ink::Secondary)),
                    content,
                );
            } else {
                self.board.draw(frame, content, self.reading);
            }
            let footer_line = if self.board.search.prompting() {
                self.board.hint(footer.width, self.reading)
            } else if let Some((text, color)) = feedback {
                Line::styled(
                    clip_end(&format!(" {text}"), footer.width.into()),
                    ratatui::style::Style::new().fg(color),
                )
            } else {
                self.board.hint(footer.width, self.reading)
            };
            frame.render_widget(Paragraph::new(footer_line), footer);
            return content;
        }
        self.draw_agent(frame, title, content, footer, loading, feedback);
        content
    }

    fn draw_agent(
        &mut self,
        frame: &mut Frame,
        title: Rect,
        content: Rect,
        footer: Rect,
        loading: bool,
        feedback: Option<(&str, ratatui::style::Color)>,
    ) {
        let t = theme();
        let mut can_stop = false;
        if let Some(info) = self.current() {
            let mut task = info.task.map_or_else(
                || info.status.label().into(),
                |id| format!("task {id} · {}", info.status.label()),
            );
            can_stop = info.can_stop();
            if info.queued > 0 {
                let _ = write!(task, " · {} queued", info.queued);
            }
            if info.jobs_running > 0 {
                let _ = write!(task, " · jobs: {}", info.jobs_running);
            }
            let label = format!(" {} · {task} · {}", info.name, info.model);
            frame.render_widget(
                Paragraph::new(Line::styled(
                    clip_end(&Clean::new(&label), title.width.into()),
                    t.style(Ink::Accent).bold(),
                )),
                title,
            );
        }
        self.scrollback
            .prepare(content.width, &self.view.transcript);
        let lines = self
            .scrollback
            .view(usize::from(content.height), &self.view.transcript);
        if lines.is_empty() {
            let empty = if self.roster.is_empty() {
                " No open agents"
            } else if loading {
                " Loading…"
            } else if can_stop {
                " Working…"
            } else {
                " No assignments yet"
            };
            frame.render_widget(
                Paragraph::new(self.error.as_deref().unwrap_or(empty))
                    .style(t.style(Ink::Secondary)),
                content,
            );
        }
        let has_lines = !lines.is_empty();
        for (y, line) in (content.y..content.bottom()).zip(lines.iter()) {
            super::text::render_line(
                line,
                Rect {
                    y,
                    height: 1,
                    ..content
                },
                frame.buffer_mut(),
            );
        }
        let search = self.scrollback.search();
        let footer_status = feedback.or_else(|| {
            has_lines
                .then_some(self.error.as_deref())
                .flatten()
                .map(|err| (err, t.color(Ink::Error)))
        });
        let hint = search
            .prompt_line(footer.width, "Enter find")
            .or_else(|| {
                footer_status.map(|(text, color)| {
                    Line::styled(
                        clip_end(&format!(" {text}"), footer.width.into()),
                        ratatui::style::Style::new().fg(color),
                    )
                })
            })
            .or_else(|| search.nav_line(footer.width))
            .unwrap_or_else(|| {
                let mut parts = vec![
                    "Esc back",
                    if self.reading {
                        "↑↓ scroll"
                    } else {
                        "↑↓ agent"
                    },
                ];
                if can_stop {
                    parts.push("s stop");
                }
                for item in [
                    if self.reading { "Tab list" } else { "Tab read" },
                    "Ctrl+O details",
                    "Ctrl+F find",
                ] {
                    if width(&parts.join(" · ")) + item.len() + 4 <= usize::from(footer.width) {
                        parts.push(item);
                    }
                }
                Line::styled(format!(" {}", parts.join(" · ")), t.style(Ink::Secondary))
            });
        frame.render_widget(Paragraph::new(hint), footer);
    }
}

fn roster_line(row: &AgentRow) -> Line<'static> {
    let t = theme();
    let (icon, label, suffix, ink) = match row {
        AgentRow::Board { topic, posts, .. } => {
            let (icon, label) = match topic {
                Some(name) => ("  #", Clean::new(name).to_string()),
                None => ("   ", "All messages".into()),
            };
            (icon, label, posts.to_string(), Ink::Accent)
        }
        AgentRow::Agent(info) => {
            let active = info.task.is_some() || info.jobs_running > 0;
            let status = if info.queued > 0 {
                format!("{} +{}", info.status.label(), info.queued)
            } else {
                info.status.label().into()
            };
            (
                if active { " ◐ " } else { " ○ " },
                info.name.clone(),
                status,
                if active { Ink::Success } else { Ink::Secondary },
            )
        }
    };
    let room = 21usize.saturating_sub(width(&suffix));
    let label = clip_end(&label, room.saturating_sub(1));
    let gap = " ".repeat(room.saturating_sub(width(&label)));
    Line::from(vec![
        Span::styled(icon, t.style(ink)),
        Span::raw(label),
        Span::raw(gap),
        Span::styled(suffix, t.style(ink)),
    ])
}
