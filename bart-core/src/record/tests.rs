use std::{
    fs::{self, OpenOptions},
    io::Write,
    os::unix::fs::PermissionsExt,
};

use serde_json::json;

use super::{format::Timed, *};

impl Recorder {
    pub(crate) fn append(&self, message: &Message) -> PendingWrite {
        self.append_batch(vec![message.clone()])
    }

    pub(crate) fn read_only(path: &Path) -> Self {
        Self::from_writer(
            Writer::lock(File::open(path).unwrap()).unwrap(),
            String::new(),
        )
    }
}

use crate::{
    history::{Assistant, Content, Part, ToolCall, ToolResult},
    tool::test_support::TempDir,
};

fn meta(cwd: &str, model: &str) -> Meta {
    Meta {
        cwd: cwd.into(),
        provider: "chatgpt".into(),
        model: model.into(),
        effort: None,
    }
}

fn append_bytes(path: &Path, bytes: &[u8]) {
    OpenOptions::new()
        .append(true)
        .open(path)
        .unwrap()
        .write_all(bytes)
        .unwrap();
}

#[tokio::test]
async fn records_privately_and_resumes_the_same_history() {
    let dir = TempDir::new("record");
    let sessions = Sessions::new(&dir.path().join("sessions"), Path::new("/work"));
    let (id, recorder) = sessions.create(&meta("/work", "m"), "").unwrap();
    let path = sessions.dir(&id).join(RECORD);
    let call = ToolCall {
        id: "c1".into(),
        name: "read".into(),
        arguments: json!({ "file_path": "a" }).into(),
    };
    let messages = vec![
        Message::User("hi".to_owned().into()),
        Message::Assistant(Assistant {
            protocol: crate::provider::Protocol::Chat,
            provider: "chatgpt".into(),
            model: "m".into(),
            parts: vec![Part {
                content: Content::ToolCall(call),
                replay: Some(json!({ "type": "function_call", "encrypted": "x" }).into()),
            }],
            usage: None,
            continues: false,
            refused: false,
            served_model: None,
        }),
        Message::from(ToolResult {
            generated: Vec::new(),
            activities: Default::default(),
            diffs: Vec::new(),
            notes: String::new(),
            call_id: "c1".into(),
            output: "text".to_owned().into(),
            is_error: false,
            jobs: vec![3],
            waited_jobs: Vec::new(),
            saved: Some(crate::history::SavedArtifact {
                path: dir.path().join("partial.log"),
                completeness: crate::history::Completeness::Incomplete(
                    crate::history::ArtifactOmission::FileLimit,
                ),
                chars: 0,
                bytes: 0,
            }),
            cell: None,
        }),
    ];
    for message in &messages {
        recorder.append(message).await.unwrap();
    }
    assert!(
        sessions.resume(&id).is_err(),
        "a record open in one process is not continued by another"
    );
    drop(recorder);
    let mode = |path: &Path| fs::metadata(path).unwrap().permissions().mode() & 0o777;
    assert_eq!((mode(&path), mode(path.parent().unwrap())), (0o600, 0o700));
    assert!(
        Writer::create(&path, &meta("/work", "m"), "").is_err(),
        "an existing record is never overwritten"
    );

    append_bytes(&path, b"{\"message\": {\"role\": \"us");
    let resumed = sessions.resume(&id).unwrap();
    resumed
        .record
        .describe(&meta("/work", "other"))
        .await
        .unwrap();
    assert_eq!(resumed.previous, meta("/work", "m"));
    assert_eq!(
        resumed.conversation.history(),
        messages,
        "the history, provider items included, comes back as it was"
    );
    resumed
        .record
        .append(&Message::User("again".to_owned().into()))
        .await
        .unwrap();
    drop(resumed);
    let resumed = sessions.resume(&id).unwrap();
    assert_eq!(
        resumed.previous.model, "other",
        "the latest session line wins"
    );
    assert_eq!(resumed.conversation.history().len(), 4);
}

