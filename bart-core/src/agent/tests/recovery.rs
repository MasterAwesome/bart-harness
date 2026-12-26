use super::*;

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
async fn invalid_configuration_leaves_only_the_original_session() {
    let dir = TempDir::new("open-failure");
    let runtime = delegation_runtime(&dir);
    let settings = Settings {
        provider: Provider::named("chatgpt", dir.path()).unwrap(),
        model: "m".into(),
        reasoning_effort: None,
    };
    let mut prior = runtime
        .open(settings.clone(), Current::default(), SessionSource::New)
        .await
        .unwrap();
    let id = prior.id().to_owned();
    assert_eq!(prior.finish().await, Default::default());
    drop(prior);
    std::fs::write(crate::mcp::path(dir.path()), "invalid config").unwrap();
    for source in [
        SessionSource::New,
        SessionSource::Fork(id.clone()),
        SessionSource::Resume(Box::new(runtime.sessions().resume(&id).unwrap())),
    ] {
        let error = runtime
            .open(settings.clone(), Current::default(), source)
            .await
            .err()
            .expect("invalid config");
        assert!(
            matches!(&error,crate::runtime::StartError::Configuration(reason) if reason.contains("invalid JSON")),
            "{error}"
        );
        assert_eq!(runtime.sessions().list_all().unwrap().len(), 1);
        assert_eq!(runtime.sessions().latest().unwrap().as_ref(), Some(&id));
    }
    assert!(runtime.sessions().resume(&id).is_ok());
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
    let runtime = delegation_runtime(&dir);
    let mut session = runtime
        .open(
            settings(),
            known_window(provider.name()),
            SessionSource::New,
        )
        .await
        .unwrap();
    let id = session.id().to_owned();
    let session_path = runtime.sessions().dir(&id).join("session.jsonl");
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
    let resumed = runtime.sessions().resume(&id).unwrap();
    let mut session = runtime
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
