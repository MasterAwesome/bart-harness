use crate::tui::paste::{self, Reference};
use crate::tui::selection::{self, Point, Row};
use crate::tui::text::{self, Clean};
use ratatui::{
    layout::Rect,
    text::{Line, Span},
};
use unicode_segmentation::{GraphemeCursor, UnicodeSegmentation as _};

#[derive(Clone, Default)]
pub(super) struct Draft {
    text: String,
    pastes: Vec<Fold>,
}

#[derive(Default)]
pub(super) struct Composer {
    draft: Draft,
    cursor: usize,
    width: usize,
    layout: DraftLayout,
    selection: Option<(Point, Point, bool)>,
    dragging: bool,
    area: Rect,
    first: usize,
}

#[derive(Default)]
struct DraftLayout {
    unchanged: Option<(usize, usize)>,
    bytes: usize,
    indent: usize,
    links: bool,
    width: usize,
    rows: Vec<Row>,
}

#[derive(Clone)]
struct Fold {
    start: usize,
    end: usize,
    reference: Reference,
    content: std::sync::Arc<str>,
    saved: bool,
}

const TOO_LARGE: &str = "paste or draft exceeds 1 MiB; paste refused";

impl Draft {
    pub(super) fn ready(&self) -> Option<String> {
        self.pastes
            .iter()
            .all(|paste| paste.saved)
            .then(|| self.render())
    }

    pub(super) fn save(&mut self, artifacts: &crate::tool::Artifacts) -> std::io::Result<String> {
        for paste in self.pastes.iter_mut().filter(|paste| !paste.saved) {
            let id = paste.reference.id;
            if let Err(error) = artifacts.save_paste(id as u64, &paste.content)
                && !std::fs::read(paste.reference.file(artifacts.dir()))
                    .is_ok_and(|bytes| bytes == paste.content.as_bytes())
            {
                return Err(error);
            }
            paste.saved = true;
        }
        Ok(self.render())
    }

    fn render(&self) -> String {
        let mut text = String::with_capacity(self.text.len());
        let mut end = 0;
        for paste in &self.pastes {
            text.push_str(&self.text[end..paste.start]);
            text.push_str(&paste.reference.text());
            if paste.end < self.text.len() {
                text.push('\n');
            }
            end = paste.end;
        }
        text.push_str(&self.text[end..]);
        text
    }

    pub(super) fn paste_previews(&self) -> paste::Previews {
        self.pastes
            .iter()
            .map(|paste| {
                let id = paste.reference.id;
                (id, paste::preview(id, &paste.content))
            })
            .collect()
    }
}

impl Composer {
    pub(super) fn draft(&self) -> &Draft {
        &self.draft
    }

    pub(super) fn prepared(&mut self, draft: Draft) -> bool {
        if draft.text != self.draft.text
            || draft.pastes.len() != self.draft.pastes.len()
            || draft
                .pastes
                .iter()
                .zip(&self.draft.pastes)
                .any(|(saved, current)| {
                    saved.start != current.start
                        || !std::sync::Arc::ptr_eq(&saved.content, &current.content)
                })
        {
            return false;
        }
        self.draft = draft;
        true
    }

    pub(super) fn append(&mut self, mut other: Self) {
        let offset = self.draft.text.len();
        for paste in &mut other.draft.pastes {
            paste.start += offset;
            paste.end += offset;
        }
        self.changed(offset..offset);
        self.draft.text.push_str(&other.draft.text);
        self.draft.pastes.extend(other.draft.pastes);
        self.end();
    }

    pub(super) fn content_bytes(&self) -> usize {
        self.draft.text.len()
            - self
                .draft
                .pastes
                .iter()
                .map(|paste| paste.end - paste.start)
                .sum::<usize>()
            + self.pasted_bytes()
    }

    pub(super) fn pasted_bytes(&self) -> usize {
        self.draft
            .pastes
            .iter()
            .map(|paste| paste.content.len())
            .sum()
    }

