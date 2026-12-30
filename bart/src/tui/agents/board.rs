use super::{AgentAction, BoardCursor, BoardPage};
use crate::agent::supervisor::{BoardTask, BoardTaskState};
use crate::tui::{
    markdown,
    palette::Ink,
    search::Search,
    text::{self, Clean},
    theme,
};
use ratatui::{
    Frame,
    layout::Rect,
    text::{Line, Span},
    widgets::Paragraph,
};
use std::collections::VecDeque;
use termina::event::{KeyCode, KeyEvent, Modifiers};

#[derive(Default)]
pub(super) struct Board {
    pub(super) cursor: BoardCursor,
    pub(super) query: String,
    pub(super) requested: u64,
    pub(super) requested_posts: usize,
    pub(super) shown_posts: usize,
    pub(super) reload: bool,
    pub(super) search: Search,
    content: Content,
    selected: usize,
    target: usize,
    top: usize,
    area: Rect,
    paused: bool,
}

struct Row {
    post: usize,
    line: Line<'static>,
    header: bool,
}

#[derive(Default)]
pub(in crate::tui) struct Content {
    page: BoardPage,
    width: u16,
    rows: VecDeque<Row>,
}

impl Content {
    pub(super) fn new(page: BoardPage, width: u16, height: u16, cursor: BoardCursor) -> Self {
        let mut content = Self {
            page,
            width,
            rows: VecDeque::new(),
        };
        content.fill(
            matches!(cursor, BoardCursor::After(_)),
            usize::from(height).max(1),
        );
        content
    }

    fn fill(&mut self, down: bool, minimum: usize) -> usize {
        let before = self.rows.len();
        while self.rows.len() < minimum {
            let post = if down {
                self.rows.back().map_or(0, |row| row.post + 1)
            } else {
                let end = self
                    .rows
                    .front()
                    .map_or(self.page.posts.len(), |row| row.post);
                let Some(post) = end.checked_sub(1) else {
                    break;
                };
                post
            };
            if post >= self.page.posts.len() {
                break;
            }
            let rows = self.wrap(post);
            if down {
                self.rows.extend(rows);
            } else {
                for row in rows.into_iter().rev() {
                    self.rows.push_front(row);
                }
            }
        }
        self.rows.len() - before
    }

    fn wrap(&self, post: usize) -> Vec<Row> {
        let item = &self.page.posts[post];
        let width = self.width.saturating_sub(2).max(1);
        let t = theme();
        let mut header = vec![Span::styled(
            Clean::new(&item.sender),
            t.style(Ink::Accent).bold(),
        )];
        if !item.to.is_empty() {
            header.push(Span::styled(" →", t.style(Ink::Secondary)));
            for name in item
                .to
                .iter()
                .take(shown_recipients(self.width, item.to.len()))
            {
                header.push(Span::styled(
                    format!(" {}", Clean::new(name)),
                    t.style(Ink::BrandAlt),
                ));
            }
        }
        if let Some(topic) = &item.topic {
            header.push(Span::styled(
                format!(" #{}", Clean::new(topic)),
                t.style(Ink::Success),
            ));
        }
        if item.pinned {
            header.push(Span::styled(" pinned", t.style(Ink::BrandAlt)));
        }
        if let Some(parent) = item.reply_to {
            header.push(Span::styled(
                format!(" ↳ {parent}"),
                t.style(Ink::Secondary),
            ));
        }
        let (state, ink) = status(&item.tasks);
        let number = format!("  · {}", item.id);
        let used: usize = header.iter().map(|s| text::width(&s.content)).sum();
        let gap = usize::from(width)
            .saturating_sub(used + text::width(&state) + number.len() + 1)
            .max(2);
        header.push(Span::raw(" ".repeat(gap)));
        header.push(Span::styled(state, t.style(ink)));
        header.push(Span::styled(number, t.style(Ink::Secondary)));
        let mut rows = vec![Row {
            post,
            header: true,
            line: Line::from(header),
        }];
        let lines = markdown::render_detail(&Clean::new(&item.text), width);
        rows.extend(lines.into_iter().map(|line| Row {
            post,
            line: line.into_line(),
            header: false,
        }));
        if post + 1 < self.page.posts.len() {
            rows.push(Row {
                post,
                header: false,
                line: Line::default(),
            });
        }
        rows
    }
}

impl Board {
    pub(super) fn following(&self) -> bool {
        !self.paused && self.cursor == BoardCursor::Latest
    }

    pub(super) fn receive(&mut self, content: Content) {
        if self.paused && self.cursor == BoardCursor::Latest {
            return;
        }
        self.shown_posts = self.requested_posts;
        self.content = content;
        self.target = 0;
        let height = usize::from(self.area.height).max(1);
        if matches!(self.cursor, BoardCursor::After(_)) {
            self.selected = 0;
            self.top = 0;
        } else {
            self.selected = self.content.rows.len().saturating_sub(1);
            self.top = self.content.rows.len().saturating_sub(height);
        }
    }