#[test]
fn torn_tails_agree_across_consumers_and_complete_lines_must_parse() {
    let dir = TempDir::new("record-tails");
    let sessions = Sessions::new(dir.path(), Path::new("/work"));
    let user =
        "{\"event\":\"messages\",\"data\":[{\"role\":\"user\",\"content\":\"x\"}],\"time_ms\":0}";
    for (appended, kept) in [
        (format!("not json\n{user}\n").into_bytes(), None),
        (format!("{user}\nnot json\n").into_bytes(), None),
        (format!("{user}\n{user}").into_bytes(), Some(1)),
        (b"\xe2\x82".to_vec(), Some(0)),
        (
            [format!("{user}\n").as_bytes(), b"\xe2\x82"].concat(),
            Some(1),
        ),
        (
            format!("{user}\n{}", &user[..user.len() - 2]).into_bytes(),
            Some(1),
        ),
    ] {
        let (id, record) = sessions.create(&meta("/work", "m"), "").unwrap();
        drop(record);
        let path = sessions.dir(&id).join(RECORD);
        let complete = fs::metadata(&path).unwrap().len()
            + appended
                .iter()
                .rposition(|byte| *byte == b'\n')
                .map_or(0, |at| at as u64 + 1);
        append_bytes(&path, &appended);
        if kept.is_some() {
            let listed = sessions.list_all().unwrap();
            assert!(
                listed
                    .iter()
                    .find(|summary| summary.id == id)
                    .unwrap()
                    .description
                    .is_ok()
            );
        }
        let resumed = sessions.resume(&id);
        assert_eq!(
            resumed
                .as_ref()
                .ok()
                .map(|resumed| resumed.conversation.history().len()),
            kept,
            "{appended:?}"
        );
        if let Some(kept) = kept {
            drop(resumed);
            assert_eq!(fs::metadata(&path).unwrap().len(), complete);
            assert_eq!(sessions.delete_if_empty(&id).unwrap(), kept != 0);
            assert_eq!(path.exists(), kept != 0);
        }
    }
}

#[test]
fn only_the_current_format_is_read_and_other_records_are_left_unchanged() {
    let dir = TempDir::new("record-format");
    let sessions = Sessions::new(dir.path(), Path::new("/work"));
    let (id, record) = sessions.create(&meta("/work", "m"), "").unwrap();
    drop(record);
    let path = sessions.dir(&id).join(RECORD);
    let header = fs::read_to_string(&path).unwrap();
    let user = r#"{"event":"messages","data":[{"role":"user","content":"x"}],"time_ms":0}"#;
    for contents in [
        header.replace("\"version\":1", "\"version\":2"),
        "{\"event\":\"session\",\"data\":{\"version\":2,\"future\":true},\"time_ms\":0}\n".into(),
        header.replace("\"version\":1,", ""),
        format!("{user}\n"),
        format!("{header}{header}"),
    ] {
        let torn = format!("{contents}{{\"event\"");
        fs::write(&path, &torn).unwrap();
        let err = sessions.resume(&id).err().expect("expected error");
        if contents.contains("\"version\":2") {
            assert!(
                err.to_string().contains("session format 2"),
                "expected format-version error for {contents}, got {err}"
            );
        }
        let listed = sessions.list_all().unwrap();
        let summary = listed.iter().find(|summary| summary.id == id).unwrap();
        assert!(summary.description.is_err(), "{contents}");
        assert_eq!(fs::read_to_string(&path).unwrap(), torn, "{contents}");
    }
}

