use std::borrow::Cow;

use crate::tui::text::{Clean, width};

const MAX_BYTES: usize = 16 * 1024;
const MAX_DEPTH: usize = 16;

pub(super) fn present(source: &str) -> Clean {
    if !valid_source(source) {
        return Clean::new(source);
    }
    let mut parser = Math { source, pos: 0 };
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
}

impl Stop {
    fn at_boundary(self, rest: &str) -> bool {
        match self {
            Self::Cell => {
                rest.starts_with('&') || rest.starts_with(r"\\") || rest.starts_with(r"\end{")
            }
            Self::Right => command_at(rest) == Some("right"),
            _ => false,
        }
    }
}

struct Math<'a> {
    source: &'a str,
    pos: usize,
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
        self.group(depth)
    }

    fn text_argument(&mut self, depth: usize, roman: bool) -> Option<Cow<'a, str>> {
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
                '\\' if !roman => {
                    let escaped = self.take()?;
                    if !matches!(escaped, '_' | '%' | '#' | '$' | '&' | '{' | '}') {
                        return None;
                    }
                    let output = output.get_or_insert_with(String::new);
                    output.push_str(&self.source[segment..at]);
                    output.push(escaped);
                    segment = self.pos;
                }
                c if roman && !(c.is_alphanumeric() || c.is_whitespace()) => return None,
                '{' | '\\' | '_' | '^' | '$' | '%' | '#' | '&' => return None,
                _ => {}
            }
        }
    }

    fn sequence(&mut self, depth: usize, stop: Stop) -> Option<(String, bool)> {
        if depth > MAX_DEPTH {
            return None;
        }
        let sequence_start = self.pos;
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
                    let body = if self.peek() == Some('{') {
                        Cow::Owned(self.group(depth + 1)?.0)
                    } else {
                        if self
                            .peek()
                            .is_none_or(|c| c.is_whitespace() || "+-=*/".contains(c))
                        {
                            return None;
                        }
                        self.atom(depth + 1)?
                    };
                    if body.is_empty() {
                        return None;
                    }
                    push_script(&mut out, c, &body);
                    continue;
                }
                '\\' => {
                    let start = self.pos;
                    let command = command_at(rest);
                    let fraction = matches!(command, Some("frac" | "tfrac" | "dfrac"));
                    self.pos += 1;
                    let atom = self.command(depth + 1, command)?;
                    let adjacent = fraction && {
                        let previous = self.source[sequence_start..start]
                            .chars()
                            .rev()
                            .find(|c| !c.is_whitespace());
                        let rest = self.source[self.pos..].trim_start();
                        previous.is_some_and(|c| !"+-=([{,<>".contains(c))
                            || (!stop.at_boundary(rest)
                                && rest
                                    .chars()
                                    .next()
                                    .is_some_and(|c| !"+-=)]},<>".contains(c)))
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
                        || matches!(command, Some("sqrt" | "mathbb"));
                }
                _ => {
                    if depth == MAX_DEPTH {
                        return None;
                    }
                    let literal = self.literal_run()?;
                    out.push_str(literal);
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

    fn literal_run(&mut self) -> Option<&'a str> {
        let rest = &self.source[self.pos..];
        let len = rest
            .bytes()
            .take_while(|b| {
                !matches!(
                    b,
                    b'\\' | b'{' | b'}' | b'^' | b'_' | b'&' | b'#' | b'%' | b'$'
                )
            })
            .count();
        if len == 0 {
            return None;
        }
        self.pos += len;
        Some(&rest[..len])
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
            "sin" | "cos" | "tan" | "cot" | "sec" | "csc" | "arcsin" | "arccos" | "arctan"
            | "sinh" | "cosh" | "tanh" | "ln" | "log" | "exp" | "lim" | "min" | "max" | "sup"
            | "inf" | "det" | "dim" | "gcd" | "ker" | "arg" => command,
            "quad" => " ",
            "qquad" => "  ",
            "left" => {
                let left = self.delimiter()?;
                let (body, _) = self.sequence(depth, Stop::Right)?;
                self.pos += r"\right".len();
                return Some(format!("{left}{body}{}", self.delimiter()?).into());
            }
            "begin" => return Some(self.grid(depth)?.compact().into()),
            "dot" | "ddot" | "hat" | "widehat" | "bar" | "overline" | "vec" | "tilde"
            | "widetilde" => {
                self.skip_space();
                let body = if self.peek() == Some('{') {
                    self.argument(depth)?.0
                } else {
                    self.atom(depth + 1)?.into_owned()
                };
                let (name, mark) = match command {
                    "dot" => ("dot", '\u{307}'),
                    "ddot" => ("ddot", '\u{308}'),
                    "hat" | "widehat" => ("hat", '\u{302}'),
                    "bar" | "overline" => ("bar", '\u{304}'),
                    "vec" => ("vec", '\u{20d7}'),
                    _ => ("tilde", '\u{303}'),
                };
                return Some(
                    if body.chars().count() == 1 && !body.trim().is_empty() {
                        format!("{body}{mark}")
                    } else {
                        format!("{name}({body})")
                    }
                    .into(),
                );
            }
            "frac" | "tfrac" | "dfrac" => {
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
                return Some(Cow::Owned(fraction));
            }
            "sqrt" => {
                let (body, _) = self.argument(depth + 1)?;
                if body.is_empty() {
                    return None;
                }
                return Some(Cow::Owned(format!("√({body})")));
            }
            "text" | "mathrm" | "operatorname" => {
                let body = self.text_argument(depth + 1, command != "text")?;
                if command != "operatorname"
                    && self.source[self.pos..]
                        .trim_start_matches(char::is_whitespace)
                        .starts_with(['^', '_'])
                {
                    return None;
                }
                return Some(body);
            }
            "mathbb" => {
                self.skip_space();
                if self.take()? != '{' {
                    return None;
                }
                let letter = self.take()?;
                if self.take()? != '}' {
                    return None;
                }
                return Some(Cow::Borrowed(match letter {
                    'N' => "ℕ",
                    'Z' => "ℤ",
                    'Q' => "ℚ",
                    'R' => "ℝ",
                    'C' => "ℂ",
                    _ => return None,
                }));
            }
            _ => symbol(command)?,
        };
        Some(Cow::Borrowed(symbol))
    }
}

