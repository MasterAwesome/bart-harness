use super::*;
use crate::history::{Assistant, Content, Part, ToolCall, ToolResult};

fn plan(history: &[Message], window: u64) -> Result<(Plan, Input), Error> {
    Plan::prepare(PlanInput {
        history: Arc::new(history.to_vec()),
        original: history,
        measurements: &[],
        max_output_tokens: None,
        instructions: "system",
        archive: 1,
        definitions: &[],
        budget: super::super::ContextBudget::new(
            std::num::NonZeroU64::new(window).unwrap(),
            crate::preferences::CompactionThreshold::DEFAULT,
        ),
        before: None,
        overflow: false,
    })
}

fn user(text: &str) -> Message {
    Message::User(text.into())
}

fn answer(text: &str) -> Message {
    Message::Assistant(Assistant {
        protocol: provider::Protocol::Responses,
        provider: "p".into(),
        model: "m".into(),
        parts: vec![Part {
            content: Content::Text(text.into()),
            replay: None,
        }],
        usage: None,
        continues: false,
        refused: false,
        served_model: None,
    })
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
        cell: Some(1),
    })
}

#[test]
fn only_settled_exchanges_are_folded_into_a_checkpoint() {
    for history in [
        vec![step("a")],
        vec![result("a", "orphan")],
        vec![step("a"), result("b", "wrong")],
        vec![step("a"), result("a", "1"), step("a"), result("a", "2")],
    ] {
        assert!(plan(&history, 64_000).is_err());
    }
    let Message::Assistant(mut paused) = answer("pause") else {
        unreachable!()
    };
    paused.continues = true;
    assert!(plan(&[Message::Assistant(paused)], 64_000).is_err());
    let history = [
        user("first"),
        answer(&"old".repeat(3000)),
        user("inspect"),
        step("one"),
        result("one", &"🍎".repeat(4000)),
        user("new request"),
    ];
    let (plan, input) = plan(&history, 64_000).unwrap();
    assert_eq!(&input.messages[..5], &history[..5]);
    let installed = plan.finish("done", "live", input.includes_recent).unwrap();
    let [Message::Checkpoint(c), pending] = &installed.window[..] else {
        panic!()
    };
    assert_eq!(pending, &history[5]);
    assert_eq!(
        c.recent.matches('🍎').count(),
        1250 - crate::xml::EXCERPT_OVERHEAD
    );
    assert!(c.recent.contains("inspect") && c.recent.contains("python"));
    assert!(!c.recent.contains("reasoning"));
    assert!(boundary(&installed.window).is_none());
}

#[test]
fn recent_failed_cells_keep_the_diagnostic_after_long_output() {
    let mut failure = result(
        "check",
        &format!("start {} ValueError: invalid result", "🍎".repeat(4000)),
    );
    let Message::ToolResult(r) = &mut failure else {
        unreachable!()
    };
    Arc::make_mut(r).is_error = true;
    let history = [
        user("first"),
        answer(&"old".repeat(3000)),
        user("inspect"),
        step("check"),
        failure,
    ];
    let (plan, input) = plan(&history, 64_000).unwrap();
    let installed = plan.finish("done", "live", input.includes_recent).unwrap();
    let [Message::Checkpoint(c)] = &installed.window[..] else {
        panic!()
    };
    assert!(c.recent.contains("start") && c.recent.contains("ValueError: invalid result"));
    assert!(c.recent.matches('🍎').count() < 1250);
}

#[test]
fn an_unmeasured_full_prefix_leaves_headroom_without_starving_the_summary() {
    let history = [user("review"), answer(&"evidence ".repeat(21_000))];
    let (_, input) = plan(&history, 64_000).unwrap();
    assert!(input.includes_recent && input.tokens > 48_000);
    assert!(input.output >= 12_000);
    assert!(input.tokens + input.output < 64_000);
}

#[test]
fn excluded_tail_must_fit_alongside_the_summary() {
    let history = [
        user("first"),
        answer(&"a".repeat(76_000)),
        user("second"),
        answer(&"b".repeat(22_000)),
    ];
    let (plan, input) = plan(&history, 32_000).unwrap();
    assert!(!input.includes_recent);
    assert_eq!(&input.messages[..2], &history[..2]);
    assert!(
        plan.finish(&"s".repeat(92_000), "live", input.includes_recent)
            .is_err()
    );
}

#[test]
fn severe_compaction_keeps_the_latest_exchange_and_reports_omissions() {
    let mut messages = vec![];
    for n in 0..30 {
        messages.push(user(&format!("task {n}: {}", "detail ".repeat(400))));
        messages.push(answer(&"log".repeat(600)));
    }
    messages.push(user("Correction: report only."));
    messages.push(answer(&"final log".repeat(9000)));
    let (plan, input) = plan(&messages, 16_000).unwrap();
    let body = input.messages[0].model_text();
    assert!(!body.contains("task 0:"));
    assert!(body.contains("omitted") && body.contains("Correction: report only."));
    let installed = plan
        .finish("Report only.", "live", input.includes_recent)
        .unwrap();
    assert!(installed.estimate.tokens < 16_000);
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
    let (plan, input) = plan(&history, 32_000).unwrap();
    let checkpoint = plan
        .finish("continue", "live", input.includes_recent)
        .unwrap();
    assert!(boundary(&checkpoint.window).is_none());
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
