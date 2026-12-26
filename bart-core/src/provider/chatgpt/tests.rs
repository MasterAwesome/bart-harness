use std::{
    io::{Read as _, Write as _},
    sync::{Arc, Mutex},
};

use base64::Engine as _;
use futures_util::{SinkExt as _, StreamExt as _};
use serde_json::{Value, json};
use sha1::Digest as _;
use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};
use tokio_tungstenite::{
    WebSocketStream,
    tungstenite::{Message as WsMessage, protocol::Role},
};

use super::super::{Cache, Kind, Provider, Request, Tools, Transport, mock::completed, responses};
use crate::{
    auth::Credential,
    history::{Assistant, Media, Message, ToolResult},
    preferences::InputMode,
    runtime::Services,
};

type Frames = Arc<Mutex<Vec<(usize, Value)>>>;

fn provider(origin: &str) -> Provider {
    Provider {
        kind: Kind::Chatgpt(Box::new(reqwest::Url::parse(origin).unwrap())),
    }
}

async fn save_account(services: &Services, account: &str) {
    let credential: Credential =
        serde_json::from_value(json!({"type":"chatgpt", "access":"local-test-access",
        "refresh":"local-test-refresh", "expires_at":i64::MAX, "account_id":account,
        "residency":null, "installation_id":"5b0f3c1e-7a2d-4e8b-9c61-2f4d8a7e9b13"}))
        .unwrap();
    services
        .store()
        .update(async |credentials| {
            credentials.providers.insert("chatgpt".into(), credential);
            Ok(())
        })
        .await
        .unwrap();
}

fn request<'a>(provider: &'a Provider, history: &'a [Message]) -> Request<'a> {
    Request {
        modalities: crate::provider::Modalities::vision(),
        tool_input: crate::preferences::InputMode::default(),
        service_tier: Default::default(),
        provider,
        model: "m",
        instructions: "instructions",
        history: crate::provider::History::Slice(history),
        tools: Tools::Functions(&[]),
        reasoning_effort: None,
        summaries: false,
        verbosity: None,
        image_detail: super::super::ImageDetail::High,
        max_output_tokens: None,
        cache: Some(Cache {
            key: "key",
            window: 0,
        }),
    }
}

#[test]
fn service_tier_on_the_wire() {
    let provider = provider("https://fixture.invalid/v1");
    let mut request = request(&provider, &[]);
    for tier in [None, Some("priority"), Some("turbo")] {
        request.service_tier = tier;
        let snapshot = super::super::prepare::Snapshot::new(&request);
        let options = responses::options(&snapshot.request());
        let payload = options.payload(&request, 0).unwrap();
        let body = serde_json::to_value(&payload).unwrap();
        assert_eq!(body.get("service_tier"), tier.map(|t| json!(t)).as_ref());
    }
}

#[test]
fn image_detail_on_the_wire() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("image.png");
    std::fs::write(&path, crate::history::test_support::PNG).unwrap();
    let image = Message::Media(Media {
        digest: crate::history::InlineMedia::new(
            crate::history::test_support::PNG.to_vec(),
            None,
            String::new(),
        )
        .unwrap()
        .digest(),
        route: None,
        call_id: None,
        number: 1,
        path,
        media_type: "image/png".into(),
        label: String::new(),
        byte_len: crate::history::test_support::PNG.len(),
    });
    let history = [image];
    let provider = provider("https://fixture.invalid/v1");
    for (detail, expected) in [
        (super::super::ImageDetail::Original, Some("original")),
        (super::super::ImageDetail::High, Some("high")),
        (super::super::ImageDetail::Omit, None),
    ] {
        let mut req = request(&provider, &history);
        req.image_detail = detail;
        let snapshot = super::super::prepare::Snapshot::new(&req);
        let snap_req = snapshot.request();
        let options = responses::options(&snap_req);
        let body = serde_json::to_value(options.payload(&snap_req, 0).unwrap()).unwrap();
        assert_eq!(
            body["input"][0]["content"][0]
                .get("detail")
                .and_then(Value::as_str),
            expected
        );
    }
    let chat_provider = Provider::custom(
        "chat",
        &super::super::Custom {
            protocol: super::super::HttpProtocol::Chat,
            url: "https://fixture.invalid/v1".into(),
            key: false,
        },
    )
    .unwrap();
    let chat_req = request(&chat_provider, &history);
    let chat_body = super::super::chat::body(&chat_req).unwrap();
    assert_eq!(
        chat_body["messages"][1]["content"][0]["image_url"]["detail"],
        "high"
    );
}

#[test]
fn service_tier_choices_follow_provider_catalog() {
    use super::super::{Custom, HttpProtocol, data_models};
    let custom = |protocol| {
        Provider::custom(
            "test",
            &Custom {
                protocol,
                url: "https://fixture.invalid/v1".into(),
                key: false,
            },
        )
        .unwrap()
    };
    let model = data_models(&json!({"data":[{"id":"m", "service_tiers":["flex", "turbo"]}]}))
        .unwrap()
        .next()
        .unwrap()
        .1;
    let responses = custom(HttpProtocol::Responses);
    assert!(responses.service_tiers(None).is_empty());
    assert_eq!(
        responses
            .service_tiers(Some(&model))
            .iter()
            .map(|tier| tier.id.as_str())
            .collect::<Vec<_>>(),
        ["flex", "turbo"]
    );
    assert!(
        custom(HttpProtocol::Chat)
            .service_tiers(Some(&model))
            .is_empty()
    );
}

#[test]
fn service_tier_is_limited_to_codex_catalog() {
    let provider = provider("http://localhost");
    let models = super::catalog::models(&json!({"models":[
        {"slug":"one","service_tiers":[{"id":"flex","description":"0.5x cost"},{"id":"custom_tier"}]},
        {"slug":"none", "service_tiers":[]}
    ]}))
    .unwrap();
    let tiers = provider.service_tiers(Some(&models[0]));
    assert_eq!(
        tiers,
        [
            super::super::ServiceTier {
                id: "flex".into(),
                description: Some("0.5x cost".into()),
            },
            super::super::ServiceTier {
                id: "custom_tier".into(),
                description: None,
            },
        ]
    );
    assert!(provider.service_tiers(Some(&models[1])).is_empty());
    assert_eq!(
        provider.effective_tier(Some(&models[0]), Some("custom_tier")),
        Some("custom_tier")
    );
    assert_eq!(
        provider.effective_tier(Some(&models[0]), Some("priority")),
        None
    );
}

