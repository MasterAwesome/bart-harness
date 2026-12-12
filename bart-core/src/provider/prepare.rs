use tokio::sync::Mutex;

use super::{Cache, Error, Provider, Request, Tools};
use crate::history::{Message, ToolDefinition as Definition};

pub(super) async fn run<I: Send + 'static, T: Send + 'static>(
    snapshot: impl FnOnce() -> I,
    encode: impl FnOnce(I) -> Result<T, Error> + Send + 'static,
) -> Result<T, Error> {
    static WORKER: Mutex<()> = Mutex::const_new(());
    let guard = WORKER.lock().await;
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
    request: &Request<'_>,
    encode: impl FnOnce(Snapshot) -> Result<T, Error> + Send + 'static,
) -> Result<T, Error> {
    run(|| Snapshot::new(request), encode).await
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
            max_output_tokens: self.max_output_tokens,
            cache: self.cache.as_ref().map(|(key, window)| Cache {
                key,
                window: *window,
            }),
        }
    }
}
