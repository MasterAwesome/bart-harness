use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use super::{Delta, Error, Request, persistent::ReasoningMode};
use crate::history::{
    Assistant, Content, Message, Part, ToolCall, ToolDefinition as Definition, Usage,
};
use crate::preferences::InputMode;

const MAX_OUTPUT_ITEMS: usize = 4096;

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
struct Routing {
    model: String,
    stream: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    service_tier: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
struct StableOptions {
    #[serde(skip_serializing_if = "Option::is_none")]
    instructions: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    max_output_tokens: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    tools: Option<Vec<Value>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    tool_choice: Option<&'static str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    parallel_tool_calls: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    reasoning: Option<Reasoning>,
    store: bool,
    include: Vec<&'static str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    prompt_cache_key: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    text: Option<Text>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct Options {
    routing: Routing,
    rest: StableOptions,
    tool_input: InputMode,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
#[serde(untagged)]
enum Reasoning {
    Fixed {
        #[serde(skip_serializing_if = "Option::is_none")]
        effort: Option<String>,
        #[serde(skip_serializing_if = "Option::is_none")]
        summary: Option<&'static str>,
    },
    Persistent {
        experimental: Value,
    },
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
struct Text {
    verbosity: String,
}

// Keep routing fields first so gateways can inspect them before large input arrays.
#[derive(Serialize)]
pub(super) struct Payload<'a> {
    #[serde(flatten)]
    routing: &'a Routing,
    input: Vec<Input<'a>>,
    #[serde(flatten)]
    rest: &'a StableOptions,
}

#[derive(Serialize)]
#[serde(untagged)]
enum Input<'a> {
    Replay(&'a Value),
    Message(Value),
    Call {
        arguments: &'a str,
        call_id: &'a str,
        name: &'a str,
        #[serde(rename = "type")]
        kind: &'static str,
    },
    Output {
        call_id: &'a str,
        output: &'a str,
        #[serde(rename = "type")]
        kind: &'static str,
    },
}

impl Options {
    pub(super) fn payload<'a>(
        &'a self,
        request: &'a Request<'_>,
        start: usize,
    ) -> Result<Payload<'a>, Error> {
        let mut items = Vec::with_capacity(request.history.len().saturating_sub(start));
        let persistent = matches!(self.rest.reasoning, Some(Reasoning::Persistent { .. }));
        for (index, message) in request.history.iter().enumerate().skip(start) {
            match message {
                Message::User(_)
                | Message::UserSource(_)
                | Message::Instruction(_)
                | Message::Skill(_)
                | Message::Notification(_) => {
                    let text = message.model_text();
                    items.push(Input::Message(json!({
                        "type": "message",
                        "role": "user",
                        "content": [{ "type": "input_text", "text": text }],
                    })));
                }
                Message::Media(image) => {
                    let mut content = Vec::new();
                    if !image.label.is_empty() {
                        content.push(json!({ "type": "input_text", "text": image.label }));
                    }
                    content.push(
                        super::media::Input::saved(image)
                            .map_err(Error::media_file)?
                            .responses(),
                    );
                    let mut item = super::media::message("user", "content", content);
                    item["type"] = "message".into();
                    items.push(Input::Message(item));
                }
                Message::Assistant(assistant) => {
                    let same_model = request.same_model(assistant);
                    for part in &assistant.parts {
                        match &part.replay {
                            Some(item)
                                if same_model
                                    && (persistent || !super::persistent::timing_item(item))
                                    && (self.tool_input == InputMode::Custom
                                        || item["type"] != "custom_tool_call") =>
                            {
                                items.push(Input::Replay(item));
                            }
                            _ => items.extend(rebuild(&part.content)),
                        }
                    }
                }
                Message::ToolResult(result) => {
                    let custom = self.tool_input == InputMode::Custom
                        && custom_output(request, index, &result.call_id);
                    items.push(Input::Output {
                        call_id: &result.call_id,
                        output: &result.output,
                        kind: if custom {
                            "custom_tool_call_output"
                        } else {
                            "function_call_output"
                        },
                    });
                }
            }
        }
        Ok(Payload {
            routing: &self.routing,
            input: items,
            rest: &self.rest,
        })
    }
}

fn custom_output(request: &Request, before: usize, id: &str) -> bool {
    for message in request.history[..before].iter().rev() {
        if let Message::Assistant(assistant) = message {
            for part in &assistant.parts {
                if matches!(&part.content, Content::ToolCall(call) if call.id == id) {
                    return request.same_model(assistant)
                        && part
                            .replay
                            .as_ref()
                            .is_some_and(|item| item["type"] == "custom_tool_call");
                }
            }
        }
    }
    false
}

