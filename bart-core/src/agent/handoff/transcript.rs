use std::{borrow::Cow, fmt::Write as _, ops::Range};

use crate::history::{Checkpoint, Content, Media, Message, ToolResult};

const KEEP: u64 = 8192;
const USERS: u64 = 1536;
const OUTPUT: usize = 1_250;
const CLIP: usize = 2_000;

#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
enum Form {
    Recent,
    Full,
    Clipped,
    NoOutputs,
    UserOnly,
    Omit,
}

fn clip(text: &str, limit: usize) -> Cow<'_, str> {
    if text.len() <= limit || text.chars().nth(limit).is_none() {
        return text.into();
    }
    let keep = limit.saturating_sub(crate::xml::EXCERPT_OVERHEAD);
    let head = keep / 2;
    let tail = keep - head;
    let end = text.char_indices().nth(head).map_or(0, |(i, _)| i);
    let start = text
        .char_indices()
        .rev()
        .nth(tail.saturating_sub(1))
        .map_or(text.len(), |(i, _)| i);
    crate::xml::excerpts(&text[..end], &text[start..]).into()
}

fn media(text: &mut String, file: &Media) {
    let _ = writeln!(
        text,
        r#"<media ref="bart.media[{}]" type="{}"/>"#,
        file.number,
        crate::xml::attr(&file.media_type)
    );
}