#[tokio::test]
async fn rewind_restores_the_latest_checkpoint_before_the_retained_history() {
    let dir = TempDir::new("compact-record");
    let sessions = Sessions::new(&dir.path().join("sessions"), Path::new("/work"));
    let (id, record) = sessions.create(&meta("/project", "m"), "").unwrap();
    let first = Message::User("Original constraint".to_owned().into());
    let next = Message::User("Continue".to_owned().into());
    record.append(&first).await.unwrap();
    let estimate = |messages, tokens| crate::conversation::Estimate { messages, tokens };
    record
        .compact(
            &[
                first.clone(),
                Message::Notification(crate::history::Notification {
                    text: "first handoff".to_owned().into(),
                    kind: crate::history::NotificationKind::Recovery,
                }),
            ],
            estimate(2, 900),
        )
        .await
        .unwrap();
    let result: Message = serde_json::from_value(json!({"role":"tool_result", "content":{
        "call_id":"c", "output":"original output", "is_error":false
    }}))
    .unwrap();
    record.append(&result).await.unwrap();
    record.append(&next).await.unwrap();
    let mut masked = result.clone();
    let Message::ToolResult(stub) = &mut masked else {
        panic!()
    };
    std::sync::Arc::make_mut(stub).output = "masked output".to_owned().into();
    record
        .compact(
            &[first.clone(), masked.clone(), next.clone()],
            estimate(3, 700),
        )
        .await
        .unwrap();
    drop(record);
    let resumed = sessions.resume(&id).unwrap();
    assert_eq!(
        resumed.conversation.history(),
        [first.clone(), result.clone(), next.clone()]
    );
    assert_eq!(
        resumed.conversation.context().messages(),
        [first.clone(), masked, next]
    );

    resumed.record.rewind(2).await.unwrap();
    drop(resumed);
    let resumed = sessions.resume(&id).unwrap();
    assert_eq!(
        resumed.conversation.context().messages(),
        [
            first.clone(),
            Message::Notification(crate::history::Notification {
                text: "first handoff".into(),
                kind: crate::history::NotificationKind::Recovery,
            }),
            result,
        ],
        "rewinding across the newer summary restores the earlier checkpoint and original suffix"
    );
    let repair = Message::Instruction("repair after rewind".into());
    resumed
        .record
        .repair(vec![(2, repair.clone())], vec![(3, repair.clone())])
        .await
        .unwrap();
    drop(resumed);
    let resumed = sessions.resume(&id).unwrap();
    assert_eq!(
        resumed.conversation.context().messages().last(),
        Some(&repair)
    );
    assert_eq!(resumed.conversation.context().messages().len(), 4);
    resumed.record.rewind(1).await.unwrap();
    drop(resumed);
    let resumed = sessions.resume(&id).unwrap();
    assert_eq!(resumed.conversation.history(), std::slice::from_ref(&first));
    assert_eq!(
        resumed.conversation.context().messages(),
        [
            first.clone(),
            Message::Notification(crate::history::Notification {
                text: "first handoff".into(),
                kind: crate::history::NotificationKind::Recovery,
            })
        ]
    );
    resumed
        .record
        .append(&Message::User("again".to_owned().into()))
        .await
        .unwrap();
    drop(resumed);
    let resumed = sessions.resume(&id).unwrap();
    let kept = [first, Message::User("again".to_owned().into())];
    assert_eq!(resumed.conversation.history(), kept);
    assert!(resumed.record.rewind(3).await.is_err());
    drop(resumed);
    let resumed = sessions.resume(&id).unwrap();
    assert_eq!(resumed.conversation.history(), kept);
    assert_eq!(resumed.conversation.context().messages().len(), 3);
    resumed.record.rewind(0).await.unwrap();
    drop(resumed);
    let resumed = sessions.resume(&id).unwrap();
    assert!(resumed.conversation.history().is_empty());
    assert!(resumed.conversation.context().messages().is_empty());
}

#[tokio::test]
async fn a_resumed_rewind_keeps_only_reviews_of_surviving_calls() {
    let dir = TempDir::new("rewind-reviews");
    let sessions = Sessions::new(&dir.path().join("sessions"), Path::new("/work"));
    let (id, record) = sessions.create(&meta("/project", "m"), "").unwrap();
    record
        .append(&Message::User("first".to_owned().into()))
        .await
        .unwrap();
    let calls = |id: &str| {
        Message::Assistant(crate::history::Assistant {
            protocol: crate::provider::Protocol::Chat,
            provider: "p".into(),
            model: "m".into(),
            parts: vec![crate::history::Part {
                content: crate::history::Content::ToolCall(crate::history::ToolCall {
                    id: id.into(),
                    name: "python".into(),
                    arguments: json!({"code": "1"}).into(),
                }),
                replay: None,
            }],
            usage: None,
            continues: false,
            refused: false,
            served_model: None,
        })
    };
    let review = |id: &str| {
        serde_json::from_value(
            json!({"call_id": id, "decision": "unavailable", "reason": "offline"}),
        )
        .unwrap()
    };
    let later = 2;
    record.append(&calls("kept")).await.unwrap();
    record.review(&review("kept")).await.unwrap();
    let message = Message::User("later".to_owned().into());
    record.append(&message).await.unwrap();
    record.append(&calls("dropped")).await.unwrap();
    record.review(&review("dropped")).await.unwrap();
    record.rewind(later).await.unwrap();
    drop(record);
    let resumed = sessions.resume(&id).unwrap();
    assert_eq!(resumed.conversation.history().len(), later);
    let reviews: Vec<_> = resumed
        .conversation
        .reviews()
        .iter()
        .map(crate::history::Review::call_id)
        .collect();
    assert_eq!(
        reviews,
        ["kept"],
        "a rewind drops reviews of the calls it drops"
    );
}