    pub(super) fn number_pastes(&mut self, first: usize) -> Result<usize, &'static str> {
        let next = first
            .checked_add(self.draft.pastes.len())
            .ok_or("paste numbering exhausted")?;
        if self.draft.pastes.is_empty() {
            return Ok(next);
        }
        self.changed(0..self.draft.text.len());
        let mut text = String::with_capacity(self.draft.text.len());
        let mut from = 0;
        let cursor = self.cursor;
        for (id, paste) in (first..next).zip(&mut self.draft.pastes) {
            text.push_str(&self.draft.text[from..paste.start]);
            from = paste.end;
            paste.reference.id = id;
            paste.start = text.len();
            text.push_str(&paste::composer_token(id, &paste.content));
            paste.end = text.len();
            if cursor >= from {
                self.cursor = paste.end + (cursor - from);
            }
        }
        text.push_str(&self.draft.text[from..]);
        self.draft.text = text;
        Ok(next)
    }

    pub(super) fn paste(
        &mut self,
        text: &str,
        id: usize,
        room: usize,
    ) -> Result<bool, &'static str> {
        if !paste::folds(text) {
            self.insert_with_room(text, room)?;
            return Ok(false);
        }
        if self.is_empty()
            && let Some(("/swarm", prompt)) = text.split_once(char::is_whitespace)
            && !prompt.trim().is_empty()
        {
            let mut command = Self::default();
            command.insert_with_room("/swarm ", room)?;
            let folded = command.paste(prompt, id, room - command.content_bytes())?;
            self.append(command);
            return Ok(folded);
        }
        if id == usize::MAX {
            return Err("paste numbering exhausted; paste refused");
        }
        let reference = Reference {
            id,
            chars: text.chars().count(),
        };
        self.fold(text, reference, false, room)?;
        Ok(true)
    }

    fn fold(
        &mut self,
        text: &str,
        reference: Reference,
        saved: bool,
        room: usize,
    ) -> Result<(), &'static str> {
        if self.content_bytes().saturating_add(text.len()) > super::MAX_DRAFT_BYTES {
            return Err(TOO_LARGE);
        }
        let token = paste::composer_token(reference.id, text);
        if token.len() + text.len() > room {
            return Err(crate::agent::INPUT_FULL);
        }
        let start = self.cursor;
        let end = start + token.len();
        self.insert_text(&token);
        let index = self
            .draft
            .pastes
            .partition_point(|paste| paste.start < start);
        self.draft.pastes.insert(
            index,
            Fold {
                start,
                end,
                reference,
                content: text.into(),
                saved,
            },
        );
        self.cursor = end;
        Ok(())
    }

    pub(super) fn restore(text: &str, artifacts: &crate::tool::Artifacts) -> std::io::Result<Self> {
        let mut composer = Self::default();
        let mut end = 0;
        for (range, reference) in super::paste::references(text) {
            let path = reference.file(artifacts.dir());
            let load = || {
                String::from_utf8(crate::persist::read_to(
                    &crate::persist::open(&path)?,
                    super::MAX_DRAFT_BYTES as u64,
                )?)
                .map_err(std::io::Error::other)
            };
            let bytes = load().map_err(|error: std::io::Error| {
                std::io::Error::other(format!("cannot read saved paste {}: {error}", reference.id))
            })?;
            if !composer.insert(&text[end..range.start]) {
                return Err(std::io::Error::other("restored draft exceeds 1 MiB"));
            }
            if !paste::folds(&bytes) {
                return Err(std::io::Error::other(
                    "saved paste could not be restored as a fold",
                ));
            }
            composer
                .fold(&bytes, reference, true, usize::MAX)
                .map_err(std::io::Error::other)?;
            end = range.end;
        }
        if !composer.insert(&text[end..]) {
            return Err(std::io::Error::other("restored draft exceeds 1 MiB"));
        }
        Ok(composer)
    }

    pub(super) fn text(&self) -> &str {
        &self.draft.text
    }

    pub(super) fn has_meaningful_input(&self) -> bool {
        let mut end = 0;
        for paste in &self.draft.pastes {
            if !self.draft.text[end..paste.start].trim().is_empty()
                || !paste.content.trim().is_empty()
            {
                return true;
            }
            end = paste.end;
        }
        !self.draft.text[end..].trim().is_empty()
    }

    pub(super) fn is_empty(&self) -> bool {
        self.draft.text.is_empty()
    }

    fn changed(&mut self, range: std::ops::Range<usize>) {
        let before = range.start;
        let after = self.draft.text.len() - range.end;
        self.layout.unchanged = Some(
            self.layout
                .unchanged
                .map_or((before, after), |(prefix, suffix)| {
                    (prefix.min(before), suffix.min(after))
                }),
        );
        self.clear_selection();
    }

    pub(super) fn insert(&mut self, text: &str) -> bool {
        self.insert_with_room(text, usize::MAX).is_ok()
    }

    fn insert_with_room(&mut self, text: &str, room: usize) -> Result<(), &'static str> {
        let mut clean;
        let text = if crate::terminal_text::plain_lines(text) {
            text
        } else {
            let before = &self.draft.text[..self.cursor];
            let line = before.rsplit_once('\n').map_or(before, |(_, tail)| tail);
            clean = Clean::new(line);
            let start = clean.len();
            clean.append(text, &mut crate::terminal_text::Display::default());
            &clean[start..]
        };
        if self.content_bytes().saturating_add(text.len()) > super::MAX_DRAFT_BYTES {
            return Err(TOO_LARGE);
        }
        if text.len() > room {
            return Err(crate::agent::INPUT_FULL);
        }
        self.insert_text(text);
        Ok(())
    }

    fn insert_text(&mut self, text: &str) {
        let at = self.cursor;
        for paste in &mut self.draft.pastes {
            if paste.start >= at {
                paste.start += text.len();
                paste.end += text.len();
            }
        }
        self.changed(at..at);
        self.draft.text.insert_str(at, text);
        self.cursor = self.boundary(at + text.len(), true);
    }

    fn boundary(&self, at: usize, forward: bool) -> usize {
        if at == 0 || at == self.draft.text.len() {
            return at;
        }
        let index = self.draft.pastes.partition_point(|paste| paste.end <= at);
        let next = self.draft.pastes.get(index);
        if let Some(paste) = next
            && at > paste.start
        {
            return if forward { paste.end } else { paste.start };
        }
        let start = self.draft.pastes[..index]
            .last()
            .map_or(0, |paste| paste.end);
        let end = next.map_or(self.draft.text.len(), |paste| paste.start);
        let text = &self.draft.text[start..end];
        let mut cursor = GraphemeCursor::new(at - start, text.len(), true);
        if matches!(cursor.is_boundary(text, 0), Ok(true)) {
            at
        } else if forward {
            start
                + cursor
                    .next_boundary(text, 0)
                    .ok()
                    .flatten()
                    .unwrap_or(text.len())
        } else {
            start + cursor.prev_boundary(text, 0).ok().flatten().unwrap_or(0)
        }
    }

    fn previous(&self) -> usize {
        self.boundary(
            self.draft
                .text
                .floor_char_boundary(self.cursor.saturating_sub(1)),
            false,
        )
    }

    fn next(&self) -> usize {
        self.boundary(self.draft.text.ceil_char_boundary(self.cursor + 1), true)
    }

    pub(super) fn mention(&self) -> Option<&str> {
        let before = self.draft.text[..self.cursor].rsplit(' ').next()?;
        if !before.contains('@') {
            return None;
        }
        let word = &before[before
            .char_indices()
            .rfind(|(_, c)| c.is_whitespace())
            .map_or(0, |(at, c)| at + c.len_utf8())..];
        word.strip_prefix('@')
    }

    pub(super) fn complete_mention(&mut self, path: &str) -> bool {
        let Some(query) = self.mention() else {
            return true;
        };
        let replaced = query.len() + 1;
        if (self.content_bytes() - replaced).saturating_add(path.len() + 1) > super::MAX_DRAFT_BYTES
        {
            return false;
        }
        let start = self.cursor - replaced;
        self.remove(start, self.cursor);
        self.insert(&format!("{path} "))
    }

    pub(super) fn backspace(&mut self) {
        self.remove(self.previous(), self.cursor);
    }

    pub(super) fn delete(&mut self) {
        self.remove(self.cursor, self.next());
    }

    pub(super) fn delete_to_space(&mut self) {
        let start = self.draft.text[..self.cursor]
            .trim_end()
            .trim_end_matches(|c: char| !c.is_whitespace())
            .len();
        self.remove(start, self.cursor);
    }

    pub(super) fn delete_word_left(&mut self) {
        let start = self.word_left_of(self.cursor);
        self.remove(start, self.cursor);
    }

    pub(super) fn delete_word_right(&mut self) {
        let end = self.word_right_of(self.cursor);
        self.remove(self.cursor, end);
    }

    pub(super) fn delete_to_end(&mut self) {
        self.remove(self.cursor, self.draft.text.len());
    }

    pub(super) fn delete_to_start(&mut self) {
        self.remove(0, self.cursor);
    }

    pub(super) fn word_left(&mut self) {
        self.cursor = self.boundary(self.word_left_of(self.cursor), false);
    }

    pub(super) fn word_right(&mut self) {
        self.cursor = self.boundary(self.word_right_of(self.cursor), true);
    }

    fn word_left_of(&self, at: usize) -> usize {
        self.draft.text[..at]
            .trim_end_matches(|c: char| !c.is_alphanumeric())
            .trim_end_matches(char::is_alphanumeric)
            .len()
    }

    fn word_right_of(&self, at: usize) -> usize {
        let rest = self.draft.text[at..]
            .trim_start_matches(|c: char| !c.is_alphanumeric())
            .trim_start_matches(char::is_alphanumeric);
        self.draft.text.len() - rest.len()
    }

    fn remove(&mut self, start: usize, end: usize) {
        let from = self.boundary(start, false);
        let to = self.boundary(end, true);
        self.draft.pastes.retain_mut(|paste| {
            if paste.start < to && paste.end > from {
                return false;
            }
            if paste.start >= to {
                paste.start -= to - from;
                paste.end -= to - from;
            }
            true
        });
        self.changed(from..to);
        self.draft.text.replace_range(from..to, "");
        self.cursor = self.boundary(from, true);
    }

    pub(super) fn left(&mut self) {
        self.cursor = self.previous();
    }

    pub(super) fn right(&mut self) {
        self.cursor = self.next();
    }

    pub(super) fn home(&mut self) {
        self.cursor = 0;
    }

    pub(super) fn end(&mut self) {
        self.cursor = self.draft.text.len();
    }

    pub(super) fn line_up(&mut self) {
        self.vertical(-1);
    }

    pub(super) fn line_down(&mut self) {
        self.vertical(1);
    }

    fn visual_width(&self) -> usize {
        if self.width == 0 {
            usize::MAX
        } else {
            self.width
        }
    }

    fn visual_position(&mut self) -> (usize, usize) {
        self.cache_rows();
        self.layout.position(&self.draft.text, self.cursor)
    }

    fn vertical(&mut self, direction: isize) {
        let (row, column) = self.visual_position();
        let Some(target_row) = row.checked_add_signed(direction) else {
            return;
        };
        let mut target = None;
        self.layout
            .walk_row(&self.draft.text, target_row, |byte, col| {
                if target.is_none() || col <= column {
                    target = Some(byte);
                }
            });
        if let Some(target) = target {
            self.cursor = self.boundary(target, false);
        }
    }

    pub(super) fn on_first_line(&mut self) -> bool {
        self.visual_position().0 == 0
    }

    pub(super) fn on_last_line(&mut self) -> bool {
        self.visual_position().0
            == self
                .layout
                .position(&self.draft.text, self.draft.text.len())
                .0
    }

    fn cache_rows(&mut self) {
        self.layout.reflow(&self.draft.text, self.visual_width());
    }

    pub(super) fn layout(&mut self, width: usize) -> (&[Row], (usize, usize)) {
        self.width = width.max(1);
        let at = self.visual_position();
        (&self.layout.rows, at)
    }

    pub(super) fn painted(&mut self, area: Rect, first: usize) {
        self.area = area;
        self.first = first;
    }

    pub(super) fn contains(&self, column: u16, row: u16) -> bool {
        self.area.contains((column, row).into())
    }

    pub(super) fn clear_selection(&mut self) {
        self.selection = None;
        self.dragging = false;
    }

    pub(super) fn selecting(&self) -> bool {
        self.dragging
    }

    pub(super) fn selected_range(&self) -> Option<(Point, Point)> {
        self.selection
            .filter(|(_, _, moved)| *moved)
            .map(|(a, b, _)| (a.min(b), a.max(b)))
    }

    pub(super) fn select(&mut self, column: u16, row: u16, extend: bool) {
        if extend && !self.dragging {
            return;
        }
        let row = self.first
            + usize::from(
                row.saturating_sub(self.area.y)
                    .min(self.area.height.saturating_sub(1)),
            );
        let column = usize::from(column.saturating_sub(self.area.x));
        self.cache_rows();
        let rows = &self.layout.rows;
        let Some(row) = rows.get(row.min(rows.len().saturating_sub(1))) else {
            return;
        };
        let point = selection::point_at(row, column);
        match &mut self.selection {
            Some((_, end, moved)) if extend => {
                *end = point;
                *moved = true;
            }
            _ => {
                self.selection = Some((point, point, false));
                self.dragging = true;
            }
        }
    }

    pub(super) fn finish_selection(&mut self) -> Option<String> {
        self.dragging = false;
        self.selected_text()
    }

    fn selected_text(&self) -> Option<String> {
        let range = self.selected_range()?;
        selection::text(&self.layout.rows, range)
    }

    pub(super) fn remove_last_line(&mut self) {
        let start = self
            .draft
            .text
            .rsplit_once('\n')
            .map_or(0, |(rest, _)| rest.len());
        self.remove(start, self.draft.text.len());
    }

    pub(super) fn clear(&mut self) {
        self.layout = DraftLayout::default();
        self.clear_selection();
        self.cursor = 0;
        self.draft.pastes.clear();
        self.draft.text.clear();
    }

    pub(super) fn set(&mut self, text: String) -> bool {
        let text = text::clean(text);
        if text.len() > super::MAX_DRAFT_BYTES {
            return false;
        }
        self.cursor = text.len();
        self.layout = DraftLayout::default();
        self.clear_selection();
        self.draft.text = text;
        self.draft.pastes.clear();
        true
    }
}

