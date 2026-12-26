mod symbols;

use std::borrow::Cow;
use symbols::symbol;

use crate::tui::text::{Clean, width};

const MAX_BYTES: usize = 16 * 1024;
const MAX_DEPTH: usize = 16;

pub(super) fn present(source: &str) -> Clean {
    render(source, false)
}

pub(super) fn display(source: &str) -> Clean {
    render(source, true)
}

fn render(source: &str, display: bool) -> Clean {
    if !valid_source(source) {
        return Clean::new(source);
    }
    let mut parser = Math {
        source,
        pos: 0,
        display,
    };
    match parser.sequence(0, Stop::End) {
        Some((output, _)) if parser.pos == source.len() => Clean::new(&output),
        _ => Clean::new(source),
    }
}

fn valid_source(source: &str) -> bool {
    source.len() <= MAX_BYTES
        && !source
            .chars()
            .any(|c| c.is_control() && c != '\n' && c != '\t')
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Stop {
    End,
    Brace,
    Cell,
    Right,
    Index,
}

impl Stop {
    fn at_boundary(self, rest: &str) -> bool {
        match self {
            Self::Cell => {
                rest.starts_with('&') || rest.starts_with(r"\\") || rest.starts_with(r"\end{")
            }
            Self::Index => rest.starts_with(']'),
            Self::Right => command_at(rest) == Some("right"),
            _ => false,
        }
    }
}

struct Math<'a> {
    source: &'a str,
    pos: usize,
    display: bool,
}

impl<'a> Math<'a> {
    fn peek(&self) -> Option<char> {
        self.source[self.pos..].chars().next()
    }

    fn take(&mut self) -> Option<char> {
        let c = self.peek()?;
        self.pos += c.len_utf8();
        Some(c)
    }

    fn group(&mut self, depth: usize) -> Option<(String, bool)> {
        if self.take()? != '{' || depth > MAX_DEPTH {
            return None;
        }
        self.sequence(depth, Stop::Brace)
    }

    fn skip_space(&mut self) {
        while self.peek().is_some_and(char::is_whitespace) {
            self.take();
        }
    }

    fn argument(&mut self, depth: usize) -> Option<(String, bool)> {
        self.skip_space();
        if self.peek() == Some('{') {
            return self.group(depth);
        }
        let atom = self.atom(depth + 1)?;
        let simple = atom.chars().count() == 1;
        Some((atom.into_owned(), simple))
    }

    fn optional_index(&mut self, depth: usize) -> Option<String> {
        self.skip_space();
        if self.peek() != Some('[') {
            return Some(String::new());
        }
        self.take();
        let (index, _) = self.sequence(depth, Stop::Index)?;
        (self.take()? == ']').then_some(index)
    }

