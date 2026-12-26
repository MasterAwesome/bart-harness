use super::media::{append_pcm, audio, check_length, inline};
use super::{
    Capability, Error, HttpProtocol, Kind, Protocol, Provider, authorize, credential, gemini,
    http_error,
};
use crate::{history::InlineMedia, http_body, runtime::Services};
use base64::{Engine as _, engine::general_purpose::STANDARD};
use reqwest::{Client, Response};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::time::Duration;

#[derive(Clone, Copy, Debug, Deserialize, Serialize, PartialEq, Eq, PartialOrd, Ord)]
#[serde(rename_all = "lowercase")]
pub enum Generation {
    Image,
    Audio,
    Video,
}

impl Generation {
    pub const ALL: [Self; 3] = [Self::Image, Self::Audio, Self::Video];

    pub fn name(self) -> &'static str {
        match self {
            Self::Image => "image",
            Self::Audio => "audio",
            Self::Video => "video",
        }
    }

    #[must_use]
    pub fn label(self) -> &'static str {
        match self {
            Self::Image => "Image generation",
            Self::Audio => "Audio generation",
            Self::Video => "Video generation",
        }
    }

    pub(crate) fn helper(self) -> &'static str {
        match self {
            Self::Image => "image_gen",
            Self::Audio => "audio_gen",
            Self::Video => "video_gen",
        }
    }

    pub(super) fn capability(self) -> Capability {
        match self {
            Self::Image => Capability::ImageOutput,
            Self::Audio => Capability::AudioOutput,
            Self::Video => Capability::VideoOutput,
        }
    }

    pub(super) fn from_mime(mime: &str) -> Option<Self> {
        match Capability::input(mime) {
            Capability::Image => Some(Self::Image),
            Capability::Audio => Some(Self::Audio),
            Capability::Video => Some(Self::Video),
            _ => None,
        }
    }

    pub(super) fn accepts(self, file: &InlineMedia) -> bool {
        Self::from_mime(file.media_type()) == Some(self)
    }
}

#[derive(Clone, Debug, Deserialize, Serialize, PartialEq, Eq)]
#[serde(untagged, deny_unknown_fields)]
pub enum Generator {
    Hosted {
        provider: String,
    },
    Model {
        provider: String,
        model: String,
        method: GenerationMethod,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        voice: Option<String>,
    },
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum GenerationMethod {
    Hosted,
    Chat,
    StreamingAudio,
    Images,
    ImageGenerations,
    Speech,
    Videos,
    Content,
    Interactions,
}

use GenerationMethod as Method;

impl Method {
    #[must_use]
    pub fn label(self) -> &'static str {
        match self {
            Self::Hosted => "Hosted image tool",
            Self::Chat => "Native chat output",
            Self::StreamingAudio => "Streaming chat audio",
            Self::Content => "Native content",
            Self::Interactions => "Interactions",
            Self::Images | Self::ImageGenerations | Self::Speech | Self::Videos => self.path(),
        }
    }

    fn path(self) -> &'static str {
        match self {
            Self::Hosted => "/responses",
            Self::Chat | Self::StreamingAudio => "/chat/completions",
            Self::Content => ":generateContent",
            Self::Interactions => "/interactions",
            Self::Images => "/images",
            Self::ImageGenerations => "/images/generations",
            Self::Speech => "/audio/speech",
            Self::Videos => "/videos",
        }
    }

    pub(crate) fn accepts_references(self) -> bool {
        !matches!(self, Self::ImageGenerations | Self::Speech)
    }
}

#[derive(Clone, Copy, Default, Debug, Eq, PartialEq)]
pub(super) struct Routes(Option<u16>);

