use bart_core::session::{self, Request, Script, Update};
use serde_json::{Value, json};
use tokio::sync::mpsc;

use super::{Output, stdin_lines};
use crate::{
    agent::{self, Event, Session},
    history::NotificationKind,
    provider::Delta,
    signals::Terminations,
};

#[derive(serde::Deserialize)]
#[serde(tag = "type", rename_all = "snake_case", deny_unknown_fields)]
enum Line {
    User {
        #[serde(default)]
        text: String,
        #[serde(default)]
        parts: Vec<Part>,
    },
    Interrupt,
    Compact,
}

#[derive(serde::Deserialize)]
#[serde(untagged, deny_unknown_fields)]
enum Part {
    Text { text: String },
    File { path: std::path::PathBuf },
}

fn user(text: String, parts: Vec<Part>) -> Result<agent::Input, String> {
    let mut input = agent::Input::from(text);
    for part in parts {
        match part {
            Part::Text { text } => input.text.push_str(&text),
            Part::File { path } => input.attach(&path)?,
        }
    }
    if input.text.trim().is_empty() {
        return Err("a user message requires text or an attachment".into());
    }
    Ok(input)
}

struct Reader<'a> {
    lines: mpsc::Receiver<Result<String, String>>,
    terminations: &'a mut Terminations,
    output: &'a Output,
}

struct Writer<'a> {
    output: &'a Output,
    message: String,
    response_start: usize,
}

impl Output {
    fn rejected(&self, request: session::Cause, error: &str) {
        self.emit(
            json!({"request": request, "error": error}),
            "request_rejected",
        );
    }

    fn emit(&self, mut event: Value, kind: &str) {
        event["type"] = kind.into();
        self.write(&format!("{event}\n"));
    }
}

impl Writer<'_> {
    fn update(&mut self, event: Update<'_>) -> Result<(), String> {
        match event {
            Update::Started(cause) => {
                self.message.clear();
                self.response_start = 0;
                self.output.emit(json!({"cause": cause}), "turn_started");
            }
            Update::Event(event) => self.event(event),
            Update::Done {
                outcome,
                jobs_running,
                agents_active,
            } => {
                let (status, error) = match outcome {
                    session::Completion::Completed => ("completed", None),
                    session::Completion::Interrupted => ("interrupted", None),
                    session::Completion::Failed(error) => ("failed", Some(error.to_string())),
                };
                self.output.emit(
                    json!({
                        "status": status,
                        "error": error,
                        "message": self.message,
                        "jobs_running": jobs_running,
                        "agents_active": agents_active,
                    }),
                    "turn_done",
                );
            }
        }
        self.output.failure().map_or(Ok(()), Err)
    }

    fn event(&mut self, event: Event<'_>) {
        match event {
            Event::Delta(Delta::Text(text)) => {
                self.message.push_str(text);
                self.output.emit(json!({"delta": text}), "text");
            }
            Event::Delta(Delta::Reasoning(text)) => {
                self.output.emit(json!({"delta": text}), "reasoning")
            }
            Event::ToolStarted { call, .. } => {
                self.message.clear();
                self.response_start = 0;
                let code = call.arguments.get("code");
                self.output
                    .emit(json!({"id": call.id, "code": code}), "tool_started");
            }
            Event::ToolFinished { call, result } => self.output.emit(
                json!({
                    "id": call.id,
                    "cell": result.cell,
                    "ok": !result.is_error,
                    "output": result.output,
                    "jobs_started": result.jobs,
                }),
                "tool_finished",
            ),
            Event::Notification(notification) => {
                let (kind, mut event) = match &notification.kind {
                    NotificationKind::Recovery => ("recovery", json!({})),
                    NotificationKind::JobLost { id } => ("job_lost", json!({"id": id})),
                    NotificationKind::JobDetached { id } => ("job_detached", json!({"id": id})),
                    NotificationKind::JobMatched { id } => ("job_matched", json!({"id": id})),
                    NotificationKind::JobFinished {
                        id,
                        outcome,
                        command,
                        ..
                    } => (
                        "job_finished",
                        json!({"id": id, "outcome": outcome, "command": command}),
                    ),
                    NotificationKind::JobCommandExited {
                        id,
                        outcome,
                        command,
                    } => (
                        "job_command_exited",
                        json!({"id": id, "outcome": outcome, "command": command}),
                    ),
                    NotificationKind::Swarm { sender, .. } => ("swarm", json!({"sender": sender})),
                    NotificationKind::AgentEvent {
                        generation,
                        name,
                        task_id,
                        state,
                        oneoff,
                        ..
                    } => {
                        let mut fields = json!({
                            "generation": generation, "name": name, "task_id": task_id, "state": state,
                        });
                        if *oneoff {
                            fields["oneoff"] = true.into();
                        }
                        ("agent_event", fields)
                    }
                };
                if let NotificationKind::Swarm { woke, usage, .. }
                | NotificationKind::AgentEvent { woke, usage, .. } = &notification.kind
                {
                    if *woke {
                        event["woke"] = true.into();
                    }
                    if let Some(usage) = usage {
                        event["usage"] = json!(usage);
                    }
                }
                event["text"] = (&*notification.text).into();
                self.output.emit(event, kind);
            }
            Event::Responded(usage) => {
                self.response_start = self.message.len();
                if let Some(usage) = usage {
                    self.output
                        .emit(serde_json::to_value(usage).unwrap_or_default(), "usage");
                }
            }
            Event::Steered(input) => self.output.emit(json!({"text": input.text}), "steered"),
            Event::Media(file) => self.output.emit(
                json!({
                    "path": file.path,
                    "id": file.number,
                    "mime": file.media_type,
                    "bytes": file.byte_len,
                    "call_id": file.call_id,
                }),
                "media",
            ),
            Event::Compacting => self.output.emit(json!({}), "compacting"),
            Event::CompactionNoop => self.output.emit(json!({}), "compaction_noop"),
            Event::Compacted { report, summary } => self
                .output
                .emit(json!({"report": report, "summary": summary}), "compacted"),
            Event::Retrying {
                error,
                delay,
                discarded,
            } => self.retry(error, delay, discarded),
            Event::WaitingForReset { error, delay } => self.retry(error, delay, true),
            Event::RecordingStopped(reason) => self.output.emit(json!({"text": reason}), "warning"),
            _ => {}
        }
    }

    fn retry(
        &mut self,
        error: &crate::provider::Error,
        delay: std::time::Duration,
        discarded: bool,
    ) {
        if discarded {
            self.message.truncate(self.response_start);
        }
        self.output.emit(
            json!({"error": error.to_string(), "delay_ms": u64::try_from(delay.as_millis()).unwrap_or(u64::MAX), "discarded": discarded, "message": self.message}),
            "retrying",
        );
    }
}

