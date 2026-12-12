use serde_json::{Value, json};
use tokio::sync::mpsc;

use super::{Output, stdin_lines};
use crate::{
    agent::{self, Event, Session},
    history::NotificationKind,
    provider::Delta,
    signals::Terminations,
    tool::Status,
};

#[derive(serde::Deserialize)]
#[serde(tag = "type", rename_all = "snake_case", deny_unknown_fields)]
enum Request {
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

type Lines = Option<mpsc::Receiver<Result<String, String>>>;

struct Writer {
    output: Output,
    message: String,
    response_start: usize,
}

impl Output {
    fn emit(&self, mut event: Value, kind: &str) {
        event["type"] = kind.into();
        self.write(&format!("{event}\n"));
    }
}

impl Writer {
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
                let code = serde_json::from_str::<Value>(call.arguments.wire())
                    .ok()
                    .and_then(|arguments| arguments.get("code").cloned());
                self.output
                    .emit(json!({"id": call.id, "code": code}), "tool_started");
            }
            Event::ToolFinished {
                call,
                output,
                elapsed,
            } => self.output.emit(
                json!({
                    "id": call.id,
                    "cell": output.cell,
                    "ok": output.status == Status::Succeeded,
                    "output": output.text,
                    "jobs_started": output.jobs,
                    "elapsed_ms": u64::try_from(elapsed.as_millis()).unwrap_or(u64::MAX),
                }),
                "tool_finished",
            ),
            Event::Notification(notification) => {
                let mut event = serde_json::to_value(&notification.kind).unwrap_or_default();
                let kind = match notification.kind {
                    NotificationKind::Recovery => "recovery",
                    NotificationKind::JobLost { .. } => "job_lost",
                    NotificationKind::JobDetached { .. } => "job_detached",
                    NotificationKind::JobFinished { .. } => "job_finished",
                    NotificationKind::JobMatched { .. } => "job_matched",
                    NotificationKind::JobCommandExited { .. } => "job_command_exited",
                };
                if let Some(fields) = event.as_object_mut() {
                    fields.remove("kind");
                    fields.remove("capture");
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
            Event::Compacted { report, .. } => {
                self.output.emit(json!({"report": report}), "compacted")
            }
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

enum Work {
    Turn(agent::Input),
    Wake,
    Compact,
}

enum Ended {
    Done(Result<(), agent::Error>),
    Interrupted,
    Stop,
}

pub(super) async fn session(
    session: &mut Session,
    id: &str,
    terminations: &mut Terminations,
) -> Result<(), String> {
    session.prewarm(|_: crate::agent::Event<'_>| {}).await;
    let output = Output::default();
    let mut writer = Writer {
        output: output.clone(),
        message: String::new(),
        response_start: 0,
    };
    let settings = session.settings();
    output.emit(
        json!({
            "id": id,
            "provider": settings.provider.name(),
            "model": settings.model,
            "effort": settings.reasoning_effort,
            "cwd": session.tool_context().cwd,
        }),
        "session",
    );
    let inbox = session.inbox();
    let mut lines: Lines = Some(stdin_lines()?);
    while lines.is_some() {
        let work = if let Some(input) = inbox.pop() {
            Work::Turn(input)
        } else {
            tokio::select! {
                line = next(&mut lines) => match line? {
                    Some(Request::User { text, parts }) => match user(text, parts) {
                        Ok(input) => Work::Turn(input),
                        Err(error) => {
                            output.emit(json!({"request": "user", "error": error}), "request_rejected");
                            continue;
                        }
                    },
                    Some(Request::Compact) => Work::Compact,
                    Some(Request::Interrupt) | None => continue,
                },
                () = session.jobs_ready(), if session.has_jobs() => Work::Wake,
                _ = terminations.requested() => return Ok(()),
                error = output.failed() => return Err(error),
            }
        };
        let cause = match work {
            Work::Turn(_) => "user",
            Work::Wake => "job",
            Work::Compact => "compact",
        };
        output.emit(json!({"cause": cause}), "turn_started");
        writer.message.clear();
        writer.response_start = 0;
        let ended = {
            let report = |event: Event<'_>| writer.event(event);
            let turn = async {
                match work {
                    Work::Turn(input) => session.turn(input, report).await,
                    Work::Wake => session.wake(report).await,
                    Work::Compact => session.compact(report).await,
                }
            };
            tokio::pin!(turn);
            loop {
                tokio::select! {
                    result = &mut turn => break Ended::Done(result),
                    line = next(&mut lines), if lines.is_some() => match line {
                        Ok(Some(Request::User { text, parts })) => {
                            let result = user(text, parts).and_then(|input| {
                                inbox.push(input).map_err(|_| agent::INPUT_FULL.to_owned())
                            });
                            if let Err(error) = result {
                                output.emit(json!({"request": "user", "error": error}), "request_rejected");
                            }
                        }
                        Ok(Some(Request::Interrupt)) => break Ended::Interrupted,
                        Ok(Some(Request::Compact)) => output.emit(
                            json!({"request": "compact", "error": "a turn is running; retry after turn_done"}),
                            "request_rejected",
                        ),
                        Ok(None) => break Ended::Stop,
                        Err(error) => return Err(error),
                    },
                    _ = terminations.requested() => break Ended::Stop,
                    error = output.failed() => return Err(error),
                }
            }
        };
        if matches!(ended, Ended::Interrupted) {
            for _ in inbox.take() {
                output.emit(
                    json!({"request": "user", "error": "interrupted"}),
                    "request_rejected",
                );
            }
        }
        let (status, error) = match &ended {
            Ended::Done(Ok(())) => ("completed", None),
            Ended::Done(Err(error)) => ("failed", Some(error.to_string())),
            Ended::Interrupted | Ended::Stop => ("interrupted", None),
        };
        output.emit(
            json!({
                "status": status,
                "error": error,
                "message": writer.message,
                "jobs_running": session.jobs().running_ids(),
            }),
            "turn_done",
        );
        if let Some(error) = output.failure() {
            return Err(error);
        }
        if matches!(ended, Ended::Stop) {
            return Ok(());
        }
    }
    output.failure().map_or(Ok(()), Err)
}

async fn next(lines: &mut Lines) -> Result<Option<Request>, String> {
    let Some(receiver) = lines else {
        return std::future::pending().await;
    };
    loop {
        let Some(line) = receiver.recv().await.transpose()? else {
            *lines = None;
            return Ok(None);
        };
        if line.trim().is_empty() {
            continue;
        }
        return serde_json::from_str(&line)
            .map(Some)
            .map_err(|error| format!("invalid input line: {error}"));
    }
}