impl Routes {
    pub(super) fn advertised(paths: &Value) -> Self {
        let endpoints = paths
            .as_array()
            .filter(|paths| paths.iter().any(Value::is_string));
        let methods = endpoints.map(|paths| {
            [
                Method::Hosted,
                Method::Chat,
                Method::StreamingAudio,
                Method::Images,
                Method::ImageGenerations,
                Method::Speech,
                Method::Videos,
                Method::Content,
                Method::Interactions,
            ]
            .into_iter()
            .filter(|m| {
                paths
                    .iter()
                    .filter_map(Value::as_str)
                    .any(|s| s.trim_end_matches('/').ends_with(m.path()))
            })
            .fold(0, |mask, method| mask | 1 << method as u8)
        });
        Self(methods)
    }

    pub(super) fn restrict(&mut self, method: Method) {
        self.0 = Some(self.0.unwrap_or(u16::MAX) & (1 << method as u8));
    }

    fn allows(self, method: Method) -> bool {
        self.0.is_none_or(|mask| mask & (1 << method as u8) != 0)
    }

    pub(super) fn dedicated(self, kind: Generation) -> bool {
        self.0.is_some()
            && match kind {
                Generation::Image => {
                    self.allows(Method::Images) || self.allows(Method::ImageGenerations)
                }
                Generation::Audio => self.allows(Method::Speech),
                Generation::Video => self.allows(Method::Videos),
            }
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum GenerationSupport {
    Advertised,
    Unverified,
    Unsupported,
}

impl Provider {
    #[must_use]
    pub fn generation_methods(&self, kind: Generation) -> &'static [Method] {
        use Generation::{Audio, Image, Video};
        use Method::{
            Chat, Content, Hosted, ImageGenerations, Images, Interactions, Speech, StreamingAudio,
            Videos,
        };
        match self.kind {
            Kind::Chatgpt(_) if kind == Image => &[Hosted],
            Kind::Chatgpt(_) | Kind::Claude => &[],
            Kind::Custom { protocol, .. } => match (protocol, kind) {
                (HttpProtocol::Messages, _) => &[],
                (HttpProtocol::Gemini, Image | Audio) => &[Content],
                (HttpProtocol::Gemini, Video) => &[Interactions],
                (HttpProtocol::Responses, Image) => &[Hosted, ImageGenerations, Images, Chat],
                (HttpProtocol::Chat, Image) => &[Chat, ImageGenerations, Images],
                (HttpProtocol::Chat | HttpProtocol::Responses, Audio) => {
                    &[StreamingAudio, Speech, Chat]
                }
                (HttpProtocol::Chat | HttpProtocol::Responses, Video) => &[Videos, Chat],
            },
        }
    }

    #[must_use]
    pub fn hosted_only(&self, kind: Generation) -> bool {
        self.generation_methods(kind) == [Method::Hosted]
    }

    pub fn generation_options(
        &self,
        model: &super::Model,
        kind: Generation,
    ) -> impl Iterator<Item = Method> + use<> {
        let media = model.media;
        self.generation_methods(kind)
            .iter()
            .copied()
            .filter(move |&method| {
                media.routes.allows(method)
                    && if method == Method::Hosted {
                        media.mixed()
                    } else {
                        media.get(kind.capability()) != Some(false)
                    }
            })
    }

    #[must_use]
    pub fn generation_support(&self, model: &super::Model, kind: Generation) -> GenerationSupport {
        let mut support = GenerationSupport::Unsupported;
        for method in self.generation_options(model, kind) {
            if method != Method::Hosted && model.media.get(kind.capability()) == Some(true) {
                return GenerationSupport::Advertised;
            }
            support = GenerationSupport::Unverified;
        }
        support
    }
}

impl Generator {
    #[must_use]
    pub fn provider(&self) -> &str {
        match self {
            Self::Hosted { provider } | Self::Model { provider, .. } => provider,
        }
    }

    pub(crate) fn model(&self) -> Option<&str> {
        match self {
            Self::Hosted { .. } => None,
            Self::Model { model, .. } => Some(model),
        }
    }

    #[must_use]
    pub fn method(&self) -> Method {
        match self {
            Self::Hosted { .. } => Method::Hosted,
            Self::Model { method, .. } => *method,
        }
    }

