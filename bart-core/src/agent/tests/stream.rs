use super::*;

#[tokio::test]
async fn a_response_cut_off_after_visible_text_is_retried_whole() {
    use crate::provider::mock::{Reply, serve};
    let dir = TempDir::new("agent-retry-streamed");
    let (provider, requests) = serve(
        dir.path(),
        vec![Reply::cut_off("half an ans"), Reply::text("whole answer")],
    )
    .await;
    let mut session = session_on(provider, dir.path());
    Arc::get_mut(&mut session.context).unwrap().diagnostics = Some(Arc::new(
        crate::diagnostics::Log::open(dir.path(), crate::diagnostics::Sink::default()).unwrap(),
    ));
    let mut discarded = Vec::new();
    session
        .turn("go".to_owned().into(), |event: Event<'_>| {
            if let Event::Retrying {
                discarded: partial, ..
            } = event
            {
                discarded.push(partial);
            }
        })
        .await
        .unwrap();
    assert_eq!(discarded, [true]);
    let requests = requests.lock().unwrap();
    assert_eq!(
        requests[0], requests[1],
        "the same request, without the partial text"
    );
    let history = format!("{:?}", session.journal().history());
    assert!(
        history.contains("whole answer") && !history.contains("half an ans"),
        "{history}"
    );
    let rows: Vec<serde_json::Value> =
        std::fs::read_to_string(dir.path().join("diagnostics.jsonl"))
            .unwrap()
            .lines()
            .map(|row| serde_json::from_str(row).unwrap())
            .collect();
    let starts: Vec<_> = rows.iter().filter(|row| row["event"] == "start").collect();
    let [first, second] = starts.as_slice() else {
        panic!("expected two attempts, got {starts:?}");
    };
    assert_eq!(first["data"]["attempt"], 1);
    assert_eq!(second["data"]["attempt"], 2);
    assert_ne!(first["request_id"], second["request_id"]);
    assert_eq!(second["data"]["retry_of"], first["request_id"]);
    assert!(
        rows.iter()
            .any(|row| row["event"] == "retry" && row["request_id"] == first["request_id"])
    );
}

#[tokio::test]
async fn steers_join_the_tool_followup_but_late_input_starts_a_new_turn() {
    use crate::provider::mock::{Reply, serve};
    let dir = TempDir::new("agent-steer");
    let replies = vec![
        Reply::python("a", &json!({ "code": "42" })),
        Reply::text("done"),
        Reply::text("also done"),
    ];
    let (provider, requests) = serve(dir.path(), replies).await;
    let mut session = session_on(provider, dir.path());
    let inbox = session.inbox();
    let mut steered = Vec::new();
    let mut late = false;
    session
        .turn(String::from("go").into(), |event: Event<'_>| match event {
            Event::ToolStarted { .. } => {
                inbox
                    .push(Input {
                        text: "mid-command".into(),
                        pasted_bytes: 0,
                        skills: Vec::new(),
                        media: vec![
                            InlineMedia::new(
                                crate::history::test_support::PNG.to_vec(),
                                None,
                                "steered image".into(),
                            )
                            .unwrap(),
                        ],
                    })
                    .unwrap();
            }
            Event::Delta(Delta::Text(text)) if text.contains("done") && !late => {
                late = true;
                inbox
                    .push(String::from("during the answer").into())
                    .unwrap();
            }
            Event::Steered(input) => steered.push(input.text.clone()),
            _ => {}
        })
        .await
        .unwrap();
    assert_eq!(steered, ["mid-command"]);
    assert_eq!(requests.lock().unwrap().len(), 2);
    let next = inbox.next().expect("late input is still queued");
    assert_eq!(next.input().text, "during the answer");
    session.run_turn(next, |_: Event<'_>| {}).await.unwrap();
    let requests = requests.lock().unwrap();
    assert_eq!(requests.len(), 3, "a late steer still gets a response");
    assert_eq!(user_messages(&requests[1]), ["go", "mid-command"]);
    assert!(
        requests[1]["messages"]
            .as_array()
            .unwrap()
            .iter()
            .any(|message| message["content"]
                .as_array()
                .is_some_and(|parts| parts.iter().any(|part| part["image_url"]["url"]
                    == format!(
                        "data:image/png;base64,{}",
                        crate::history::test_support::PNG_BASE64
                    ))))
    );
    assert_eq!(
        user_messages(&requests[2]),
        ["go", "mid-command", "during the answer"]
    );
}

