use std::sync::Arc;

use serde_json::Value;

use super::{Error, Event, Reporter, Session};
use crate::{
    approval::Mode,
    history::{Message, ToolCall, ToolResult},
    tool::{self, Output},
};

enum AfterCall {
    Continue,
    YieldSwarm,
    Stop,
}

impl Session {
    pub(super) async fn run_calls(
        &mut self,
        require_receipts: bool,
        on_event: &mut dyn Reporter,
    ) -> Result<bool, Error> {
        let settings = self.routing.settings();
        let route = settings.provider.media_route(&settings.model);
        let mut stopped = false;
        let mut yield_swarm = false;
        while (!require_receipts || self.journal.recording_warning().is_none())
            && let Some(call) = self.journal.dispatch()
        {
            match self.run_call(call, route, stopped, on_event).await {
                Ok(AfterCall::Stop) => stopped = true,
                Ok(AfterCall::YieldSwarm) => yield_swarm = true,
                Ok(AfterCall::Continue) => {}
                Err(error) => {
                    let skipped = self
                        .journal
                        .unstarted(&crate::xml::line("not-run", format!("{error}")));
                    if !skipped.is_empty() {
                        self.publish(skipped, None, on_event).await;
                    }
                    return Err(error);
                }
            }
        }
        if self.journal.calls_pending() {
            let skipped = self
                .journal
                .unstarted("<not-run>recording stopped during this group of calls</not-run>");
            self.publish(skipped, None, on_event).await;
        }
        if stopped {
            self.wakes_paused = true;
            return Err(Error::NotApproved);
        }
        Ok(yield_swarm)
    }

    async fn run_call(
        &mut self,
        call: ToolCall,
        route: [u8; 32],
        stopped: bool,
        on_event: &mut dyn Reporter,
    ) -> Result<AfterCall, Error> {
        on_event.check()?;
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
        on_event.check()?;
        let (mut output, stop) = {
            let execute = self.execute(&call, &live, stopped, on_event);
            if let Some(cancellation) = cancellation {
                tokio::select! {
                    biased;
                    () = cancellation.cancelled() => (Output::error("<session>tool request cancelled by Claude Code; earlier effects may remain</session>".into()), false),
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
            attachment.label = format!(
                "<media call=\"{}\" ref=\"bart.media[{}]\">{}</media>",
                crate::xml::attr(&call.id),
                attachment.number,
                attachment.label
            );
        }
        live.result(&output.text);
        live.finish(output.status);
        output.activities = live.activities();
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
        let mut messages = Vec::with_capacity(1 + attachments.len());
        messages.push(Message::ToolResult(Arc::clone(&result)));
        messages.extend(attachments.into_iter().map(Message::Media));
        self.publish(messages, Some(call), on_event).await;
        on_event.flush().await;
        on_event.check()?;
        self.routing.transport.answer(&result).await?;
        Ok(if stop {
            AfterCall::Stop
        } else if output.yield_swarm && !result.is_error {
            AfterCall::YieldSwarm
        } else {
            AfterCall::Continue
        })
    }

    async fn execute(
        &mut self,
        call: &ToolCall,
        live: &tool::Run,
        stopped: bool,
        on_event: &mut dyn Reporter,
    ) -> (Output, bool) {
        if let Err(error) = Self::check_history_size(self.journal.bytes()) {
            return (
                Output::error(crate::xml::line("not-run", format!("{error}"))),
                false,
            );
        }
        if stopped {
            return (
                Output::error("<not-run>an earlier review stopped this turn</not-run>".into()),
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
            || (self.interactive_approvals && call.name == "python");
        let mut report = ReviewReporter { reporter: on_event };
        let mut gate = crate::approval::Gate {
            client: &self.routing.client,
            services: &self.routing.services,
            state: &mut self.reviewer,
            record: &mut self.journal,
            interactive: self.interactive_approvals,
            report: &mut report,
            stopped: false,
            preferences: &self.context.preferences,
        };
        let output = tool::run(call, &self.context, live, needs_gate.then_some(&mut gate)).await;
        (output, gate.stopped)
    }
}

struct ReviewReporter<'a> {
    reporter: &'a mut dyn Reporter,
}
impl crate::approval::Report for ReviewReporter<'_> {
    fn failed(&self) -> bool {
        self.reporter.failed()
    }

    fn notice(&mut self, notice: crate::approval::Notice<'_>) {
        self.reporter.event(match notice {
            crate::approval::Notice::Review(review) => Event::Review(review),
            crate::approval::Notice::Ask(answer) => Event::Approval(answer),
            crate::approval::Notice::RecordingStopped(reason) => Event::RecordingStopped(reason),
        });
    }
    fn flush(&mut self) -> futures_util::future::BoxFuture<'_, ()> {
        self.reporter.flush()
    }
}