fn command_at(source: &str) -> Option<&str> {
    let rest = source.strip_prefix('\\')?;
    let len = rest.bytes().take_while(u8::is_ascii_alphabetic).count();
    (len > 0).then(|| &rest[..len])
}

fn symbol(command: &str) -> Option<&'static str> {
    Some(match command {
        "div" => "÷",
        "times" => "×",
        "cdot" => "·",
        "dots" | "ldots" => "…",
        "cdots" => "⋯",
        "vdots" => "⋮",
        "ddots" => "⋱",
        "pm" => "±",
        "mp" => "∓",
        "le" | "leq" => "≤",
        "ge" | "geq" => "≥",
        "ne" | "neq" => "≠",
        "approx" => "≈",
        "equiv" => "≡",
        "in" => "∈",
        "notin" => "∉",
        "subset" => "⊂",
        "subseteq" => "⊆",
        "cup" => "∪",
        "cap" => "∩",
        "emptyset" => "∅",
        "to" | "rightarrow" => "→",
        "leftarrow" | "gets" => "←",
        "leftrightarrow" => "↔",
        "Rightarrow" | "implies" => "⇒",
        "infty" => "∞",
        "sum" => "∑",
        "prod" => "∏",
        "int" => "∫",
        "alpha" => "α",
        "beta" => "β",
        "gamma" => "γ",
        "delta" => "δ",
        "epsilon" => "ϵ",
        "theta" => "θ",
        "lambda" => "λ",
        "mu" => "μ",
        "pi" => "π",
        "rho" => "ρ",
        "sigma" => "σ",
        "tau" => "τ",
        "phi" => "ϕ",
        "omega" => "ω",
        "Gamma" => "Γ",
        "Delta" => "Δ",
        "Theta" => "Θ",
        "Lambda" => "Λ",
        "Pi" => "Π",
        "Sigma" => "Σ",
        "Phi" => "Φ",
        "Omega" => "Ω",
        "partial" => "∂",
        "nabla" => "∇",
        "forall" => "∀",
        "exists" => "∃",
        "nexists" => "∄",
        "subsetneq" => "⊊",
        "supset" => "⊃",
        "supseteq" => "⊇",
        "otimes" => "⊗",
        "oplus" => "⊕",
        "land" => "∧",
        "lor" => "∨",
        "neg" => "¬",
        "propto" => "∝",
        "sim" => "∼",
        "simeq" => "≃",
        "cong" => "≅",
        "ll" => "≪",
        "gg" => "≫",
        "mapsto" => "↦",
        "uparrow" => "↑",
        "downarrow" => "↓",
        "Leftarrow" => "⇐",
        "Leftrightarrow" | "iff" => "⇔",
        "oint" => "∮",
        "iint" => "∬",
        "bigcup" => "⋃",
        "bigcap" => "⋂",
        "perp" => "⊥",
        "parallel" => "∥",
        "setminus" => "∖",
        "zeta" => "ζ",
        "eta" => "η",
        "iota" => "ι",
        "kappa" => "κ",
        "nu" => "ν",
        "xi" => "ξ",
        "upsilon" => "υ",
        "chi" => "χ",
        "psi" => "ψ",
        "Xi" => "Ξ",
        "Upsilon" => "Υ",
        "Psi" => "Ψ",
        "varepsilon" => "ε",
        "vartheta" => "ϑ",
        "varpi" => "ϖ",
        "varrho" => "ϱ",
        "varsigma" => "ς",
        "varphi" => "φ",
        "varkappa" => "ϰ",
        "langle" => "⟨",
        "rangle" => "⟩",
        "lceil" => "⌈",
        "rceil" => "⌉",
        "lfloor" => "⌊",
        "rfloor" => "⌋",
        "vert" | "lvert" | "rvert" => "|",
        "Vert" | "lVert" | "rVert" => "‖",
        _ => return None,
    })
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

