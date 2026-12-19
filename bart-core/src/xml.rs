use std::borrow::Cow;

fn escape(input: &str) -> Cow<'_, str> {
    let mut output = String::new();
    let mut start = 0;
    for (i, c) in input.char_indices() {
        let escaped = match c {
            '&' => "&amp;",
            '<' => "&lt;",
            '>' => "&gt;",
            '\r' => "&#13;",
            '\t' | '\n' => continue,
            '\0'..='\u{1f}' | '\u{fffe}' | '\u{ffff}' => "�",
            _ => continue,
        };
        output.push_str(&input[start..i]);
        output.push_str(escaped);
        start = i + c.len_utf8();
    }
    if start == 0 {
        return Cow::Borrowed(input);
    }
    output.push_str(&input[start..]);
    Cow::Owned(output)
}

pub(crate) fn attr(input: &str) -> String {
    escape(input)
        .replace('"', "&quot;")
        .replace('\n', "&#10;")
        .replace('\t', "&#9;")
}

pub(crate) fn text(value: impl AsRef<str>) -> String {
    escape(value.as_ref()).replace('\n', "&#10;")
}

pub(crate) const EXCERPT_OVERHEAD: usize = "<head></head>\n<tail></tail>".len();

pub(crate) fn excerpts(head: &str, tail: &str) -> String {
    format!("<head>{head}</head>\n<tail>{tail}</tail>")
}

pub(crate) fn line(tag: &'static str, value: impl AsRef<str>) -> String {
    let body = text(value);
    if body.is_empty() {
        format!("<{tag}/>")
    } else {
        format!("<{tag}>{body}</{tag}>")
    }
}