impl DraftLayout {
    fn reflow_start(&self, prefix: &str) -> (usize, usize) {
        let line = prefix.rfind('\n').map_or(0, |line| line + 1);
        if prefix.len() - line <= self.width {
            return (line, 0);
        }
        if !self.links {
            let end = self.rows.partition_point(|row| row.anchor.1 < prefix.len());
            if let [.., row, _, _, _] = &self.rows[..end]
                && row.anchor.1 > line
                && !prefix[row.anchor.1..].contains(char::is_whitespace)
            {
                return (row.anchor.1, row.indent());
            }
        }
        let before = prefix.floor_char_boundary(prefix.len().saturating_sub(1));
        let Some(last_break) = prefix[line..before].rfind(' ') else {
            return (line, 0);
        };
        let end = self
            .rows
            .partition_point(|row| row.anchor.1 < line + last_break);
        self.rows[..end]
            .iter()
            .rev()
            .take_while(|row| row.anchor.1 > line)
            .find(|row| prefix[..row.anchor.1].ends_with(' '))
            .filter(|row| !super::links::may_span_space(&prefix[..row.anchor.1]))
            .map_or((line, 0), |row| (row.anchor.1, row.indent()))
    }

    fn reflow(&mut self, text: &str, width: usize) {
        if self.width == width && self.unchanged.is_none() {
            return;
        }
        let indent = text::prose_indent(&[Span::raw(text)], width / 2);
        let links = super::links::may_contain_link(text);
        let (prefix, suffix) = self
            .unchanged
            .take()
            .filter(|_| self.width == width && self.indent == indent && self.links == links)
            .unwrap_or_default();
        let (start, padding) = self.reflow_start(&text[..prefix]);
        let end = text[text.len() - suffix..]
            .find('\n')
            .map_or(text.len(), |offset| text.len() - suffix + offset);
        let first = self.rows.partition_point(|row| row.anchor.1 < start);
        let old_end = self.bytes - (text.len() - end);
        let last = self.rows.partition_point(|row| row.anchor.1 <= old_end);
        let wrapped = selection::wrap_prefixed(
            &Line::from(Span::raw(&text[start..end])),
            &[],
            &[],
            (0, start),
            width,
            text::Wrap::Indented {
                first: padding,
                rest: indent,
            },
        );
        if old_end != end {
            for row in &mut self.rows[last..] {
                row.move_text(end + (row.anchor.1 - old_end));
            }
        }
        self.rows.splice(first..last, wrapped);
        self.bytes = text.len();
        self.width = width;
        self.indent = indent;
        self.links = links;
    }

