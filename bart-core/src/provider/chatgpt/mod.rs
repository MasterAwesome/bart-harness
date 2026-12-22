use std::{
    collections::BTreeMap,
    sync::{Arc, OnceLock},
};

use futures_util::{SinkExt as _, StreamExt as _};
use reqwest::{
    Client,
    header::{COOKIE, HeaderMap, HeaderName, HeaderValue},
};
use serde::Serialize;
use serde_json::Value;
use tokio::{sync::Mutex, time};
use tokio_tungstenite::tungstenite::{
    Bytes, Error as WsError, Message, Utf8Bytes, error::ProtocolError,
};

use super::{
    Cache, Delta, Error, IDLE_TIMEOUT, Limits, Observer, RESPONSE_BYTES, Request, Resolved,
    StatusCode, Trace, Window, deliver,
    error::Rejection,
    observe, observe_limits,
    prepare::{self, Snapshot},
    responses,
};
use crate::{
    auth::chatgpt,
    history::{Assistant, Message as Item},
};

pub(super) mod catalog;
#[cfg(test)]
mod tests;
mod upgrade;
mod wire;
use wire::{Create, options};
pub(super) use wire::{Stream, http_body};

const BETA: &str = "responses_websockets=2026-02-06";
pub(super) const TURN_STATE: &str = "x-codex-turn-state";
const TURN_METADATA: &str = "x-codex-turn-metadata";
const MAX_TURN_METADATA_BYTES: usize = 8096;
const EXCLUDE: &str = "tools,usage.attribution";
const EXCLUDE_STREAM_FIELDS: &str = "delta.sequence_number,reasoning.added.encrypted_content";
const CONTINUATION_LOST: [&str; 2] = [
    "previous_response_not_found",
    "websocket_connection_limit_reached",
];

#[derive(Default)]
pub(super) struct Route(Mutex<State>);

#[derive(Clone, Default)]
pub(super) struct Turn {
    pub(super) id: Option<String>,
    pub(super) state: Arc<OnceLock<String>>,
}

#[derive(Clone, Copy)]
pub(super) enum RequestKind<'a> {
    Turn(Option<&'a str>),
    Prewarm,
}

impl<'a> RequestKind<'a> {
    fn turn_id(self) -> Option<&'a str> {
        match self {
            Self::Turn(id) => id,
            Self::Prewarm => Some(""),
        }
    }

    fn label(self) -> &'static str {
        match self {
            Self::Turn(_) => "turn",
            Self::Prewarm => "prewarm",
        }
    }
}

#[derive(Default)]
struct State {
    owner: Option<String>,
    connection: Option<ParkedConnection>,
    turn: Option<Turn>,
    turn_fresh: bool,
    prewarm: Option<Arc<OnceLock<String>>>,
    http: bool,
}

impl State {
    fn sync_owner(&mut self, account_id: &str) {
        if self.owner.as_deref() != Some(account_id) {
            self.connection = None;
            self.prewarm = None;
            if let Some(turn) = &mut self.turn {
                turn.state = Arc::new(OnceLock::new());
            }
            self.owner = Some(account_id.to_owned());
        }
    }

    fn current_turn(&mut self) -> Turn {
        self.turn.get_or_insert_with(Turn::default).clone()
    }

    fn slot(&mut self, generate: bool) -> Slot {
        if generate {
            self.turn_fresh = false;
            let turn = self.current_turn();
            Slot::Turn {
                id: turn.id,
                state: turn.state,
            }
        } else if self.turn_fresh
            && let Some(turn) = &self.turn
        {
            Slot::Prewarm {
                state: Arc::clone(&turn.state),
                save: false,
            }
        } else {
            Slot::Prewarm {
                state: Arc::new(OnceLock::new()),
                save: true,
            }
        }
    }
}

enum Slot {
    Turn {
        id: Option<String>,
        state: Arc<OnceLock<String>>,
    },
    Prewarm {
        state: Arc<OnceLock<String>>,
        save: bool,
    },
}