pub(super) fn options(request: &Request) -> Options {
    let tool_input = request.tool_input;
    let service_tier = request.service_tier.map(str::to_owned);
    let mut include = vec!["reasoning.encrypted_content"];
    let (mut tools, tool_choice, parallel_tool_calls) = match request.tools {
        super::Tools::WebSearch => {
            include.push("web_search_call.action.sources");
            (
                Some(vec![json!({ "type": "web_search" })]),
                Some("required"),
                None,
            )
        }
        super::Tools::Functions(tools) | super::Tools::Disabled(tools) if !tools.is_empty() => (
            Some(
                tools
                    .iter()
                    .map(|definition| tool(definition, tool_input))
                    .collect(),
            ),
            Some(if matches!(request.tools, super::Tools::Disabled(_)) {
                "none"
            } else {
                "auto"
            }),
            Some(true),
        ),
        super::Tools::Disabled(_) => (None, Some("none"), None),
        super::Tools::Functions(_) => (None, None, None),
    };
    if request.turn_output() == Some(super::Generation::Image) {
        tools
            .get_or_insert_with(Vec::new)
            .push(json!({"type": "image_generation"}));
    }
    let fixed = |effort: Option<&str>| {
        (effort.is_some() || request.summaries).then(|| Reasoning::Fixed {
            effort: effort.map(str::to_owned),
            summary: request.summaries.then_some("auto"),
        })
    };
    let reasoning = match request.reasoning_mode() {
        ReasoningMode::Fixed(effort) => fixed(effort),
        ReasoningMode::CodexPersistent => fixed(Some("disabled")),
        ReasoningMode::HostedPersistent => {
            tools
                .get_or_insert_with(Vec::new)
                .push(json!({"type": "clock"}));
            Some(Reasoning::Persistent {
                experimental: json!({"persistent": {"deadline": "24h"}}),
            })
        }
    };
    Options {
        routing: Routing {
            model: request.model.to_owned(),
            stream: true,
            service_tier,
        },
        rest: StableOptions {
            instructions: (!request.instructions.is_empty())
                .then(|| request.instructions.to_owned()),
            max_output_tokens: request.max_output_tokens,
            tools,
            tool_choice,
            parallel_tool_calls,
            reasoning,
            store: false,
            include,
            prompt_cache_key: request.cache.map(|cache| cache.key.to_owned()),
            text: request.verbosity.map(|verbosity| Text {
                verbosity: verbosity.to_owned(),
            }),
        },
        tool_input,
    }
}

fn tool(definition: &Definition, input: InputMode) -> Value {
    if let Some(format) = input.freeform(&definition.name) {
        return json!({
            "type": "custom",
            "name": definition.name,
            "description": format!("{}\n{}", definition.description, format.instructions),
        });
    }
    json!({
        "type": "function",
        "name": definition.name,
        "description": definition.description,
        "parameters": definition.parameters,
        "strict": false,
    })
}

fn rebuild(content: &Content) -> Option<Input<'_>> {
    match content {
        Content::Text(text) => Some(Input::Message(json!({
            "type": "message", "role": "assistant", "content": text
        }))),
        Content::ToolCall(ToolCall {
            id,
            name,
            arguments,
        }) => Some(Input::Call {
            arguments: arguments.wire(),
            call_id: id,
            name,
            kind: "function_call",
        }),
        Content::Reasoning(_) | Content::Media(_) | Content::Other => None,
    }
}

#[derive(Deserialize)]
#[serde(tag = "type")]
pub(super) enum Event<P> {
    #[serde(rename = "response.output_item.added")]
    Added {
        #[serde(rename = "sequence_number")]
        _sequence_number: u64,
        output_index: u64,
        item: ItemHead,
    },
    #[serde(rename = "response.output_text.delta")]
    TextDelta { delta: String },
    #[serde(rename = "response.reasoning_summary_part.added")]
    SummaryPart { summary_index: u64 },
    #[serde(
        rename = "response.reasoning_summary_text.delta",
        alias = "response.reasoning_text.delta"
    )]
    ReasoningDelta { delta: String },
    #[serde(rename = "response.function_call_arguments.delta")]
    ArgumentsDelta { delta: String },
    #[serde(rename = "response.custom_tool_call_input.delta")]
    CustomInputDelta { delta: String },
    #[serde(rename = "response.output_item.done")]
    Done {
        #[serde(rename = "sequence_number")]
        _sequence_number: u64,
        output_index: u64,
        item: Value,
    },
    #[serde(rename = "response.completed")]
    Completed {
        #[serde(rename = "sequence_number")]
        _sequence_number: u64,
        response: Box<Terminal<P>>,
    },
    #[serde(rename = "response.incomplete")]
    Incomplete { response: Value },
    #[serde(rename = "response.failed")]
    Failed(Value),
    #[serde(rename = "error")]
    Error(Value),
    #[serde(rename = "codex.rate_limits")]
    RateLimits {
        #[serde(default)]
        rate_limits: Value,
    },
    #[serde(rename = "response.metadata", alias = "codex.response.metadata")]
    Metadata {
        #[serde(default)]
        headers: Value,
    },
    #[serde(other)]
    Ignored,
}