    fn text_argument(&mut self, depth: usize) -> Option<Cow<'a, str>> {
        if depth > MAX_DEPTH {
            return None;
        }
        self.skip_space();
        if self.take()? != '{' {
            return None;
        }
        let start = self.pos;
        let mut segment = start;
        let mut output: Option<String> = None;
        loop {
            let at = self.pos;
            match self.take()? {
                '}' => {
                    let rest = &self.source[segment..at];
                    return Some(if let Some(mut output) = output {
                        output.push_str(rest);
                        Cow::Owned(output)
                    } else {
                        Cow::Borrowed(&self.source[start..at])
                    });
                }
                '\\' => {
                    let escaped = match self.take()? {
                        c @ ('_' | '%' | '#' | '$' | '&' | '{' | '}') => c,
                        ',' | ';' | ':' | ' ' => ' ',
                        _ => return None,
                    };
                    let output = output.get_or_insert_with(String::new);
                    output.push_str(&self.source[segment..at]);
                    output.push(escaped);
                    segment = self.pos;
                }
                '{' | '_' | '^' | '$' | '%' | '#' | '&' => return None,
                _ => {}
            }
        }
    }

    fn sequence(&mut self, depth: usize, stop: Stop) -> Option<(String, bool)> {
        if depth > MAX_DEPTH {
            return None;
        }
        let mut out = String::new();
        let mut units = 0usize;
        let mut simple = true;
        let mut base = false;
        let mut superscript = false;
        let mut subscript = false;
        while let Some(c) = self.peek() {
            let rest = &self.source[self.pos..];
            if stop.at_boundary(rest) {
                return Some((out, simple && units == 1));
            }
            match c {
                '}' if stop == Stop::Brace => {
                    self.take();
                    return Some((out, simple && units == 1));
                }
                '}' => return None,
                '{' => {
                    let (body, _) = self.group(depth + 1)?;
                    units += 1;
                    out.push('(');
                    out.push_str(&body);
                    out.push(')');
                }
                '^' | '_' => {
                    if !base || (c == '^' && superscript) || (c == '_' && subscript) {
                        return None;
                    }
                    superscript |= c == '^';
                    subscript |= c == '_';
                    self.take();
                    self.skip_space();
                    let display = std::mem::take(&mut self.display);
                    let body = if self.peek() == Some('{') {
                        Cow::Owned(self.group(depth + 1)?.0)
                    } else {
                        self.atom(depth + 1)?
                    };
                    if body.is_empty() {
                        return None;
                    }
                    self.display = display;
                    push_script(&mut out, c, &body, self.peek());
                    continue;
                }
                '\\' => {
                    let command = command_at(rest);
                    if let Some(
                        cmd @ ("displaystyle" | "textstyle" | "scriptstyle" | "scriptscriptstyle"
                        | "limits" | "nolimits" | "displaylimits"),
                    ) = command
                    {
                        self.pos += 1 + cmd.len();
                        self.skip_space();
                        continue;
                    }
                    let fraction = matches!(command, Some("frac" | "tfrac" | "dfrac" | "cfrac"));
                    self.pos += 1;
                    let atom = self.command(depth + 1, command)?;
                    let adjacent = fraction && {
                        let previous = out.chars().rev().find(|c| !c.is_whitespace());
                        let rest = self.source[self.pos..].trim_start();
                        previous.is_some_and(|c| !"+-−=([{,<>".contains(c))
                            || (!stop.at_boundary(rest)
                                && rest
                                    .chars()
                                    .next()
                                    .is_some_and(|c| !"+-−=)]},<>".contains(c)))
                    };
                    if adjacent {
                        out.push('(');
                        out.push_str(&atom);
                        out.push(')');
                    } else {
                        out.push_str(&atom);
                    }
                    units += 1;
                    simple &= atom.chars().nth(1).is_none() && !atom.is_empty()
                        || command == Some("sqrt");
                }
                _ => {
                    if depth == MAX_DEPTH {
                        return None;
                    }
                    let literal = self.literal_run(stop)?;
                    if self.display && !matches!(stop, Stop::Cell | Stop::Index) {
                        push_display_literal(&mut out, literal, self.peek());
                    } else {
                        out.push_str(literal);
                    }
                    let trimmed = literal.trim();
                    if trimmed.is_empty() {
                        continue;
                    }
                    units += 1;
                    simple &= trimmed
                        .chars()
                        .next()
                        .is_some_and(|c| c.len_utf8() == trimmed.len() && c.is_alphanumeric());
                }
            }
            base = true;
            superscript = false;
            subscript = false;
        }
        (stop == Stop::End).then_some((out, simple && units == 1))
    }

    fn literal_run(&mut self, stop: Stop) -> Option<&'a str> {
        let rest = &self.source[self.pos..];
        let len = rest
            .bytes()
            .take_while(|b| {
                !(stop == Stop::Index && *b == b']'
                    || matches!(
                        b,
                        b'\\' | b'{' | b'}' | b'^' | b'_' | b'&' | b'#' | b'%' | b'$'
                    ))
            })
            .count();
        if len == 0 {
            return None;
        }
        self.pos += len;
        let (literal, tail) = rest.split_at(len);
        if stop == Stop::Cell && stop.at_boundary(tail) {
            Some(literal.trim_end())
        } else {
            Some(literal)
        }
    }

    fn atom(&mut self, depth: usize) -> Option<Cow<'a, str>> {
        if depth > MAX_DEPTH {
            return None;
        }
        let start = self.pos;
        let c = self.take()?;
        if c != '\\' {
            return if matches!(c, '{' | '}' | '^' | '_' | '&' | '#' | '%' | '$') {
                None
            } else {
                Some(Cow::Borrowed(&self.source[start..self.pos]))
            };
        }
        self.command(depth, command_at(&self.source[start..]))
    }

    fn fraction(&mut self, depth: usize) -> Option<String> {
        let (numerator, numerator_simple) = self.argument(depth + 1)?;
        let (denominator, denominator_simple) = self.argument(depth + 1)?;
        if numerator.is_empty() || denominator.is_empty() {
            return None;
        }
        let mut fraction = String::with_capacity(
            numerator.len()
                + denominator.len()
                + 1
                + if numerator_simple { 0 } else { 2 }
                + if denominator_simple { 0 } else { 2 },
        );
        if !numerator_simple {
            fraction.push('(');
        }
        fraction.push_str(&numerator);
        if !numerator_simple {
            fraction.push(')');
        }
        fraction.push('/');
        if !denominator_simple {
            fraction.push('(');
        }
        fraction.push_str(&denominator);
        if !denominator_simple {
            fraction.push(')');
        }
        Some(fraction)
    }

    fn command(&mut self, depth: usize, command: Option<&'a str>) -> Option<Cow<'a, str>> {
        if depth > MAX_DEPTH {
            return None;
        }
        let Some(command) = command else {
            let c = self.take()?;
            return Some(Cow::Borrowed(match c {
                ',' | ';' | ':' | ' ' => " ",
                '!' => "",
                '{' => "{",
                '}' => "}",
                '|' => "‖",
                '&' => "&",
                '%' => "%",
                '_' => "_",
                '#' => "#",
                '$' => "$",
                _ => return None,
            }));
        };
        self.pos += command.len();
        let symbol = match command {
            "qquad" => "  ",
            "quad" | "enspace" | "enskip" | "thinspace" | "medspace" | "thickspace" | "space"
            | "nobreakspace" => " ",
            "negthinspace" | "negmedspace" | "negthickspace" => "",
            "big" | "Big" | "bigg" | "Bigg" | "bigl" | "Bigl" | "biggl" | "Biggl" | "bigr"
            | "Bigr" | "biggr" | "Biggr" | "bigm" | "Bigm" | "biggm" | "Biggm" | "middle" => {
                self.delimiter()?
            }
            "left" => {
                let left = self.delimiter()?;
                let (body, _) = self.sequence(depth, Stop::Right)?;
                self.pos += r"\right".len();
                return Some(format!("{left}{body}{}", self.delimiter()?).into());
            }
            "begin" => return Some(self.grid(depth)?.compact().into()),
            "frac" | "tfrac" | "dfrac" | "cfrac" => {
                return Some(self.fraction(depth)?.into());
            }
            "sqrt" => {
                let index = self.optional_index(depth)?;
                let (body, _) = self.argument(depth)?;
                if body.is_empty() {
                    return None;
                }
                let mut root = String::new();
                if !index.is_empty() {
                    push_script(&mut root, '^', &index, None);
                }
                return Some(format!("{root}√({body})").into());
            }
            "binom" | "dbinom" | "tbinom" => {
                let (n, _) = self.argument(depth)?;
                let (k, _) = self.argument(depth)?;
                return Some(format!("binom({n}, {k})").into());
            }
            "xrightarrow" | "xleftarrow" => {
                let mut arrow = String::from(if command == "xrightarrow" {
                    "⟶"
                } else {
                    "⟵"
                });
                let index = self.optional_index(depth)?;
                let (label, _) = self.argument(depth)?;
                if !index.is_empty() {
                    let next = if label.is_empty() {
                        self.peek()
                    } else {
                        Some('^')
                    };
                    push_script(&mut arrow, '_', &index, next);
                }
                if !label.is_empty() {
                    push_script(&mut arrow, '^', &label, self.peek());
                }
                return Some(arrow.into());
            }
            "overset" | "underset" | "stackrel" => {
                let (label, _) = self.argument(depth)?;
                let (mut body, _) = self.argument(depth)?;
                push_script(
                    &mut body,
                    if command == "underset" { '_' } else { '^' },
                    &label,
                    self.peek(),
                );
                return Some(body.into());
            }
            "text" | "textrm" | "textnormal" | "textit" | "textbf" | "textsf" | "texttt"
            | "emph" | "mbox" => return self.text_argument(depth),
            "operatorname" | "operatornamewithlimits" => {
                self.skip_space();
                if self.peek() == Some('*') {
                    self.take();
                }
                return self.text_argument(depth);
            }
            "mathrm" | "mathnormal" | "mathop" | "mathord" | "mathbin" | "mathrel" | "mathopen"
            | "mathclose" | "mathpunct" | "mathinner" => {
                return Some(self.argument(depth)?.0.into());
            }
            "phantom" | "hphantom" | "vphantom" => {
                let (body, _) = self.argument(depth)?;
                if command == "vphantom" {
                    return Some(Cow::Borrowed(""));
                }
                return Some(" ".repeat(width(&body)).into());
            }
            "cancelto" => {
                let (target, _) = self.argument(depth)?;
                let (body, _) = self.argument(depth)?;
                return Some(format!("cancel({body} → {target})").into());
            }
            "not" => return symbols::negate(&self.argument(depth)?.0).map(Cow::Owned),
            _ => {
                if let Some(glyph) = symbol(command) {
                    return Some(Cow::Borrowed(glyph));
                }
                if let Some((name, mark)) = symbols::accent(command) {
                    let (body, _) = self.argument(depth)?;
                    if name == "underline" && body.trim().is_empty() {
                        return Some("_".repeat(width(&body)).into());
                    }
                    return Some(
                        if body.chars().count() == 1 && !body.trim().is_empty() {
                            format!("{body}{mark}")
                        } else {
                            format!("{name}({body})")
                        }
                        .into(),
                    );
                }
                if let Some((left, right)) = symbols::wrapper(command) {
                    let (body, _) = self.argument(depth)?;
                    return Some(format!("{left}{body}{right}").into());
                }
                let alphabet = symbols::alphabet(command)?;
                let (body, _) = self.argument(depth)?;
                return Some(
                    body.chars()
                        .map(|c| alphabet.styled(c))
                        .collect::<String>()
                        .into(),
                );
            }
        };
        Some(Cow::Borrowed(symbol))
    }
}