    pub(crate) fn supported_by(&self, provider: &Provider, kind: Generation) -> bool {
        match self {
            Self::Hosted { .. } => provider.hosted_only(kind),
            Self::Model { model, method, .. } => {
                !model.trim().is_empty() && provider.generation_methods(kind).contains(method)
            }
        }
    }

    #[must_use]
    pub(crate) fn in_turn(&self, kind: Generation, provider: &Provider, model: &str) -> bool {
        self.provider() == provider.name()
            && self.supported_by(provider, kind)
            && self.model().is_none_or(|id| id == model)
            && matches!(
                (provider.protocol(), kind, self.method()),
                (Protocol::Responses, Generation::Image, Method::Hosted)
                    | (Protocol::Chat, Generation::Image, Method::Chat)
                    | (Protocol::Gemini, Generation::Image, Method::Content)
            )
    }
}

pub(crate) struct GeneratorRoute {
    pub(crate) client: Client,
    pub(crate) services: Services,
    pub(crate) provider: Provider,
    pub(crate) target: Generator,
    pub(crate) text_output: Option<bool>,
}

pub(crate) struct Output {
    pub(crate) files: Vec<InlineMedia>,
    pub(crate) text: String,
}

struct Plan {
    path: String,
    body: Vec<u8>,
    stream: bool,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct GenerationRequest {
    pub(crate) kind: Generation,
    pub(crate) prompt: String,
    pub(crate) references: Vec<String>,
}

impl GenerationRequest {
    pub(crate) fn timeout(&self) -> Duration {
        match self.kind {
            Generation::Video => Duration::from_mins(30),
            Generation::Image | Generation::Audio => super::IDLE_TIMEOUT,
        }
    }

    fn inputs(references: Vec<String>, method: Method) -> Result<Vec<Value>, Error> {
        if !references.is_empty() && !method.accepts_references() {
            return Err(Error::Invalid(
                "this generator requires a text prompt without references".into(),
            ));
        }
        let mut parts = Vec::with_capacity(references.len() + 1);
        let mut remaining = crate::history::MAX_MEDIA_BYTES;
        for encoded in references {
            check_length(&encoded, remaining)?;
            let bytes = STANDARD
                .decode(&encoded)
                .map_err(|_| Error::Invalid("invalid reference data".into()))?;
            remaining = remaining
                .checked_sub(bytes.len())
                .ok_or_else(|| Error::Limit("generation references exceed 32 MiB".into()))?;
            let file = InlineMedia::new(bytes, None, String::new()).map_err(Error::Invalid)?;
            let reference = super::media::Input {
                mime: file.media_type(),
                name: &format!("reference-{}.{}", parts.len() + 1, file.extension()),
                data: encoded,
            };
            parts.push(match method {
                Method::Content => reference.content(),
                Method::Interactions => {
                    let kind = Generation::from_mime(reference.mime).ok_or_else(|| {
                        Error::Invalid("expected image, audio or video reference".into())
                    })?;
                    let mut part = json!({"type": kind, "mime_type": reference.mime});
                    part["data"] = reference.data.into();
                    part
                }
                Method::Hosted => reference.responses(super::ImageDetail::Omit),
                Method::Images | Method::Videos
                    if Capability::input(reference.mime) != Capability::Image =>
                {
                    return Err(Error::Invalid(
                        "this generator only accepts reference images".into(),
                    ));
                }
                Method::Images | Method::Videos => reference
                    .chat(super::ImageDetail::Omit)
                    .map_err(Error::media_file)?,
                _ => reference
                    .chat(super::ImageDetail::High)
                    .map_err(Error::media_file)?,
            });
        }

        Ok(parts)
    }

