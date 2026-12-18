use serde::Deserialize;
use serde_json::{Value, json};

use super::{Delta, Error, Generation, Request, gemini, media};
use crate::history::{Assistant, Content, InlineMedia, Message, Part, ToolCall, Usage};

const MAX_CALLS: usize = 4096;
const MAX_REASONING_DETAILS: usize = 4096;
const MAX_ANNOTATIONS: usize = 4096;

pub(super) fn modalities(kind: Generation, mixed: bool) -> Value {
    if mixed {
        json!(["text", kind])
    } else {
        json!([kind])
    }
}

pub(super) fn body(request: &Request) -> std::io::Result<Value> {
    let mut messages = Vec::new();
    if !request.instructions.is_empty() {
        messages.push(json!({ "role": "system", "content": request.instructions }));
    }
    let google_turn = request
        .provider
        .at("https://generativelanguage.googleapis.com/v1beta/openai")
        .then(|| gemini::turn_start(&request.history));
    for (at, message) in request.history.iter().enumerate() {
        match message {
            Message::User(_)
            | Message::UserSource(_)
            | Message::Instruction(_)
            | Message::Skill(_)
            | Message::Notification(_) => {
                let text = message.model_text();
                messages.push(json!({ "role": "user", "content": text }));
            }
            Message::Media(image) => {
                let mut content = Vec::new();
                if !image.label.is_empty() {
                    content.push(json!({ "type": "text", "text": image.label }));
                }
                content.push(media::Input::saved(image)?.chat()?);
                messages.push(media::message("user", "content", content));
            }
            Message::Assistant(assistant) => {
                let same = request.same_model(assistant);
                let needs_signature = google_turn.is_some_and(|turn| !same || at >= turn);
                messages.extend(assistant_message(assistant, same, needs_signature));
            }
            Message::ToolResult(result) => messages.push(json!({
                "role": "tool",
                "tool_call_id": result.call_id,
                "content": result.output,
            })),
        }
    }
    let mut body = json!({
        "model": request.model,
        "stream": true,
        "stream_options": { "include_usage": true },
    });
    body["messages"] = Value::Array(messages);
    if let Some(kind) = request.turn_output() {
        body["modalities"] = modalities(kind, request.modalities.mixed());
    }
    if let super::Tools::Functions(tools) | super::Tools::Disabled(tools) = request.tools
        && !tools.is_empty()
    {
        body["tools"] = tools
            .iter()
            .map(|tool| {
                json!({
                    "type": "function",
                    "function": {
                        "name": tool.name,
                        "description": tool.description,
                        "parameters": tool.parameters,
                    },
                })
            })
            .collect();
        body["tool_choice"] = if matches!(request.tools, super::Tools::Disabled(_)) {
            "none".into()
        } else {
            "auto".into()
        };
        body["parallel_tool_calls"] = true.into();
    }
    if let Some(tokens) = request.max_output_tokens {
        body["max_completion_tokens"] = tokens.into();
    }
    if let Some(effort) = request.reasoning_effort {
        body["reasoning_effort"] = effort.into();
    }
    Ok(body)
}

fn assistant_message(
    assistant: &Assistant,
    same_model: bool,
    needs_signature: bool,
) -> Option<Value> {
    let (mut text, mut metadata, mut calls) = (String::new(), serde_json::Map::new(), Vec::new());
    for part in &assistant.parts {
        match &part.content {
            Content::Text(piece) => text.push_str(piece),
            Content::Reasoning(_) | Content::Media(_) | Content::Other => {
                if same_model && let Some(replay) = &part.replay {
                    for field in ["reasoning", "reasoning_content", "reasoning_details"] {
                        if let Some(value) = replay.get(field) {
                            metadata.insert(field.into(), value.clone());
                        }
                    }
                }
            }
            Content::ToolCall(call) => {
                let mut wire = json!({
                    "id": call.id,
                    "type": "function",
                    "function": { "name": call.name, "arguments": call.arguments.wire() },
                });
                if same_model
                    && let Some(extra @ Value::Object(_)) = part
                        .replay
                        .as_ref()
                        .and_then(|value| value.get("extra_content"))
                {
                    wire["extra_content"] = extra.clone();
                }
                if needs_signature
                    && calls.is_empty()
                    && matches!(
                        wire["extra_content"]["google"],
                        Value::Null | Value::Object(_)
                    )
                    && wire["extra_content"]["google"]["thought_signature"].is_null()
                {
                    wire["extra_content"]["google"]["thought_signature"] = gemini::STAND_IN.into();
                }
                calls.push(wire);
            }
        }
    }
    if text.is_empty() && calls.is_empty() && metadata.is_empty() {
        return None;
    }
    let mut message = json!({ "role": "assistant", "content": text });
    if !calls.is_empty() {
        message["tool_calls"] = calls.into();
    }
    message
        .as_object_mut()
        .expect("the message is built as an object")
        .extend(metadata);
    Some(message)
}

