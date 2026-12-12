use super::*;
use crate::history::{Assistant, Part, ToolCall, ToolResult};

fn plan_with(
    history: &[Message],
    measurements: &[crate::conversation::Estimate],
    budget: super::super::ContextBudget,
    instructions: &str,
    archive: u64,
    epoch: u64,
) -> Result<Plan, Error> {
    Preflight::check(history, budget, instructions)?.plan(PlanInput {
        history,
        measurements,
        max_output_tokens: None,
        instructions,
        archive,
        epoch,
        inventory: "",
        definitions: &[],
    })
}

fn plan(history: &[Message], window: u64, instructions: &str) -> Result<Plan, Error> {
    plan_with(
        history,
        &[],
        super::super::ContextBudget::new(
            std::num::NonZeroU64::new(window).unwrap(),
            crate::preferences::CompactionThreshold::DEFAULT,
        ),
        instructions,
        1,
        1,
    )
}

fn user(text: &str) -> Message {
    Message::User(text.into())
}
fn step(id: &str) -> Message {
    Message::Assistant(Assistant {
        protocol: provider::Protocol::Responses,
        provider: "p".into(),
        model: "m".into(),
        parts: vec![
            Part {
                content: Content::Reasoning("reasoning".into()),
                replay: Some(serde_json::json!({"encrypted_content":"opaque replay"}).into()),
            },
            Part {
                content: Content::ToolCall(ToolCall {
                    id: id.into(),
                    name: "python".into(),
                    arguments: serde_json::json!({"code":"print(1)"}).into(),
                }),
                replay: None,
            },
        ],
        usage: None,
        continues: false,
        refused: false,
        served_model: None,
    })
}
fn result(id: &str, text: &str) -> Message {
    Message::from(ToolResult {
        generated: Vec::new(),
        activities: Default::default(),
        diffs: Vec::new(),
        call_id: id.into(),
        output: text.into(),
        is_error: false,
        notes: String::new(),
        jobs: vec![],
        waited_jobs: vec![],
        saved: None,
        cell: None,
    })
}
#[test]
fn invalid_or_unfinished_exchanges_and_oversized_atomic_inputs_are_rejected() {
    for history in [
        vec![step("a")],
        vec![result("a", "orphan")],
        vec![step("a"), result("a", "1"), step("a"), result("a", "2")],
        vec![step("a"), result("a", &"x".repeat(300_000))],
    ] {
        assert!(plan(&history, 64_000, "system").is_err());
    }
    let Message::Assistant(mut a) = step("a") else {
        panic!()
    };
    a.parts.clear();
    a.continues = true;
    assert!(plan(&[Message::Assistant(a)], 64_000, "system").is_err());
}

#[test]
fn summary_fragments_preserve_unicode_and_obey_the_input_bound() {
    for text in ["🦀α\n".repeat(70_000), "\0\n\"\\🦀".repeat(30_000)] {
        let budget = 10_000;
        let split = segments(&[user(&text)], budget, None, false).unwrap();
        let mut restored = String::new();
        for segment in split {
            assert!(segment.iter().map(compact::estimate).sum::<u64>() <= budget);
            let [Message::User(fragment)] = segment.as_slice() else {
                panic!()
            };
            restored.push_str(fragment.split_once('\n').unwrap().1);
        }
        assert_eq!(restored, text);
    }
}

#[test]
fn summaries_cannot_overrun_the_planned_carry_budget_in_a_small_window() {
    let plan = plan(&[user("Read-only audit")], 10_000, "system").unwrap();
    let budget = plan.budget;
    let output_tokens = plan.output_tokens;
    let oversized = Summary {
        text: "A".repeat((output_tokens as usize + 1) * 4),
        truncated: false,
    };
    let reduced = plan.finish(&oversized, 1, "system").unwrap();
    assert!(reduced.estimate.tokens <= budget);
    let summary = reduced
        .window
        .iter()
        .find_map(|m| match m {
            Message::Instruction(t) => Some(t.as_ref()),
            _ => None,
        })
        .unwrap();
    assert!(summary.contains("truncated at output budget; inspect history[1]"));
    let kept_as = summary.bytes().filter(|&b| b == b'A').count();
    let expected_min = (output_tokens as usize * 4).saturating_sub(256);
    assert!(
        kept_as >= expected_min,
        "kept only {kept_as} bytes, expected >= {expected_min}"
    );
    let (utf8, clipped) = fit_summary("done 🦀", 128, true, Some(1)).unwrap();
    assert!(clipped && utf8.starts_with("done 🦀"));
}