fn command_at(source: &str) -> Option<&str> {
    let rest = source.strip_prefix('\\')?;
    let len = rest.bytes().take_while(u8::is_ascii_alphabetic).count();
    (len > 0).then(|| &rest[..len])
}

const fn script_map<const N: usize>(keys: &[u8; N], values: [char; N]) -> [char; 128] {
    let mut table = ['\0'; 128];
    let mut i = 0;
    while i < N {
        table[keys[i] as usize] = values[i];
        i += 1;
    }
    table
}

fn push_display_literal(out: &mut String, literal: &str, next: Option<char>) {
    let mut chars = literal.chars().peekable();
    while let Some(c) = chars.next() {
        if !matches!(c, '+' | '-' | '=') {
            out.push(c);
            continue;
        }
        let right = chars.peek().copied().or(next);
        let exponent_sign = c != '='
            && right.is_some_and(|d| d.is_ascii_digit())
            && out
                .strip_suffix(['e', 'E'])
                .is_some_and(|prefix| prefix.ends_with(|d: char| d.is_ascii_digit()));
        if !exponent_sign
            && out.ends_with(|left: char| left.is_alphanumeric() || ")]}⟩⟧|‖∞".contains(left))
            && right.is_some_and(|c| c.is_alphanumeric() || "([{\\|".contains(c))
        {
            out.push(' ');
            out.push(if c == '-' { '−' } else { c });
            out.push(' ');
        } else {
            out.push(c);
        }
    }
}