    fn layout(&mut self, area: Rect) {
        let height = usize::from(area.height).max(1);
        if area.width != self.content.width {
            self.content.width = area.width;
            let post = self.content.rows.get(self.selected).map(|r| r.post);
            self.content.rows.clear();
            self.target = 0;
            self.top = 0;
            if !self.following()
                && let Some(post) = post
            {
                self.content.rows = self.content.wrap(post).into();
                self.selected = 0;
            }
        }
        self.area = area;
        if self.following() {
            self.content.fill(false, height);
            self.selected = self.content.rows.len().saturating_sub(1);
        } else {
            self.content.fill(true, height);
            let added = self.content.fill(false, height);
            self.selected = self
                .selected
                .saturating_add(added)
                .min(self.content.rows.len().saturating_sub(1));
            self.top = self.top.saturating_add(added);
        }
        self.top = self
            .top
            .min(self.selected)
            .max((self.selected + 1).saturating_sub(height))
            .min(self.content.rows.len().saturating_sub(height));
    }

    fn navigate(&mut self, cursor: BoardCursor) {
        self.content = Content::default();
        self.cursor = cursor;
        self.paused = cursor != BoardCursor::Latest;
        self.reload = true;
    }

    pub(super) fn scroll(&mut self, down: bool, page: bool) {
        if self.content.rows.is_empty() {
            return;
        }
        let amount = if page {
            usize::from(self.area.height.saturating_sub(1)).max(1)
        } else {
            1
        };
        if down {
            self.content
                .fill(true, self.top + usize::from(self.area.height) + amount);
        } else if self.top < amount {
            let missing = amount - self.top;
            let added = self.content.fill(false, self.content.rows.len() + missing);
            self.selected = self.selected.saturating_add(added);
            self.top = self.top.saturating_add(added);
        }
        let last = self.content.rows.len().saturating_sub(1);
        self.target = 0;
        self.top = if down {
            self.top.saturating_add(amount)
        } else {
            self.top.saturating_sub(amount)
        };
        if down && self.selected >= last {
            if self.content.page.newer
                && let Some(post) = self.content.page.posts.last()
            {
                self.navigate(BoardCursor::After(post.id));
            } else if !self.following() {
                self.navigate(BoardCursor::Latest);
            }
        } else if !down && self.selected == 0 {
            if self.content.page.older
                && let Some(post) = self.content.page.posts.first()
            {
                self.navigate(BoardCursor::Before(post.id));
            }
        } else {
            self.selected = if down {
                self.selected.saturating_add(amount).min(last)
            } else {
                self.selected.saturating_sub(amount)
            };
            self.paused = true;
        }
    }

    fn participant(&self) -> Option<&str> {
        let row = self.content.rows.get(self.selected)?;
        let item = self.content.page.posts.get(row.post)?;
        Some(
            self.target
                .checked_sub(1)
                .and_then(|i| item.to.get(i))
                .unwrap_or(&item.sender),
        )
    }

    pub(super) fn action(&self) -> AgentAction {
        if self.reload {
            AgentAction::Sync(0)
        } else {
            AgentAction::None
        }
    }

    pub(super) fn key(&mut self, key: KeyEvent, reading: bool) -> Option<AgentAction> {
        if self.search.prompting() {
            if key.code == KeyCode::Enter {
                self.query = self.search.query().trim().to_string();
                self.search.clear();
                self.navigate(BoardCursor::Latest);
            } else {
                self.search.prompt_key(key);
            }
            return Some(self.action());
        }
        match key.code {
            KeyCode::Char('/') if key.modifiers.is_empty() => self.search.open(),
            KeyCode::Char('f') if key.modifiers.contains(Modifiers::CONTROL) => self.search.open(),
            KeyCode::Escape if !self.query.is_empty() => {
                self.query.clear();
                self.navigate(BoardCursor::Latest);
            }
            KeyCode::End => self.navigate(BoardCursor::Latest),
            KeyCode::PageUp | KeyCode::PageDown => self.scroll(key.code == KeyCode::PageDown, true),
            KeyCode::Up | KeyCode::Char('k')
                if reading && (key.code == KeyCode::Up || key.modifiers.is_empty()) =>
            {
                self.scroll(false, false);
            }
            KeyCode::Down | KeyCode::Char('j')
                if reading && (key.code == KeyCode::Down || key.modifiers.is_empty()) =>
            {
                self.scroll(true, false);
            }
            KeyCode::Enter if reading => {
                return Some(
                    self.participant()
                        .map_or(AgentAction::None, |name| AgentAction::Jump(name.into())),
                );
            }
            KeyCode::Left | KeyCode::Right if reading => {
                let Some(row) = self.content.rows.get(self.selected) else {
                    return Some(AgentAction::None);
                };
                let item = self.content.page.posts.get(row.post)?;
                let count = shown_recipients(self.content.width, item.to.len()) + 1;
                self.target = (self.target
                    + if key.code == KeyCode::Left {
                        count - 1
                    } else {
                        1
                    })
                    % count;
                self.paused = true;
            }
            _ => return None,
        }
        Some(self.action())
    }