fn output(text: &mut String, result: &ToolResult, form: Form) {
    text.push_str("<result");
    if result.is_error {
        text.push_str(r#" failed="true""#);
    }
    if let Some(cell) = result.cell {
        let _ = write!(text, r#" ref="bart.cells[{cell}]"#);
        if result
            .saved
            .as_ref()
            .is_some_and(crate::history::SavedArtifact::is_complete)
        {
            text.push_str(".output");
        }
        text.push('"');
    }
    let body = &result.output;
    let limit = match form {
        Form::Recent => OUTPUT,
        Form::Clipped => CLIP,
        Form::NoOutputs => 0,
        _ => usize::MAX,
    };
    let excerpt = if limit == 0 {
        Cow::Borrowed("")
    } else {
        clip(body, limit)
    };
    if excerpt.len() < body.len() {
        if !result.jobs.is_empty() {
            text.push_str(r#" jobs=""#);
            for (index, job) in result.jobs.iter().enumerate() {
                if index > 0 {
                    text.push(' ');
                }
                let _ = write!(text, "{job}");
            }
            text.push('"');
        }
        if limit == 0 {
            text.push_str(r#" omitted="true""#);
        }
    }
    if excerpt.is_empty() {
        text.push_str("/>\n");
    } else {
        text.push('>');
        text.push_str(&excerpt);
        text.push_str("</result>\n");
    }
    for file in &result.generated {
        media(text, file);
    }
}

fn render(messages: &[Message], form: Form) -> String {
    let mut text = String::new();
    for message in messages {
        match message {
            Message::User(user) => {
                let body = if form == Form::UserOnly {
                    clip(user, CLIP)
                } else {
                    user.as_ref().into()
                };
                let _ = writeln!(text, "<user>{body}</user>");
            }
            Message::UserSource(source) if form == Form::UserOnly => {
                let _ = writeln!(text, "{}", source.render(&clip(&source.text, CLIP)));
            }
            _ if form == Form::UserOnly => (),
            Message::UserSource(_) | Message::Notification(_) => {
                let _ = writeln!(text, "{}", message.model_text());
            }
            Message::Assistant(a) => {
                for part in &a.parts {
                    match &part.content {
                        Content::Text(t) if !t.is_empty() => {
                            let _ = writeln!(text, "<assistant>{t}</assistant>");
                        }
                        Content::ToolCall(call) => {
                            let args = call.arguments.wire();
                            let body = if matches!(form, Form::Recent | Form::NoOutputs) {
                                clip(args, CLIP)
                            } else {
                                args.into()
                            };
                            let _ = writeln!(
                                text,
                                r#"<call name="{}">{body}</call>"#,
                                crate::xml::attr(&call.name)
                            );
                        }
                        Content::Media(file) => media(&mut text, file),
                        Content::Text(_) | Content::Reasoning(_) | Content::Other => (),
                    }
                }
            }
            Message::ToolResult(r) => output(&mut text, r, form),
            Message::Media(file) => media(&mut text, file),
            Message::Skill(_)
            | Message::Instruction(_)
            | Message::Swarm(_)
            | Message::Checkpoint(_) => (),
        }
    }
    text.pop();
    if form == Form::UserOnly
        && !text.is_empty()
        && messages.iter().any(|m| matches!(m, Message::Assistant(_)))
    {
        text.push_str("\n<omitted>replies</omitted>");
    }
    text
}

fn cost(text: &str) -> u64 {
    if text.is_empty() {
        0
    } else {
        (crate::history::encoded_len(text) as u64).div_ceil(4) + 1
    }
}

fn steps(history: &[Message]) -> impl DoubleEndedIterator<Item = &[Message]> {
    history.chunk_by(|_, next| {
        matches!(
            next,
            Message::ToolResult(_) | Message::Media(_) | Message::Skill(_) | Message::Swarm(_)
        )
    })
}

pub(super) struct Recent {
    pub(super) start: usize,
    parts: Vec<String>,
    required: usize,
    full: Option<(usize, Range<usize>)>,
    tokens: u64,
}

impl Recent {
    pub(super) fn fit(mut self, history: &[Message], room: u64, optional: bool) -> Option<String> {
        let mut left =
            room.saturating_sub(cost(Checkpoint::RECENT_OPEN) + cost(Checkpoint::RECENT_CLOSE));
        if self.tokens > left
            && let Some((index, span)) = self.full
        {
            self.parts[index] = render(&history[span], Form::Recent);
        }
        let mut count = 0;
        for part in &self.parts {
            let Some(next) = left.checked_sub(cost(part)) else {
                break;
            };
            left = next;
            count += 1;
        }
        if !optional && count < self.required {
            return None;
        }
        self.parts.truncate(count);
        self.parts.reverse();
        Some(self.parts.join("\n\n"))
    }
}

pub(super) fn recent(history: &[Message], original: &[Message], budget: u64) -> Recent {
    let mut room = budget.min(KEEP);
    let mut parts = Vec::new();
    let mut start = history.len();
    let mut latest_tool = true;
    let mut full = None;
    let mut users = Vec::new();
    for group in steps(history).rev().take(3) {
        if matches!(group[0], Message::Checkpoint(_)) {
            break;
        }
        let entry = if latest_tool && group.iter().any(|m| matches!(m, Message::ToolResult(_))) {
            latest_tool = false;
            let entry = render(group, Form::Full);
            if cost(&entry) <= room {
                full = Some((parts.len(), start - group.len()..start));
                entry
            } else {
                render(group, Form::Recent)
            }
        } else {
            render(group, Form::Recent)
        };
        let Some(left) = room.checked_sub(cost(&entry)) else {
            break;
        };
        room = left;
        start -= group.len();
        if !entry.is_empty() {
            parts.push(entry);
        }
        if matches!(group[0], Message::User(_)) {
            users.push(group);
            break;
        }
    }
    let required = parts.len();
    let mut tokens = budget.min(KEEP) - room;
    let mut spare = USERS.min(budget - tokens);
    let mut current = history
        .iter()
        .filter(|m| matches!(m, Message::User(_)))
        .count()
        .max(1);
    let completed = super::boundary(original).unwrap_or_default();
    for group in steps(&original[..completed]).rev() {
        let Message::User(user) = &group[0] else {
            continue;
        };
        if current == 0 {
            spare = spare.min(512);
        } else {
            current -= 1;
        }
        if users.contains(&group) {
            continue;
        }
        let media = render(&group[1..], Form::Full);
        let allowance = spare.saturating_sub(cost(&media) + 16);
        if allowance < 32 {
            break;
        }
        let body = if user.len() as u64 <= allowance * 4 && cost(user) <= allowance {
            Cow::Borrowed(user.as_ref())
        } else {
            clip(user, usize::try_from(allowance).unwrap_or(CLIP))
        };
        let excerpt = format!("<historical-user>{body}{media}</historical-user>");
        let size = cost(&excerpt);
        let Some(left) = spare.checked_sub(size) else {
            break;
        };
        spare = left;
        tokens += size;
        parts.push(excerpt);
        if matches!(body, Cow::Owned(_)) {
            break;
        }
        users.push(group);
    }
    if !history[..start]
        .iter()
        .any(|m| matches!(m, Message::Assistant(_) | Message::Checkpoint(_)))
    {
        start = history.len();
    }
    Recent {
        start,
        parts,
        required,
        full,
        tokens,
    }
}

struct Step {
    span: Range<usize>,
    text: String,
    tokens: u64,
    tried: Form,
}

fn shorten(group: &mut [Step], history: &[Message], form: Form, last: usize) -> u64 {
    let [first, rest @ ..] = group else {
        return 0;
    };
    if first.tried >= form {
        return 0;
    }
    let end = rest.last().map_or(first.span.end, |s| s.span.end);
    let messages = &history[first.span.start..end];
    let text = match form {
        Form::Omit if end == last => return 0,
        Form::Omit => String::new(),
        Form::UserOnly if !matches!(messages.first(), Some(Message::User(_))) => return 0,
        Form::Clipped | Form::NoOutputs
            if !messages.iter().any(|m| matches!(m, Message::ToolResult(_))) =>
        {
            return 0;
        }
        _ => render(messages, form),
    };
    first.tried = form;
    let previous = first.tokens + rest.iter().map(|s| s.tokens).sum::<u64>();
    let tokens = cost(&text);
    if tokens >= previous {
        return 0;
    }
    first.tokens = tokens;
    first.text = text;
    for step in rest {
        step.text = String::new();
        step.tokens = 0;
        step.tried = form;
    }
    previous - tokens
}

pub(super) struct Transcript {
    lead: String,
    steps: Vec<Step>,
    tokens: u64,
    omitted: usize,
}

impl Transcript {
    pub(super) fn new(history: &[Message]) -> Self {
        let mut lead = String::new();
        let mut parts = Vec::new();
        let mut offset = 0;
        for group in steps(history) {
            let span = offset..offset + group.len();
            offset = span.end;
            let text = match &group[0] {
                Message::Checkpoint(c) => {
                    let _ = writeln!(
                        lead,
                        "<summary history=\"bart.history[{}]\">\n{}\n</summary>",
                        c.archive, c.summary
                    );
                    c.recent.to_string()
                }
                Message::Instruction(t) => {
                    let _ = writeln!(lead, "{t}");
                    continue;
                }
                _ => render(group, Form::Full),
            };
            if !text.is_empty() {
                parts.push(Step {
                    span,
                    tokens: cost(&text),
                    text,
                    tried: Form::Full,
                });
            }
        }
        let tokens = cost(&lead) + parts.iter().map(|s| s.tokens).sum::<u64>();
        Self {
            lead,
            steps: parts,
            tokens,
            omitted: 0,
        }
    }

    pub(super) fn fit(&mut self, history: &[Message], room: u64) -> Option<String> {
        if self.tokens == 0 {
            return None;
        }
        let last = self.steps.last().map_or(0, |s| s.span.end);
        let note = |n| format!("<omitted sections=\"{n}\"/>\n");
        let count = self.steps.len();
        for form in [Form::Clipped, Form::NoOutputs, Form::UserOnly, Form::Omit] {
            if self.tokens <= room {
                break;
            }
            let whole_exchange = matches!(form, Form::UserOnly | Form::Omit);
            for group in self.steps.chunk_by_mut(|a, b| {
                whole_exchange
                    && !matches!(history[a.span.start], Message::Checkpoint(_))
                    && !matches!(history[b.span.start], Message::User(_))
            }) {
                let saved = shorten(group, history, form, last);
                self.tokens -= saved;
                if form == Form::Omit && saved > 0 {
                    if self.omitted == 0 {
                        self.tokens += cost(&note(count));
                    }
                    self.omitted += 1;
                }
                if self.tokens <= room {
                    break;
                }
            }
        }
        if self.tokens > room {
            return None;
        }
        let mut text = self.lead.clone();
        if self.omitted > 0 {
            text.push_str(&note(self.omitted));
        }
        for step in &self.steps {
            if !step.text.is_empty() {
                text.push_str(&step.text);
                text.push('\n');
            }
        }
        Some(text)
    }
}
