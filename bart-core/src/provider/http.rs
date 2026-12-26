use std::collections::BTreeMap;

use reqwest::{Client, RequestBuilder, header};
use tokio::time;

use super::{
    Decoder, Error, Events, HttpAuth, HttpEndpoint, HttpProtocol, IDLE_TIMEOUT, ImageDetail,
    Observer, Request, Resolved, Trace, chat, chatgpt, deliver, gemini, messages, negotiate,
    observe, observe_limits, prepare, responses,
};
use crate::{auth, history::Assistant, http_client::Cookies};

pub(super) fn authorize(
    builder: RequestBuilder,
    url: &reqwest::Url,
    endpoint: HttpEndpoint<'_>,
    credential: Option<&Resolved>,
    cookies: &Cookies,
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
            if let Some(cookies) = cookies.header(&tokens.account_id, url) {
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
    cookies: &Cookies,
) {
    if let Some(Resolved::Chatgpt(tokens)) = credential {
        cookies.store(&tokens.account_id, url, headers);
    }
}

pub(super) fn has_image(history: &[crate::history::Message]) -> bool {
    history.iter().any(|message| {
        matches!(
            message,
            crate::history::Message::Media(media)
                if super::Capability::input(&media.media_type) == super::Capability::Image
        )
    })
}

fn serialize_body(
    protocol: HttpProtocol,
    request: &Request<'_>,
    client_metadata: Option<BTreeMap<String, String>>,
    media_resolution: negotiate::MediaResolution,
) -> Result<(Vec<u8>, negotiate::Sent), Error> {
    match protocol {
        HttpProtocol::Responses => {
            let body = if request.provider.auth() == super::Auth::Chatgpt {
                chatgpt::http_body(request, client_metadata)?
            } else {
                let options = responses::options(request);
                prepare::json_body(&options.payload(request, 0)?)?
            };
            let sent = negotiate::Sent {
                verbosity: request.verbosity.is_some(),
                image_detail: (request.image_detail != ImageDetail::Omit
                    && has_image(&request.history))
                .then_some(request.image_detail),
                media_resolution: None,
            };
            Ok((body, sent))
        }
        HttpProtocol::Chat => {
            let body = chat::body(request).map_err(Error::media_file)?;
            let sent = negotiate::Sent {
                verbosity: false,
                image_detail: (request.image_detail != ImageDetail::Omit
                    && has_image(&request.history))
                .then_some(ImageDetail::High),
                media_resolution: None,
            };
            Ok((prepare::json_body(&body)?, sent))
        }
        HttpProtocol::Messages => {
            let body = messages::body(
                request,
                request
                    .max_output_tokens
                    .unwrap_or(messages::DEFAULT_MAX_TOKENS),
            )
            .map_err(Error::media_file)?;
            Ok((prepare::json_body(&body)?, negotiate::Sent::default()))
        }
        HttpProtocol::Gemini => {
            let (body, media_resolution) =
                gemini::body(request, media_resolution).map_err(Error::media_file)?;
            let sent = negotiate::Sent {
                verbosity: false,
                image_detail: None,
                media_resolution,
            };
            Ok((prepare::json_body(&body)?, sent))
        }
    }
}

#[derive(Clone, Copy)]
pub(super) struct Context<'a> {
    pub(super) client: &'a Client,
    pub(super) resources: &'a super::Resources,
    pub(super) credential: Option<&'a Resolved>,
}

async fn post(
    builder: RequestBuilder,
    body: Vec<u8>,
    mut trace: Option<&mut Trace>,
) -> Result<reqwest::Response, Error> {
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
    Ok(response)
}

fn decoder(endpoint: HttpEndpoint<'_>, request: &Request<'_>) -> Decoder {
    let events = match endpoint.protocol() {
        HttpProtocol::Responses if endpoint.codex() => Events::Codex(chatgpt::Stream::new(request)),
        HttpProtocol::Responses => Events::Responses(responses::Stream::new(request)),
        HttpProtocol::Chat => Events::Chat(chat::Stream::new(endpoint.name(), request.model)),
        HttpProtocol::Messages => {
            Events::Messages(messages::Stream::new(endpoint.name(), request.model))
        }
        HttpProtocol::Gemini => Events::Gemini(gemini::Stream::new(endpoint.name(), request.model)),
    };
    Decoder::new(events)
}