#[tokio::test]
async fn replay_refuses_out_of_context_accounting_and_repair_positions_without_mutating_the_record()
{
    let dir = TempDir::new("invalid-context-record");
    let sessions = Sessions::new(dir.path(), Path::new("/work"));
    let (id, record) = sessions.create(&meta("/work", "m"), "").unwrap();
    let user = Message::User("kept".into());
    record.append(&user).await.unwrap();
    record
        .compact(
            std::slice::from_ref(&user),
            crate::conversation::Estimate {
                messages: 1,
                tokens: 3,
            },
        )
        .await
        .unwrap();
    drop(record);
    let path = sessions.dir(&id).join(RECORD);
    let prefix = fs::read_to_string(&path).unwrap();
    for entries in [
        vec![Entry::Compact {
            window: vec![user.clone()],
            estimate: crate::conversation::Estimate {
                messages: 2,
                tokens: 3,
            },
        }],
        vec![Entry::Repair {
            history: vec![(2, user.clone())],
            window: vec![],
        }],
        vec![Entry::Repair {
            history: vec![],
            window: vec![(2, user.clone())],
        }],
        vec![
            Entry::Rewind(0),
            Entry::Repair {
                history: vec![],
                window: vec![(0, user.clone())],
            },
        ],
    ] {
        let mut bytes = prefix.clone();
        for entry in entries {
            bytes.push_str(
                &serde_json::to_string(&Timed {
                    entry,
                    time_ms: 0,
                    serial_tools: false,
                })
                .unwrap(),
            );
            bytes.push('\n');
        }
        fs::write(&path, &bytes).unwrap();
        assert!(sessions.resume(&id).is_err());
        assert_eq!(fs::read_to_string(&path).unwrap(), bytes);
    }
}

#[tokio::test]
async fn retained_usage_survives_compaction_and_replay_but_rewinds_with_history() {
    use crate::conversation::{Conversation, Estimate};
    use crate::history::Usage;
    let dir = TempDir::new("retained-usage");
    let sessions = Sessions::new(dir.path(), Path::new("/work"));
    let (id, record) = sessions.create(&meta("/work", "m"), "").unwrap();
    let mut conversation = Conversation::default();
    let response = |usage| {
        Message::Assistant(Assistant {
            protocol: crate::provider::Protocol::Chat,
            provider: "p".into(),
            model: "m".into(),
            parts: Vec::new(),
            usage,
            continues: false,
            refused: false,
            served_model: None,
        })
    };
    let usage = Usage {
        input_tokens: 911_348,
        output_tokens: 42,
        cost: Some(crate::history::Cost::Reported(1.5)),
        cache_read_tokens: Some(900_000),
        cache_write_tokens: None,
        reasoning_tokens: None,
    };
    for message in [Message::User("first".into()), response(Some(usage))] {
        record.append(&message).await.unwrap();
        conversation.push(message);
    }
    let original = conversation.usage();
    assert_eq!(original.output_tokens, Some(42));
    assert_eq!(original.cost, Some(crate::history::Cost::Reported(1.5)));
    let masked = vec![Message::Instruction(
        "<summary>masked history</summary>".into(),
    )];
    let checkpoint = Estimate {
        messages: 1,
        tokens: 100,
    };
    record.compact(&masked, checkpoint).await.unwrap();
    conversation.compact(masked, checkpoint);
    assert_eq!(conversation.usage(), original);
    for message in [Message::User("second".into()), response(None)] {
        record.append(&message).await.unwrap();
        conversation.push(message);
    }
    assert!(
        conversation.usage().last.is_none(),
        "missing usage must not leave a stale cache ratio"
    );
    assert_eq!(conversation.usage().output_tokens, original.output_tokens);
    drop(record);
    let resumed = sessions.resume(&id).unwrap();
    assert_eq!(resumed.conversation.usage(), conversation.usage());
    let window = resumed.conversation.context();
    assert_eq!(window.messages()[0], conversation.context().messages()[0]);
    assert!(crate::history::checkpoint_summary(window.messages()).is_none());
    resumed.record.rewind(2).await.unwrap();
    conversation.rewind(2);
    assert!(
        matches!(conversation.context().anchor(), crate::conversation::Anchor::Checkpoint(estimate) if estimate.tokens == 100)
    );
    assert_eq!(conversation.usage(), original);
    drop(resumed);
    let resumed = sessions.resume(&id).unwrap();
    assert_eq!(resumed.conversation.usage(), original);
    resumed.record.rewind(1).await.unwrap();
    drop(resumed);
    assert_eq!(
        sessions.resume(&id).unwrap().conversation.usage(),
        Default::default()
    );
}