impl Slot {
    fn kind(&self) -> RequestKind<'_> {
        match self {
            Self::Turn { id, .. } => RequestKind::Turn(id.as_deref()),
            Self::Prewarm { .. } => RequestKind::Prewarm,
        }
    }

    fn state(&self) -> &OnceLock<String> {
        match self {
            Self::Turn { state, .. } | Self::Prewarm { state, .. } => state,
        }
    }
}

struct Connection {
    stream: upgrade::Stream,
    cache: Option<(String, u64)>,
    last: Option<Last>,
}

const KEEPALIVE_INTERVAL: time::Duration = time::Duration::from_secs(25);

struct ParkedConnection {
    wake: tokio::sync::oneshot::Sender<()>,
    task: tokio::task::JoinHandle<Option<Connection>>,
}

impl ParkedConnection {
    fn park(mut connection: Connection) -> Self {
        let (wake, mut stop) = tokio::sync::oneshot::channel();
        let task = tokio::spawn(async move {
            let mut ping = time::interval_at(
                time::Instant::now() + KEEPALIVE_INTERVAL,
                KEEPALIVE_INTERVAL,
            );
            ping.set_missed_tick_behavior(time::MissedTickBehavior::Delay);
            loop {
                enum Action {
                    Ping,
                    FlushPong,
                    FlushClose,
                }
                let action = tokio::select! {
                    biased;
                    _ = &mut stop => return Some(connection),
                    _ = ping.tick() => Action::Ping,
                    frame = connection.stream.next() => match frame?.ok()? {
                        Message::Ping(_) => Action::FlushPong,
                        Message::Close(_) => Action::FlushClose,
                        Message::Pong(_) => continue,
                        _ => return None,
                    },
                };
                let write = async {
                    match action {
                        Action::Ping => connection.stream.send(Message::Ping(Bytes::new())).await,
                        Action::FlushPong | Action::FlushClose => connection.stream.flush().await,
                    }
                };
                tokio::select! {
                    biased;
                    _ = &mut stop => return None,
                    result = time::timeout(KEEPALIVE_INTERVAL, write) => result.ok()?.ok()?,
                }
                if matches!(action, Action::FlushClose) {
                    return None;
                }
            }
        });
        Self { wake, task }
    }

    async fn take(self) -> Option<Connection> {
        drop(self.wake);
        self.task.await.ok().flatten()
    }
}

// What the server stored for `response_id`: the history we sent, its output and the options used.
struct Last {
    response_id: String,
    options: responses::Options,
    prefix: Vec<Item>,
}

struct Prepared {
    text: String,
    options: responses::Options,
    history: Vec<Item>,
    sent: super::negotiate::Sent,
}

enum Outcome {
    Done(Assistant),
    Http(Turn),
}

enum Read {
    Done(Assistant, String),
    Lost(String),
    Downgrade(super::negotiate::Profile),
}

impl Route {
    pub(super) async fn send(
        &self,
        endpoint: super::HttpEndpoint<'_>,
        client: &Client,
        credential: Option<&Resolved>,
        request: &Request<'_>,
        on_delta: &mut impl Observer,
        mut trace: Option<&mut Trace>,
    ) -> Result<Assistant, Error> {
        match receive(
            self,
            endpoint,
            credential,
            request,
            true,
            on_delta,
            trace.as_deref_mut(),
        )
        .await?
        {
            Outcome::Done(assistant) => Ok(assistant),
            Outcome::Http(turn) => {
                super::http::send(
                    endpoint,
                    client,
                    credential,
                    request,
                    Some(&turn),
                    on_delta,
                    trace,
                )
                .await
            }
        }
    }

    pub(super) async fn prewarm(
        &self,
        endpoint: super::HttpEndpoint<'_>,
        credential: Option<&Resolved>,
        request: &Request<'_>,
    ) -> Result<(), Error> {
        let mut ignore = |_: Delta<'_>| {};
        receive(
            self,
            endpoint,
            credential,
            request,
            false,
            &mut ignore,
            None,
        )
        .await
        .map(drop)
    }

