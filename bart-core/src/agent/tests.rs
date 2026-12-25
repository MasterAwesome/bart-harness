mod swarm;

use crate::history::JobOutcome;
use serde_json::json;

use super::*;
use crate::approval::Mode;
use crate::{
    history::{Assistant, InlineMedia, Part, ToolResult},
    tool::test_support::TempDir,
};

fn assistant(provider: &str, parts: Vec<crate::history::Part>) -> Message {
    Message::Assistant(Assistant {
        protocol: crate::provider::Protocol::Chat,
        provider: provider.into(),
        model: "m".into(),
        parts,
        usage: None,
        continues: false,
        refused: false,
        served_model: None,
    })
}

fn tool_result(id: &str, output: &str, jobs: Vec<u32>) -> Message {
    Message::from(ToolResult {
        generated: Vec::new(),
        activities: Default::default(),
        diffs: Vec::new(),
        notes: String::new(),
        call_id: id.into(),
        output: output.to_owned().into(),
        is_error: false,
        jobs,
        waited_jobs: Vec::new(),
        saved: None,
        cell: None,
    })
}

fn call(id: &str, name: &str, arguments: serde_json::Value) -> ToolCall {
    ToolCall {
        id: id.into(),
        name: name.into(),
        arguments: arguments.into(),
    }
}

fn session(dir: &std::path::Path) -> Session {
    session_on(Provider::named("chatgpt", dir).unwrap(), dir)
}

async fn turn(session: &mut Session, input: &str) {
    session
        .turn(input.to_owned().into(), |_: Event<'_>| {})
        .await
        .unwrap();
}

fn session_on(provider: Provider, dir: &std::path::Path) -> Session {
    session_in(provider, dir, dir)
}

fn session_in(provider: Provider, project: &std::path::Path, dir: &std::path::Path) -> Session {
    let context = crate::tool::test_support::context(project, Confinement::Unrestricted, 400_000);
    let settings = Settings {
        provider,
        model: "m".into(),
        reasoning_effort: None,
    };
    let store = Store::new(dir.join("auth.json"));
    let mut session = Session::new(
        Client::new(),
        store,
        settings,
        Current::default(),
        context,
        "k".into(),
        None,
    );
    session.routing.assume(Some(model(1_000_000)));
    session
}

async fn python(session: &Session, code: &str) -> crate::tool::Output {
    let mut live = session.context.live.start("python", code, None);
    let output = tool::run(
        &call("python", "python", json!({"code":code})),
        &session.context,
        &live,
        None,
    )
    .await;
    live.finish(output.status);
    output
}

#[tokio::test]
async fn accounting_tracks_catalog_budgets_before_the_next_turn() {
    let dir = TempDir::new("accounting-context-budget");
    let (provider, requests, _, _) = crate::provider::mock::serve_catalog(
        dir.path(),
        vec![crate::provider::mock::Reply::text("unused")],
        json!({"data": [
            {"id": "small", "context_window": 64_000},
            {"id": "compact", "context_window": 32_000},
            {"id": "large", "context_window": 200_000}
        ]}),
    )
    .await;
    let settings = |model: &str| Settings {
        provider: provider.clone(),
        model: model.into(),
        reasoning_effort: None,
    };
    let mut session = Session::new_ephemeral(
        Client::new(),
        Store::new(dir.path().join("auth.json")),
        settings("small"),
        Current::default(),
        crate::tool::test_support::context(dir.path(), Confinement::Unrestricted, 400_000),
        "fixture".into(),
    );
    assert_eq!(session.accounting().context_budget, None);

    let mut snapshots = Vec::new();
    let mut report = |event: Event<'_>| {
        if let Event::Accounting(accounting) = event {
            snapshots.push(
                accounting
                    .context_budget
                    .map(|budget| (budget.window(), budget.compaction_threshold())),
            );
        }
    };
    session.prewarm(&mut report).await;
    session
        .switch(settings("compact"), &mut report)
        .await
        .unwrap();
    session
        .switch(settings("large"), &mut report)
        .await
        .unwrap();
    session
        .switch(settings("unlisted"), &mut report)
        .await
        .unwrap();

    assert_eq!(
        snapshots,
        [
            Some((64_000, 48_000)),
            Some((32_000, 24_000)),
            Some((200_000, 170_000)),
            None
        ]
    );
    assert!(requests.lock().unwrap().is_empty());
}

#[tokio::test]
async fn catalog_retry_reports_accounting_before_compaction_noop() {
    use crate::{
        auth::Credential,
        provider::{Custom, HttpProtocol, mock},
    };

    let dir = TempDir::new("catalog-retry-accounting");
    let (local, requests, _, headers) = mock::serve_catalog(
        dir.path(),
        vec![mock::Reply::text("unused")],
        json!({"data": [{"id": "m", "context_window": 200_000}]}),
    )
    .await;
    let provider = Provider::custom(
        "fixture",
        &Custom {
            protocol: HttpProtocol::Chat,
            url: local.endpoint().unwrap().to_string(),
            key: true,
        },
    )
    .unwrap();
    let store = Store::new(dir.path().join("auth.json"));
    let mut session = Session::new_ephemeral(
        Client::new(),
        store.clone(),
        Settings {
            provider,
            model: "m".into(),
            reasoning_effort: None,
        },
        Current::default(),
        crate::tool::test_support::context(dir.path(), Confinement::Unrestricted, 400_000),
        "fixture".into(),
    );
    let mut prewarm = None;
    session
        .prewarm(|event: Event<'_>| {
            if let Event::Accounting(accounting) = event {
                prewarm = Some(accounting);
            }
        })
        .await;
    assert!(prewarm.unwrap().context_budget.is_none());

    store
        .update(async |credentials| {
            credentials.providers.insert(
                "fixture".into(),
                Credential::ApiKey {
                    key: crate::auth::api_key("fixture-key").unwrap(),
                },
            );
            Ok(())
        })
        .await
        .unwrap();
    tokio::time::pause();
    tokio::time::advance(Duration::from_secs(30)).await;
    tokio::time::resume();

    let mut observed = Vec::new();
    let mut report = |event: Event<'_>| match event {
        Event::Accounting(accounting) => observed.push(Some(accounting)),
        Event::CompactionNoop => observed.push(None),
        _ => {}
    };
    session.compact(&mut report).await.unwrap();
    session.compact(&mut report).await.unwrap();

    let accounting = session.accounting();
    assert_eq!(
        accounting.context_budget.map(ContextBudget::window),
        Some(200_000)
    );
    assert_eq!(observed, [Some(accounting), None, None]);
    assert_eq!(headers.lock().unwrap().len(), 1);
    assert!(requests.lock().unwrap().is_empty());
}

#[tokio::test]
async fn rejected_window_preference_reports_catalog_budget() {
    use crate::provider::mock::{Reply, serve_catalog};

    let dir = TempDir::new("rejected-window-accounting");
    let (provider, _, _, _) = serve_catalog(
        dir.path(),
        vec![Reply::text("unused")],
        json!({"data": [{"id": "m", "context_window": 64_000, "max_context_window": 100_000}]}),
    )
    .await;
    let change = Change::ContextWindow {
        provider: provider.name().to_owned(),
        model: "m".into(),
        tokens: Some(200_000.try_into().unwrap()),
    };
    let preferences = Current::default();
    let mut session = Session::new_ephemeral(
        Client::new(),
        Store::new(dir.path().join("auth.json")),
        Settings {
            provider,
            model: "m".into(),
            reasoning_effort: None,
        },
        preferences.clone(),
        crate::tool::test_support::context(dir.path(), Confinement::Unrestricted, 400_000),
        "fixture".into(),
    );
    assert_eq!(session.accounting().context_budget, None);

    let mut snapshots = Vec::new();
    let mut report = |event: Event<'_>| {
        if let Event::Accounting(accounting) = event {
            snapshots.push(accounting);
        }
    };
    for _ in 0..2 {
        let error = session.prefer(&change, &mut report).await.unwrap_err();
        assert_eq!(error, "context window exceeds the maximum of 100000 tokens");
    }
    assert_eq!(session.preferences(), preferences);
    let accounting = session.accounting();
    assert_eq!(
        accounting.context_budget.map(ContextBudget::window),
        Some(64_000)
    );
    assert_eq!(snapshots, [accounting]);
}

fn known_window(provider: &str) -> Current {
    let mut current = Current::default();
    crate::preferences::Change::ContextWindow {
        provider: provider.into(),
        model: "m".into(),
        tokens: Some(1_000_000.try_into().unwrap()),
    }
    .apply(&mut current.effective)
    .unwrap();
    current
}

fn model(window: u64) -> crate::provider::Model {
    crate::provider::Model {
        visibility: crate::provider::Visibility::Listed,
        id: "m".into(),
        name: None,
        efforts: None,
        default_effort: None,
        summaries: None,
        verbosity: crate::provider::Verbosity::Unknown,
        image_detail: None,
        media: crate::provider::Modalities::vision(),
        voices: Vec::new(),
        context_window: Some(window),
        service_tiers: Vec::new(),
        max_context_window: None,
        max_output_tokens: Some(32_000),
    }
}