    fn walk_row(&self, text: &str, index: usize, mut visit: impl FnMut(usize, usize)) {
        let Some(row) = self.rows.get(index) else {
            if index == self.rows.len() && self.position(text, text.len()).0 == index {
                visit(text.len(), 0);
            }
            return;
        };
        let mut byte = row.anchor.1;
        let mut cells = row.indent();
        for (at, col, grapheme, _) in selection::graphemes(row) {
            visit(at, col);
            byte = at + grapheme.len();
            cells = col + text::grapheme_width(grapheme);
        }
        for gap in row.skipped().graphemes(true) {
            visit(byte, cells.min(self.width.saturating_sub(1)));
            byte += gap.len();
        }
        if text[byte..].starts_with('\n') || (byte == text.len() && cells < self.width) {
            visit(byte, cells);
        }
    }

    fn position(&self, text: &str, cursor: usize) -> (usize, usize) {
        let index = self
            .rows
            .partition_point(|row| row.anchor.1 <= cursor)
            .saturating_sub(1);
        let Some(row) = self.rows.get(index) else {
            return (0, 0);
        };
        let next = self
            .rows
            .get(index + 1)
            .map_or(text.len(), |row| row.anchor.1);
        let end =
            next - usize::from(text[row.anchor.1..next].ends_with('\n')) - row.skipped().len();
        let cells = row.indent() + text::width(&text[row.anchor.1..cursor.min(end)]);
        if cursor == text.len() && cells >= self.width {
            (index + 1, 0)
        } else if cursor >= end && cursor < end + row.skipped().len() {
            (index, cells.min(self.width.saturating_sub(1)))
        } else {
            (index, cells)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn short_continuations_keep_their_indent_after_edits() {
        let mut composer = Composer::default();
        composer.insert("......hello world ok  ");
        composer.layout(12);
        composer.insert("z");
        let (rows, cursor) = composer.layout(12);
        assert_eq!(rows.last().unwrap().line().to_string(), "      ok  z");
        assert_eq!(cursor, (2, 11));
    }

    #[test]
    fn editing_treats_pastes_and_graphemes_as_whole_units() {
        let mut draft = Composer::default();
        draft.insert("👩‍💻e\u{301}🇨🇦");
        draft.left();
        draft.paste(&"data\n".repeat(50), 1, usize::MAX).unwrap();
        draft.left();
        draft.backspace();
        draft.delete();
        assert_eq!(draft.text(), "👩‍💻🇨🇦");
        assert_eq!(draft.pasted_bytes(), 0);
        draft.backspace();
        draft.right();
        draft.backspace();
        assert!(draft.is_empty());
    }

    #[test]
    fn wrap_boundary_space_has_no_display_row_but_is_copied_and_keeps_cursor_position() {
        let mut composer = Composer::default();
        assert!(composer.set("hello world".into()));
        let (rows, cursor) = composer.layout(5);
        assert_eq!(
            rows.iter()
                .map(|row| row.line().to_string())
                .collect::<Vec<_>>(),
            ["hello", "world"]
        );
        assert_eq!(cursor, (2, 0));
        composer.painted(Rect::new(0, 0, 5, 2), 0);
        composer.select(0, 0, false);
        composer.select(4, 1, true);
        assert_eq!(composer.finish_selection().as_deref(), Some("hello world"));
    }
    #[test]
    fn selection_starting_on_a_separator_survives_reflow() {
        let mut composer = Composer::default();
        assert!(composer.set("hello world".into()));
        composer.layout(12);
        composer.painted(Rect::new(0, 0, 12, 1), 0);
        composer.select(5, 0, false);
        composer.select(10, 0, true);
        composer.layout(5);
        assert_eq!(composer.finish_selection().as_deref(), Some(" world"));
    }
}