#[tokio::test]
async fn prompt_survives_resume_and_replaces_with_latest() {
    use crate::{record::RecordedPrompt, tool::Definition};
    let dir = TempDir::new("prompt-resume");
    let sessions = Sessions::new(dir.path(), Path::new("/work"));
    let (id, record) = sessions.create(&meta("/work", "m"), "").unwrap();
    let first = RecordedPrompt {
        instructions: "first instructions".into(),
        tools: vec![Definition {
            name: "read".into(),
            description: "Read a file".into(),
            parameters: serde_json::json!({"type": "object"}),
        }],
    };
    record.prompt(&first).await.unwrap();
    let second = RecordedPrompt {
        instructions: "updated instructions".into(),
        tools: vec![
            Definition {
                name: "read".into(),
                description: "Read a file".into(),
                parameters: serde_json::json!({"type": "object"}),
            },
            Definition {
                name: "shell".into(),
                description: "Run a command".into(),
                parameters: serde_json::json!({"type": "object", "required": ["command"]}),
            },
        ],
    };
    record.prompt(&second).await.unwrap();
    drop(record);
    let resumed = sessions.resume(&id).unwrap();
    assert_eq!(resumed.prompt, Some(second));
}

#[test]
fn replays_frozen_v1_session_fixture_with_tool_results_reviews_and_checkpoint() {
    let dir = TempDir::new("frozen-v1-fixture");
    let sessions = Sessions::new(dir.path(), Path::new("/work"));
    let id = "01950000-0000-7000-8000-000000000001";
    let session_dir = sessions.dir(id);
    fs::create_dir_all(&session_dir).unwrap();
    let fixture = concat!(
        r#"{"event":"session","data":{"version":1,"cwd":"/work","provider":"fixture","model":"fixture-model","effort":"medium","project":"proj"},"time_ms":1000}"#,
        "\n",
        r#"{"event":"prompt","data":{"instructions":"system prompt","tools":[{"name":"python","description":"Run Python","parameters":{"type":"object","properties":{"code":{"type":"string"}}}}]},"time_ms":1001}"#,
        "\n",
        r#"{"event":"messages","data":[{"role":"user","content":"Fix the bug"}],"time_ms":1002}"#,
        "\n",
        r#"{"event":"messages","data":[{"role":"assistant","content":{"protocol":"messages","provider":"fixture","model":"fixture-model","parts":[{"content":{"tool_call":{"id":"call_1","name":"python","arguments":"{\"code\":\"edit('a.rs', 'x', 'y')\"}"}},"replay":{"type":"tool_use","id":"call_1"}}],"usage":{"input_tokens":120,"output_tokens":35},"refused":false}}],"time_ms":1003}"#,
        "\n",
        r#"{"event":"review","data":{"decision":"allow","call_id":"call_1","constraint_conflict":false,"risk":"low","authorization":"high","rationale":"Narrow edit requested by user."},"time_ms":1004}"#,
        "\n",
        r#"{"event":"review","data":{"decision":"deny","call_id":"call_2","constraint_conflict":true,"risk":"high","authorization":"low","rationale":"Conflicts with user restriction."},"time_ms":1005}"#,
        "\n",
        r#"{"event":"review","data":{"decision":"unavailable","call_id":"call_3","reason":"reviewer timed out"},"time_ms":1006}"#,
        "\n",
        r#"{"event":"messages","data":[{"role":"tool_result","content":{"diffs":[{"path":"a.rs","hunks":"@@ -1 +1 @@\n-x\n+y\n"}],"activities":{"rows":[{"title":"edit a.rs","state":"finished"}],"omitted":1},"notes":"edited 1 file","call_id":"call_1","output":"ok","is_error":false,"jobs":[2],"saved":{"path":"/work/out.log","completeness":"complete","chars":2,"bytes":2},"cell":1}}],"time_ms":1007}"#,
        "\n",
        r#"{"event":"compact","data":{"window":[{"role":"user_source","content":{"text":"Fix the bug","archive":1,"index":0}},{"role":"checkpoint","content":{"archive":1,"summary":"Edited a.rs cleanly.","recent":"","state":""}}],"estimate":{"messages":2,"tokens":42}},"time_ms":1008}"#,
        "\n",
        r#"{"event":"messages","data":[{"role":"assistant","content":{"protocol":"claude","provider":"claude","model":"fixture-second","parts":[{"content":{"text":"All done."},"replay":null}],"usage":{"input_tokens":50,"output_tokens":10},"refused":false}}],"time_ms":1009}"#,
        "\n",
    );
    fs::write(session_dir.join(RECORD), fixture).unwrap();

    let resumed = sessions.resume(id).unwrap();
    let prompt = resumed.prompt.as_ref().expect("recorded prompt");
    assert_eq!(prompt.instructions, "system prompt");
    assert_eq!(prompt.tools.len(), 1);
    assert_eq!(prompt.tools[0].name, "python");

    assert_eq!(resumed.conversation.history().len(), 4);
    let Message::Assistant(first) = &resumed.conversation.history()[1] else {
        panic!("expected assistant");
    };
    assert_eq!(first.protocol, crate::provider::Protocol::Messages);
    let Message::ToolResult(result) = &resumed.conversation.history()[2] else {
        panic!("expected tool result");
    };
    assert_eq!(result.call_id, "call_1");
    assert_eq!(result.cell, Some(1));
    assert_eq!(result.jobs, vec![2]);
    assert_eq!(result.notes, "edited 1 file");
    assert_eq!(result.diffs.len(), 1);
    assert_eq!(result.diffs[0].path, "a.rs");
    assert_eq!(result.activities.rows.len(), 1);
    assert_eq!(result.activities.rows[0].title, "edit a.rs");
    assert_eq!(result.activities.omitted, 1);

    let Message::Assistant(after_compact) = &resumed.conversation.history()[3] else {
        panic!("expected post-compaction assistant");
    };
    assert_eq!(after_compact.protocol, crate::provider::Protocol::Claude);

    assert_eq!(
        resumed
            .conversation
            .reviews()
            .iter()
            .cloned()
            .collect::<Vec<_>>(),
        vec![
            crate::history::Review::Allow(crate::history::Assessment {
                call_id: "call_1".into(),
                constraint_conflict: false,
                risk: crate::history::Risk::Low,
                authorization: crate::history::Authorization::High,
                rationale: "Narrow edit requested by user.".into(),
            }),
            crate::history::Review::Deny(crate::history::Assessment {
                call_id: "call_2".into(),
                constraint_conflict: true,
                risk: crate::history::Risk::High,
                authorization: crate::history::Authorization::Low,
                rationale: "Conflicts with user restriction.".into(),
            }),
            crate::history::Review::Unavailable(crate::history::Unavailable {
                call_id: "call_3".into(),
                reason: "reviewer timed out".into(),
            }),
        ]
    );

    let compacts: Vec<&str> = resumed
        .conversation
        .entries()
        .filter_map(|entry| match entry {
            crate::history::Entry::Compact(summary) => Some(summary),
            crate::history::Entry::Message(_) => None,
        })
        .collect();
    assert_eq!(compacts, vec!["Edited a.rs cleanly."]);
}

