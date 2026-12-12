use std::{
    sync::Arc,
    time::{Duration, Instant},
};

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

pub(super) struct Receipt {
    call: ToolCall,
    result: Arc<ToolResult>,
    displayed: usize,
    elapsed: Duration,
}

impl Receipt {
    pub(super) fn event(&self) -> Event<'_> {
        Event::ToolFinished {
            call: &self.call,
            result: &self.result,
            text: &self.result.output[..self.displayed],
            elapsed: self.elapsed,
        }
    }
}

impl Session {
    pub(super) async fn run_calls(
        &mut self,
        require_receipts: bool,
        on_event: &mut impl Reporter,
    ) -> Result<(), Error> {
        let settings = self.routing.settings();
        let route = settings.provider.media_route(&settings.model);
        let mut stopped = false;
        while (!require_receipts || self.journal.recording_warning().is_none())
            && let Some(call) = self.journal.dispatch()
        {
            match self.run_call(call, route, stopped, on_event).await {
                Ok(stop) => stopped |= stop,
                Err(error) => {
                    let skipped = self.journal.unstarted(&bart!(NotRun, "{error}"));
                    if !skipped.is_empty() {
                        self.publish(skipped, None, on_event).await;
                    }
                    self.report_jobs(on_event).await;
                    return Err(Error::Model(error));
                }
            }
        }
        if self.journal.calls_pending() {
            let skipped = self
                .journal
                .unstarted(bart!(const NotRun, "recording stopped during this group of calls"));
            self.publish(skipped, None, on_event).await;
        }
        self.report_jobs(on_event).await;
        if stopped {
            self.wakes_paused = true;
            return Err(Error::NotApproved);
        }
        Ok(())
    }

    async fn run_call(
        &mut self,
        call: ToolCall,
        route: [u8; 32],
        stopped: bool,
        on_event: &mut impl Reporter,
    ) -> Result<bool, crate::provider::Error> {
        let cancellation = self.routing.transport.admit(&call).await?;
        let code = call.arguments.get("code").and_then(Value::as_str);
        let mut live = self
            .context
            .live
            .start(&call.name, code.unwrap_or_default(), None);
        on_event.event(Event::ToolStarted {
            call: &call,
            live: live.id(),
        });
        on_event.flush().await;
        let started = Instant::now();
        let (mut output, stop) = {
            let execute = self.execute(&call, &live, stopped, on_event);
            if let Some(cancellation) = cancellation {
                tokio::select! {
                    biased;
                    () = cancellation.cancelled() => (Output::error(bart!(const Session, "tool request cancelled by Claude Code; earlier effects may remain").into()), false),
                    result = execute => result,
                }
            } else {
                execute.await
            }
        };
        let mut attachments = tool::deliver(&mut output, &self.context).await;
        for attachment in &mut attachments {
            attachment.route = Some(route);
            attachment.call_id = Some(call.id.clone());
            attachment.label = format!("[Tool result {}] {}", call.id, attachment.label);
        }
        live.result(&output.text);
        live.finish(output.status);
        output.activities = live.activities();
        let elapsed = started.elapsed();
        let displayed = output.text.len();
        if output.cell.is_some() {
            output.text.push_str("\n\n");
            output
                .text
                .push_str(&bart!(Cell, "{}", duration_text(elapsed)));
        }
        for file in &mut output.generated {
            file.call_id = Some(call.id.clone());
        }
        let result = Arc::new(ToolResult {
            call_id: call.id.clone(),
            is_error: output.is_error(),
            generated: output.generated,
            diffs: output.diffs,
            activities: output.activities,
            output: output.text.into(),
            jobs: output.jobs,
            waited_jobs: output.waited_jobs,
            saved: output.saved,
            cell: output.cell,
            notes: output.notes,
        });
        let completed = Receipt {
            call,
            result: Arc::clone(&result),
            displayed,
            elapsed,
        };
        let mut messages = Vec::with_capacity(1 + attachments.len());
        messages.push(Message::ToolResult(Arc::clone(&result)));
        messages.extend(attachments.into_iter().map(Message::Media));
        self.publish(messages, Some(completed), on_event).await;
        on_event.flush().await;
        self.routing.transport.answer(&result).await?;
        Ok(stop)
    }

    async fn execute(
        &mut self,
        call: &ToolCall,
        live: &tool::Run,
        stopped: bool,
        on_event: &mut impl Reporter,
    ) -> (Output, bool) {
        if let Err(error) = Self::check_history_size(self.journal.bytes()) {
            return (Output::error(bart!(NotRun, "{error}")), false);
        }
        if stopped {
            return (
                Output::error(bart!(const NotRun, "an earlier review stopped this turn").into()),
                false,
            );
        }
        let needs_gate = self
            .routing
            .preferences()
            .effective
            .permissions
            .approval
            .mode()
            != Mode::None
            || self.context.confinement().jailed()
            || (self.interactive && call.name == "python");
        let mut report = ReviewReporter { reporter: on_event };
        let mut gate = crate::approval::Gate {
            client: &self.routing.client,
            store: &self.routing.store,
            state: &mut self.reviewer,
            record: &mut self.journal,
            interactive: self.interactive,
            report: &mut report,
            stopped: false,
            preferences: &self.context.preferences,
        };
        let output = tool::run(call, &self.context, live, needs_gate.then_some(&mut gate)).await;
        (output, gate.stopped)
    }
}