#[derive(Deserialize)]
struct Chunk<'a> {
    #[serde(borrow)]
    choices: Option<Vec<Choice<'a>>>,
    usage: Option<ChatUsage>,
    error: Option<ChatError>,
}

#[derive(Deserialize)]
struct ChatError {
    #[serde(default)]
    code: Value,
    message: Option<String>,
}

#[derive(Deserialize)]
struct Choice<'a> {
    // Some compatible servers omit the index of their single choice.
    index: Option<u32>,
    #[serde(borrow)]
    delta: ChoiceDelta<'a>,
    finish_reason: Option<FinishReason>,
}

#[derive(Clone, Copy, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
enum FinishReason {
    Stop,
    ToolCalls,
    Length,
    ContentFilter,
    FunctionCall,
}

#[derive(Deserialize)]
struct Audio {
    data: Option<String>,
    transcript: Option<String>,
}

#[derive(Deserialize)]
#[serde(untagged)]
enum Output<'a> {
    Text(#[serde(borrow)] std::borrow::Cow<'a, str>),
    Parts(Vec<Value>),
}

#[derive(Deserialize)]
struct ChoiceDelta<'a> {
    #[serde(borrow)]
    content: Option<Output<'a>>,
    #[serde(borrow)]
    images: Option<Vec<media::Attachment<'a>>>,
    #[serde(borrow)]
    videos: Option<Vec<media::Attachment<'a>>>,
    audio: Option<Audio>,
    refusal: Option<String>,
    reasoning: Option<String>,
    reasoning_content: Option<String>,
    reasoning_details: Option<Vec<Value>>,
    tool_calls: Option<Vec<CallFragment>>,
    function_call: Option<Value>,
    annotations: Option<Vec<Value>>,
}

impl ChoiceDelta<'_> {
    fn is_empty(&self) -> bool {
        [&self.refusal, &self.reasoning, &self.reasoning_content]
            .into_iter()
            .all(|text| text.as_deref().is_none_or(str::is_empty))
            && self.content.as_ref().is_none_or(|part| match part {
                Output::Text(text) => text.is_empty(),
                Output::Parts(parts) => parts.is_empty(),
            })
            && self.images.as_ref().is_none_or(Vec::is_empty)
            && self.videos.as_ref().is_none_or(Vec::is_empty)
            && self.audio.is_none()
            && self.tool_calls.as_ref().is_none_or(Vec::is_empty)
            && self.reasoning_details.as_ref().is_none_or(Vec::is_empty)
            && self.annotations.as_ref().is_none_or(Vec::is_empty)
            && self.function_call.is_none()
    }
}

#[derive(Deserialize)]
struct CallFragment {
    index: Option<u64>,
    id: Option<String>,
    #[serde(rename = "type")]
    _kind: Option<CallKind>,
    function: Option<FunctionDelta>,
    extra_content: Option<serde_json::Map<String, Value>>,
}

#[derive(Deserialize)]
#[serde(rename_all = "snake_case")]
enum CallKind {
    Function,
}

#[derive(Deserialize)]
struct FunctionDelta {
    name: Option<String>,
    arguments: Option<String>,
}