pub(super) async fn send(
    endpoint: HttpEndpoint<'_>,
    Context {
        client,
        resources,
        credential,
    }: Context<'_>,
    request: &Request<'_>,
    turn: Option<&chatgpt::Turn>,
    on_delta: &mut dyn Observer,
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
    let endpoint_key = endpoint.url("").to_string();
    let stream_url = endpoint.stream_url(request.model)?;
    let mut floor = negotiate::Profile::default();
    let response = loop {
        let profile = resources
            .profiles
            .profile(protocol, &endpoint_key, request.model)
            .merge(floor);
        let effective = Request {
            verbosity: profile.verbosity(request.verbosity),
            image_detail: profile.image_detail(request.image_detail),
            ..*request
        };
        let media_resolution = profile.media_resolution();
        let metadata = metadata.clone();
        let (body, sent_options) = resources
            .workers
            .encode(&effective, move |snapshot| {
                serialize_body(protocol, &snapshot.request(), metadata, media_resolution)
            })
            .await?;
        let mut builder = authorize(
            client.post(stream_url.clone()),
            &stream_url,
            endpoint,
            credential,
            &resources.cookies,
        )?;
        if codex {
            let turn_state = turn.and_then(|turn| turn.state.get().map(String::as_str));
            for (name, value) in chatgpt::codex_headers(
                resources.version.get(),
                request,
                turn_metadata.as_deref(),
                turn_state,
            ) {
                builder = builder.header(name, value);
            }
        }
        let response = post(builder, body, trace.as_deref_mut()).await?;
        store_cookies(
            response.url(),
            credential,
            response.headers(),
            &resources.cookies,
        );
        if codex {
            observe_limits(response.headers(), on_delta).await;
        }
        if !response.status().is_success() {
            let (rejection, error_body) = observe(
                super::error::read_http_error(response),
                trace.as_deref_mut(),
            )
            .await;
            if let Some(next) =
                negotiate::downgrade(rejection.status(), error_body.as_deref(), sent_options)
            {
                let merged = floor.merge(next);
                if merged != floor {
                    floor = merged;
                    if let Some(trace) = &mut trace {
                        trace.retry_headers();
                    }
                    continue;
                }
            }
            return Err(rejection.body(error_body.as_deref()));
        }
        break response;
    };
    if codex
        && let Some(turn) = turn
        && let Some(value) = response
            .headers()
            .get(chatgpt::TURN_STATE)
            .and_then(|value| value.to_str().ok())
    {
        let _ = turn.state.set(value.to_owned());
    }
    let header_cost = super::cost::from_headers(response.headers());
    let mut assistant = read_stream(response, decoder(endpoint, request), on_delta, trace).await?;
    resources
        .profiles
        .confirm(protocol, &endpoint_key, request.model, floor);
    if let Some(usage) = &mut assistant.usage {
        usage.cost = usage.cost.or(header_cost);
    }
    assistant.store(request, on_delta).await
}