#[test]
fn locate_missing_root() {
    let dir = TempDir::new("record-locate");
    let missing_root = dir.path().join("does-not-exist");
    let sessions = Sessions::new(&missing_root, dir.path());
    let Err(err) = sessions.locate("abc") else {
        panic!("expected error");
    };
    assert_eq!(err.kind(), io::ErrorKind::NotFound);
    assert!(
        err.to_string().contains("no session named"),
        "expected friendly error, got: {err}"
    );
}

#[test]
fn closing_without_a_runtime_preserves_notifications_and_unlocks_the_record() {
    let dir = TempDir::new("record-sync-close");
    let runtime = crate::Runtime::from_services(
        dir.path().to_owned(),
        dir.path().to_owned(),
        crate::runtime::Services::new(dir.path().join("auth.json")),
    );
    let session = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap()
        .block_on(async {
            let (provider, _) = crate::provider::mock::serve(
                dir.path(),
                vec![crate::provider::mock::Reply::text("unused")],
            )
            .await;
            runtime
                .open(
                    crate::agent::Settings {
                        provider,
                        model: "m".into(),
                        reasoning_effort: None,
                    },
                    crate::preferences::Current::default(),
                    crate::agent::SessionSource::New,
                )
                .await
                .unwrap()
        });
    session
        .jobs()
        .post(crate::agent::supervisor::Notice::Tagged {
            sender: "worker".into(),
            post: 7,
            body: Arc::new("worker stopped".into()),
        });
    let id = session.id().to_owned();
    drop(session);
    let resumed = runtime.sessions().resume(&id).unwrap();
    assert!(
        matches!(resumed.conversation.history(), [Message::Notification(note)] if note.text.contains("worker stopped"))
    );
}