fn push_script(out: &mut String, marker: char, body: &str, next: Option<char>) {
    const SUPERSCRIPT: [char; 128] = script_map(
        b"0123456789+-=()abcdefghijklmnoprstuvwxyzABDEGHIJKLMNOPRTUVW",
        [
            '⁰', '¹', '²', '³', '⁴', '⁵', '⁶', '⁷', '⁸', '⁹', '⁺', '⁻', '⁼', '⁽', '⁾', 'ᵃ', 'ᵇ',
            'ᶜ', 'ᵈ', 'ᵉ', 'ᶠ', 'ᵍ', 'ʰ', 'ⁱ', 'ʲ', 'ᵏ', 'ˡ', 'ᵐ', 'ⁿ', 'ᵒ', 'ᵖ', 'ʳ', 'ˢ', 'ᵗ',
            'ᵘ', 'ᵛ', 'ʷ', 'ˣ', 'ʸ', 'ᶻ', 'ᴬ', 'ᴮ', 'ᴰ', 'ᴱ', 'ᴳ', 'ᴴ', 'ᴵ', 'ᴶ', 'ᴷ', 'ᴸ', 'ᴹ',
            'ᴺ', 'ᴼ', 'ᴾ', 'ᴿ', 'ᵀ', 'ᵁ', 'ⱽ', 'ᵂ',
        ],
    );
    const SUBSCRIPT: [char; 128] = script_map(
        b"0123456789+-=()aehijklmnoprstuvx",
        [
            '₀', '₁', '₂', '₃', '₄', '₅', '₆', '₇', '₈', '₉', '₊', '₋', '₌', '₍', '₎', 'ₐ', 'ₑ',
            'ₕ', 'ᵢ', 'ⱼ', 'ₖ', 'ₗ', 'ₘ', 'ₙ', 'ₒ', 'ₚ', 'ᵣ', 'ₛ', 'ₜ', 'ᵤ', 'ᵥ', 'ₓ',
        ],
    );
    if marker == '^' && body.chars().all(|c| matches!(c, '*' | '∗')) {
        out.extend(body.chars().map(|_| '*'));
        return;
    }
    let map = if marker == '^' {
        &SUPERSCRIPT
    } else {
        &SUBSCRIPT
    };
    let start = out.len();
    for c in body.chars() {
        let ch = match (marker, c) {
            ('^', '−') => '⁻',
            ('_', '−') => '₋',
            ('^', '∘' | '°') => '°',
            ('^', '′' | '″' | '‴' | '†' | '‡') => c,
            ('^', 'α') => 'ᵅ',
            ('^', 'β') => 'ᵝ',
            ('^', 'γ') => 'ᵞ',
            ('^', 'δ') => 'ᵟ',
            ('^', 'θ') => 'ᶿ',
            ('^', 'ι') => 'ᶥ',
            ('^', 'φ') => 'ᵠ',
            ('^', 'χ') => 'ᵡ',
            ('_', 'β') => 'ᵦ',
            ('_', 'γ') => 'ᵧ',
            ('_', 'ρ') => 'ᵨ',
            ('_', 'φ') => 'ᵩ',
            ('_', 'χ') => 'ᵪ',
            _ => u8::try_from(c)
                .ok()
                .and_then(|b| map.get(usize::from(b)))
                .copied()
                .unwrap_or('\0'),
        };
        if ch == '\0' {
            out.truncate(start);
            out.push(marker);
            if marker == '_'
                && body.chars().all(char::is_alphanumeric)
                && !next.is_some_and(|c| c.is_alphanumeric() || c == '\\')
            {
                out.push_str(body);
                return;
            }
            out.push('(');
            out.push_str(body);
            out.push(')');
            return;
        }
        out.push(ch);
    }
}