#[tokio::test]
async fn user_images_follow_their_text_in_history_and_model_requests() {
    use crate::{
        history::InlineMedia,
        provider::mock::{Reply, serve},
    };
    let dir = TempDir::new("agent-image");
    let (provider, requests) = serve(dir.path(), vec![Reply::text("a cat")]).await;
    let mut session = session_on(provider, dir.path());
    let image = InlineMedia::new(
        crate::history::test_support::PNG.to_vec(),
        None,
        String::new(),
    )
    .unwrap();
    let input = Input {
        pasted_bytes: 0,
        skills: Vec::new(),
        text: "what is this?".into(),
        media: vec![image],
    };
    session.turn(input, |_: Event<'_>| {}).await.unwrap();
    {
        let requests = requests.lock().unwrap();
        let messages = requests[0]["messages"].as_array().unwrap();
        let last_two = &messages[messages.len() - 2..];
        assert_eq!(
            last_two[1]["content"][0],
            json!({ "type": "text", "text": r#"<media ref="bart.media[1]"/>"# })
        );
        assert_eq!(
            last_two[1]["content"][1]["image_url"]["url"],
            format!(
                "data:image/png;base64,{}",
                crate::history::test_support::PNG_BASE64
            )
        );
        assert_eq!(
            last_two[0],
            json!({ "role": "user", "content": "what is this?" })
        );
    }
    let Message::Media(image) = &session.journal().history()[1] else {
        panic!()
    };
    let path = image.path.clone();
    std::fs::remove_file(&path).unwrap();
    let error = session
        .respond(&mut |_: Event<'_>| {})
        .await
        .unwrap_err()
        .to_string();
    assert!(error.contains(path.to_str().unwrap()), "{error}");
}

#[tokio::test]
async fn a_model_switch_does_not_resend_old_attachments_even_when_both_models_accept_them() {
    use crate::provider::mock::{Reply, serve_catalog};

    let dir = TempDir::new("media-switch");
    let (provider, requests, _, _) = serve_catalog(
        dir.path(),
        vec![Reply::text("seen"), Reply::text("ok")],
        json!({"data": [
            {"id":"m", "context_window":100000, "input_modalities":["image","text"]},
            {"id":"other", "context_window":100000, "input_modalities":["image","text"]}
        ]}),
    )
    .await;
    let mut session = session_on(provider.clone(), dir.path());
    let path = dir.path().join("pixel");
    std::fs::write(&path, crate::history::test_support::PNG).unwrap();
    let input = Input::with_files("describe".into(), vec![path]).unwrap();
    session.turn(input, |_: Event<'_>| {}).await.unwrap();
    session
        .switch(
            Settings {
                provider,
                model: "other".into(),
                reasoning_effort: None,
            },
            |_: Event<'_>| {},
        )
        .await
        .unwrap();
    turn(&mut session, "continue").await;
    let sent = requests.lock().unwrap();
    let png = crate::history::test_support::PNG_BASE64;
    assert!(sent[0].to_string().contains(png));
    assert!(!sent[1].to_string().contains(png));
    assert!(sent[1].to_string().contains("bart.media[1]"));
}

#[tokio::test]
async fn main_requests_keep_affinity_and_prefixes_across_turns_resume_and_compaction() {
    use crate::provider::mock::serve_chatgpt_catalog;
    let dir = TempDir::new("main-cache-wire");
    let text = json!({"type":"message", "id":"msg", "role":"assistant", "status":"completed", "content":[{"type":"output_text", "text":"done"}]});
    let call = json!({"type":"function_call", "id":"fc", "call_id":"seed", "name":"python", "arguments":json!({"code":"print('x' * 80000)"}).to_string(), "status":"completed"});
    let reply = |item: &serde_json::Value| responses_reply("m", item);
    let (provider, requests, _, headers) = serve_chatgpt_catalog(
        dir.path(),
        vec![
            reply(&call),
            reply(&text),
            reply(&text),
            reply(&text),
            reply(&text),
            reply(&text),
        ],
        json!({"models":[{"slug":"m"}]}),
    )
    .await;
    let mut session = session_on(provider.clone(), dir.path());
    authenticate_codex(&session).await;
    let records = crate::record::Sessions::new(&dir.path().join("records"), dir.path());
    let (id, record) = records
        .create(&session.settings().meta(dir.path()), "")
        .unwrap();
    session.id = format!("bart-{id}").into();
    session.journal = Journal::new(Some(record));
    turn(&mut session, "first").await;
    turn(&mut session, "second").await;
    assert_eq!(session.finish().await, Default::default());
    drop(session);
    let resumed = records.resume(&id).unwrap();
    let mut session = session_on(provider, dir.path());
    session.id = format!("bart-{id}").into();
    session.journal = Journal::new(Some(resumed.record));
    session
        .resume(
            None,
            journal::Restored {
                conversation: resumed.conversation,
                name: resumed.name,
                prompt: resumed.prompt,
            },
        )
        .await;
    turn(&mut session, "third").await;
    session.routing.assume(Some(model(64_000)));
    session.compact(|_: Event<'_>| {}).await.unwrap();
    turn(&mut session, "fourth").await;
    assert_eq!(session.finish().await, Default::default());
    let requests = requests.lock().unwrap();
    let key = format!("bart-{id}");
    for (index, request) in requests.iter().enumerate() {
        assert_eq!(request["prompt_cache_key"], key);
        assert_eq!(request["instructions"], requests[0]["instructions"]);
        let summary_only = requests[4]["input"].as_array().unwrap().last().unwrap();
        assert_eq!(
            request["input"].as_array().unwrap().contains(summary_only),
            index == 4
        );
        assert_eq!(request["tools"], requests[0]["tools"]);
    }
    for pair in requests[..4].windows(2) {
        let earlier = pair[0]["input"].as_array().unwrap();
        assert!(pair[1]["input"].as_array().unwrap().starts_with(earlier));
    }
    assert_eq!(requests[4]["tool_choice"], "none");
    assert_eq!(requests[4]["reasoning"], requests[3]["reasoning"]);
    assert!(
        requests[4]["input"]
            .as_array()
            .unwrap()
            .starts_with(requests[3]["input"].as_array().unwrap())
    );
    assert!(!requests[5].to_string().contains(&"x".repeat(1000)));
    for head in headers
        .lock()
        .unwrap()
        .iter()
        .filter(|head| head.starts_with("post "))
    {
        assert!(
            head.lines()
                .any(|line| line == format!("session-id: {key}"))
        );
    }
}

#[tokio::test]
async fn cell_events_history_and_requests_share_the_bounded_output() {
    use crate::provider::mock::{Reply, serve};
    let dir = TempDir::new("tool-event-delivery");
    let code = json!({"code":"print('x' * 80000)"});
    let (provider, requests) = serve(
        dir.path(),
        vec![
            Reply::python("first", &code),
            Reply::python("again", &code),
            Reply::text("done"),
        ],
    )
    .await;
    let mut session = session_on(provider, dir.path());
    session.context = Arc::new(crate::tool::test_support::context(
        dir.path(),
        Confinement::Unrestricted,
        2_000,
    ));
    let mut displayed = Vec::new();
    session
        .turn("run twice".to_owned().into(), |event: Event<'_>| {
            if let Event::ToolFinished { call, result } = event {
                displayed.push((call.id.clone(), result.output.to_string()));
            }
        })
        .await
        .unwrap();
    let delivered: Vec<_> = session
        .journal()
        .history()
        .iter()
        .filter_map(|message| {
            if let Message::ToolResult(result) = message {
                Some((result.call_id.clone(), result.output.to_string()))
            } else {
                None
            }
        })
        .collect();
    assert_eq!(displayed, delivered);
    assert!(
        delivered[1].1.len() < 5000,
        "the fixture must exercise delivery shaping"
    );
    let sent = requests.lock().unwrap();
    assert!(
        sent[2]["messages"]
            .as_array()
            .unwrap()
            .iter()
            .any(|item| item["role"] == "tool"
                && item["tool_call_id"] == "again"
                && item["content"].as_str() == Some(delivered[1].1.as_str()))
    );
}

#[tokio::test]
async fn invalid_provider_data_fails_the_turn_without_a_retry() {
    use crate::provider::mock::{Reply, serve};
    let dir = TempDir::new("agent-invalid-data");
    let mut invalid = Reply::text("");
    invalid.chunks = vec![json!({"unexpected": true})];
    let (provider, requests) = serve(dir.path(), vec![invalid, Reply::text("retried")]).await;
    let mut session = session_on(provider, dir.path());
    let error = session
        .turn("hello".to_owned().into(), |_: Event<'_>| {})
        .await
        .unwrap_err();
    assert!(
        matches!(error, Error::Model(provider::Error::Invalid(_))),
        "{error}"
    );
    assert_eq!(requests.lock().unwrap().len(), 1);
}

#[tokio::test]
async fn an_unknown_window_refuses_the_turn_before_any_request_or_history() {
    use crate::provider::mock::{Reply, serve};
    let dir = TempDir::new("unknown-window");
    let (provider, requests) = serve(dir.path(), vec![Reply::text("unused")]).await;
    let mut session = session_on(provider, dir.path());
    let mut unknown = model(1);
    unknown.context_window = None;
    session.routing.assume(Some(unknown));
    let error = session
        .turn("hello".to_owned().into(), |_: Event<'_>| {})
        .await
        .unwrap_err();
    assert!(matches!(error, Error::UnknownWindow(_)), "{error}");
    assert!(requests.lock().unwrap().is_empty());
    assert_eq!(session.journal().history(), []);
    assert!(session.inbox().take().is_empty());
}

#[tokio::test]
async fn mixed_mcp_images_reach_the_next_provider_request() {
    use crate::provider::mock::{Reply, serve};
    let dir = TempDir::new("agent-mcp-media");
    std::fs::write(
        dir.path().join("pixel.png"),
        crate::history::test_support::PNG,
    )
    .unwrap();
    let code = "read('pixel.png')\nfor _ in range(8): mcp('fx/mixed', {})\nmcp('fx/broken', {})";
    let (provider, requests) = serve(
        dir.path(),
        vec![
            Reply::python("mixed", &json!({"code":code})),
            Reply::text("done"),
        ],
    )
    .await;
    let mut session = session_on(provider, dir.path());
    let config = crate::mcp::Config::parse(
        &json!({"mcpServers":{"fx":{
            "command":"python3", "args":["-c",include_str!("../../mcp/fixtures/server.py")]
        }}})
        .to_string(),
    )
    .unwrap();
    let registry = crate::mcp::Registry::start(
        &config,
        session.context.place(),
        &Client::new(),
        &Services::new(dir.path().join("auth.json")),
    );
    session
        .context
        .reconfine(Confinement::Unrestricted, || registry)
        .await
        .1
        .unwrap();
    turn(&mut session, "show the results").await;
    let requests = requests.lock().unwrap();
    let sent = &requests[1]["messages"];
    let media = sent
        .as_array()
        .unwrap()
        .iter()
        .flat_map(|message| message["content"].as_array().into_iter().flatten())
        .filter(|part| part["type"] == "image_url")
        .count();
    assert_eq!(media, 10, "all display and bare MCP media reach the model");
    let result = sent
        .as_array()
        .unwrap()
        .iter()
        .find(|message| message["role"] == "tool")
        .unwrap()["content"]
        .as_str()
        .unwrap();
    for kept in [
        "rows are capped",
        "report.csv",
        "audio/wav",
        "file:///raw",
        "render failed",
    ] {
        assert!(result.contains(kept), "{kept}: {result}");
    }
    assert!(
        !requests[0]["tools"]
            .to_string()
            .contains("Echoes its arguments"),
        "catalogs stay out of the prompt"
    );
}
