use crate::tui::text::Clean;
use std::{fmt::Write as _, ops::Range, path::Path};

use super::MAX_DRAFT_BYTES;
use crate::tool::thousands;

const PREFIX: &str = "[Attached; ";
pub(super) const FOLD_BYTES: usize = 2048;

pub(super) fn folds(text: &str) -> bool {
    text.len() >= FOLD_BYTES || text.lines().nth(10).is_some()
}

#[derive(Clone)]
pub(super) struct Reference {
    pub(super) id: usize,
    pub(super) chars: usize,
}

pub(super) const MAX_RAW_BYTES: usize = 2 * MAX_DRAFT_BYTES;

pub(super) fn normalize(raw: Vec<u8>) -> Option<String> {
    let mut text = String::from_utf8(raw)
        .unwrap_or_else(|e| String::from_utf8_lossy(e.as_bytes()).into_owned());
    if text.contains('\r') {
        text = text.replace("\r\n", "\n");
        if text.contains('\r') {
            text = text.replace('\r', "\n");
        }
    }
    (text.len() <= MAX_DRAFT_BYTES).then_some(text)
}

pub(super) fn accepts(text: &str, current: usize, limit: usize) -> bool {
    current.checked_add(text.len()).is_some_and(|n| n <= limit)
        && !text.chars().any(crate::terminal_text::unsafe_character)
}

fn line_unit(lines: usize) -> &'static str {
    if lines == 1 { "line" } else { "lines" }
}

impl Reference {
    pub(super) fn text(&self) -> String {
        format!(
            "{PREFIX}{} chars; bart.pastes[{}]]",
            thousands(self.chars),
            self.id
        )
    }

    pub(super) fn file(&self, dir: &Path) -> std::path::PathBuf {
        dir.join(format!("paste-{}.txt", self.id))
    }
}

pub(super) fn references(text: &str) -> impl Iterator<Item = (Range<usize>, Reference)> {
    text.match_indices(PREFIX).filter_map(move |(start, _)| {
        let (chars, rest) = text[start + PREFIX.len()..].split_once(' ')?;
        let rest = rest.strip_prefix("chars; bart.pastes[")?;
        let (id, rest) = rest.split_at(rest.find(['[', ']'])?);
        let tail = rest.strip_prefix("]]")?;
        let end = text.len() - tail.len() + usize::from(tail.starts_with('\n'));
        let id = id.parse().ok()?;
        let chars = chars.replace(',', "").parse().ok()?;
        (id > 0 && chars <= MAX_DRAFT_BYTES).then_some((start..end, Reference { id, chars }))
    })
}

pub(super) type Previews = std::collections::HashMap<usize, Clean>;

pub(super) fn previews(dir: &Path) -> std::io::Result<Previews> {
    let mut previews = Previews::new();
    for entry in std::fs::read_dir(dir)? {
        let name = entry?.file_name();
        if let Some(id) = name.to_str().and_then(|name| {
            name.strip_prefix("paste-")?
                .strip_suffix(".txt")?
                .parse()
                .ok()
        }) {
            previews.insert(id, load_preview(dir, id));
        }
    }
    Ok(previews)
}

pub(super) fn load_preview(dir: &Path, id: usize) -> Clean {
    let reference = Reference { id, chars: 0 };
    let content = crate::persist::open(&reference.file(dir))
        .and_then(|file| crate::persist::read_to(&file, MAX_DRAFT_BYTES as u64))
        .ok()
        .and_then(|bytes| String::from_utf8(bytes).ok())
        .unwrap_or_default();
    preview(id, &content)
}

pub(super) fn preview(id: usize, content: &str) -> Clean {
    let count = line_count(content);
    let mut shown = label(id, count);
    let append = |shown: &mut String, line: &str| {
        shown.push('\n');
        let cleaned;
        let line = if crate::terminal_text::plain_lines(line) {
            line
        } else {
            cleaned = Clean::new(line);
            &cleaned
        };
        shown.push_str(&super::text::clip_end(line, 76));
    };
    for line in content.lines().take(if count > 10 { 5 } else { 10 }) {
        append(&mut shown, line);
    }
    if count > 10 {
        let _ = write!(shown, "\n… {} more lines …", count - 10);
        let last: Vec<_> = content.lines().rev().take(5).collect();
        for line in last.into_iter().rev() {
            append(&mut shown, line);
        }
    }
    Clean::new(&shown)
}

pub(super) fn display(text: &str, previews: &Previews, mut emit: impl FnMut(&str, bool)) {
    let mut end = 0;
    for (range, reference) in references(text) {
        emit(&text[end..range.start], false);
        match previews.get(&reference.id) {
            Some(shown) => emit(shown, true),
            None => emit(&label(reference.id, 0), true),
        }
        if range.end < text.len() {
            emit("\n", true);
        }
        end = range.end;
    }
    emit(&text[end..], false);
}

pub(super) fn composer_token(id: usize, content: &str) -> String {
    label(id, line_count(content))
}

fn line_count(content: &str) -> usize {
    memchr::memchr_iter(b'\n', content.as_bytes()).count()
        + usize::from(!content.is_empty() && !content.ends_with('\n'))
}

fn label(id: usize, lines: usize) -> String {
    format!("[Pasted #{id} +{lines} {}]", line_unit(lines))
}
