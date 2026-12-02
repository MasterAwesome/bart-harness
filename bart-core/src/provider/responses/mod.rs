use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use super::{Delta, Error, Request};
use crate::history::{
    Assistant, Content, Message, Part, ToolCall, ToolDefinition as Definition, Usage,
};
use crate::preferences::InputMode;

const MAX_OUTPUT_ITEMS: usize = 4096;

#[derive(Deserialize)]
struct CodexList {
    models: Vec<Value>,
}

#[derive(Deserialize)]
struct CodexModel {
    slug: String,
    display_name: Option<String>,
    priority: Option<i64>,
    #[serde(default)]
    visibility: Value,
    context_window: Option<u64>,
    max_context_window: Option<u64>,
    #[serde(default)]
    supported_reasoning_levels: Vec<Level>,
    default_reasoning_level: Option<String>,
    supports_reasoning_summary_parameter: Option<bool>,
    #[serde(default)]
    support_verbosity: bool,
    default_verbosity: Option<String>,
    service_tiers: Option<Value>,
    input_modalities: Option<Value>,
}

#[derive(Deserialize)]
struct Level {
    effort: String,
}

pub(super) fn service_tiers(values: &Value) -> Vec<super::ServiceTier> {
    let mut tiers: Vec<super::ServiceTier> = Vec::new();
    for value in values.as_array().into_iter().flatten() {
        let Some(id) = value.get("id").unwrap_or(value).as_str() else {
            continue;
        };
        let id = id.trim();
        if id.is_empty() || tiers.iter().any(|seen| seen.id == id) {
            continue;
        }
        let description = value
            .get("description")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|text| !text.is_empty())
            .map(str::to_owned);
        tiers.push(super::ServiceTier {
            id: id.to_owned(),
            description,
        });
    }
    tiers
}

pub(super) fn codex_models(list: &Value) -> Result<Vec<super::Model>, Error> {
    let list = CodexList::deserialize(list)
        .map_err(|error| Error::Invalid(format!("invalid model list: {error}")))?;
    let mut listed: Vec<(i64, super::Model)> = list
        .models
        .iter()
        .filter_map(|model| CodexModel::deserialize(model).ok())
        .map(|model| {
            (
                model.priority.unwrap_or(i64::MAX),
                super::Model {
                    id: model.slug,
                    visibility: super::Visibility::parse(&model.visibility),
                    name: model.display_name,
                    service_tiers: model
                        .service_tiers
                        .as_ref()
                        .map_or_else(Vec::new, service_tiers),
                    efforts: model
                        .supported_reasoning_levels
                        .into_iter()
                        .map(|level| level.effort)
                        .collect(),
                    default_effort: model.default_reasoning_level,
                    summaries: model.supports_reasoning_summary_parameter,
                    verbosity: model.default_verbosity.filter(|_| model.support_verbosity),
                    images: model
                        .input_modalities
                        .as_ref()
                        .and_then(super::ImageInput::from_modalities)
                        .unwrap_or(super::ImageInput::Supported),
                    context_window: model.context_window,
                    max_context_window: model.max_context_window,
                    max_output_tokens: None,
                },
            )
        })
        .collect();
    listed.sort_by_key(|(priority, _)| *priority);
    Ok(listed.into_iter().map(|(_, model)| model).collect())
}

pub(super) fn openai_api(url: &reqwest::Url) -> bool {
    super::at(url, "api.openai.com", "/v1")
}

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
    #[serde(skip_serializing_if = "Option::is_none")]
    store: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    include: Option<Vec<&'static str>>,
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
struct Reasoning {
    effort: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    summary: Option<&'static str>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
struct Text {
    verbosity: String,
}

// Keep routing fields first so gateways can inspect them before large input arrays.
#[derive(Serialize)]
pub(super) struct Payload<'a> {
    #[serde(rename = "type", skip_serializing_if = "Option::is_none")]
    kind: Option<&'static str>,
    #[serde(flatten)]
    routing: &'a Routing,
    #[serde(skip_serializing_if = "Option::is_none")]
    previous_response_id: Option<&'a str>,
    input: Vec<Value>,
    #[serde(flatten)]
    rest: &'a StableOptions,
    #[serde(skip_serializing_if = "Option::is_none")]
    generate: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    client_metadata: Option<BTreeMap<String, String>>,
}