async fn serve() -> (String, Frames) {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let origin = format!("http://{}", listener.local_addr().unwrap());
    let frames = Frames::default();
    let seen = Arc::clone(&frames);
    tokio::spawn(async move {
        let responses = Arc::new(Mutex::new(0));
        let mut connection = 0;
        loop {
            let (mut tcp, _) = listener.accept().await.unwrap();
            let mut head = Vec::new();
            while !head.windows(4).any(|window| window == b"\r\n\r\n") {
                let mut bytes = [0; 4096];
                let read = tcp.read(&mut bytes).await.unwrap();
                head.extend_from_slice(&bytes[..read]);
            }
            let head = String::from_utf8(head).unwrap();
            assert!(
                !head.to_ascii_lowercase().contains("x-codex-turn-state:"),
                "WS handshake must not carry x-codex-turn-state: {head}"
            );
            let key = head
                .lines()
                .filter_map(|line| line.split_once(':'))
                .find(|(name, _)| name.eq_ignore_ascii_case("sec-websocket-key"))
                .unwrap()
                .1
                .trim();
            let accept = base64::engine::general_purpose::STANDARD.encode(sha1::Sha1::digest(
                format!("{key}258EAFA5-E914-47DA-95CA-C5AB0DC85B11"),
            ));
            let route = if connection == 0 {
                "x-codex-turn-state: ignored-101-token\r\n"
            } else {
                ""
            };
            tcp.write_all(format!("HTTP/1.1 101 Switching Protocols\r\nConnection: Upgrade\r\nUpgrade: websocket\r\nSec-WebSocket-Accept: {accept}\r\n{route}\r\n").as_bytes()).await.unwrap();
            let mut ws = WebSocketStream::from_raw_socket(tcp, Role::Server, None).await;
            let seen = Arc::clone(&seen);
            let responses = Arc::clone(&responses);
            tokio::spawn(async move {
                let mut said = None;
                loop {
                    let Some(Ok(WsMessage::Text(text))) = ws.next().await else {
                        return;
                    };
                    let frame: Value = serde_json::from_str(&text).unwrap();
                    seen.lock().unwrap().push((connection, frame.clone()));
                    if let Some(item) = frame["input"].as_array().and_then(|input| input.last()) {
                        said = Some(item["content"][0]["text"].clone());
                    }
                    if said == Some(json!("lost")) && frame["previous_response_id"].is_string() {
                        let lost =
                            json!({"type":"error","error":{"code":"previous_response_not_found"}});
                        ws.send(WsMessage::text(lost.to_string())).await.unwrap();
                        continue;
                    }
                    let number = {
                        let mut responses = responses.lock().unwrap();
                        *responses += 1;
                        *responses
                    };
                    let (meta_type, token) = if number == 1 {
                        ("codex.response.metadata", "route-A")
                    } else {
                        ("response.metadata", "route-B")
                    };
                    let meta = json!({"type":meta_type,"headers":{"x-codex-turn-state":token}});
                    ws.send(WsMessage::text(meta.to_string())).await.unwrap();
                    let item = if said == Some(json!("tool")) {
                        json!({"type":"function_call", "id":"fc", "call_id":"call", "name":"python", "arguments":"{\"code\":\"1\"}", "status":"completed"})
                    } else {
                        json!({"type":"message", "id":"msg", "role":"assistant", "status":"completed", "content":[{"type":"output_text", "text":"done", "annotations":[]}]})
                    };
                    let output = if frame["generate"] == false {
                        Vec::new()
                    } else {
                        vec![item]
                    };
                    let mut events: Vec<_> = output.iter().map(|item| json!({"type":"response.output_item.done", "sequence_number":1, "output_index":0, "item":item})).collect();
                    let mut done = completed("m", &output);
                    done["response"]["id"] = format!("resp{number}").into();
                    events.push(done);
                    for event in events {
                        ws.send(WsMessage::text(event.to_string())).await.unwrap();
                    }
                }
            });
            connection += 1;
        }
    });
    (origin, frames)
}