#[test]
fn interrupted_pause_turn_followed_by_user_message_can_be_compacted() {
    let Message::Assistant(mut paused) = step("a") else {
        panic!()
    };
    paused.parts.clear();
    paused.continues = true;
    let history = [
        user("initial"),
        Message::Assistant(paused),
        user("new direction after interrupt"),
    ];
    assert!(plan(&history, 64_000, "system").is_ok());
}

#[test]
fn oversized_user_source_splits_when_window_shrinks() {
    let source = Message::UserSource(crate::history::UserSource {
        text: "🦀α\n".repeat(70_000).into(),
        archive: 1,
        index: 0,
    });
    let budget = 10_000;
    let split = segments(&[source], budget, None, false).unwrap();
    assert!(split.len() > 1);
    for segment in split {
        assert!(segment.iter().map(compact::estimate).sum::<u64>() <= budget);
    }
}

#[test]
fn provider_reported_usage_prevents_false_two_stage_split_and_tail_retains_recent_exchanges() {
    let mut first = step("c1");
    if let Message::Assistant(a) = &mut first {
        a.parts[0].replay =
            Some(serde_json::json!({"encrypted_content": "e".repeat(120_000)}).into());
    }
    let mut second = step("c2");
    if let Message::Assistant(a) = &mut second {
        a.parts[0].replay =
            Some(serde_json::json!({"encrypted_content": "e".repeat(120_000)}).into());
        a.usage = Some(crate::history::Usage {
            input_tokens: 4_000,
            output_tokens: 200,
            reasoning_tokens: None,
            cache_read_tokens: None,
            cache_write_tokens: None,
            cost: None,
        });
    }
    let history = [
        user("task"),
        first,
        result("c1", "step 1 ok"),
        second,
        result("c2", "step 2 ok"),
        step("c3"),
        result("c3", "step 3 ok"),
        step("c4"),
        result("c4", "step 4 ok"),
    ];
    assert!(plan(&history, 64_000, "system").unwrap().segments.len() > 1);
    let conversation = crate::conversation::Conversation::of(history.to_vec());
    let crate::conversation::Anchor::Reported { after, usage } = conversation.context().anchor()
    else {
        panic!()
    };
    let reported = crate::conversation::Estimate {
        messages: after,
        tokens: usage.input_tokens + usage.output_tokens,
    };
    let planned = plan_with(
        &history,
        &[reported],
        super::super::ContextBudget::new(
            std::num::NonZeroU64::new(64_000).unwrap(),
            crate::preferences::CompactionThreshold::DEFAULT,
        ),
        "system",
        1,
        1,
    )
    .unwrap();
    assert_eq!(
        planned.segments.len(),
        1,
        "authoritative provider usage within budget must keep a single compaction stage"
    );
    assert_eq!(
        planned.tail.len(),
        4,
        "consecutive small recent tool exchanges in the active turn should stay together in tail"
    );
}

