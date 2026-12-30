use std::sync::Arc;

use super::{ContextBudget, Error, Event, Reporter, Session, handoff};
use crate::{
    conversation::{Anchor, Estimate, ModelContext},
    history::{Content, Message, estimated_tokens},
};
use crate::{history::checkpoint_summary, tool};

pub(super) const RESERVE: u64 = 16_000;
const MEDIA_TOKENS: u64 = 2600;

pub(super) fn share(tokens: u64, percent: u8) -> u64 {
    let percent = u64::from(percent);
    (tokens / 100) * percent + (tokens % 100) * percent / 100
}

pub(super) fn threshold(window: u64, percent: crate::preferences::CompactionThreshold) -> u64 {
    match percent.percent() {
        Some(n) => share(window, n),
        None => window - share(window, 15).max(RESERVE.min(window / 4)),
    }
}

pub(super) fn estimate(message: &Message) -> u64 {
    match message {
        Message::Media(_) => MEDIA_TOKENS,
        Message::Checkpoint(c) => c.estimated_tokens(),
        Message::UserSource(_)
        | Message::Instruction(_)
        | Message::Swarm(_)
        | Message::Skill(_)
        | Message::Notification(_) => {
            estimated_tokens(crate::history::encoded_len(&message.model_text()))
        }
        Message::ToolResult(result) => {
            estimated_tokens(crate::history::encoded_len(&result.output)) + 32
        }
        Message::Assistant(assistant) => {
            let reported = assistant.usage.and_then(|usage| usage.reasoning_tokens);
            let mut reasoning = None;
            let mut total = 0u64;
            for part in &assistant.parts {
                if part.replay_media().is_some() {
                    total = total.saturating_add(MEDIA_TOKENS);
                }
                let len = crate::history::encoded_len(&part.content)
                    .max(part.replay.as_ref().map_or(0, crate::history::encoded_len));
                if matches!(part.content, Content::Reasoning(_))
                    && part.replay.is_some()
                    && let Some(tokens) = reported
                {
                    reasoning = Some(tokens);
                } else {
                    total = total.saturating_add(estimated_tokens(len));
                }
            }
            total.saturating_add(reasoning.unwrap_or(0))
        }
        Message::User(_) => estimated_tokens(crate::history::encoded_len(message)),
    }
}

pub(super) fn base(instructions: &str) -> u64 {
    estimated_tokens(instructions.len()) + 2048
}

pub(super) fn appended(total: &mut u64, messages: &[Message]) {
    for message in messages {
        if let Some(usage) = message.context_usage() {
            *total = usage.input_tokens.saturating_add(usage.output_tokens);
        } else {
            *total = total.saturating_add(estimate(message));
        }
    }
}

pub(super) fn tokens(context: ModelContext<'_>, instructions: &str) -> u64 {
    let (anchor, from) = match context.anchor() {
        Anchor::Reported { after, usage } => (
            usage.input_tokens.saturating_add(usage.output_tokens),
            after,
        ),
        Anchor::Checkpoint(estimate) => (estimate.tokens, estimate.messages),
        Anchor::Unmeasured => (base(instructions), 0),
    };
    context.messages()[from..]
        .iter()
        .chain(context.adjustments())
        .fold(anchor, |total, message| {
            total.saturating_add(estimate(message))
        })
}

pub(super) struct Reduced {
    pub(super) window: Vec<Message>,
    pub(super) estimate: Estimate,
}

#[derive(Default)]
pub(super) struct CompactionGate {
    cooldown: Option<(u64, u64)>,
}

impl CompactionGate {
    pub(super) fn should_trigger(
        &self,
        messages: &[Message],
        tokens: u64,
        budget: ContextBudget,
    ) -> bool {
        if tokens < budget.compaction_threshold() {
            return false;
        }
        let rearm_step = (budget.window() / 10).clamp(1, 16_000);
        let deferred = tokens < budget.window()
            && self.cooldown.is_some_and(|(at, window)| {
                window == budget.window() && tokens >= at && tokens < at.saturating_add(rearm_step)
            });
        if deferred {
            return false;
        }
        handoff::boundary(messages).is_some()
    }