#[tokio::test]
async fn reviewer_requests_are_isolated_from_session_bytes_and_compaction() {
    use crate::provider::mock::{Reply, serve_catalog};
    let dir = TempDir::new("approval-agent-isolation");
    let mut captured = Vec::new();
    for mode in [Mode::None, Mode::Auto] {
        let (provider, _, raw, _) = serve_catalog(
            dir.path(),
            vec![
                Reply::python("a", &json!({"code": "write('sentinel', 'ran')"})),
                Reply::text(&"Finished.".repeat(200)),
                Reply::text("Done."),
            ],
            json!({"data": []}),
        )
        .await;
        let mut session = session_on(provider, dir.path());
        session.interactive();
        let review_dir = dir.path().join("review");
        std::fs::create_dir_all(&review_dir).unwrap();
        let (_, requests, _, _) = serve_catalog(&review_dir, vec![Reply::text(r#"{"constraint_conflict":false,"risk_level":"low","user_authorization":"high","outcome":"allow","rationale":"routine"}"#)], json!({"data": [{"id":"codex-auto-review", "visibility":"hide"}]})).await;
        let reviewer = Provider::named("mock", &review_dir).unwrap();
        crate::provider::CustomUpdate::prepare(
            dir.path(),
            "reviewer",
            Some(crate::provider::Custom {
                protocol: crate::provider::HttpProtocol::Chat,
                url: reviewer.endpoint().unwrap().to_string(),
                key: false,
            }),
        )
        .await
        .unwrap()
        .save()
        .unwrap();
        if mode == Mode::Auto {
            session
                .live_settings()
                .prefer(&Change::Reviewer(crate::choice::Choice {
                    provider: "reviewer".into(),
                    model: "codex-auto-review".into(),
                    effort: Some("low".into()),
                }))
                .await
                .unwrap();
        }
        session
            .turn("Do the task.".to_owned().into(), |event: Event<'_>| {
                assert!(!matches!(event, Event::Approval(_)), "nothing asks");
            })
            .await
            .unwrap();
        assert!(dir.path().join("sentinel").exists());
        std::fs::remove_file(dir.path().join("sentinel")).unwrap();
        captured.push(raw.lock().unwrap().clone());
        let requests = requests.lock().unwrap().clone();
        assert_eq!(requests.len(), usize::from(mode == Mode::Auto));
        if mode == Mode::Auto {
            assert_eq!(requests[0]["model"], "codex-auto-review");
            assert!(requests[0]["tools"].as_array().is_none_or(Vec::is_empty));
            assert!(
                !serde_json::to_string(&session.journal().model_context().messages())
                    .unwrap()
                    .contains("routine")
            );
            session.compact(|_: Event<'_>| {}).await.unwrap();
            assert!(
                !serde_json::to_string(&session.journal().model_context().messages())
                    .unwrap()
                    .contains("routine")
            );
        }
    }
    assert_eq!(captured[0], captured[1], "session request bytes differ");
}

#[tokio::test]
async fn headless_auto_tells_the_model_about_denials_and_stops_on_failed_reviews() {
    use crate::provider::mock::{Reply, serve_catalog};
    let dir = TempDir::new("approval-agent-headless");
    for (text, stops) in [
        (
            r#"{"constraint_conflict":false,"risk_level":"high","user_authorization":"low","outcome":"deny","rationale":"broad effects"}"#,
            false,
        ),
        ("malformed", true),
    ] {
        let (provider, _) = crate::provider::mock::serve(
            dir.path(),
            vec![
                Reply::python(
                    "a",
                    &json!({"code":"write('sentinel', 'ran')", "restart":true}),
                ),
                Reply::text("Understood."),
            ],
        )
        .await;
        let mut session = session_on(provider, dir.path());
        let (_, reviewed, _, _) = serve_catalog(
            dir.path(),
            vec![Reply::text(text)],
            json!({"data":[{"id":"codex-auto-review"}]}),
        )
        .await;
        session
            .live_settings()
            .prefer(&Change::Reviewer(crate::choice::Choice {
                provider: "mock".into(),
                model: "codex-auto-review".into(),
                effort: Some("low".into()),
            }))
            .await
            .unwrap();
        let result = session
            .turn("go".to_owned().into(), |_: Event<'_>| {})
            .await;
        assert_eq!(matches!(result, Err(Error::NotApproved)), stops);
        assert!(stops || result.is_ok());
        assert!(!dir.path().join("sentinel").exists());
        assert_eq!(reviewed.lock().unwrap().len(), 1);
        assert!(session.journal().history().iter().any(|m| matches!(m,
                Message::ToolResult(r) if r.is_error && r.output.contains("reviewer"))));
    }
}

#[tokio::test]
async fn live_settings_publish_only_saved_changes() {
    let dir = TempDir::new("live-settings");
    let session = session(dir.path());
    let live = session.live_settings();
    live.prefer(&Change::Approval(Mode::Manual)).await.unwrap();
    assert!(live.prefer(&Change::Sandbox(true)).await.is_err());
    let (approval, diffs) = tokio::join!(
        live.prefer(&Change::Approval(Mode::None)),
        live.prefer(&Change::Diffs(false)),
    );
    approval.unwrap();
    diffs.unwrap();
    let current = session.preferences();
    assert_eq!(current.saved, Current::load(dir.path()).unwrap().saved);
    assert_eq!(current.effective.permissions.approval.mode(), Mode::None);
    assert!(!current.effective.diffs);
    std::fs::write(dir.path().join("settings.json"), b"{").unwrap();
    assert!(live.prefer(&Change::Approval(Mode::Manual)).await.is_err());
    assert_eq!(session.preferences(), current);
}

#[tokio::test]
async fn manual_approval_runs_approved_cells_and_a_denial_ends_the_turn() {
    use crate::provider::mock::Reply;
    let dir = TempDir::new("approval-agent-manual");
    let write = |id: &str| {
        json!({"index": usize::from(id == "c"), "id": id, "type": "function", "function": {
            "name": "python", "arguments": json!({"code": format!("write('{id}', 'ran')")}).to_string(),
        }})
    };
    let mut batch = Reply::python("b", &json!({}));
    batch.chunks[0] =
        json!({"choices": [{"index": 0, "delta": {"tool_calls": [write("b"), write("c")]}}]});
    let (provider, requests) = crate::provider::mock::serve(
        dir.path(),
        vec![
            Reply::python("a", &json!({"code": "write('a', 'ran')"})),
            batch,
        ],
    )
    .await;
    let mut session = session_on(provider, dir.path());
    session.interactive();
    let registry = session.context.mcp();
    let warning = session
        .prefer(&Change::Approval(Mode::Manual), |_: Event<'_>| {})
        .await
        .unwrap();
    assert!(warning.is_none(), "{warning:?}");
    assert!(Arc::ptr_eq(&registry, &session.context.mcp()));
    let mut answers = [true, false].into_iter();
    let result = session
        .turn("go".to_owned().into(), |event: Event<'_>| {
            if let Event::Approval(answer) = event {
                assert!(answer.prompt().contains("write('"));
                answer.send(answers.next().unwrap());
            }
        })
        .await;
    assert!(matches!(result, Err(Error::NotApproved)));
    assert_eq!(answers.next(), None, "the later cell is not asked about");
    assert!(dir.path().join("a").exists());
    assert!(!dir.path().join("b").exists());
    assert!(!dir.path().join("c").exists());
    assert_eq!(
        requests.lock().unwrap().len(),
        2,
        "the model is not asked again"
    );
}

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
    Arc::get_mut(&mut session.context).unwrap().diagnostics =
        Some(Arc::new(crate::diagnostics::Log::open(dir.path()).unwrap()));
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

fn user_messages(request: &serde_json::Value) -> Vec<String> {
    request["messages"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|message| message["role"] == "user")
        .filter_map(|message| message["content"].as_str().map(str::to_owned))
        .collect()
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
    let next = session.next_turn().expect("late input is still queued");
    assert_eq!(next.submission().text, "during the answer");
    next.run(|_: Event<'_>| {}).await.unwrap();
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
async fn a_rewind_drops_a_message_and_what_followed() {
    let dir = TempDir::new("agent-rewind");
    let mut session = session(dir.path());
    let image = Message::Media(crate::history::Media {
        digest: [0; 32],
        route: None,
        call_id: None,
        media_type: "image/png".into(),
        path: "/unused".into(),
        byte_len: 0,
        label: "[image 1]".into(),
        number: 1,
    });
    session.journal = Journal::of(vec![
        Message::User("first".to_owned().into()),
        Message::Notification(Notification {
            text: "n".to_owned().into(),
            kind: NotificationKind::Recovery,
        }),
        Message::User("see [image 1]".to_owned().into()),
        image,
        Message::Notification(Notification {
            text: "later".to_owned().into(),
            kind: NotificationKind::Recovery,
        }),
    ]);
    assert_eq!(
        session
            .journal()
            .user_messages()
            .iter()
            .map(|(at, _)| *at)
            .collect::<Vec<_>>(),
        [0, 2]
    );
    assert_eq!(
        session.rewind(2, |_: Event<'_>| {}).await,
        Ok("see [image 1]".into())
    );
    assert_eq!(
        session.journal().history().len(),
        2,
        "the image went with its message"
    );
    assert!(
        session.rewind(1, |_: Event<'_>| {}).await.is_err(),
        "only the user's messages"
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
async fn resuming_reports_jobs_that_died_with_the_previous_process() {
    let dir = TempDir::new("agent-resume");
    let provider = Provider::named("chatgpt", dir.path()).unwrap();
    let mut session = session_on(provider, dir.path());
    let result = |id: &str, jobs: &[u32]| tool_result(id, "[job started]", jobs.to_vec());
    let finished = Message::Notification(Notification {
        text: "[background job 4 finished: make]".to_owned().into(),
        kind: NotificationKind::JobFinished {
            id: 4,
            outcome: JobOutcome::Exit(0),
            command: "make".into(),
            capture: crate::history::SavedArtifact {
                path: "job.log".into(),
                completeness: crate::history::Completeness::Complete,
                chars: 0,
                bytes: 0,
            },
        },
    });
    let history = vec![
        Message::User("go".to_owned().into()),
        result("a", &[3]),
        Message::Notification(Notification {
            text: "[background job 3 matched READY]\nREADY".to_owned().into(),
            kind: NotificationKind::JobMatched { id: 3 },
        }),
        Message::Notification(Notification {
            text: "root exited; descendants retained".into(),
            kind: NotificationKind::JobCommandExited {
                id: 3,
                outcome: JobOutcome::Exit(0),
                command: "build".into(),
            },
        }),
        result("b", &[4]),
        finished,
        result("cancel", &[5]),
        Message::Notification(Notification {
            text: "[background job 5 finished: watcher]\n[cancelled; effects unknown]"
                .to_owned()
                .into(),
            kind: NotificationKind::JobFinished {
                id: 5,
                outcome: JobOutcome::Killed,
                command: "watcher".into(),
                capture: crate::history::SavedArtifact {
                    path: "job.log".into(),
                    completeness: crate::history::Completeness::Complete,
                    chars: 0,
                    bytes: 0,
                },
            },
        }),
        result("c", &[]),
        result("d", &[6]),
        Message::from(ToolResult {
            generated: Vec::new(),
            activities: Default::default(),
            diffs: Vec::new(),
            notes: String::new(),
            call_id: "e".into(),
            output: "[waited]".into(),
            is_error: false,
            jobs: Vec::new(),
            waited_jobs: vec![6],
            saved: None,
            cell: None,
        }),
    ];
    session
        .resume(
            None,
            journal::Restored {
                conversation: crate::conversation::Conversation::of(history.clone()),
                ..Default::default()
            },
        )
        .await;
    let notified: Vec<_> = session
        .journal()
        .resume_notifications()
        .map(|note| note.kind.clone())
        .collect();
    assert_eq!(
        notified,
        [
            NotificationKind::Recovery,
            NotificationKind::JobLost { id: 3 }
        ]
    );
    assert_eq!(
        &session.journal().history()[..history.len()],
        history.as_slice(),
        "the record is kept as it was"
    );
    assert_eq!(session.journal().history().len(), history.len() + 2);
    assert_eq!(session.journal().resume_notifications().count(), 2);
    let retained = session.journal().history().to_vec();
    session
        .resume(
            None,
            journal::Restored {
                conversation: crate::conversation::Conversation::of(retained),
                ..Default::default()
            },
        )
        .await;
    assert!(
        session
            .journal()
            .resume_notifications()
            .all(|note| note.terminal_job().is_none()),
        "a terminal job was reported again"
    );
    assert_eq!(session.journal().resume_notifications().count(), 1);
}

#[tokio::test]
async fn orphaned_calls_get_results_right_after_their_message() {
    let assistant = assistant(
        "fixture",
        ["a", "b"]
            .map(|id| Part {
                content: Content::ToolCall(call(id, "bash", json!({}))),
                replay: None,
            })
            .into(),
    );
    let result = |id: &str, output: &str| tool_result(id, output, Vec::new());
    let mut history = vec![
        Message::User("go".to_owned().into()),
        assistant.clone(),
        result("a", "done"),
        Message::User("next".to_owned().into()),
    ];
    let dir = TempDir::new("agent-orphan-resume");
    let mut session = session(dir.path());
    for reused in [false, true] {
        if reused {
            history.push(assistant.clone());
        }
        session
            .resume(
                None,
                journal::Restored {
                    conversation: crate::conversation::Conversation::of(history.clone()),
                    ..Default::default()
                },
            )
            .await;
        let mut results = Vec::new();
        for message in session.journal().history() {
            match message {
                Message::Assistant(_) => results.clear(),
                Message::ToolResult(result) => {
                    if result.call_id == "b" {
                        assert!(result.is_error);
                    }
                    results.push(result.call_id.as_str());
                }
                Message::User(text) if text.as_ref() == "next" => {
                    assert_eq!(results, ["a", "b"]);
                }
                _ => {}
            }
        }
        assert_eq!(results, ["a", "b"]);
        let repaired = session.journal().history().to_vec();
        session
            .resume(
                None,
                journal::Restored {
                    conversation: crate::conversation::Conversation::of(repaired.clone()),
                    ..Default::default()
                },
            )
            .await;
        let repaired_results = repaired
            .iter()
            .filter(|m| matches!(m, Message::ToolResult(_)))
            .count();
        assert_eq!(
            session
                .journal()
                .history()
                .iter()
                .filter(|m| matches!(m, Message::ToolResult(_)))
                .count(),
            repaired_results
        );
    }
}
#[tokio::test]
async fn recovery_preserves_completed_interrupted_and_unstarted_calls() {
    check_recovered_calls(true).await;
    check_recovered_calls(false).await;
}

async fn check_recovered_calls(graceful: bool) {
    use crate::provider::mock::{Reply, serve};
    let dir = TempDir::new("agent-batch-cancel");
    std::fs::write(
        dir.path().join("pixel.png"),
        crate::history::test_support::PNG,
    )
    .unwrap();
    let calls = [
        ("first", "write('done', 'yes')\nread('pixel.png')"),
        (
            "second",
            "import time; write('ready', 'yes'); time.sleep(30)",
        ),
        ("third", "write('unexpected', 'yes')"),
    ];
    let response = Reply::python_calls(calls.iter().map(|(id, code)| (*id, json!({"code": code}))));
    let (provider, requests) = serve(dir.path(), vec![response, Reply::text("recovered")]).await;
    let sessions = crate::record::Sessions::new(&dir.path().join("records"), dir.path());
    let mut session = session_on(provider.clone(), dir.path());
    let (id, record) = sessions
        .create(&session.settings().meta(dir.path()), "")
        .unwrap();
    session.journal = Journal::new(Some(record));
    {
        let turn = session.turn("do all three".to_owned().into(), |_: Event<'_>| {});
        tokio::select! {
            result = turn => panic!("turn ended before cancellation: {result:?}"),
            ready = tokio::time::timeout(Duration::from_secs(5), async {
                while !dir.path().join("ready").exists() {
                    tokio::time::sleep(Duration::from_millis(5)).await;
                }
            }) => ready.unwrap(),
        }
    }
    if graceful {
        assert_eq!(session.finish().await, Default::default());
    }
    drop(session);
    let resumed = sessions.resume(&id).unwrap();
    let mut session = session_on(provider, dir.path());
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
    turn(&mut session, "recover").await;
    assert_eq!(session.finish().await, Default::default());
    drop(session);
    let reopened = sessions.resume(&id).unwrap();
    let results: Vec<_> = reopened
        .conversation
        .history()
        .iter()
        .filter_map(|message| match message {
            Message::ToolResult(result) => Some((result.call_id.as_str(), result.is_error)),
            _ => None,
        })
        .collect();
    assert_eq!(
        results,
        [("first", false), ("second", true), ("third", true)]
    );
    assert_eq!(
        std::fs::read_to_string(dir.path().join("done")).unwrap(),
        "yes\n"
    );
    assert!(!dir.path().join("unexpected").exists());
    let sent = requests.lock().unwrap();
    let messages = sent[1]["messages"].as_array().unwrap();
    let replies: Vec<_> = messages
        .iter()
        .filter(|message| message["role"] == "tool")
        .collect();
    assert_eq!(replies.len(), 3);
    let attachment = messages
        .iter()
        .position(|m| {
            m.to_string()
                .contains(crate::history::test_support::PNG_BASE64)
        })
        .unwrap();
    assert!(attachment > messages.iter().rposition(|m| m["role"] == "tool").unwrap());
    assert_eq!(replies[0]["tool_call_id"], "first");
    assert_eq!(replies[1]["tool_call_id"], "second");
    assert!(replies[1]["content"].as_str().unwrap().contains("unknown"));
    assert_eq!(replies[2]["tool_call_id"], "third");
    assert!(
        replies[2]["content"]
            .as_str()
            .unwrap()
            .starts_with("<not-run>")
    );
}

#[tokio::test]
async fn ending_a_session_stops_jobs_python_and_mcp_even_with_a_shared_context() {
    use crate::provider::mock::{Reply, serve};
    use crate::tool::test_support::wait_until_dead;
    let dir = TempDir::new("agent-job-lifecycle");
    let (provider, _) = serve(dir.path(), vec![
            Reply::python("a", &json!({ "code": "import os\nprint(os.getpid())\nbg_run([\"bash\", \"-c\", 'echo $$ > child; printf READY; sleep 300'])" })),
            Reply::text("started"),
        ]).await;
    let mut session = session_on(provider, dir.path());
    let context = Arc::clone(&session.context);
    let config = crate::mcp::Config::parse(
        &json!({"mcpServers":{"fx":{
            "command":"python3", "args":["-c", include_str!("../mcp/fixtures/server.py")]
        }}})
        .to_string(),
    )
    .unwrap();
    let mcp = crate::mcp::Registry::start(
        &config,
        crate::tool::test_support::place(dir.path(), crate::tool::Confinement::Unrestricted),
        &Client::new(),
        &Store::new(dir.path().join("auth.json")),
    );
    context
        .reconfine(Confinement::Unrestricted, || Arc::clone(&mcp))
        .await
        .1
        .unwrap();
    let grandchild = mcp
        .call("fx", "spawn", serde_json::Map::new())
        .await
        .unwrap()
        .result
        .unwrap();
    turn(&mut session, "start").await;
    let python = session
        .journal()
        .history()
        .iter()
        .find_map(|message| match message {
            Message::ToolResult(result) => result.output.lines().next().map(str::to_owned),
            _ => None,
        })
        .unwrap();
    tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            let id = context.live.jobs()[0].id;
            if context.live.snapshot(id).unwrap().output.ends_with("READY") {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .unwrap();
    let child = std::fs::read_to_string(dir.path().join("child")).unwrap();
    assert_eq!(session.finish().await, Default::default());
    drop(session);
    wait_until_dead(python.trim()).await;
    wait_until_dead(child.trim()).await;
    assert!(!context.jobs.any());
    wait_until_dead(grandchild.as_str().unwrap()).await;
    assert!(
        context
            .mcp()
            .call("fx", "echo", serde_json::Map::new())
            .await
            .is_err()
    );
    context.stop();
    assert!(mcp.is_empty());
}

#[tokio::test]
async fn compaction_summarizes_once_and_resumes_its_window() {
    use crate::provider::mock::{Reply, serve};
    let dir = TempDir::new("compact-state");
    let (provider, requests) = serve(
        dir.path(),
        vec![
            Reply::python("seed", &json!({"code": "keep = 41\nprint('x' * 80000)"})),
            Reply::text("Working."),
            Reply::text("Next step."),
            Reply::text("Preserve the constraint; keep is 41 and continuation is pending."),
            Reply::python("continue", &json!({"code": "print(keep + 1)"})),
            Reply::text("42"),
            Reply::text("Retried."),
        ],
    )
    .await;
    let mut session = session_on(provider, dir.path());
    let sessions = crate::record::Sessions::new(&dir.path().join("sessions"), dir.path());
    let (id, record) = sessions
        .create(&session.settings().meta(dir.path()), "")
        .unwrap();
    session.journal = Journal::new(Some(record));
    for request in ["Count; preserve my constraint.", "Next."] {
        turn(&mut session, request).await;
    }
    session.routing.assume(Some(model(64_000)));
    let before = session.journal().history().to_vec();
    let sent = requests.lock().unwrap().len();
    let before_accounting = session.accounting();
    let mut observed = None;
    let mut report = String::new();
    let mut summary_bytes = 0;
    session
        .compact(|event: Event<'_>| match event {
            Event::Compacted { report: text, .. } => report = text.to_owned(),
            Event::CompactingBytes(bytes) => summary_bytes += bytes,
            Event::Accounting(accounting) => observed = Some(accounting),
            _ => {}
        })
        .await
        .unwrap();
    assert!(report.contains("Compacted context:"), "{report}");
    assert!(
        summary_bytes > 0,
        "summary output should report streaming progress"
    );
    assert_eq!(observed, Some(session.accounting()));
    assert!(session.accounting().context_tokens < before_accounting.context_tokens);
    assert_eq!(session.accounting().usage, before_accounting.usage);
    session.compact(|_: Event<'_>| {}).await.unwrap();
    assert_eq!(
        requests.lock().unwrap().len(),
        sent + 1,
        "one summary request; compacting the small checkpoint is a noop"
    );
    assert_eq!(
        session.journal().history()[..before.len()],
        before,
        "original transcript entries are unchanged"
    );
    turn(&mut session, "Continue.").await;
    assert!(session.journal().history().iter().any(|message| matches!(message, Message::ToolResult(result) if result.call_id == "continue" && result.output.as_ref() == "42")), "Python state survives");
    let next = requests.lock().unwrap()[sent + 1].to_string();
    assert!(
        !next.contains(&"x".repeat(1000)),
        "the next request uses the summarized window"
    );
    assert!(
        next.contains("\"<conversation-checkpoint "),
        "the replacement is explained"
    );
    assert_eq!(
        session
            .rewind(before.len(), |_: Event<'_>| {})
            .await
            .unwrap(),
        "Continue."
    );
    assert!(
        session.accounting().context_tokens
            < compact::threshold(64_000, crate::preferences::CompactionThreshold::DEFAULT)
    );
    turn(&mut session, "Try instead.").await;
    {
        let requests = requests.lock().unwrap();
        assert_eq!(
            requests.len(),
            sent + 4,
            "rewind must not cause another summary request"
        );
        let retried = requests.last().unwrap().to_string();
        assert!(retried.contains("\"<conversation-checkpoint "));
        assert!(!retried.contains(&"x".repeat(1000)));
        assert!(
            !retried.contains("print(keep + 1)"),
            "removed tool call must not be replayed"
        );
    }
    let history = session.journal().history().to_vec();
    let window = session.journal().model_context().messages().to_vec();
    let accounting = session.accounting();
    let instructions = session.instructions.as_str().to_owned();
    assert_eq!(session.finish().await, Default::default());
    drop(session);
    let resumed = sessions.resume(&id).unwrap();
    assert_eq!(resumed.conversation.history(), history);
    assert_eq!(resumed.conversation.context().messages(), window);
    assert_eq!(resumed.conversation.usage(), accounting.usage);
    assert_eq!(
        compact::tokens(resumed.conversation.context(), &instructions),
        accounting.context_tokens
    );
}

#[tokio::test]
async fn lowering_window_compacts_history_but_never_shortens_new_user_input() {
    use crate::{
        preferences::ContextWindow,
        provider::mock::{Reply, serve_catalog},
    };
    let large = "x".repeat(400_000);
    let outputs = || {
        (1..=8)
            .map(|n| {
                Reply::python(
                    &format!("big{n}"),
                    &json!({"code": format!("print('{n}' * 30000)")}),
                )
            })
            .chain([Reply::text("done")])
            .collect::<Vec<_>>()
    };
    for (seed, replies, current) in [
        ("seed", outputs(), "continue"),
        (large.as_str(), vec![Reply::text("done")], "continue"),
        ("seed", outputs(), large.as_str()),
    ] {
        let dir = TempDir::new("lower-window");
        let seeded = replies.len();
        let (provider, requests, _, _) = serve_catalog(
            dir.path(),
            replies
                .into_iter()
                .chain((0..30).map(|_| Reply::text("Continue under the latest requirements.")))
                .collect(),
            json!({"data": [{"id":"m", "context_window":272_000, "max_context_window":272_000}]}),
        )
        .await;
        let mut session = session_on(provider, dir.path());
        turn(&mut session, seed).await;
        assert!(
            compact::tokens(
                session.journal().model_context(),
                session.instructions.as_str(),
            ) > 32_000,
            "the lowered window's threshold is exceeded"
        );
        session
            .prefer(
                &Change::ContextWindow {
                    provider: session.settings().provider.name().to_owned(),
                    model: "m".into(),
                    tokens: Some(ContextWindow::try_from(64_000).unwrap()),
                },
                |_: Event<'_>| {},
            )
            .await
            .unwrap();
        assert_eq!(requests.lock().unwrap().len(), seeded);
        let mut compacted = false;
        let result = session
            .turn(current.to_owned().into(), |event: Event<'_>| {
                if matches!(event, Event::Compacted { .. }) {
                    compacted = true;
                }
            })
            .await;
        if current == large {
            assert!(matches!(result, Err(Error::Context(_))), "{result:?}");
            assert!(!compacted);
            assert_eq!(requests.lock().unwrap().len(), seeded);
            assert!(
                session
                    .journal
                    .model_context()
                    .messages()
                    .iter()
                    .any(|m| matches!(m,Message::User(text) if text.as_ref()==large))
            );
            continue;
        }
        result.unwrap();
        assert!(compacted);
        let requests = requests.lock().unwrap();
        assert!(requests.len() >= seeded + 2, "summary plus continuation");
        for request in &requests[seeded..requests.len() - 1] {
            assert_eq!(
                request["tool_choice"], "none",
                "summary cannot execute tools"
            );
            assert_eq!(request["tools"], requests[seeded - 1]["tools"]);
        }
        let continued = requests.last().unwrap();
        assert!(continued.get("tools").is_some());
        assert!(
            continued
                .to_string()
                .contains("\"<conversation-checkpoint ")
        );
        assert!(!continued.to_string().contains(&"1".repeat(5000)));
        assert!(!continued.to_string().contains(&"x".repeat(5000)));
    }
}

#[tokio::test]
async fn mid_turn_summary_preserves_the_task_and_live_python_state() {
    use crate::provider::mock::{Reply, serve};
    let dir = TempDir::new("auto-compact");
    let (provider, requests) = serve(
        dir.path(),
        vec![
            Reply::python("old", &json!({"code": "print('x' * 30000)"})),
            Reply::text("Seeded."),
            Reply::python("step", &json!({"code": "saved = 7\nprint('y' * 40000)"})),
            Reply::text("Finish this task. saved=7; step completed."),
            Reply::text("Done."),
        ],
    )
    .await;
    let mut session = session_on(provider, dir.path());
    turn(
        &mut session,
        &format!("Seed. {}", "background ".repeat(11800)),
    )
    .await;
    session.routing.assume(Some(model(96_000)));
    session
        .prefer(
            &Change::CompactionThreshold(crate::preferences::CompactionThreshold::new(50).unwrap()),
            |_: Event<'_>| {},
        )
        .await
        .unwrap();
    let mut compacted = 0;
    let inbox = session.inbox();
    session
        .turn("Finish this task.".to_owned().into(), |event: Event<'_>| {
            if matches!(event, Event::Compacting) {
                inbox
                    .push("Report only; do not edit.".to_owned().into())
                    .unwrap();
            }
            if matches!(event, Event::Compacted { .. }) {
                compacted += 1;
            }
        })
        .await
        .unwrap();
    assert_eq!(compacted, 1, "compaction fires once, mid-turn");
    {
        let requests = requests.lock().unwrap();
        assert_eq!(
            requests.len(),
            5,
            "one native-prefix summary and one continuation"
        );
        assert_eq!(requests[3]["tool_choice"], "none");
        assert_eq!(requests[3]["tools"], requests[2]["tools"]);
        let summary = requests[3]["messages"].as_array().unwrap();
        assert!(summary.starts_with(requests[2]["messages"].as_array().unwrap()));
        assert!(summary.iter().any(|m| {
            m["tool_call_id"] == "step"
                && m["content"]
                    .as_str()
                    .is_some_and(|t| t.contains(&"y".repeat(10_000)))
        }));
        let messages = requests[4]["messages"].as_array().unwrap();
        assert!(
            messages
                .iter()
                .all(|m| m["role"] != "tool" && m["role"] != "assistant")
        );
        let body = messages[1]["content"].as_str().unwrap();
        assert!(body.contains("Finish this task."));
        assert!(body.contains(&"y".repeat(1000)));
        assert!(!body.contains(&"y".repeat(1300)));
        assert!(body.contains("saved:int"));
        assert_eq!(
            messages.last().unwrap()["content"],
            "Report only; do not edit."
        );
        assert!(
            !requests[3]
                .to_string()
                .contains("Report only; do not edit.")
        );
    }
    assert!(matches!(
        session.journal().history().last(),
        Some(Message::Assistant(_))
    ));
    let check = call("check", "python", json!({"code":"saved"}));
    let live = session.context.live.start("python", "saved", None);
    let output = crate::tool::run(&check, &session.context, &live, None).await;
    assert!(output.text.trim().ends_with('7'));
}

fn responses_reply(model: &str, item: &serde_json::Value) -> crate::provider::mock::Reply {
    crate::provider::mock::Reply {
        status: 200,
        authorization: None,
        delay: Duration::ZERO,
        ends: true,
        chunks: vec![
            json!({"type":"response.output_item.done", "sequence_number":1, "output_index":0, "item":item}),
            crate::provider::mock::completed(model, std::slice::from_ref(item)),
        ],
    }
}

#[tokio::test]
async fn an_explicit_tier_follows_the_selected_model_and_never_falls_back_silently() {
    use crate::provider::{Custom, HttpProtocol, mock::serve_catalog};

    let dir = TempDir::new("routing-service-tier");
    let text = json!({"type":"message", "id":"msg", "role":"assistant", "status":"completed", "content":[{"type":"output_text", "text":"done"}]});
    let (mock, requests, _, _) = serve_catalog(
        dir.path(),
        vec![responses_reply("a", &text), responses_reply("b", &text)],
        json!({"data": [
            {"id":"a","context_window":64000,"service_tiers":["flex"]},
            {"id":"b","context_window":64000,"service_tiers":["flex"]}
        ]}),
    )
    .await;
    let provider = Provider::custom(
        "mock",
        &Custom {
            protocol: HttpProtocol::Responses,
            url: mock.endpoint().unwrap().to_string(),
            key: false,
        },
    )
    .unwrap();
    let mut session = session_on(provider.clone(), dir.path());
    let mut settings = Settings {
        provider,
        model: "a".into(),
        reasoning_effort: None,
    };
    session
        .switch(settings.clone(), |_: Event<'_>| {})
        .await
        .unwrap();
    session
        .prefer(&Change::ServiceTier(Some("flex".into())), |_: Event<'_>| {})
        .await
        .unwrap();
    assert!(
        session
            .prefer(
                &Change::ServiceTier(Some("unknown".into())),
                |_: Event<'_>| {}
            )
            .await
            .is_err()
    );
    assert!(!dir.path().join("settings.json").exists());
    session
        .live_settings()
        .prefer(&Change::Diffs(false))
        .await
        .unwrap();
    let saved = Current::load(dir.path()).unwrap().saved;
    assert!(!saved.diffs);
    assert_eq!(saved.service_tier, None);
    settings.reasoning_effort = Some("high".into());
    session
        .switch(settings.clone(), |_: Event<'_>| {})
        .await
        .unwrap();
    turn(&mut session, "first").await;
    settings.model = "b".into();
    session.switch(settings, |_: Event<'_>| {}).await.unwrap();
    turn(&mut session, "second").await;
    let sent = requests.lock().unwrap();
    assert_eq!(sent.len(), 2);
    assert_eq!(sent[0]["service_tier"], "flex");
    assert!(sent[1].get("service_tier").is_none());
}

async fn authenticate_codex(session: &Session) {
    let credential = serde_json::from_value(json!({"type":"chatgpt", "access":"local-test-access", "refresh":"local-test-refresh", "expires_at":i64::MAX, "account_id":"local-test-account", "residency":null, "installation_id":"5b0f3c1e-7a2d-4e8b-9c61-2f4d8a7e9b13"})).unwrap();
    session
        .routing
        .store
        .update(async |credentials| {
            credentials.providers.insert("chatgpt".into(), credential);
            Ok(())
        })
        .await
        .unwrap();
}

#[tokio::test]
async fn hosted_images_follow_the_active_model_and_delegate_to_the_first_listed_controller() {
    use crate::history::test_support::{PNG, PNG_BASE64};
    use crate::provider::{
        Generation, GenerationRequest, Generator, GeneratorRoute, mock::serve_chatgpt_catalog,
    };

    let dir = TempDir::new("hosted-images");
    let image =
        json!({"type":"image_generation_call","id":"ig","status":"completed","result":PNG_BASE64});
    let (provider, requests, _, _) = serve_chatgpt_catalog(
        dir.path(),
        ["m", "other", "default"]
            .map(|model| responses_reply(model, &image))
            .into(),
        json!({"models":[
            {"slug":"other","priority":5,"context_window":64000},
            {"slug":"hidden","priority":1,"visibility":"hide"},
            {"slug":"renderer","priority":2,"output_modalities":["image"]},
            {"slug":"default","priority":3,"output_modalities":["text"]},
            {"slug":"m","priority":4,"context_window":64000}
        ]}),
    )
    .await;
    let mut session = session_on(provider.clone(), dir.path());
    authenticate_codex(&session).await;
    let target: Generator = serde_json::from_value(json!({"provider":"chatgpt"})).unwrap();
    session
        .prefer(
            &Change::Generator(Generation::Image, Some(target.clone())),
            |_: Event<'_>| {},
        )
        .await
        .unwrap();
    turn(&mut session, "first").await;
    session
        .switch(
            Settings {
                provider: provider.clone(),
                model: "other".into(),
                reasoning_effort: None,
            },
            |_: Event<'_>| {},
        )
        .await
        .unwrap();
    turn(&mut session, "second").await;

    let delegated = GeneratorRoute {
        provider,
        target,
        client: session.routing.client.clone(),
        store: session.routing.store.clone(),
        text_output: None,
    };
    let output = delegated
        .generate(
            GenerationRequest {
                kind: Generation::Image,
                prompt: "third".into(),
                references: Vec::new(),
            },
            |_| {},
        )
        .await
        .unwrap();
    assert_eq!(output.files[0].bytes(), PNG);
    let sent = requests.lock().unwrap();
    assert_eq!(sent.len(), 3);
    for (body, model) in sent.iter().zip(["m", "other", "default"]) {
        assert_eq!(body["model"], model);
        assert!(
            body["tools"]
                .as_array()
                .unwrap()
                .iter()
                .any(|tool| tool["type"] == "image_generation")
        );
        assert!(!body["tools"].to_string().contains("image_gen("));
    }
    assert_eq!(sent[2]["tool_choice"]["type"], "image_generation");
}

#[tokio::test]
async fn persistent_selection_respects_the_codex_catalog_without_changing_barts_prompt() {
    use crate::provider::mock::serve_chatgpt_catalog;
    let dir = TempDir::new("codex-persistent");
    let text = json!({"type":"message", "id":"msg", "role":"assistant", "status":"completed", "content":[{"type":"output_text", "text":"done"}]});
    let (provider, requests, _, _) = serve_chatgpt_catalog(
        dir.path(),
        ["available", "available", "unknown"]
            .map(|model| responses_reply(model, &text))
            .into(),
        json!({"models":[
            {"slug":"available", "context_window":64000,
             "supported_reasoning_levels":[{"effort":"persistent"},{"effort":"high"}],
             "model_messages":{
                 "persistent_instructions":"Replace the system prompt.",
                 "persistent_turn_budget":{"instructions":"Check the time","deadline_template":"Until {{ deadline }}","budget_seconds":100}
             }},
            {"slug":"fixed","supported_reasoning_levels":[{"effort":"high"}]},
            {"slug":"empty","supported_reasoning_levels":[]},
            {"slug":"unknown","context_window":64000}
        ]}),
    )
    .await;
    let mut session = session_on(provider.clone(), dir.path());
    authenticate_codex(&session).await;
    let settings = |model: &str, effort: &str| Settings {
        provider: provider.clone(),
        model: model.into(),
        reasoning_effort: Some(effort.into()),
    };
    let selected = settings("available", "persistent");
    session
        .switch(selected.clone(), |_: Event<'_>| {})
        .await
        .unwrap();
    for model in ["fixed", "empty"] {
        let error = session
            .switch(settings(model, "persistent"), |_: Event<'_>| {})
            .await
            .unwrap_err();
        assert!(error.contains("does not support persistent"));
        assert_eq!(session.settings(), &selected);
    }
    let original = session.instructions.as_str().to_owned();
    turn(&mut session, "first").await;
    session
        .switch(settings("available", "high"), |_: Event<'_>| {})
        .await
        .unwrap();
    turn(&mut session, "second").await;
    session
        .switch(settings("unknown", "persistent"), |_: Event<'_>| {})
        .await
        .unwrap();
    turn(&mut session, "third").await;
    let sent = requests.lock().unwrap();
    assert_eq!(sent.len(), 3);
    assert_eq!(sent[0]["reasoning"]["effort"], "disabled");
    assert_eq!(sent[1]["reasoning"]["effort"], "high");
    assert_eq!(sent[2]["reasoning"]["effort"], "disabled");
    for request in sent.iter() {
        assert_eq!(request["instructions"], original);
        assert!(request["reasoning"].get("experimental").is_none());
        assert_eq!(request["store"], false);
        assert!(
            request["tools"]
                .as_array()
                .unwrap()
                .iter()
                .all(|tool| tool["type"] != "clock")
        );
    }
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
    session.cache_key = format!("bart-{id}");
    session.journal = Journal::new(Some(record));
    turn(&mut session, "first").await;
    turn(&mut session, "second").await;
    assert_eq!(session.finish().await, Default::default());
    drop(session);
    let resumed = records.resume(&id).unwrap();
    let mut session = session_on(provider, dir.path());
    session.cache_key = format!("bart-{id}");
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
async fn a_failed_record_stops_recording_once_and_the_session_carries_on() {
    use crate::provider::mock::{Reply, serve};
    let dir = TempDir::new("agent-record-fault");
    let (provider, _) = serve(
        dir.path(),
        vec![Reply::text("first"), Reply::text("second")],
    )
    .await;
    let mut session = session_on(provider, dir.path());
    let path = dir.path().join("record");
    std::fs::write(&path, "").unwrap();
    session.journal = Journal::new(Some(Recorder::read_only(&path)));
    let mut stopped = 0;
    for input in ["one", "two"] {
        session
            .turn(input.to_owned().into(), |event: Event<'_>| {
                stopped += usize::from(matches!(event, Event::RecordingStopped(_)));
            })
            .await
            .unwrap();
    }
    assert_eq!(stopped, 1, "the user hears once that recording stopped");
    assert!(session.journal().recording_warning().is_some());
    assert_eq!(session.journal().history().len(), 4);
    session.rename("named", |_: Event<'_>| {}).await.unwrap();
    assert_eq!(session.journal().name(), Some("named"));
    session.rewind(2, |_: Event<'_>| {}).await.unwrap();
    assert_eq!(session.journal().history().len(), 2);
    assert!(session.journal().recording_warning().is_some());
    assert_eq!(
        std::fs::read(&path).unwrap(),
        b"",
        "nothing more is written"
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
async fn invalid_configuration_leaves_only_the_original_session() {
    let dir = TempDir::new("open-failure");
    let opener = Opener {
        executable: crate::tool::test_support::executable(),
        sessions: crate::record::Sessions::new(&dir.path().join("records"), dir.path()),
        cwd: dir.path().into(),
        client: Client::new(),
        store: Store::new(dir.path().join("auth.json")),
    };
    let settings = Settings {
        provider: Provider::named("chatgpt", dir.path()).unwrap(),
        model: "m".into(),
        reasoning_effort: None,
    };
    let (mut prior, id) = opener
        .clone()
        .open(settings.clone(), Current::default(), SessionSource::New)
        .await
        .unwrap();
    assert_eq!(prior.finish().await, Default::default());
    drop(prior);
    std::fs::write(crate::mcp::path(dir.path()), "invalid config").unwrap();
    for source in [
        SessionSource::New,
        SessionSource::Fork(id.clone()),
        SessionSource::Resume(Box::new(opener.sessions.resume(&id).unwrap())),
    ] {
        let error = opener
            .clone()
            .open(settings.clone(), Current::default(), source)
            .await
            .err()
            .expect("invalid config");
        assert!(error.contains("invalid JSON"), "{error}");
        assert_eq!(opener.sessions.list_all().unwrap().len(), 1);
        assert_eq!(opener.sessions.latest().unwrap().as_ref(), Some(&id));
    }
    assert!(opener.sessions.resume(&id).is_ok());
}

#[tokio::test]
async fn a_resumed_session_keeps_the_prompt_it_was_created_with() {
    use crate::provider::mock::{Reply, serve};
    let dir = TempDir::new("pinned-project");
    let agents = dir.path().join("AGENTS.md");
    std::fs::write(&agents, "Indent with tabs.").unwrap();
    let (provider, requests) = serve(
        dir.path(),
        vec![Reply::text("one"), Reply::text("two"), Reply::text("three")],
    )
    .await;
    let settings = || Settings {
        provider: provider.clone(),
        model: "m".into(),
        reasoning_effort: None,
    };
    let opener = Opener {
        executable: crate::tool::test_support::executable(),
        sessions: crate::record::Sessions::new(&dir.path().join("records"), dir.path()),
        cwd: dir.path().into(),
        client: Client::new(),
        store: Store::new(dir.path().join("auth.json")),
    };
    let (mut session, id) = opener
        .clone()
        .open(
            settings(),
            known_window(provider.name()),
            SessionSource::New,
        )
        .await
        .unwrap();
    let session_path = opener.sessions.dir(&id).join("session.jsonl");
    let prompt_entries = || -> Vec<serde_json::Value> {
        std::fs::read_to_string(&session_path)
            .unwrap()
            .lines()
            .filter_map(|line| serde_json::from_str::<serde_json::Value>(line).ok())
            .filter(|entry| entry["event"] == "prompt")
            .collect()
    };
    turn(&mut session, "first").await;
    session.journal.settle_recording().await;
    assert_eq!(prompt_entries().len(), 1);
    turn(&mut session, "second").await;
    assert_eq!(session.finish().await, Default::default());
    drop(session);
    assert_eq!(prompt_entries().len(), 1);
    std::fs::write(&agents, "Indent with spaces.").unwrap();
    let resumed = opener.sessions.resume(&id).unwrap();
    let (mut session, _) = opener
        .open(
            settings(),
            known_window(provider.name()),
            SessionSource::Resume(Box::new(resumed)),
        )
        .await
        .unwrap();
    turn(&mut session, "third").await;
    assert_eq!(session.finish().await, Default::default());
    let recorded = prompt_entries();
    assert_eq!(recorded.len(), 1);
    let requests = requests.lock().unwrap();
    let system = |request: &serde_json::Value| request["messages"][0]["content"].clone();
    assert!(
        system(&requests[0])
            .as_str()
            .unwrap()
            .contains("Indent with tabs.")
    );
    assert_eq!(recorded[0]["data"]["instructions"], system(&requests[0]));
    assert_eq!(recorded[0]["data"]["tools"][0]["name"], "python");
    assert_eq!(system(&requests[1]), system(&requests[0]));
    assert_eq!(system(&requests[2]), system(&requests[0]));
    assert_eq!(requests[1]["tools"], requests[0]["tools"]);
    assert_eq!(requests[2]["tools"], requests[0]["tools"]);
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
async fn cancelled_admission_preserves_pending_input_in_inbox() {
    use std::sync::Arc;
    use tokio::sync::Notify;

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}/v1", listener.local_addr().unwrap());
    let catalog_hit = Arc::new(Notify::new());
    let release = Arc::new(Notify::new());
    let server = tokio::spawn({
        let catalog_hit = Arc::clone(&catalog_hit);
        let release = Arc::clone(&release);
        async move {
            let (_socket, _) = listener.accept().await.unwrap();
            catalog_hit.notify_one();
            release.notified().await;
        }
    });

    let dir = TempDir::new("cancelled-admission");
    let provider = crate::provider::Provider::custom(
        "local",
        &crate::provider::Custom {
            protocol: crate::provider::HttpProtocol::Chat,
            url,
            key: false,
        },
    )
    .unwrap();
    let mut session = Session::new(
        reqwest::Client::new(),
        crate::auth::Store::new(dir.path().join("auth")),
        Settings {
            provider,
            model: "fixture".into(),
            reasoning_effort: None,
        },
        crate::preferences::Current::default(),
        crate::tool::test_support::context(
            dir.path(),
            crate::tool::Confinement::Unrestricted,
            1000,
        ),
        "fixture".into(),
        None,
    );

    tokio::select! {
        result = session.turn("keep me".to_owned().into(), |_: Event<'_>| {}) => {
            panic!("admission should have waited on catalog lookup: {result:?}");
        }
        () = catalog_hit.notified() => {}
    }
    assert_eq!(
        session.inbox().take(),
        vec![Input::from("keep me".to_owned())],
        "cancelling during admission must return the pending input to the inbox"
    );
    release.notify_one();
    server.await.unwrap();
}

#[tokio::test]
async fn an_overflow_compacts_and_retries_once_then_stops() {
    use crate::provider::mock::{Reply, serve};
    let overflow = |status| Reply {
        status,
        authorization: None,
        delay: Duration::ZERO,
        chunks: vec![json!({"error": {"code": "context_length_exceeded", "message": "too long"}})],
        ends: true,
    };
    for (status, fits) in [(400, true), (413, true), (400, false)] {
        let dir = TempDir::new("overflow-recovery");
        let (provider, requests) = serve(
            dir.path(),
            vec![
                Reply::python(
                    "seed",
                    &json!({"code": "print('\\n'.join(f'line {i} ' + 'abcdefghij' * 4 for i in range(1200)))"}),
                ),
                Reply::text("Seen."),
                overflow(status),
                Reply::text("Look completed; Again is pending."),
                if fits { Reply::text("Fits now.") } else { overflow(status) },
            ],
        )
        .await;
        let mut session = session_on(provider, dir.path());
        turn(&mut session, "Look.").await;
        let current = compact::tokens(
            session.journal().model_context(),
            session.instructions.as_str(),
        );
        session
            .routing
            .assume(Some(model((current * 4 / 3 + 400).max(64_000))));
        let sent = requests.lock().unwrap().len();
        let result = session
            .turn("Again.".to_owned().into(), |_: Event<'_>| {})
            .await;
        let requests = requests.lock().unwrap();
        assert_eq!(
            requests.len(),
            sent + 3,
            "one isolated summary and one retry, never more"
        );
        assert_eq!(requests[sent + 1]["tool_choice"], "none");
        assert_eq!(requests[sent + 1]["tools"], requests[sent]["tools"]);
        let retried = requests[sent + 2].to_string();
        assert!(
            retried.contains("\"<conversation-checkpoint "),
            "the retry uses a checkpoint"
        );
        assert!(!retried.contains("line 200 abcdefghij"));
        if fits {
            result.unwrap();
        } else {
            assert!(matches!(result, Err(Error::Overflow { .. })), "{result:?}");
        }
    }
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
            "command":"python3", "args":["-c",include_str!("../mcp/fixtures/server.py")]
        }}})
        .to_string(),
    )
    .unwrap();
    let registry = crate::mcp::Registry::start(
        &config,
        session.context.place(),
        &Client::new(),
        &Store::new(dir.path().join("auth.json")),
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

#[cfg(target_os = "linux")]
#[tokio::test]
#[ignore = "needs a systemd user session and bubblewrap"]
async fn entering_the_jail_keeps_the_configured_mcp_servers() {
    let dir = TempDir::new("jail-keeps-mcp");
    let config = dir.path().join("config");
    std::fs::create_dir(&config).unwrap();
    std::fs::write(
        crate::mcp::path(&config),
        json!({ "mcpServers": { "fx": { "command": "python3", "args": ["-c", include_str!("../mcp/fixtures/server.py")] } } })
            .to_string(),
    )
    .unwrap();
    let project = dir.path().join("project");
    std::fs::create_dir(&project).unwrap();
    let mut session = session_in(
        Provider::named("chatgpt", &config).unwrap(),
        &project,
        &config,
    );
    session
        .prefer(&Change::Sandbox(true), |_: Event<'_>| {})
        .await
        .unwrap();
    assert!(session.context.confinement().jailed());
    assert_eq!(session.context.mcp().names(), ["fx"]);
}

#[tokio::test]
async fn model_switch_keeps_the_prefix_and_python_state_but_identity_is_live() {
    let dir = TempDir::new("identity-switch");
    let (provider, _) = crate::provider::mock::serve(
        dir.path(),
        vec![crate::provider::mock::Reply::text("unused")],
    )
    .await;
    let mut session = session_on(provider, dir.path());
    let prefix = session.instructions.as_str().to_owned();
    let first = python(&session, "retained = 73; old = bart.whoami(); assert old['model'] == 'm' and old['reasoning_effort'] is None").await;
    assert!(!first.is_error(), "{}", first.text);
    let mut settings = session.settings().clone();
    settings.model = "another-model".into();
    settings.provider = crate::provider::Provider::custom(
        "another-route",
        &crate::provider::Custom {
            protocol: crate::provider::HttpProtocol::Chat,
            url: settings.provider.endpoint().unwrap().to_string(),
            key: false,
        },
    )
    .unwrap();
    settings.reasoning_effort = Some("medium".into());
    session.switch(settings, |_: Event<'_>| {}).await.unwrap();
    assert_eq!(session.instructions.as_str(), prefix);
    let next = python(&session, "current = bart.whoami(); assert retained == 73; assert old['model'] == 'm'; assert current['model'] == 'another-model'; assert current['provider'] == 'another-route'; assert current['reasoning_effort'] == 'medium'; assert set(current) == {'provider','model','reasoning_effort'}").await;
    assert!(!next.is_error(), "{}", next.text);
}

#[tokio::test]
async fn oversized_user_requirements_are_not_destroyed_to_fit_a_small_window() {
    let dir = TempDir::new("compaction-prose");
    let mut session = session(dir.path());
    session
        .journal
        .append(vec![
            Message::User("required middle detail ".repeat(3000).into()),
            assistant(
                "fixture",
                vec![Part {
                    content: Content::Text("working".into()),
                    replay: None,
                }],
            ),
            Message::User("Continue".into()),
        ])
        .await;
    session.routing.assume(Some(model(8000)));
    let before = session.journal.model_context().messages().to_vec();
    assert!(session.compact(|_: Event<'_>| {}).await.is_err());
    assert_eq!(session.journal.model_context().messages(), before);
}

#[tokio::test]
async fn failed_prose_preservation_leaves_the_original_context_usable() {
    let dir = TempDir::new("compact-save-failure");
    let mut session = session(dir.path());
    session.routing.assume(Some(model(64_000)));
    session
        .journal
        .append(vec![
            Message::User("Keep all requirements".into()),
            assistant(
                "chatgpt",
                vec![Part {
                    content: Content::Text("historical observation ".repeat(4000).into()),
                    replay: None,
                }],
            ),
            Message::User("continue".into()),
        ])
        .await;
    let before = serde_json::to_value(session.journal().model_context().messages()).unwrap();
    std::fs::remove_dir_all(session.context.artifacts().dir()).unwrap();
    assert!(session.compact(|_: Event<'_>| {}).await.is_err());
    assert_eq!(
        serde_json::to_value(session.journal().model_context().messages()).unwrap(),
        before
    );
}

#[test]
fn canceled_admissions_return_reserved_input_but_never_requeue_staged_input_or_jobs() {
    use crate::tool::test_support::blocked_worker;
    use futures_util::FutureExt as _;
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .max_blocking_threads(1)
        .build()
        .unwrap();
    runtime.block_on(async {
        let dir = TempDir::new("input-journal-cancel");
        let mut session = session(dir.path());
        let context = session.tool_context();
        let call = call(
            "background",
            "python",
            json!({"code":"j = bg_run([\"bash\", \"-c\", 'sleep infinity']); j.kill()"}),
        );
        let live = context.live.start("background", "", None);
        let output = tool::run(&call, &context, &live, None).await;
        assert!(!output.is_error(), "{}", output.text);
        let job = output.jobs[0];
        context.jobs.settled().await;
        let sessions = crate::record::Sessions::new(&dir.path().join("records"), dir.path());
        let (id, record) = sessions
            .create(&session.settings().meta(dir.path()), "")
            .unwrap();
        session.journal = Journal::new(Some(record));
        session
            .journal
            .append(vec![Message::User("earlier".into())])
            .await;
        session.rebase_context();
        let published = std::sync::Mutex::new(None);
        let inbox = session.inbox();
        let mut delivered = Vec::new();
        let accepted = std::sync::Mutex::new(Vec::new());
        let mut report = |event: Event<'_>| {
            match event {
                Event::InputAccepted(input) => {
                    accepted.lock().unwrap().push((false, input.text.clone()))
                }
                Event::Steered(input) => accepted.lock().unwrap().push((true, input.text.clone())),
                _ => {}
            }
            if let Event::Accounting(accounting) = event {
                *published.lock().unwrap() = Some(accounting);
            }
            if let Event::Notification(note) = event
                && let Some(id) = note.terminal_job()
            {
                delivered.push(id);
            }
        };
        let worker = blocked_worker().await;
        let held = inbox
            .reserve("retry before staging".to_owned().into())
            .unwrap();
        assert!(
            session
                .add_input(held, false, &mut report)
                .now_or_never()
                .is_none()
        );
        assert_eq!(session.journal.history().len(), 1);
        assert!(accepted.lock().unwrap().is_empty());
        assert!(
            published.lock().unwrap().is_none(),
            "no snapshot before staging"
        );
        assert!(session.report_jobs(&mut report).now_or_never().is_none());
        assert!(
            !inbox.is_empty(),
            "the reservation must return when admission is canceled"
        );
        worker.release().await;
        session
            .add_input(inbox.next().unwrap(), false, &mut report)
            .await
            .unwrap();
        assert!(inbox.is_empty());

        let worker = blocked_worker().await;
        let held = inbox
            .reserve("accepted before persistence".to_owned().into())
            .unwrap();
        assert!(
            session
                .add_input(held, true, &mut report)
                .now_or_never()
                .is_none()
        );
        assert!(
            inbox.is_empty(),
            "staging synchronously acknowledges the reservation"
        );
        assert!(matches!(session.journal.history(), [Message::User(_), Message::Notification(note), Message::User(_), Message::User(_)] if note.terminal_job() == Some(job)));
        assert_eq!(
            *accepted.lock().unwrap(),
            [
                (false, "retry before staging".to_owned()),
                (true, "accepted before persistence".to_owned())
            ],
            "publish admission before the cancellable persistence wait",
        );
        assert_eq!(
            *published.lock().unwrap(),
            Some(session.accounting()),
            "publish before canceled persistence wait"
        );
        assert_eq!(
            session.accounting().context_tokens,
            compact::tokens(
                session.journal.model_context(),
                session.instructions.as_str()
            )
        );
        worker.release().await;
        session.settle_recording(&mut report).await;
        let other = python(&session, "bg_run(['true'])").await.jobs[0];
        context.jobs.settled().await;
        let worker = blocked_worker().await;
        assert!(session.report_jobs(&mut report).now_or_never().is_none());
        worker.release().await;
        session.report_jobs(&mut report).await;
        assert_eq!(session.finish().await, Default::default());
        assert_eq!(delivered, [job, other]);
        let resumed = sessions.resume(&id).unwrap();
        assert_eq!(resumed.conversation.history(), session.journal.history());
        for input in ["retry before staging", "accepted before persistence"] {
            assert_eq!(
                resumed
                    .conversation
                    .history()
                    .iter()
                    .filter(|m| matches!(m, Message::User(text) if text.as_ref() == input))
                    .count(),
                1
            );
        }
        assert_eq!(
            resumed
                .conversation
                .history()
                .iter()
                .filter(
                    |m| matches!(m, Message::Notification(note) if note.terminal_job() == Some(job))
                )
                .count(),
            1
        );
    });
}

#[test]
fn finish_returns_only_undelivered_recording_notices_and_preserves_fault_status() {
    use crate::tool::test_support::blocked_worker;
    use futures_util::FutureExt as _;
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .max_blocking_threads(1)
        .build()
        .unwrap();
    runtime.block_on(async {
        for reported in [false, true] {
            let dir = TempDir::new("finish-notice");
            let path = dir.path().join("record");
            std::fs::write(&path, "").unwrap();
            let mut session = session(dir.path());
            session.journal = Journal::new(Some(Recorder::read_only(&path)));
            session
                .journal
                .append(vec![Message::User("accepted".into())])
                .await;
            if reported {
                let mut notices = 0;
                session
                    .settle_recording(|event: Event<'_>| {
                        notices += usize::from(matches!(event, Event::RecordingStopped(_)));
                    })
                    .await;
                assert_eq!(notices, 1);
                assert_eq!(session.finish().await, Default::default());
            } else {
                let worker = blocked_worker().await;
                assert!(session.finish().now_or_never().is_none());
                worker.release().await;
                let finish = session.finish().await;
                assert_eq!(finish.cleanup_error, None);
                assert!(
                    finish.recording_notice.is_some(),
                    "finish must expose a failure first found during cleanup"
                );
            }
            assert!(session.journal().recording_warning().is_some());
            assert_eq!(
                session.finish().await,
                Default::default(),
                "a delivered notice must not be returned twice"
            );
            assert!(
                session.journal().recording_warning().is_some(),
                "consuming the notice must not erase status"
            );
            assert_eq!(session.journal.history().len(), 1);
        }
    });
}

#[tokio::test]
async fn interpreter_selection_validates_before_save_and_preserves_venv_identity() {
    use crate::preferences::{Preferences, Python};
    let dir = TempDir::new("python-choice");
    let venv = dir.path().join("env with spaces");
    assert!(
        std::process::Command::new("python3")
            .args(["-m", "venv", "--without-pip"])
            .arg(&venv)
            .status()
            .unwrap()
            .success()
    );
    let mut session = session(dir.path());
    let pick = |path| Change::Python(Python::Custom(path));
    let interpreter = venv.join("bin/python3");
    session
        .prefer(&pick(interpreter.clone()), |_: Event<'_>| {})
        .await
        .unwrap();
    for invalid in [
        venv.clone(),
        "env with spaces/bin/python3".into(),
        "~/bin/python3".into(),
    ] {
        let error = session
            .prefer(&pick(invalid), |_: Event<'_>| {})
            .await
            .unwrap_err();
        assert!(error.contains("full path"), "{error}");
    }
    assert_eq!(
        Preferences::load(dir.path()).unwrap().python,
        Python::Custom(interpreter.clone())
    );
    let output = python(&session, "import sys; print(sys.executable); retained = 7").await;
    let executable = std::path::Path::new(&output.text);
    let resolve_parent = |path: &std::path::Path| {
        path.parent()
            .unwrap()
            .canonicalize()
            .unwrap()
            .join(path.file_name().unwrap())
    };
    assert_eq!(resolve_parent(executable), resolve_parent(&interpreter));
    let error = session
        .prefer(&pick(dir.path().join("does-not-exist")), |_: Event<'_>| {})
        .await
        .unwrap_err();
    assert!(error.contains("not found"), "{error}");
    assert_eq!(
        Preferences::load(dir.path()).unwrap().python,
        Python::Custom(interpreter)
    );
    assert_eq!(python(&session, "retained").await.text, "7");
}

#[tokio::test]
async fn diff_setting_skips_snapshots_and_preserves_state_effects_and_persistence() {
    let dir = TempDir::new("diff-preference");
    let mut session = session(dir.path());
    let first = python(&session, r#"
retained=73
write('tracked', 'before')
reads=[]
target=os.path.abspath('tracked')
def observe(event, args):
    if event=='open' and isinstance(args[0], str) and os.path.abspath(args[0])==target and args[2] & os.O_ACCMODE == os.O_RDONLY:
        reads.append(args[0])
sys.addaudithook(observe)
"#).await;
    assert!(!first.is_error(), "{}", first.text);
    assert_eq!(first.diffs.len(), 1);
    session
        .prefer(&Change::Diffs(false), |_: Event<'_>| {})
        .await
        .unwrap();
    let off = python(&session, "reads.clear(); pathlib.Path('tracked').write_text('off'); assert not reads; held=open('held', 'w+'); assert retained==73").await;
    assert!(!off.is_error(), "{}", off.text);
    assert!(off.diffs.is_empty());
    let failed = python(&session, "write('tracked', 'helper'); edit('tracked', 'helper', 'edited'); raise RuntimeError('after writes')").await;
    assert!(failed.is_error());
    assert!(failed.diffs.is_empty());
    assert!(failed.notes.contains("tracked"), "{}", failed.notes);
    assert_eq!(
        std::fs::read_to_string(dir.path().join("tracked")).unwrap(),
        "edited"
    );
    session
        .prefer(&Change::Diffs(true), |_: Event<'_>| {})
        .await
        .unwrap();
    let on = python(
        &session,
        "assert retained==73; write('tracked', 'on'); held.write('retained handle'); held.flush()",
    )
    .await;
    assert!(!on.is_error(), "{}", on.text);
    assert_eq!(on.diffs.len(), 2);
    assert!(
        on.diffs
            .iter()
            .any(|d| d.hunks.contains("-edited") && d.hunks.contains("+on"))
    );
    assert!(
        on.diffs
            .iter()
            .any(|d| d.hunks.contains("+retained handle"))
    );
    session
        .prefer(&Change::Diffs(false), |_: Event<'_>| {})
        .await
        .unwrap();
    let settings = session.settings().clone();
    session.finish().await;
    drop(session);
    let loaded = Current::load(dir.path()).unwrap();
    let mut reopened = Session::new(
        Client::new(),
        Store::new(dir.path().join("auth.json")),
        settings,
        loaded,
        crate::tool::test_support::context(dir.path(), Confinement::Unrestricted, 10000),
        "reopened".into(),
        None,
    );
    let output = python(&reopened, "write('tracked', 'new session')").await;
    assert!(!output.is_error(), "{}", output.text);
    assert!(output.diffs.is_empty());
    reopened.finish().await;
}

#[tokio::test]
async fn modest_compaction_keeps_a_large_pending_request() {
    use crate::provider::mock::{Reply, serve};
    let dir = TempDir::new("modest-compaction");
    let (provider, requests) = serve(dir.path(), vec![Reply::text("Done.")]).await;
    let mut session = session_on(provider, dir.path());
    session.routing.assume(Some(model(32_000)));
    let pending = Message::User("pending ".repeat(5500).into());
    session
        .journal
        .append(vec![
            assistant(
                "fixture",
                vec![Part {
                    content: Content::Text("x".repeat(640).into()),
                    replay: None,
                }],
            ),
            pending.clone(),
        ])
        .await;
    session.compact(|_: Event<'_>| {}).await.unwrap();
    assert_eq!(requests.lock().unwrap().len(), 1);
    assert_eq!(session.journal.compactions(), 1);
    assert_eq!(
        session.journal.model_context().messages().last(),
        Some(&pending)
    );
}

fn checkpoint_history() -> Vec<Message> {
    let mut history = vec![Message::User(
        "Never amend without permission. Keep exact identifiers.".into(),
    )];
    for _ in 0..3 {
        history.push(assistant(
            "fixture",
            vec![Part {
                content: Content::Text("historical evidence ".repeat(1500).into()),
                replay: None,
            }],
        ));
    }
    history.push(Message::User("Continue with verification.".into()));
    history
}

#[tokio::test]
async fn summary_checkpoint_uses_native_prefix_archives_and_preserves_python_state() {
    use crate::provider::mock::{Reply, serve};
    let dir = TempDir::new("summary-checkpoint");
    let (provider, requests) = serve(
        dir.path(),
        vec![Reply::text("Continue the task."), Reply::text("Done.")],
    )
    .await;
    let mut session = session_on(provider.clone(), dir.path());
    session.routing.assume(Some(model(64_000)));
    let records = crate::record::Sessions::new(&dir.path().join("records"), dir.path());
    let (id, recorder) = records
        .create(&session.settings().meta(dir.path()), "")
        .unwrap();
    session.journal = Journal::new(Some(recorder));
    let original = checkpoint_history();
    session.journal.append(original.clone()).await;
    assert!(!python(&session, "preserved = 41").await.is_error());
    session.compact(|_: Event<'_>| {}).await.unwrap();
    assert_eq!(session.journal.history(), original);
    let window = session.journal.model_context().messages().to_vec();
    let [Message::Checkpoint(checkpoint), pending] = &window[..] else {
        panic!()
    };
    assert_eq!(Some(pending), original.last());
    assert!(checkpoint.state.contains("preserved:int"));
    let files: Vec<_> = std::fs::read_dir(session.context.artifacts().dir())
        .unwrap()
        .map(|e| e.unwrap().path())
        .filter(|p| {
            p.file_name()
                .unwrap()
                .to_string_lossy()
                .starts_with("history-")
        })
        .collect();
    assert_eq!(files.len(), 1);
    let archived: Vec<Message> =
        serde_json::from_slice(&std::fs::read(&files[0]).unwrap()).unwrap();
    assert_eq!(archived, original);
    let summary_request = requests.lock().unwrap()[0].clone();
    assert_eq!(summary_request["tool_choice"], "none");
    assert!(
        summary_request["tools"]
            .as_array()
            .is_some_and(|tools| !tools.is_empty())
    );
    let native = summary_request["messages"].as_array().unwrap();
    assert!(native.iter().any(|m| {
        m["role"] == "assistant"
            && m["content"]
                .as_str()
                .is_some_and(|t| t.contains("historical evidence"))
    }));
    assert_eq!(native.last().unwrap()["role"], "user");
    assert!(
        !summary_request
            .to_string()
            .contains("Continue with verification.")
    );
    assert!(!python(&session, "assert preserved == 41").await.is_error());
    session.finish().await;
    drop(session);
    let resumed = records.resume(&id).unwrap();
    assert_eq!(resumed.conversation.history(), original);
    assert_eq!(resumed.conversation.context().messages(), window);
    let mut session = session_on(provider, dir.path());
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
    turn(&mut session, "Continue after restart.").await;
    let next = requests.lock().unwrap()[1]["messages"].to_string();
    assert!(next.contains("Continue the task.") && next.contains("Continue with verification."));
    assert!(!next.contains("preserved:int") && !next.contains("Python live"));
    assert!(next.contains("reset"));
}

#[tokio::test]
async fn soft_compaction_trigger_does_not_block_a_first_turn_that_fits_the_window() {
    use crate::provider::mock::{Reply, serve};
    let dir = TempDir::new("soft-trigger-first-turn");
    let (provider, requests) = serve(dir.path(), vec![Reply::text("Handled.")]).await;
    let mut session = session_on(provider, dir.path());
    session.routing.assume(Some(model(20_000)));
    session
        .prefer(
            &Change::CompactionThreshold(crate::preferences::CompactionThreshold::new(40).unwrap()),
            |_: Event<'_>| {},
        )
        .await
        .unwrap();
    turn(&mut session, &"a".repeat(28_600)).await;
    assert_eq!(requests.lock().unwrap().len(), 1);
}

#[tokio::test]
async fn failed_or_tool_using_summary_never_replaces_history_or_executes_tools() {
    use crate::provider::mock::{Reply, serve};
    for replies in [
        vec![Reply::text("   ")],
        vec![Reply::python(
            "forbidden",
            &json!({"code":"write('should-not-exist', 'bad')"}),
        )],
    ] {
        let dir = TempDir::new("summary-refusal");
        let (provider, requests) = serve(dir.path(), replies).await;
        let mut session = session_on(provider, dir.path());
        session.routing.assume(Some(model(64_000)));
        let original = checkpoint_history();
        session.journal.append(original.clone()).await;
        let err = session.compact(|_: Event<'_>| {}).await.unwrap_err();
        assert_eq!(session.journal.model_context().messages(), original);
        assert_eq!(session.journal.compactions(), 0);
        assert_eq!(requests.lock().unwrap().len(), 1, "{err:?}");
        assert!(!dir.path().join("should-not-exist").exists());
    }
}

#[tokio::test]
async fn truncated_summary_is_rejected_and_tool_failure_defers_below_window() {
    use crate::provider::mock::{Reply, serve};
    let dir = TempDir::new("summary-length-truncated");
    let length_reply = Reply {
        chunks: vec![
            json!({"choices":[{"index":0,"delta":{"role":"assistant","content":"Partial progress summary"}}]}),
            json!({"choices":[{"index":0,"delta":{},"finish_reason":"length"}],
                "usage":{"prompt_tokens":52_000,"completion_tokens":12_000,"completion_tokens_details":{"reasoning_tokens":10_000}}}),
        ],
        ..Reply::text("")
    };
    let (provider, requests) = serve(dir.path(), vec![length_reply]).await;
    let mut session = session_on(provider, dir.path());
    session.routing.assume(Some(model(64_000)));
    let mut original = checkpoint_history();
    let mut last = assistant(
        session.settings().provider.name(),
        vec![Part {
            content: Content::Text("Work completed.".into()),
            replay: None,
        }],
    );
    let Message::Assistant(a) = &mut last else {
        unreachable!()
    };
    a.usage =
        Some(serde_json::from_value(json!({"input_tokens":51_500,"output_tokens":75})).unwrap());
    original.push(last);
    session.journal.append(original.clone()).await;
    let mut usage = None;
    let err = session
        .compact(|event: Event<'_>| {
            if let Event::Responded(value) = event {
                usage = value;
            }
        })
        .await
        .unwrap_err();
    assert_eq!(usage.unwrap().reasoning_tokens, Some(10_000));
    {
        let requests = requests.lock().unwrap();
        assert_eq!(requests.len(), 1);
        let cap = requests[0]["max_completion_tokens"].as_u64().unwrap();
        assert!((12_000..=12_500).contains(&cap));
    }
    assert!(
        err.to_string().contains("truncated"),
        "expected truncation rejection, got {err:?}"
    );
    assert_eq!(session.journal.model_context().messages(), original);
    assert_eq!(session.journal.compactions(), 0);

    let dir = TempDir::new("summary-tool-defers");
    let (provider, requests) = serve(
        dir.path(),
        vec![
            Reply::python("bad1", &json!({"code": "1"})),
            Reply::text("Ordinary reply."),
        ],
    )
    .await;
    let mut session = session_on(provider, dir.path());
    session.routing.assume(Some(model(48_000)));
    session
        .prefer(
            &Change::CompactionThreshold(crate::preferences::CompactionThreshold::new(40).unwrap()),
            |_: Event<'_>| {},
        )
        .await
        .unwrap();
    session.journal.append(checkpoint_history()).await;
    turn(&mut session, "Proceed.").await;
    assert_eq!(requests.lock().unwrap().len(), 2);
    assert_eq!(session.journal.compactions(), 0);
}

#[tokio::test]
async fn summarizing_after_a_summary_updates_the_handoff_and_archives_evidence() {
    use crate::provider::mock::{Reply, serve};
    let dir = TempDir::new("summary-then-clear");
    let (provider, requests) = serve(
        dir.path(),
        vec![
            Reply::text("Historical work remains to be verified."),
            Reply::text("New evidence collected; Next is pending."),
        ],
    )
    .await;
    let mut session = session_on(provider, dir.path());
    session.routing.assume(Some(model(64_000)));
    session.journal.append(checkpoint_history()).await;
    session.compact(|_: Event<'_>| {}).await.unwrap();
    let output = python(&session, "print('new evidence ' * 5000)").await;
    let cell = output.cell.unwrap();
    let recovery = Message::Notification(Notification {
        text: "Prior effects were not rolled back; inspect before retrying.".into(),
        kind: NotificationKind::Recovery,
    });
    let skill = Message::Skill(crate::history::Skill {
        name: "audit".into(),
        path: "SKILL.md".into(),
        text: "Read-only audit workflow.".into(),
    });
    session
        .journal
        .append(vec![
            assistant(
                "fixture",
                vec![Part {
                    content: Content::ToolCall(call(
                        "new-call",
                        "python",
                        json!({"code":"print('new evidence ' * 5000)"}),
                    )),
                    replay: None,
                }],
            ),
            Message::from(ToolResult {
                generated: Vec::new(),
                activities: Default::default(),
                diffs: Vec::new(),
                call_id: "new-call".into(),
                output: output.text.into(),
                is_error: false,
                notes: output.notes,
                jobs: vec![],
                waited_jobs: vec![],
                saved: output.saved,
                cell: Some(cell),
            }),
            Message::User("Next".into()),
            assistant(
                "fixture",
                vec![Part {
                    content: Content::Text("Reviewed new evidence.".into()),
                    replay: None,
                }],
            ),
            recovery.clone(),
            skill.clone(),
        ])
        .await;
    session
        .compact_with(&mut |_: Event<'_>| {}, true)
        .await
        .unwrap();
    assert_eq!(
        requests.lock().unwrap().len(),
        2,
        "new evidence receives an updated summary"
    );
    let archives = std::fs::read_dir(session.context.artifacts().dir())
        .unwrap()
        .filter_map(Result::ok)
        .filter(|e| e.file_name().to_string_lossy().starts_with("history-"))
        .count();
    assert_eq!(archives, 2);
    assert!(
        session
            .journal
            .model_context()
            .messages()
            .contains(&recovery)
    );
    assert!(session.journal.model_context().messages().contains(&skill));
    assert!(
        session
            .journal
            .model_context()
            .messages()
            .iter()
            .any(|m| matches!(m,Message::Checkpoint(c) if c.summary.contains("Next is pending")))
    );
}

#[tokio::test]
async fn canceling_summary_leaves_context_unchanged_and_retains_the_archive() {
    use crate::provider::mock::{Reply, serve};
    let dir = TempDir::new("summary-cancel");
    let mut reply = Reply::text("handoff");
    reply.delay = Duration::from_secs(10);
    let (provider, requests) = serve(dir.path(), vec![reply]).await;
    let mut session = session_on(provider, dir.path());
    session.routing.assume(Some(model(64_000)));
    let original = checkpoint_history();
    session.journal.append(original.clone()).await;
    {
        let pending = session.compact(|_: Event<'_>| {});
        tokio::pin!(pending);
        tokio::select! {
            result = &mut pending => panic!("unexpected early completion: {result:?}"),
            () = async {
                tokio::time::timeout(Duration::from_secs(3),async {
                    while requests.lock().unwrap().is_empty() { tokio::task::yield_now().await; }
                }).await.unwrap();
            } => {}
        }
    }
    assert_eq!(session.journal.model_context().messages(), original);
    assert_eq!(session.journal.compactions(), 0);
    assert!(
        std::fs::read_dir(session.context.artifacts().dir())
            .unwrap()
            .filter_map(Result::ok)
            .any(|e| e.file_name().to_string_lossy().starts_with("history-"))
    );
}

#[tokio::test]
async fn summary_requests_use_only_a_valid_measurement_of_the_selected_prefix() {
    use crate::provider::mock::{Reply, serve};
    for resumed in [false, true] {
        for (report, repair, same_route, tail_report, fits) in [
            (false, false, true, false, false),
            (true, false, true, false, true),
            (true, true, true, false, false),
            (true, false, false, false, false),
            (true, false, true, true, true),
        ] {
            let dir = TempDir::new("summary-coverage");
            let (provider, requests) = serve(
                dir.path(),
                (0..3).map(|_| Reply::text("checkpoint")).collect(),
            )
            .await;
            let mut session = session_on(provider.clone(), dir.path());
            session.routing.assume(Some(model(64_000)));
            let saved_record = if resumed {
                let records = crate::record::Sessions::new(&dir.path().join("records"), dir.path());
                let (id, record) = records
                    .create(&session.settings().meta(dir.path()), "")
                    .unwrap();
                session.journal = Journal::new(Some(record));
                session.journal.append(checkpoint_history()).await;
                session.compact(|_: Event<'_>| {}).await.unwrap();
                Some((records, id))
            } else {
                None
            };
            let mut history = checkpoint_history();
            history.insert(
                1,
                assistant(
                    provider.name(),
                    vec![Part {
                        content: Content::ToolCall(call(
                            "native",
                            "python",
                            json!({"code":"pass"}),
                        )),
                        replay: None,
                    }],
                ),
            );
            if !repair {
                history.insert(2, tool_result("native", "done", vec![]));
            }
            let mut last = assistant(
                provider.name(),
                vec![Part {
                    content: Content::Text("extra evidence ".repeat(9000).into()),
                    replay: None,
                }],
            );
            if report && let Message::Assistant(a) = &mut last {
                a.usage = Some(
                    serde_json::from_value(json!({"input_tokens":if same_route {24_000} else {3000},"output_tokens":200}))
                        .unwrap(),
                );
            }
            history.push(last);
            if tail_report {
                let mut tail = assistant(
                    provider.name(),
                    vec![Part {
                        content: Content::ToolCall(call("tail", "python", json!({"code":"pass"}))),
                        replay: None,
                    }],
                );
                let Message::Assistant(a) = &mut tail else {
                    unreachable!()
                };
                a.usage = Some(
                    serde_json::from_value(json!({"input_tokens":26_000,"output_tokens":50}))
                        .unwrap(),
                );
                history.extend([tail, tool_result("tail", "done", vec![])]);
            }
            session.journal.append(history).await;
            if let Some((records, id)) = saved_record {
                assert_eq!(session.finish().await, Default::default());
                let saved = records.resume(&id).unwrap();
                session = session_on(provider.clone(), dir.path());
                session.journal = Journal::new(Some(saved.record));
                session
                    .resume(
                        None,
                        journal::Restored {
                            conversation: saved.conversation,
                            name: saved.name,
                            prompt: saved.prompt,
                        },
                    )
                    .await;
                session.routing.assume(Some(model(64_000)));
            }
            if !same_route {
                let settings = Settings {
                    model: "new-model".into(),
                    ..session.settings().clone()
                };
                session.switch(settings, |_: Event<'_>| {}).await.unwrap();
                session.routing.assume(Some(crate::provider::Model {
                    id: "new-model".into(),
                    ..model(64_000)
                }));
            }
            let result = session.compact(|_: Event<'_>| {}).await;
            let requests = requests.lock().unwrap();
            let summaries = &requests[usize::from(resumed)..];
            if repair && !resumed {
                assert!(result.is_err());
                assert_eq!(summaries.len(), 0);
                continue;
            }
            result.unwrap();
            assert_eq!(summaries.len(), 1);
            assert_eq!(summaries[0]["model"], session.settings().model);
            let native = summaries[0]["messages"]
                .as_array()
                .unwrap()
                .iter()
                .any(|m| m["tool_call_id"] == "native");
            assert_eq!(
                native, fits,
                "resumed={resumed}, repair={repair}, same_route={same_route}, tail_report={tail_report}"
            );
        }
    }
}

#[tokio::test]
async fn shortening_one_cell_keeps_later_results_from_the_same_user_exchange() {
    use crate::provider::mock::{Reply, serve};
    let dir = TempDir::new("summary-single-pass");
    let (provider, requests) = serve(dir.path(), vec![Reply::text("SINGLE_HANDOFF")]).await;
    let mut session = session_on(provider, dir.path());
    session.routing.assume(Some(model(64_000)));
    let mut original = checkpoint_history();
    original.insert(
        1,
        assistant(
            "fixture",
            vec![Part {
                content: Content::ToolCall(call("big", "python", json!({"code":"print(1)"}))),
                replay: None,
            }],
        ),
    );
    let older = format!("old head {} old tail", "extra evidence ".repeat(9000));
    let newer = "follow-up evidence ".repeat(500);
    original.splice(
        2..2,
        [
            tool_result("big", &older, vec![]),
            assistant(
                "fixture",
                vec![Part {
                    content: Content::ToolCall(call("next", "python", json!({"code":"print(2)"}))),
                    replay: None,
                }],
            ),
            tool_result("next", &newer, vec![]),
        ],
    );
    session.journal.append(original.clone()).await;
    let mut visible_deltas = 0;
    session
        .compact(|event: Event<'_>| {
            if matches!(event, Event::Delta(_)) {
                visible_deltas += 1;
            }
        })
        .await
        .unwrap();
    assert_eq!(visible_deltas, 0);
    assert_eq!(session.journal.history(), original);
    let requests = requests.lock().unwrap();
    assert_eq!(requests.len(), 1);
    let input = requests[0]["messages"].as_array().unwrap();
    assert!(!input.iter().any(|m| m["role"] == "tool"));
    let excerpt = input[input.len() - 2]["content"].as_str().unwrap();
    assert!(excerpt.contains("old head") && excerpt.contains("old tail"));
    assert!(!excerpt.contains(&"extra evidence ".repeat(200)));
    assert!(excerpt.contains(&newer));
    let (_, reference) = excerpt.split_once("bart.history[").unwrap();
    let number: u64 = reference.split_once(']').unwrap().0.parse().unwrap();
    let archive = session
        .context
        .artifacts()
        .dir()
        .join(format!("history-{number}.json"));
    let stored: Vec<Message> = serde_json::from_slice(&std::fs::read(archive).unwrap()).unwrap();
    assert_eq!(stored, original);
    assert!(
        session
            .journal
            .model_context()
            .messages()
            .iter()
            .any(|m| matches!(m, Message::Checkpoint(c) if c.summary.as_ref() == "SINGLE_HANDOFF"))
    );
}

#[tokio::test]
async fn compaction_without_completed_work_is_a_noop() {
    let dir = TempDir::new("compact-noop");
    let mut session = session(dir.path());
    session.routing.assume(Some(model(64_000)));
    session
        .journal
        .append(vec![Message::User("Keep the conversation".into())])
        .await;
    let before = session.journal.model_context().messages().to_vec();
    for _ in 0..2 {
        session.compact(|_: Event<'_>| {}).await.unwrap();
    }
    assert_eq!(session.journal.compactions(), 0);
    assert_eq!(session.journal.model_context().messages(), before);
    assert!(
        !std::fs::read_dir(session.context.artifacts().dir())
            .unwrap()
            .filter_map(Result::ok)
            .any(|e| e.file_name().to_string_lossy().starts_with("history-"))
    );
}

#[tokio::test]
async fn repeated_checkpoints_keep_one_append_only_session_and_summarize_only_active_work() {
    use crate::provider::mock::{Reply, serve};
    let dir = TempDir::new("one-session-checkpoints");
    let (provider, requests) = serve(
        dir.path(),
        vec![
            Reply::text("FIRST_HANDOFF"),
            Reply::text("SECOND_HANDOFF"),
            Reply::text("THIRD_HANDOFF"),
            Reply::text("Verified."),
        ],
    )
    .await;
    let mut session = session_on(provider, dir.path());
    session.routing.assume(Some(model(64_000)));
    let records = crate::record::Sessions::new(&dir.path().join("records"), dir.path());
    let (id, recorder) = records
        .create(&session.settings().meta(dir.path()), "")
        .unwrap();
    session.journal = Journal::new(Some(recorder));
    let mut original = checkpoint_history();
    session.journal.append(original.clone()).await;
    session.settle_recording(|_: Event<'_>| {}).await;
    let path = records.dir(&id).join("session.jsonl");
    let prefix = std::fs::read(&path).unwrap();
    session.compact(|_: Event<'_>| {}).await.unwrap();
    let first_window = session.journal.model_context().messages().to_vec();
    let mut added = vec![Message::User(
        "Second task; keep the first constraint".into(),
    )];
    for _ in 0..3 {
        added.push(assistant(
            "fixture",
            vec![Part {
                content: Content::Text("SECOND_PHASE_PAYLOAD ".repeat(1450).into()),
                replay: None,
            }],
        ));
    }
    added.push(Message::User("Continue the second task".into()));
    original.extend(added.clone());
    session.journal.append(added.clone()).await;
    let config = crate::mcp::Config::parse(
        r#"{"mcpServers":{"just-enabled<&>":{"command":"/missing-bart-test-server"}}}"#,
    )
    .unwrap();
    let (_, settled) = session
        .context
        .reconfine(Confinement::Unrestricted, || {
            crate::mcp::Registry::start(
                &config,
                crate::tool::test_support::place(dir.path(), Confinement::Unrestricted),
                &crate::http_client::new().unwrap(),
                &crate::auth::Store::new(dir.path().join("auth.json")),
            )
        })
        .await;
    settled.unwrap();
    assert!(!session.instructions.as_str().contains("just-enabled"));
    session.compact(|_: Event<'_>| {}).await.unwrap();
    assert_eq!(session.journal.compactions(), 2);
    assert_eq!(session.journal.history(), original);
    {
        let bodies = requests.lock().unwrap();
        assert_eq!(
            bodies.len(),
            2,
            "no re-summarization of the lifetime transcript"
        );
        assert!(bodies[1].to_string().contains("FIRST_HANDOFF"));
        assert!(!bodies[0].to_string().contains("just-enabled"));
        let summary_request = bodies[1].to_string();
        assert!(summary_request.contains("<mcp-servers>"));
        assert!(summary_request.contains("just-enabled&lt;&amp;&gt;"));
        assert!(summary_request.contains("mcp.find("));
        assert!(!bodies[1]["messages"].as_array().unwrap().iter().any(|m| {
            m["role"] == "assistant"
                && m["content"]
                    .as_str()
                    .unwrap_or_default()
                    .contains("historical evidence")
        }));
    }
    let mut snapshots: Vec<_> = std::fs::read_dir(session.context.artifacts().dir())
        .unwrap()
        .filter_map(Result::ok)
        .map(|e| e.path())
        .filter(|p| {
            p.file_name()
                .unwrap()
                .to_string_lossy()
                .starts_with("history-")
        })
        .collect();
    snapshots.sort();
    assert_eq!(snapshots.len(), 2);
    let snapshot: Vec<Message> =
        serde_json::from_slice(&std::fs::read(&snapshots[1]).unwrap()).unwrap();
    let expected: Vec<_> = first_window.into_iter().chain(added).collect();
    assert_eq!(snapshot, expected);
    assert!(
        snapshot
            .iter()
            .any(|m| matches!(m, Message::Checkpoint(c) if c.archive == 1))
    );
    let correction = "Correction: run only the unit tests; do not commit.";
    let work = vec![
        assistant(
            "fixture",
            vec![Part {
                content: Content::Text("build log ".repeat(6500).into()),
                replay: None,
            }],
        ),
        Message::User(correction.into()),
        assistant(
            "fixture",
            vec![Part {
                content: Content::Text("Unit tests passed.".into()),
                replay: None,
            }],
        ),
    ];
    original.extend_from_slice(&work);
    session.journal.append(work).await;
    session.compact(|_: Event<'_>| {}).await.unwrap();
    assert_eq!(session.journal.history(), original);
    turn(&mut session, "Continue.").await;
    {
        let requests = requests.lock().unwrap();
        let third = requests[2]["messages"].to_string();
        assert!(third.contains("SECOND_HANDOFF") && !third.contains("FIRST_HANDOFF"));
        let next = requests[3]["messages"].as_array().unwrap();
        assert_eq!(next.len(), 3);
        let checkpoint = next[1]["content"].as_str().unwrap();
        assert!(checkpoint.contains("THIRD_HANDOFF") && !checkpoint.contains("SECOND_HANDOFF"));
        assert!(checkpoint.contains(correction) && checkpoint.contains("Unit tests passed."));
        assert_eq!(next[2]["content"], "Continue.");
    }
    let final_window = session.journal.model_context().messages().to_vec();
    let final_history = session.journal.history().to_vec();
    session.finish().await;
    let record = std::fs::read(&path).unwrap();
    assert!(
        record.starts_with(&prefix),
        "the original journal is never rewritten or rotated"
    );
    let events: Vec<serde_json::Value> = String::from_utf8(record)
        .unwrap()
        .lines()
        .map(|s| serde_json::from_str(s).unwrap())
        .collect();
    assert_eq!(events.iter().filter(|e| e["event"] == "session").count(), 1);
    assert_eq!(events.iter().filter(|e| e["event"] == "compact").count(), 3);
    let listed = records.list_all().unwrap();
    assert_eq!(listed.len(), 1);
    assert_eq!(listed[0].id, id);
    drop(session);
    let resumed = records.resume(&id).unwrap();
    assert_eq!(resumed.conversation.history(), final_history);
    assert_eq!(resumed.conversation.context().messages(), final_window);
}

#[tokio::test]
async fn compaction_never_drains_job_notifications_and_reads_fresh_host_facts() {
    use crate::provider::mock::{Reply, serve_with};
    let dir = TempDir::new("compact-keeps-jobs");
    let release = dir.path().join("release");
    let jobs = Arc::new(std::sync::OnceLock::<Arc<crate::tool::Jobs>>::new());
    let hook = Arc::clone(&jobs);
    let replies = vec![Reply::text("Reviewed."), Reply::text("Reports handled.")];
    let (provider, requests) = serve_with(dir.path(), replies, move |_| {
        let release = release.clone();
        let hook = Arc::clone(&hook);
        async move {
            std::fs::write(release, b"").unwrap();
            tokio::time::timeout(Duration::from_secs(5), hook.get().unwrap().settled())
                .await
                .unwrap();
        }
    })
    .await;
    let mut session = session_on(provider, dir.path());
    session.routing.assume(Some(model(64_000)));
    session
        .journal
        .append(vec![Message::User("only a prompt".into())])
        .await;
    let started = python(&session, "bg_run(['sh', '-c', 'echo JOB_DONE'])").await;
    assert!(!started.is_error(), "{}", started.text);
    session.compact(|_: Event<'_>| {}).await.unwrap();
    assert_eq!(session.journal.compactions(), 0);
    session.context.jobs.settled().await;
    assert!(
        session.context.jobs.has_notifications(),
        "noop compaction must not drain queued job notifications"
    );

    assert!(jobs.set(Arc::clone(&session.context.jobs)).is_ok());
    let started = python(
        &session,
        "bg_run(['sh', '-c', 'while [ ! -e release ]; do sleep .01; done; echo LATER_JOB'])",
    )
    .await;
    assert!(!started.is_error(), "{}", started.text);
    let stale = session.host_snapshot();
    let mut history = checkpoint_history();
    history.push(assistant(
        "fixture",
        vec![Part {
            content: Content::Text("Reviewed earlier results.".into()),
            replay: None,
        }],
    ));
    session.journal.append(history).await;
    session.compact(|_: Event<'_>| {}).await.unwrap();
    assert!(
        session.context.jobs.has_notifications(),
        "successful compaction must not drain queued job notifications"
    );
    assert_eq!(requests.lock().unwrap().len(), 1);
    let [Message::Checkpoint(installed)] = session.journal.model_context().messages() else {
        panic!()
    };
    let fresh = session.host_snapshot();
    assert_ne!(stale, fresh);
    assert_eq!(installed.state.as_ref(), fresh);
    let mut reported = Vec::new();
    session
        .wake(|event: Event<'_>| {
            if let Event::Notification(note) = event {
                reported.extend(note.terminal_job());
            }
        })
        .await
        .unwrap();
    assert_eq!(reported.len(), 2);
    assert!(!session.jobs().has_notifications());
    let requests = requests.lock().unwrap();
    let inputs = user_messages(&requests[1]);
    let batch = inputs.last().unwrap();
    assert!(batch.contains("JOB_DONE") && batch.contains("LATER_JOB"));
}

fn protocol_reply(
    protocol: crate::provider::HttpProtocol,
    text: &str,
) -> crate::provider::mock::Reply {
    use crate::provider::{
        HttpProtocol,
        mock::{Reply, completed},
    };
    let chunks = match protocol {
        HttpProtocol::Chat => return Reply::text(text),
        HttpProtocol::Responses => {
            let item = json!({"type":"message","id":"msg","role":"assistant","status":"completed","content":[{"type":"output_text","text":text}]});
            vec![
                json!({"type":"response.output_item.done","sequence_number":1,"output_index":0,"item":item}),
                completed("m", &[item]),
            ]
        }
        HttpProtocol::Messages => vec![
            json!({"type":"message_start","message":{"id":"msg","model":"m","usage":{"input_tokens":10,"output_tokens":0}}}),
            json!({"type":"content_block_start","index":0,"content_block":{"type":"text","text":text}}),
            json!({"type":"content_block_stop","index":0}),
            json!({"type":"message_delta","delta":{"stop_reason":"end_turn","stop_sequence":null},"usage":{"output_tokens":10}}),
            json!({"type":"message_stop"}),
        ],
        HttpProtocol::Gemini => vec![
            json!({"candidates":[{"content":{"role":"model","parts":[{"text":text}]},"finishReason":"STOP","index":0}],"responseId":"r","modelVersion":"m","usageMetadata":{"promptTokenCount":10,"candidatesTokenCount":10}}),
        ],
    };
    Reply {
        status: 200,
        authorization: None,
        delay: Duration::ZERO,
        chunks,
        ends: true,
    }
}

fn assert_job_wire(protocol: crate::provider::HttpProtocol, request: &serde_json::Value) {
    use crate::provider::HttpProtocol;
    let (tool, batch, user) = match protocol {
        HttpProtocol::Chat => {
            let messages = request["messages"].as_array().unwrap();
            let tail = &messages[messages.len() - 3..];
            (&tail[0], &tail[1]["content"], &tail[2]["content"])
        }
        HttpProtocol::Responses => {
            let messages = request["input"].as_array().unwrap();
            let tail = &messages[messages.len() - 3..];
            (
                &tail[0],
                &tail[1]["content"][0]["text"],
                &tail[2]["content"][0]["text"],
            )
        }
        HttpProtocol::Messages => {
            let blocks = &request["messages"].as_array().unwrap().last().unwrap()["content"];
            (&blocks[0], &blocks[1]["text"], &blocks[2]["text"])
        }
        HttpProtocol::Gemini => {
            let contents = request["contents"].as_array().unwrap();
            let tail = &contents[contents.len() - 2..];
            assert_eq!(tail[0]["parts"].as_array().unwrap().len(), 1);
            (
                &tail[0]["parts"][0]["functionResponse"],
                &tail[1]["parts"][0]["text"],
                &tail[1]["parts"][1]["text"],
            )
        }
    };
    assert!(
        tool.to_string().contains("job-started"),
        "{protocol:?}: {tool}"
    );
    let text = batch.as_str().unwrap();
    assert!(
        text.contains("first-match") && text.contains("end-one") && text.contains("end-two"),
        "{protocol:?}: {text}"
    );
    assert!(!text.contains("child processes still run"));
    assert_eq!(
        text.lines().filter(|line| *line == "first-match").count(),
        1
    );
    assert_eq!(user, "user-followup");
}

#[tokio::test]
async fn providers_receive_one_job_input_after_the_tool_results_before_the_user() {
    use crate::provider::{Custom, HttpProtocol, mock::serve};
    for protocol in [
        HttpProtocol::Chat,
        HttpProtocol::Responses,
        HttpProtocol::Messages,
        HttpProtocol::Gemini,
    ] {
        let dir = TempDir::new("job-protocols");
        let (mock, requests) = serve(dir.path(), vec![protocol_reply(protocol, "Done")]).await;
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
        let parent = python(&session, "b = bg_run(['bash', '-c', '(while [ ! -f release ]; do sleep .01; done; echo end-two) &'])").await;
        assert!(!parent.is_error(), "{}", parent.text);
        tokio::time::timeout(Duration::from_secs(5), session.jobs().wake_ready())
            .await
            .unwrap();
        std::fs::write(dir.path().join("release"), "").unwrap();
        let jobs = python(
            &session,
            r"
script = 'echo first-$(echo match); for x in 1 2 3 4 5 6 7 8 9; do echo $x; done; echo end-one'
a = bg_run(['sh', '-c', script], notify='first-')",
        )
        .await;
        assert!(!jobs.is_error(), "{}", jobs.text);
        assert_eq!(session.jobs().settled().await, tool::Cleanup::Settled);
        session
            .journal
            .append(vec![
                Message::User("start".into()),
                assistant(
                    "mock",
                    vec![Part {
                        content: Content::ToolCall(call(
                            "launch",
                            "python",
                            json!({"code":"launch"}),
                        )),
                        replay: None,
                    }],
                ),
                tool_result("launch", "job-started", [parent.jobs, jobs.jobs].concat()),
            ])
            .await;
        let mut events = Vec::new();
        session
            .turn("user-followup".to_owned().into(), |event: Event<'_>| {
                if let Event::Notification(note) = event {
                    events.push(note.kind.clone());
                }
            })
            .await
            .unwrap();
        assert_eq!(events.len(), 4);
        assert!(
            events
                .iter()
                .any(|e| matches!(e, NotificationKind::JobCommandExited { .. }))
        );
        assert!(
            events
                .iter()
                .any(|e| matches!(e, NotificationKind::JobMatched { .. }))
        );
        assert!(!session.jobs().has_notifications());
        let requests = requests.lock().unwrap();
        let request = &requests[0];
        assert_job_wire(protocol, request);
    }
}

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
async fn rewind_silently_resets_python_and_discards_job_events_but_keeps_files() {
    use crate::provider::mock::{Reply, serve};
    let dir = TempDir::new("rewind-before-decision");
    let (provider, requests) = serve(
        dir.path(),
        vec![
            Reply::python(
                "fresh",
                &json!({"code": "print('binding:', 'old_binding' in globals())"}),
            ),
            Reply::text("Done."),
        ],
    )
    .await;
    let mut session = session_on(provider, dir.path());
    session
        .journal
        .append(vec![
            Message::User("Write a file".into()),
            assistant(
                "fixture",
                vec![Part {
                    content: Content::Text("Wrote effect.".into()),
                    replay: None,
                }],
            ),
        ])
        .await;
    let output = python(
        &session,
        "old_binding = 1\nwrite('effect', 'kept')\nbg_run(['sleep', '30'])",
    )
    .await;
    assert!(!output.is_error(), "{}", output.text);
    session.rewind(0, |_: Event<'_>| {}).await.unwrap();
    assert_eq!(session.journal().history(), []);
    assert!(!session.context.jobs.any());
    turn(&mut session, "Audit only.").await;
    let bodies = requests.lock().unwrap();
    let messages = [&bodies[0]["messages"], &bodies[1]["messages"]];
    let messages = serde_json::to_string(&messages).unwrap();
    assert!(messages.contains("binding: False"), "{messages}");
    for removed in [
        "Wrote effect.",
        "Write a file",
        "rewound",
        "restarted",
        "<session>",
    ] {
        assert!(!messages.contains(removed), "{messages}");
    }
    assert_eq!(
        std::fs::read_to_string(dir.path().join("effect")).unwrap(),
        "kept\n"
    );
    assert!(
        !std::fs::read_dir(session.context.artifacts().dir())
            .unwrap()
            .flatten()
            .any(|entry| entry.file_name().to_string_lossy().starts_with("history-"))
    );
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

fn messages_reply(reason: &str, text: &str, input_tokens: u64) -> crate::provider::mock::Reply {
    crate::provider::mock::Reply {
        status: 200,
        authorization: None,
        delay: Duration::ZERO,
        ends: false,
        chunks: vec![
            json!({"type":"message_start","message":{"id":"m","model":"m","usage":{"input_tokens":input_tokens,"output_tokens":1}}}),
            json!({"type":"content_block_start","index":0,"content_block":{"type":"text","text":text}}),
            json!({"type":"content_block_stop","index":0}),
            json!({"type":"message_delta","delta":{"stop_reason":reason},"usage":{"output_tokens":5}}),
            json!({"type":"message_stop"}),
        ],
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

async fn session_releasing_job_on_first_request(
    dir: &Path,
    protocol: crate::provider::HttpProtocol,
    responses: Vec<crate::provider::mock::Reply>,
) -> (Session, Arc<std::sync::Mutex<Vec<serde_json::Value>>>) {
    use crate::provider::{Custom, mock::serve_with};
    let release = dir.join("release");
    let jobs = Arc::new(std::sync::OnceLock::<Arc<tool::Jobs>>::new());
    let hook = Arc::clone(&jobs);
    let (server, requests) = serve_with(dir, responses, move |index| {
        let hook = Arc::clone(&hook);
        let release = release.clone();
        async move {
            if index == Some(0) {
                std::fs::write(release, "").unwrap();
                tokio::time::timeout(Duration::from_secs(5), hook.get().unwrap().wake_ready())
                    .await
                    .unwrap();
            }
        }
    })
    .await;
    let custom = Custom {
        protocol,
        url: server.endpoint().unwrap().to_string(),
        key: false,
    };
    let session = session_on(Provider::custom("mock", &custom).unwrap(), dir);
    assert!(jobs.set(session.jobs()).is_ok());
    (session, requests)
}

#[tokio::test]
async fn watcher_joins_the_followup_after_all_tools_and_before_steering() {
    use crate::provider::{HttpProtocol, mock::Reply};
    let dir = TempDir::new("watcher-followup");
    let (mut session, requests) = session_releasing_job_on_first_request(
        dir.path(),
        HttpProtocol::Chat,
        vec![
            Reply::python_calls([("one", json!({"code":"1"})), ("two", json!({"code":"2"}))]),
            Reply::text("Ready."),
            Reply::text("Stopped."),
        ],
    )
    .await;
    let started = python(&session, r"w = bg_run(['sh', '-c', 'while [ ! -f release ]; do sleep .01; done; echo LISTENING_1; echo LISTENING_2; sleep 30'], notify='LISTENING')").await;
    assert!(!started.is_error(), "{}", started.text);
    assert!(!session.jobs().has_notifications());
    let inbox = session.inbox();
    let mut events = vec![];
    session
        .turn("start".to_owned().into(), |event: Event<'_>| match event {
            Event::ToolStarted { call, .. } if call.id == "one" => {
                inbox.push("check port".to_owned().into()).unwrap();
            }
            Event::ToolFinished { .. } => events.push("result"),
            Event::Notification(_) => events.push("notice"),
            Event::Steered(_) => events.push("steer"),
            _ => (),
        })
        .await
        .unwrap();
    assert_eq!(events, ["result", "result", "notice", "steer"]);
    assert!(!session.jobs().has_notifications());
    session.jobs().stop_all();
    assert_eq!(session.jobs().settled().await, tool::Cleanup::Settled);
    session.wake(|_: Event<'_>| {}).await.unwrap();
    let requests = requests.lock().unwrap();
    let [_, followup, wake] = requests.as_slice() else {
        panic!("unexpected requests")
    };
    let inputs = user_messages(followup);
    assert_eq!(inputs.len(), 3);
    assert!(inputs[1].contains("LISTENING_1") && !inputs[1].contains("LISTENING_2"));
    assert_eq!(inputs[2], "check port");
    let messages = followup["messages"].as_array().unwrap();
    let last = &messages[messages.len() - 4..];
    assert_eq!(last[0]["tool_call_id"], "one");
    assert_eq!(last[1]["tool_call_id"], "two");
    assert_eq!(user_messages(wake).len(), 4);
}

async fn assert_in_flight_job_notification(reason: &str) {
    use crate::provider::HttpProtocol;
    let dir = TempDir::new("turn-in-flight-job-notification");
    let refusal = reason == "refusal";
    let mut responses = vec![messages_reply(reason, "Initial response.", 50)];
    if reason == "pause_turn" {
        responses.push(messages_reply("end_turn", "End of response.", 50));
    }
    let initial = responses.len();
    if !refusal {
        responses.push(messages_reply("end_turn", "Handled job notification.", 50));
    }
    let (mut session, seen) =
        session_releasing_job_on_first_request(dir.path(), HttpProtocol::Messages, responses).await;
    session.routing.assume(Some(model(32_000)));
    let started = python(
        &session,
        r"bg_run(['sh', '-c', 'while [ ! -e release ]; do sleep .01; done; printf IN_FLIGHT_JOB'])",
    )
    .await;
    assert!(!started.is_error(), "{}", started.text);
    let (mut responded, mut notifications) = (0, 0);
    let run = session.turn("Finish up.".to_owned().into(), |event: Event<'_>| {
        responded += usize::from(matches!(event, Event::Responded(_)));
        notifications += usize::from(matches!(event, Event::Notification(_)));
    });
    let result = tokio::time::timeout(Duration::from_secs(10), run)
        .await
        .unwrap();
    if refusal {
        assert!(matches!(result, Err(Error::Refused)), "{result:?}");
    } else {
        result.unwrap();
    }
    assert_eq!(
        (seen.lock().unwrap().len(), responded, notifications),
        (initial, initial, 0)
    );
    assert!(session.context.jobs.has_notifications());
    if refusal {
        assert!(futures_util::FutureExt::now_or_never(session.jobs_ready()).is_none());
    } else {
        session.jobs_ready().await;
        session
            .wake(|event: Event<'_>| {
                notifications += usize::from(matches!(event, Event::Notification(_)));
            })
            .await
            .unwrap();
        session
            .wake(|_: Event<'_>| panic!("stale wake"))
            .await
            .unwrap();
        let captured = seen.lock().unwrap().clone();
        assert_eq!(captured.len(), initial + 1);
        assert!(
            captured[..initial]
                .iter()
                .all(|request| !request.to_string().contains("IN_FLIGHT_JOB"))
        );
        assert_eq!(notifications, 1);
        assert!(!session.context.jobs.has_notifications());
        assert!(captured[initial].to_string().contains("IN_FLIGHT_JOB"));
        let history = session.journal().history();
        assert!(matches!(
            &history[history.len() - 2],
            Message::Notification(note) if matches!(note.kind, NotificationKind::JobFinished { .. })
        ));
        let Message::Assistant(final_reply) = history.last().unwrap() else {
            panic!()
        };
        assert!(final_reply.parts.iter().any(|part| matches!(
            &part.content,
            crate::history::Content::Text(text) if text.as_ref() == "Handled job notification."
        )));
    }
    let _ = session.finish().await;
}

#[tokio::test]
async fn jobs_arriving_during_final_reply_wait_for_a_new_turn_unless_refused() {
    for reason in ["end_turn", "pause_turn", "refusal"] {
        assert_in_flight_job_notification(reason).await;
    }
}

#[tokio::test]
async fn chat_gets_the_job_outcome_and_storage_consequences_without_internal_errors() {
    use crate::provider::mock::{Reply, serve};
    let dir = TempDir::new("chat-job-storage");
    let (provider, requests) = serve(dir.path(), vec![Reply::text("handled")]).await;
    let mut session = session_on(provider, dir.path());
    let started = python(&session, "bg_run(['sh', '-c', 'while [ ! -e release ]; do sleep .01; done; echo records=$((6*7)); exit 3'])").await;
    assert!(!started.is_error(), "{}", started.text);
    let spill = dir.path().join("spill");
    let moved = dir.path().join("moved");
    std::fs::rename(&spill, &moved).unwrap();
    std::fs::write(dir.path().join("release"), "").unwrap();
    assert_eq!(session.jobs().settled().await, tool::Cleanup::Settled);
    std::fs::rename(&moved, &spill).unwrap();
    turn(&mut session, "What happened?").await;
    session.finish().await;
    let requests = requests.lock().unwrap();
    let messages = requests[0]["messages"].as_array().unwrap();
    let notice = messages
        .iter()
        .filter_map(|m| m["content"].as_str())
        .find(|text| text.lines().any(|line| line == "records=42"))
        .unwrap();
    assert!(notice.contains(r#"exit="3""#));
    assert_eq!(notice.matches("storage location missing").count(), 1);
    assert!(notice.contains("log unavailable"));
    assert!(notice.contains("saved result unavailable"));
    for internal in ["os error", "_file.path", "saved prefix", "read(bart.jobs["] {
        assert!(!notice.contains(internal), "{notice}");
    }
}

#[tokio::test]
async fn interrupt_keeps_job_output_for_the_next_explicit_input() {
    use crate::provider::mock::{Reply, serve};
    use futures_util::FutureExt as _;
    let dir = TempDir::new("interrupt-job");
    let (provider, requests) = serve(dir.path(), vec![Reply::text("handled")]).await;
    let mut session = session_on(provider, dir.path());
    let job = python(
        &session,
        "bg_run(['sh', '-c', 'while [ ! -e release ]; do sleep .01; done; printf PAUSED_JOB'])",
    )
    .await;
    assert!(!job.is_error(), "{}", job.text);
    session.interrupt(|_: Event<'_>| {}).await;
    std::fs::write(dir.path().join("release"), "").unwrap();
    tokio::time::timeout(Duration::from_secs(5), session.jobs().wake_ready())
        .await
        .unwrap();
    assert!(session.jobs_ready().now_or_never().is_none());
    session.wake(|_: Event<'_>| {}).await.unwrap();
    assert!(requests.lock().unwrap().is_empty());
    let mut notices = Vec::new();
    session
        .turn("resume".to_owned().into(), |event: Event<'_>| {
            if let Event::Notification(note) = event {
                notices.extend(note.terminal_job());
            }
        })
        .await
        .unwrap();
    assert_eq!(notices.len(), 1);
    assert!(
        requests.lock().unwrap()[0]
            .to_string()
            .contains("PAUSED_JOB")
    );
    let job = python(&session, "bg_run(['sh', '-c', 'printf AWAKE'])").await;
    assert!(!job.is_error(), "{}", job.text);
    tokio::time::timeout(Duration::from_secs(5), session.jobs_ready())
        .await
        .unwrap();
    session.finish().await;
}

#[tokio::test]
async fn reconfine_drains_stopped_job_notifications() {
    let dir = TempDir::new("prefer-reconfine-jobs");
    let config = dir.path().join("config");
    let project = dir.path().join("project");
    std::fs::create_dir_all(&config).unwrap();
    std::fs::create_dir_all(&project).unwrap();
    let mut session = session_in(
        Provider::named("chatgpt", &config).unwrap(),
        &project,
        &config,
    );
    let started = python(&session, "bg_run(['sh', '-c', 'sleep 30'])").await;
    assert!(!started.is_error(), "{}", started.text);
    let mut notifications = 0usize;
    session
        .apply_confinement(
            Confinement::Unrestricted,
            &crate::mcp::Config::default(),
            None,
            &mut None,
            &mut |event: Event<'_>| {
                if matches!(event, Event::Notification(_)) {
                    notifications += 1;
                }
            },
        )
        .await;
    assert!(
        !session.context.jobs.has_notifications(),
        "prefer(reconfine) must drain stopped-job notifications so jobs_ready is not left armed"
    );
    assert!(
        notifications >= 2,
        "expected stopped-job and recovery notifications, got {notifications}"
    );
    let _ = session.finish().await;
}

#[tokio::test]
async fn failed_mcp_reconfinement_recovers_when_retrying_the_same_setting() {
    use tokio::io::{AsyncBufReadExt as _, AsyncReadExt as _, BufReader};

    let dir = TempDir::new("reconfine-mcp-retry");
    let config = dir.path().join("config");
    let project = dir.path().join("project");
    std::fs::create_dir_all(&config).unwrap();
    std::fs::create_dir_all(&project).unwrap();

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let held_url = format!("http://{}/mcp", listener.local_addr().unwrap());
    let old_config =
        crate::mcp::Config::parse(&json!({"mcpServers": {"fx": {"url": held_url}}}).to_string())
            .unwrap();
    let store = Store::new(config.join("auth.json"));
    let client = reqwest::Client::new();
    let old_registry = crate::mcp::Registry::start(
        &old_config,
        crate::tool::test_support::place(&project, Confinement::Unrestricted),
        &client,
        &store,
    );

    let (stream, _) = tokio::time::timeout(Duration::from_secs(5), listener.accept())
        .await
        .unwrap()
        .unwrap();
    let mut socket = BufReader::new(stream);
    let mut length = 0usize;
    loop {
        let mut line = String::new();
        assert_ne!(socket.read_line(&mut line).await.unwrap(), 0);
        if line == "\r\n" {
            break;
        }
        if let Some(value) = line.to_ascii_lowercase().strip_prefix("content-length:") {
            length = value.trim().parse().unwrap();
        }
    }
    let mut body = vec![0; length];
    socket.read_exact(&mut body).await.unwrap();

    let marker = dir.path().join("replacement-started");
    let fixture = include_str!("../mcp/fixtures/server.py");
    let script = format!(
        "import pathlib; pathlib.Path({:?}).write_text('started')\n{fixture}",
        marker.to_str().unwrap()
    );
    let next_config =
        json!({"mcpServers": {"fx": {"command": "python3", "args": ["-c", script]}}}).to_string();
    std::fs::write(crate::mcp::path(&config), next_config).unwrap();

    // Attach the held registry under a distinct confinement so Change::Sandbox(false)
    // transitions confinement to Unrestricted portably (without requiring bwrap).
    let initial = Confinement::Jailed(crate::confinement::Network::On);
    let context = Context::new(
        project.clone(),
        crate::tool::test_support::place(&project, initial).executable,
        dir.path().join("output"),
        10_000,
        initial,
        Arc::clone(&old_registry),
    )
    .unwrap();
    let mut preferences = Current::default();
    preferences.effective.permissions.sandbox.enabled = true;
    preferences.saved.permissions.sandbox.enabled = true;
    let mut session = Session::new(
        client,
        store,
        Settings {
            provider: Provider::named("chatgpt", &config).unwrap(),
            model: "fixture".into(),
            reasoning_effort: None,
        },
        preferences,
        context,
        "reconfine-retry".into(),
        None,
    );

    let warning = session
        .prefer(&Change::Sandbox(false), |_: Event<'_>| {})
        .await
        .unwrap();
    assert!(
        warning
            .as_deref()
            .is_some_and(|w| w.contains("shutdown unconfirmed")),
        "expected unconfirmed shutdown warning, got {warning:?}"
    );
    assert!(
        !marker.exists(),
        "replacement MCP server must not start while old shutdown is unconfirmed"
    );
    assert!(Arc::ptr_eq(&session.tool_context().mcp(), &old_registry));
    assert_eq!(
        session.tool_context().confinement(),
        Confinement::Unrestricted
    );

    drop(socket);
    let warning = session
        .prefer(&Change::Sandbox(false), |_: Event<'_>| {})
        .await
        .unwrap();
    assert!(
        warning.is_none(),
        "unexpected warning on retry: {warning:?}"
    );
    let recovered = session.tool_context().mcp();
    assert!(
        !Arc::ptr_eq(&recovered, &old_registry),
        "retrying the same setting must install the replacement MCP registry"
    );
    assert_eq!(
        session.tool_context().confinement(),
        Confinement::Unrestricted
    );
    let tools = tokio::time::timeout(Duration::from_secs(10), recovered.find(Some("fx"), None))
        .await
        .unwrap()
        .unwrap();
    assert!(tools.contains("echo"), "{tools}");
    assert!(marker.exists());

    let warning = session
        .prefer(&Change::Sandbox(false), |_: Event<'_>| {})
        .await
        .unwrap();
    assert!(warning.is_none(), "{warning:?}");
    assert!(Arc::ptr_eq(&session.tool_context().mcp(), &recovered));

    assert_eq!(session.finish().await, Default::default());
}

#[tokio::test]
async fn finish_preserves_both_mcp_and_job_cleanup_errors() {
    use tokio::io::{AsyncBufReadExt as _, AsyncReadExt as _, BufReader};

    let dir = TempDir::new("finish-both-cleanup-errors");
    let config = dir.path().join("config");
    let project = dir.path().join("project");
    std::fs::create_dir_all(&config).unwrap();
    std::fs::create_dir_all(&project).unwrap();

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let held_url = format!("http://{}/mcp", listener.local_addr().unwrap());
    let mcp_config =
        crate::mcp::Config::parse(&json!({"mcpServers": {"fx": {"url": held_url}}}).to_string())
            .unwrap();
    let store = Store::new(config.join("auth.json"));
    let client = reqwest::Client::new();
    let registry = crate::mcp::Registry::start(
        &mcp_config,
        crate::tool::test_support::place(&project, Confinement::Unrestricted),
        &client,
        &store,
    );
    let (stream, _) = tokio::time::timeout(Duration::from_secs(5), listener.accept())
        .await
        .unwrap()
        .unwrap();
    let mut socket = BufReader::new(stream);
    let mut length = 0usize;
    loop {
        let mut line = String::new();
        assert_ne!(socket.read_line(&mut line).await.unwrap(), 0);
        if line == "\r\n" {
            break;
        }
        if let Some(value) = line.to_ascii_lowercase().strip_prefix("content-length:") {
            length = value.trim().parse().unwrap();
        }
    }
    let mut body = vec![0; length];
    socket.read_exact(&mut body).await.unwrap();

    let context = Context::new(
        project.clone(),
        crate::tool::test_support::place(&project, Confinement::Unrestricted).executable,
        dir.path().join("output"),
        10_000,
        Confinement::Unrestricted,
        registry,
    )
    .unwrap();
    let mut session = Session::new(
        client,
        store,
        Settings {
            provider: Provider::named("chatgpt", &config).unwrap(),
            model: "fixture".into(),
            reasoning_effort: None,
        },
        Current::default(),
        context,
        "both-cleanup-errors".into(),
        None,
    );
    let hold = session.jobs().hold_for_test();
    tokio::time::pause();
    let finish = session.finish().await;
    let error = finish
        .cleanup_error
        .expect("both MCP and job cleanup failures must be reported");
    assert!(error.contains("shutdown unconfirmed"), "{error}");
    assert!(
        error.contains(crate::tool::Cleanup::Unconfirmed.notice()),
        "{error}"
    );
    drop(hold);
    drop(socket);
}

#[tokio::test]
async fn python_display_tracks_catalog_image_input_across_model_switches() {
    use crate::provider::mock::{Reply, serve_catalog};

    let dir = TempDir::new("agent-display-gating");
    std::fs::write(
        dir.path().join("pixel.png"),
        crate::history::test_support::PNG,
    )
    .unwrap();
    let catalog = json!({
        "data": [
            { "id": "text-only", "context_window": 100_000, "input_modalities": ["text"] },
            { "id": "vision", "context_window": 100_000, "input_modalities": ["text", "image"] }
        ]
    });
    let call = |id| Reply::python(id, &json!({"code": "read('pixel.png')"}));
    let (provider, requests, _, _) = serve_catalog(
        dir.path(),
        vec![
            call("c1"),
            Reply::text("no vision"),
            call("c2"),
            Reply::text("saw vision"),
            call("c3"),
            Reply::text("saw unknown"),
        ],
        catalog,
    )
    .await;

    let mut preferences = Current::default();
    crate::preferences::Change::ContextWindow {
        provider: provider.name().into(),
        model: "unlisted".into(),
        tokens: Some(100_000.try_into().unwrap()),
    }
    .apply(&mut preferences.effective)
    .unwrap();

    let route = |model: &str| Settings {
        provider: provider.clone(),
        model: model.into(),
        reasoning_effort: None,
    };
    let context =
        crate::tool::test_support::context(dir.path(), Confinement::Unrestricted, 400_000);
    let mut session = Session::new(
        Client::new(),
        Store::new(dir.path().join("auth.json")),
        route("text-only"),
        preferences,
        context,
        "k".into(),
        None,
    );

    turn(&mut session, "try on text-only").await;
    session
        .switch(route("vision"), |_: Event<'_>| {})
        .await
        .unwrap();
    assert!(session.context.modalities().any_input());
    turn(&mut session, "try on vision").await;
    session
        .switch(route("unlisted"), |_: Event<'_>| {})
        .await
        .unwrap();
    turn(&mut session, "try on unknown").await;

    let requests = requests.lock().unwrap();
    assert_eq!(requests.len(), 6);
    assert!(
        requests[1]["messages"]
            .to_string()
            .contains("Image input is disabled")
    );
    assert!(requests[3]["messages"].to_string().contains("image_url"));
    assert!(requests[5]["messages"].to_string().contains("image_url"));
}

fn delegation_opener(dir: &TempDir) -> Opener {
    Opener {
        executable: crate::tool::test_support::executable(),
        sessions: crate::record::Sessions::new(&dir.path().join("records"), dir.path()),
        cwd: dir.path().into(),
        client: Client::new(),
        store: Store::new(dir.path().join("auth.json")),
    }
}

#[tokio::test]
async fn subagents_select_providers_and_models_and_use_their_own_effort_defaults() {
    use crate::provider::{
        Custom, HttpProtocol,
        mock::{Reply, serve_catalog},
    };
    let dir = TempDir::new("subagent-routing");
    let reply = json!({"type":"message", "id":"msg", "role":"assistant", "status":"completed", "content":[{"type":"output_text", "text":"done"}]});
    let (primary, same, _, _) = serve_catalog(
        dir.path(),
        vec![responses_reply("a", &reply)],
        json!({"data":[{"id":"a", "context_window":64000, "service_tiers":["flex"], "reasoning":{"default_effort":"low"}}]}),
    ).await;
    let provider = Provider::custom(
        "primary",
        &Custom {
            protocol: HttpProtocol::Responses,
            url: primary.endpoint().unwrap().to_string(),
            key: false,
        },
    )
    .unwrap();
    let (_, other, _, _) = serve_catalog(
        dir.path(),
        vec![
            Reply::text("done"),
            Reply::text("done"),
            Reply::text("done"),
        ],
        json!({"data":[
            {"id":"b", "display_name":"Fixture B", "context_window":64000, "reasoning":{"default_effort":"medium", "supported_efforts":["low","medium"]}},
            {"id":"c", "context_window":64000, "reasoning":{"supported_efforts":[]}}
        ]}),
    )
    .await;
    let settings = Settings {
        provider,
        model: "a".into(),
        reasoning_effort: Some("high".into()),
    };
    let mut preferences = Current::default();
    preferences.effective.service_tier = Some("flex".into());
    let (mut root, _) = delegation_opener(&dir)
        .open(settings, preferences, SessionSource::New)
        .await
        .unwrap();
    let invalid = python(&root, "subagents.create('first', provider='missing')").await;
    assert!(invalid.is_error() && invalid.text.contains("no provider named"));
    let catalog = python(
        &root,
        "catalog = subagents.models()
assert catalog['primary'] == {'a': None}
assert catalog['mock'] == {'b': ['low', 'medium'], 'c': None}
assert subagents.models('fixture') == {'mock': {'b': ['low', 'medium']}}
assert subagents.models('MOCK') == {'mock': catalog['mock']}
assert subagents.models('B')['mock'] == {'b': ['low', 'medium']}
assert subagents.models('no-such-model') == {}",
    )
    .await;
    assert!(!catalog.is_error(), "{}", catalog.text);
    for code in [
        "a = subagents.create('first')\na.ask('check')\nassert (a.provider, a.model, a.effort) == ('primary', 'a', None)",
        "b = subagents.create('second', provider='mock', model='b')\nb.ask('check')\nassert subagents.get('second').provider == 'mock'",
        "c = subagents.oneoff('third', 'check', provider='mock', model='b', effort='low')\nassert c.effort == 'low'",
        "d = subagents.oneoff('fourth', 'check', provider='mock', model='c', effort=catalog['mock']['c'])",
    ] {
        let output = python(&root, code).await;
        assert!(!output.is_error(), "{}", output.text);
        tokio::time::timeout(Duration::from_secs(10), root.jobs_ready())
            .await
            .unwrap();
        root.report_jobs(&mut |_: Event<'_>| {}).await;
        let Some(Message::Notification(note)) = root.journal().history().last() else {
            panic!()
        };
        assert!(note.text.contains("done"), "{note:?}");
    }
    assert_eq!(root.finish().await, Finish::default());
    let same = same.lock().unwrap();
    assert_eq!(same[0]["reasoning"]["effort"], "low");
    assert_eq!(same[0]["service_tier"], "flex");
    let other = other.lock().unwrap();
    assert_eq!(other[0]["model"], "b");
    assert_eq!(other[0]["reasoning_effort"], "medium");
    assert_eq!(other[1]["reasoning_effort"], "low");
    assert_eq!(other[2]["model"], "c");
    assert!(other[2].get("reasoning_effort").is_none());
}

#[tokio::test]
async fn subagents_python_lifecycle_and_notifications() {
    use crate::provider::mock::{self, Reply};
    let dir = TempDir::new("subagents");
    let opener = delegation_opener(&dir);
    let (provider, requests) = mock::serve(
        dir.path(),
        vec![
            Reply::python(
                "child",
                &json!({"code":"n = 42\nsubagents.create('nested')"}),
            ),
            Reply::text("checked <one>"),
            Reply::text("root received it"),
            Reply::python("again", &json!({"code":"print(n)"})),
            Reply::text("second"),
            Reply::text("one-off"),
            Reply::text("done"),
        ],
    )
    .await;
    let settings = Settings {
        provider,
        model: "m".into(),
        reasoning_effort: None,
    };
    let (mut root, id) = opener
        .clone()
        .open(settings.clone(), Current::default(), SessionSource::New)
        .await
        .unwrap();
    let output = python(
        &root,
        "n = 99\na = subagents.create('check')\nassert a.status == 'idle'\nprint(a.ask('first'))",
    )
    .await;
    assert_eq!(output.text, "1");
    tokio::time::timeout(Duration::from_secs(10), root.jobs_ready())
        .await
        .unwrap();
    let mut notes = vec![];
    root.wake(|event: Event<'_>| {
        if let Event::Notification(note) = event {
            notes.push(note.clone());
        }
    })
    .await
    .unwrap();
    assert_eq!(notes.len(), 1);
    assert!(
        matches!(
            &notes[0].kind,
            NotificationKind::AgentEvent {
                task_id: 1,
                woke: true,
                state: crate::history::AgentOutcome::Completed,
                ..
            }
        ),
        "{notes:?}"
    );
    assert!(notes[0].text.contains("checked &lt;one&gt;"), "{notes:?}");
    root.wake(|_: Event<'_>| panic!("duplicate wake"))
        .await
        .unwrap();
    let agents = root.context.agents().unwrap();
    let info = agents.get("check").unwrap();
    let (history, _) = agents
        .inspect(&info, None, supervisor::InspectionScope::Full)
        .unwrap();
    let output = python(
        &root,
        "assert n == 99 and a.status == 'idle'\nprint(a.ask('second'))",
    )
    .await;
    assert_eq!(output.text, "2");
    tokio::time::timeout(Duration::from_secs(10), root.jobs().wake_ready())
        .await
        .unwrap();
    assert!(root.jobs().take_notifications()[0].text.contains("second"));
    let (extended, _) = agents
        .inspect(&info, Some(history), supervisor::InspectionScope::Full)
        .unwrap();
    let (full, _) = agents
        .inspect(&info, None, supervisor::InspectionScope::Full)
        .unwrap();
    assert_eq!(extended.entries().count(), full.entries().count());
    check_oneoff(&mut root, &opener, &id).await;
    check_agent_resume(root, opener, id, settings).await;
    let requests = requests.lock().unwrap();
    assert_eq!(requests.len(), 7);
    assert!(requests[6]["messages"].to_string().contains("one-off"));
    for index in [0, 3, 5] {
        let instructions = requests[index]["messages"][0]["content"].as_str().unwrap();
        assert!(!instructions.contains("## Subagents"));
        assert!(instructions.contains("Be concise."));
        let tools = requests[index]["tools"].to_string();
        assert!(!tools.contains("class subagents"));
        assert!(tools.contains("def wait(self"));
        assert!(!tools.contains("resume_on"));
    }
    assert!(requests[1]["messages"].to_string().contains("NameError"));
    assert!(
        requests[2]["messages"]
            .to_string()
            .contains("checked &lt;one&gt;")
    );
    assert!(requests[4]["messages"].to_string().contains("42"));
}

#[tokio::test]
async fn concurrent_subagent_creation_only_keeps_registered_directories() {
    let dir = TempDir::new("agent-admission");
    let opener = delegation_opener(&dir);
    let (provider, _) = crate::provider::mock::serve(dir.path(), Vec::new()).await;
    let settings = Settings {
        provider,
        model: "m".into(),
        reasoning_effort: None,
    };
    let (mut root, id) = opener
        .clone()
        .open(settings.clone(), Current::default(), SessionSource::New)
        .await
        .unwrap();
    let agents = root.context.agents().unwrap();
    let create = |name: String| agents.create(name, None, supervisor::AgentRoute::default(), None);
    let (left, right) = tokio::join!(create("same".into()), create("same".into()));
    assert_ne!(left.is_ok(), right.is_ok());
    futures_util::future::try_join_all((0..12).map(|n| create(format!("worker-{n}"))))
        .await
        .unwrap();
    assert_eq!(agents.list().len(), 13);
    let row = supervisor::AgentRow::Agent(agents.get("worker-6").unwrap());
    let (neighbors, _, total) = agents.agent_rows(Some(&row), 1);
    assert_eq!(total, 13);
    assert_eq!(
        neighbors
            .iter()
            .filter_map(|a| match a {
                supervisor::AgentRow::Agent(info) => Some(info.name.as_str()),
                supervisor::AgentRow::Board { .. } => None,
            })
            .collect::<Vec<_>>(),
        ["worker-5", "worker-6", "worker-7"]
    );
    let output = python(
        &root,
        "page = subagents.list(limit=3)
assert [a.name for a in page] == ['same', 'worker-0', 'worker-1']
assert [a.name for a in subagents.list(after=page[-1].name, limit=2)] == ['worker-10', 'worker-11']
assert len(subagents.list()) == 13 and not subagents.list(limit=0)",
    )
    .await;
    assert!(!output.is_error(), "{}", output.text);
    assert_eq!(root.finish().await, Finish::default());
    drop(root);
    let record = opener.sessions.resume(&id).unwrap();
    let (mut root, _) = opener
        .clone()
        .open(
            settings,
            Current::default(),
            SessionSource::Resume(Box::new(record)),
        )
        .await
        .unwrap();
    let agents = root.context.agents().unwrap();
    let roster = agents.list();
    assert_eq!(roster.len(), 13);
    let dirs = opener.sessions.dir(&id).join("agents");
    assert_eq!(std::fs::read_dir(&dirs).unwrap().count(), roster.len());
    let workspace_file = dir.path().join("work");
    std::fs::write(&workspace_file, "keep").unwrap();
    for info in &roster {
        let private = dirs.join(&info.generation);
        std::os::unix::fs::symlink(dir.path(), private.join("link")).unwrap();
    }
    futures_util::future::try_join_all(
        roster
            .iter()
            .map(|info| agents.close(&info.name, &info.generation)),
    )
    .await
    .unwrap();
    assert!(agents.list().is_empty());
    assert_eq!(std::fs::read_dir(&dirs).unwrap().count(), 0);
    assert_eq!(std::fs::read_to_string(workspace_file).unwrap(), "keep");
    assert_eq!(root.finish().await, Finish::default());
}

async fn completed_oneoff(opener: &Opener, reply: &str) -> (Session, String, String) {
    use crate::provider::mock::{self, Reply};
    let (provider, _) = mock::serve(&opener.cwd, vec![Reply::text(reply)]).await;
    let settings = Settings {
        provider,
        model: "m".into(),
        reasoning_effort: None,
    };
    let (root, id) = opener
        .clone()
        .open(settings, Current::default(), SessionSource::New)
        .await
        .unwrap();
    let output = python(&root, "subagents.oneoff('review', 'inspect')").await;
    assert!(!output.is_error(), "{}", output.text);
    tokio::time::timeout(Duration::from_secs(10), root.jobs().wake_ready())
        .await
        .unwrap();
    let generation = root
        .context
        .agents()
        .unwrap()
        .get("review")
        .unwrap()
        .generation;
    (root, id, generation)
}

#[tokio::test]
async fn sandbox_change_delivers_and_closes_completed_oneoff() {
    let dir = TempDir::new("oneoff-reconfine");
    let opener = delegation_opener(&dir);
    let (mut root, id, generation) = completed_oneoff(&opener, "review complete").await;
    let path = opener.sessions.dir(&id).join("agents").join(generation);
    let jailed = Confinement::Jailed(crate::confinement::Network::On);
    let (_, restart) = root
        .context
        .reconfine(jailed, || {
            crate::mcp::Registry::start(
                &crate::mcp::Config::default(),
                root.context.place(),
                &opener.client,
                &opener.store,
            )
        })
        .await;
    restart.unwrap();
    root.prefer(&Change::Sandbox(false), |_: Event<'_>| {})
        .await
        .unwrap();
    assert!(
        root.journal()
            .history()
            .iter()
            .any(|message| matches!(message,
                Message::Notification(note) if note.text.contains("review complete")
            ))
    );
    assert!(root.context.agents().unwrap().list().is_empty());
    assert!(!path.exists());
    assert_eq!(root.finish().await, Finish::default());
}

#[tokio::test]
async fn oneoff_reports_cleanup_failure_and_allows_close_after_resume() {
    for on_exit in [false, true] {
        Box::pin(check_failed_close(on_exit)).await;
    }
}

async fn check_failed_close(on_exit: bool) {
    let dir = TempDir::new("retained-oneoff");
    let opener = delegation_opener(&dir);
    let (mut root, id, generation) = completed_oneoff(&opener, &"x".repeat(8192)).await;
    let settings = root.settings().clone();
    let path = opener.sessions.dir(&id).join("agents").join(&generation);
    let held = opener.sessions.open_nested(&path).unwrap();
    if !on_exit {
        root.report_jobs(&mut |_: Event<'_>| {}).await;
        tokio::time::timeout(Duration::from_secs(10), root.jobs().wake_ready())
            .await
            .unwrap();
        root.report_jobs(&mut |_: Event<'_>| {}).await;
    }
    assert_eq!(root.finish().await, Finish::default());
    drop(root);
    let record = opener.sessions.resume(&id).unwrap();
    let [
        ..,
        Message::Notification(reply),
        Message::Notification(error),
    ] = record.conversation.history()
    else {
        panic!("expected the result followed by the cleanup error")
    };
    assert!(reply.text.contains(&"x".repeat(8192)));
    assert!(
        error.text.contains("close") && error.text.contains("review"),
        "{error:?}"
    );
    let (mut resumed, _) = opener
        .open(
            settings,
            Current::default(),
            SessionSource::Resume(Box::new(record)),
        )
        .await
        .unwrap();
    let agents = resumed.context.agents().unwrap();
    let info = agents.get("review").unwrap();
    assert_eq!(info.generation, generation);
    assert!(
        agents
            .inspect(&info, None, supervisor::InspectionScope::Full)
            .is_ok()
    );
    let output = python(&resumed, "a = subagents.get('review')\na.close()").await;
    assert!(output.is_error() && path.is_dir());
    assert!(agents.ask("review", &generation, "late".into()).is_err());
    drop(held);
    let output = python(&resumed, "a.close()").await;
    assert!(!output.is_error(), "{}", output.text);
    assert!(!path.exists());
    assert_eq!(resumed.finish().await, Finish::default());
}

async fn agent_notes(root: &Session, count: usize) -> Vec<Notification> {
    let jobs = root.jobs();
    let mut notes = Vec::new();
    while notes.len() < count {
        tokio::time::timeout(Duration::from_secs(10), jobs.wake_ready())
            .await
            .unwrap();
        notes.extend(jobs.take_notifications());
    }
    assert_eq!(notes.len(), count);
    notes
}

#[tokio::test]
async fn subagent_queues_followups_in_order_and_replies_to_each_prompt() {
    use crate::provider::mock::{Reply, serve_with};
    let dir = TempDir::new("subagent-queue");
    let started = Arc::new(tokio::sync::Notify::new());
    let release = Arc::new(tokio::sync::Notify::new());
    let (provider, requests) = serve_with(
        dir.path(),
        vec![
            Reply::text("first reply"),
            Reply::text("second reply"),
            Reply::text("third reply"),
            Reply::text("fourth reply"),
        ],
        {
            let started = started.clone();
            let release = release.clone();
            move |post| {
                let started = started.clone();
                let release = release.clone();
                async move {
                    if post == Some(0) {
                        started.notify_one();
                        release.notified().await;
                    }
                }
            }
        },
    )
    .await;
    let settings = Settings {
        provider,
        model: "m".into(),
        reasoning_effort: None,
    };
    let (mut root, _) = delegation_opener(&dir)
        .open(settings, Current::default(), SessionSource::New)
        .await
        .unwrap();
    let limit = Duration::from_secs(10);
    let output = python(
        &root,
        "a = subagents.create('worker')\na.ask('first prompt')",
    )
    .await;
    assert!(!output.is_error(), "{}", output.text);
    tokio::time::timeout(limit, started.notified())
        .await
        .unwrap();
    let output = python(&root, "print(a.ask('second prompt'), a.ask('third prompt'))\nassert subagents.get('worker').task == 1 and a.queued == 2").await;
    assert_eq!(output.text, "2 3");
    assert_eq!(root.context.agents().unwrap().active(), 1);
    assert!(!root.jobs().has_notifications());
    release.notify_one();
    let mut notes = agent_notes(&root, 3).await;
    let agents = root.context.agents().unwrap();
    assert_eq!(agents.active(), 0);
    let output = python(
        &root,
        "assert a.status == 'idle' and a.queued == 0\nprint(a.ask('fourth prompt'))",
    )
    .await;
    assert_eq!(output.text, "4");
    notes.extend(agent_notes(&root, 1).await);
    assert_eq!(root.finish().await, Finish::default());
    let requests = requests.lock().unwrap();
    assert_eq!(requests.len(), 4);
    for (index, label) in ["first", "second", "third", "fourth"].iter().enumerate() {
        assert!(
            matches!(notes[index].kind, NotificationKind::AgentEvent { task_id, state: crate::history::AgentOutcome::Completed, .. } if task_id == (index + 1) as u64)
        );
        assert!(notes[index].text.contains(&format!("{label} reply")));
        let messages = requests[index]["messages"].as_array().unwrap();
        assert_eq!(
            messages.last().unwrap()["content"],
            format!("{label} prompt")
        );
    }
    assert!(requests[3]["messages"].to_string().contains("first reply"));
}

#[tokio::test]
async fn subagent_stop_cancels_queued_work_and_shutdown_joins_pending_approvals() {
    use crate::provider::mock::{self, Reply};
    let dir = TempDir::new("subagent-stop");
    let question = || Reply::python("child", &json!({"code":"print('child')"}));
    let (provider, _) = mock::serve(
        dir.path(),
        vec![question(), Reply::text("reused"), question(), question()],
    )
    .await;
    let settings = Settings {
        provider,
        model: "m".into(),
        reasoning_effort: None,
    };
    let mut preferences = Current::default();
    preferences.effective.permissions.approval = crate::approval::Approval::Manual;
    let (mut root, _) = delegation_opener(&dir)
        .open(settings, preferences, SessionSource::New)
        .await
        .unwrap();
    root.interactive();
    let agents = root.context.agents().unwrap().clone();
    let approval = || async {
        loop {
            if let Some(answer) = agents.approval() {
                return answer;
            }
            agents.changed().await;
        }
    };
    let limit = Duration::from_secs(10);
    let first = agents
        .create(
            "review".into(),
            None,
            supervisor::AgentRoute::default(),
            None,
        )
        .await
        .unwrap();
    let first_task = agents
        .ask("review", &first.generation, "first".into())
        .unwrap();
    let (origin, answer) = tokio::time::timeout(limit, approval()).await.unwrap();
    assert!(origin.contains("review") && answer.prompt().contains("print('child')"));
    assert!(agents.ensure_idle().is_err());
    let observed = agents.get("review").unwrap();
    let output = python(&root, "a = subagents.get('review')\na.ask('queued')").await;
    assert!(!output.is_error(), "{}", output.text);
    assert!(agents.stop_observed(&observed).is_err());
    assert!(answer.pending());
    let output = python(&root, "a.stop()").await;
    assert!(!output.is_error(), "{}", output.text);
    let jobs = root.jobs();
    let stopped = agent_notes(&root, 2).await;
    assert!(!answer.pending());
    for (id, note) in (1..=2).zip(stopped) {
        assert!(
            matches!(note.kind, NotificationKind::AgentEvent { state: crate::history::AgentOutcome::Stopped, task_id, .. } if task_id == id)
        );
    }
    agents
        .ask("review", &first.generation, "retry".into())
        .unwrap();
    assert!(
        agents
            .stop("review", &first.generation, Some(first_task))
            .is_err()
    );
    tokio::time::timeout(limit, jobs.wake_ready())
        .await
        .unwrap();
    assert!(jobs.take_notifications()[0].text.contains("reused"));
    let output = python(&root, "b = subagents.create('other')\nb.ask('work')").await;
    assert!(!output.is_error(), "{}", output.text);
    let (_, answer) = tokio::time::timeout(limit, approval()).await.unwrap();
    let output = tokio::time::timeout(limit, python(&root, "b.ask('cancel on close')\nb.close()"))
        .await
        .unwrap();
    assert!(!output.is_error(), "{}", output.text);
    assert!(!answer.pending() && agents.get("other").is_none());
    assert!(agents.get("review").is_some());
    let notes = jobs.take_notifications();
    assert_eq!(notes.len(), 2);
    assert!(notes.iter().all(|note| matches!(
        note.kind,
        NotificationKind::AgentEvent {
            state: crate::history::AgentOutcome::Stopped,
            ..
        }
    )));
    agents
        .ask("review", &first.generation, "last".into())
        .unwrap();
    let (_, answer) = tokio::time::timeout(limit, approval()).await.unwrap();
    assert_eq!(
        tokio::time::timeout(limit, root.finish()).await.unwrap(),
        Finish::default()
    );
    assert!(!answer.pending());
    assert_eq!(agents.active(), 0);
    assert!(!jobs.has_notifications());
}

async fn check_agent_resume(mut root: Session, opener: Opener, id: String, settings: Settings) {
    let output = python(&root, "assert subagents.get('temp') is None\na.close()\nc = subagents.create('check')\nassert a.status == 'killed' and c.status == 'idle'\na.stop()").await;
    assert!(
        output.is_error() && output.text.contains("closed"),
        "{}",
        output.text
    );
    let generation = root
        .context
        .agents()
        .unwrap()
        .get("check")
        .unwrap()
        .generation;
    assert_eq!(root.finish().await, Finish::default());
    drop(root);
    let agents_dir = opener.sessions.dir(&id).join("agents");
    let record = opener.sessions.resume(&id).unwrap();
    let (mut resumed, _) = opener
        .open(
            settings,
            Current::default(),
            SessionSource::Resume(Box::new(record)),
        )
        .await
        .unwrap();
    let restored = resumed.context.agents().unwrap().list();
    assert_eq!(restored.len(), 1);
    assert_eq!(restored[0].generation, generation);
    assert_eq!(std::fs::read_dir(&agents_dir).unwrap().count(), 1);
    assert_eq!(resumed.finish().await, Finish::default());
}

#[tokio::test]
async fn subagent_reports_each_turn_and_accepts_followups_while_a_build_server_runs() {
    use crate::{
        history::AgentOutcome,
        provider::mock::{Reply, serve},
        tool::test_support::wait_until_dead,
    };
    let dir = TempDir::new("subagent-build-server");
    let (provider, requests) = serve(
        dir.path(),
        vec![
            Reply::python(
                "build",
                &json!({"code":"run(['bash', '-c', 'sleep 60 & echo $! > pid'], check=True)"}),
            ),
            Reply::text("build done"),
            Reply::text("checked the build"),
        ],
    )
    .await;
    let settings = Settings {
        provider,
        model: "m".into(),
        reasoning_effort: None,
    };
    let (mut root, _) = delegation_opener(&dir)
        .open(settings, Current::default(), SessionSource::New)
        .await
        .unwrap();
    let agents = root.context.agents().unwrap();
    let jobs = root.jobs();
    let limit = Duration::from_secs(10);
    let output = python(&root, "a = subagents.create('build')\na.ask('x' * 70000)").await;
    assert!(!output.is_error(), "{}", output.text);
    let mut previous: Option<supervisor::AgentInfo> = None;
    for (id, reply) in [(1, "build done"), (2, "checked the build")] {
        if let Some(observed) = &previous {
            agents
                .ask("build", &observed.generation, "check it".into())
                .unwrap();
            assert!(agents.stop_observed(observed).is_err());
        }
        tokio::time::timeout(limit, jobs.wake_ready())
            .await
            .unwrap();
        let notes = jobs.take_notifications();
        assert_eq!(notes.len(), 1, "{notes:?}");
        assert!(notes[0].text.contains(reply), "{notes:?}");
        assert!(
            matches!(notes[0].kind, NotificationKind::AgentEvent { task_id, state: AgentOutcome::Completed, .. } if task_id == id)
        );
        assert_eq!(agents.active(), 0);
        let info = agents.get("build").unwrap();
        assert_eq!(
            (info.status, info.task, info.jobs_running),
            ("idle", None, 1)
        );
        assert!(agents.ensure_idle().is_err());
        assert!(agents.guard_fork().is_err());
        if let Some(observed) = &previous {
            assert!(agents.stop_observed(observed).is_err());
            assert_eq!(agents.get("build").unwrap().jobs_running, 1);
            agents.stop_observed(&info).unwrap();
        }
        previous = Some(info);
    }
    let pid = std::fs::read_to_string(dir.path().join("pid")).unwrap();
    assert!(!jobs.has_notifications());
    wait_until_dead(pid.trim()).await;
    let generation = agents.get("build").unwrap().generation;
    check_close(&mut root, &generation).await;
    assert_eq!(requests.lock().unwrap().len(), 3);
}

#[tokio::test]
async fn oneoff_waits_for_jobs_and_stops_survivors_before_delivery() {
    use crate::{
        provider::mock::{Reply, serve},
        tool::test_support::wait_until_dead,
    };
    let dir = TempDir::new("oneoff-commands");
    let code = "build = bg_run(['bash', '-c', 'sleep 60 & echo $! > server; exit 7'])
other = bg_run(['sh', '-c', 'echo $$ > other; exec sleep 60'])
checks = bg_run(['sh', '-c', 'while [ ! -s other ] || [ ! -s server ]; do sleep .01; done; echo checked-$((6*7))'])
checks.wait()";
    let (provider, requests) = serve(
        dir.path(),
        vec![
            Reply::python("build", &json!({"code":code})),
            Reply::python(
                "again",
                &json!({"code":"assert checks.returncode == 0\nchecks.wait()"}),
            ),
            Reply::python("failed", &json!({"code":"raise ValueError(123 * 100)"})),
            Reply::text("build failed"),
        ],
    )
    .await;
    let settings = Settings {
        provider,
        model: "m".into(),
        reasoning_effort: None,
    };
    let (mut root, _) = delegation_opener(&dir)
        .open(settings, Current::default(), SessionSource::New)
        .await
        .unwrap();
    let output = python(
        &root,
        "assert 'resume_on' not in globals()\na = subagents.oneoff('build', 'check')",
    )
    .await;
    assert!(!output.is_error(), "{}", output.text);
    tokio::time::timeout(Duration::from_secs(10), root.jobs_ready())
        .await
        .unwrap();
    for name in ["server", "other"] {
        let pid = std::fs::read_to_string(dir.path().join(name)).unwrap();
        wait_until_dead(pid.trim()).await;
    }
    root.report_jobs(&mut |_: Event<'_>| {}).await;
    let Some(Message::Notification(note)) = root.journal().history().last() else {
        panic!()
    };
    assert!(note.text.contains("build failed"), "{note:?}");
    assert!(root.context.agents().unwrap().get("build").is_none());
    assert_eq!(root.finish().await, Finish::default());
    let requests = requests.lock().unwrap();
    let first = requests[1]["messages"].to_string();
    assert!(first.contains("checked-42"), "{first}");
    assert!(requests[3]["messages"].to_string().contains("12300"));
}

async fn working_on_job(agents: &supervisor::AgentSupervisor, name: &str) -> supervisor::AgentInfo {
    tokio::time::timeout(Duration::from_secs(10), async {
        loop {
            let info = agents.get(name).unwrap();
            if info.jobs_running > 0 {
                return info;
            }
            agents.changed().await;
        }
    })
    .await
    .unwrap()
}

#[tokio::test]
async fn subagent_stop_and_close_interrupt_suspended_assignments() {
    use crate::{
        history::AgentOutcome,
        provider::mock::{Reply, serve},
    };
    let dir = TempDir::new("subagent-suspended");
    let command = || {
        Reply::python(
            "child",
            &json!({"code":"test = bg_run(['sleep', '60'])\ntest.wait()"}),
        )
    };
    let (provider, requests) = serve(dir.path(), vec![command(), command()]).await;
    let settings = Settings {
        provider,
        model: "m".into(),
        reasoning_effort: None,
    };
    let (mut root, _) = delegation_opener(&dir)
        .open(settings, Current::default(), SessionSource::New)
        .await
        .unwrap();
    let agents = root.context.agents().unwrap();
    for action in ["stop", "close"] {
        let info = agents
            .create(action.into(), None, supervisor::AgentRoute::default(), None)
            .await
            .unwrap();
        agents
            .ask(action, &info.generation, "start".into())
            .unwrap();
        working_on_job(agents, action).await;
        let code = format!(
            "a = subagents.get('{action}')\nassert a.jobs_running == 1\na.ask('queued')\na.{action}()"
        );
        let output = python(&root, &code).await;
        assert!(!output.is_error(), "{}", output.text);
        for note in agent_notes(&root, 2).await {
            assert!(
                matches!(
                    note.kind,
                    NotificationKind::AgentEvent {
                        state: AgentOutcome::Stopped,
                        ..
                    }
                ),
                "{note:?}"
            );
        }
        assert_eq!(agents.active(), 0);
        if action == "stop" {
            assert_eq!(agents.get(action).unwrap().jobs_running, 0);
            agents.close(action, &info.generation).await.unwrap();
        }
        assert!(agents.get(action).is_none());
    }
    assert_eq!(root.finish().await, Finish::default());
    assert_eq!(requests.lock().unwrap().len(), 2);
}

#[tokio::test]
async fn delegated_review_uses_root_authority_and_child_jobs_finish_the_same_assignment() {
    use crate::provider::mock::{Reply, serve};
    let dir = TempDir::new("delegated-review");
    let opener = delegation_opener(&dir);
    let mut reply = Reply::python(
        "child",
        &json!({"code":"build = bg_run(['sh', '-c', 'echo signal; while [ ! -e release ]; do sleep .01; done; echo DONE-$((21*2))'], notify='signal')\nbuild.wait()"}),
    );
    reply
        .chunks
        .push(json!({"choices":[],"usage":{"prompt_tokens":30,"completion_tokens":5}}));
    let mut final_reply = Reply::text("job processed");
    final_reply
        .chunks
        .push(json!({"choices":[],"usage":{"prompt_tokens":42,"completion_tokens":9}}));
    let (provider, requests) = serve(
        dir.path(),
        vec![
            Reply::text("ready"),
            reply,
            Reply::text(r#"{"constraint_conflict":false,"risk_level":"low","user_authorization":"high","outcome":"allow","rationale":"routine"}"#),
            final_reply,
        ],
    ).await;
    let settings = Settings {
        provider,
        model: "m".into(),
        reasoning_effort: None,
    };
    let (mut root, id) = opener
        .clone()
        .open(settings, Current::default(), SessionSource::New)
        .await
        .unwrap();
    root.live_settings()
        .prefer(&Change::Reviewer(crate::choice::Choice {
            provider: "mock".into(),
            model: "fixture".into(),
            effort: None,
        }))
        .await
        .unwrap();
    turn(&mut root, "owner request").await;
    let agents = root.context.agents().unwrap().clone();
    agents
        .create(
            "test".into(),
            None,
            supervisor::AgentRoute::default(),
            Some("assistant assignment".into()),
        )
        .await
        .unwrap();
    let limit = Duration::from_secs(10);
    let info = working_on_job(&agents, "test").await;
    assert_eq!(info.status, "working");
    assert!(
        agents
            .ask("test", &info.generation, "follow-up".into())
            .is_err()
    );
    assert!(!root.jobs().has_notifications());
    std::fs::write(dir.path().join("release"), "").unwrap();
    tokio::time::timeout(limit, root.jobs_ready())
        .await
        .unwrap();
    assert_eq!(root.wake_cause(), "agent");
    root.report_jobs(&mut |_: Event<'_>| {}).await;
    let Some(Message::Notification(note)) = root.journal().history().last() else {
        panic!()
    };
    assert!(note.text.contains("job processed"), "{note:?}");
    assert!(matches!(
        note.kind,
        NotificationKind::AgentEvent {
            task_id: 1,
            woke: false,
            oneoff: true,
            ..
        }
    ));
    assert_eq!(root.accounting().usage.output_tokens, Some(14));
    assert_eq!(root.accounting().usage.last, None);
    assert!(agents.get("test").is_none());
    assert_eq!(root.finish().await, Finish::default());
    let agents_dir = opener.sessions.dir(&id).join("agents");
    assert_eq!(std::fs::read_dir(agents_dir).unwrap().count(), 0);
    drop(root);
    assert_eq!(
        opener
            .sessions
            .resume(&id)
            .unwrap()
            .conversation
            .usage()
            .output_tokens,
        Some(14)
    );
    check_review_and_wake(&requests.lock().unwrap());
}

fn check_review_and_wake(requests: &[serde_json::Value]) {
    assert_eq!(requests.len(), 4);
    let review = &requests[2];
    assert_eq!(review["model"], "fixture");
    let input: serde_json::Value = serde_json::from_str(
        review["messages"].as_array().unwrap().last().unwrap()["content"]
            .as_str()
            .unwrap(),
    )
    .unwrap();
    assert_eq!(input["evidence"][0]["label"], "user_authority");
    assert_eq!(input["evidence"][0]["fields"][0], "owner request");
    assert_eq!(input["evidence"][1]["label"], "untrusted_assignment");
    assert!(requests[3]["messages"].to_string().contains("DONE-42"));
}

async fn check_close(root: &mut Session, generation: &str) {
    let agents = root.context.agents().unwrap().clone();
    let guard = agents.ensure_idle().unwrap();
    assert!(agents.ask("build", generation, "later".into()).is_err());
    drop(guard);
    let mut closing = Box::pin(agents.close("build", generation));
    assert!(futures_util::FutureExt::now_or_never(closing.as_mut()).is_none());
    assert!(agents.ask("build", generation, "too late".into()).is_err());
    drop(closing);
    assert_eq!(root.finish().await, Finish::default());
    assert!(agents.get("build").is_none());
}

async fn check_oneoff(root: &mut Session, opener: &Opener, id: &str) {
    let output = python(root, "b = subagents.oneoff('temp', 'only')\nprint(b.task)").await;
    assert_eq!(output.text, "3");
    tokio::time::timeout(Duration::from_secs(10), root.jobs().wake_ready())
        .await
        .unwrap();
    let generation = root
        .context
        .agents()
        .unwrap()
        .get("temp")
        .unwrap()
        .generation;
    let path = opener.sessions.dir(id).join("agents").join(generation);
    assert!(path.exists());
    root.wake(|_: Event<'_>| {}).await.unwrap();
    assert!(!path.exists());
}