fn push_script(out: &mut String, marker: char, body: &str) {
    const SUPERSCRIPT: [char; 128] = script_map(
        b"0123456789+-=()abcdefghijklmnoprstuvwxyz",
        [
            '⁰', '¹', '²', '³', '⁴', '⁵', '⁶', '⁷', '⁸', '⁹', '⁺', '⁻', '⁼', '⁽', '⁾', 'ᵃ', 'ᵇ',
            'ᶜ', 'ᵈ', 'ᵉ', 'ᶠ', 'ᵍ', 'ʰ', 'ⁱ', 'ʲ', 'ᵏ', 'ˡ', 'ᵐ', 'ⁿ', 'ᵒ', 'ᵖ', 'ʳ', 'ˢ', 'ᵗ',
            'ᵘ', 'ᵛ', 'ʷ', 'ˣ', 'ʸ', 'ᶻ',
        ],
    );
    const SUBSCRIPT: [char; 128] = script_map(
        b"0123456789+-=()aehijklmnoprstuvx",
        [
            '₀', '₁', '₂', '₃', '₄', '₅', '₆', '₇', '₈', '₉', '₊', '₋', '₌', '₍', '₎', 'ₐ', 'ₑ',
            'ₕ', 'ᵢ', 'ⱼ', 'ₖ', 'ₗ', 'ₘ', 'ₙ', 'ₒ', 'ₚ', 'ᵣ', 'ₛ', 'ₜ', 'ᵤ', 'ᵥ', 'ₓ',
        ],
    );
    let map = if marker == '^' {
        &SUPERSCRIPT
    } else {
        &SUBSCRIPT
    };
    let start = out.len();
    for byte in body.bytes() {
        if let Some(&ch) = map.get(usize::from(byte))
            && ch != '\0'
        {
            out.push(ch);
        } else {
            out.truncate(start);
            out.push(marker);
            out.push('(');
            out.push_str(body);
            out.push(')');
            return;
        }
    }
}

impl<'a> Math<'a> {
    fn delimiter(&mut self) -> Option<&'static str> {
        self.skip_space();
        let rest = &self.source[self.pos..];
        if let Some(cmd) = command_at(rest) {
            self.pos += 1 + cmd.len();
            self.skip_space();
            return match cmd {
                "lbrace" => Some("{"),
                "rbrace" => Some("}"),
                "langle" | "rangle" | "lceil" | "rceil" | "lfloor" | "rfloor" | "vert" | "Vert"
                | "lVert" | "rVert" | "lvert" | "rvert" => symbol(cmd),
                _ => None,
            };
        }
        Some(match self.take()? {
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
            "matrix" | "aligned" => ("", ""),
            "pmatrix" => ("(", ")"),
            "bmatrix" => ("[", "]"),
            "vmatrix" => ("|", "|"),
            "Vmatrix" => ("‖", "‖"),
            "cases" => ("{", ""),
            _ => return None,
        };
        self.pos += env.len() + 2;
        let end = format!(r"\end{{{env}}}");
        let mut rows = Vec::new();
        let mut row = Vec::new();
        loop {
            let (cell, _) = self.sequence(depth, Stop::Cell)?;
            row.push(Clean::new(cell.trim()).replace('\n', " "));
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
        let join = if matches!(self.env, "aligned" | "cases") {
            " "
        } else {
            ", "
        };
        let (left, right) = if self.env == "matrix" {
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
                ("cases", _) if i == 0 => ("⎧", ""),
                ("cases", _) if i + 1 == self.rows.len() => ("⎩", ""),
                ("cases", _) if i == self.rows.len() / 2 => ("⎨", ""),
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
        pos: 0,
    };
    let (prefix, _) = before.sequence(0, Stop::End)?;
    let mut parser = Math {
        source,
        pos: source.len() - rest.len() - 1,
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