    pub(super) fn defer(&mut self, tokens: u64, budget: ContextBudget) {
        self.cooldown = Some((tokens, budget.window()));
    }

    fn after_compaction(&mut self, post_tokens: u64, budget: ContextBudget) {
        self.cooldown = (post_tokens >= budget.compaction_threshold())
            .then_some((post_tokens, budget.window()));
    }
}

impl Session {
    pub async fn compact(&mut self, mut on_event: impl Reporter) -> Result<(), Error> {
        self.compact_with(&mut on_event, false).await
    }

    pub(super) fn host_snapshot(&self) -> String {
        let mut text = self.context.python_snapshot();
        if let Some(jobs) = self.context.jobs.inventory() {
            text.push('\n');
            text.push_str(&jobs);
        }
        text
    }

    pub(super) async fn compact_with(
        &mut self,
        on_event: &mut dyn Reporter,
        overflow: bool,
    ) -> Result<(), Error> {
        on_event.check()?;
        Self::check_history_size(self.journal.bytes())?;
        on_event.event(Event::Compacting);
        on_event.flush().await;
        self.settle_recording_with(on_event).await;
        on_event.check()?;
        self.refresh_model(on_event).await;
        on_event.check()?;
        self.refresh_instructions();
        let budget = self.routing.context_budget()?;
        let context = self.route_context();
        let before = tokens(context, self.instructions.as_str());
        if self.journal.calls_pending()
            || handoff::continuing(context.messages())
            || handoff::boundary(context.messages()).is_none()
        {
            if overflow {
                return Err(Error::Context("context overflow with no completed work to remove; rewind or start a scoped session".into()));
            }
            on_event.event(Event::CompactionNoop);
            return Ok(());
        }
        let use_local_estimate =
            overflow || matches!(context.anchor(), crate::conversation::Anchor::Unmeasured);
        let history = Arc::clone(context.shared());
        let original = Arc::clone(context.original);
        let measurements: Vec<_> = context.measurements().collect();
        let instructions = self.instructions.as_str().to_owned();
        let definitions = tool::definitions(&self.context);
        let max_output_tokens = self
            .routing
            .cached()
            .and_then(|model| model.max_output_tokens);
        let artifacts = self.context.artifacts();
        let (plan, input, definitions) = tokio::task::spawn_blocking(move || {
            let archive_error =
                |error| Error::Context(format!("cannot preserve original history: {error}"));
            let archive = artifacts.reserve_history().map_err(archive_error)?;
            let (plan, input) = handoff::Plan::prepare(handoff::PlanInput {
                history: Arc::clone(&history),
                original: &original,
                measurements: &measurements,
                max_output_tokens,
                instructions: &instructions,
                archive: archive.number,
                overflow,
                before: (!use_local_estimate).then_some(before),
                definitions: &definitions,
                budget,
            })?;
            let bytes = serde_json::to_vec(&*history)
                .map_err(std::io::Error::other)
                .map_err(archive_error)?;
            archive.save(&bytes).map_err(archive_error)?;
            Ok::<_, Error>((plan, input, definitions))
        })
        .await
        .map_err(|_| Error::Context("unable to prepare checkpoint; context retained".into()))??;
        let before = plan.before;
        let Reduced { window, estimate } =
            handoff::summarize(self, plan, input, &definitions, on_event).await?;
        let report = format!(
            "Compacted context: ~{before} → ~{} tokens.",
            estimate.tokens
        );
        self.compaction.after_compaction(estimate.tokens, budget);
        self.journal.checkpoint(window, estimate).await;
        self.rebase_context();
        on_event.event(Event::Accounting(self.accounting()));
        self.settle_recording_with(on_event).await;
        on_event.event(Event::Compacted {
            report: &report,
            summary: checkpoint_summary(self.journal.model_context().messages())
                .unwrap_or_default(),
        });
        Ok(())
    }
}

#[cfg(test)]
mod tests;