    fn plan(
        self,
        model: &str,
        method: Method,
        voice: Option<&str>,
        stream: bool,
        mixed: bool,
    ) -> Result<Plan, Error> {
        let Self {
            kind,
            prompt,
            references,
        } = self;
        if prompt.trim().is_empty() {
            return Err(Error::Invalid("generation requires a prompt".into()));
        }
        let mut parts = Self::inputs(references, method)?;
        let path = if method == Method::Content {
            gemini::path(model, false)?
        } else {
            method.path().into()
        };
        let user = |field, parts| Value::Array(vec![super::media::message("user", field, parts)]);
        let mut body = match method {
            Method::Interactions => {
                parts.push(json!({"type":"text","text":prompt}));
                let mut body = json!({"model": model, "store": false});
                body["input"] = Value::Array(parts);
                body
            }
            Method::Content => {
                parts.push(json!({"text": prompt}));
                let mut body = json!({
                    "generationConfig": {"responseModalities": [kind.name().to_ascii_uppercase()]}
                });
                body["contents"] = user("parts", parts);
                body
            }
            Method::Images | Method::ImageGenerations | Method::Videos => {
                let mut body = json!({"model": model, "prompt": prompt});
                if method == Method::Images {
                    body["response_format"] = "b64_json".into();
                }
                if !parts.is_empty() {
                    body["input_references"] = Value::Array(parts);
                }
                body
            }
            Method::Speech => {
                json!({"model": model, "input": prompt})
            }
            Method::Hosted => {
                parts.push(json!({"type": "input_text", "text": prompt}));
                let mut body = json!({
                    "model": model,
                    "instructions": "Generate the requested image.", "store": false, "stream": stream,
                    "tools": [{"type": "image_generation"}], "tool_choice": {"type": "image_generation"}
                });
                body["input"] = user("content", parts);
                body
            }
            Method::Chat | Method::StreamingAudio => {
                parts.push(json!({"type": "text", "text": prompt}));
                let mut body = json!({
                    "model": model, "modalities": super::chat::modalities(kind, mixed)
                });
                body["messages"] = user("content", parts);
                if kind == Generation::Audio {
                    let streaming = method == Method::StreamingAudio;
                    body["audio"] = json!({"format": if streaming {"pcm16"} else {"wav"}});
                    body["stream"] = streaming.into();
                }
                body
            }
        };
        if kind == Generation::Audio
            && let Some(voice) = voice
        {
            match method {
                Method::Speech => body["voice"] = voice.into(),
                Method::Chat | Method::StreamingAudio => {
                    body["audio"]["voice"] = voice.into();
                }
                Method::Content => {
                    body["generationConfig"]["speechConfig"]["voiceConfig"]["prebuiltVoiceConfig"]
                        ["voiceName"] = voice.into();
                }
                _ => {}
            }
        }
        Ok(Plan {
            path,
            stream: body["stream"] == true,
            body: super::prepare::json_body(&body)?,
        })
    }
}

async fn read(response: Response) -> Result<Vec<u8>, Error> {
    if !response.status().is_success() {
        return Err(http_error(response).await);
    }
    http_body::read(
        response,
        super::RESPONSE_BYTES,
        tokio::time::Instant::now() + super::IDLE_TIMEOUT,
    )
    .await
    .map_err(|e| match e {
        http_body::Error::Overflow => Error::Limit("media response exceeds 128 MiB".into()),
        http_body::Error::Deadline => Error::Interrupted("media response timed out".into()),
        http_body::Error::Transport(error) => Error::Transport(error),
    })
}

fn parse(bytes: &[u8]) -> Result<Value, Error> {
    serde_json::from_slice(bytes)
        .map_err(|e| Error::Invalid(format!("invalid generation response: {e}")))
}

impl GeneratorRoute {
    async fn mixed(&self, model: &str) -> bool {
        if !matches!(self.target.method(), Method::Chat | Method::StreamingAudio)
            || self.text_output == Some(false)
        {
            return false;
        }
        super::model(&self.client, &self.services, &self.provider, model)
            .await
            .ok()
            .flatten()
            .is_none_or(|entry| entry.media.mixed())
    }