#[tokio::test]
async fn automatic_names_respect_renames_but_not_prompt_previews() {
    let dir = TempDir::new("record-auto-name");
    let sessions = Sessions::new(dir.path(), Path::new("/work"));
    let create = || sessions.create(&meta("/work", "m"), "").unwrap().1;
    let named = create();
    named.rename("fixture-2").await.unwrap();
    let other = create();
    other
        .append(&Message::User("fixture-10".into()))
        .await
        .unwrap();
    let current = create();
    current.rename("fixture-9").await.unwrap();
    sessions.list_here().unwrap();
    let suggest = || current.weak_writer().automatic_name("fixture".into());
    assert_eq!(suggest().await.as_deref(), Some("fixture-3"));
    named.rename("fixture-4").await.unwrap();
    assert_eq!(suggest().await.as_deref(), Some("fixture-5"));
}

#[tokio::test]
async fn fork_clones_history_and_artifacts_independently() {
    let dir = TempDir::new("record-\"fork");
    let sessions = Sessions::new(&dir.path().join("sessions"), dir.path());
    let meta = Meta {
        cwd: dir.path().into(),
        provider: "p".into(),
        model: "m".into(),
        effort: Some("low".into()),
    };
    let (source_id, recorder) = sessions.create(&meta, "project rules").unwrap();
    assert!(
        sessions
            .fork(&source_id, Some(&recorder.fork_guard().await))
            .is_err(),
        "empty session refuses fork"
    );

    let source_output = sessions.dir(&source_id).join("output");
    fs::create_dir_all(&source_output).unwrap();
    let artifact = source_output.join("output-1.log");
    fs::write(&artifact, b"captured cell output").unwrap();

    let literal = source_output.to_string_lossy().into_owned();
    recorder
        .append(&Message::User(literal.clone().into()))
        .await
        .unwrap();
    recorder
        .append(&Message::from(crate::history::ToolResult {
            generated: Vec::new(),
            activities: crate::history::Activities::default(),
            diffs: Vec::new(),
            notes: String::new(),
            call_id: "c1".into(),
            output: "captured".into(),
            is_error: false,
            jobs: Vec::new(),
            waited_jobs: Vec::new(),
            saved: Some(crate::history::SavedArtifact {
                path: artifact.clone(),
                completeness: crate::history::Completeness::Complete,
                chars: 20,
                bytes: 20,
            }),
            cell: Some(1),
        }))
        .await
        .unwrap();

    let history = parse(Entries::new(
        &crate::persist::open(&sessions.record(&source_id).unwrap()).unwrap(),
    ))
    .unwrap()
    .conversation;
    fs::write(
        source_output.join("history-1.json"),
        serde_json::to_vec(history.history()).unwrap(),
    )
    .unwrap();
    assert!(sessions.fork(&source_id, None).is_err());
    let forked = sessions
        .fork(&source_id, Some(&recorder.fork_guard().await))
        .unwrap();
    assert_eq!(
        forked.conversation.history()[0],
        Message::User(literal.into())
    );
    assert_ne!(forked.id, source_id);
    assert_eq!(forked.conversation.history().len(), 2);
    let Message::ToolResult(result) = &forked.conversation.history()[1] else {
        panic!("expected tool result in forked conversation");
    };
    let forked_artifact = result.saved.as_ref().unwrap().path.clone();
    assert_eq!(
        forked_artifact,
        sessions.dir(&forked.id).join("output/output-1.log")
    );
    assert_eq!(fs::read(&forked_artifact).unwrap(), b"captured cell output");

    let output = sessions.dir(&forked.id).join("output");
    for path in [output.join("history-1.json"), forked_artifact.clone()] {
        assert_eq!(
            fs::metadata(path).unwrap().permissions().mode() & 0o777,
            0o600
        );
    }
    let archived: Vec<Message> =
        serde_json::from_slice(&fs::read(output.join("history-1.json")).unwrap()).unwrap();
    assert_eq!(archived.as_slice(), forked.conversation.history());
    fs::write(&artifact, "updated original").unwrap();
    forked
        .record
        .append(&Message::User("branch only".into()))
        .await
        .unwrap();
    drop(forked);
    drop(recorder);

    let orig = sessions.resume(&source_id).unwrap();
    assert_eq!(orig.conversation.history().len(), 2);
    drop(orig);

    sessions.delete(&source_id).unwrap();
    assert_eq!(fs::read(&forked_artifact).unwrap(), b"captured cell output");
}

