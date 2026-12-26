use ratatui::{
    buffer::CellWidth as _,
    style::Style,
    text::{Line, Span},
};
use std::borrow::Cow;
use unicode_segmentation::UnicodeSegmentation as _;

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(super) struct Clean(String);

pub(super) fn clean(text: String) -> String {
    if crate::terminal_text::plain_lines(&text) {
        text
    } else {
        Clean::new(&text).0
    }
}

impl Clean {
    pub(super) fn take_prefix(&mut self, end: usize) -> Self {
        let tail = self.0.split_off(end);
        Self(std::mem::replace(&mut self.0, tail))
    }

    pub(super) fn new(input: &str) -> Self {
        let mut text = Self::default();
        text.append(input, &mut crate::terminal_text::Display::default());
        text
    }
    pub(super) fn diff(text: &str) -> Self {
        Self(crate::terminal_text::safe_text(
            text,
            crate::terminal_text::TextMode::Diff,
        ))
    }
    pub(super) fn literal(text: &'static str) -> Self {
        Self(text.to_owned())
    }
    pub(super) fn append(&mut self, input: &str, filter: &mut crate::terminal_text::Display) {
        filter.push(input, |text| {
            let mut parts = text.split('\t');
            if let Some(first) = parts.next() {
                self.0.push_str(first);
            }
            let mut from = 0;
            let mut column = 0;
            for part in parts {
                let previous = &self.0[from..];
                column = match previous.rsplit_once('\n') {
                    Some((_, line)) => width(line),
                    None => column + width(previous),
                };
                let pad = 4 - column % 4;
                self.0.push_str(&"    "[..pad]);
                column += pad;
                from = self.0.len();
                self.0.push_str(part);
            }
        });
    }
}
impl std::ops::Deref for Clean {
    type Target = str;
    fn deref(&self) -> &str {
        &self.0
    }
}
impl std::fmt::Display for Clean {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        self.0.fmt(f)
    }
}
impl From<Clean> for std::borrow::Cow<'static, str> {
    fn from(text: Clean) -> Self {
        Self::Owned(text.0)
    }
}
impl From<Clean> for Line<'static> {
    fn from(text: Clean) -> Self {
        Self::from(Span::raw(text))
    }
}
impl From<Clean> for ratatui::text::Text<'static> {
    fn from(text: Clean) -> Self {
        Self::from(Line::from(text))
    }
}

pub(super) fn is_whitespace(grapheme: &str) -> bool {
    grapheme.chars().all(char::is_whitespace)
}

pub(super) fn grapheme_width(grapheme: &str) -> usize {
    if let [byte] = grapheme.as_bytes() {
        usize::from(!byte.is_ascii_control())
    } else if grapheme.contains(char::is_control) {
        0
    } else {
        usize::from(grapheme.cell_width())
    }
}

pub(super) fn width(text: &str) -> usize {
    if crate::terminal_text::printable_ascii(text) {
        text.len()
    } else {
        text.graphemes(true).map(grapheme_width).sum()
    }
}

pub(super) fn bounded_width(text: &str, limit: usize) -> usize {
    let mut used = 0;
    for grapheme in text.graphemes(true) {
        used += grapheme_width(grapheme);
        if used >= limit {
            break;
        }
    }
    used
}

pub(super) fn span_width(span: &Span<'_>) -> usize {
    width(&span.content)
}

pub(super) fn line_width(line: &Line<'_>) -> usize {
    line.spans.iter().map(span_width).sum()
}

pub(super) fn render_line(
    line: &Line<'_>,
    area: ratatui::layout::Rect,
    buf: &mut ratatui::buffer::Buffer,
) {
    let area = area.intersection(buf.area);
    if area.is_empty() {
        return;
    }
    let area = ratatui::layout::Rect { height: 1, ..area };
    if line.style != Style::default() {
        buf.set_style(area, line.style);
    }
    let mut x = area.x;
    for span in line {
        let remaining = usize::from(area.right() - x);
        if remaining == 0 {
            break;
        }
        let style = line.style.patch(span.style);
        if crate::terminal_text::printable_ascii(&span.content) {
            let start = buf.index_of(x, area.y);
            for (cell, byte) in buf.content[start..start + remaining]
                .iter_mut()
                .zip(span.content.bytes())
            {
                cell.set_char(char::from(byte)).set_style(style);
                x += 1;
            }
        } else {
            x = buf
                .set_stringn(x, area.y, &span.content, remaining, style)
                .0;
        }
    }
}

