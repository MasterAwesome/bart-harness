use std::{path::Path, time::Duration};

use serde_json::json;

use super::*;
use crate::{
    approval::Mode,
    history::{
        Assistant, Content, InlineMedia, JobOutcome, Notification, NotificationKind, Part,
        ToolCall, ToolResult, checkpoint_summary,
    },
    preferences::{Change, Current},
    provider::{Delta, Provider},
    tool::{Confinement, test_support::TempDir},
};

mod admission;
mod approval;
mod compaction;
mod delegation;
mod lifecycle;
mod limits;
mod recovery;
mod routing;
mod stream;
mod swarm;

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
    let services = Services::new(dir.join("auth.json"));
    let mut session = Session::new_ephemeral(
        Client::new(),
        services,
        settings,
        Current::default(),
        context,
        "k".into(),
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

fn user_messages(request: &serde_json::Value) -> Vec<String> {
    request["messages"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|message| message["role"] == "user")
        .filter_map(|message| message["content"].as_str().map(str::to_owned))
        .collect()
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

async fn authenticate_codex(session: &Session) {
    let credential = serde_json::from_value(json!({"type":"chatgpt", "access":"local-test-access", "refresh":"local-test-refresh", "expires_at":i64::MAX, "account_id":"local-test-account", "residency":null, "installation_id":"5b0f3c1e-7a2d-4e8b-9c61-2f4d8a7e9b13"})).unwrap();
    session
        .routing
        .services
        .store()
        .update(async |credentials| {
            credentials.providers.insert("chatgpt".into(), credential);
            Ok(())
        })
        .await
        .unwrap();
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

fn delegation_runtime(dir: &TempDir) -> crate::Runtime {
    crate::Runtime::from_services(
        dir.path().into(),
        dir.path().into(),
        Services::new(dir.path().join("auth.json")),
    )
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