#[derive(Deserialize)]
pub(super) struct ItemHead {
    id: String,
    #[serde(rename = "type")]
    kind: String,
}

pub(super) fn failure(error: &Value) -> Error {
    let code = error["code"].as_str();
    let message = error["message"].as_str().unwrap_or("no message").to_owned();
    if code == Some(super::CONTEXT_LENGTH_EXCEEDED) {
        return Error::ContextOverflow(message);
    }
    Error::Failed {
        code: code.unwrap_or("unknown").to_owned(),
        message,
    }
}

#[derive(Deserialize)]
pub(super) struct Terminal<P> {
    id: String,
    object: String,
    #[serde(rename = "created_at")]
    _created_at: u64,
    status: String,
    model: String,
    error: Value,
    incomplete_details: Value,
    output: Vec<Value>,
    usage: Option<ResponsesUsage>,
    #[serde(flatten)]
    policy: P,
}

#[derive(Deserialize)]
pub(super) struct ResponsesUsage {
    input_tokens: u64,
    output_tokens: u64,
    input_tokens_details: Option<Details>,
    output_tokens_details: Option<Details>,
    #[serde(flatten)]
    money: super::cost::Money,
}

#[derive(Deserialize)]
struct Details {
    cached_tokens: Option<u64>,
    cache_write_tokens: Option<u64>,
    reasoning_tokens: Option<u64>,
}

impl ResponsesUsage {
    pub(super) fn usage(&self) -> Usage {
        Usage {
            input_tokens: self.input_tokens,
            cache_read_tokens: self
                .input_tokens_details
                .as_ref()
                .and_then(|d| d.cached_tokens),
            cache_write_tokens: self
                .input_tokens_details
                .as_ref()
                .and_then(|d| d.cache_write_tokens),
            output_tokens: self.output_tokens,
            reasoning_tokens: self
                .output_tokens_details
                .as_ref()
                .and_then(|d| d.reasoning_tokens),
            cost: self.money.charge(),
        }
    }
}

#[derive(Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
enum Item {
    Message {
        role: String,
        status: String,
        content: Vec<MessageContent>,
    },
    Reasoning {
        summary: Vec<ReasoningText>,
        content: Option<Vec<ReasoningText>>,
    },
    FunctionCall {
        call_id: String,
        name: String,
        arguments: String,
    },
    CustomToolCall {
        call_id: String,
        name: String,
        input: String,
    },
    WebSearchCall {},
    ImageGenerationCall {},
    ReasoningDeadline {},
    CurrentTimeReminder {},
    ClockCall {},
    ClockCallOutput {},
}

#[derive(Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
enum MessageContent {
    OutputText {
        text: String,
        #[serde(default)]
        annotations: Vec<Value>,
    },
    Refusal {
        refusal: String,
    },
}

#[derive(Deserialize)]
struct ReasoningText {
    #[serde(rename = "type")]
    kind: String,
    text: String,
}

#[derive(Deserialize)]
#[serde(tag = "type")]
enum Annotation {
    #[serde(rename = "url_citation")]
    UrlCitation {
        url: String,
        title: Option<String>,
        start_index: Option<usize>,
        end_index: Option<usize>,
    },
    #[serde(other)]
    Other,
}

#[derive(Deserialize)]
struct Sources {
    action: Option<Action>,
}

#[derive(Deserialize)]
struct Action {
    #[serde(default)]
    sources: Vec<SearchSource>,
}

#[derive(Deserialize)]
struct SearchSource {
    url: Option<String>,
    title: Option<String>,
}

fn invalid(error: &serde_json::Error) -> Error {
    Error::Invalid(format!("invalid Responses event: {error}"))
}

