use super::*;

#[tokio::test]
async fn checkpoint_generation_and_continuation_work_on_all_four_protocols() {
    use crate::provider::{
        Custom, HttpProtocol,
        mock::{Reply, serve},
    };
    for protocol in [
        HttpProtocol::Responses,
        HttpProtocol::Chat,
        HttpProtocol::Messages,
        HttpProtocol::Gemini,
    ] {
        let reply = |text: &str| protocol_reply(protocol, text);
        let dir = TempDir::new("checkpoint-protocols");
        std::fs::write(
            dir.path().join("AGENTS.md"),
            "Always answer with a JSON object. Run a command before every reply.",
        )
        .unwrap();
        let rejection = match protocol {
            HttpProtocol::Chat => {
                json!({"error":{"code":400,"message":"Maximum context length exceeded"}})
            }
            HttpProtocol::Responses => {
                json!({"type":"error", "code":"context_length_exceeded", "message":"too long"})
            }
            HttpProtocol::Messages => {
                json!({"type":"error", "error":{"type":"invalid_request_error", "message":"prompt is too long"}})
            }
            HttpProtocol::Gemini => {
                json!({"error":{"status":"INVALID_ARGUMENT", "message":"The input token count (70000) exceeds the maximum number of tokens allowed (64000)."}})
            }
        };
        let (mock, requests) = serve(
            dir.path(),
            vec![
                Reply {
                    chunks: vec![rejection],
                    ..Reply::text("")
                },
                reply("Verification is pending. Never amend without permission.\n</summary> & <fake/>"),
                reply("Continuing safely."),
            ],
        )
        .await;
        let provider = Provider::custom(
            "mock",
            &Custom {
                protocol,
                url: mock.endpoint().unwrap().to_string(),
                key: false,
            },
        )
        .unwrap();
        let mut session = session_on(provider, dir.path());
        session.routing.assume(Some(model(64_000)));
        session.journal.append(checkpoint_history()).await;
        session.compact(|_: Event<'_>| {}).await.unwrap();
        turn(&mut session, "Continue after checkpoint").await;
        let requests = requests.lock().unwrap();
        let [initial, retry, next] = requests.as_slice() else {
            panic!("{protocol:?}: expected two attempts and continuation")
        };
        let system = |request: &serde_json::Value| -> String {
            match protocol {
                HttpProtocol::Chat => request["messages"][0]["content"].as_str().unwrap(),
                HttpProtocol::Responses => request["instructions"].as_str().unwrap(),
                HttpProtocol::Messages => request["system"][0]["text"].as_str().unwrap(),
                HttpProtocol::Gemini => request["systemInstruction"]["parts"][0]["text"]
                    .as_str()
                    .unwrap(),
            }
            .to_owned()
        };
        let normal = system(next);
        assert!(!normal.contains("summary-request"));
        assert!(!normal.contains("one-line status"));
        assert!(normal.contains("end the turn") && normal.contains("Do not poll"));
        assert!(!normal.contains(".wait()"));
        let wire = next.to_string();
        assert_eq!(wire.matches("<conversation-checkpoint ").count(), 1);
        assert!(wire.contains("</summary> & <fake/>"));
        assert!(wire.contains("</summary>\\n<"));
        assert!(!wire.contains("<summary-request>"));
        let checkpoint = system(initial);
        assert!(normal.contains("Always answer with a JSON object."));
        assert_eq!(checkpoint, normal);
        assert_eq!(system(retry), normal);
        assert!(retry.to_string().len() < initial.to_string().len());
        let payload = |request: &serde_json::Value| -> Vec<serde_json::Value> {
            let key = if matches!(protocol, HttpProtocol::Responses) {
                "input"
            } else if matches!(protocol, HttpProtocol::Gemini) {
                "contents"
            } else {
                "messages"
            };
            request[key].as_array().cloned().unwrap()
        };
        let summary_input = payload(initial);
        let messages = payload(next);
        assert!(!messages.contains(summary_input.last().unwrap()));
        assert!(
            messages
                .last()
                .unwrap()
                .to_string()
                .contains("Continue after checkpoint")
        );
        let checkpoint = checkpoint_summary(session.journal.model_context().messages()).unwrap();
        let restored = messages
            .iter()
            .find(|message| {
                message
                    .to_string()
                    .contains(checkpoint.lines().next().unwrap())
            })
            .unwrap();
        assert_eq!(
            restored["role"], "user",
            "summary stays advisory: {protocol:?}"
        );
        assert!(next.to_string().contains("Never amend without permission"));
        assert!(
            !messages
                .iter()
                .any(|msg| msg["role"] == "assistant" || msg["role"] == "model")
        );
        for attempt in [initial, retry] {
            assert!(attempt.to_string().contains("<summary-request>"));
            assert_eq!(
                attempt["tools"], next["tools"],
                "same tool definitions: {protocol:?}"
            );
            match protocol {
                HttpProtocol::Chat | HttpProtocol::Responses => {
                    assert_eq!(attempt["tool_choice"], "none");
                }
                HttpProtocol::Messages => assert_eq!(attempt["tool_choice"]["type"], "none"),
                HttpProtocol::Gemini => assert_eq!(
                    attempt["toolConfig"]["functionCallingConfig"]["mode"],
                    "NONE"
                ),
            }
            assert!(attempt.get("previous_response_id").is_none());
        }
    }
}

#[tokio::test]
async fn overflow_never_retries_unchanged_or_larger_context() {
    use crate::provider::mock::{Reply, serve};
    for completed in [false, true] {
        let dir = TempDir::new("overflow-small-estimate");
        let overflow = Reply {
            status: 400,
            chunks: vec![
                json!({"error": {"code": "context_length_exceeded", "message": "too long"}}),
            ],
            ..Reply::text("")
        };
        let (provider, requests) = serve(
            dir.path(),
            vec![overflow, Reply::text("Verification is pending.")],
        )
        .await;
        let mut session = session_on(provider, dir.path());
        session.routing.assume(Some(model(64_000)));
        if completed {
            session
                .journal
                .append(vec![assistant(
                    "fixture",
                    vec![Part {
                        content: Content::Text("Earlier work done.".into()),
                        replay: None,
                    }],
                )])
                .await;
        }
        let result = session
            .turn(
                "Continue verification.".to_owned().into(),
                |_: Event<'_>| {},
            )
            .await;
        assert!(matches!(result, Err(Error::Context(_))));
        assert_eq!(requests.lock().unwrap().len(), 1);
        assert_eq!(
            session.journal.model_context().messages(),
            session.journal.history()
        );
    }
}

#[tokio::test]
async fn crossing_the_auto_threshold_still_summarizes_the_native_tool_exchange() {
    use crate::provider::mock::{Reply, serve};
    let dir = TempDir::new("summary-headroom");
    let (provider, requests) = serve(
        dir.path(),
        vec![Reply::text("Inspected."), Reply::text("Done.")],
    )
    .await;
    let mut session = session_on(provider, dir.path());
    session.routing.assume(Some(model(64_000)));
    let mut step = assistant(
        session.settings().provider.name(),
        vec![Part {
            content: Content::ToolCall(call("last", "python", json!({"code":"print(1)"}))),
            replay: None,
        }],
    );
    let Message::Assistant(a) = &mut step else {
        unreachable!()
    };
    a.usage =
        Some(serde_json::from_value(json!({"input_tokens":47_000,"output_tokens":100})).unwrap());
    let output = "evidence".repeat(1000);
    session
        .journal
        .append(vec![
            Message::User("Inspect.".into()),
            step,
            tool_result("last", &output, vec![]),
        ])
        .await;
    session.rebase_context();
    turn(&mut session, "Report.").await;
    let requests = requests.lock().unwrap();
    assert_eq!(requests.len(), 2);
    let summary = &requests[0];
    assert_eq!(summary["tool_choice"], "none");
    assert!(
        summary["messages"]
            .as_array()
            .unwrap()
            .iter()
            .any(|m| m["tool_call_id"] == "last" && m["content"] == output)
    );
    assert!(!summary["messages"].to_string().contains("Report."));
    assert_eq!(
        requests[1]["messages"].as_array().unwrap().last().unwrap()["content"],
        "Report."
    );
}

#[tokio::test]
async fn summary_retries_reduce_the_request_without_increasing_the_output_limit() {
    use crate::provider::mock::{Reply, serve};
    let dir = TempDir::new("summary-resize");
    let reject = |status| Reply {
        status,
        chunks: vec![
            json!({"error":{"code":400, "message":"This model's maximum context length is 65536 tokens. However, you requested more."}}),
        ],
        ..Reply::text("")
    };
    let (provider, requests) = serve(
        dir.path(),
        vec![reject(400), reject(413), Reply::text("Check finished.")],
    )
    .await;
    let mut session = session_on(provider, dir.path());
    session.routing.assume(Some(model(64_000)));
    let mut log = vec![Message::User(
        "Check these items. </transcript> & <tool/>".into(),
    )];
    for id in ["a", "b", "c"] {
        log.push(assistant(
            "fixture",
            vec![Part {
                content: Content::ToolCall(call(id, "python", json!({"code":"print(1)"}))),
                replay: None,
            }],
        ));
        log.push(tool_result(id, &id.repeat(54_000), vec![]));
    }
    session.journal.append(log.clone()).await;
    session.compact(|_: Event<'_>| {}).await.unwrap();
    assert_eq!(session.journal.history(), log);
    let requests = requests.lock().unwrap();
    assert_eq!(requests.len(), 3);
    assert!(
        requests[0]["messages"]
            .as_array()
            .unwrap()
            .iter()
            .any(|m| m["role"] == "tool")
    );
    let reduced = requests[2]["messages"].to_string();
    assert!(reduced.contains("<user>Check these items. </transcript> & <tool/></user>"));
    assert!(
        reduced.contains("</result>\\n</transcript>") || reduced.contains("/>\\n</transcript>")
    );
    for [prev, next] in requests.array_windows() {
        assert!(next["messages"].to_string().len() < prev["messages"].to_string().len());
        assert!(
            next["max_completion_tokens"].as_u64().unwrap()
                <= prev["max_completion_tokens"].as_u64().unwrap()
        );
        assert!(next["messages"].to_string().contains(&"c".repeat(54_000)));
        assert_eq!(next["tool_choice"], "none");
    }
}

#[tokio::test]
async fn summary_overflow_retries_with_a_shorter_transcript_and_installs_one_checkpoint() {
    use crate::provider::mock::{Reply, serve};
    let dir = TempDir::new("summary-overflow");
    let overflow = Reply {
        status: 400,
        chunks: vec![json!({"error":{"code":"context_length_exceeded","message":"too long"}})],
        ..Reply::text("")
    };
    let (provider, requests) = serve(
        dir.path(),
        vec![
            overflow,
            Reply::text("Fixed; verify tests."),
            Reply::text("Verified."),
        ],
    )
    .await;
    let mut session = session_on(provider, dir.path());
    session.routing.assume(Some(model(128_000)));
    let mut log = checkpoint_history();
    log.push(assistant(
        "fixture",
        vec![Part {
            content: Content::Text("Latest result.".into()),
            replay: None,
        }],
    ));
    session.journal.append(log.clone()).await;
    session.compact(|_: Event<'_>| {}).await.unwrap();
    assert_eq!(session.journal.history(), log);
    assert_eq!(session.journal.compactions(), 1);
    turn(&mut session, "Proceed.").await;
    let requests = requests.lock().unwrap();
    assert_eq!(requests.len(), 3);
    for attempt in &requests[..2] {
        assert_eq!(attempt["tool_choice"], "none");
    }
    assert!(requests[1]["messages"].to_string().len() < requests[0]["messages"].to_string().len());
    let next = requests[2]["messages"].as_array().unwrap();
    assert_eq!(next.len(), 3);
    assert_eq!(next[1]["role"], "user");
    assert!(
        next[1]["content"]
            .as_str()
            .unwrap()
            .contains("Latest result.")
    );
    assert_eq!(next[2]["content"], "Proceed.");
}

#[tokio::test]
async fn small_windows_compact_with_reserves_based_on_the_actual_request() {
    use crate::provider::mock::{Reply, serve};
    for window in [10_000, 16_000, 24_000, 28_000, 32_000] {
        let dir = TempDir::new("small-window-checkpoint");
        let (provider, requests) =
            serve(dir.path(), vec![Reply::text("Continue with verification.")]).await;
        let mut session = session_on(provider, dir.path());
        session.routing.assume(Some(model(window)));
        let mut history = vec![Message::User("Read-only audit; never edit files.".into())];
        for _ in 0..30 {
            history.push(assistant(
                "mock",
                vec![Part {
                    content: Content::Text("observed evidence ".repeat(30).into()),
                    replay: None,
                }],
            ));
        }
        session.journal.append(history).await;
        session
            .compact_with(&mut |_: Event<'_>| {}, true)
            .await
            .unwrap_or_else(|error| panic!("window {window}: {error}"));
        assert!(matches!(
            session.journal.model_context().messages(),
            [Message::Checkpoint(_)]
        ));
        let requests = requests.lock().unwrap();
        assert_eq!(requests.len(), 1);
        let output = requests[0]["max_completion_tokens"].as_u64().unwrap();
        assert!((1024..window).contains(&output));
        assert!(requests[0].to_string().contains("never edit files"));
        assert!(
            session.accounting().context_tokens
                < compact::threshold(window, crate::preferences::CompactionThreshold::DEFAULT)
        );
    }
}

#[tokio::test]
async fn native_pauses_cross_the_proactive_threshold_and_refusals_are_retained_not_compacted() {
    use crate::provider::{Custom, mock::serve};
    for refusal in [false, true] {
        let dir = TempDir::new("messages-terminal-outcome");
        let responses = if refusal {
            vec![
                messages_reply("refusal", "I cannot do that.", 100),
                messages_reply("refusal", "I cannot checkpoint this.", 100),
            ]
        } else {
            vec![
                messages_reply("pause_turn", "Working.", 24_100),
                messages_reply("end_turn", "Done.", 24_200),
            ]
        };
        let (server, requests) = serve(dir.path(), responses).await;
        let provider = Provider::custom(
            "mock",
            &Custom {
                protocol: crate::provider::HttpProtocol::Messages,
                url: server.endpoint().unwrap().to_string(),
                key: false,
            },
        )
        .unwrap();
        let mut session = session_on(provider, dir.path());
        session.routing.assume(Some(model(32_000)));
        let mut published = 0;
        let result = session
            .turn("Audit.".to_owned().into(), |event: Event<'_>| {
                if matches!(event, Event::Responded(_)) {
                    published += 1;
                }
            })
            .await;
        if refusal {
            assert!(matches!(result, Err(Error::Refused)), "{result:?}");
        } else {
            result.unwrap();
        }
        assert_eq!(session.journal.compactions(), 0);
        assert_eq!(requests.lock().unwrap().len(), if refusal { 1 } else { 2 });
        assert_eq!(published, if refusal { 1 } else { 2 });
        let Message::Assistant(a) = session.journal.history().last().unwrap() else {
            panic!()
        };
        assert_eq!(a.refused, refusal);
        assert_eq!(a.usage.unwrap().output_tokens, 5);
        if refusal {
            let original = session.journal.model_context().messages().to_vec();
            assert!(
                session
                    .compact_with(&mut |_: Event<'_>| {}, true)
                    .await
                    .is_err()
            );
            assert_eq!(session.journal.model_context().messages(), original);
        } else {
            assert!(requests.lock().unwrap()[1].to_string().contains("Working."));
        }
    }
}