impl<'a> Math<'a> {
    fn delimiter(&mut self) -> Option<&'static str> {
        self.skip_space();
        let rest = &self.source[self.pos..];
        if let Some(cmd) = command_at(rest) {
            self.pos += 1 + cmd.len();
            return match cmd {
                "lbrace" | "rbrace" | "langle" | "rangle" | "lceil" | "rceil" | "lfloor"
                | "rfloor" | "vert" | "Vert" | "lVert" | "rVert" | "lvert" | "rvert" | "lbrack"
                | "rbrack" | "lparen" | "rparen" | "llbracket" | "rrbracket" | "lgroup"
                | "rgroup" | "backslash" | "uparrow" | "downarrow" | "updownarrow" | "Uparrow"
                | "Downarrow" | "Updownarrow" | "mid" | "parallel" => symbol(cmd),
                _ => None,
            };
        }
        Some(match self.take()? {
            '<' => "⟨",
            '>' => "⟩",
            '(' => "(",
            ')' => ")",
            '[' => "[",
            ']' => "]",
            '|' => "|",
            '/' => "/",
            '.' => "",
            '\\' => match self.take()? {
                '{' => "{",
                '}' => "}",
                '|' => "‖",
                _ => return None,
            },
            _ => return None,
        })
    }

    fn grid(&mut self, depth: usize) -> Option<Grid<'a>> {
        self.skip_space();
        let rest = self.source[self.pos..].strip_prefix('{')?;
        let (env, _) = rest.split_once('}')?;
        let (left, right) = match env {
            "array" | "smallmatrix" | "matrix" | "aligned" | "align" | "align*" | "split"
            | "gathered" | "gather" | "gather*" | "equation" | "equation*" => ("", ""),
            "pmatrix" => ("(", ")"),
            "Bmatrix" => ("{", "}"),
            "bmatrix" => ("[", "]"),
            "vmatrix" => ("|", "|"),
            "Vmatrix" => ("‖", "‖"),
            "cases" => ("{", ""),
            _ => return None,
        };
        self.pos += env.len() + 2;
        if env == "array" {
            self.skip_space();
            let (columns, _) = self.source[self.pos..].strip_prefix('{')?.split_once('}')?;
            if columns.trim().is_empty() || !columns.chars().all(|c| "lcr ".contains(c)) {
                return None;
            }
            self.pos += columns.len() + 2;
        }
        let end = format!(r"\end{{{env}}}");
        let mut rows = Vec::new();
        let mut row = Vec::new();
        loop {
            self.skip_space();
            let (cell, _) = self.sequence(depth, Stop::Cell)?;
            row.push(Clean::new(&cell).replace('\n', " "));
            let rest = &self.source[self.pos..];
            if rest.starts_with('&') {
                self.pos += 1;
            } else if rest.starts_with(r"\\") {
                self.pos += 2;
                rows.push(std::mem::take(&mut row));
                self.skip_space();
                if self.source[self.pos..].starts_with(&end) {
                    self.pos += end.len();
                    break;
                }
            } else if rest.starts_with(&end) {
                self.pos += end.len();
                rows.push(row);
                break;
            } else {
                return None;
            }
        }
        Some(Grid {
            env,
            left,
            right,
            rows,
        })
    }
}