    pub(super) async fn begin_turn(&self) -> Result<(), Error> {
        use std::fmt::Write as _;

        let bytes = crate::random::bytes::<16>()
            .map_err(|error| Error::Invalid(format!("no randomness: {error}")))?;
        let mut id = String::with_capacity(32);
        for byte in bytes {
            let _ = write!(id, "{byte:02x}");
        }
        let mut state = self.0.lock().await;
        let slot = state
            .prewarm
            .take()
            .unwrap_or_else(|| Arc::new(OnceLock::new()));
        state.turn = Some(Turn {
            id: Some(id),
            state: slot,
        });
        state.turn_fresh = true;
        Ok(())
    }

    pub(super) async fn http_turn(&self, tokens: &chatgpt::Tokens) -> Turn {
        let mut state = self.0.lock().await;
        state.sync_owner(&tokens.account_id);
        state.current_turn()
    }

    pub(super) async fn fall_back(&self) -> bool {
        let mut state = self.0.lock().await;
        state.connection = None;
        !std::mem::replace(&mut state.http, true)
    }
}

async fn receive(
    route: &Route,
    endpoint: super::HttpEndpoint<'_>,
    credential: Option<&Resolved>,
    request: &Request<'_>,
    generate: bool,
    on_delta: &mut impl Observer,
    mut trace: Option<&mut Trace>,
) -> Result<Outcome, Error> {
    let Some(Resolved::Chatgpt(tokens)) = credential else {
        return Err(Error::wrong_credential());
    };
    let mut state = route.0.lock().await;
    state.sync_owner(&tokens.account_id);
    if state.http {
        return Ok(Outcome::Http(state.current_turn()));
    }
    let slot = state.slot(generate);
    let kind = slot.kind();
    let turn_metadata = turn_metadata_json(request, tokens, kind);
    let mut connection = match state.connection.take() {
        Some(parked) => parked.take().await.filter(|connection| {
            connection
                .cache
                .as_ref()
                .map(|(key, window)| (key.as_str(), *window))
                == request.cache.map(|cache| (cache.key, cache.window))
        }),
        None => None,
    };
    let protocol = endpoint.protocol();
    let endpoint_key = endpoint.url("").to_string();
    let mut floor = super::negotiate::Profile::default();
    let mut retried = false;
    loop {
        let mut conn = if let Some(conn) = connection.take() {
            conn
        } else if let Some(conn) = connect(
            endpoint,
            request,
            tokens,
            turn_metadata.as_deref(),
            on_delta,
        )
        .await?
        {
            conn
        } else {
            state.http = true;
            return Ok(Outcome::Http(state.current_turn()));
        };
        let profile =
            super::negotiate::profile(protocol, &endpoint_key, request.model).merge(floor);
        let effective = Request {
            verbosity: profile.verbosity(request.verbosity),
            image_detail: profile.image_detail(request.image_detail),
            ..*request
        };
        let metadata = client_metadata(
            &effective,
            tokens,
            kind,
            slot.state().get().map(String::as_str),
            turn_metadata.as_deref(),
        );
        let last = conn.last.take();
        let prepared = prepare::encode(&effective, move |snapshot| {
            frame(snapshot, last, metadata, generate)
        })
        .await?;
        if let Some(trace) = &mut trace {
            trace.body(prepared.text.len());
        }
        let sent = time::timeout(IDLE_TIMEOUT, conn.stream.send(Message::text(prepared.text)))
            .await
            .map_err(|_| Error::Interrupted("websocket send timed out".into()))?;
        let outcome = match sent {
            Ok(()) => {
                read(
                    &mut conn,
                    slot.state(),
                    &effective,
                    prepared.sent,
                    floor,
                    on_delta,
                    trace.as_deref_mut(),
                )
                .await?
            }
            Err(error) => Read::Lost(format!("send failed: {error}")),
        };
        match outcome {
            Read::Done(assistant, response_id) => {
                super::negotiate::confirm(protocol, &endpoint_key, request.model, floor);
                let mut prefix = prepared.history;
                match slot {
                    Slot::Turn { .. } => prefix.push(Item::Assistant(assistant.clone())),
                    Slot::Prewarm {
                        state: prewarm,
                        save: true,
                    } => state.prewarm = Some(prewarm),
                    Slot::Prewarm { save: false, .. } => {}
                }
                conn.last = Some(Last {
                    response_id,
                    options: prepared.options,
                    prefix,
                });
                state.connection = Some(ParkedConnection::park(conn));
                return Ok(Outcome::Done(assistant));
            }
            Read::Downgrade(next) => {
                floor = next;
                connection = Some(conn);
                if let Some(trace) = &mut trace {
                    trace.retry_headers();
                }
            }
            Read::Lost(_) if !retried => retried = true,
            Read::Lost(reason) => {
                return Err(Error::Interrupted(format!(
                    "the websocket was lost twice before a response: {reason}"
                )));
            }
        }
    }
}