#[derive(Deserialize)]
#[serde(tag = "type")]
enum Annotation {
    #[serde(rename = "url_citation")]
    UrlCitation { url_citation: UrlCitation },
    #[serde(other)]
    Other,
}

#[derive(Deserialize)]
struct UrlCitation {
    url: String,
    title: Option<String>,
    start_index: Option<usize>,
    end_index: Option<usize>,
}

#[derive(Deserialize)]
pub(super) struct ChatUsage {
    prompt_tokens: u64,
    completion_tokens: u64,
    prompt_tokens_details: Option<CachedTokens>,
    completion_tokens_details: Option<ReasoningTokens>,
    #[serde(flatten)]
    money: super::cost::Money,
}

#[derive(Deserialize)]
struct CachedTokens {
    cached_tokens: Option<u64>,
    cache_write_tokens: Option<u64>,
}

#[derive(Deserialize)]
struct ReasoningTokens {
    reasoning_tokens: Option<u64>,
}

impl ChatUsage {
    pub(super) fn usage(&self) -> Usage {
        Usage {
            input_tokens: self.prompt_tokens,
            cache_read_tokens: self
                .prompt_tokens_details
                .as_ref()
                .and_then(|details| details.cached_tokens),
            cache_write_tokens: self
                .prompt_tokens_details
                .as_ref()
                .and_then(|d| d.cache_write_tokens),
            output_tokens: self.completion_tokens,
            reasoning_tokens: self
                .completion_tokens_details
                .as_ref()
                .and_then(|details| details.reasoning_tokens),
            cost: self.money.charge(),
        }
    }
}

fn invalid(error: &serde_json::Error) -> Error {
    Error::Invalid(format!("invalid chat chunk: {error}"))
}

pub(super) struct Stream {
    provider: String,
    model: String,
    text: String,
    parts: Vec<Part<InlineMedia>>,
    pcm: Vec<u8>,
    reasoning: String,
    metadata: serde_json::Map<String, Value>,
    details: Vec<Value>,
    calls: Vec<Call>,
    finish: Option<FinishReason>,
    usage: Option<ChatUsage>,
    annotations: Vec<Value>,
    refused: bool,
}

struct Call {
    index: Option<u64>,
    id: Option<String>,
    name: Option<String>,
    arguments: Option<String>,
    extra_content: Option<serde_json::Map<String, Value>>,
}

impl Stream {
    pub(super) fn new(provider: &str, model: &str) -> Self {
        Self {
            provider: provider.into(),
            model: model.into(),
            text: String::new(),
            parts: Vec::new(),
            pcm: Vec::new(),
            reasoning: String::new(),
            metadata: serde_json::Map::new(),
            details: Vec::new(),
            calls: Vec::new(),
            finish: None,
            usage: None,
            annotations: Vec::new(),
            refused: false,
        }
    }