struct Grid<'a> {
    env: &'a str,
    left: &'static str,
    right: &'static str,
    rows: Vec<Vec<String>>,
}

impl Grid<'_> {
    fn compact(&self) -> String {
        let join = if matches!(
            self.env,
            "array" | "aligned" | "cases" | "align" | "align*" | "split"
        ) {
            " "
        } else {
            ", "
        };
        let (left, right) = if matches!(self.env, "matrix" | "smallmatrix") {
            ("[", "]")
        } else {
            (self.left, self.right)
        };
        let mut out = String::from(left);
        for (i, row) in self.rows.iter().enumerate() {
            if i != 0 {
                out.push_str("; ");
            }
            for (j, cell) in row.iter().enumerate() {
                if j != 0 {
                    out.push_str(join);
                }
                out.push_str(cell);
            }
        }
        out.push_str(right);
        out
    }

    fn aligned(&self, prefix: &str, suffix: &str) -> Option<String> {
        let mut widths = Vec::new();
        for row in &self.rows {
            widths.resize(widths.len().max(row.len()), 0);
            for (w, cell) in widths.iter_mut().zip(row) {
                *w = (*w).max(width(cell));
            }
        }
        let prefix_width = width(prefix);
        let row_width = prefix_width + widths.iter().sum::<usize>() + 2 * widths.len() + 2;
        if row_width * self.rows.len() > MAX_BYTES {
            return None;
        }
        let mut out = String::new();
        for (i, row) in self.rows.iter().enumerate() {
            if i != 0 {
                out.push('\n');
            }
            let middle = i == self.rows.len() / 2;
            if middle {
                out.push_str(prefix);
            } else {
                out.extend(std::iter::repeat_n(' ', prefix_width));
            }
            let brackets = match (self.env, self.rows.len()) {
                (_, 1) => (self.left, self.right),
                ("pmatrix", _) if i == 0 => ("⎛", "⎞"),
                ("pmatrix", _) if i + 1 == self.rows.len() => ("⎝", "⎠"),
                ("pmatrix", _) => ("⎜", "⎟"),
                ("bmatrix", _) if i == 0 => ("⎡", "⎤"),
                ("bmatrix", _) if i + 1 == self.rows.len() => ("⎣", "⎦"),
                ("bmatrix", _) => ("⎢", "⎥"),
                ("Bmatrix", _) if i == 0 => ("⎧", "⎫"),
                ("Bmatrix", _) if i + 1 == self.rows.len() => ("⎩", "⎭"),
                ("Bmatrix", _) if middle => ("⎨", "⎬"),
                ("Bmatrix", _) => ("⎪", "⎪"),
                ("cases", _) if i == 0 => ("⎧", ""),
                ("cases", _) if i + 1 == self.rows.len() => ("⎩", ""),
                ("cases", _) if middle => ("⎨", ""),
                ("cases", _) => ("⎪", ""),
                _ => (self.left, self.right),
            };
            out.push_str(brackets.0);
            for (j, w) in widths.iter().enumerate() {
                if j > 0 {
                    out.push_str("  ");
                }
                let cell = row.get(j).map_or("", String::as_str);
                out.push_str(cell);
                if !brackets.1.is_empty() || j + 1 < widths.len() {
                    out.extend(std::iter::repeat_n(' ', w - width(cell)));
                }
            }
            out.push_str(brackets.1);
            if middle {
                out.push_str(suffix);
            }
        }
        Some(out)
    }
}

pub(super) fn display_grid(source: &str) -> Option<(Clean, Clean)> {
    let source = source.trim();
    if !valid_source(source) {
        return None;
    }
    let (prefix, rest) = source.split_once(r"\begin{")?;
    if !prefix.trim().is_empty() && !prefix.trim_end().ends_with(['=', '+', '-', '≈']) {
        return None;
    }
    let mut before = Math {
        source: prefix,
        display: false,
        pos: 0,
    };
    let (prefix, _) = before.sequence(0, Stop::End)?;
    let mut parser = Math {
        source,
        pos: source.len() - rest.len() - 1,
        display: false,
    };
    let grid = parser.grid(1)?;
    let suffix = &source[parser.pos..];
    if suffix.contains(r"\begin")
        || (!suffix.trim().is_empty() && !suffix.trim_start().starts_with(['=', '+', '-']))
    {
        return None;
    }
    let (suffix, _) = parser.sequence(0, Stop::End)?;
    if prefix.contains('\n') || suffix.contains('\n') {
        return None;
    }
    let lines = grid.aligned(&prefix, &suffix)?;
    Some((
        Clean::new(&format!("{prefix}{}{suffix}", grid.compact())),
        Clean::new(&lines),
    ))
}
