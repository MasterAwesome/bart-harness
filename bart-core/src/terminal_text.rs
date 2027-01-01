use std::{borrow::Cow, io, str};

pub fn unsafe_character(c: char) -> bool {
    c.is_control()
        || matches!(c, '\u{061c}' | '\u{200e}' | '\u{200f}' | '\u{202a}'..='\u{202e}' | '\u{2066}'..='\u{2069}')
}

#[must_use]
pub fn printable_ascii(text: &str) -> bool {
    text.bytes()
        .fold(true, |valid, byte| valid & (b' '..=b'~').contains(&byte))
}

#[must_use]
pub fn plain_lines(text: &str) -> bool {
    displayable(text, false)
}

fn ascii_lines(text: &str, tabs: bool) -> bool {
    text.bytes().fold(true, |valid, byte| {
        valid & (matches!(byte, b' '..=b'~' | b'\n') | (tabs && byte == b'\t'))
    })
}

fn displayable(text: &str, tabs: bool) -> bool {
    ascii_lines(text, tabs)
        || !text.is_ascii()
            && text
                .chars()
                .all(|c| c == '\n' || tabs && c == '\t' || !unsafe_character(c))
}

#[derive(Clone, Copy)]
pub enum TextMode {
    Consent,
    Diagnostic,
    Diff,
}

pub fn safe_text(text: &str, mode: TextMode) -> String {
    if printable_ascii(text) {
        return text.to_owned();
    }
    let mut output = String::with_capacity(text.len());
    if matches!(mode, TextMode::Diagnostic) {
        Display::default().push(text, |part| {
            output.extend(
                part.chars()
                    .map(|c| if unsafe_character(c) { ' ' } else { c }),
            );
        });
        return output;
    }
    for c in text.chars() {
        match mode {
            TextMode::Consent if c == '\n' => output.push(c),
            TextMode::Consent if unsafe_character(c) => {
                use std::fmt::Write as _;
                let _ = write!(output, "{}", c.escape_unicode());
            }
            TextMode::Diff if c == '\t' => output.push_str("    "),
            TextMode::Diff if c == '\n' => output.push(c),
            TextMode::Diff if unsafe_character(c) => output.push(char::REPLACEMENT_CHARACTER),
            _ => output.push(c),
        }
    }
    output
}

pub(crate) fn redact<'a>(text: &'a str, secrets: &[impl AsRef<str>]) -> Cow<'a, str> {
    redact_tail(text, secrets, text.len())
}

pub(crate) fn redact_tail<'a>(
    text: &'a str,
    secrets: &[impl AsRef<str>],
    limit: usize,
) -> Cow<'a, str> {
    let from = text.ceil_char_boundary(text.len().saturating_sub(limit));
    let matches: Vec<_> = secrets
        .iter()
        .map(AsRef::as_ref)
        .filter(|s| !s.is_empty() && text.contains(*s))
        .collect();
    if matches.is_empty() {
        return Cow::Borrowed(&text[from..]);
    }
    let mut out = String::new();
    let mut cursor = from;
    for (pos, _) in text.char_indices() {
        let Some(end) = matches
            .iter()
            .filter(|s| text[pos..].starts_with(**s))
            .map(|s| pos + s.len())
            .max()
            .filter(|&end| end > cursor)
        else {
            continue;
        };
        let start = pos.max(from);
        if start >= cursor {
            out.push_str(&text[cursor..start]);
            out.push_str("[redacted]");
        }
        cursor = end;
    }
    out.push_str(&text[cursor..]);
    Cow::Owned(out)
}

pub(crate) fn printable(text: &str, secrets: &[&str]) -> String {
    safe_text(&redact(text, secrets), TextMode::Diagnostic)
        .chars()
        .take(500)
        .collect()
}

pub(crate) fn io_reason(error: &io::Error) -> String {
    let mut text = error.to_string();
    if let Some(code) = error.raw_os_error() {
        let suffix = format!(" (os error {code})");
        if let Some(stripped) = text.strip_suffix(&suffix) {
            text.truncate(stripped.len());
        }
    }
    text
}

const WRAP_COLUMNS: usize = 16 * 1024;
const MAX_CSI_PARAM_BYTES: usize = 32;

#[derive(Default)]
enum State {
    #[default]
    Ground,
    Escape,
    EscapeIntermediate,
    Csi,
    CsiIgnore,
    Osc,
    IgnoredString,
    StringEscape,
}

#[derive(Default)]
enum Rendering {
    #[default]
    Command,
    Display,
}

#[derive(Clone, Copy)]
pub(crate) enum Pipe {
    Stdout,
    Stderr,
}

#[derive(Default)]
struct Utf8Prefix {
    bytes: [u8; 4],
    len: usize,
}

impl Utf8Prefix {
    fn complete(&mut self, bytes: &mut &[u8]) -> Option<char> {
        while self.len != 0 {
            let (&byte, rest) = bytes.split_first()?;
            self.bytes[self.len] = byte;
            self.len += 1;
            match str::from_utf8(&self.bytes[..self.len]) {
                Ok(text) => {
                    *bytes = rest;
                    self.len = 0;
                    return text.chars().next();
                }
                Err(error) if error.error_len().is_some() => {
                    self.len = 0;
                    return Some(char::REPLACEMENT_CHARACTER);
                }
                Err(_) => *bytes = rest,
            }
        }
        None
    }
}