fn frame(
    snapshot: Snapshot,
    last: Option<Last>,
    metadata: Option<BTreeMap<String, String>>,
    generate: bool,
) -> Result<Prepared, Error> {
    let request = snapshot.request();
    let options = options(&request);
    let previous =
        last.filter(|last| last.options == options && request.history.starts_with(&last.prefix));
    let start = previous.as_ref().map_or(0, |last| last.prefix.len());
    let sent = super::negotiate::Sent {
        verbosity: request.verbosity.is_some(),
        image_detail: (request.image_detail != super::ImageDetail::Omit
            && super::http::has_image(&request.history[start..]))
        .then_some(request.image_detail),
        media_resolution: None,
    };
    let payload = Create {
        kind: "response.create",
        previous_response_id: previous.as_ref().map(|last| last.response_id.as_str()),
        generate: (!generate).then_some(false),
        request: wire::Body {
            response: options.payload(&request, start)?,
            client_metadata: metadata,
        },
    };
    let text = serde_json::to_string(&payload).map_err(Error::encode_request)?;
    let history = match previous {
        Some(mut last) => {
            last.prefix.extend_from_slice(&snapshot.history[start..]);
            last.prefix
        }
        None => Arc::unwrap_or_clone(snapshot.history),
    };
    Ok(Prepared {
        text,
        options,
        history,
        sent,
    })
}

fn owned(cache: Option<Cache<'_>>) -> Option<(String, u64)> {
    cache.map(|cache| (cache.key.to_owned(), cache.window))
}

#[derive(Serialize)]
struct TurnMetadata<'a> {
    installation_id: &'a str,
    session_id: &'a str,
    thread_id: &'a str,
    #[serde(skip_serializing_if = "Option::is_none")]
    turn_id: Option<&'a str>,
    window_id: String,
    window_number: u64,
    request_kind: &'static str,
    model: &'a str,
    #[serde(skip_serializing_if = "Option::is_none")]
    reasoning_effort: Option<&'a str>,
}

pub(super) fn turn_metadata_json(
    request: &Request<'_>,
    tokens: &chatgpt::Tokens,
    kind: RequestKind<'_>,
) -> Option<String> {
    let cache = request.cache?;
    let json = serde_json::to_string(&TurnMetadata {
        installation_id: &tokens.installation_id,
        session_id: cache.key,
        thread_id: cache.key,
        turn_id: kind.turn_id(),
        window_id: window(cache),
        window_number: cache.window,
        request_kind: kind.label(),
        model: request.model,
        reasoning_effort: request.reasoning_effort,
    })
    .ok()?;
    let ascii = escape_non_ascii(&json);
    (ascii.len() <= MAX_TURN_METADATA_BYTES).then_some(ascii)
}

fn escape_non_ascii(text: &str) -> String {
    if text.is_ascii() {
        return text.to_owned();
    }
    let mut out = String::with_capacity(text.len());
    for ch in text.chars() {
        if ch.is_ascii() {
            out.push(ch);
        } else {
            let mut units = [0u16; 2];
            for unit in ch.encode_utf16(&mut units) {
                use std::fmt::Write as _;
                let _ = write!(out, "\\u{unit:04x}");
            }
        }
    }
    out
}