#[tokio::test]
async fn list_here_rejects_invalid_preview_payloads() {
    let dir = TempDir::new("record-invalid-preview");
    for event in ["messages", "prompt", "review", "compact"] {
        let sessions = Sessions::new(&dir.path().join(event), Path::new("/work"));
        let (id, recorder) = sessions.create(&meta("/work", "m"), "").unwrap();
        recorder
            .append(&Message::User("first".into()))
            .await
            .unwrap();
        drop(recorder);
        let row = format!("{{\"event\":\"{event}\",\"data\":[null],\"time_ms\":1}}\n");
        append_bytes(&sessions.dir(&id).join(RECORD), row.as_bytes());

        let summaries = sessions.list_here().unwrap();
        assert!(summaries[0].description.is_err(), "{event}");
    }
}

#[tokio::test]
async fn list_here_and_list_all_cache_and_preview_track_updates() {
    let dir = TempDir::new("record-list-scope");
    let root = dir.path().join("sessions");
    let here_sessions = Sessions::new(&root, Path::new("/work/here"));
    let other_sessions = Sessions::new(&root, Path::new("/work/other"));

    let (here_id, here_rec) = here_sessions.create(&meta("/work/here", "m1"), "").unwrap();
    here_rec
        .append(&Message::User("first prompt".into()))
        .await
        .unwrap();
    here_rec
        .append(&Message::User("second prompt".into()))
        .await
        .unwrap();
    here_rec
        .prompt(&RecordedPrompt {
            instructions: "sys".into(),
            tools: Vec::new(),
        })
        .await
        .unwrap();
    here_rec
        .compact(
            &[Message::User("first prompt".into())],
            crate::conversation::Estimate {
                messages: 1,
                tokens: 5,
            },
        )
        .await
        .unwrap();
    here_rec
        .review(&crate::history::Review::Unavailable(
            crate::history::Unavailable {
                call_id: "c1".into(),
                reason: "offline".into(),
            },
        ))
        .await
        .unwrap();
    drop(here_rec);

    let (other_id, other_rec) = other_sessions
        .create(&meta("/work/other", "m2"), "")
        .unwrap();
    other_rec
        .append(&Message::User("other project".into()))
        .await
        .unwrap();
    drop(other_rec);

    let broken_dir = here_sessions.dir("broken");
    fs::create_dir_all(broken_dir.join(RECORD)).unwrap();

    let here = here_sessions.list_here().unwrap();
    assert_eq!(here.len(), 2);
    let here_summary = here.iter().find(|s| s.id == here_id).unwrap();
    assert!(here_summary.here);
    assert_eq!(
        here_summary.description.as_ref().unwrap().preview,
        "first prompt"
    );
    let broken_summary = here.iter().find(|s| s.id == "broken").unwrap();
    assert!(broken_summary.description.is_err());
    assert!(broken_summary.in_use);

    let all = here_sessions.list_all().unwrap();
    assert_eq!(all.len(), 3);
    let other_summary = all.iter().find(|s| s.id == other_id).unwrap();
    assert!(!other_summary.here);
    assert_eq!(
        other_summary.description.as_ref().unwrap().preview,
        "other project"
    );

    let resumed = here_sessions.resume(&here_id).unwrap();
    resumed.record.rewind(0).await.unwrap();
    resumed
        .record
        .append(&Message::User("after rewind".into()))
        .await
        .unwrap();
    resumed
        .record
        .repair(vec![(0, Message::Instruction("prepended".into()))], vec![])
        .await
        .unwrap();
    drop(resumed);

    let updated = here_sessions.list_here().unwrap();
    let here_summary = updated.iter().find(|s| s.id == here_id).unwrap();
    assert_eq!(
        here_summary.description.as_ref().unwrap().preview,
        "after rewind"
    );

    let resumed = here_sessions.resume(&here_id).unwrap();
    resumed.record.rename("custom title").await.unwrap();
    drop(resumed);

    let renamed = here_sessions.list_here().unwrap();
    let here_summary = renamed.iter().find(|s| s.id == here_id).unwrap();
    assert_eq!(
        here_summary.description.as_ref().unwrap().preview,
        "custom title"
    );
}