    pub(crate) async fn generate(
        &self,
        request: GenerationRequest,
        progress: impl FnMut(&str),
    ) -> Result<Output, Error> {
        let client = &self.client;
        let endpoint = self
            .provider
            .http()
            .ok_or_else(|| Error::Invalid("no generation endpoint".into()))?;
        let timeout = request.timeout();
        let kind = request.kind;
        let method = self.target.method();
        let stream = endpoint.codex();
        let (model, voice) = match &self.target {
            Generator::Hosted { .. } => (
                super::catalog::hosted_controller(client, &self.services, &self.provider, kind)
                    .await?,
                None,
            ),
            Generator::Model { model, voice, .. } => (model.clone(), voice.clone()),
        };
        let mixed = self.mixed(&model).await;
        let plan = tokio::task::spawn_blocking(move || {
            request.plan(&model, method, voice.as_deref(), stream, mixed)
        })
        .await
        .map_err(|e| Error::Invalid(e.to_string()))??;
        let mut resolved = credential(client, &self.services, &self.provider).await?;
        let send = async {
            let url = endpoint.url(&plan.path);
            let mut replay = true;
            let response = loop {
                let credential = resolved.as_ref();
                let cookies = &self.services.providers.cookies;
                let mut post = authorize(
                    client.post(url.clone()),
                    &url,
                    endpoint,
                    credential,
                    cookies,
                )?;
                if endpoint.codex() {
                    post = post.header("version", self.services.providers.version.get());
                }
                let response = post
                    .timeout(super::IDLE_TIMEOUT)
                    .header(reqwest::header::CONTENT_TYPE, "application/json")
                    .body(plan.body.clone())
                    .send()
                    .await
                    .map_err(Error::Transport)?;
                super::http::store_cookies(&url, credential, response.headers(), cookies);
                if !response.status().is_success() {
                    let error = http_error(response).await;
                    if let Some(issued) = error.reject_credential(credential)
                        && std::mem::take(&mut replay)
                        && let Some(fresh) =
                            super::refresh_credential(&self.services, &self.provider, issued)
                                .await?
                    {
                        resolved = Some(fresh);
                        continue;
                    }
                    return Err(error);
                }
                break response;
            };
            let stream = match response
                .headers()
                .get(reqwest::header::CONTENT_TYPE)
                .and_then(|value| value.to_str().ok())
                .and_then(|value| value.split(';').next())
            {
                Some(mime) if mime.trim().eq_ignore_ascii_case("text/event-stream") => true,
                Some(mime) if mime.trim().eq_ignore_ascii_case("application/json") => false,
                _ => plan.stream,
            };
            if stream {
                let (parts, pcm) = stream_parts(response).await?;
                return tokio::task::spawn_blocking(move || decode(&parts, pcm, kind))
                    .await
                    .map_err(|e| Error::Invalid(e.to_string()))?;
            }
            let bytes = read(response).await?;
            if method == Method::Speech {
                return binary(bytes, kind);
            }
            if method == Method::Videos {
                return video(
                    client,
                    &self.services,
                    &self.provider,
                    endpoint,
                    &mut resolved,
                    parse(&bytes)?,
                    progress,
                )
                .await;
            }
            tokio::task::spawn_blocking(move || decode(&response_parts(&bytes)?, Vec::new(), kind))
                .await
                .map_err(|e| Error::Invalid(e.to_string()))?
        };
        let result = tokio::time::timeout(timeout, send)
            .await
            .map_err(|_| Error::Interrupted("generation timed out".into()))?;
        result.map_err(|e| e.sanitized(resolved.as_ref()))
    }
}

async fn video(
    client: &Client,
    services: &Services,
    provider: &Provider,
    endpoint: super::HttpEndpoint<'_>,
    resolved: &mut Option<super::Resolved>,
    job: Value,
    mut progress: impl FnMut(&str),
) -> Result<Output, Error> {
    let id = job["id"]
        .as_str()
        .filter(|id| {
            !id.is_empty()
                && id
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b"-_".contains(&b))
        })
        .ok_or_else(|| Error::Invalid("missing video job ID".into()))?
        .to_owned();
    progress(&id);
    let videos = endpoint.url("/videos/");
    let job_url = |value: &Value| {
        value
            .as_str()
            .and_then(|s| reqwest::Url::parse(s).ok())
            .filter(|url| {
                url.origin() == videos.origin()
                    && url.username().is_empty()
                    && url.password().is_none()
                    && url.path().starts_with(videos.path())
            })
            .ok_or_else(|| Error::Invalid("missing or invalid video job URL".into()))
    };
    let mut get = async |url: &reqwest::Url| {
        let mut replay = true;
        loop {
            let credential = resolved.as_ref();
            let cookies = &services.providers.cookies;
            let response = authorize(client.get(url.clone()), url, endpoint, credential, cookies)?
                .timeout(super::IDLE_TIMEOUT)
                .send()
                .await
                .map_err(Error::Transport)?;
            super::http::store_cookies(url, credential, response.headers(), cookies);
            if !response.status().is_success() {
                let error = http_error(response).await;
                if let Some(issued) = error.reject_credential(credential)
                    && std::mem::take(&mut replay)
                    && let Some(fresh) =
                        super::refresh_credential(services, provider, issued).await?
                {
                    *resolved = Some(fresh);
                    continue;
                }
                return Err(error);
            }
            return read(response).await;
        }
    };
    let polling = match job.get("polling_url") {
        Some(url) => job_url(url)?,
        None => endpoint.url(&format!("/videos/{id}")),
    };
    let mut delay = Duration::from_secs(2);
    let mut status = job;
    loop {
        match status["status"].as_str() {
            Some("completed" | "succeeded") => {
                let url = match status["unsigned_urls"].get(0) {
                    Some(url) => job_url(url)?,
                    None => endpoint.url(&format!("/videos/{id}/content")),
                };
                return binary(get(&url).await?, Generation::Video);
            }
            Some("pending" | "processing" | "queued" | "in_progress" | "running") => {}
            None if status.get("polling_url").is_some() => {}
            _ => {
                let detail = status["error"]
                    .as_str()
                    .or_else(|| status["error"]["message"].as_str())
                    .filter(|s| !s.trim().is_empty());
                return Err(Error::Invalid(match detail {
                    Some(detail) => format!("video job {id} failed: {detail}"),
                    None => format!("video job {id} did not complete"),
                }));
            }
        }
        tokio::time::sleep(delay).await;
        delay = (delay * 2).min(Duration::from_secs(30));
        status = parse(&get(&polling).await?)?;
    }
}

fn binary(bytes: Vec<u8>, kind: Generation) -> Result<Output, Error> {
    let file = InlineMedia::new(bytes, None, String::new()).map_err(Error::Invalid)?;
    if !kind.accepts(&file) {
        return Err(Error::Invalid(format!(
            "unexpected generated file type {}",
            file.media_type()
        )));
    }
    Ok(Output {
        files: vec![file],
        text: String::new(),
    })
}

async fn stream_parts(mut response: Response) -> Result<(Vec<Value>, Vec<u8>), Error> {
    let mut parts = Vec::new();
    let mut pcm = Vec::new();
    let mut transcript = String::new();
    let mut saw_stop = false;
    let mut decoder = super::sse::Decoder::default();
    while let Some(bytes) = response.chunk().await.map_err(Error::Transport)? {
        let completed = decoder.push(&bytes, |data| {
            if data == "[DONE]" {
                return Ok(Some(()));
            }
            let mut event = parse(data.as_bytes())?;
            let finish_reason = event["choices"][0]["finish_reason"]
                .as_str()
                .filter(|s| !s.is_empty());
            if !event["error"].is_null() || finish_reason.is_some_and(|s| s != "stop") {
                return Err(Error::Invalid("generation failed".into()));
            }
            if finish_reason == Some("stop") {
                saw_stop = true;
            }
            match event["type"].as_str() {
                Some("response.output_item.done") => parts.push(event["item"].take()),
                Some("response.completed") => {
                    if let Some(output) = event
                        .pointer_mut("/response/output")
                        .and_then(Value::as_array_mut)
                        && !output.is_empty()
                    {
                        parts = std::mem::take(output);
                    }
                    return Ok(Some(()));
                }
                Some("response.failed" | "response.incomplete" | "error") => {
                    return Err(Error::Invalid("generation failed".into()));
                }
                _ => {
                    if let Some(delta) = event.pointer_mut("/choices/0/delta") {
                        if let Some(text) = delta["content"].as_str() {
                            transcript.push_str(text);
                        } else if let Some(items) =
                            delta.get_mut("content").and_then(Value::as_array_mut)
                        {
                            parts.append(items);
                        }
                        if let Some(text) = delta["audio"]["transcript"].as_str() {
                            transcript.push_str(text);
                        }
                        if let Some(data) = delta["audio"]["data"].as_str() {
                            append_pcm(&mut pcm, data)?;
                        }
                        append_files(delta, &mut parts);
                    }
                }
            }
            Ok(None)
        })?;
        if completed.is_some() {
            if !transcript.is_empty() {
                parts.push(json!({"text": transcript}));
            }
            return Ok((parts, pcm));
        }
    }
    if saw_stop {
        if !transcript.is_empty() {
            parts.push(json!({"text": transcript}));
        }
        return Ok((parts, pcm));
    }
    Err(Error::Interrupted("incomplete media stream".into()))
}

fn append_files(message: &mut Value, parts: &mut Vec<Value>) {
    for key in ["images", "videos"] {
        if let Some(items) = message.get_mut(key).and_then(Value::as_array_mut) {
            parts.append(items);
        }
    }
}

fn response_parts(bytes: &[u8]) -> Result<Vec<Value>, Error> {
    let mut parts = Vec::new();
    let mut body = parse(bytes)?;
    if !body["error"].is_null()
        || body["choices"][0]["finish_reason"]
            .as_str()
            .is_some_and(|s| !s.is_empty() && s != "stop")
        || body["status"]
            .as_str()
            .is_some_and(|s| !matches!(s, "completed" | "succeeded"))
        || body["candidates"][0]["finishReason"]
            .as_str()
            .is_some_and(|s| s != "STOP")
    {
        return Err(Error::Invalid("generation did not complete".into()));
    }
    if let Some(path) = [
        "/candidates/0/content/parts",
        "/output",
        "/outputs",
        "/steps",
        "/data",
    ]
    .into_iter()
    .find(|path| body.pointer(path).is_some_and(Value::is_array))
        && let Some(array) = body.pointer_mut(path).and_then(Value::as_array_mut)
    {
        parts.append(array);
    } else if let Some(message) = body.pointer_mut("/choices/0/message") {
        let mut msg = message.take();
        if let Some(text) = msg["content"].as_str() {
            parts.push(json!({"text":text}));
        }
        if let Some(content) = msg.get_mut("content").and_then(Value::as_array_mut) {
            parts.append(content);
        }
        if !msg["audio"].is_null() {
            if let Some(transcript) = msg["audio"]["transcript"].as_str() {
                parts.push(json!({"text":transcript}));
            }
            parts.push(msg["audio"].take());
        }
        append_files(&mut msg, &mut parts);
    } else {
        parts.push(body);
    }
    Ok(parts)
}

fn decode(parts: &[Value], pcm: Vec<u8>, kind: Generation) -> Result<Output, Error> {
    let mut files = Vec::new();
    let mut text = String::new();
    let visible = |part: &&Value| {
        part["thought"] != true && !matches!(part["type"].as_str(), Some("reasoning" | "thought"))
    };
    for part in parts
        .iter()
        .filter(visible)
        .flat_map(|part| {
            part["content"]
                .as_array()
                .map_or_else(|| std::slice::from_ref(part), Vec::as_slice)
        })
        .filter(visible)
    {
        if let Some(piece) = part["text"].as_str() {
            text.push_str(piece);
        }
        if let Some(file) = inline(part)? {
            files.push(file);
        }
    }
    if !pcm.is_empty() {
        files.push(audio(pcm)?);
    }
    if !files.iter().any(|file| kind.accepts(file)) {
        return Err(Error::Invalid(
            "provider returned no requested media".into(),
        ));
    }
    Ok(Output { files, text })
}
