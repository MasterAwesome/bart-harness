use crate::tui::palette::Ink;
use crate::tui::palette::{gradient_spans, hint_spans};
use crate::tui::text::{self, Clean};
use crate::tui::theme;
use ratatui::{
    Frame,
    layout::Rect,
    style::Style,
    text::{Line, Span},
    widgets::Paragraph,
};
use termina::event::{KeyCode, KeyEvent, Modifiers};

#[derive(PartialEq, Eq)]
pub(in crate::tui) enum State {
    Ready,
    Unavailable,
}
pub(in crate::tui) struct Row {
    pub(in crate::tui) key: String,
    pub(in crate::tui) label: Clean,
    pub(in crate::tui) note: Clean,
    pub(in crate::tui) note_style: Style,
    pub(in crate::tui) detail: Clean,
    pub(in crate::tui) options: Vec<(Clean, bool)>,
    pub(in crate::tui) state: State,
}
pub(in crate::tui) fn row(key: &str, note: &str, ready: bool) -> Row {
    Row {
        key: key.into(),
        label: Clean::new(key),
        note: Clean::new(note),
        note_style: Style::new(),
        detail: Clean::default(),
        options: Vec::new(),
        state: if ready {
            State::Ready
        } else {
            State::Unavailable
        },
    }
}
pub(in crate::tui) struct Section {
    pub(in crate::tui) title: Clean,
    pub(in crate::tui) rows: Vec<Row>,
}
pub(in crate::tui) enum Hint {
    Clear,
    Back(&'static str),
    Rows(&'static str, &'static str),
    Always(&'static str, &'static str),
}
#[derive(Default)]
pub(in crate::tui) struct Menu {
    pub(in crate::tui) title: String,
    pub(in crate::tui) sections: Vec<Section>,
    pub(in crate::tui) filter: String,
    pub(in crate::tui) show_filter: bool,
    pub(in crate::tui) scope: Option<&'static str>,
    pub(in crate::tui) feedback: String,
    pub(in crate::tui) body: Option<String>,
    pub(in crate::tui) hints: &'static [Hint],
    pub(in crate::tui) selected: usize,
    pub(in crate::tui) clip_note_start: bool,
    visible: Vec<(usize, Option<usize>)>,
    label_width: usize,
}
pub(in crate::tui) enum Outcome {
    Stay,
    Back,
    Choose(String),
}
impl Menu {
    pub(in crate::tui) fn set_sections(&mut self, sections: Vec<Section>) {
        self.sections = sections;
        self.label_width = self
            .sections
            .iter()
            .flat_map(|s| &s.rows)
            .map(|r| text::width(&r.label))
            .max()
            .unwrap_or(0);
        self.refilter();
    }
    fn refilter(&mut self) {
        self.visible.clear();
        let filter = self.filter.to_lowercase();
        for (s, section) in self.sections.iter().enumerate() {
            let start = self.visible.len();
            if !section.title.is_empty() {
                self.visible.push((s, None));
            }
            for (r, row) in section.rows.iter().enumerate() {
                if filter.is_empty()
                    || format!("{} {} {} {}", row.key, row.label, row.note, row.detail)
                        .to_lowercase()
                        .contains(&filter)
                {
                    self.visible.push((s, Some(r)));
                }
            }
            if self.visible.len() == start + 1 && !section.title.is_empty() {
                self.visible.pop();
            }
        }
        self.selected = self.selected.min(self.visible.len().saturating_sub(1));
        if self
            .visible
            .get(self.selected)
            .is_some_and(|(_, r)| r.is_none())
        {
            self.step(1);
        }
    }
    pub(in crate::tui) fn selected_row(&self) -> Option<&Row> {
        let (s, r) = *self.visible.get(self.selected)?;
        Some(&self.sections[s].rows[r?])
    }
    pub(in crate::tui) fn selected_key(&self) -> Option<&str> {
        self.selected_row().map(|r| r.key.as_str())
    }
    pub(in crate::tui) fn select_key(&mut self, key: &str) {
        if let Some(index) = self
            .visible
            .iter()
            .position(|&(s, r)| r.is_some_and(|r| self.sections[s].rows[r].key == key))
        {
            self.selected = index;
        }
    }
    fn step(&mut self, delta: isize) {
        let mut next = self.selected;
        for _ in 0..delta.unsigned_abs() {
            let candidate = next.saturating_add_signed(delta.signum());
            if candidate >= self.visible.len() || candidate == next {
                break;
            }
            next = candidate;
            while self.visible[next].1.is_none() {
                let candidate = next.saturating_add_signed(delta.signum());
                if candidate >= self.visible.len() || candidate == next {
                    return;
                }
                next = candidate;
            }
            self.selected = next;
        }
    }
    pub(in crate::tui) fn reset(&mut self) {
        self.filter.clear();
        self.selected = 0;
        self.refilter();
    }
    pub(in crate::tui) fn paste(&mut self, text: &str) -> Result<(), &'static str> {
        if !crate::tui::paste::accepts(text, self.filter.len(), 256) {
            return Err("paste refused: filter requires one line within 256 bytes");
        }
        self.filter.push_str(text);
        self.selected = 0;
        self.refilter();
        Ok(())
    }
    pub(in crate::tui) fn key(&mut self, key: KeyEvent) -> Outcome {
        let control = key.modifiers.contains(Modifiers::CONTROL);
        match key.code {
            KeyCode::Up | KeyCode::Char('p') if key.code == KeyCode::Up || control => self.step(-1),
            KeyCode::Down | KeyCode::Char('n') if key.code == KeyCode::Down || control => {
                self.step(1)
            }
            KeyCode::PageUp => self.step(-8),
            KeyCode::PageDown => self.step(8),
            KeyCode::Escape if !self.filter.is_empty() => self.reset(),
            KeyCode::Escape | KeyCode::Left => return Outcome::Back,
            KeyCode::Backspace if self.filter.is_empty() => return Outcome::Back,
            KeyCode::Backspace => {
                self.filter.pop();
                self.selected = 0;
                self.refilter();
            }
            KeyCode::Enter | KeyCode::Right | KeyCode::Tab => {
                if let Some(key) = self.selected_key() {
                    return Outcome::Choose(key.into());
                }
            }
            KeyCode::Char(c)
                if !control
                    && !crate::terminal_text::unsafe_character(c)
                    && self.filter.len() + c.len_utf8() <= 256 =>
            {
                self.filter.push(c);
                self.selected = 0;
                self.refilter();
            }
            _ => {}
        }
        Outcome::Stay
    }
    fn header(&self, pad: &str, width: usize) -> Line<'static> {
        let t = theme();
        let mut title_spans = vec![Span::raw(pad.to_owned())];
        title_spans.extend(gradient_spans(
            "▚▞",
            t.color(Ink::Brand),
            t.color(Ink::BrandAlt),
            Style::new().bold(),
        ));
        title_spans.push(Span::raw(" "));
        let room = width.saturating_sub(3);
        let primary = t.style(Ink::Primary).bold();
        let separator = Span::styled(" · ", t.style(Ink::Decoration));
        if self.filter.is_empty() {
            let scope = self.scope.filter(|label| text::width(label) + 6 <= room);
            let available = room - scope.map_or(0, |label| text::width(label) + 3);
            title_spans.push(Span::styled(
                text::clip_end(&self.title, available),
                primary,
            ));
            if let Some(label) = scope {
                title_spans.push(separator.clone());
                title_spans.push(Span::styled(label, primary));
            }
            let spare = available.saturating_sub(text::width(&self.title) + 3);
            if self.show_filter
                && let Some(prompt) = ["type to filter", "filter…"]
                    .into_iter()
                    .find(|s| text::width(s) <= spare)
            {
                title_spans.push(separator);
                title_spans.push(Span::styled(prompt, t.style(Ink::Secondary)));
            }
        } else {
            let (label, style) = match self.scope {
                Some(label) => (label, primary),
                None => ("filter", t.style(Ink::Secondary)),
            };
            let prefix = text::width(label) + 2;
            let mut query_room = room;
            if prefix < room {
                query_room -= prefix;
                let available = query_room.saturating_sub(3);
                let reserve = text::width(&self.filter).min(available / 2);
                if available - reserve >= 8 {
                    let title = text::clip_end(&self.title, available - reserve);
                    query_room = available - text::width(&title);
                    title_spans.push(Span::styled(title, primary));
                    title_spans.push(separator);
                }
                title_spans.push(Span::styled(label, style));
                title_spans.push(Span::styled(": ", style));
            }
            title_spans.push(Span::styled(
                text::clip_start(&self.filter, query_room),
                t.style(Ink::Accent),
            ));
        }
        Line::from(title_spans)
    }
    pub(in crate::tui) fn draw(
        &self,
        frame: &mut Frame,
        area: Rect,
        feedback: Option<(&str, ratatui::style::Color)>,
    ) {
        let t = theme();
        let width = usize::from(area.width);
        let height = usize::from(area.height);
        if width == 0 || height == 0 {
            return;
        }
        let ruled = height >= 6;
        let pad_x = usize::from(width >= 20);
        let content_w = width.saturating_sub(pad_x * 2);
        let pad_str = " ".repeat(pad_x);

        let mut lines = vec![self.header(&pad_str, content_w)];
        if ruled {
            lines.push(Line::styled("─".repeat(width), t.style(Ink::Decoration)));
        }

        let (value, color) = feedback.map_or((self.feedback.as_str(), None), |(value, color)| {
            (value, Some(color))
        });
        let span = Span::styled(
            value.to_owned(),
            Style::new().fg(color.unwrap_or_else(|| t.color(Ink::Secondary))),
        );
        let limit = height.saturating_sub(if ruled { 4 } else { 2 }).min(3);
        let (feedback, _) = text::wrap(&[span], [content_w; 2], limit, text::Wrap::Prose);
        let feedback_y = area.y.saturating_add(lines.len() as u16);
        let feedback_rows = if value.is_empty() {
            limit.min(1)
        } else {
            feedback.len()
        };
        for _ in 0..feedback_rows {
            lines.push(Line::default());
        }
        let footer_rows = 1 + usize::from(ruled);
        if let Some(body) = &self.body {
            for line in body.lines() {
                let remaining = height.saturating_sub(lines.len() + footer_rows);
                let (wrapped, _) = text::wrap(
                    &[Span::styled(line.to_owned(), t.style(Ink::Primary))],
                    [content_w; 2],
                    remaining,
                    text::Wrap::Prose,
                );
                lines.extend(wrapped.into_iter().map(|row| {
                    let mut spans = vec![Span::raw(pad_str.clone())];
                    spans.extend(row.line.spans);
                    Line::from(spans)
                }));
            }
        }
        let room = height.saturating_sub(lines.len() + footer_rows);
        let mut first = self.selected;
        let mut used = 0;
        for (i, (s, r)) in self
            .visible
            .iter()
            .enumerate()
            .take(self.selected + 1)
            .rev()
        {
            let rows =
                1 + usize::from(r.is_some_and(|r| !self.sections[*s].rows[r].detail.is_empty()));
            if used + rows > room {
                break;
            }
            used += rows;
            first = i;
        }
        let label_width = self
            .label_width
            .min(content_w.saturating_sub(10).min(content_w / 2));
        let indent = if self.sections.iter().any(|s| !s.title.is_empty()) {
            "  "
        } else {
            ""
        };
        for (i, (s, r)) in self.visible.iter().enumerate().skip(first) {
            if lines.len() >= height.saturating_sub(footer_rows) {
                break;
            }
            let section = &self.sections[*s];
            let Some(r) = r else {
                lines.push(Line::from(vec![
                    Span::raw(pad_str.clone()),
                    Span::styled("▸ ", t.style(Ink::BrandAlt).bold()),
                    Span::styled(
                        text::clip_end(&section.title, content_w.saturating_sub(2)),
                        t.style(Ink::Brand).bold(),
                    ),
                ]));
                continue;
            };
            let row = &section.rows[*r];
            let selected = i == self.selected;
            let row_bg = if selected {
                t.selection()
            } else {
                Style::new()
            };
            let label_width = if row.options.is_empty() && row.note.is_empty() {
                content_w.saturating_sub(6)
            } else {
                label_width
            };
            let label = text::clip_end(&row.label, label_width);
            let pad = " ".repeat(label_width.saturating_sub(text::width(&label)));
            let prefix_len = text::width(indent) + 2 + text::width(&label) + pad.len() + 2;
            let room = content_w.saturating_sub(prefix_len);

            let label_style = if row.state == State::Unavailable {
                row_bg.fg(t.color(Ink::Secondary))
            } else if selected {
                row_bg.fg(t.color(Ink::Primary)).bold()
            } else {
                row_bg.fg(t.color(Ink::Primary))
            };
            let mut spans = vec![
                Span::styled(pad_str.clone(), row_bg),
                Span::styled(indent.to_owned(), row_bg),
                Span::styled(
                    if selected { "❯ " } else { "  " },
                    if selected {
                        row_bg.fg(t.color(Ink::Brand)).bold()
                    } else {
                        row_bg
                    },
                ),
                Span::styled(format!("{label}{pad}  "), label_style),
            ];

            if row.options.is_empty() {
                let value = if self.clip_note_start {
                    text::clip_start(&row.note, room)
                } else {
                    text::clip_end(&row.note, room)
                };
                let note_style = if row.note_style == Style::new() {
                    row_bg.fg(t.color(Ink::Secondary))
                } else {
                    row_bg.patch(row.note_style)
                };
                spans.push(Span::styled(value, note_style));
            } else {
                let choices_width = row
                    .options
                    .iter()
                    .map(|(v, active)| text::width(v) + 2 * usize::from(*active))
                    .sum::<usize>()
                    + 2 * (row.options.len() - 1);
                if choices_width > room {
                    if let Some((v, _)) = row.options.iter().find(|(_, active)| *active) {
                        let clipped = text::clip_end(v, room.saturating_sub(2));
                        spans.push(Span::styled(
                            format!("[{clipped}]"),
                            row_bg.fg(t.color(Ink::Accent)).bold(),
                        ));
                    }
                } else {
                    for (idx, (v, active)) in row.options.iter().enumerate() {
                        if idx > 0 {
                            spans.push(Span::styled("  ", row_bg));
                        }
                        if *active {
                            spans.push(Span::styled(
                                format!("[{v}]"),
                                row_bg.fg(t.color(Ink::Accent)).bold(),
                            ));
                        } else {
                            spans.push(Span::styled(
                                v.to_string(),
                                row_bg.fg(t.color(Ink::Secondary)),
                            ));
                        }
                    }
                    if !row.note.is_empty() && text::width(&row.note) + 2 <= room - choices_width {
                        spans.push(Span::styled(
                            format!("  {}", row.note),
                            row_bg.fg(t.color(Ink::Secondary)),
                        ));
                    }
                }
            }
            let row_w: usize = spans.iter().map(Span::width).sum();
            let fill = width.saturating_sub(row_w);
            if fill > 0 && selected {
                spans.push(Span::styled(" ".repeat(fill), row_bg));
            }
            let mut line = Line::from(spans).style(row_bg);
            if let Some(spans) = crate::tui::links::annotated(&line.spans) {
                line.spans = spans;
            }
            lines.push(if row.state == State::Unavailable {
                line.style(t.style(Ink::Secondary))
            } else {
                line
            });
            if !row.detail.is_empty() && lines.len() < height.saturating_sub(footer_rows) {
                let detail = format!("{pad_str}{indent}    └─ {}", row.detail);
                lines.push(Line::from(Span::styled(
                    text::clip_end(&detail, width),
                    t.style(Ink::Secondary),
                )));
            }
        }
        if self.visible.is_empty()
            && room > 0
            && (self.feedback.is_empty() || (!self.filter.is_empty() && !self.sections.is_empty()))
        {
            lines.push(Line::from(Span::styled(
                if self.filter.is_empty() {
                    format!("{pad_str}  No items")
                } else {
                    format!("{pad_str}  No matches")
                },
                t.style(Ink::Secondary).italic(),
            )));
        }
        while lines.len() < height.saturating_sub(footer_rows) {
            lines.push(Line::default());
        }
        if ruled {
            lines.push(Line::styled("─".repeat(width), t.style(Ink::Decoration)));
        }
        let selected = self.selected_row().is_some();
        if height > 1 {
            let filtered = !self.filter.is_empty();
            let hints = self.hints.iter().filter_map(|hint| match *hint {
                Hint::Clear => filtered.then_some(("Esc", "clear")),
                Hint::Back(action) => Some(("Esc", if filtered { "clear" } else { action })),
                Hint::Rows(key, action) => selected.then_some((key, action)),
                Hint::Always(key, action) => Some((key, action)),
            });
            let mut spans = vec![Span::raw(pad_str)];
            spans.extend(hint_spans(hints, content_w, false));
            lines.push(Line::from(spans));
        }
        frame.render_widget(Paragraph::new(lines), area);
        frame.render_widget(
            Paragraph::new(feedback.into_iter().map(|row| row.line).collect::<Vec<_>>()),
            Rect::new(
                area.x.saturating_add(pad_x as u16),
                feedback_y,
                content_w as u16,
                feedback_rows as u16,
            ),
        );
    }
}
