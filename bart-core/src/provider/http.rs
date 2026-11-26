use std::collections::BTreeMap;

use reqwest::{Client, RequestBuilder, header};
use tokio::time;

use super::{
    Decoder, Error, Events, HttpAuth, HttpEndpoint, HttpProtocol, IDLE_TIMEOUT, Observer, Request,
    Resolved, Trace, chat, chatgpt, deliver, gemini, http_error, messages, observe, observe_limits,
    prepare, responses, validate,
};
use crate::{auth, history::Assistant};

pub(super) fn authorize(
    builder: RequestBuilder,
    url: &reqwest::Url,
    endpoint: HttpEndpoint<'_>,
    credential: Option<&Resolved>,
) -> Result<RequestBuilder, Error> {
    let builder = match endpoint.protocol() {
        HttpProtocol::Messages => messages::headers(builder),
        _ => builder,
    };
    Ok(match (endpoint.auth(), credential) {
        (HttpAuth::ApiKey, Some(credential @ (Resolved::ApiKey(_) | Resolved::Command(_)))) => {
            let key = credential.secret().expose();
            match endpoint.protocol() {
                HttpProtocol::Responses | HttpProtocol::Chat => builder.bearer_auth(key),
                HttpProtocol::Messages => messages::authorize(builder, key),
                HttpProtocol::Gemini => gemini::authorize(builder, key),
            }
        }
        (HttpAuth::Chatgpt, Some(Resolved::Chatgpt(tokens))) => {
            let mut builder = builder
                .bearer_auth(tokens.access.expose())
                .header("chatgpt-account-id", &tokens.account_id)
                .header("originator", auth::chatgpt::ORIGINATOR)
                .header(header::USER_AGENT, auth::chatgpt::USER_AGENT);
            if let Some(residency) = &tokens.residency {
                builder = builder.header("x-openai-internal-codex-residency", residency);
            }
            if let Some(cookies) =
                crate::http_client::chatgpt_cookie_header(&tokens.account_id, url)
            {
                builder = builder.header(header::COOKIE, cookies);
            }
            builder
        }
        (HttpAuth::None, _) => builder,
        _ => return Err(Error::wrong_credential()),
    })
}

pub(super) fn store_cookies(
    url: &reqwest::Url,
    credential: Option<&Resolved>,
    headers: &header::HeaderMap,
) {
    if let Some(Resolved::Chatgpt(tokens)) = credential {
        crate::http_client::store_chatgpt_cookies(&tokens.account_id, url, headers);
    }
}

fn serialize_body(
    protocol: HttpProtocol,
    endpoint: &reqwest::Url,
    codex: bool,
    request: &Request<'_>,
    client_metadata: Option<BTreeMap<String, String>>,
) -> Result<Vec<u8>, Error> {
    let image = |error: std::io::Error| Error::Failed {
        code: "image_file".into(),
        message: error.to_string(),
    };
    let encode =
        |error: serde_json::Error| Error::Invalid(format!("cannot encode the request: {error}"));
    match protocol {
        HttpProtocol::Responses => {
            let options = responses::options(request, endpoint, codex);
            let input = responses::input(request).map_err(image)?;
            let payload = options.payload(None, None, input, None, client_metadata);
            serde_json::to_vec(&payload).map_err(encode)
        }
        HttpProtocol::Chat => {
            let body = chat::body(request, endpoint).map_err(image)?;
            serde_json::to_vec(&body).map_err(encode)
        }
        HttpProtocol::Messages => {
            let body = messages::body(
                request,
                endpoint,
                request
                    .max_output_tokens
                    .unwrap_or(messages::DEFAULT_MAX_TOKENS),
            )
            .map_err(image)?;
            serde_json::to_vec(&body).map_err(encode)
        }
        HttpProtocol::Gemini => {
            let body = gemini::body(request).map_err(image)?;
            serde_json::to_vec(&body).map_err(encode)
        }
    }
}