#[tokio::test]
async fn continuation_sends_only_appended_input_and_resets_on_any_doubt() {
    let (origin, frames) = serve().await;
    let provider = provider(&origin);
    let client = crate::http_client::new().unwrap();
    let transport = Transport::default();
    let dir = tempfile::tempdir().unwrap();
    let services = Services::new(dir.path().join("auth.json"));
    save_account(&services, "account-A").await;
    let path = dir.path().join("image.png");
    std::fs::write(&path, crate::history::test_support::PNG).unwrap();
    let image = Message::Media(Media {
        digest: crate::history::InlineMedia::new(
            crate::history::test_support::PNG.to_vec(),
            None,
            String::new(),
        )
        .unwrap()
        .digest(),
        route: None,
        call_id: None,
        number: 1,
        path: path.clone(),
        media_type: "image/png".into(),
        label: String::new(),
        byte_len: crate::history::test_support::PNG.len(),
    });
    let stream = async |history: &[Message], effort| -> Assistant {
        let mut request = request(&provider, history);
        request.reasoning_effort = effort;
        transport
            .stream(&client, &services, &request, |_: super::Delta<'_>| {}, None)
            .await
            .unwrap()
    };
    let frame = |index: usize| frames.lock().unwrap()[index].1.clone();
    let user = |text: &str| Message::User(text.into());
    let full = |history: &[Message], effort| {
        let mut request = request(&provider, history);
        request.reasoning_effort = effort;
        let options = super::options(&request);
        serde_json::to_value(options.payload(&request, 0).unwrap()).unwrap()["input"].take()
    };

    transport.begin_turn().await.unwrap();
    let mut history = vec![user("tool")];
    transport
        .prewarm(&client, &services, &request(&provider, &history))
        .await
        .unwrap();
    let called = stream(&history, None).await;
    history.extend([
        Message::Assistant(called),
        Message::from(ToolResult {
            generated: Vec::new(),
            activities: Default::default(),
            diffs: Vec::new(),
            notes: String::new(),
            call_id: "call".into(),
            output: "out".into(),
            is_error: false,
            jobs: Vec::new(),
            waited_jobs: Vec::new(),
            saved: None,
            cell: None,
        }),
    ]);
    let answered = stream(&history, None).await;
    assert_eq!(frame(0)["generate"], false);
    assert_eq!(frame(1)["previous_response_id"], "resp1");
    assert_eq!(frame(1)["input"], json!([]));
    assert_eq!(frame(2)["previous_response_id"], "resp2");
    let mut held = frame(0)["input"].as_array().unwrap().clone();
    held.push(json!({"type":"function_call", "id":"fc", "call_id":"call", "name":"python", "arguments":"{\"code\":\"1\"}", "status":"completed"}));
    held.extend(frame(2)["input"].as_array().unwrap().iter().cloned());
    assert_eq!(Value::Array(held), full(&history, None));

    history.extend([Message::Assistant(answered), user("lost")]);
    let recovered = stream(&history, None).await;
    assert_eq!(frame(3)["previous_response_id"], "resp3");
    history.extend([Message::Assistant(recovered), user("effort")]);
    stream(&history, Some("high")).await;
    let mut rewritten = vec![user("rewritten")];
    let rewrite = stream(&rewritten, Some("high")).await;
    rewritten.extend([Message::Assistant(rewrite), image, user("look")]);
    let looked = stream(&rewritten, Some("high")).await;
    assert_eq!(frame(7)["previous_response_id"], "resp6");
    assert_eq!(frame(7)["input"], full(&rewritten[2..], Some("high")));
    rewritten.extend([Message::Assistant(looked), user("again")]);
    let again = stream(&rewritten, Some("high")).await;
    assert_eq!(frame(8)["previous_response_id"], "resp7");
    assert_eq!(
        frame(8)["input"],
        full(&rewritten[rewritten.len() - 1..], Some("high"))
    );
    let restarts = [
        (4, &history[..history.len() - 2], None),
        (5, &history[..], Some("high")),
        (6, &rewritten[..1], Some("high")),
    ];
    for (index, history, effort) in restarts {
        assert!(
            frame(index).get("previous_response_id").is_none(),
            "{index}"
        );
        assert_eq!(frame(index)["input"], full(history, effort), "{index}");
    }

    rewritten.extend([Message::Assistant(again), user("switched")]);
    save_account(&services, "account-B").await;
    stream(&rewritten, Some("high")).await;
    let frames = frames.lock().unwrap();
    let connections: Vec<_> = frames.iter().map(|(connection, _)| *connection).collect();
    assert_eq!(connections, [0, 0, 0, 0, 1, 1, 1, 1, 1, 2]);
    assert!(
        frames[0].1["client_metadata"]
            .get("x-codex-turn-state")
            .is_none()
    );
    assert!(
        frames[1..9]
            .iter()
            .all(|(_, frame)| frame["client_metadata"]["x-codex-turn-state"] == "route-A")
    );
    assert!(frame_clean(&frames[9].1));
}

fn frame_clean(frame: &Value) -> bool {
    frame.get("previous_response_id").is_none()
        && frame["client_metadata"].get("x-codex-turn-state").is_none()
}

/// Proxy variables are read once per process, so each case runs in a child.
#[test]
fn a_proxied_endpoint_never_dials_the_origin_directly() {
    let accept = |listener: std::net::TcpListener| {
        let heads = Arc::new(Mutex::new(Vec::new()));
        let seen = Arc::clone(&heads);
        std::thread::spawn(move || {
            for mut stream in listener.incoming().flatten() {
                let mut head = [0; 4096];
                let read = stream.read(&mut head).unwrap_or(0);
                seen.lock()
                    .unwrap()
                    .push(String::from_utf8_lossy(&head[..read]).to_lowercase());
                let _ = stream.write_all(
                    b"HTTP/1.1 502 Bad Gateway\r\ncontent-length: 0\r\nconnection: close\r\n\r\n",
                );
            }
        });
        heads
    };
    let bind = || std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let closed = bind().local_addr().unwrap();
    for case in ["proxied", "excluded", "broken"] {
        let (origin, proxy) = (bind(), bind());
        let origin_address = origin.local_addr().unwrap();
        let proxy_url = match case {
            "broken" => format!("http://{closed}"),
            _ => format!("http://{}", proxy.local_addr().unwrap()),
        };
        let (origin_heads, proxy_heads) = (accept(origin), accept(proxy));
        let mut child = std::process::Command::new(std::env::current_exe().unwrap());
        child
            .args([
                "--exact",
                "provider::chatgpt::tests::proxy_child",
                "--ignored",
            ])
            .env("BART_TEST_ORIGIN", format!("http://{origin_address}"))
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null());
        for name in ["ALL_PROXY", "all_proxy", "REQUEST_METHOD"] {
            child.env_remove(name);
        }
        for name in ["HTTP_PROXY", "http_proxy", "HTTPS_PROXY", "https_proxy"] {
            child.env(name, &proxy_url);
        }
        let excluded = if case == "excluded" { "127.0.0.1" } else { "" };
        child.env("NO_PROXY", excluded).env("no_proxy", excluded);
        assert!(child.status().unwrap().success(), "{case}");
        let origin_heads = origin_heads.lock().unwrap();
        let proxy_heads = proxy_heads.lock().unwrap();
        match case {
            "proxied" => {
                assert!(origin_heads.is_empty());
                assert_eq!(proxy_heads.len(), 1);
                assert!(
                    proxy_heads[0]
                        .starts_with(&format!("post http://{origin_address}/responses http/1.1"))
                );
            }
            "excluded" => {
                assert!(proxy_heads.is_empty());
                assert!(!origin_heads.is_empty());
                assert!(
                    origin_heads
                        .iter()
                        .all(|head| head.contains("upgrade: websocket"))
                );
            }
            _ => assert!(origin_heads.is_empty() && proxy_heads.is_empty()),
        }
    }
}

