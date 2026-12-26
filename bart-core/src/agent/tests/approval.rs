use super::*;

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
    let warning = session
        .prefer(&Change::Approval(Mode::Manual), |_: Event<'_>| {})
        .await
        .unwrap();
    assert!(warning.is_none(), "{warning:?}");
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
