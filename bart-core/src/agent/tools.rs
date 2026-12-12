use std::time::{Duration, Instant};

use serde_json::Value;

use super::{Error, Event, Reporter, ReviewReporter, Session};
use crate::{
    approval::Mode,
    history::{Message, ToolCall, ToolResult},
    tool::{self, Output},
};

pub(super) fn duration_text(elapsed: Duration) -> String {
    let seconds = elapsed.as_secs_f64();
    match elapsed.as_secs() {
        0 => format!("{} ms", elapsed.as_millis()),
        1..=59 => format!("{seconds:.1} s"),
        60..=3599 => format!("{:.1} min", seconds / 60.0),
        3600..=86399 => format!("{:.1} h", seconds / 3600.0),
        _ => format!("{:.1} d", seconds / 86_400.0),
    }
}

impl Session {
    /// Returns whether a review stopped the turn. A provider failure leaves the
    /// remaining calls recorded as not run.
    pub(super) async fn run_calls(
        &mut self,
        calls: &[ToolCall],
        on_event: &mut impl Reporter,
    ) -> Result<bool, Error> {
        let mut stopped = false;
        let settings = self.routing.settings();
        let route = settings.provider.media_route(&settings.model);
        let mut media = Vec::new();
        let mut failed = None;
        for (index, call) in calls.iter().enumerate() {
            let cancellation = match self.routing.transport.admit(call).await {
                Ok(cancellation) => cancellation,
                Err(error) => {
                    self.not_run(&calls[index..], &error, on_event).await;
                    failed = Some(error);
                    break;
                }
            };
            let pending: usize = media.iter().map(crate::history::Media::history_len).sum();
            let full = Self::check_history_size(self.journal.bytes().saturating_add(pending)).err();
            let code = call.arguments.get("code").and_then(Value::as_str);
            let mut live = self
                .context
                .live
                .start(&call.name, code.unwrap_or_default(), None);
            on_event.event(Event::ToolStarted {
                call,
                live: live.id(),
            });
            on_event.flush().await;
            let started = Instant::now();
            let mut output = {
                let execute = async {
                    if let Some(error) = full {
                        Output::error(bart!(NotRun, "{error}"))
                    } else if stopped {
                        Output::error(
                            bart!(const NotRun, "an earlier review stopped this turn").into(),
                        )
                    } else if self
                        .routing
                        .preferences()
                        .effective
                        .permissions
                        .approval
                        .mode()
                        != Mode::None
                        || self.context.confinement().jailed()
                        || (self.interactive && call.name == "python")
                    {
                        let (output, stop) = self.reviewed_call(call, &live, on_event).await;
                        stopped = stop;
                        output
                    } else {
                        tool::run(call, &self.context, &live, None).await
                    }
                };
                if let Some(cancellation) = cancellation {
                    tokio::select! {
                        biased;
                        () = cancellation.cancelled() => Output::error(bart!(const Session, "tool request cancelled by Claude Code; earlier effects may remain").into()),
                        output = execute => output,
                    }
                } else {
                    execute.await
                }
            };
            for mut attachment in tool::deliver(&mut output, &self.context).await {
                attachment.route = Some(route);
                attachment.call_id = Some(call.id.clone());
                attachment.label = format!("[Tool result {}] {}", call.id, attachment.label);
                media.push(attachment);
            }
            live.result(&output.text);
            live.finish(output.status);
            output.activities = live.activities();
            let elapsed = started.elapsed();
            on_event.event(Event::ToolFinished {
                call,
                output: &output,
                elapsed,
            });
            if output.cell.is_some() {
                output.text.push_str("\n\n");
                output
                    .text
                    .push_str(&bart!(Cell, "{}", duration_text(elapsed)));
            }
            let result = ToolResult {
                diffs: std::mem::take(&mut output.diffs),
                activities: std::mem::take(&mut output.activities),
                call_id: call.id.clone(),
                is_error: output.is_error(),
                output: output.text.into(),
                jobs: output.jobs,
                waited_jobs: output.waited_jobs,
                saved: output.saved,
                cell: output.cell,
                notes: output.notes,
            };
            self.push(Message::ToolResult(result.clone()), on_event)
                .await;
            on_event.flush().await;
            if let Err(error) = self.routing.transport.answer(&result).await {
                self.not_run(&calls[index + 1..], &error, on_event).await;
                failed = Some(error);
                break;
            }
        }
        for image in media {
            self.push(Message::Media(image), on_event).await;
        }
        self.report_jobs(on_event).await;
        failed.map_or(Ok(stopped), |error| Err(Error::Model(error)))
    }

    async fn not_run(
        &mut self,
        calls: &[ToolCall],
        error: &crate::provider::Error,
        on_event: &mut impl Reporter,
    ) {
        for call in calls {
            let result = ToolResult {
                diffs: Vec::new(),
                activities: crate::tool::Activities::default(),
                call_id: call.id.clone(),
                is_error: true,
                output: bart!(NotRun, "{error}").into(),
                jobs: Vec::new(),
                waited_jobs: Vec::new(),
                saved: None,
                cell: None,
                notes: String::new(),
            };
            self.push(Message::ToolResult(result), on_event).await;
        }
    }

    async fn reviewed_call(
        &mut self,
        call: &ToolCall,
        live: &tool::Run,
        on_event: &mut impl Reporter,
    ) -> (Output, bool) {
        let mut report = ReviewReporter { reporter: on_event };
        let mut gate = crate::approval::Gate {
            client: &self.routing.client,
            store: &self.routing.store,
            state: &mut self.reviewer,
            record: &mut self.journal,
            interactive: self.interactive,
            report: &mut report,
            stopped: false,
            approval: &self.routing.preferences().effective.permissions.approval,
        };
        let output = Box::pin(tool::run(call, &self.context, live, Some(&mut gate))).await;
        (output, gate.stopped)
    }
}
