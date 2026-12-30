use super::{
    Error, Event, HeldInput, Input, RejectedInput, Reporter, Session, Submission, handoff, prompt,
    request, skills,
};
use crate::{
    history::{Assistant, Message, NotificationKind},
    provider, tool,
};
use std::{sync::Arc, time::Duration};

const WAKE_COALESCING: Duration = Duration::from_millis(500);

impl Session {
    pub async fn turn(
        &mut self,
        input: Input,
        mut report: impl Reporter,
    ) -> Result<&Assistant, Error> {
        let held = match self.inbox.reserve(input) {
            Ok(held) => held,
            Err(RejectedInput { input, reason }) => {
                report.event(Event::InputRejected(&input));
                report.flush().await;
                return Err(Error::Context(reason.to_string()));
            }
        };
        self.run_turn(held, report).await
    }

    pub(crate) async fn run_turn(
        &mut self,
        held: HeldInput,
        mut report: impl Reporter,
    ) -> Result<&Assistant, Error> {
        let on_event: &mut dyn Reporter = &mut report;
        on_event.check()?;
        self.refresh_model(on_event).await;
        on_event.check()?;
        if let Err(error) = self
            .routing
            .validate_effort()
            .and_then(|()| self.routing.context_budget())
        {
            held.reject(on_event).await;
            return Err(error);
        }
        self.recover(on_event).await;
        self.add_input(held, false, on_event).await?;
        on_event.flush().await;
        self.respond(on_event).await
    }
}

impl HeldInput {
    async fn reject(self, on_event: &mut dyn Reporter) {
        let rejected = self.release();
        on_event.event(Event::InputRejected(&rejected));
        on_event.flush().await;
    }
}

impl Session {
    async fn prepare_input(&mut self, input: &Submission) -> Result<Vec<Message>, Error> {
        let modes = self.context.modalities();
        for attachment in &input.media {
            modes
                .require_input(attachment.media_type())
                .map_err(Error::Unsupported)?;
        }
        let mut messages = vec![Message::User(Arc::from(input.text.as_str()))];
        let settings = self.routing.settings();
        let route = settings.provider.media_route(&settings.model);
        for attachment in &input.media {
            let mut file = self
                .context
                .save_media(attachment.clone())
                .await
                .map_err(|error| Error::Context(format!("cannot save media: {error}")))?;
            file.route = Some(route);
            messages.push(Message::Media(file));
        }
        if !skills::swarm_command(&input.text) {
            messages.extend(input.skills.iter().cloned().map(Message::Skill));
        } else if self.context.turn_mode() != tool::TurnMode::Subagent {
            if input.text.trim_end() == "/swarm" {
                return Err(Error::Context("usage: /swarm <prompt>".into()));
            }
            if !self.context.supports_delegation() {
                return Err(Error::Context(
                    "/swarm is only available in interactive sessions".into(),
                ));
            }
            messages.push(Message::Swarm(prompt::SWARM.into()));
        }
        let bytes = messages
            .iter()
            .map(crate::history::message_len)
            .fold(self.journal.bytes(), usize::saturating_add);
        Self::check_history_size(bytes)?;
        Ok(messages)
    }

    pub(super) async fn add_input(
        &mut self,
        held: HeldInput,
        steered: bool,
        on_event: &mut dyn Reporter,
    ) -> Result<(), Error> {
        let mut messages = match self.prepare_input(held.input()).await {
            Ok(prepared) => prepared,
            Err(error) => {
                held.reject(on_event).await;
                return Err(error);
            }
        };
        self.settle_recording_with(on_event).await;
        on_event.check()?;
        if !steered {
            messages.splice(..0, self.take_jobs());
        }
        let appended = self.stage_append(messages);
        let input = held.release();
        for message in appended {
            if let Message::Notification(note) = message {
                on_event.event(Event::Notification(note));
            }
        }
        on_event.event(if steered {
            Event::Steered(&input)
        } else {
            Event::InputAccepted(&input)
        });
        if matches!(appended.last(), Some(Message::Skill(_) | Message::Swarm(_))) {
            for skill in &input.skills {
                on_event.event(Event::SkillAttached(skill));
            }
        }
        drop(input);
        self.wakes_paused = false;
        on_event.event(Event::Accounting(self.accounting()));
        self.settle_recording_with(on_event).await;
        Ok(())
    }

    pub(crate) async fn interrupt(&mut self, mut on_event: impl Reporter) {
        self.wakes_paused = true;
        self.recover(&mut on_event).await;
    }

    #[must_use]
    pub(crate) fn wake_cause(&self) -> crate::session::Cause {
        if self.context.jobs.agent_wake() {
            crate::session::Cause::Agent
        } else {
            crate::session::Cause::Job
        }
    }

    pub(crate) async fn jobs_ready(&self) {
        if self.wakes_paused {
            return std::future::pending().await;
        }
        self.context.jobs.wake_ready().await;
        tokio::time::sleep(WAKE_COALESCING).await;
    }

    pub(crate) async fn wake(&mut self, mut on_event: impl Reporter) -> Result<(), Error> {
        if self.wakes_paused || !self.context.jobs.has_notifications() {
            return Ok(());
        }
        self.recover(&mut on_event).await;
        let mut notes = self.context.jobs.take_notifications();
        if notes.is_empty() {
            return Ok(());
        }
        for note in &mut notes {
            if let NotificationKind::AgentEvent { woke, .. }
            | NotificationKind::Swarm { woke, .. } = &mut note.kind
            {
                *woke = true;
            }
        }
        self.stage_publication(notes.into_iter().map(Message::Notification).collect(), None);
        self.settle_recording_with(&mut on_event).await;
        self.respond(&mut on_event).await.map(|_| ())
    }