    pub(super) fn event(
        &mut self,
        data: &str,
        on_delta: &mut dyn FnMut(Delta<'_>),
    ) -> Result<Option<super::Reply>, Error> {
        if data == "[DONE]" {
            return self.finish().map(Some);
        }
        let chunk: Chunk = serde_json::from_str(data).map_err(|error| invalid(&error))?;
        if let Some(error) = chunk.error {
            if error.code == super::CONTEXT_LENGTH_EXCEEDED {
                return Err(Error::ContextOverflow(
                    error.message.unwrap_or_else(|| "no message".into()),
                ));
            }
            return Err(Error::Failed {
                code: error
                    .code
                    .as_str()
                    .map_or_else(|| error.code.to_string(), str::to_owned),
                message: error.message.unwrap_or_else(|| "no message".into()),
            });
        }
        let has_usage = chunk.usage.is_some();
        if let Some(mut usage) = chunk.usage {
            if let Some(previous) = self.usage.take() {
                usage.money = previous.money.updated(usage.money);
            }
            self.usage = Some(usage);
        }
        let mut choices = match chunk.choices {
            Some(choices) => choices,
            None if has_usage => return Ok(None),
            None => return Err(Error::Invalid("chat chunk without choices array".into())),
        };
        let Some(choice) = choices.pop() else {
            return Ok(None);
        };
        if !choices.is_empty() || choice.index.is_some_and(|index| index != 0) {
            return Err(Error::Invalid(
                "expected exactly one chat choice with index 0".into(),
            ));
        }
        if let Some(finish) = self.finish {
            if has_usage
                && choice.finish_reason.is_none_or(|reason| reason == finish)
                && choice.delta.is_empty()
            {
                return Ok(None);
            }
            return Err(Error::Invalid(
                "chat choice arrived after its finish reason".into(),
            ));
        }
        self.apply(choice.delta, on_delta)?;
        self.finish = choice.finish_reason;
        Ok(None)
    }

    fn apply(
        &mut self,
        delta: ChoiceDelta<'_>,
        on_delta: &mut dyn FnMut(Delta<'_>),
    ) -> Result<(), Error> {
        if delta.function_call.is_some_and(|call| !call.is_null()) {
            return Err(Error::Invalid(
                "deprecated function_call is unsupported; use function tools".into(),
            ));
        }
        self.refused |= delta
            .refusal
            .as_ref()
            .is_some_and(|refusal| !refusal.is_empty());
        match delta.content {
            Some(Output::Text(text)) => self.text(&text, on_delta),
            Some(Output::Parts(parts)) => {
                for part in parts {
                    if let Some(text) = part["text"].as_str() {
                        self.text(text, on_delta);
                    } else if let Some(file) = media::inline(&part)? {
                        self.media(file, on_delta);
                    } else {
                        return Err(Error::Invalid("unsupported chat content part".into()));
                    }
                }
            }
            None => {}
        }
        if let Some(text) = delta.refusal {
            self.text(&text, on_delta);
        }
        for (kind, parts) in [
            (Generation::Image, delta.images),
            (Generation::Video, delta.videos),
        ] {
            for part in parts.into_iter().flatten() {
                self.media(part.file(kind)?, on_delta);
            }
        }
        if let Some(audio) = delta.audio {
            if let Some(data) = audio.data {
                if self.pcm.is_empty() {
                    on_delta(Delta::Generating(Generation::Audio));
                }
                media::append_pcm(&mut self.pcm, &data)?;
            }
            if let Some(transcript) = audio.transcript {
                self.text(&transcript, on_delta);
            }
        }
        let direct_reasoning = delta
            .reasoning_content
            .as_deref()
            .filter(|text| !text.is_empty())
            .or_else(|| delta.reasoning.as_deref().filter(|text| !text.is_empty()));
        if let Some(reasoning) = direct_reasoning {
            on_delta(Delta::Reasoning(reasoning));
            self.reasoning.push_str(reasoning);
        }
        let has_direct_reasoning = direct_reasoning.is_some();
        for (field, reasoning) in [
            ("reasoning_content", delta.reasoning_content),
            ("reasoning", delta.reasoning),
        ] {
            if let Some(reasoning) = reasoning
                && let Value::String(text) = self
                    .metadata
                    .entry(field)
                    .or_insert_with(|| Value::String(String::new()))
            {
                text.push_str(&reasoning);
            }
        }
        for detail in delta.reasoning_details.into_iter().flatten() {
            self.detail(&detail)?;
            if !has_direct_reasoning {
                let text = match detail["type"].as_str() {
                    Some("reasoning.text") => detail["text"].as_str(),
                    Some("reasoning.summary") => detail["summary"].as_str(),
                    _ => None,
                };
                if let Some(text) = text {
                    on_delta(Delta::Reasoning(text));
                    self.reasoning.push_str(text);
                }
            }
        }
        for annotation in delta.annotations.into_iter().flatten() {
            Annotation::deserialize(&annotation).map_err(|error| invalid(&error))?;
            if self.annotations.len() == MAX_ANNOTATIONS {
                return Err(Error::Limit("too many annotations".into()));
            }
            self.annotations.push(annotation);
        }
        let fragments = delta.tool_calls.unwrap_or_default();
        let single = fragments.len() == 1;
        for fragment in fragments {
            if let Some(arguments) = fragment
                .function
                .as_ref()
                .and_then(|function| function.arguments.as_ref())
            {
                on_delta(Delta::ToolBytes(arguments.len()));
            }
            self.fragment(fragment, single)?;
        }
        Ok(())
    }

    fn text(&mut self, text: &str, on_delta: &mut dyn FnMut(Delta<'_>)) {
        if !text.is_empty() {
            on_delta(Delta::Text(text));
            self.text.push_str(text);
        }
    }

    fn media(&mut self, file: InlineMedia, on_delta: &mut dyn FnMut(Delta<'_>)) {
        if let Some(kind) = Generation::from_mime(file.media_type()) {
            on_delta(Delta::Generating(kind));
        }
        if !self.text.is_empty() {
            self.parts.push(Part {
                content: Content::Text(std::mem::take(&mut self.text).into()),
                replay: None,
            });
        }
        self.parts.push(Part {
            content: Content::Media(file),
            replay: None,
        });
    }

    fn detail(&mut self, detail: &Value) -> Result<(), Error> {
        let payload = match detail["type"].as_str() {
            Some("reasoning.text") => "text",
            Some("reasoning.summary") => "summary",
            Some("reasoning.encrypted") => "data",
            _ => return Err(Error::Invalid("unsupported reasoning_details type".into())),
        };
        if detail
            .get("index")
            .is_some_and(|index| !index.is_null() && index.as_u64().is_none())
        {
            return Err(Error::Invalid(
                "reasoning detail index must be a nonnegative integer".into(),
            ));
        }
        for field in [payload, "signature"] {
            if detail
                .get(field)
                .is_some_and(|value| !value.is_null() && !value.is_string())
            {
                return Err(Error::Invalid(
                    "reasoning detail payload must be a string".into(),
                ));
            }
        }
        let known = detail["index"]
            .as_u64()
            .filter(|_| payload != "data")
            .and_then(|index| {
                self.details.iter_mut().find(|known| {
                    known["index"].as_u64() == Some(index)
                        && known["type"] == detail["type"]
                        && (detail["id"].is_null()
                            || known["id"].is_null()
                            || known["id"] == detail["id"])
                })
            });
        if let (Some(known), Some(detail)) = (known, detail.as_object()) {
            for (field, value) in detail {
                if value.is_null() {
                    continue;
                }
                if field == payload {
                    let piece = value.as_str().ok_or_else(|| {
                        Error::Invalid("reasoning detail payload must be a string".into())
                    })?;
                    if let Some(Value::String(text)) = known.get_mut(field) {
                        text.push_str(piece);
                    } else {
                        known[field] = piece.into();
                    }
                } else if known.get(field).is_none_or(Value::is_null) {
                    known[field] = value.clone();
                } else if known[field] != *value {
                    return Err(Error::Invalid(
                        "reasoning detail changed its metadata".into(),
                    ));
                }
            }
        } else {
            if self.details.len() == MAX_REASONING_DETAILS {
                return Err(Error::Limit("too many reasoning details".into()));
            }
            self.details.push(detail.clone());
        }
        Ok(())
    }

    fn call_position(
        &self,
        index: Option<u64>,
        id: Option<&str>,
        single: bool,
    ) -> Result<Option<usize>, Error> {
        let by_index = index.and_then(|i| self.calls.iter().position(|call| call.index == Some(i)));
        let by_id = id.and_then(|s| {
            self.calls
                .iter()
                .position(|call| call.id.as_deref() == Some(s))
        });
        if matches!((by_index, by_id), (Some(a), Some(b)) if a != b) {
            return Err(Error::Invalid("tool call index conflicts with id".into()));
        }
        if let Some(at) = by_index.or(by_id) {
            return Ok(Some(at));
        }
        if single
            && let [call] = self.calls.as_slice()
            && (index.is_none() || call.index.is_none())
            && (id.is_none() || call.id.is_none())
        {
            return Ok(Some(0));
        }
        if index.is_some()
            || (single && self.calls.is_empty())
            || (id.is_some() && self.calls.iter().all(|call| call.id.is_some()))
        {
            return Ok(None);
        }
        Err(Error::Invalid("ambiguous tool call without index".into()))
    }

    fn fragment(&mut self, fragment: CallFragment, single: bool) -> Result<(), Error> {
        let CallFragment {
            index,
            id,
            _kind,
            function,
            extra_content,
        } = fragment;
        let id = id.filter(|id| !id.is_empty());
        let position = match self.call_position(index, id.as_deref(), single)? {
            Some(position) => position,
            None if self.calls.len() == MAX_CALLS => {
                return Err(Error::Limit(format!("more than {MAX_CALLS} tool calls")));
            }
            None => {
                self.calls.push(Call {
                    index,
                    id: None,
                    name: None,
                    arguments: None,
                    extra_content: None,
                });
                self.calls.len() - 1
            }
        };
        let call = &mut self.calls[position];
        if let Some(index) = index {
            if call.index.is_some_and(|known| known != index) {
                return Err(Error::Invalid("tool call changed its index".into()));
            }
            call.index = Some(index);
        }
        let (name, arguments) =
            function.map_or((None, None), |function| (function.name, function.arguments));
        if let Some(arguments) = arguments {
            call.arguments.get_or_insert_default().push_str(&arguments);
        }
        if let Some(extra) = extra_content.filter(|extra| !extra.is_empty()) {
            merge_extra_content(call.extra_content.get_or_insert_default(), extra)?;
        }
        for (field, value) in [(&mut call.id, id), (&mut call.name, name)] {
            match (field.as_deref(), value.filter(|value| !value.is_empty())) {
                (_, None) => {}
                (None, Some(value)) => *field = Some(value),
                (Some(known), Some(value)) if known == value => {}
                (Some(_), Some(_)) => {
                    return Err(Error::Invalid(format!(
                        "tool call {position} changed its id or name"
                    )));
                }
            }
        }
        Ok(())
    }

    fn finish(&mut self) -> Result<super::Reply, Error> {
        match self.finish {
            None => {
                return Err(Error::Invalid(
                    "stream ended without a finish reason".into(),
                ));
            }
            Some(FinishReason::Length) => {}
            Some(FinishReason::ContentFilter) => {
                return Err(Error::Failed {
                    code: "content_filter".into(),
                    message: "the provider filtered the response".into(),
                });
            }
            Some(FinishReason::FunctionCall) => {
                return Err(Error::Invalid(
                    "deprecated function_call finish reason is unsupported; use function tools"
                        .into(),
                ));
            }
            Some(FinishReason::Stop) if self.calls.is_empty() => {}
            Some(FinishReason::ToolCalls) if !self.calls.is_empty() => {}
            Some(FinishReason::Stop | FinishReason::ToolCalls) => {
                return Err(Error::Invalid(
                    "finish reason is inconsistent with tool calls".into(),
                ));
            }
        }
        let mut parts = Vec::new();
        if !self.annotations.is_empty() {
            parts.push(Part {
                content: Content::Other,
                replay: Some(
                    json!({ "annotations": std::mem::take(&mut self.annotations) }).into(),
                ),
            });
        }
        if !self.details.is_empty() {
            if self
                .details
                .iter()
                .all(|detail| detail["index"].as_u64().is_some())
            {
                self.details.sort_by_key(|detail| detail["index"].as_u64());
            }
            self.metadata.insert(
                "reasoning_details".into(),
                std::mem::take(&mut self.details).into(),
            );
        }
        if !self.reasoning.is_empty() || !self.metadata.is_empty() {
            parts.push(Part {
                content: Content::Reasoning(std::mem::take(&mut self.reasoning).into()),
                replay: Some(Value::Object(std::mem::take(&mut self.metadata)).into()),
            });
        }
        parts.append(&mut self.parts);
        if !self.pcm.is_empty() {
            parts.push(Part {
                content: Content::Media(media::audio(std::mem::take(&mut self.pcm))?),
                replay: None,
            });
        }
        if !self.text.is_empty() {
            parts.push(Part {
                content: Content::Text(std::mem::take(&mut self.text).into()),
                replay: None,
            });
        }
        let output_limit = self.finish == Some(FinishReason::Length);
        if self.calls.iter().all(|call| call.index.is_some()) {
            self.calls.sort_by_key(|call| call.index);
        }
        for (position, call) in std::mem::take(&mut self.calls).into_iter().enumerate() {
            let (Some(id), Some(name)) = (call.id, call.name) else {
                if output_limit {
                    return Err(Error::Incomplete("length".into()));
                }
                return Err(Error::Invalid(format!(
                    "tool call {position} without id or name"
                )));
            };
            let Some(raw) = call.arguments else {
                if output_limit {
                    return Err(Error::Incomplete("length".into()));
                }
                return Err(Error::Invalid("tool call without arguments".into()));
            };
            parts.push(Part {
                content: Content::ToolCall(ToolCall {
                    id,
                    name,
                    arguments: crate::history::Arguments::from_wire(&raw),
                }),
                replay: call
                    .extra_content
                    .map(|extra| json!({"extra_content": extra}).into()),
            });
        }
        let assistant = Assistant {
            protocol: crate::provider::Protocol::Chat,
            provider: self.provider.clone(),
            model: self.model.clone(),
            parts,
            usage: self.usage.as_ref().map(ChatUsage::usage),
            continues: false,
            refused: self.refused,
            served_model: None,
        };
        if output_limit {
            return Err(Error::OutputLimit {
                reason: "length".into(),
                partial: Box::new(assistant.without_media()?),
            });
        }
        Ok(assistant)
    }
}

pub(super) fn collect_search(parts: &[Part], search: &mut super::search::SearchResult) {
    let text: String = parts
        .iter()
        .filter_map(|part| match &part.content {
            Content::Text(text) => Some(text.as_ref()),
            _ => None,
        })
        .collect();
    for part in parts {
        let annotations = part
            .replay
            .as_deref()
            .and_then(|replay| replay["annotations"].as_array());
        for annotation in annotations.into_iter().flatten() {
            if let Ok(Annotation::UrlCitation { url_citation }) =
                Annotation::deserialize(annotation)
            {
                let claim =
                    super::search::span(&text, url_citation.start_index, url_citation.end_index);
                search.cite(
                    Some(&url_citation.url),
                    url_citation.title.as_deref(),
                    &claim,
                );
            }
        }
    }
}

fn merge_extra_content(
    target: &mut serde_json::Map<String, Value>,
    incoming: serde_json::Map<String, Value>,
) -> Result<(), Error> {
    for (key, value) in incoming {
        match target.get_mut(&key) {
            Some(Value::Object(existing)) if value.is_object() => {
                if let Value::Object(nested) = value {
                    merge_extra_content(existing, nested)?;
                }
            }
            Some(known) if *known != value => {
                return Err(Error::Invalid("tool call changed its extra content".into()));
            }
            Some(_) => {}
            None => {
                target.insert(key, value);
            }
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn dual_reasoning_fields_do_not_double_emit_reasoning() {
        let mut stream = Stream::new("fixture", "fixture-model");
        let mut streamed = String::new();
        let chunk = json!({
            "choices": [{
                "index": 0,
                "delta": {
                    "reasoning_content": "step 1",
                    "reasoning": "step 1"
                }
            }]
        })
        .to_string();
        stream
            .event(&chunk, &mut |delta| {
                if let Delta::Reasoning(text) = delta {
                    streamed.push_str(text);
                }
            })
            .unwrap();
        let done = json!({
            "choices": [{
                "index": 0,
                "delta": { "content": "answer" },
                "finish_reason": "stop"
            }]
        })
        .to_string();
        stream.event(&done, &mut |_| {}).unwrap();
        let assistant = stream.event("[DONE]", &mut |_| {}).unwrap().unwrap();
        assert_eq!(streamed, "step 1");
        let reasoning: String = assistant
            .parts
            .iter()
            .filter_map(|p| match &p.content {
                Content::Reasoning(text) => Some(text.as_ref()),
                _ => None,
            })
            .collect();
        assert_eq!(reasoning, "step 1");
    }
}
