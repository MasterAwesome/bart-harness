mod compact;
mod event;
mod fork;
mod handoff;
mod input;
mod journal;
mod open;
mod prompt;
mod publication;
mod request;
mod routing;
mod settings;
mod skills;
pub mod supervisor;
mod tools;
mod turn;
mod view;

pub use crate::conversation::UsageSummary;
pub use event::{Accounting, ContextBudget, Error, Event, Finish, Reporter};
pub use input::{
    Delivery, FULL as INPUT_FULL, Input, InputError, InputId, InputSize, RejectedInput, Submission,
};
pub(crate) use input::{HeldInput, Inbox};
pub use journal::Journal;
pub(crate) use open::Opener;
pub use open::{SessionPlan, SessionSource};
use settings::LiveSettings;
pub use settings::Settings;
pub use skills::{SkillSummary, skill_summaries};
pub use view::View;

use std::sync::Arc;

#[cfg(any(test, feature = "test-support"))]
use crate::runtime::Services;
#[cfg(any(test, feature = "test-support"))]
use reqwest::Client;

use compact::CompactionGate;
use prompt::Instructions;
use publication::Publication;
use routing::Routing;

use crate::{
    history::Message,
    provider,
    record::{Meta, Recorder},
    tool::{self, Context},
};

#[must_use]
pub struct PromptDelivery<'a> {
    handoff: Option<&'a tool::Jobs>,
}

impl PromptDelivery<'_> {
    pub async fn delivered(self) -> Result<(), String> {
        if let Some(jobs) = self.handoff {
            jobs.keep_background().await?;
        }
        Ok(())
    }
}

pub struct Session {
    routing: Routing,
    context: Arc<Context>,
    instructions: Instructions,
    context_tokens: u64,
    compaction: CompactionGate,
    id: Arc<str>,
    journal: Journal,
    publication: Option<Publication>,
    delivery: Option<usize>,
    inbox: Inbox,
    drivers: Option<crate::session::Drivers>,
    wakes_paused: bool,
    interactive_approvals: bool,
    reviewer: crate::approval::Reviewer,
}

impl Session {
    pub fn id(&self) -> &str {
        &self.id
    }

    #[cfg(any(test, feature = "test-support"))]
    #[must_use]
    pub fn new_ephemeral(
        client: Client,
        services: Services,
        settings: Settings,
        preferences: crate::preferences::Current,
        context: Context,
        id: String,
    ) -> Self {
        let routing = Routing::new(
            client,
            services,
            settings,
            preferences.into(),
            context.cwd.clone(),
            routing::Catalog::NotLooked,
        );
        Self::new(routing, context, id, None, None)
    }

    fn new(
        routing: Routing,
        mut context: Context,
        id: String,
        mut record: Option<Recorder>,
        drivers: Option<crate::session::Drivers>,
    ) -> Self {
        let services = &routing.services;
        context.sink.clone_from(&services.sink);
        if let Some(record) = &mut record {
            record.sink.clone_from(&services.sink);
        }
        if record.is_some()
            && let Err(error) = context.record_diagnostics()
        {
            services.sink.report(format_args!(
                "bart: diagnostic logging unavailable: {error}"
            ));
        }
        context.preferences = routing.preferences.clone();
        routing.configure_tools(&context);
        let instructions = Instructions::load(&context, record.as_ref());
        let reviewer = crate::approval::Reviewer::new(&id);
        Self {
            routing,
            context: Arc::new(context),
            context_tokens: compact::base(instructions.as_str()),
            compaction: CompactionGate::default(),
            instructions,
            id: id.into(),
            journal: Journal::new(record),
            publication: None,
            delivery: None,
            inbox: Inbox::default(),
            drivers,
            wakes_paused: false,
            interactive_approvals: false,
            reviewer,
        }
    }

    pub async fn rename(&mut self, title: &str, mut on_event: impl Reporter) -> Result<(), Error> {
        if title.trim().is_empty()
            || title.chars().count() > 80
            || title.chars().any(crate::terminal_text::unsafe_character)
        {
            return Err(Error::Rename(
                "name must be 1–80 terminal-safe characters on one line".into(),
            ));
        }
        self.journal.rename(title.to_owned()).await;
        on_event.event(Event::Renamed(title));
        self.settle_recording_with(&mut on_event).await;
        Ok(())
    }

    async fn resume(&mut self, meta: Option<&Meta>, restored: journal::Restored) {
        self.journal.resume(meta, restored).await;
        self.sync_history();
        self.compaction = CompactionGate::default();
        self.rebase_context();
        self.journal.settle_recording().await;
    }

