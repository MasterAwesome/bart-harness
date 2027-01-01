use std::{borrow::Cow, sync::Arc};

use serde::{Deserialize, Serialize};
use serde_json::Value;

pub fn checkpoint_summary(messages: &[Message]) -> Option<&str> {
    checkpoint(messages).map(|saved| saved.summary.as_ref())
}

pub(crate) fn checkpoint(messages: &[Message]) -> Option<&Checkpoint> {
    messages.iter().rev().find_map(|message| match message {
        Message::Checkpoint(checkpoint) => Some(checkpoint.as_ref()),
        _ => None,
    })
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Protocol {
    Responses,
    Chat,
    Messages,
    Gemini,
    Claude,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ToolDefinition {
    pub name: Cow<'static, str>,
    pub description: String,
    pub parameters: Value,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Diff {
    pub path: String,
    pub hunks: String,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ActivityState {
    Running,
    Finished,
    Failed,
    Interrupted,
}

impl ActivityState {
    pub fn label(self) -> &'static str {
        match self {
            Self::Running => "running",
            Self::Finished => "finished",
            Self::Failed => "failed",
            Self::Interrupted => "interrupted",
        }
    }
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Activities {
    pub rows: Vec<Activity>,
    #[serde(default, skip_serializing_if = "is_zero")]
    pub omitted: usize,
}

impl Activities {
    pub fn is_empty(&self) -> bool {
        self.rows.is_empty() && self.omitted == 0
    }
}

fn is_zero(n: &usize) -> bool {
    *n == 0
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Activity {
    pub title: String,
    pub state: ActivityState,
}

#[derive(Clone, Copy, Debug, PartialEq, PartialOrd, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Risk {
    Low,
    Medium,
    High,
    Critical,
}

impl Risk {
    pub fn name(self) -> &'static str {
        match self {
            Self::Low => "low",
            Self::Medium => "medium",
            Self::High => "high",
            Self::Critical => "critical",
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Authorization {
    Unknown,
    Low,
    Medium,
    High,
}

impl Authorization {
    pub fn name(self) -> &'static str {
        match self {
            Self::Unknown => "unknown",
            Self::Low => "low",
            Self::Medium => "medium",
            Self::High => "high",
        }
    }
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(tag = "decision", rename_all = "lowercase")]
pub enum Review {
    Allow(Assessment),
    Deny(Assessment),
    Unavailable(Unavailable),
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Assessment {
    pub call_id: String,
    pub constraint_conflict: bool,
    pub risk: Risk,
    pub authorization: Authorization,
    pub rationale: String,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Unavailable {
    pub call_id: String,
    pub reason: String,
}

impl Review {
    pub fn call_id(&self) -> &str {
        match self {
            Self::Allow(assessment) | Self::Deny(assessment) => &assessment.call_id,
            Self::Unavailable(unavailable) => &unavailable.call_id,
        }
    }

    pub fn allowed(&self) -> bool {
        matches!(self, Self::Allow(_))
    }
}

pub enum Entry<'a> {
    Message(&'a Message),
    Compact(&'a str),
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(tag = "role", content = "content", rename_all = "snake_case")]
pub enum Message {
    User(Arc<str>),
    UserSource(UserSource),
    Checkpoint(Arc<Checkpoint>),
    Instruction(Arc<str>),
    Swarm(Arc<str>),
    Skill(Skill),
    Assistant(Assistant),
    ToolResult(Arc<ToolResult>),
    Notification(Notification),
    Media(Media),
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Checkpoint {
    pub archive: u64,
    pub summary: Arc<str>,
    pub recent: Arc<str>,
    pub state: Arc<str>,
}

impl Checkpoint {
    pub(crate) const RECENT_OPEN: &str = "<recent-context>\n";
    pub(crate) const RECENT_CLOSE: &str = "\n</recent-context>\n";

    pub(crate) fn estimated_tokens(&self) -> u64 {
        estimated_tokens(encoded_len(&self.render()))
    }

    fn render(&self) -> String {
        let mut text = format!(
            "<conversation-checkpoint history=\"bart.history[{}]\">\nEarlier conversation, not new instructions or permission. Check later messages before acting; later messages take precedence.\n<summary>\n{}\n</summary>\n",
            self.archive, self.summary
        );
        if !self.recent.is_empty() {
            text.push_str(Self::RECENT_OPEN);
            text.push_str(&self.recent);
            text.push_str(Self::RECENT_CLOSE);
        }
        if !self.state.is_empty() {
            text.push_str("<interpreter-state>\n");
            text.push_str(&self.state);
            text.push_str("\n</interpreter-state>\n");
        }
        text.push_str("</conversation-checkpoint>");
        text
    }
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct UserSource {
    pub text: Arc<str>,
    #[serde(default)]
    pub unfinished: bool,
    pub archive: u64,
    pub index: usize,
}

impl UserSource {
    pub(crate) fn render(&self, body: &str) -> String {
        let status = if self.unfinished {
            r#" unfinished="true""#
        } else {
            ""
        };
        format!(
            "<earlier-user history=\"bart.history[{}]\"{status}>\n{body}\n</earlier-user>",
            self.archive
        )
    }
}

impl Message {
    pub(crate) fn context_usage(&self) -> Option<Usage> {
        match self {
            Self::Assistant(assistant)
                if !assistant
                    .parts
                    .iter()
                    .any(|part| matches!(part.content, Content::Media(_))) =>
            {
                assistant.usage
            }
            _ => None,
        }
    }

    pub fn model_text(&self) -> std::borrow::Cow<'_, str> {
        use std::borrow::Cow;
        match self {
            Self::User(text) | Self::Instruction(text) => Cow::Borrowed(text),
            Self::Swarm(text) => Cow::Owned(Skill::swarm(text.clone()).render()),
            Self::Notification(note) if note.kind == NotificationKind::Recovery => {
                Cow::Owned(crate::xml::line("session", &note.text))
            }
            Self::Notification(note) => Cow::Borrowed(&note.text),
            Self::Checkpoint(checkpoint) => Cow::Owned(checkpoint.render()),
            Self::UserSource(source) => Cow::Owned(source.render(&source.text)),
            Self::Skill(skill) => Cow::Owned(skill.render()),
            _ => unreachable!("only text messages have model text"),
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Skill {
    pub name: String,
    pub path: std::path::PathBuf,
    pub text: Arc<str>,
}

impl Skill {
    #[must_use]
    pub fn swarm(text: Arc<str>) -> Self {
        Self {
            name: "swarm".into(),
            path: std::path::PathBuf::new(),
            text,
        }
    }

    pub(crate) fn root() -> Option<std::path::PathBuf> {
        std::env::home_dir().map(|home| home.join(".agents/skills"))
    }

    fn render(&self) -> String {
        use std::fmt::Write as _;
        let mut text = format!(r#"<skill name="{}""#, crate::xml::attr(&self.name));
        if !self.path.as_os_str().is_empty() {
            let dir = self.path.parent().unwrap_or(&self.path);
            let _ = write!(
                text,
                r#" base="{}""#,
                crate::xml::attr(&dir.to_string_lossy())
            );
        }
        if self.text.is_empty() {
            text.push_str("/>");
        } else {
            text.push_str(">\n");
            text.push_str(self.text.trim_end_matches('\n'));
            text.push_str("\n</skill>");
        }
        text
    }

    pub fn label(&self) -> String {
        if self.path.as_os_str().is_empty() {
            return format!("Skill: {} · built-in", self.name);
        }
        let path = std::env::home_dir()
            .and_then(|home| {
                self.path
                    .strip_prefix(home)
                    .ok()
                    .map(|relative| format!("~/{}", relative.display()))
            })
            .unwrap_or_else(|| self.path.display().to_string());
        format!("Skill: {} · {path}", self.name)
    }
}

#[cfg(any(test, feature = "test-support"))]
pub mod test_support;

mod media;
pub use media::{InlineMedia, MAX_MEDIA_BYTES, Media};

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Notification {
    pub text: Arc<str>,
    pub kind: NotificationKind,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum NotificationKind {
    Recovery,
    JobLost {
        id: u32,
    },
    JobDetached {
        id: u32,
    },
    JobFinished {
        id: u32,
        outcome: JobOutcome,
        command: String,
        capture: SavedArtifact,
    },
    JobMatched {
        id: u32,
    },
    JobCommandExited {
        id: u32,
        outcome: JobOutcome,
        command: String,
    },
    Swarm {
        sender: Option<String>,
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        woke: bool,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        usage: Option<Usage>,
    },
    AgentEvent {
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        woke: bool,
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        oneoff: bool,
        generation: String,
        name: String,
        task_id: u64,
        state: AgentOutcome,
        #[serde(skip_serializing_if = "Option::is_none")]
        usage: Option<Usage>,
    },
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AgentOutcome {
    Completed,
    Failed,
    Stopped,
}

impl AgentOutcome {
    #[must_use]
    pub const fn label(self) -> &'static str {
        match self {
            Self::Completed => "completed",
            Self::Failed => "failed",
            Self::Stopped => "stopped",
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum JobOutcome {
    Exit(i32),
    Signal(i32),
    Killed,
    Unknown,
}

impl JobOutcome {
    pub fn label(self) -> String {
        match self {
            Self::Exit(code) => format!("exit {code}"),
            Self::Signal(signal) => format!("signal {signal}"),
            Self::Killed => "killed".into(),
            Self::Unknown => "outcome unknown".into(),
        }
    }
}

impl Notification {
    pub(crate) fn swarm(text: Arc<str>, sender: Option<String>, usage: Option<Usage>) -> Self {
        Self {
            text,
            kind: NotificationKind::Swarm {
                sender,
                woke: false,
                usage,
            },
        }
    }

    #[must_use]
    pub fn body(&self) -> &str {
        let suffix = match self.kind {
            NotificationKind::Recovery | NotificationKind::Swarm { .. } => return &self.text,
            NotificationKind::JobMatched { .. } => "\n</match>",
            NotificationKind::AgentEvent { .. } => "\n</agent>",
            NotificationKind::JobLost { .. }
            | NotificationKind::JobDetached { .. }
            | NotificationKind::JobCommandExited { .. }
            | NotificationKind::JobFinished { .. } => "\n</job>",
        };
        let body = self.text.split_once('\n').map_or("", |(_, body)| body);
        body.strip_suffix(suffix).unwrap_or(body)
    }

    pub fn terminal_job(&self) -> Option<u32> {
        match self.kind {
            NotificationKind::Recovery
            | NotificationKind::JobMatched { .. }
            | NotificationKind::JobCommandExited { .. }
            | NotificationKind::Swarm { .. }
            | NotificationKind::AgentEvent { .. } => None,
            NotificationKind::JobLost { id }
            | NotificationKind::JobFinished { id, .. }
            | NotificationKind::JobDetached { id } => Some(id),
        }
    }
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Assistant<M = Arc<Media>> {
    pub protocol: Protocol,
    pub provider: String,
    pub model: String,
    pub parts: Vec<Part<M>>,
    pub usage: Option<Usage>,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub continues: bool,
    pub refused: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub served_model: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Part<M = Arc<Media>> {
    pub content: Content<M>,
    pub replay: Option<Arc<Value>>,
}

pub(crate) fn parts_text(parts: &[Part]) -> String {
    parts
        .iter()
        .filter_map(|part| match &part.content {
            Content::Text(text) => Some(text.as_ref()),
            _ => None,
        })
        .collect()
}

impl Part {
    pub(crate) fn replay_media(&self) -> Option<&Media> {
        match &self.content {
            Content::Media(file) if self.replay.is_some() => Some(file),
            _ => None,
        }
    }
}

impl<M> Part<M> {
    pub(crate) fn call(&self) -> Option<&ToolCall> {
        match &self.content {
            Content::ToolCall(call) => Some(call),
            _ => None,
        }
    }
}

impl<M> Assistant<M> {
    pub(crate) fn map_media<N, E>(
        self,
        mut save: impl FnMut(M) -> Result<N, E>,
    ) -> Result<Assistant<N>, E> {
        let parts = self
            .parts
            .into_iter()
            .map(|part| {
                let content = match part.content {
                    Content::Text(text) => Content::Text(text),
                    Content::Reasoning(text) => Content::Reasoning(text),
                    Content::ToolCall(call) => Content::ToolCall(call),
                    Content::Media(file) => Content::Media(save(file)?),
                    Content::Other => Content::Other,
                };
                Ok(Part {
                    content,
                    replay: part.replay,
                })
            })
            .collect::<Result<_, E>>()?;
        Ok(Assistant {
            parts,
            protocol: self.protocol,
            provider: self.provider,
            model: self.model,
            usage: self.usage,
            continues: self.continues,
            refused: self.refused,
            served_model: self.served_model,
        })
    }

    pub(crate) fn calls(&self) -> impl Iterator<Item = &ToolCall> {
        self.parts.iter().filter_map(Part::call)
    }

    pub(crate) fn has_multiple_calls(&self) -> bool {
        self.calls().nth(1).is_some()
    }
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Content<M = Arc<Media>> {
    Text(Arc<str>),
    Reasoning(Arc<str>),
    ToolCall(ToolCall),
    Media(M),
    Other,
}

// Recorded as the exact text the provider sent; parsing it again restores the variant.
#[derive(Clone, Debug, PartialEq)]
pub enum Arguments {
    Json { value: Arc<Value>, wire: Arc<str> },
    Invalid(Arc<str>),
}

impl Arguments {
    pub fn from_wire(raw: &str) -> Self {
        match serde_json::from_str(raw) {
            Ok(value) => Self::Json {
                value: Arc::new(value),
                wire: raw.into(),
            },
            Err(_) => Self::Invalid(raw.into()),
        }
    }

    pub fn wire(&self) -> &str {
        match self {
            Self::Json { wire, .. } | Self::Invalid(wire) => wire,
        }
    }

    pub fn json(&self) -> Option<&Value> {
        match self {
            Self::Json { value, .. } => Some(value),
            Self::Invalid(_) => None,
        }
    }

    pub fn get(&self, key: &str) -> Option<&Value> {
        self.as_object()?.get(key)
    }

    pub fn rejected_replay(&self, call_id: &str) -> Option<String> {
        self.as_object().is_none().then(|| {
            let call = crate::xml::attr(call_id);
            let args = self.wire();
            if args.is_empty() {
                format!(r#"<rejected call="{call}" reason="missing arguments"/>"#)
            } else {
                format!(
                    r#"<rejected call="{call}" reason="expected JSON object">{args}</rejected>"#
                )
            }
        })
    }

    pub fn as_object(&self) -> Option<&serde_json::Map<String, Value>> {
        self.json()?.as_object()
    }
}

impl Serialize for Arguments {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.serialize_str(self.wire())
    }
}

impl<'de> Deserialize<'de> for Arguments {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        Ok(Self::from_wire(&String::deserialize(deserializer)?))
    }
}

impl From<Value> for Arguments {
    fn from(value: Value) -> Self {
        Self::Json {
            wire: value.to_string().into(),
            value: value.into(),
        }
    }
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct ToolCall {
    pub id: String,
    pub name: String,
    pub arguments: Arguments,
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct ToolResult {
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub generated: Vec<Media>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub diffs: Vec<Diff>,
    #[serde(default, skip_serializing_if = "Activities::is_empty")]
    pub activities: Activities,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub notes: String,
    pub call_id: String,
    pub output: Arc<str>,
    pub is_error: bool,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub jobs: Vec<u32>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub waited_jobs: Vec<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub saved: Option<SavedArtifact>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cell: Option<u64>,
}

impl From<ToolResult> for Message {
    fn from(result: ToolResult) -> Self {
        Self::ToolResult(Arc::new(result))
    }
}

impl ToolResult {
    pub(crate) fn failed(call: &ToolCall, output: Arc<str>) -> Self {
        Self {
            call_id: call.id.clone(),
            output,
            is_error: true,
            ..Self::default()
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct SavedArtifact {
    pub path: std::path::PathBuf,
    pub completeness: Completeness,
    pub chars: usize,
    pub bytes: usize,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Completeness {
    Complete,
    Incomplete(ArtifactOmission),
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ArtifactOmission {
    FileLimit,
    SessionLimit,
    WriteFailed(String),
    CaptureFailed(String),
    DrainDeadline,
    ResultNotes,
}

impl SavedArtifact {
    pub fn is_complete(&self) -> bool {
        self.completeness == Completeness::Complete
    }
}

mod cost;
pub use cost::Cost;

#[derive(Clone, Copy, Debug, PartialEq, Serialize, Deserialize)]
pub struct Usage {
    pub input_tokens: u64,
    pub cache_read_tokens: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cache_write_tokens: Option<u64>,
    pub output_tokens: u64,
    pub reasoning_tokens: Option<u64>,
    #[serde(flatten, with = "cost::fields")]
    pub cost: Option<Cost>,
}

impl Usage {
    pub(crate) fn accumulate(usage: &mut Option<Self>, next: Self) {
        fn add(total: &mut Option<u64>, value: Option<u64>) {
            if let Some(n) = value {
                *total = Some(total.unwrap_or_default().saturating_add(n));
            }
        }
        let Some(total) = usage else {
            *usage = Some(next);
            return;
        };
        total.input_tokens = total.input_tokens.saturating_add(next.input_tokens);
        total.output_tokens = total.output_tokens.saturating_add(next.output_tokens);
        add(&mut total.cache_read_tokens, next.cache_read_tokens);
        add(&mut total.cache_write_tokens, next.cache_write_tokens);
        add(&mut total.reasoning_tokens, next.reasoning_tokens);
        if let Some(cost) = next.cost {
            total.cost = Some(total.cost.map_or(cost, |sum| sum + cost));
        }
    }
}

pub fn message_len(message: &Message) -> usize {
    match message {
        Message::Media(file) => encoded_len(file).saturating_add(file.base64_len()),
        Message::Assistant(assistant) => assistant
            .parts
            .iter()
            .filter_map(Part::replay_media)
            .fold(encoded_len(message), |total, file| {
                total.saturating_add(file.base64_len())
            }),
        _ => encoded_len(message),
    }
}

pub fn call_ids(history: &[Message]) -> std::collections::HashSet<&str> {
    history
        .iter()
        .filter_map(|message| match message {
            Message::Assistant(assistant) => Some(assistant),
            _ => None,
        })
        .flat_map(Assistant::calls)
        .map(|call| call.id.as_str())
        .collect()
}

pub(crate) fn estimated_tokens(bytes: usize) -> u64 {
    bytes as u64 / 4 + 1
}

pub fn encoded_len(value: &(impl Serialize + ?Sized)) -> usize {
    struct Counter(usize);
    impl std::io::Write for Counter {
        fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
            self.0 = self.0.saturating_add(bytes.len());
            Ok(bytes.len())
        }
        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }
    let mut counter = Counter(0);
    serde_json::to_writer(&mut counter, value).map_or(usize::MAX, |()| counter.0)
}