pub(super) async fn send(
    endpoint: HttpEndpoint<'_>,
    client: &Client,
    credential: Option<&Resolved>,
    request: &Request<'_>,
    turn: Option<&chatgpt::Turn>,
    on_delta: &mut impl Observer,
    mut trace: Option<&mut Trace>,
) -> Result<Assistant, Error> {
    let protocol = endpoint.protocol();
    let url = endpoint.base_url().clone();
    let codex = endpoint.codex();
    let tokens = match credential {
        Some(Resolved::Chatgpt(tokens)) if codex => Some(tokens),
        _ => None,
    };
    let kind = chatgpt::RequestKind::Turn(turn.and_then(|turn| turn.id.as_deref()));
    let turn_metadata =
        tokens.and_then(|tokens| chatgpt::turn_metadata_json(request, tokens, kind));
    let metadata = tokens.and_then(|tokens| {
        chatgpt::client_metadata(request, tokens, kind, None, turn_metadata.as_deref())
    });
    let body = prepare::encode(request, move |snapshot| {
        serialize_body(
            protocol,
            &url,
            codex,
            &snapshot.request(&snapshot.history),
            metadata,
        )
    })
    .await?;
    let stream_url = endpoint.stream_url(request.model)?;
    let mut builder = authorize(
        client.post(stream_url.clone()),
        &stream_url,
        endpoint,
        credential,
    )?;
    if codex {
        let version = super::catalog::codex_version().await;
        let turn_state = turn.and_then(|turn| turn.state.get().map(String::as_str));
        for (name, value) in
            chatgpt::codex_headers(request, version, turn_metadata.as_deref(), turn_state)
        {
            builder = builder.header(name, value);
        }
    }
    if let Some(trace) = &mut trace {
        trace.body(body.len());
    }
    let sent = builder
        .header(header::ACCEPT, "text/event-stream")
        .header(header::CONTENT_TYPE, "application/json")
        .body(body)
        .send();
    let response = observe(time::timeout(IDLE_TIMEOUT, sent), trace.as_deref_mut())
        .await
        .map_err(|_| Error::Interrupted(format!("no response for {}s", IDLE_TIMEOUT.as_secs())))?
        .map_err(Error::Transport)?;
    if let Some(trace) = &mut trace {
        trace.headers(response.status().as_u16());
    }
    store_cookies(response.url(), credential, response.headers());
    if codex {
        observe_limits(response.headers(), on_delta).await;
    }
    if !response.status().is_success() {
        return Err(observe(http_error(response), trace.as_deref_mut()).await);
    }
    if codex
        && let Some(turn) = turn
        && let Some(value) = response
            .headers()
            .get(chatgpt::TURN_STATE)
            .and_then(|value| value.to_str().ok())
    {
        let _ = turn.state.set(value.to_owned());
    }
    let events = match protocol {
        HttpProtocol::Responses => Events::Responses(responses::Stream::new(
            endpoint.name(),
            request.model,
            codex,
        )),
        HttpProtocol::Chat => Events::Chat(chat::Stream::new(endpoint.name(), request.model)),
        HttpProtocol::Messages => {
            Events::Messages(messages::Stream::new(endpoint.name(), request.model))
        }
        HttpProtocol::Gemini => Events::Gemini(gemini::Stream::new(endpoint.name(), request.model)),
    };
    read_stream(response, Decoder::new(events), request, on_delta, trace).await
}

async fn read_stream(
    mut response: reqwest::Response,
    mut decoder: Decoder,
    request: &Request<'_>,
    on_delta: &mut impl Observer,
    mut trace: Option<&mut Trace>,
) -> Result<Assistant, Error> {
    loop {
        let chunk = observe(
            time::timeout(IDLE_TIMEOUT, response.chunk()),
            trace.as_deref_mut(),
        )
        .await
        .map_err(|_| Error::Interrupted(format!("no data for {}s", IDLE_TIMEOUT.as_secs())))?
        .map_err(Error::Transport)?;
        let Some(chunk) = chunk else {
            return Err(Error::Interrupted(
                "stream ended before the response completed".into(),
            ));
        };
        if let Some(trace) = &mut trace {
            trace.chunk(chunk.len());
        }
        for piece in chunk.chunks(16 * 1024) {
            let assistant = decoder.push(piece, &mut |delta| {
                deliver(trace.as_deref_mut(), on_delta, delta);
            })?;
            on_delta.flush().await;
            if let Some(assistant) = assistant {
                validate(request, &assistant)?;
                return Ok(assistant);
            }
        }
    }
}