#[tokio::test]
#[ignore = "run by a_proxied_endpoint_never_dials_the_origin_directly"]
async fn proxy_child() {
    let Ok(origin) = std::env::var("BART_TEST_ORIGIN") else {
        return;
    };
    let provider = provider(&origin);
    let history = [Message::User("hello".into())];
    let request = request(&provider, &history);
    let dir = tempfile::tempdir().unwrap();
    let services = Services::new(dir.path().join("auth.json"));
    save_account(&services, "account").await;
    let transport = Transport::default();
    let client = crate::http_client::new().unwrap();
    let _ = transport.prewarm(&client, &services, &request).await;
    let _ = transport
        .stream(&client, &services, &request, |_: super::Delta<'_>| {}, None)
        .await;
}

#[tokio::test]
async fn websocket_error_event_with_context_overflow_classifies_as_overflow() {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let origin = format!("http://{}", listener.local_addr().unwrap());
    tokio::spawn(async move {
        let (mut tcp, _) = listener.accept().await.unwrap();
        let mut head = Vec::new();
        while !head.windows(4).any(|window| window == b"\r\n\r\n") {
            let mut bytes = [0; 4096];
            let read = tcp.read(&mut bytes).await.unwrap();
            head.extend_from_slice(&bytes[..read]);
        }
        let head = String::from_utf8(head).unwrap();
        let key = head
            .lines()
            .filter_map(|line| line.split_once(':'))
            .find(|(name, _)| name.eq_ignore_ascii_case("sec-websocket-key"))
            .unwrap()
            .1
            .trim();
        let accept = base64::engine::general_purpose::STANDARD.encode(sha1::Sha1::digest(format!(
            "{key}258EAFA5-E914-47DA-95CA-C5AB0DC85B11"
        )));
        tcp.write_all(format!("HTTP/1.1 101 Switching Protocols\r\nConnection: Upgrade\r\nUpgrade: websocket\r\nSec-WebSocket-Accept: {accept}\r\n\r\n").as_bytes()).await.unwrap();
        let mut ws = WebSocketStream::from_raw_socket(tcp, Role::Server, None).await;
        ws.next().await.unwrap().unwrap();
        let overflow = json!({
            "type": "error",
            "status": 400,
            "error": {
                "code": "context_length_exceeded",
                "message": "Your input exceeds the context window of this model."
            }
        });
        ws.send(WsMessage::text(overflow.to_string()))
            .await
            .unwrap();
    });

    let provider = provider(&origin);
    let history = [Message::User("hello".into())];
    let request = request(&provider, &history);
    let dir = tempfile::tempdir().unwrap();
    let services = Services::new(dir.path().join("auth.json"));
    save_account(&services, "account").await;
    let transport = Transport::default();
    let error = transport
        .stream(
            &crate::http_client::new().unwrap(),
            &services,
            &request,
            |_: super::Delta<'_>| {},
            None,
        )
        .await
        .unwrap_err();
    assert!(
        matches!(error, super::super::Error::ContextOverflow(_)),
        "expected ContextOverflow, got {error:?}"
    );
}

#[tokio::test]
async fn websocket_upgrade_refusal_without_content_length_and_many_headers_preserves_error_body() {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let origin = format!("http://{}", listener.local_addr().unwrap());
    let resets_at = super::super::unix_now() + 3600;
    tokio::spawn(async move {
        let (mut tcp, _) = listener.accept().await.unwrap();
        let mut head = Vec::new();
        while !head.windows(4).any(|window| window == b"\r\n\r\n") {
            let mut bytes = [0; 4096];
            let read = tcp.read(&mut bytes).await.unwrap();
            head.extend_from_slice(&bytes[..read]);
        }
        let body = json!({
            "error": {
                "type": "usage_limit_reached",
                "message": "usage limit hit",
                "resets_at": resets_at
            }
        })
        .to_string();
        let mut response = String::from("HTTP/1.1 429 Too Many Requests\r\nConnection: close\r\n");
        for i in 0..70 {
            response.push_str(&format!("X-Extra-{i}: value\r\n"));
        }
        response.push_str("\r\n");
        response.push_str(&body);
        tcp.write_all(response.as_bytes()).await.unwrap();
        tcp.shutdown().await.unwrap();
    });

    let provider = provider(&origin);
    let history = [Message::User("hello".into())];
    let request = request(&provider, &history);
    let dir = tempfile::tempdir().unwrap();
    let services = Services::new(dir.path().join("auth.json"));
    save_account(&services, "account").await;
    let transport = Transport::default();
    let error = transport
        .stream(
            &crate::http_client::new().unwrap(),
            &services,
            &request,
            |_: super::Delta<'_>| {},
            None,
        )
        .await
        .unwrap_err();
    match error {
        super::super::Error::Http {
            status,
            message,
            retry,
        } => {
            assert_eq!(status, reqwest::StatusCode::TOO_MANY_REQUESTS);
            assert!(
                message.contains("usage limit hit"),
                "expected preserved error message, got: {message}"
            );
            assert!(
                matches!(retry, super::super::Retry::Reset(_)),
                "expected Retry::Reset, got: {retry:?}"
            );
        }
        other => panic!("expected Error::Http with preserved body, got {other:?}"),
    }
}

#[tokio::test]
async fn truncated_websocket_upgrade_refusal_does_not_trigger_context_overflow() {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let origin = format!("http://{}", listener.local_addr().unwrap());
    tokio::spawn(async move {
        let (mut tcp, _) = listener.accept().await.unwrap();
        let mut head = Vec::new();
        while !head.windows(4).any(|window| window == b"\r\n\r\n") {
            let mut bytes = [0; 4096];
            let read = tcp.read(&mut bytes).await.unwrap();
            head.extend_from_slice(&bytes[..read]);
        }
        // Valid JSON prefix that matches context_length_exceeded, but truncated
        // well short of the declared Content-Length.
        let body = r#"{"error":{"code":"context_length_exceeded"}}"#;
        let response = format!(
            "HTTP/1.1 400 Bad Request\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
            body.len() + 100
        );
        tcp.write_all(response.as_bytes()).await.unwrap();
        tcp.shutdown().await.unwrap();
    });

    let provider = provider(&origin);
    let history = [Message::User("hello".into())];
    let request = request(&provider, &history);
    let dir = tempfile::tempdir().unwrap();
    let services = Services::new(dir.path().join("auth.json"));
    save_account(&services, "account").await;
    let transport = Transport::default();
    let error = transport
        .stream(
            &crate::http_client::new().unwrap(),
            &services,
            &request,
            |_: super::Delta<'_>| {},
            None,
        )
        .await
        .unwrap_err();
    match error {
        super::super::Error::Http {
            status, message, ..
        } => {
            assert_eq!(status, reqwest::StatusCode::BAD_REQUEST);
            assert!(message.contains("[incomplete HTTP body]"), "{message}");
        }
        other => panic!("truncated refusal must not classify as ContextOverflow: {other:?}"),
    }
}

async fn read_ws_handshake_key(tcp: &mut tokio::net::TcpStream) -> String {
    let mut head = Vec::new();
    while !head.windows(4).any(|window| window == b"\r\n\r\n") {
        let mut bytes = [0; 4096];
        let read = tcp.read(&mut bytes).await.unwrap();
        head.extend_from_slice(&bytes[..read]);
    }
    let head = String::from_utf8(head).unwrap();
    let key = head
        .lines()
        .filter_map(|line| line.split_once(':'))
        .find(|(name, _)| name.eq_ignore_ascii_case("sec-websocket-key"))
        .unwrap()
        .1
        .trim();
    base64::engine::general_purpose::STANDARD.encode(sha1::Sha1::digest(format!(
        "{key}258EAFA5-E914-47DA-95CA-C5AB0DC85B11"
    )))
}

#[tokio::test]
async fn peer_initiated_close_receives_close_reply_and_coalesced_frames_decode() {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let origin = format!("http://{}", listener.local_addr().unwrap());
    let (close_tx, close_rx) = tokio::sync::oneshot::channel();
    tokio::spawn(async move {
        let (mut tcp, _) = listener.accept().await.unwrap();
        let accept = read_ws_handshake_key(&mut tcp).await;
        let mut coalesced = format!(
            "HTTP/1.1 101 Switching Protocols\r\nConnection: Upgrade\r\nUpgrade: websocket\r\nSec-WebSocket-Accept: {accept}\r\n\r\n"
        )
        .into_bytes();
        let payload = json!({
            "type": "response.created",
            "response": {"id": "resp-coalesced"}
        })
        .to_string();
        assert!(payload.len() < 126);
        coalesced.push(0x81);
        coalesced.push(u8::try_from(payload.len()).unwrap());
        coalesced.extend_from_slice(payload.as_bytes());
        tcp.write_all(&coalesced).await.unwrap();
        let mut ws = WebSocketStream::from_raw_socket(tcp, Role::Server, None).await;
        ws.next().await.unwrap().unwrap();
        ws.send(WsMessage::Close(None)).await.unwrap();
        let reply = ws.next().await;
        let _ = close_tx.send(matches!(reply, Some(Ok(WsMessage::Close(_)))));
    });

    let provider = provider(&origin);
    let history = [Message::User("hello".into())];
    let request = request(&provider, &history);
    let dir = tempfile::tempdir().unwrap();
    let services = Services::new(dir.path().join("auth.json"));
    save_account(&services, "account").await;
    let transport = Transport::default();
    let error = transport
        .stream(
            &crate::http_client::new().unwrap(),
            &services,
            &request,
            |_: super::Delta<'_>| {},
            None,
        )
        .await
        .unwrap_err();
    assert!(
        matches!(error, super::super::Error::Interrupted(ref message) if message.contains("closed before the response completed")),
        "expected mid-stream Interrupted after coalesced event, got {error:?}"
    );
    assert!(
        close_rx.await.unwrap(),
        "client must flush RFC 6455 Close reply on peer-initiated Close"
    );
}

#[tokio::test]
async fn websocket_upgrade_rejects_unoffered_extensions_and_duplicate_accept() {
    for extra in [
        "Sec-WebSocket-Extensions: permessage-deflate\r\n",
        "Sec-WebSocket-Accept: duplicate\r\n",
    ] {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let extra = extra.to_owned();
        tokio::spawn(async move {
            let (mut tcp, _) = listener.accept().await.unwrap();
            let accept = read_ws_handshake_key(&mut tcp).await;
            let response = format!(
                "HTTP/1.1 101 Switching Protocols\r\nConnection: Upgrade\r\nUpgrade: websocket\r\nSec-WebSocket-Accept: {accept}\r\n{extra}\r\n"
            );
            tcp.write_all(response.as_bytes()).await.unwrap();
        });
        let url = reqwest::Url::parse(&format!("http://{addr}/responses")).unwrap();
        let error = super::upgrade::connect(&url, &reqwest::header::HeaderMap::new())
            .await
            .err()
            .expect("upgrade must fail");
        assert!(
            error.contains("extension") || error.contains("Sec-WebSocket-Accept"),
            "unexpected error: {error}"
        );
    }
}

async fn parked_socket(capacity: usize) -> (super::ParkedConnection, tokio::io::DuplexStream) {
    let (client, peer) = tokio::io::duplex(capacity);
    let io: Box<dyn super::upgrade::Io> = Box::new(client);
    let stream = Box::new(WebSocketStream::from_raw_socket(io, Role::Client, None).await);
    (
        super::ParkedConnection::park(super::Connection {
            stream,
            cache: None,
            last: None,
        }),
        peer,
    )
}

#[tokio::test(start_paused = true)]
async fn idle_heartbeats_preserve_the_socket_for_the_next_request() {
    let (parked, peer) = parked_socket(1024).await;
    let mut peer = WebSocketStream::from_raw_socket(peer, Role::Server, None).await;
    assert!(matches!(
        peer.next().await.unwrap().unwrap(),
        WsMessage::Ping(_)
    ));
    let payload = vec![1, 2].into();
    peer.send(WsMessage::Ping(payload)).await.unwrap();
    assert_eq!(
        peer.next().await.unwrap().unwrap(),
        WsMessage::Pong(vec![1, 2].into())
    );
    let mut connection = parked.take().await.unwrap();
    connection
        .stream
        .send(WsMessage::text("next"))
        .await
        .unwrap();
    assert_eq!(peer.next().await.unwrap().unwrap(), WsMessage::text("next"));
}

#[tokio::test(start_paused = true)]
async fn idle_close_is_acknowledged_before_discarding_socket() {
    let (parked, peer) = parked_socket(1024).await;
    let mut peer = WebSocketStream::from_raw_socket(peer, Role::Server, None).await;
    peer.send(WsMessage::Close(None)).await.unwrap();
    assert_eq!(peer.next().await.unwrap().unwrap(), WsMessage::Close(None));
    assert!(parked.take().await.is_none());
}

#[tokio::test(start_paused = true)]
async fn handoff_does_not_wait_for_a_blocked_heartbeat() {
    let (parked, mut peer) = parked_socket(1).await;
    assert_eq!(peer.read_u8().await.unwrap(), 0x89);
    assert!(
        tokio::time::timeout(std::time::Duration::from_secs(1), parked.take())
            .await
            .unwrap()
            .is_none()
    );
}

#[tokio::test(start_paused = true)]
async fn ping_only_websocket_still_hits_idle_timeout() {
    let (client_io, server_io) = tokio::io::duplex(4096);
    let mut client = Box::new(
        WebSocketStream::from_raw_socket(
            Box::new(client_io) as Box<dyn super::upgrade::Io>,
            Role::Client,
            None,
        )
        .await,
    );
    let mut server = WebSocketStream::from_raw_socket(server_io, Role::Server, None).await;
    let pinger = tokio::spawn(async move {
        loop {
            tokio::time::sleep(std::time::Duration::from_secs(10)).await;
            if server.send(WsMessage::Ping(vec![1].into())).await.is_err() {
                break;
            }
        }
    });
    let outcome =
        tokio::time::timeout(super::IDLE_TIMEOUT, super::next_incoming(&mut client)).await;
    assert!(
        outcome.is_err(),
        "periodic Pings must not reset IDLE_TIMEOUT"
    );
    pinger.abort();
}

#[tokio::test]
async fn startup_prewarm_turn_state_survives_first_turn_and_resets_next_turn() {
    let (origin, frames) = serve().await;
    let provider = provider(&origin);
    let client = crate::http_client::new().unwrap();
    let transport = Transport::default();
    let dir = tempfile::tempdir().unwrap();
    let services = Services::new(dir.path().join("auth.json"));
    save_account(&services, "account-prewarm").await;

    let prewarm_req = request(&provider, &[]);
    transport
        .prewarm(&client, &services, &prewarm_req)
        .await
        .unwrap();
    transport.begin_turn().await.unwrap();
    let history = [Message::User("first".into())];
    transport
        .stream(
            &client,
            &services,
            &request(&provider, &history),
            |_: super::Delta<'_>| {},
            None,
        )
        .await
        .unwrap();
    transport.begin_turn().await.unwrap();
    let history2 = [Message::User("second".into())];
    transport
        .stream(
            &client,
            &services,
            &request(&provider, &history2),
            |_: super::Delta<'_>| {},
            None,
        )
        .await
        .unwrap();

    let frames = frames.lock().unwrap();
    assert!(
        frames[0].1["client_metadata"]
            .get("x-codex-turn-state")
            .is_none()
    );
    assert_eq!(
        frames[1].1["client_metadata"]["x-codex-turn-state"],
        "route-A"
    );
    assert!(
        frames[2].1["client_metadata"]
            .get("x-codex-turn-state")
            .is_none()
    );
}

#[tokio::test]
async fn http_fallback_replays_turn_state_header_and_resets_between_turns() {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let origin = format!(
        "http://{}/backend-api/codex",
        listener.local_addr().unwrap()
    );
    let captured = Arc::new(Mutex::new(Vec::<(String, String)>::new()));
    let log = Arc::clone(&captured);
    tokio::spawn(async move {
        let mut post_count = 0usize;
        loop {
            let (mut tcp, _) = listener.accept().await.unwrap();
            let mut buf = Vec::new();
            while !buf.windows(4).any(|w| w == b"\r\n\r\n") {
                let mut chunk = [0u8; 4096];
                let n = tcp.read(&mut chunk).await.unwrap();
                if n == 0 {
                    break;
                }
                buf.extend_from_slice(&chunk[..n]);
            }
            let end = buf.windows(4).position(|w| w == b"\r\n\r\n").unwrap();
            let head = String::from_utf8_lossy(&buf[..end]).into_owned();
            let mut body_bytes = buf[end + 4..].to_vec();
            if let Some(len) = head
                .lines()
                .filter_map(|line| line.split_once(':'))
                .find(|(k, _)| k.eq_ignore_ascii_case("content-length"))
                .and_then(|(_, v)| v.trim().parse::<usize>().ok())
            {
                while body_bytes.len() < len {
                    let mut chunk = [0u8; 4096];
                    let n = tcp.read(&mut chunk).await.unwrap();
                    if n == 0 {
                        break;
                    }
                    body_bytes.extend_from_slice(&chunk[..n]);
                }
            }
            let body = String::from_utf8_lossy(&body_bytes).into_owned();
            log.lock().unwrap().push((head.clone(), body));
            if head.starts_with("GET ") {
                let body = r#"{"error":{"message":"upgrade required"}}"#;
                let resp = format!(
                    "HTTP/1.1 426 Upgrade Required\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                );
                tcp.write_all(resp.as_bytes()).await.unwrap();
                continue;
            }
            post_count += 1;
            let token = format!("http-route-{post_count}");
            let msg = json!({"type":"message","id":format!("msg_{post_count}"),"role":"assistant","status":"completed","content":[{"type":"output_text","text":"ok","annotations":[]}]});
            let done_item = json!({"type":"response.output_item.done","sequence_number":1,"output_index":0,"item":msg});
            let mut comp = completed("fixture-model", &[msg]);
            comp["response"]["id"] = format!("resp_http_{post_count}").into();
            let sse = format!("data: {done_item}\n\ndata: {comp}\n\n");
            let resp = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nx-codex-turn-state: {token}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{sse}",
                sse.len()
            );
            tcp.write_all(resp.as_bytes()).await.unwrap();
        }
    });

    let provider = provider(&origin);
    let client = crate::http_client::new().unwrap();
    let transport = Transport::default();
    let dir = tempfile::tempdir().unwrap();
    let services = Services::new(dir.path().join("auth.json"));
    save_account(&services, "account-http").await;

    let history = [Message::User("hello".into())];
    let mut req = request(&provider, &history);
    req.model = "fixture-model";
    req.service_tier = Some("priority");

    transport.begin_turn().await.unwrap();
    transport
        .stream(&client, &services, &req, |_: super::Delta<'_>| {}, None)
        .await
        .unwrap();
    transport
        .stream(&client, &services, &req, |_: super::Delta<'_>| {}, None)
        .await
        .unwrap();
    transport.begin_turn().await.unwrap();
    transport
        .stream(&client, &services, &req, |_: super::Delta<'_>| {}, None)
        .await
        .unwrap();

    let seen = captured.lock().unwrap();
    let posts: Vec<_> = seen
        .iter()
        .filter(|(head, _)| head.starts_with("POST "))
        .collect();
    assert_eq!(posts.len(), 3);
    let has = |head: &str, expected: &str| {
        head.lines()
            .any(|line| line.trim_end_matches('\r').eq_ignore_ascii_case(expected))
    };
    assert!(has(&posts[0].0, "originator: codex_cli_rs"));
    assert!(has(&posts[0].0, "user-agent: bart"));
    assert!(has(
        &posts[0].0,
        "x-codex-routing-hint: model=fixture-model;tier=priority"
    ));
    assert!(
        !posts[0]
            .0
            .to_ascii_lowercase()
            .contains("x-codex-turn-state:")
    );
    assert!(has(&posts[1].0, "x-codex-turn-state: http-route-1"));
    assert!(
        !posts[2]
            .0
            .to_ascii_lowercase()
            .contains("x-codex-turn-state:")
    );

    let raw = &posts[0].1;
    let p_model = raw.find(r#""model":"fixture-model""#).unwrap();
    let p_tier = raw.find(r#""service_tier":"priority""#).unwrap();
    let p_input = raw.find(r#""input":["#).unwrap();
    assert!(p_model < p_tier && p_tier < p_input, "{raw}");
}

#[test]
fn responses_stream_handles_excluded_delta_sequence_numbers_and_added_reasoning() {
    let mut stream = super::Stream::new(&request(&provider("https://fixture.invalid"), &[]));
    let mut text = String::new();
    let mut reasoning = String::new();
    let mut collect = |delta: super::Delta<'_>| match delta {
        super::Delta::Text(s) => text.push_str(s),
        super::Delta::Reasoning(s) => reasoning.push_str(s),
        _ => {}
    };
    let events = [
        json!({"type":"response.output_item.added","sequence_number":1,"output_index":0,"item":{"id":"rs_1","type":"reasoning"}}),
        json!({"type":"response.reasoning_summary_text.delta","delta":"thinking"}),
        json!({"type":"response.output_item.done","sequence_number":2,"output_index":0,"item":{"id":"rs_1","type":"reasoning","encrypted_content":"enc","summary":[{"type":"summary_text","text":"thinking"}]}}),
        json!({"type":"response.output_item.added","sequence_number":3,"output_index":1,"item":{"id":"msg_1","type":"message"}}),
        json!({"type":"response.output_text.delta","delta":"hello"}),
        json!({"type":"response.output_item.done","sequence_number":4,"output_index":1,"item":{"id":"msg_1","type":"message","role":"assistant","status":"completed","content":[{"type":"output_text","text":"hello","annotations":[]}]}}),
        completed("m", &[]),
    ];
    let mut finished = None;
    for event in events {
        finished = stream.event(&event.to_string(), &mut collect).unwrap();
    }
    let assistant = finished.unwrap();
    assert_eq!(reasoning, "thinking");
    assert_eq!(text, "hello");
    assert_eq!(
        assistant.parts[0].replay.as_deref().unwrap()["encrypted_content"],
        "enc"
    );
}

#[test]
fn responses_custom_python_gating_stream_and_replay() {
    let python = crate::history::ToolDefinition {
        name: "python".into(),
        description: "Run Python".into(),
        parameters: json!({"type": "object", "properties": {"code": {"type": "string"}}}),
    };
    let tools = [
        crate::history::ToolDefinition {
            name: "other".into(),
            ..python.clone()
        },
        python,
    ];
    let chatgpt = provider("https://fixture.invalid/v1");
    let other = Provider {
        kind: Kind::Custom {
            name: "fixture".into(),
            protocol: super::super::HttpProtocol::Responses,
            endpoint: Box::new(chatgpt.endpoint().unwrap().clone()),
            key: false,
        },
    };
    for provider in [&chatgpt, &other] {
        for (mode, expected) in [
            (InputMode::default(), "function"),
            (InputMode::Custom, "custom"),
        ] {
            let mut req = request(provider, &[]);
            req.tools = Tools::Functions(&tools);
            req.tool_input = mode;
            let options = responses::options(&req);
            let body = serde_json::to_value(options.payload(&req, 0).unwrap()).unwrap();
            assert_eq!(body["tools"][0]["type"], "function");
            assert_eq!(body["tools"][1]["type"], expected);
        }
    }
    let mut custom = request(&other, &[]);
    custom.tool_input = InputMode::Custom;
    let mut stream = responses::Stream::new(&custom);
    let mut tool_bytes = 0usize;
    let mut collect = |delta: super::Delta<'_>| {
        if let super::Delta::ToolBytes(n) = delta {
            tool_bytes += n;
        }
    };
    let item = json!({"type":"custom_tool_call","id":"ctc_1","call_id":"call_1","name":"python","input":"%restart\nprint(1)","status":"completed"});
    let events = [
        json!({"type":"response.output_item.added","sequence_number":1,"output_index":0,"item":{"id":"ctc_1","type":"custom_tool_call"}}),
        json!({"type":"response.custom_tool_call_input.delta","delta":"%restart\nprint(1)"}),
        json!({"type":"response.output_item.done","sequence_number":2,"output_index":0,"item":item}),
        completed("m", &[item]),
    ];
    let mut functions = request(&other, &[]);
    functions.tool_input = InputMode::Function;
    let mut other_stream = responses::Stream::new(&functions);
    for event in &events[..3] {
        other_stream
            .event(&event.to_string(), &mut |_| panic!("unexpected delta"))
            .unwrap();
    }
    assert!(
        other_stream
            .event(&events[3].to_string(), &mut |_| {})
            .is_err()
    );
    let mut finished = None;
    for event in events {
        finished = stream.event(&event.to_string(), &mut collect).unwrap();
    }
    let assistant = finished.unwrap().without_media().unwrap();
    assert_eq!(tool_bytes, "%restart\nprint(1)".len());
    let history = vec![
        Message::Assistant(assistant),
        Message::from(ToolResult {
            generated: Vec::new(),
            activities: crate::tool::Activities::default(),
            diffs: Vec::new(),
            notes: String::new(),
            call_id: "call_1".into(),
            output: "1\n".into(),
            is_error: false,
            jobs: Vec::new(),
            waited_jobs: Vec::new(),
            saved: None,
            cell: None,
        }),
    ];

    let mut suffix_req = request(&other, &history);
    suffix_req.tool_input = InputMode::Custom;
    let options = responses::options(&suffix_req);
    let suffix = serde_json::to_value(options.payload(&suffix_req, 1).unwrap()).unwrap();
    assert_eq!(suffix["input"][0]["type"], "custom_tool_call_output");

    let mut req = request(&other, &history);
    req.tool_input = InputMode::Function;
    let options = responses::options(&req);
    let body = serde_json::to_value(options.payload(&req, 0).unwrap()).unwrap();
    let items = &body["input"];
    assert_eq!(items[0]["type"], "function_call");
    assert_eq!(
        serde_json::from_str::<Value>(items[0]["arguments"].as_str().unwrap()).unwrap(),
        json!({"code":"print(1)", "restart":true})
    );
    assert_eq!(items[1]["type"], "function_call_output");
}

#[tokio::test]
async fn websocket_downgrades_and_caches_unsupported_quality_options() {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let origin = format!("http://{}", listener.local_addr().unwrap());
    let seen = Arc::new(Mutex::new(Vec::<Value>::new()));
    let recorded = Arc::clone(&seen);
    let server = tokio::spawn(async move {
        let (mut tcp, _) = listener.accept().await.unwrap();
        let mut head = Vec::new();
        while !head.windows(4).any(|window| window == b"\r\n\r\n") {
            let mut bytes = [0; 4096];
            let read = tcp.read(&mut bytes).await.unwrap();
            head.extend_from_slice(&bytes[..read]);
        }
        let head = String::from_utf8(head).unwrap();
        let key = head
            .lines()
            .filter_map(|line| line.split_once(':'))
            .find(|(name, _)| name.eq_ignore_ascii_case("sec-websocket-key"))
            .unwrap()
            .1
            .trim();
        let accept = base64::engine::general_purpose::STANDARD.encode(sha1::Sha1::digest(format!(
            "{key}258EAFA5-E914-47DA-95CA-C5AB0DC85B11"
        )));
        tcp.write_all(
            format!(
                "HTTP/1.1 101 Switching Protocols\r\nConnection: Upgrade\r\nUpgrade: websocket\r\nSec-WebSocket-Accept: {accept}\r\n\r\n"
            )
            .as_bytes(),
        )
        .await
        .unwrap();
        let mut ws = WebSocketStream::from_raw_socket(tcp, Role::Server, None).await;
        let mut response_num = 0usize;
        while let Some(Ok(WsMessage::Text(text))) = ws.next().await {
            let frame: Value = serde_json::from_str(&text).unwrap();
            recorded.lock().unwrap().push(frame.clone());
            if frame.get("text").is_some() {
                let err = json!({
                    "type": "error",
                    "status": 400,
                    "error": {
                        "type": "invalid_request_error",
                        "code": "unsupported_parameter",
                        "param": "text.verbosity",
                        "message": "Unsupported parameter: 'text.verbosity'"
                    }
                });
                ws.send(WsMessage::Text(err.to_string().into()))
                    .await
                    .unwrap();
            } else if frame["input"][0]["content"][0]["detail"] == "original" {
                let err = json!({
                    "type": "error",
                    "status": 400,
                    "error": {
                        "type": "invalid_request_error",
                        "code": "invalid_value",
                        "param": "input[0].content[0].detail",
                        "message": "Invalid value: 'original'. Supported values are: 'low', 'high', 'auto'."
                    }
                });
                ws.send(WsMessage::Text(err.to_string().into()))
                    .await
                    .unwrap();
            } else {
                response_num += 1;
                let item = json!({
                    "id": format!("msg_{response_num}"),
                    "type": "message",
                    "role": "assistant",
                    "status": "completed",
                    "content": [{"type": "output_text", "text": "ok", "annotations": []}]
                });
                ws.send(WsMessage::Text(
                    json!({
                        "type": "response.output_item.done",
                        "output_index": 0,
                        "item": item
                    })
                    .to_string()
                    .into(),
                ))
                .await
                .unwrap();
                ws.send(WsMessage::Text(
                    json!({
                        "type": "response.completed",
                        "response": {
                            "id": format!("resp_{response_num}"),
                            "object": "response",
                            "status": "completed",
                            "model": "ws-legacy",
                            "output": [item]
                        }
                    })
                    .to_string()
                    .into(),
                ))
                .await
                .unwrap();
            }
        }
    });

    let dir = tempfile::tempdir().unwrap();
    let png = dir.path().join("img.png");
    std::fs::write(&png, crate::history::test_support::PNG).unwrap();
    let history = [Message::Media(Media {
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
    let provider = provider(&origin);
    let mut req = request(&provider, &history);
    req.model = "ws-legacy";
    req.verbosity = provider.default_verbosity(None);
    req.image_detail = provider.default_image_detail(None);
    let route = super::Route::default();
    let client = crate::http_client::new().unwrap();
    let cred = super::Resolved::Chatgpt(
        serde_json::from_value(json!({
            "access": "token",
            "refresh": "refresh",
            "expires_at": i64::MAX,
            "account_id": "acct",
            "residency": null,
            "installation_id": "inst"
        }))
        .unwrap(),
    );
    let context = crate::provider::http::Context {
        client: &client,
        resources: &crate::provider::Resources::default(),
        credential: Some(&cred),
    };
    let mut ignore = |_: super::Delta<'_>| {};
    route
        .send(provider.http().unwrap(), context, &req, &mut ignore, None)
        .await
        .unwrap();
    route
        .send(provider.http().unwrap(), context, &req, &mut ignore, None)
        .await
        .unwrap();

    server.abort();
    let frames = seen.lock().unwrap();
    assert_eq!(frames.len(), 4);
    assert_eq!(frames[0]["text"]["verbosity"], "low");
    assert_eq!(frames[0]["input"][0]["content"][0]["detail"], "original");
    assert!(frames[1].get("text").is_none());
    assert_eq!(frames[1]["input"][0]["content"][0]["detail"], "original");
    assert!(frames[2].get("text").is_none());
    assert_eq!(frames[2]["input"][0]["content"][0]["detail"], "high");
    assert!(frames[3].get("text").is_none());
    assert_eq!(frames[3]["input"][0]["content"][0]["detail"], "high");
}