impl Options {
    pub(super) fn payload<'a>(
        &'a self,
        kind: Option<&'static str>,
        previous_response_id: Option<&'a str>,
        input: Vec<Value>,
        generate: Option<bool>,
        client_metadata: Option<BTreeMap<String, String>>,
    ) -> Payload<'a> {
        Payload {
            kind,
            routing: &self.routing,
            previous_response_id,
            input,
            rest: &self.rest,
            generate,
            client_metadata,
        }
    }

    pub(super) fn input(&self, request: &Request, start: usize) -> std::io::Result<Vec<Value>> {
        let mut items = Vec::new();
        for (index, message) in request.history.iter().enumerate().skip(start) {
            match message {
                Message::User(_)
                | Message::UserSource(_)
                | Message::Instruction(_)
                | Message::Skill(_)
                | Message::Notification(_) => {
                    let text = message.model_text();
                    items.push(json!({
                        "type": "message",
                        "role": "user",
                        "content": [{ "type": "input_text", "text": text }],
                    }));
                }
                Message::Image(image) => {
                    let mut content = Vec::new();
                    if !image.label.is_empty() {
                        content.push(json!({ "type": "input_text", "text": image.label }));
                    }
                    content.push(json!({ "type": "input_image", "image_url": image.url()? }));
                    items.push(json!({ "type": "message", "role": "user", "content": content }));
                }
                Message::Assistant(assistant) => {
                    let same_model = request.same_model(assistant);
                    for part in &assistant.parts {
                        match &part.replay {
                            Some(item)
                                if same_model
                                    && (self.tool_input == InputMode::Custom
                                        || item["type"] != "custom_tool_call") =>
                            {
                                items.push((**item).clone());
                            }
                            _ => items.extend(rebuild(&part.content)),
                        }
                    }
                }
                Message::ToolResult(result) => {
                    let custom = self.tool_input == InputMode::Custom
                        && custom_output(request, index, &result.call_id);
                    items.push(json!({
                        "type": if custom { "custom_tool_call_output" } else { "function_call_output" },
                        "call_id": result.call_id,
                        "output": result.output,
                    }));
                }
            }
        }
        Ok(items)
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

pub(super) fn options(request: &Request, endpoint: &reqwest::Url, codex: bool) -> Options {
    let tool_input = request.tool_input;
    let openai = codex || openai_api(endpoint);
    let service_tier = request.service_tier.map(str::to_owned);
    let mut include = Vec::new();
    let store = openai.then_some(false);
    if openai {
        include.push("reasoning.encrypted_content");
    }
    let (tools, tool_choice, parallel_tool_calls) = match request.tools {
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
    Options {
        routing: Routing {
            model: request.model.to_owned(),
            stream: true,
            service_tier,
        },
        rest: StableOptions {
            instructions: (!request.instructions.is_empty())
                .then(|| request.instructions.to_owned()),
            max_output_tokens: request.max_output_tokens.filter(|_| !codex),
            tools,
            tool_choice,
            parallel_tool_calls,
            reasoning: request.reasoning_effort.map(|effort| Reasoning {
                effort: effort.to_owned(),
                summary: request.summaries.then_some("auto"),
            }),
            store,
            include: (!include.is_empty()).then_some(include),
            prompt_cache_key: request
                .cache
                .filter(|_| openai)
                .map(|cache| cache.key.to_owned()),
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

fn rebuild(content: &Content) -> Option<Value> {
    match content {
        Content::Text(text) => {
            Some(json!({ "type": "message", "role": "assistant", "content": text }))
        }
        Content::ToolCall(ToolCall {
            id,
            name,
            arguments,
        }) => Some(json!({
            "type": "function_call",
            "call_id": id,
            "name": name,
            "arguments": arguments.wire(),
        })),
        Content::Reasoning(_) | Content::Other => None,
    }
}

#[derive(Deserialize)]
#[serde(tag = "type")]
enum Event {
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
        response: Box<Terminal>,
    },
    #[serde(rename = "response.incomplete")]
    Incomplete { response: Value },
    #[serde(rename = "response.failed")]
    Failed { response: FailedResponse },
    #[serde(rename = "error")]
    Error {
        error: Option<ApiError>,
        code: Option<String>,
        message: Option<String>,
    },
    #[serde(other)]
    Ignored,
}

#[derive(Deserialize)]
struct ItemHead {
    id: String,
    #[serde(rename = "type")]
    kind: String,
}

#[derive(Deserialize)]
struct FailedResponse {
    error: Option<ApiError>,
}

#[derive(Deserialize)]
struct ApiError {
    code: Option<String>,
    message: Option<String>,
}

impl ApiError {
    fn failure(self) -> Error {
        if self.code.as_deref() == Some(super::CONTEXT_LENGTH_EXCEEDED) {
            return Error::ContextOverflow(self.message.unwrap_or_else(|| "no message".into()));
        }
        Error::Failed {
            code: self.code.unwrap_or_else(|| "unknown".into()),
            message: self.message.unwrap_or_else(|| "no message".into()),
        }
    }
}

#[derive(Deserialize)]
struct Terminal {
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
    end_turn: Option<bool>,
}

#[derive(Deserialize)]
struct ResponsesUsage {
    input_tokens: u64,
    output_tokens: u64,
    input_tokens_details: Option<Details>,
    output_tokens_details: Option<Details>,
    cost: Option<f64>,
}

#[derive(Deserialize)]
struct Details {
    cached_tokens: Option<u64>,
    reasoning_tokens: Option<u64>,
}

impl ResponsesUsage {
    fn usage(&self) -> Usage {
        Usage {
            input_tokens: self.input_tokens,
            cache_read_tokens: self
                .input_tokens_details
                .as_ref()
                .and_then(|d| d.cached_tokens),
            cache_write_tokens: None,
            output_tokens: self.output_tokens,
            reasoning_tokens: self
                .output_tokens_details
                .as_ref()
                .and_then(|d| d.reasoning_tokens),
            cost: self.cost,
            cost_is_estimate: false,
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

pub(super) struct Stream {
    provider: String,
    model: String,
    codex: bool,
    tool_input: InputMode,
    items: Vec<(u64, Value)>,
    open: Vec<(u64, String)>,
}

impl Stream {
    pub(super) fn new(request: &Request, codex: bool) -> Self {
        Self {
            provider: request.provider.name().into(),
            model: request.model.into(),
            tool_input: request.tool_input,
            codex,
            items: Vec::new(),
            open: Vec::new(),
        }
    }

    pub(super) fn event(
        &mut self,
        data: &str,
        on_delta: &mut dyn FnMut(Delta<'_>),
    ) -> Result<Option<Assistant>, Error> {
        if data == "[DONE]" {
            return Ok(None);
        }
        match serde_json::from_str(data).map_err(|error| invalid(&error))? {
            Event::Added {
                output_index, item, ..
            } => {
                if item.kind == "message" {
                    on_delta(Delta::MessageBoundary);
                }
                self.added(output_index, item.id)?;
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
                let message = item["type"] == "message";
                self.done(output_index, item)?;
                if message {
                    on_delta(Delta::MessageBoundary);
                }
            }
            Event::Completed { response, .. } => {
                response.validate("completed")?;
                let continues = self.codex && response.end_turn == Some(false);
                return self.finish(*response, continues).map(Some);
            }
            Event::Incomplete { response } => {
                let reason = response["incomplete_details"]["reason"]
                    .as_str()
                    .unwrap_or("unknown");
                if reason == "interrupted" && self.codex {
                    let response =
                        Terminal::deserialize(&response).map_err(|error| invalid(&error))?;
                    response.validate("incomplete")?;
                    return self.finish(response, true).map(Some);
                }
                return Err(Error::Incomplete(reason.into()));
            }
            Event::Failed { response } => {
                return Err(response.error.map_or_else(
                    || Error::Failed {
                        code: "unknown".into(),
                        message: "no message".into(),
                    },
                    ApiError::failure,
                ));
            }
            Event::Error {
                error,
                code,
                message,
            } => {
                return Err(error.unwrap_or(ApiError { code, message }).failure());
            }
            Event::SummaryPart { .. } | Event::Ignored => {}
        }
        Ok(None)
    }

    fn added(&mut self, index: u64, id: String) -> Result<(), Error> {
        if self.open.iter().any(|(seen, _)| *seen == index)
            || self.items.iter().any(|&(seen, _)| seen == index)
        {
            return Err(Error::Invalid("output item started twice".into()));
        }
        if self.open.len() == MAX_OUTPUT_ITEMS {
            return Err(Error::Limit(format!(
                "more than {MAX_OUTPUT_ITEMS} output items"
            )));
        }
        if id.is_empty() {
            return Err(Error::Invalid("added output item without id".into()));
        }
        self.open.push((index, id));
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
        if self
            .open
            .iter()
            .any(|(open, id)| *open == index && item["id"].as_str() != Some(id))
        {
            return Err(Error::Invalid("output item changed its id".into()));
        }
        self.open.retain(|(open, _)| *open != index);
        self.items.push((index, item));
        Ok(())
    }

    fn finish(&mut self, response: Terminal, continues: bool) -> Result<Assistant, Error> {
        if let Some((index, _)) = self.open.first() {
            return Err(Error::Invalid(format!(
                "the response completed with output item {index} unfinished"
            )));
        }
        self.items.sort_by_key(|&(index, _)| index);
        let output = &response.output;
        // The ChatGPT backend sends an empty terminal output after a streamed function call;
        // an empty array repeats nothing, a non-empty one must match what was streamed.
        if !output.is_empty()
            && (output.len() != self.items.len()
                || self.items.iter().enumerate().any(|(at, (index, item))| {
                    usize::try_from(*index) != Ok(at) || output[at] != *item
                }))
        {
            return Err(Error::Invalid(
                "terminal response output does not match completed output items".into(),
            ));
        }
        let parts: Vec<Part> = std::mem::take(&mut self.items)
            .into_iter()
            .map(|(_, item)| part(item, self.tool_input))
            .collect::<Result<_, _>>()?;
        let mut item_ids = std::collections::HashSet::new();
        if !parts
            .iter()
            .filter_map(|part| part.replay.as_ref()?["id"].as_str())
            .all(|id| item_ids.insert(id))
        {
            return Err(Error::Invalid("duplicate output item id".into()));
        }
        let refused = parts.iter().any(|part| {
            part.replay.as_ref().is_some_and(|item| {
                item["content"]
                    .as_array()
                    .is_some_and(|content| content.iter().any(|piece| piece["type"] == "refusal"))
            })
        });
        Ok(Assistant {
            protocol: crate::provider::Protocol::Responses,
            provider: self.provider.clone(),
            model: self.model.clone(),
            parts,
            usage: response.usage.as_ref().map(ResponsesUsage::usage),
            continues,
            refused,
            served_model: Some(response.model).filter(|served| *served != self.model),
        })
    }
}

impl Terminal {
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

fn part(item: Value, mode: InputMode) -> Result<Part, Error> {
    if item["id"].as_str().is_none_or(str::is_empty) {
        return Err(Error::Invalid("output item without id".into()));
    }
    if item
        .get("status")
        .is_some_and(|status| status != "completed")
    {
        return Err(Error::Invalid(
            "completed output item has non-completed status".into(),
        ));
    }
    let content = match Item::deserialize(&item).map_err(|error| invalid(&error))? {
        Item::Message {
            role,
            status,
            content,
        } => {
            if role != "assistant" || status != "completed" {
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
        Item::WebSearchCall {} => Content::Other,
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