#[test]
fn epoch_scoped_user_retention_folds_earlier_epochs_when_new_user_messages_arrive() {
    let budget = super::super::ContextBudget::new(
        std::num::NonZeroU64::new(64_000).unwrap(),
        crate::preferences::CompactionThreshold::DEFAULT,
    );
    let epoch1_source = Message::UserSource(UserSource {
        text: "Epoch 1 task".into(),
        archive: 1,
        index: 0,
    });
    let summary = Summary {
        text: "Epoch 2 summary.".into(),
        truncated: false,
    };

    let interactive = vec![
        epoch1_source.clone(),
        step("c1"),
        result("c1", "ok"),
        user("Epoch 2 task"),
        step("c2"),
        result("c2", "ok"),
    ];
    let reduced = plan_with(&interactive, &[], budget, "system", 2, 2)
        .unwrap()
        .finish(&summary, 2, "system")
        .unwrap();
    let user_texts: Vec<&str> = reduced
        .window
        .iter()
        .filter_map(|m| match m {
            Message::UserSource(s) => Some(s.text.as_ref()),
            _ => None,
        })
        .collect();
    assert_eq!(user_texts, vec!["Epoch 2 task"]);
    let checkpoint = reduced
        .window
        .iter()
        .find_map(|m| match m {
            Message::Instruction(t) => Some(t.as_ref()),
            _ => None,
        })
        .unwrap();
    assert!(
        checkpoint.contains("history[1]") && checkpoint.contains("history[2]"),
        "{checkpoint}"
    );

    let autonomous = vec![
        epoch1_source,
        step("c1"),
        result("c1", "ok"),
        step("c2"),
        result("c2", "ok"),
    ];
    let reduced = plan_with(&autonomous, &[], budget, "system", 2, 2)
        .unwrap()
        .finish(&summary, 2, "system")
        .unwrap();
    let user_texts: Vec<&str> = reduced
        .window
        .iter()
        .filter_map(|m| match m {
            Message::UserSource(s) => Some(s.text.as_ref()),
            _ => None,
        })
        .collect();
    assert_eq!(user_texts, vec!["Epoch 1 task"]);

    let with_tail_user = vec![
        user("User A"),
        step("c1"),
        result("c1", "ok"),
        user("User B"),
    ];
    let first_reduced = plan_with(&with_tail_user, &[], budget, "system", 1, 1)
        .unwrap()
        .finish(&summary, 1, "system")
        .unwrap();
    assert!(
        !first_reduced
            .window
            .iter()
            .any(|m| matches!(m, Message::User(_))),
        "all retained users including tail users must become UserSource"
    );
    let mut second_history = first_reduced.window;
    second_history.push(step("c2"));
    second_history.push(result("c2", "ok"));
    let second_reduced = plan_with(&second_history, &[], budget, "system", 2, 2)
        .unwrap()
        .finish(&summary, 2, "system")
        .unwrap();
    let preserved: Vec<&str> = second_reduced
        .window
        .iter()
        .filter_map(|m| match m {
            Message::UserSource(s) => Some(s.text.as_ref()),
            _ => None,
        })
        .collect();
    assert_eq!(preserved, vec!["User A", "User B"]);
}

#[test]
fn checkpoint_keeps_the_current_hosted_deadline_without_replaying_old_tool_calls() {
    let mut first = step("one");
    let deadline = serde_json::json!({
        "type":"reasoning_deadline", "id":"rd_1", "reason":"activated",
        "deadline":"2026-12-08T14:00:00Z"
    });
    if let Message::Assistant(assistant) = &mut first {
        assistant.parts.insert(
            0,
            Part {
                content: Content::Other,
                replay: Some(deadline.clone().into()),
            },
        );
    }
    let history = [
        user("solve"),
        first,
        result("one", &"x".repeat(48_000)),
        step("two"),
        result("two", "ok"),
    ];
    let checkpoint = plan(&history, 32_000, "system")
        .unwrap()
        .finish(
            &Summary {
                text: "continue".into(),
                truncated: false,
            },
            1,
            "system",
        )
        .unwrap();
    let mut deadlines = Vec::new();
    for message in &checkpoint.window {
        if let Message::Assistant(assistant) = message {
            for part in &assistant.parts {
                if let Some(item) = &part.replay
                    && item["type"] == "reasoning_deadline"
                {
                    deadlines.push(item.as_ref());
                }
                assert!(!matches!(&part.content, Content::ToolCall(call) if call.id == "one"));
            }
        }
    }
    assert_eq!(deadlines, [&deadline]);
}