async fn read_stream(
    mut response: reqwest::Response,
    mut decoder: Decoder,
    on_delta: &mut dyn Observer,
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
                image_detail: crate::provider::ImageDetail::High,
                max_output_tokens: None,
                cache: None,
            };
            let (bytes, _) = serialize_body(
                protocol,
                &request,
                None,
                negotiate::MediaResolution::PerPart,
            )
            .unwrap();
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

    #[tokio::test]
    async fn http_send_downgrades_and_caches_unsupported_quality_options() {
        use std::sync::{Arc, Mutex};
        use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let seen = Arc::new(Mutex::new(Vec::<serde_json::Value>::new()));
        let recorded = Arc::clone(&seen);
        let server = tokio::spawn(async move {
            loop {
                let Ok((mut socket, _)) = listener.accept().await else {
                    break;
                };
                let recorded = Arc::clone(&recorded);
                tokio::spawn(async move {
                    let mut buf = Vec::new();
                    let head_end = loop {
                        let mut chunk = [0u8; 4096];
                        let n = socket.read(&mut chunk).await.unwrap();
                        if n == 0 {
                            return;
                        }
                        buf.extend_from_slice(&chunk[..n]);
                        if let Some(pos) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
                            break pos + 4;
                        }
                    };
                    let (content_len, is_gemini, is_chat) = {
                        let head = String::from_utf8_lossy(&buf[..head_end]);
                        let content_len: usize = head
                            .lines()
                            .filter_map(|line| line.split_once(':'))
                            .find(|(k, _)| k.eq_ignore_ascii_case("content-length"))
                            .and_then(|(_, v)| v.trim().parse().ok())
                            .unwrap_or(0);
                        (
                            content_len,
                            head.contains(":streamGenerateContent"),
                            head.contains("/chat/completions"),
                        )
                    };
                    while buf.len() < head_end + content_len {
                        let mut chunk = [0u8; 4096];
                        let n = socket.read(&mut chunk).await.unwrap();
                        if n == 0 {
                            break;
                        }
                        buf.extend_from_slice(&chunk[..n]);
                    }
                    let body: serde_json::Value =
                        serde_json::from_slice(&buf[head_end..head_end + content_len]).unwrap();
                    recorded.lock().unwrap().push(body.clone());

                    let (status, content_type, reply) = if is_gemini {
                        if body["contents"][0]["parts"][0]
                            .get("mediaResolution")
                            .is_some()
                        {
                            (
                                "400 Bad Request",
                                "application/json",
                                r#"[{"error":{"code":400,"message":"Invalid JSON payload received. Unknown name \"mediaResolution\" at 'contents[0].parts[0]': Cannot find field.","status":"INVALID_ARGUMENT"}}]"#.to_owned(),
                            )
                        } else {
                            (
                                "200 OK",
                                "text/event-stream",
                                "data: {\"candidates\":[{\"index\":0,\"content\":{\"parts\":[{\"text\":\"ok\"}]},\"finishReason\":\"STOP\"}]}\n\n".to_owned(),
                            )
                        }
                    } else if is_chat {
                        if body["messages"][0]["content"][0]["image_url"]
                            .get("detail")
                            .is_some()
                        {
                            (
                                "400 Bad Request",
                                "application/json",
                                r#"{"error":{"message":"Unknown parameter: 'messages[0].content[0].image_url.detail'.","type":"invalid_request_error","param":"messages[0].content[0].image_url.detail","code":"unknown_parameter"}}"#.to_owned(),
                            )
                        } else {
                            (
                                "200 OK",
                                "text/event-stream",
                                "data: {\"choices\":[{\"delta\":{\"content\":\"ok\"},\"finish_reason\":\"stop\"}]}\n\ndata: [DONE]\n\n".to_owned(),
                            )
                        }
                    } else if body.get("text").is_some() {
                        (
                            "400 Bad Request",
                            "application/json",
                            r#"{"error":{"message":"Unsupported parameter: 'text.verbosity'","type":"invalid_request_error","param":"text.verbosity","code":"unsupported_parameter"}}"#.to_owned(),
                        )
                    } else if body["input"][0]["content"][0]["detail"] == "original" {
                        (
                            "400 Bad Request",
                            "application/json",
                            r#"{"error":{"message":"Invalid value: 'original'. Supported values are: 'low', 'high', 'auto'.","type":"invalid_request_error","param":"input[0].content[0].detail","code":"invalid_value"}}"#.to_owned(),
                        )
                    } else {
                        let done = serde_json::json!({
                            "type": "response.output_item.done",
                            "output_index": 0,
                            "item": {
                                "id": "msg_1",
                                "type": "message",
                                "role": "assistant",
                                "status": "completed",
                                "content": [{"type": "output_text", "text": "ok", "annotations": []}]
                            }
                        });
                        let completed = serde_json::json!({
                            "type": "response.completed",
                            "response": {
                                "id": "resp_1",
                                "object": "response",
                                "status": "completed",
                                "model": "m-legacy",
                                "output": [done["item"].clone()]
                            }
                        });
                        (
                            "200 OK",
                            "text/event-stream",
                            format!("data: {done}\n\ndata: {completed}\n\n"),
                        )
                    };
                    let resp = format!(
                        "HTTP/1.1 {status}\r\ncontent-type: {content_type}\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{reply}",
                        reply.len()
                    );
                    let _ = socket.write_all(resp.as_bytes()).await;
                });
            }
        });

        let dir = tempfile::tempdir().unwrap();
        let png = dir.path().join("img.png");
        std::fs::write(&png, crate::history::test_support::PNG).unwrap();
        let history = [Message::Media(crate::history::Media {
            number: 1,
            digest: crate::history::InlineMedia::new(
                crate::history::test_support::PNG.to_vec(),
                None,
                String::new(),
            )
            .unwrap()
            .digest(),
            route: None,
            call_id: None,
            path: png,
            media_type: "image/png".into(),
            label: String::new(),
            byte_len: crate::history::test_support::PNG.len(),
        })];
        let client = crate::http_client::new().unwrap();

        let context = Context {
            client: &client,
            resources: &crate::provider::Resources::default(),
            credential: None,
        };
        let responses_provider = Provider::custom(
            "responses-neg",
            &Custom {
                protocol: HttpProtocol::Responses,
                url: format!("http://{addr}/v1"),
                key: false,
            },
        )
        .unwrap();
        let responses_req = Request {
            provider: &responses_provider,
            model: "m-legacy",
            instructions: "",
            history: History::Slice(&history),
            tools: Tools::Functions(&[]),
            modalities: Modalities::vision(),
            tool_input: crate::preferences::InputMode::default(),
            service_tier: None,
            reasoning_effort: None,
            summaries: false,
            verbosity: responses_provider.default_verbosity(None),
            image_detail: responses_provider.default_image_detail(None),
            max_output_tokens: None,
            cache: None,
        };
        let mut sink = |_: crate::provider::Delta<'_>| {};
        send(
            responses_provider.http().unwrap(),
            context,
            &responses_req,
            None,
            &mut sink,
            None,
        )
        .await
        .unwrap();
        send(
            responses_provider.http().unwrap(),
            context,
            &responses_req,
            None,
            &mut sink,
            None,
        )
        .await
        .unwrap();

        let gemini_provider = Provider::custom(
            "gemini-neg",
            &Custom {
                protocol: HttpProtocol::Gemini,
                url: format!("http://{addr}/v1beta"),
                key: false,
            },
        )
        .unwrap();
        let gemini_req = Request {
            provider: &gemini_provider,
            model: "custom-gem",
            instructions: "",
            history: History::Slice(&history),
            tools: Tools::Functions(&[]),
            modalities: Modalities::vision(),
            tool_input: crate::preferences::InputMode::default(),
            service_tier: None,
            reasoning_effort: None,
            summaries: false,
            verbosity: gemini_provider.default_verbosity(None),
            image_detail: gemini_provider.default_image_detail(None),
            max_output_tokens: None,
            cache: None,
        };
        send(
            gemini_provider.http().unwrap(),
            context,
            &gemini_req,
            None,
            &mut sink,
            None,
        )
        .await
        .unwrap();
        send(
            gemini_provider.http().unwrap(),
            context,
            &gemini_req,
            None,
            &mut sink,
            None,
        )
        .await
        .unwrap();

        let chat_provider = Provider::custom(
            "chat-neg",
            &Custom {
                protocol: HttpProtocol::Chat,
                url: format!("http://{addr}/v1"),
                key: false,
            },
        )
        .unwrap();
        let chat_req = Request {
            provider: &chat_provider,
            model: "m-legacy",
            instructions: "",
            history: History::Slice(&history),
            tools: Tools::Functions(&[]),
            modalities: Modalities::vision(),
            tool_input: crate::preferences::InputMode::default(),
            service_tier: None,
            reasoning_effort: None,
            summaries: false,
            verbosity: chat_provider.default_verbosity(None),
            image_detail: chat_provider.default_image_detail(None),
            max_output_tokens: None,
            cache: None,
        };
        send(
            chat_provider.http().unwrap(),
            context,
            &chat_req,
            None,
            &mut sink,
            None,
        )
        .await
        .unwrap();
        send(
            chat_provider.http().unwrap(),
            context,
            &chat_req,
            None,
            &mut sink,
            None,
        )
        .await
        .unwrap();

        server.abort();
        let requests = seen.lock().unwrap();
        assert_eq!(requests.len(), 10);
        assert_eq!(requests[0]["text"]["verbosity"], "low");
        assert_eq!(requests[0]["input"][0]["content"][0]["detail"], "original");
        assert!(requests[1].get("text").is_none());
        assert_eq!(requests[1]["input"][0]["content"][0]["detail"], "original");
        assert!(requests[2].get("text").is_none());
        assert_eq!(requests[2]["input"][0]["content"][0]["detail"], "high");
        assert!(requests[3].get("text").is_none());
        assert_eq!(requests[3]["input"][0]["content"][0]["detail"], "high");

        assert_eq!(
            requests[4]["contents"][0]["parts"][0]["mediaResolution"]["level"],
            "MEDIA_RESOLUTION_HIGH"
        );
        assert!(
            requests[5]["contents"][0]["parts"][0]
                .get("mediaResolution")
                .is_none()
        );
        assert_eq!(
            requests[5]["generationConfig"]["mediaResolution"],
            "MEDIA_RESOLUTION_HIGH"
        );
        assert!(
            requests[6]["contents"][0]["parts"][0]
                .get("mediaResolution")
                .is_none()
        );
        assert_eq!(
            requests[6]["generationConfig"]["mediaResolution"],
            "MEDIA_RESOLUTION_HIGH"
        );

        assert_eq!(
            requests[7]["messages"][0]["content"][0]["image_url"]["detail"],
            "high"
        );
        assert!(
            requests[8]["messages"][0]["content"][0]["image_url"]
                .get("detail")
                .is_none()
        );
        assert!(
            requests[9]["messages"][0]["content"][0]["image_url"]
                .get("detail")
                .is_none()
        );
    }
}
