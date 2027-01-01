use std::sync::Arc;
use std::{
    borrow::Cow,
    collections::{HashMap, HashSet},
};
use tokio::sync::Semaphore;

use super::{Cache, Error, Provider, Request, Tools};
use crate::history::{
    Assistant, Media, Message, Notification, NotificationKind, ToolDefinition as Definition,
    ToolResult,
};

pub(super) enum Entry<'a> {
    Text(Cow<'a, str>),
    Media(&'a Media),
    Assistant(&'a Assistant),
    ToolResult(&'a ToolResult),
}

pub(super) fn inputs(
    history: &[Message],
    start: usize,
) -> impl Iterator<Item = (usize, Entry<'_>)> {
    let history = history.get(start..).unwrap_or_default();
    history.iter().enumerate().filter_map(move |(at, message)| {
        let entry = match message {
            Message::User(_)
            | Message::UserSource(_)
            | Message::Checkpoint(_)
            | Message::Instruction(_)
            | Message::Swarm(_)
            | Message::Skill(_)
            | Message::Notification(_) => Entry::Text(input_text(history, at)?),
            Message::Media(image) => Entry::Media(image),
            Message::Assistant(assistant) => Entry::Assistant(assistant),
            Message::ToolResult(result) => Entry::ToolResult(result),
        };
        Some((start + at, entry))
    })
}

fn job_event(message: &Message) -> Option<&Notification> {
    match message {
        Message::Notification(note) if note.kind != NotificationKind::Recovery => Some(note),
        _ => None,
    }
}

pub(super) fn input_text(history: &[Message], at: usize) -> Option<Cow<'_, str>> {
    let message = history.get(at)?;
    if matches!(message, Message::Notification(note) if note.kind == NotificationKind::Recovery && note.text.is_empty())
    {
        return None;
    }
    let Some(first) = job_event(message) else {
        return Some(message.model_text());
    };
    if at > 0 && job_event(&history[at - 1]).is_some() {
        return None;
    }
    if history.get(at + 1).and_then(job_event).is_none() {
        return Some(Cow::Borrowed(&first.text));
    }
    let events = history[at..].iter().map_while(job_event);
    let finished: HashSet<_> = events
        .clone()
        .filter_map(Notification::terminal_job)
        .collect();
    let mut matches = HashMap::new();
    let mut parts = Vec::new();
    for note in events {
        match note.kind {
            NotificationKind::JobMatched { id } if finished.contains(&id) => {
                matches.insert(id, note.text.as_ref());
            }
            NotificationKind::JobCommandExited { id, .. } if finished.contains(&id) => (),
            _ => {
                parts.push(note.text.as_ref());
                if let Some(id) = note.terminal_job()
                    && let Some(evidence) = matches.remove(&id)
                {
                    parts.push(evidence);
                }
            }
        }
    }
    Some(Cow::Owned(parts.join("\n")))
}

#[derive(Clone)]
pub(super) struct Workers(Arc<Semaphore>);

impl Default for Workers {
    fn default() -> Self {
        Self(Arc::new(Semaphore::new(2)))
    }
}

impl Workers {
    pub(super) async fn run<I: Send + 'static, T: Send + 'static>(
        &self,
        snapshot: impl FnOnce() -> I,
        encode: impl FnOnce(I) -> Result<T, Error> + Send + 'static,
    ) -> Result<T, Error> {
        let guard = self
            .0
            .clone()
            .acquire_owned()
            .await
            .map_err(|error| Error::Interrupted(error.to_string()))?;
        let input = snapshot();
        tokio::task::spawn_blocking(move || {
            let _guard = guard;
            encode(input)
        })
        .await
        .map_err(|error| Error::Failed {
            code: "request_body_worker".into(),
            message: format!("cannot prepare request body: {error}"),
        })?
    }

    pub(super) async fn encode<T: Send + 'static>(
        &self,
        request: &Request<'_>,
        encode: impl FnOnce(Snapshot) -> Result<T, Error> + Send + 'static,
    ) -> Result<T, Error> {
        self.run(|| Snapshot::new(request), encode).await
    }
}

pub(super) fn json_body(body: &impl serde::Serialize) -> Result<Vec<u8>, Error> {
    serde_json::to_vec(body).map_err(Error::encode_request)
}

pub(super) struct Snapshot {
    provider: Provider,
    model: String,
    instructions: String,
    pub(super) history: std::sync::Arc<Vec<Message>>,
    tools: OwnedTools,
    modalities: super::Modalities,
    tool_input: crate::preferences::InputMode,
    service_tier: Option<String>,
    reasoning_effort: Option<String>,
    summaries: bool,
    verbosity: Option<String>,
    image_detail: super::ImageDetail,
    max_output_tokens: Option<u64>,
    cache: Option<(String, u64)>,
}

enum OwnedTools {
    Functions(Vec<Definition>),
    Disabled(Vec<Definition>),
    WebSearch,
}

impl Snapshot {
    pub(super) fn new(request: &Request<'_>) -> Self {
        Self {
            provider: request.provider.clone(),
            model: request.model.to_owned(),
            instructions: request.instructions.to_owned(),
            history: request.history.snapshot(),
            tools: match request.tools {
                Tools::Functions(tools) => OwnedTools::Functions(tools.to_vec()),
                Tools::Disabled(tools) => OwnedTools::Disabled(tools.to_vec()),
                Tools::WebSearch => OwnedTools::WebSearch,
            },
            modalities: request.modalities,
            tool_input: request.tool_input,
            service_tier: request.service_tier.map(str::to_owned),
            reasoning_effort: request.reasoning_effort.map(str::to_owned),
            summaries: request.summaries,
            verbosity: request.verbosity.map(str::to_owned),
            image_detail: request.image_detail,
            max_output_tokens: request.max_output_tokens,
            cache: request
                .cache
                .map(|cache| (cache.key.to_owned(), cache.window)),
        }
    }

    pub(super) fn request(&self) -> Request<'_> {
        Request {
            provider: &self.provider,
            model: &self.model,
            instructions: &self.instructions,
            history: super::History::Shared(&self.history),
            tools: match &self.tools {
                OwnedTools::Functions(tools) => Tools::Functions(tools),
                OwnedTools::Disabled(tools) => Tools::Disabled(tools),
                OwnedTools::WebSearch => Tools::WebSearch,
            },
            modalities: self.modalities,
            tool_input: self.tool_input,
            service_tier: self.service_tier.as_deref(),
            reasoning_effort: self.reasoning_effort.as_deref(),
            summaries: self.summaries,
            verbosity: self.verbosity.as_deref(),
            image_detail: self.image_detail,
            max_output_tokens: self.max_output_tokens,
            cache: self.cache.as_ref().map(|(key, window)| Cache {
                key,
                window: *window,
            }),
        }
    }
}