#[derive(Default)]
pub(crate) struct TerminalText {
    rendering: Rendering,
    line: Vec<char>,
    column: usize,
    redrawn: bool,
    state: State,
    params: String,
    csi_intermediate: bool,
    utf8: [Utf8Prefix; 2],
    text: String,
}

impl TerminalText {
    pub(crate) fn current_line_bytes(&self) -> usize {
        self.text.len()
            + self
                .line
                .iter()
                .map(|character| character.len_utf8())
                .sum::<usize>()
    }

    #[must_use]
    pub(crate) fn current_line(&self) -> Cow<'_, str> {
        if self.line.is_empty() {
            Cow::Borrowed(&self.text)
        } else {
            Cow::Owned(self.line.iter().collect())
        }
    }

    pub(crate) fn push(&mut self, bytes: &[u8], mut emit: impl FnMut(&str)) {
        self.push_parts(Pipe::Stdout, bytes, |part, _| emit(part));
    }

    pub(crate) fn push_parts(
        &mut self,
        source: Pipe,
        bytes: &[u8],
        mut emit: impl FnMut(&str, bool),
    ) {
        if matches!(self.rendering, Rendering::Command)
            && matches!(self.state, State::Ground)
            && self.utf8.iter().all(|prefix| prefix.len == 0)
            && self.column == 0
            && self.line.is_empty()
            && let Ok(text) = str::from_utf8(bytes)
            && ascii_lines(text, true)
        {
            self.append_ascii(text, &mut emit);
        } else {
            if !self.text.is_empty() {
                self.line.extend(self.text.chars());
                self.column = self.line.len();
                self.text.clear();
            }
            self.feed(source, bytes, &mut emit);
        }
    }

    fn feed(&mut self, source: Pipe, mut bytes: &[u8], emit: &mut impl FnMut(&str, bool)) {
        if let Some(c) = self.utf8[source as usize].complete(&mut bytes) {
            self.input(c, emit);
        }
        let mut chunks = bytes.utf8_chunks().peekable();
        while let Some(chunk) = chunks.next() {
            for c in chunk.valid().chars() {
                self.input(c, emit);
            }
            let invalid = chunk.invalid();
            if chunks.peek().is_none()
                && str::from_utf8(invalid).is_err_and(|e| e.error_len().is_none())
            {
                let prefix = &mut self.utf8[source as usize];
                prefix.bytes[..invalid.len()].copy_from_slice(invalid);
                prefix.len = invalid.len();
            } else if !invalid.is_empty() {
                self.input(char::REPLACEMENT_CHARACTER, emit);
            }
        }
    }

    fn append_ascii(&mut self, text: &str, emit: &mut impl FnMut(&str, bool)) {
        for segment in text.split_inclusive('\n') {
            let terminated = segment.ends_with('\n');
            let mut tail = segment.strip_suffix('\n').unwrap_or(segment);
            while self.text.len() + tail.len() > WRAP_COLUMNS {
                let (part, rest) = tail.split_at(WRAP_COLUMNS - self.text.len());
                self.text.push_str(part);
                emit(&self.text, false);
                self.text.clear();
                tail = rest;
            }
            if terminated && self.text.is_empty() {
                emit(tail, true);
            } else {
                self.text.push_str(tail);
                if terminated {
                    emit(&self.text, true);
                    self.text.clear();
                }
            }
        }
    }

    pub(crate) fn finish(mut self, mut emit: impl FnMut(&str)) {
        let mut line = |text: &str, _| {
            if !text.is_empty() {
                emit(text);
            }
        };
        for prefix in std::mem::take(&mut self.utf8) {
            if prefix.len != 0 {
                self.input(char::REPLACEMENT_CHARACTER, &mut line);
            }
        }
        self.commit(true, &mut line);
    }

    fn input(&mut self, c: char, emit: &mut impl FnMut(&str, bool)) {
        if unsafe_character(c) && !c.is_control() {
            return;
        }
        if matches!(self.rendering, Rendering::Display) {
            match c {
                '\u{009b}' | '\u{009d}' | '\u{0090}' | '\u{0098}' | '\u{009e}' | '\u{009f}' => {
                    self.state = match c {
                        '\u{009b}' => State::Csi,
                        '\u{009d}' => State::Osc,
                        _ => State::IgnoredString,
                    };
                    return;
                }
                '\u{009c}' => {
                    self.state = State::Ground;
                    return;
                }
                _ => {}
            }
        }
        match c {
            '\x1b'
                if matches!(
                    self.state,
                    State::Osc | State::IgnoredString | State::StringEscape
                ) =>
            {
                self.state = State::StringEscape;
                return;
            }
            _ if matches!(self.state, State::StringEscape) => {
                self.state = if c == '\\' {
                    State::Ground
                } else {
                    State::IgnoredString
                };
                return;
            }
            _ => {}
        }
        match c {
            '\x18' | '\x1a' => self.state = State::Ground,
            '\x1b' => self.state = State::Escape,
            '\x7f' => {}
            '\x07' if matches!(self.state, State::Osc) => self.state = State::Ground,
            _ if matches!(self.state, State::Osc | State::IgnoredString) => {}
            '\0'..='\x1f' => self.execute(c, emit),
            _ => match self.state {
                State::Ground if !unsafe_character(c) => self.print(c, emit),
                State::Ground | State::Osc | State::IgnoredString | State::StringEscape => {}
                State::Escape => {
                    self.state = match c {
                        '[' => {
                            self.params.clear();
                            self.csi_intermediate = false;
                            State::Csi
                        }
                        ']' => State::Osc,
                        'P' | 'X' | '^' | '_' => State::IgnoredString,
                        ' '..='/' => State::EscapeIntermediate,
                        _ => State::Ground,
                    };
                }
                State::EscapeIntermediate => {
                    if !(' '..='/').contains(&c) {
                        self.state = State::Ground;
                    }
                }
                State::Csi => match c {
                    '0'..='?'
                        if !self.csi_intermediate && self.params.len() < MAX_CSI_PARAM_BYTES =>
                    {
                        self.params.push(c);
                    }
                    ' '..='/' => self.csi_intermediate = true,
                    '@'..='~' => {
                        self.state = State::Ground;
                        if !self.csi_intermediate {
                            self.dispatch_csi(c);
                        }
                    }
                    _ => self.state = State::CsiIgnore,
                },
                State::CsiIgnore => {
                    if ('@'..='~').contains(&c) {
                        self.state = State::Ground;
                    }
                }
            },
        }
    }

    fn execute(&mut self, c: char, emit: &mut impl FnMut(&str, bool)) {
        if matches!(self.rendering, Rendering::Display) {
            if matches!(self.state, State::Ground) && matches!(c, '\n' | '\t') {
                emit(c.encode_utf8(&mut [0; 4]), false);
            }
            return;
        }
        match c {
            '\n' => self.commit(true, emit),
            '\r' => self.column = 0,
            '\x08' => self.column = self.column.saturating_sub(1),
            '\t' => self.print('\t', emit),
            _ => {}
        }
    }

    fn dispatch_csi(&mut self, command: char) {
        if matches!(self.rendering, Rendering::Display) {
            return;
        }
        if self.params.starts_with(['<', '=', '>', '?']) {
            return;
        }
        let first = self.params.split([';', ':']).next().unwrap_or_default();
        let n: usize = first.parse().unwrap_or(0);
        let last_column = WRAP_COLUMNS - 1;
        match command {
            'G' => self.column = (n.max(1) - 1).min(last_column),
            'C' => self.column = self.column.saturating_add(n.max(1)).min(last_column),
            'D' => self.column = self.column.saturating_sub(n.max(1)),
            'K' => {
                match n {
                    0 => self.line.truncate(self.column),
                    1 => {
                        let end = (self.column + 1).min(self.line.len());
                        self.line[..end].fill(' ');
                    }
                    2 => self.line.clear(),
                    _ => {}
                }
                self.redrawn = !self.line.is_empty() && (self.redrawn || n == 1);
            }
            _ => {}
        }
    }

    fn print(&mut self, c: char, emit: &mut impl FnMut(&str, bool)) {
        if matches!(self.rendering, Rendering::Display) {
            emit(c.encode_utf8(&mut [0; 4]), false);
            return;
        }
        if self.column == WRAP_COLUMNS {
            self.commit(false, emit);
        }
        self.redrawn |= self.column != self.line.len();
        if let Some(cell) = self.line.get_mut(self.column) {
            *cell = c;
        } else {
            self.line.resize(self.column, ' ');
            self.line.push(c);
        }
        self.column += 1;
    }

    fn commit(&mut self, terminated: bool, emit: &mut impl FnMut(&str, bool)) {
        let end = if terminated && self.redrawn {
            self.line
                .iter()
                .rposition(|c| !c.is_whitespace())
                .map_or(0, |i| i + 1)
        } else {
            self.line.len()
        };
        self.text.extend(&self.line[..end]);
        emit(&self.text, terminated);
        self.text.clear();
        self.line.clear();
        self.column = 0;
        self.redrawn = false;
    }
}

pub struct Display(Option<TerminalText>);

impl Default for Display {
    fn default() -> Self {
        Self::new(true)
    }
}

impl Display {
    pub fn new(terminal: bool) -> Self {
        Self(terminal.then(|| TerminalText {
            rendering: Rendering::Display,
            ..TerminalText::default()
        }))
    }

    pub fn push(&mut self, text: &str, emit: impl FnOnce(&str)) {
        if let Some(filter) = &mut self.0
            && (!matches!(filter.state, State::Ground) || !displayable(text, true))
        {
            let mut displayed = String::with_capacity(text.len());
            filter.push(text.as_bytes(), |part| displayed.push_str(part));
            emit(&displayed);
        } else {
            emit(text);
        }
    }
}

#[cfg(test)]
mod tests;