    pub(super) fn conversation_request<'a>(
        &'a self,
        tools: &'a [tool::Definition],
    ) -> provider::Request<'a> {
        self.routing.request(
            self.context.modalities(),
            provider::History::Shared(self.journal.model_context().shared()),
            tools,
            self.instructions.as_str(),
            Some(self.cache()),
        )
    }

    pub async fn prewarm(&mut self, mut on_event: impl Reporter) {
        if on_event.failed() {
            return;
        }
        self.routing.resolve_model(&self.context).await;
        if self.routing.validate_effort().is_err() {
            return;
        }
        self.refresh_instructions();
        on_event.event(Event::Accounting(self.accounting()));
        on_event.flush().await;
        if on_event.failed() {
            return;
        }
        let definitions = tool::definitions(&self.context);
        let request = self.conversation_request(&definitions);
        let _ = self
            .routing
            .transport
            .prewarm(&self.routing.client, &self.routing.services, &request)
            .await;
    }

    pub(super) async fn respond(
        &mut self,
        on_event: &mut dyn Reporter,
    ) -> Result<&Assistant, Error> {
        on_event.check()?;
        self.routing.transport.begin_turn().await?;
        let mut recovered = false;
        let reply = loop {
            on_event.check()?;
            self.refresh_model(on_event).await;
            on_event.check()?;
            self.routing.validate_effort()?;
            let continuing = handoff::continuing(self.journal.model_context().messages());
            if !continuing {
                while let Some(held) = self.inbox.next() {
                    self.add_input(held, true, on_event).await?;
                    on_event.check()?;
                }
                if let Some(peer) = self.context.peer.get()
                    && let Some(note) = peer.preview().await
                {
                    self.push(Message::Notification(note), on_event).await;
                }
            }
            self.refresh_instructions();
            Self::check_history_size(self.journal.bytes())?;
            let accounting = self.accounting();
            on_event.event(Event::Accounting(accounting));
            on_event.check()?;
            let budget = self.routing.context_budget()?;
            if !continuing
                && self.compaction.should_trigger(
                    self.journal.model_context().messages(),
                    accounting.context_tokens,
                    budget,
                )
            {
                match self.compact_with(on_event, false).await {
                    Ok(()) => {}
                    Err(Error::Context(_))
                        if !on_event.failed() && accounting.context_tokens < budget.window() =>
                    {
                        self.compaction.defer(accounting.context_tokens, budget);
                        on_event.event(Event::CompactionNoop);
                    }
                    Err(error) => return Err(error),
                }
                on_event.check()?;
                if !self.inbox.is_empty() {
                    continue;
                }
            }
            let definitions = tool::definitions(&self.context);
            self.journal
                .record_prompt(self.instructions.as_str(), &definitions)
                .await;
            let request = self.conversation_request(&definitions);
            on_event.flush().await;
            let assistant = match request::respond(&self.routing, &self.context, &request, on_event)
                .await
            {
                Err(Error::Overflow { error, discarded }) if !recovered && !continuing => {
                    if handoff::boundary(self.journal.model_context().messages()).is_none() {
                        return Err(Error::Context(format!(
                            "{error}; no completed work to remove; rewind or start a scoped session"
                        )));
                    }
                    recovered = true;
                    on_event.event(Event::Retrying {
                        error: &error,
                        delay: Duration::ZERO,
                        discarded,
                    });
                    on_event.check()?;
                    self.compact_with(on_event, true).await?;
                    continue;
                }
                result => result?,
            };
            on_event.event(Event::Responded(assistant.usage));
            let continues = assistant.continues;
            let refused = assistant.refused;
            let multiple = assistant.has_multiple_calls();
            let require_receipts = multiple && self.journal.recording_warning().is_none();
            let at = self.journal.history().len();
            self.push(Message::Assistant(assistant), on_event).await;
            if refused {
                self.wakes_paused = true;
                return Err(Error::Refused);
            }
            if !self.journal.calls_pending() && !continues {
                on_event.check()?;
                if self.inbox.is_empty()
                    && self.context.swarm_active()
                    && let Some(agents) = self.context.agents()
                    && let Some(note) = agents.take_swarm_review().await.map_err(Error::Context)?
                {
                    self.push(Message::Notification(note), on_event).await;
                    continue;
                }
                break at;
            }
            Self::check_history_size(self.journal.bytes())?;
            on_event.flush().await;
            let yield_swarm = self.run_calls(require_receipts, on_event).await?;
            if !continues {
                if yield_swarm
                    && !multiple
                    && self.inbox.is_empty()
                    && self
                        .context
                        .agents()
                        .is_some_and(|agents| agents.swarm_busy())
                    && !self.context.jobs.has_notifications()
                {
                    break at;
                }
                recovered = false;
                self.report_jobs(on_event).await;
            }
        };
        match self.journal.history().get(reply) {
            Some(Message::Assistant(reply)) => Ok(reply),
            _ => Err(Error::Context("missing assistant reply".into())),
        }
    }
}
