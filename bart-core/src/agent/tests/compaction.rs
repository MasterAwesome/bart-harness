use super::*;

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
        assert_eq!(body.matches(&"y".repeat(600)).count(), 2);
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
                &crate::runtime::Services::new(dir.path().join("auth.json")),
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