fn routing_hint(request: &Request<'_>) -> String {
    match request.service_tier {
        Some(tier) => format!("model={};tier={tier}", request.model),
        None => format!("model={}", request.model),
    }
}

pub(super) fn codex_headers(
    request: &Request<'_>,
    turn_metadata: Option<&str>,
    turn_state: Option<&str>,
) -> Vec<(&'static str, String)> {
    let mut headers = Vec::with_capacity(10);
    headers.push(("version", catalog::version().to_owned()));
    headers.push(("x-codex-routing-hint", routing_hint(request)));
    headers.push(("x-codex-exclude", EXCLUDE.to_owned()));
    headers.push((
        "x-codex-exclude-stream-fields",
        EXCLUDE_STREAM_FIELDS.to_owned(),
    ));
    if let Some(cache) = request.cache {
        for name in ["session-id", "thread-id", "x-client-request-id"] {
            headers.push((name, cache.key.to_owned()));
        }
        headers.push(("x-codex-window-id", window(cache)));
    }
    if let Some(turn_metadata) = turn_metadata {
        headers.push((TURN_METADATA, turn_metadata.to_owned()));
    }
    if let Some(turn_state) = turn_state {
        headers.push((TURN_STATE, turn_state.to_owned()));
    }
    headers
}

pub(super) fn client_metadata(
    request: &Request<'_>,
    tokens: &chatgpt::Tokens,
    kind: RequestKind<'_>,
    turn_state: Option<&str>,
    turn_metadata: Option<&str>,
) -> Option<BTreeMap<String, String>> {
    let mut metadata = BTreeMap::new();
    if let Some(cache) = request.cache {
        metadata.insert(
            "x-codex-installation-id".into(),
            tokens.installation_id.clone(),
        );
        metadata.insert("session_id".into(), cache.key.to_owned());
        metadata.insert("thread_id".into(), cache.key.to_owned());
        metadata.insert("x-codex-window-id".into(), window(cache));
    }
    if let Some(turn_metadata) = turn_metadata {
        metadata.insert(TURN_METADATA.into(), turn_metadata.to_owned());
    }
    if let Some(turn_id) = kind.turn_id() {
        metadata.insert("turn_id".into(), turn_id.to_owned());
    }
    if let Some(turn_state) = turn_state {
        metadata.insert(TURN_STATE.into(), turn_state.to_owned());
    }
    (!metadata.is_empty()).then_some(metadata)
}

fn window(cache: Cache<'_>) -> String {
    format!("{}:{}", cache.key, cache.window)
}

async fn connect(
    endpoint: super::HttpEndpoint<'_>,
    request: &Request<'_>,
    tokens: &chatgpt::Tokens,
    turn_metadata: Option<&str>,
    on_delta: &mut impl Observer,
) -> Result<Option<Connection>, Error> {
    let url = endpoint.stream_url(request.model)?;
    let mut headers = HeaderMap::new();
    let mut add = |name: &'static str, value: &str| {
        if let Ok(value) = HeaderValue::from_str(value) {
            headers.insert(name, value);
        }
    };
    add(
        "authorization",
        &format!("Bearer {}", tokens.access.expose()),
    );
    add("chatgpt-account-id", &tokens.account_id);
    add("originator", chatgpt::ORIGINATOR);
    add("user-agent", chatgpt::USER_AGENT);
    add("openai-beta", BETA);
    if let Some(residency) = &tokens.residency {
        add("x-openai-internal-codex-residency", residency);
    }
    for (name, value) in codex_headers(request, turn_metadata, None) {
        add(name, &value);
    }
    if let Some(cookies) = crate::http_client::chatgpt_cookie_header(&tokens.account_id, &url) {
        headers.insert(COOKIE, cookies);
    }
    let upgrade = time::timeout(IDLE_TIMEOUT, upgrade::connect(&url, &headers))
        .await
        .map_err(|_| Error::Interrupted("websocket connection timed out".into()))?
        .map_err(Error::Interrupted)?;
    let (stream, headers) = match upgrade {
        upgrade::Upgrade::Open { stream, headers } => (stream, headers),
        upgrade::Upgrade::Refused {
            status,
            headers,
            body,
        } => {
            crate::http_client::store_chatgpt_cookies(&tokens.account_id, &url, &headers);
            observe_limits(&headers, on_delta).await;
            if status == StatusCode::UPGRADE_REQUIRED {
                return Ok(None);
            }
            return Err(Rejection::new(status, &headers).body(body.as_deref()));
        }
    };
    crate::http_client::store_chatgpt_cookies(&tokens.account_id, &url, &headers);
    observe_limits(&headers, on_delta).await;
    Ok(Some(Connection {
        stream,
        cache: owned(request.cache),
        last: None,
    }))
}