pub(super) trait TerminalPolicy: serde::de::DeserializeOwned {
    const STREAMED_OUTPUT_ONLY: bool = false;
    fn continues(&self) -> bool {
        false
    }
    fn resume_incomplete(_: &str) -> bool {
        false
    }
}

#[derive(Deserialize)]
pub(super) struct Standard {}
impl TerminalPolicy for Standard {}

pub(super) type Stream = ResponseStream<Standard>;

pub(super) struct ResponseStream<P> {
    provider: String,
    model: String,
    policy: std::marker::PhantomData<P>,
    tool_input: InputMode,
    items: Vec<(u64, Value)>,
    open: Vec<(u64, String, String)>,
}

impl<P: TerminalPolicy> ResponseStream<P> {
    pub(super) fn new(request: &Request) -> Self {
        Self {
            provider: request.provider.name().into(),
            model: request.model.into(),
            tool_input: request.tool_input,
            policy: std::marker::PhantomData,
            items: Vec::new(),
            open: Vec::new(),
        }
    }

    pub(super) fn event(
        &mut self,
        data: &str,
        on_delta: &mut dyn FnMut(Delta<'_>),
    ) -> Result<Option<super::Reply>, Error> {
        if data == "[DONE]" {
            return Ok(None);
        }
        let event = serde_json::from_str(data).map_err(|error| invalid(&error))?;
        self.receive(event, on_delta)
            .map(|done| done.map(|(assistant, _)| assistant))
    }

    pub(super) fn receive(
        &mut self,
        event: Event<P>,
        on_delta: &mut dyn FnMut(Delta<'_>),
    ) -> Result<Option<(super::Reply, String)>, Error> {
        match event {
            Event::Added {
                output_index, item, ..
            } => {
                if item.kind == "message" {
                    on_delta(Delta::MessageBoundary);
                }
                if item.kind == "image_generation_call" {
                    on_delta(Delta::Generating(super::Generation::Image));
                }
                self.added(output_index, item.id, item.kind)?;
            }
            Event::TextDelta { delta } => on_delta(Delta::Text(&delta)),
            Event::SummaryPart { summary_index } if summary_index > 0 => {
                on_delta(Delta::Reasoning("\n\n"));
            }
            Event::ReasoningDelta { delta } => on_delta(Delta::Reasoning(&delta)),
            Event::CustomInputDelta { delta } => {
                if self.tool_input == InputMode::Custom {
                    on_delta(Delta::ToolBytes(delta.len()));
                }
            }
            Event::ArgumentsDelta { delta } => on_delta(Delta::ToolBytes(delta.len())),
            Event::Done {
                output_index, item, ..
            } => {
                if item["type"] == "image_generation_call" {
                    on_delta(Delta::Generating(super::Generation::Image));
                }
                let message = item["type"] == "message";
                self.done(output_index, item)?;
                if message {
                    on_delta(Delta::MessageBoundary);
                }
            }
            Event::Completed { response, .. } => {
                response.validate("completed")?;
                let continues = response.policy.continues();
                return self.finish(*response, continues, false).map(Some);
            }
            Event::Incomplete { response } => {
                let reason = response["incomplete_details"]["reason"]
                    .as_str()
                    .unwrap_or("unknown");
                if P::resume_incomplete(reason) {
                    let response =
                        Terminal::deserialize(&response).map_err(|error| invalid(&error))?;
                    response.validate("incomplete")?;
                    return self.finish(response, true, false).map(Some);
                }
                if reason == "max_output_tokens" {
                    let terminal =
                        Terminal::deserialize(&response).map_err(|error| invalid(&error))?;
                    terminal.validate("incomplete")?;
                    let (assistant, _) = self.finish(terminal, false, true)?;
                    return Err(Error::OutputLimit {
                        reason: reason.into(),
                        partial: Box::new(assistant.without_media()?),
                    });
                }
                return Err(Error::Incomplete(reason.into()));
            }
            Event::Failed(event) => return Err(failure(&event["response"]["error"])),
            Event::Error(event) => {
                return Err(failure(
                    event
                        .get("error")
                        .filter(|v| !v.is_null())
                        .unwrap_or(&event),
                ));
            }
            Event::RateLimits { .. }
            | Event::Metadata { .. }
            | Event::SummaryPart { .. }
            | Event::Ignored => {}
        }
        Ok(None)
    }

    fn added(&mut self, index: u64, id: String, kind: String) -> Result<(), Error> {
        if self.open.iter().any(|(seen, _, _)| *seen == index)
            || self.items.iter().any(|&(seen, _)| seen == index)
        {
            return Err(Error::Invalid("output item started twice".into()));
        }
        if self.open.len() == MAX_OUTPUT_ITEMS {
            return Err(Error::Limit(format!(
                "more than {MAX_OUTPUT_ITEMS} output items"
            )));
        }
        if id.is_empty() || kind.is_empty() {
            return Err(Error::Invalid(
                "added output item without id or type".into(),
            ));
        }
        self.open.push((index, id, kind));
        Ok(())
    }

    fn done(&mut self, index: u64, item: Value) -> Result<(), Error> {
        if self.items.iter().any(|&(seen, _)| seen == index) {
            return Err(Error::Invalid(format!("output item {index} arrived twice")));
        }
        if self.items.len() == MAX_OUTPUT_ITEMS {
            return Err(Error::Limit(format!(
                "more than {MAX_OUTPUT_ITEMS} output items"
            )));
        }
        if !item["type"].is_string() {
            return Err(Error::Invalid(format!("output item {index} has no type")));
        }
        if self.open.iter().any(|(open, id, kind)| {
            *open == index
                && (item["id"].as_str() != Some(id) || item["type"].as_str() != Some(kind))
        }) {
            return Err(Error::Invalid("output item changed its id or type".into()));
        }
        self.open.retain(|(open, _, _)| *open != index);
        self.items.push((index, item));
        Ok(())
    }

    fn finish(
        &mut self,
        response: Terminal<P>,
        continues: bool,
        allow_incomplete: bool,
    ) -> Result<(super::Reply, String), Error> {
        if let Some((index, _, _)) = self.open.first() {
            if allow_incomplete {
                return Err(Error::Incomplete("max_output_tokens".into()));
            }
            return Err(Error::Invalid(format!(
                "the response completed with output item {index} unfinished"
            )));
        }
        self.items.sort_by_key(|&(index, _)| index);
        let output = &response.output;
        if !(P::STREAMED_OUTPUT_ONLY && output.is_empty())
            && (output.len() != self.items.len()
                || self.items.iter().zip(output).enumerate().any(
                    |(at, ((index, item), terminal))| {
                        usize::try_from(*index) != Ok(at) || !same_output_item(item, terminal)
                    },
                ))
        {
            return Err(Error::Invalid(
                "terminal response output does not match completed output items".into(),
            ));
        }
        let mut item_ids = std::collections::HashSet::new();
        if !self
            .items
            .iter()
            .filter_map(|(_, item)| item["id"].as_str())
            .all(|id| item_ids.insert(id))
        {
            return Err(Error::Invalid("duplicate output item id".into()));
        }
        let parts: Vec<_> = std::mem::take(&mut self.items)
            .into_iter()
            .map(|(_, item)| part(item, self.tool_input, allow_incomplete))
            .collect::<Result<_, _>>()?;
        let refused = parts.iter().any(|part| {
            part.replay.as_ref().is_some_and(|item| {
                item["content"]
                    .as_array()
                    .is_some_and(|content| content.iter().any(|piece| piece["type"] == "refusal"))
            })
        });
        let assistant = Assistant {
            protocol: crate::provider::Protocol::Responses,
            provider: self.provider.clone(),
            model: self.model.clone(),
            parts,
            usage: response.usage.as_ref().map(ResponsesUsage::usage),
            continues,
            refused,
            served_model: Some(response.model).filter(|served| *served != self.model),
        };
        Ok((assistant, response.id))
    }
}

fn same_output_item(streamed: &Value, terminal: &Value) -> bool {
    if streamed["type"] == "reasoning"
        && streamed["encrypted_content"].is_string()
        && terminal["encrypted_content"].is_string()
        && let (Some(left), Some(right)) = (streamed.as_object(), terminal.as_object())
    {
        left.len() == right.len()
            && left
                .iter()
                .all(|(key, value)| key == "encrypted_content" || right.get(key) == Some(value))
    } else {
        streamed == terminal
    }
}

impl<P> Terminal<P> {
    fn validate(&self, status: &str) -> Result<(), Error> {
        if self.id.is_empty() || self.model.is_empty() {
            return Err(Error::Invalid(
                "terminal response without valid id or model".into(),
            ));
        }
        if self.object != "response" {
            return Err(Error::Invalid(
                "terminal response requires object=response".into(),
            ));
        }
        if self.status != status {
            return Err(Error::Invalid(
                "terminal response status conflicts with event type".into(),
            ));
        }
        if !self.error.is_null() || status == "completed" && !self.incomplete_details.is_null() {
            return Err(Error::Invalid(
                "terminal response has conflicting error or incomplete_details".into(),
            ));
        }
        Ok(())
    }
}

fn part(
    item: Value,
    mode: InputMode,
    allow_incomplete: bool,
) -> Result<Part<crate::history::InlineMedia>, Error> {
    if item["id"].as_str().is_none_or(str::is_empty) {
        return Err(Error::Invalid("output item without id".into()));
    }
    if let Some(status) = item.get("status")
        && status != "completed"
    {
        if allow_incomplete && status == "in_progress" {
            return Err(Error::Incomplete("max_output_tokens".into()));
        }
        if !(allow_incomplete && status == "incomplete") {
            return Err(Error::Invalid(
                "completed output item has non-completed status".into(),
            ));
        }
    }
    let content = match Item::deserialize(&item).map_err(|error| invalid(&error))? {
        Item::Message {
            role,
            status,
            content,
        } => {
            if role != "assistant"
                || (status != "completed" && !(allow_incomplete && status == "incomplete"))
            {
                return Err(Error::Invalid(
                    "completed assistant message requires role assistant and status completed"
                        .into(),
                ));
            }
            Content::Text(
                content
                    .iter()
                    .map(|piece| match piece {
                        MessageContent::OutputText { text, .. } => text.as_str(),
                        MessageContent::Refusal { refusal } => refusal.as_str(),
                    })
                    .collect::<String>()
                    .into(),
            )
        }
        Item::Reasoning { summary, content } => {
            let joined = |pieces: &[ReasoningText], kind: &str| {
                pieces
                    .iter()
                    .filter(|piece| piece.kind == kind)
                    .map(|piece| piece.text.as_str())
                    .collect::<Vec<_>>()
                    .join("\n\n")
            };
            Content::Reasoning(
                match joined(&summary, "summary_text") {
                    summary if summary.is_empty() => {
                        joined(content.as_deref().unwrap_or_default(), "reasoning_text")
                    }
                    summary => summary,
                }
                .into(),
            )
        }
        Item::FunctionCall {
            call_id,
            name,
            arguments,
        } => Content::ToolCall(ToolCall {
            id: call_id,
            name,
            arguments: crate::history::Arguments::from_wire(&arguments),
        }),
        Item::CustomToolCall {
            call_id,
            name,
            input,
        } => {
            let format = mode
                .freeform(&name)
                .ok_or_else(|| Error::Invalid(format!("unexpected custom tool call: {name}")))?;
            Content::ToolCall(ToolCall {
                id: call_id,
                name,
                arguments: (format.arguments)(&input).into(),
            })
        }
        Item::ImageGenerationCall {} => {
            let file = super::media::Attachment::deserialize(&item)
                .map_err(|error| invalid(&error))?
                .file(super::Generation::Image)?;
            return Ok(Part {
                content: Content::Media(file),
                replay: None,
            });
        }
        Item::WebSearchCall {}
        | Item::ReasoningDeadline {}
        | Item::CurrentTimeReminder {}
        | Item::ClockCall {}
        | Item::ClockCallOutput {} => Content::Other,
    };
    Ok(Part {
        content,
        replay: Some(item.into()),
    })
}

pub(super) fn collect_search(parts: &[Part], search: &mut super::search::SearchResult) {
    let item = |part: &Part| {
        part.replay
            .as_deref()
            .and_then(|item| Item::deserialize(item).ok())
    };
    for part in parts {
        let Some(Item::Message { content, .. }) = item(part) else {
            continue;
        };
        for piece in content {
            let MessageContent::OutputText { text, annotations } = piece else {
                continue;
            };
            for annotation in annotations {
                if let Ok(Annotation::UrlCitation {
                    url,
                    title,
                    start_index,
                    end_index,
                }) = Annotation::deserialize(&annotation)
                {
                    let claim = super::search::span(&text, start_index, end_index);
                    search.cite(Some(&url), title.as_deref(), &claim);
                }
            }
        }
    }
    for part in parts {
        let Some(replay) = part
            .replay
            .as_deref()
            .filter(|item| item["type"] == "web_search_call")
        else {
            continue;
        };
        let sources = Sources::deserialize(replay)
            .ok()
            .and_then(|sources| sources.action);
        for source in sources.into_iter().flat_map(|action| action.sources) {
            search.source(source.url.as_deref(), source.title.as_deref());
        }
    }
}