fn source<'a>(spans: &'a [Span<'_>]) -> Cow<'a, str> {
    match spans {
        [] => Cow::Borrowed(""),
        [span] => Cow::Borrowed(&span.content),
        _ => Cow::Owned(spans.iter().map(|span| span.content.as_ref()).collect()),
    }
}

pub(super) fn glyph_room(spans: &[Span<'_>], width: usize) -> usize {
    let source = source(spans);
    if source.is_ascii() {
        return 1;
    }
    source
        .graphemes(true)
        .map(grapheme_width)
        .max()
        .unwrap_or(1)
        .clamp(1, width.max(1))
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub(super) enum Wrap {
    Prose,
    Indented { first: usize, rest: usize },
    Plain,
    Table,
    Verbatim,
}

#[derive(Default)]
pub(super) struct Wrapped {
    pub(super) line: Line<'static>,
    pub(super) padding: usize,
    pub(super) byte: usize,
    pub(super) skipped: String,
}

pub(super) fn wrap(
    original: &[Span<'_>],
    widths: [usize; 2],
    limit: usize,
    mode: Wrap,
) -> (Vec<Wrapped>, bool) {
    if limit == 0 {
        return (Vec::new(), !original.is_empty());
    }
    let annotated = super::links::annotated(original);
    let spans = annotated.as_deref().unwrap_or(original);
    let [mut width, continuation] = widths.map(|width| width.max(1));
    let (mut pad, indent) = match mode {
        Wrap::Prose => (0, prose_indent(original, continuation / 2)),
        Wrap::Indented { first, rest } => (first, rest),
        _ => (0, 0),
    };
    let source = source(original);
    let mut styles = spans
        .iter()
        .scan(0, |end, span| {
            *end += span.content.len();
            Some((*end, span.style))
        })
        .peekable();
    let mut rows = Vec::new();
    let mut row = Wrapped::new(original, 0, pad);
    let mut used = pad;
    let mut has_word = false;
    let verbatim = matches!(mode, Wrap::Verbatim);
    let ascii = source.is_ascii() && crate::terminal_text::plain_lines(&source);
    let mut split = false;
    let mut at = 0;
    while at < source.len() {
        let rest = &source[at..];
        let first = if ascii {
            &rest[..1]
        } else {
            rest.graphemes(true).next().unwrap_or(rest)
        };
        let newline = first == "\n";
        let space = is_whitespace(first);
        if space {
            split = false;
        }
        let start = at;
        let (bytes, cells) = if space || verbatim || split {
            (first.len(), grapheme_width(first))
        } else {
            let room = width.min(continuation.saturating_sub(indent));
            if let Some(word) = fitting_word(rest, room, ascii) {
                word
            } else {
                split = true;
                (first.len(), grapheme_width(first))
            }
        };
        at += bytes;
        let empty = row.line.spans.len() == row.padding;
        let has_skipped = !row.skipped.is_empty();
        if matches!(mode, Wrap::Table) && space && !newline && empty {
            continue;
        }
        if !verbatim
            && (matches!(mode, Wrap::Table) || has_word)
            && space
            && !newline
            && (used + cells > width || has_skipped)
        {
            row.skipped.push_str(first);
            continue;
        }
        if newline || has_skipped || used > pad && used + cells > width {
            rows.push(row);
            if rows.len() == limit {
                return (rows, true);
            }
            width = continuation;
            pad = if newline {
                0
            } else {
                indent.min(width.saturating_sub(cells))
            };
            row = Wrapped::new(original, if newline { at } else { start }, pad);
            used = pad;
            has_word = false;
        }
        if newline {
            continue;
        }
        if row.line.spans.len() == row.padding {
            row.byte = start;
        }
        let mut pos = start;
        while let Some(&(edge, style)) = styles.peek() {
            if edge <= pos {
                styles.next();
                continue;
            }
            let to = if edge >= at || ascii {
                edge.min(at)
            } else {
                source[pos..at]
                    .grapheme_indices(true)
                    .map(|(index, _)| pos + index)
                    .find(|&index| index >= edge)
                    .unwrap_or(at)
            };
            row.push(&source[pos..to], style);
            pos = to;
            if pos == at {
                break;
            }
        }
        used += cells;
        has_word |= !space;
    }
    rows.push(row);
    (rows, false)
}

fn fitting_word(text: &str, room: usize, ascii: bool) -> Option<(usize, usize)> {
    if ascii {
        let bytes = text
            .bytes()
            .take(room.saturating_add(1))
            .take_while(|&byte| byte != b' ' && byte != b'\n')
            .count();
        return (bytes <= room).then_some((bytes, bytes));
    }
    let mut cells = 0;
    let mut bytes = 0;
    for glyph in text
        .graphemes(true)
        .take_while(|glyph| !is_whitespace(glyph))
    {
        cells += grapheme_width(glyph);
        if cells > room {
            return None;
        }
        bytes += glyph.len();
    }
    Some((bytes, cells))
}

impl Wrapped {
    fn new(spans: &[Span<'_>], byte: usize, pad: usize) -> Self {
        let fill = continuation_padding(spans, pad);
        Self {
            padding: fill.len(),
            line: Line::from(fill),
            byte,
            ..Self::default()
        }
    }

    fn push(&mut self, text: &str, style: Style) {
        let spans = &mut self.line.spans;
        if spans.len() > self.padding
            && let Some(last) = spans.last_mut()
            && last.style == style
        {
            last.content.to_mut().push_str(text);
        } else {
            spans.push(Span::styled(text.to_owned(), style));
        }
    }
}

pub(super) fn prose_indent(spans: &[Span<'_>], limit: usize) -> usize {
    let mut cells = 0;
    for glyph in spans.iter().flat_map(|span| span.content.graphemes(true)) {
        if glyph == "\n" || glyph.chars().any(char::is_alphanumeric) {
            break;
        }
        cells += grapheme_width(glyph);
        if cells >= limit {
            return limit;
        }
    }
    cells
}

fn continuation_padding(spans: &[Span<'_>], mut left: usize) -> Vec<Span<'static>> {
    if left == 0 {
        return Vec::new();
    }
    if let [span] = spans {
        let style = Style {
            bg: span.style.bg,
            ..Style::new()
        };
        return vec![Span::styled(" ".repeat(left), style)];
    }
    let mut fill = Vec::new();
    for span in spans {
        if left == 0 {
            break;
        }
        let cells = bounded_width(&span.content, left).min(left);
        if cells > 0 {
            fill.push(Span::styled(
                " ".repeat(cells),
                Style {
                    bg: span.style.bg,
                    ..Style::new()
                },
            ));
            left -= cells;
        }
    }
    fill
}

pub(super) fn clip_end(text: &str, room: usize) -> String {
    if room == 0 {
        return String::new();
    }
    let mut used = 0;
    let mut cut = 0;
    for (at, grapheme) in text.grapheme_indices(true) {
        let size = grapheme_width(grapheme);
        if used + size < room {
            cut = at + grapheme.len();
        }
        used += size;
        if used > room {
            let mut out = String::with_capacity(cut + '…'.len_utf8());
            out.push_str(&text[..cut]);
            out.push('…');
            return out;
        }
    }
    text.to_owned()
}

pub(super) fn clip_start(text: &str, room: usize) -> String {
    if room == 0 {
        return String::new();
    }
    let mut used = 0;
    let mut start = text.len();
    for (at, grapheme) in text.grapheme_indices(true).rev() {
        let size = grapheme_width(grapheme);
        if used + size < room {
            start = at;
        }
        used += size;
        if used > room {
            return format!("…{}", &text[start..]);
        }
    }
    text.to_owned()
}

pub(super) struct Item {
    priority: u8,
    pub(super) full: Line<'static>,
    pub(super) short: Option<Line<'static>>,
    spaced: bool,
}

impl Item {
    pub(super) fn new(priority: u8, full: impl Into<Line<'static>>) -> Self {
        Self {
            priority,
            full: full.into(),
            short: None,
            spaced: false,
        }
    }

    pub(super) fn compact(mut self, short: impl Into<Line<'static>>) -> Self {
        self.short = Some(short.into());
        self
    }

    pub(super) fn spaced(mut self) -> Self {
        self.spaced = true;
        self
    }
}

pub(super) fn fit(mut items: Vec<Item>, room: usize, separator: Style) -> Line<'static> {
    let mut needed = items
        .iter()
        .map(|item| line_width(&item.full) + 3)
        .sum::<usize>();
    while needed.saturating_sub(3) > room {
        let Some((i, item)) = items
            .iter_mut()
            .enumerate()
            .rev()
            .min_by_key(|(_, item)| item.priority)
        else {
            break;
        };
        needed -= line_width(&item.full);
        if let Some(short) = item.short.take() {
            needed += line_width(&short);
            item.full = short;
        } else {
            needed -= 3;
            items.remove(i);
        }
    }
    let mut spans = Vec::new();
    for item in items {
        if !spans.is_empty() {
            spans.push(if item.spaced {
                Span::raw("   ")
            } else {
                Span::styled(" · ", separator)
            });
        }
        spans.extend(item.full.spans);
    }
    Line::from(spans)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn wrap_pads_continuations_past_empty_leading_span() {
        let spans = vec![
            Span::raw(""),
            Span::raw("  "),
            Span::raw("alpha beta gamma delta"),
        ];
        let (rows, _) = wrap(&spans, [10; 2], usize::MAX, Wrap::Prose);
        assert!(rows.len() >= 2, "expected wrapping into >= 2 rows");
        for row in &rows[1..] {
            let line = &row.line;
            assert!(
                line.to_string().starts_with("  "),
                "wrapped continuation missing indent padding: {:?}",
                line.to_string()
            );
        }
    }
}