    fn cache(&self) -> provider::Cache<'_> {
        provider::Cache {
            key: self.id(),
            window: self.journal.compactions(),
        }
    }

    pub fn accounting(&self) -> Accounting {
        Accounting {
            context_tokens: self.context_tokens,
            context_budget: self.routing.context_budget().ok(),
            usage: self.journal.usage(),
        }
    }

    pub fn journal(&self) -> &Journal {
        &self.journal
    }

    pub async fn rewind(
        &mut self,
        at: usize,
        mut on_event: impl Reporter,
    ) -> Result<String, String> {
        if !matches!(self.journal.history().get(at), Some(Message::User(_))) {
            return Err("that message is no longer in the conversation".into());
        }
        self.settle_recording_with(&mut on_event).await;
        if let Some(agents) = self.context.agents() {
            agents.reset().await?;
        }
        self.context.jobs.stop_all();
        let cleanup = self.context.jobs.settled().await;
        if cleanup == tool::Cleanup::Unconfirmed {
            self.wakes_paused = true;
            return Err(format!("cannot rewind: {}", cleanup.notice()));
        }
        self.context.rewind_python().await;
        let text = self.journal.rewind(at).await?;
        self.context.jobs.dismiss_notifications();
        self.sync_history();
        self.compaction = CompactionGate::default();
        self.rebase_context();
        on_event.event(Event::Accounting(self.accounting()));
        self.settle_recording_with(&mut on_event).await;
        Ok(text.to_string())
    }

    pub(crate) fn track_driver(
        &self,
        quit: tokio_util::sync::CancellationToken,
        closed: tokio_util::sync::CancellationToken,
    ) {
        if let Some(drivers) = &self.drivers {
            drivers.register(self.id.clone(), quit, closed);
        }
    }

    pub(crate) fn interactive(&mut self) {
        self.interactive_approvals = true;
        if let Some(agents) = self.context.agents() {
            agents.forward_approvals();
        }
    }

    #[must_use]
    pub fn cwd(&self) -> &std::path::Path {
        &self.context.cwd
    }

    #[must_use]
    pub fn registry(&self) -> Arc<crate::mcp::Registry> {
        self.context.mcp()
    }

    pub async fn prompt(
        &mut self,
        input: Input,
        jobs: tool::BackgroundJobs,
        report: impl Reporter,
    ) -> Result<PromptDelivery<'_>, Error> {
        let previous = self.context.turn_mode();
        let _restore = scopeguard::guard(Arc::clone(&self.context), |context| {
            context.set_turn_mode(previous);
        });
        self.context.set_turn_mode(tool::TurnMode::Prompt(jobs));
        self.prewarm(|_: Event<'_>| {}).await;
        self.turn(input, report).await?;
        Ok(PromptDelivery {
            handoff: (jobs == tool::BackgroundJobs::Keep).then_some(self.context.jobs.as_ref()),
        })
    }

    #[must_use]
    pub(crate) fn tool_context(&self) -> &Context {
        &self.context
    }

    #[must_use]
    pub(crate) fn inbox(&self) -> Inbox {
        self.inbox.clone()
    }

    #[cfg(any(test, feature = "test-support"))]
    pub fn jobs(&self) -> Arc<tool::Jobs> {
        Arc::clone(&self.context.jobs)
    }

    pub fn live(&self) -> Arc<tool::Live> {
        Arc::clone(&self.context.live)
    }

    fn sync_history(&self) {
        if let Some(agents) = self.context.agents() {
            agents.sync_history(self.journal.history());
        }
    }

    fn check_history_size(bytes: usize) -> Result<(), Error> {
        if bytes > journal::MAX_HISTORY_BYTES {
            Err(Error::Context(format!(
                "conversation exceeds the {} MiB safety limit; rewind or start a new session",
                journal::MAX_HISTORY_BYTES / (1024 * 1024)
            )))
        } else {
            Ok(())
        }
    }

    pub async fn finish(&mut self) -> Finish {
        let children = match self.context.agents() {
            Some(agents) => agents.shutdown().await.err(),
            None => None,
        };
        let mut finish = self.finish_runtime().await;
        if let Some(error) = children {
            finish.cleanup_error = Some(match finish.cleanup_error {
                Some(other) => format!("{other}; subagent cleanup: {error}"),
                None => format!("subagent cleanup: {error}"),
            });
        }
        finish
    }

    async fn finish_runtime(&mut self) -> Finish {
        self.context.stop();
        self.routing.transport.close().await;
        let mut cleanup_errors = Vec::new();
        if let Err(error) = self.context.mcp().close().await {
            cleanup_errors.push(error);
        }
        if self.context.jobs.settled().await == tool::Cleanup::Unconfirmed {
            cleanup_errors.push(tool::Cleanup::Unconfirmed.notice().to_owned());
        }
        if self.delivery.is_some() || self.context.jobs.agent_wake() {
            let start = *self.delivery.get_or_insert(self.journal.history().len());
            self.journal
                .flush_exit(|| self.context.jobs.take_notifications())
                .await;
            self.delivered(start).await;
            self.delivery = None;
        }
        if let Some(log) = &self.context.diagnostics {
            log.close().await;
        }
        self.journal
            .finish(|| self.context.jobs.take_notifications())
            .await;
        self.rebase_context();
        Finish {
            recording_notice: self.journal.take_recording_notice().map(str::to_owned),
            cleanup_error: (!cleanup_errors.is_empty()).then(|| cleanup_errors.join("; ")),
        }
    }
}

impl Drop for Session {
    fn drop(&mut self) {
        self.context.stop();
        if let Some(log) = &self.context.diagnostics {
            log.stop();
        }
        self.journal
            .close_on_drop(self.context.jobs.take_notifications());
    }
}

#[cfg(test)]
mod tests;