    pub(super) fn click(&self, x: u16, y: u16) -> Option<String> {
        if !self.area.contains((x, y).into()) {
            return None;
        }
        let row = self
            .content
            .rows
            .get(self.top + usize::from(y - self.area.y))?;
        if !row.header {
            return None;
        }
        let item = self.content.page.posts.get(row.post)?;
        if x - self.area.x < 2 {
            return None;
        }
        let mut offset = 2;
        for (i, span) in row.line.spans.iter().enumerate() {
            offset += text::width(&span.content);
            if usize::from(x - self.area.x) < offset {
                return if i == 0 {
                    Some(item.sender.clone())
                } else {
                    i.checked_sub(2).and_then(|n| item.to.get(n)).cloned()
                };
            }
        }
        None
    }

    pub(super) fn draw(&mut self, frame: &mut Frame, area: Rect, reading: bool) {
        self.layout(area);
        let t = theme();
        let selected = self.content.rows.get(self.selected).map(|r| r.post);
        for (index, row) in self
            .content
            .rows
            .iter()
            .enumerate()
            .skip(self.top)
            .take(usize::from(area.height))
        {
            let y = area.y + u16::try_from(index - self.top).unwrap_or_default();
            let mut line = &row.line;
            let mut marked;
            if reading && Some(row.post) == selected {
                frame.render_widget(
                    Paragraph::new(if index == self.selected { "▸" } else { "▏" })
                        .style(t.style(Ink::Accent)),
                    Rect::new(area.x, y, 1, 1),
                );
                if row.header {
                    marked = row.line.clone();
                    let slot = if self.target == 0 { 0 } else { self.target + 1 };
                    if let Some(span) = marked.spans.get_mut(slot) {
                        span.style = t.selection().bold();
                    }
                    line = &marked;
                }
            }
            text::render_line(
                line,
                Rect::new(area.x.saturating_add(2), y, area.width.saturating_sub(2), 1),
                frame.buffer_mut(),
            );
        }
    }

    pub(super) fn empty(&self) -> bool {
        self.content.page.posts.is_empty()
    }

    pub(super) fn hint(&self, width: u16, reading: bool) -> Line<'static> {
        let t = theme();
        if self.search.prompting() {
            let label = if self.search.query().is_empty() {
                "text, from:name, to:name, #topic"
            } else {
                self.search.query()
            };
            return Line::from(vec![
                Span::styled(" Filter: ", t.style(Ink::Accent)),
                Span::raw(text::clip_start(
                    label,
                    usize::from(width.saturating_sub(10)),
                )),
                Span::styled(" ", t.selection()),
            ]);
        }
        if width < 64 {
            let hint = if reading {
                " Tab list · ←→ person · Enter open · End live"
            } else {
                " ↑↓ list · Tab read · / filter · End live"
            };
            return Line::styled(hint, t.style(Ink::Secondary));
        }
        if reading {
            let person = self.participant().map_or_else(String::new, |name| {
                format!(
                    " {}",
                    text::clip_end(&Clean::new(name), usize::from(width / 4))
                )
            });
            Line::styled(
                format!("{person} · ←→ person · Enter open · ↑↓ scroll · Tab list · End live"),
                t.style(Ink::Secondary),
            )
        } else {
            Line::styled(
                " ↑↓ select · Tab read · / filter · PgUp/PgDn scroll · End live · Esc back",
                t.style(Ink::Secondary),
            )
        }
    }
}

fn shown_recipients(width: u16, total: usize) -> usize {
    total.min(usize::from(width.saturating_sub(2)).max(1))
}

fn status(tasks: &[BoardTask]) -> (String, Ink) {
    use BoardTaskState::{Completed, Failed, Queued, Running, Stopped};
    let Some(state) = tasks
        .iter()
        .map(|task| task.state)
        .min_by_key(|state| match state {
            Failed => 0,
            Running => 1,
            Queued => 2,
            Stopped => 3,
            Completed => 4,
        })
    else {
        return (String::new(), Ink::Secondary);
    };
    let (icon, ink) = match state {
        Completed => ("✓", Ink::Success),
        Running => ("◐", Ink::Accent),
        Queued => ("○", Ink::BrandAlt),
        Failed | Stopped => ("×", Ink::Error),
    };
    let urgent = if tasks.first().is_some_and(|task| task.urgent) {
        "urgent · "
    } else {
        ""
    };
    (format!("{urgent}{icon} {}", state.label()), ink)
}
