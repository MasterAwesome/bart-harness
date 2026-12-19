use std::collections::BTreeMap;

use reqwest::{Client, RequestBuilder, header};
use tokio::time;

use super::{
    Decoder, Error, Events, HttpAuth, HttpEndpoint, HttpProtocol, IDLE_TIMEOUT, Observer, Request,
    Resolved, Trace, chat, chatgpt, deliver, gemini, http_error, messages, observe, observe_limits,
    prepare, responses,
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
        (HttpAuth::ApiKey, Some(credential @ (Resolved::ApiKey(_) | Resolved::Issued(_)))) => {
            let key = match credential.material() {
                super::MaterialRef::Key(key) => key.expose(),
                super::MaterialRef::Headers(headers) => {
                    let mut builder = builder;
                    for (name, secret) in headers {
                        let mut value = header::HeaderValue::from_str(secret.expose())
                            .map_err(|_| Error::Credential("invalid header value".into()))?;
                        value.set_sensitive(true);
                        builder = builder.header(name, value);
                    }
                    return Ok(builder);
                }
            };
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
    request: &Request<'_>,
    client_metadata: Option<BTreeMap<String, String>>,
) -> Result<Vec<u8>, Error> {
    match protocol {
        HttpProtocol::Responses if request.provider.auth() == super::Auth::Chatgpt => {
            chatgpt::http_body(request, client_metadata)
        }
        HttpProtocol::Responses => {
            let options = responses::options(request);
            prepare::json_body(&options.payload(request, 0)?)
        }
        HttpProtocol::Chat => {
            let body = chat::body(request).map_err(Error::media_file)?;
            prepare::json_body(&body)
        }
        HttpProtocol::Messages => {
            let body = messages::body(
                request,
                request
                    .max_output_tokens
                    .unwrap_or(messages::DEFAULT_MAX_TOKENS),
            )
            .map_err(Error::media_file)?;
            prepare::json_body(&body)
        }
        HttpProtocol::Gemini => {
            let body = gemini::body(request).map_err(Error::media_file)?;
            prepare::json_body(&body)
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
        serialize_body(protocol, &snapshot.request(), metadata)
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
        let turn_state = turn.and_then(|turn| turn.state.get().map(String::as_str));
        for (name, value) in chatgpt::codex_headers(request, turn_metadata.as_deref(), turn_state) {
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
        HttpProtocol::Responses if codex => Events::Codex(chatgpt::Stream::new(request)),
        HttpProtocol::Responses => Events::Responses(responses::Stream::new(request)),
        HttpProtocol::Chat => Events::Chat(chat::Stream::new(endpoint.name(), request.model)),
        HttpProtocol::Messages => {
            Events::Messages(messages::Stream::new(endpoint.name(), request.model))
        }
        HttpProtocol::Gemini => Events::Gemini(gemini::Stream::new(endpoint.name(), request.model)),
    };
    let header_cost = super::cost::from_headers(response.headers());
    let mut assistant = read_stream(response, Decoder::new(events), on_delta, trace).await?;
    if let Some(usage) = &mut assistant.usage {
        usage.cost = usage.cost.or(header_cost);
    }
    assistant.store(request, on_delta).await
}

async fn read_stream(
    mut response: reqwest::Response,
    mut decoder: Decoder,
    on_delta: &mut impl Observer,
    mut trace: Option<&mut Trace>,
) -> Result<super::Reply, Error> {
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
                return Ok(assistant);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        history::{Message, Notification, NotificationKind},
        provider::{Custom, History, Modalities, Provider, Tools},
    };

    #[test]
    fn custom_requests_omit_empty_tool_lists_and_recovery_blocks() {
        let history = [
            Message::Notification(Notification {
                text: "".into(),
                kind: NotificationKind::Recovery,
            }),
            Message::User("hi".into()),
        ];
        let encode = |protocol| {
            let provider = Provider::custom(
                "fixture",
                &Custom {
                    protocol,
                    url: "https://fixture.invalid/v1".into(),
                    key: false,
                },
            )
            .unwrap();
            let request = Request {
                provider: &provider,
                model: "fixture",
                instructions: "",
                history: History::Slice(&history),
                tools: Tools::Disabled(&[]),
                modalities: Modalities::default(),
                tool_input: crate::preferences::InputMode::default(),
                service_tier: None,
                reasoning_effort: None,
                summaries: false,
                verbosity: None,
                max_output_tokens: None,
                cache: None,
            };
            let bytes = serialize_body(protocol, &request, None).unwrap();
            let body: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
            assert!(body.get("tools").is_none(), "{body}");
            body
        };
        let chat = encode(HttpProtocol::Chat);
        assert!(chat.get("tool_choice").is_none(), "{chat}");
        assert_eq!(
            chat["messages"],
            serde_json::json!([{"role": "user", "content": "hi"}])
        );
        let messages = encode(HttpProtocol::Messages);
        let gemini = encode(HttpProtocol::Gemini);
        for blocks in [
            &messages["messages"][0]["content"],
            &gemini["contents"][0]["parts"],
        ] {
            assert_eq!(blocks.as_array().unwrap().len(), 1, "{blocks}");
            assert_eq!(blocks[0]["text"], "hi");
        }
    }
}