enum Incoming {
    Text(Utf8Bytes),
    Binary,
    Closed,
}

async fn next_incoming(stream: &mut upgrade::Stream) -> Result<Incoming, WsError> {
    loop {
        match stream.next().await {
            Some(Ok(Message::Text(text))) => return Ok(Incoming::Text(text)),
            Some(Ok(Message::Binary(_))) => return Ok(Incoming::Binary),
            Some(Ok(Message::Close(_))) => {
                let _ = stream.flush().await;
                return Ok(Incoming::Closed);
            }
            None => return Ok(Incoming::Closed),
            Some(Ok(Message::Ping(_) | Message::Pong(_) | Message::Frame(_))) => {}
            Some(Err(error)) => return Err(error),
        }
    }
}

async fn read(
    connection: &mut Connection,
    turn_state: &OnceLock<String>,
    request: &Request<'_>,
    sent: super::negotiate::Sent,
    floor: super::negotiate::Profile,
    on_delta: &mut impl Observer,
    mut trace: Option<&mut Trace>,
) -> Result<Read, Error> {
    let mut stream = Stream::new(request);
    let mut bytes = 0usize;
    let mut first = true;
    let mut emitted = false;
    loop {
        let received = observe(
            time::timeout(IDLE_TIMEOUT, next_incoming(&mut connection.stream)),
            trace.as_deref_mut(),
        )
        .await
        .map_err(|_| Error::Interrupted(format!("no data for {}s", IDLE_TIMEOUT.as_secs())))?;
        let text = match received {
            Ok(Incoming::Text(text)) => text,
            Ok(Incoming::Binary) => {
                return Err(Error::Invalid("binary websocket event".into()));
            }
            Err(WsError::Utf8(_)) => {
                return Err(Error::Invalid("websocket text is not UTF-8".into()));
            }
            Err(WsError::Capacity(error)) => {
                return Err(Error::Limit(format!(
                    "websocket message too large: {error}"
                )));
            }
            Err(WsError::Protocol(error))
                if !matches!(error, ProtocolError::ResetWithoutClosingHandshake) =>
            {
                return Err(Error::Invalid(format!("websocket protocol error: {error}")));
            }
            Ok(Incoming::Closed) if first => {
                return Ok(Read::Lost("closed before any event".into()));
            }
            Ok(Incoming::Closed) => {
                return Err(Error::Interrupted(
                    "websocket closed before the response completed".into(),
                ));
            }
            Err(error) if first => {
                return Ok(Read::Lost(format!("failed before any event: {error}")));
            }
            Err(error) => return Err(Error::Interrupted(format!("websocket failed: {error}"))),
        };
        if std::mem::take(&mut first)
            && let Some(trace) = &mut trace
        {
            trace.headers(101);
        }
        if let Some(trace) = &mut trace {
            trace.chunk(text.len());
        }
        bytes = bytes.saturating_add(text.len());
        if bytes > RESPONSE_BYTES {
            return Err(Error::Limit(format!(
                "response larger than {} MiB",
                RESPONSE_BYTES / (1024 * 1024)
            )));
        }
        let event = serde_json::from_str(&text)
            .map_err(|error| Error::Invalid(format!("invalid websocket event: {error}")))?;
        match &event {
            responses::Event::Error(fields) | responses::Event::Failed(fields) => {
                let failed = matches!(event, responses::Event::Failed(_));
                let body = if failed { &fields["response"] } else { fields };
                let error = body
                    .get("error")
                    .filter(|value| !value.is_null())
                    .unwrap_or(body);
                if !failed
                    && let Some(code) = error["code"]
                        .as_str()
                        .filter(|code| CONTINUATION_LOST.contains(code))
                {
                    return Ok(Read::Lost(format!(
                        "server dropped the continuation: {code}"
                    )));
                }
                let mut headers = event_headers(&fields["headers"]);
                headers.extend(event_headers(&error["headers"]));
                observe_limits(&headers, on_delta).await;
                let status = fields["status"]
                    .as_u64()
                    .or_else(|| fields["status_code"].as_u64())
                    .and_then(|status| u16::try_from(status).ok())
                    .and_then(|status| StatusCode::from_u16(status).ok())
                    .filter(|status| !status.is_success());
                if !failed
                    && !emitted
                    && let Some(next) = super::negotiate::downgrade(
                        status.unwrap_or(StatusCode::BAD_REQUEST),
                        Some(text.as_bytes()),
                        sent,
                    )
                {
                    let merged = floor.merge(next);
                    if merged != floor {
                        return Ok(Read::Downgrade(merged));
                    }
                }
                let failure = match status {
                    Some(status) if !failed => Rejection::new(status, &headers).event(fields),
                    _ => responses::failure(error),
                };
                if let Some(trace) = &trace {
                    trace.provider_error(
                        failed,
                        status.map(|status| status.as_u16()),
                        ["type", "code"]
                            .iter()
                            .any(|key| error[*key] == "usage_limit_reached"),
                        error["resets_at"].as_i64().is_some(),
                        headers.contains_key("retry-after"),
                        super::retry_kind(failure.retry()),
                    );
                }
                return Err(failure);
            }
            responses::Event::RateLimits { rate_limits } => {
                let window = |which: &str| {
                    let window = &rate_limits[which];
                    Some(Window {
                        used_percent: window["used_percent"].as_f64()?,
                        minutes: window["window_minutes"].as_u64(),
                    })
                };
                on_delta.observation(super::Observation::Limits(Limits {
                    short: window("primary"),
                    long: window("secondary"),
                }));
                on_delta.flush().await;
                continue;
            }
            responses::Event::Metadata { headers } => {
                if let Some(value) = headers
                    .as_object()
                    .and_then(|headers| {
                        headers
                            .iter()
                            .find(|(name, _)| name.eq_ignore_ascii_case(TURN_STATE))
                    })
                    .and_then(|(_, value)| {
                        value
                            .as_str()
                            .or_else(|| value.as_array()?.first()?.as_str())
                    })
                    .filter(|value| HeaderValue::from_str(value).is_ok())
                {
                    let _ = turn_state.set(value.to_owned());
                }
                continue;
            }
            _ => {}
        }
        let done = stream.receive(event, &mut |delta| {
            emitted = true;
            deliver(trace.as_deref_mut(), on_delta, delta);
        })?;
        on_delta.flush().await;
        if let Some((assistant, response_id)) = done {
            return Ok(Read::Done(
                assistant.store(request, on_delta).await?,
                response_id,
            ));
        }
    }
}

fn event_headers(value: &Value) -> HeaderMap {
    let mut headers = HeaderMap::new();
    for (name, value) in value.as_object().into_iter().flatten() {
        let text = match value {
            Value::String(text) => text.clone(),
            other => other.to_string(),
        };
        if let (Ok(name), Ok(value)) = (
            HeaderName::from_bytes(name.as_bytes()),
            HeaderValue::from_str(&text),
        ) {
            headers.insert(name, value);
        }
    }
    headers
}