impl Script for Reader<'_> {
    fn rejected(&mut self, request: session::Cause, reason: &str) -> Result<(), String> {
        self.output.rejected(request, reason);
        self.output.failure().map_or(Ok(()), Err)
    }

    async fn next(&mut self) -> Result<Option<Request>, String> {
        loop {
            let line = tokio::select! {
                biased;
                _ = self.terminations.requested() => return Ok(None),
                error = self.output.failed() => return Err(error),
                line = self.lines.recv() => line.transpose()?,
            };
            let Some(line) = line else {
                return Ok(None);
            };
            if line.trim().is_empty() {
                continue;
            }
            match serde_json::from_str(&line)
                .map_err(|error| format!("invalid input line: {error}"))?
            {
                Line::User { text, parts } => match user(text, parts) {
                    Ok(input) => return Ok(Some(Request::User(input))),
                    Err(error) => self.output.rejected(session::Cause::User, &error),
                },
                Line::Interrupt => return Ok(Some(Request::Interrupt)),
                Line::Compact => return Ok(Some(Request::Compact)),
            }
        }
    }
}

pub(super) async fn session(
    session: &mut Session,
    terminations: &mut Terminations,
) -> Result<(), String> {
    session.prewarm(|_: crate::agent::Event<'_>| {}).await;
    let output = Output::default();
    let settings = session.settings();
    output.emit(
        json!({
            "id": session.id(),
            "provider": settings.provider.name(),
            "model": settings.model,
            "effort": settings.reasoning_effort,
            "cwd": session.cwd(),
        }),
        "session",
    );
    let mut reader = Reader {
        lines: stdin_lines()?,
        terminations,
        output: &output,
    };
    let mut writer = Writer {
        output: &output,
        message: String::new(),
        response_start: 0,
    };
    session::script(session, &mut reader, |update| writer.update(update)).await
}
