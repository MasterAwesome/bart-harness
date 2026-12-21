mod compact;
mod handoff;
mod input;
mod journal;
mod open;
mod prompt;
mod request;
mod routing;
mod skills;
pub use skills::{SkillSummary, skill_summaries};
pub mod supervisor;
mod tools;
pub use input::{
    FULL as INPUT_FULL, Inbox, Input, InputId, InputSize, RejectedInput, Submission, Turn,
};
pub use journal::Journal;
pub use open::{Opener, SessionPlan, SessionSource};
use prompt::Instructions;
use routing::Routing;

use std::{
    fmt,
    num::NonZeroU64,
    path::{Path, PathBuf},
    sync::Arc,
    time::Duration,
};

use reqwest::Client;

use crate::{
    auth::Store,
    history::{
        Content, Message, Notification, NotificationKind, Review, ToolCall, ToolResult, Usage,
        checkpoint_summary,
    },
    preferences::{Change, Current},
    provider::{self, Delta, Provider},
    record::{Meta, Recorder},
    tool::{self, Confinement, Context},
};

const INTERRUPTED: &str =
    "<interrupted>effects unknown; Python state kept unless a restart is reported</interrupted>";
const WAKE_COALESCING: Duration = Duration::from_millis(500);

#[derive(Clone)]
pub struct LiveSettings {
    state: crate::preferences::State,
    config: PathBuf,
}

impl LiveSettings {
    #[must_use]
    pub fn current(&self) -> Arc<Current> {
        self.state.snapshot()
    }

    pub async fn prefer(&self, change: &Change) -> Result<Option<String>, String> {
        if !change.live() {
            return Err("this setting requires an idle session".into());
        }
        let ((), warning) = self.state.save(&self.config, change, |_| Ok(())).await?;
        Ok(warning)
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Settings {
    pub provider: Provider,
    pub model: String,
    pub reasoning_effort: Option<String>,
}

impl Settings {
    fn same_model(&self, other: &Self) -> bool {
        self.provider == other.provider && self.model == other.model
    }

    pub fn choice(&self) -> crate::choice::Choice {
        crate::choice::Choice {
            provider: self.provider.name().to_owned(),
            model: self.model.clone(),
            effort: self.reasoning_effort.clone(),
        }
    }
}

pub trait Reporter: Send {
    fn event(&mut self, event: Event<'_>);
    fn flush(&mut self) -> impl std::future::Future<Output = ()> + Send;
}

impl<F: FnMut(Event<'_>) + Send> Reporter for F {
    fn event(&mut self, event: Event<'_>) {
        self(event);
    }

    async fn flush(&mut self) {}
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ContextBudget {
    window: NonZeroU64,
    compaction: crate::preferences::CompactionThreshold,
}

impl ContextBudget {
    #[must_use]
    pub const fn new(
        window: NonZeroU64,
        compaction: crate::preferences::CompactionThreshold,
    ) -> Self {
        Self { window, compaction }
    }

    #[must_use]
    pub const fn window(self) -> u64 {
        self.window.get()
    }

    #[must_use]
    pub fn compaction_threshold(self) -> u64 {
        compact::threshold(self.window(), self.compaction)
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct Accounting {
    pub context_tokens: u64,
    pub context_budget: Option<ContextBudget>,
    pub usage: crate::conversation::UsageSummary,
}

#[derive(Clone, Copy)]
pub enum Event<'a> {
    Delta(Delta<'a>),
    ProviderObservation(provider::Observation),
    Review(&'a Review),
    Approval(&'a crate::approval::Answer),
    Compacting,
    CompactingBytes(usize),
    CompactionText(&'a str),
    CompactionNoop,
    Compacted {
        report: &'a str,
        summary: &'a str,
    },
    ToolStarted {
        call: &'a ToolCall,
        live: u64,
    },
    ToolFinished {
        call: &'a ToolCall,
        result: &'a ToolResult,
    },
    Responded(Option<Usage>),
    Accounting(Accounting),
    Notification(&'a Notification),
    InputAccepted(&'a Input),
    Steered(&'a Submission),
    InputRejected(&'a Input),
    SkillAttached(&'a crate::history::Skill),
    Media(&'a crate::history::Media),
    RecordingStopped(&'a str),
    Renamed(&'a str),
    WaitingForReset {
        error: &'a provider::Error,
        delay: Duration,
    },
    Retrying {
        error: &'a provider::Error,
        delay: Duration,
        discarded: bool,
    },
}

#[derive(Debug)]
pub enum Error {
    Model(provider::Error),
    Unsupported(String),
    Context(String),
    UnknownWindow(String),
    Rename(String),
    Overflow {
        error: provider::Error,
        discarded: bool,
    },
    NotApproved,
    Refused,
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Unsupported(problem) | Self::Context(problem) | Self::UnknownWindow(problem) => {
                f.write_str(problem)
            }
            Self::Refused => f.write_str("model refused the turn"),
            Self::Rename(reason) => write!(f, "cannot rename session: {reason}"),
            Self::NotApproved => f.write_str("turn stopped: an action was not approved"),
            Self::Model(error) => error.fmt(f),
            Self::Overflow { error, .. } => write!(
                f,
                "{error}; it still does not fit after compacting; rewind or start a new session"
            ),
        }
    }
}

impl std::error::Error for Error {}

#[derive(Debug, Default, PartialEq, Eq)]
pub struct Finish {
    pub recording_notice: Option<String>,
    pub cleanup_error: Option<String>,
}

#[derive(Default)]
struct CompactionGate {
    cooldown: Option<(u64, u64)>,
}

impl CompactionGate {
    fn should_trigger(&self, messages: &[Message], tokens: u64, budget: ContextBudget) -> bool {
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

    fn defer(&mut self, tokens: u64, budget: ContextBudget) {
        self.cooldown = Some((tokens, budget.window()));
    }

    fn after_compaction(&mut self, post_tokens: u64, budget: ContextBudget) {
        self.cooldown = (post_tokens >= budget.compaction_threshold())
            .then_some((post_tokens, budget.window()));
    }
}

struct Publication {
    start: usize,
    completed: Option<tools::Receipt>,
}

pub struct Session {
    routing: Routing,
    context: Arc<Context>,
    instructions: Instructions,
    context_tokens: u64,
    compaction: CompactionGate,
    cache_key: String,
    journal: Journal,
    publication: Option<Publication>,
    delivery: Option<usize>,
    inbox: Inbox,
    wakes_paused: bool,
    interactive_approvals: bool,
    reviewer: crate::approval::Reviewer,
}

impl Settings {
    #[must_use]
    pub fn meta(&self, cwd: &Path) -> Meta {
        Meta {
            cwd: cwd.to_path_buf(),
            provider: self.provider.name().to_owned(),
            model: self.model.clone(),
            effort: self.reasoning_effort.clone(),
        }
    }

    #[must_use]
    pub fn describe(&self, confinement: Confinement) -> String {
        let effort = self
            .reasoning_effort
            .as_ref()
            .map_or_else(String::new, |effort| format!(" · {effort} effort"));
        format!(
            "{} · {}{effort} · {}",
            self.provider.name(),
            self.model,
            confinement.label()
        )
    }
}

impl Session {
    #[cfg(any(test, feature = "test-support"))]
    #[must_use]
    pub fn new_ephemeral(
        client: Client,
        store: Store,
        settings: Settings,
        preferences: Current,
        context: Context,
        cache_key: String,
    ) -> Self {
        Self::new(
            client,
            store,
            settings,
            preferences,
            context,
            cache_key,
            None,
        )
    }

    #[must_use]
    pub(crate) fn new(
        client: Client,
        store: Store,
        settings: Settings,
        preferences: impl Into<crate::preferences::State>,
        mut context: Context,
        cache_key: String,
        record: Option<Recorder>,
    ) -> Self {
        if record.is_some()
            && let Err(error) = context.record_diagnostics()
        {
            crate::terminal_text::stderr_line(format_args!(
                "bart: diagnostic logging unavailable: {error}"
            ));
        }
        let mut routing = Routing::new(
            client,
            store,
            settings,
            preferences.into(),
            context.cwd.clone(),
        );
        context.set_python(&routing.preferences().effective.python);
        context.preferences = routing.preferences.clone();
        routing.configure_tools(&context);
        context.identify(
            routing.settings().provider.name(),
            &routing.settings().model,
            routing.settings().reasoning_effort.as_deref(),
        );
        let instructions = Instructions::load(&context, record.as_ref());
        let reviewer = crate::approval::Reviewer::new(&cache_key);
        Self {
            routing,
            context: Arc::new(context),
            context_tokens: compact::base(instructions.as_str()),
            compaction: CompactionGate::default(),
            instructions,
            cache_key,
            journal: Journal::new(record),
            publication: None,
            delivery: None,
            inbox: Inbox::default(),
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
            key: &self.cache_key,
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

    pub async fn switch(
        &mut self,
        settings: Settings,
        mut on_event: impl Reporter,
    ) -> Result<(), String> {
        let preferences = self.routing.preferences();
        let tier = preferences
            .effective
            .service_tier
            .as_deref()
            .filter(|_| self.settings().same_model(&settings));
        let catalog =
            routing::Catalog::prepare(&self.routing.client, &self.routing.store, &settings, tier)
                .await?;
        self.journal
            .describe(&settings.meta(&self.context.cwd))
            .await;
        self.apply_switch(settings, catalog);
        self.resolve_model().await;
        on_event.event(Event::Accounting(self.accounting()));
        self.settle_recording_with(&mut on_event).await;
        Ok(())
    }

    fn sync_modalities(&self) {
        self.context.set_modalities(self.routing.modalities());
    }

    async fn resolve_model(&mut self) {
        self.routing.entry().await;
        self.sync_modalities();
    }

    async fn refresh_model(&mut self, on_event: &mut impl Reporter) {
        let before = self.routing.context_budget().ok();
        self.resolve_model().await;
        self.report_budget_change(before, on_event).await;
    }

    async fn report_budget_change(
        &self,
        before: Option<ContextBudget>,
        on_event: &mut impl Reporter,
    ) {
        let accounting = self.accounting();
        if accounting.context_budget != before {
            on_event.event(Event::Accounting(accounting));
            on_event.flush().await;
        }
    }

    fn refresh_instructions(&mut self) {
        if self.instructions.refresh(&self.context) {
            self.rebase_context();
        }
    }

    fn route_context(&self) -> crate::conversation::ModelContext<'_> {
        let settings = self.settings();
        self.journal
            .model_context()
            .for_route(&settings.provider, &settings.model)
    }

    fn rebase_context(&mut self) {
        self.context_tokens = compact::tokens(self.route_context(), self.instructions.as_str());
    }

    fn apply_switch(&mut self, settings: Settings, catalog: routing::Catalog) {
        if let Some(agents) = self.context.agents() {
            agents.select(&settings);
        }
        self.routing.select(settings, catalog);
        self.routing.configure_tools(&self.context);
        self.sync_modalities();
        self.context.identify(
            self.routing.settings().provider.name(),
            &self.routing.settings().model,
            self.routing.settings().reasoning_effort.as_deref(),
        );
        self.instructions.refresh(&self.context);
        self.rebase_context();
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
        let evidence = match self.archive_context(&self.journal.history()[at..]).await {
            Ok(number) => {
                format!("removed messages: history[{number}]")
            }
            Err(error) => format!("removed messages were not saved: {error}"),
        };
        if let Some(agents) = self.context.agents() {
            agents.reset().await?;
        }
        let text = self.journal.rewind(at).await?;
        self.sync_history();
        if !self.context.swarm_active() {
            self.context.jobs.dismiss_swarm();
        }
        self.compaction = CompactionGate::default();
        self.rebase_context();
        on_event.event(Event::Accounting(self.accounting()));
        self.context.jobs.stop_all();
        let cleanup = self.context.jobs.settled().await;
        self.wakes_paused |= cleanup == tool::Cleanup::Unconfirmed;
        self.report_jobs(&mut on_event).await;
        self.context.reset_python();
        self.push(Message::Notification(Notification {
            text: format!("conversation rewound; Python state is gone, files and earlier effects remain; {}; {evidence}", cleanup.notice()).into(),
            kind: NotificationKind::Recovery,
        }), &mut on_event).await;
        self.settle_recording_with(&mut on_event).await;
        Ok(text.to_string())
    }

    pub fn interactive(&mut self) {
        self.interactive_approvals = true;
        if let Some(agents) = self.context.agents() {
            agents.forward_approvals();
        }
    }

    pub fn preferences(&self) -> Current {
        self.routing.preferences().as_ref().clone()
    }

    pub fn live_settings(&self) -> LiveSettings {
        LiveSettings {
            state: self.routing.preferences.clone(),
            config: self.routing.store.config_dir().to_owned(),
        }
    }

    pub async fn prefer(
        &mut self,
        change: &Change,
        mut on_event: impl Reporter,
    ) -> Result<Option<String>, String> {
        self.settle_recording_with(&mut on_event).await;
        if change.live() {
            return self.live_settings().prefer(change).await;
        }
        if let Change::Python(crate::preferences::Python::Custom(path)) = change {
            self.context.validate_python(path).await?;
        }
        let reset_agents = matches!(
            change,
            Change::Sandbox(_)
                | Change::Network(_)
                | Change::Python(_)
                | Change::Generator(..)
                | Change::Search(_)
                | Change::Subagents(false)
        );
        let admission = self
            .context
            .agents()
            .filter(|_| reset_agents)
            .map(|agents| agents.ensure_idle())
            .transpose()?;
        let before = self.routing.context_budget().ok();
        let result = self
            .routing
            .prefer(
                change,
                &self.context.cwd,
                self.context.confinement(),
                self.context.mcp_pending(),
            )
            .await;
        let routing::Preferred {
            confinement,
            mut warning,
        } = match result {
            Ok(preferred) => preferred,
            Err(error) => {
                self.report_budget_change(before, &mut on_event).await;
                return Err(error);
            }
        };
        if reset_agents && let Some(agents) = self.context.agents() {
            if matches!(change, Change::Subagents(false)) {
                agents.suspend_swarm_delegation();
            }
            if let Err(error) = agents.stop_drivers().await {
                let message = format!("subagent cleanup: {error}");
                warning =
                    Some(warning.map_or_else(|| message.clone(), |w| format!("{w}; {message}")));
            }
        }
        if let Some((confinement, mcp)) = confinement {
            self.apply_confinement(confinement, &mcp, admission, &mut warning, &mut on_event)
                .await;
        }
        self.routing.configure_tools(&self.context);
        self.sync_modalities();
        self.context
            .set_python(&self.routing.preferences().effective.python);
        self.refresh_instructions();
        on_event.event(Event::Accounting(self.accounting()));
        Ok(warning)
    }

    async fn apply_confinement(
        &mut self,
        confinement: Confinement,
        mcp: &crate::mcp::Config,
        admission: Option<tokio::sync::OwnedRwLockWriteGuard<()>>,
        warning: &mut Option<String>,
        on_event: &mut impl Reporter,
    ) {
        let mcp = || {
            crate::mcp::Registry::start(
                mcp,
                tool::Place {
                    confinement,
                    ..self.context.place()
                },
                &self.routing.client,
                &self.routing.store,
            )
        };
        let mcp_only = self.context.confinement() == confinement && self.context.mcp_pending();
        let (cleanup, restart) = self.context.reconfine(confinement, mcp).await;
        drop(admission);
        if !mcp_only {
            self.wakes_paused |= cleanup == tool::Cleanup::Unconfirmed;
            self.report_jobs(on_event).await;
        }
        if let Err(error) = &restart {
            let phase = if mcp_only {
                "MCP restart"
            } else {
                "environment restart"
            };
            *warning = Some(format!(
                "{}settings applied; {phase} failed: {error}",
                warning
                    .take()
                    .map_or(String::new(), |warning| format!("{warning}; "))
            ));
        }
        if mcp_only {
            return;
        }
        let interpreter = match restart {
            Ok(()) => "interpreter reset, Python state is gone".into(),
            Err(error) => format!("environment restart incomplete: {error}"),
        };
        self.push(
            Message::Notification(Notification {
                text: format!(
                    "sandbox settings changed; {interpreter}; {}",
                    cleanup.notice()
                )
                .into(),
                kind: NotificationKind::Recovery,
            }),
            on_event,
        )
        .await;
    }

    #[must_use]
    pub fn settings(&self) -> &Settings {
        self.routing.settings()
    }

    #[must_use]
    pub fn tool_context(&self) -> Arc<Context> {
        Arc::clone(&self.context)
    }

    #[must_use]
    pub fn inbox(&self) -> Inbox {
        self.inbox.clone()
    }

    pub fn jobs(&self) -> Arc<tool::Jobs> {
        Arc::clone(&self.context.jobs)
    }

    pub fn live(&self) -> Arc<tool::Live> {
        Arc::clone(&self.context.live)
    }

    async fn run_turn(
        &mut self,
        held: input::HeldInput,
        mut on_event: impl Reporter,
    ) -> Result<(), Error> {
        self.refresh_model(&mut on_event).await;
        if let Err(error) = self
            .routing
            .validate_effort()
            .and_then(|()| self.routing.context_budget().map(drop))
        {
            let rejected = held.release();
            on_event.event(Event::InputRejected(&rejected));
            on_event.flush().await;
            return Err(error);
        }
        self.recover(&mut on_event).await;
        self.add_input(held, false, &mut on_event).await?;
        on_event.flush().await;
        self.respond(&mut on_event).await
    }

    async fn prepare_input(&mut self, input: &Submission) -> Result<Vec<Message>, Error> {
        for attachment in &input.media {
            self.routing
                .modalities()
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
        if self.context.turn_mode() != tool::TurnMode::Subagent
            && skills::swarm_command(&input.text)
        {
            if input.text.trim_end() == "/swarm" {
                return Err(Error::Context("usage: /swarm <prompt>".into()));
            }
            if !self.context.supports_delegation() {
                return Err(Error::Context(
                    "/swarm is only available in interactive sessions".into(),
                ));
            }
            messages.push(Message::Swarm(prompt::SWARM.into()));
        } else {
            messages.extend(input.skills.iter().cloned().map(Message::Skill));
        }
        let bytes = messages
            .iter()
            .map(crate::history::message_len)
            .fold(self.journal.bytes(), usize::saturating_add);
        Self::check_history_size(bytes)?;
        Ok(messages)
    }

    fn sync_history(&self) {
        if let Some(agents) = self.context.agents() {
            agents.sync_history(self.journal.history());
        }
    }

    async fn add_input(
        &mut self,
        held: input::HeldInput,
        steered: bool,
        on_event: &mut impl Reporter,
    ) -> Result<(), Error> {
        let mut messages = match self.prepare_input(held.input()).await {
            Ok(prepared) => prepared,
            Err(error) => {
                let rejected = held.release();
                on_event.event(Event::InputRejected(&rejected));
                on_event.flush().await;
                return Err(error);
            }
        };
        self.settle_recording_with(on_event).await;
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
        for skill in &input.skills {
            on_event.event(Event::SkillAttached(skill));
        }
        drop(input);
        self.wakes_paused = false;
        on_event.event(Event::Accounting(self.accounting()));
        self.settle_recording_with(on_event).await;
        Ok(())
    }

    pub async fn compact(&mut self, mut on_event: impl Reporter) -> Result<(), Error> {
        self.compact_with(&mut on_event, false).await
    }

    fn host_snapshot(&self) -> String {
        let mut text = self.context.python_snapshot();
        if let Some(jobs) = self.context.jobs.inventory() {
            text.push('\n');
            text.push_str(&jobs);
        }
        text
    }

    pub(super) async fn compact_with(
        &mut self,
        on_event: &mut impl Reporter,
        overflow: bool,
    ) -> Result<(), Error> {
        Self::check_history_size(self.journal.bytes())?;
        on_event.event(Event::Compacting);
        on_event.flush().await;
        self.settle_recording_with(on_event).await;
        self.refresh_model(on_event).await;
        self.refresh_instructions();
        let budget = self.routing.context_budget()?;
        let context = self.route_context();
        let before = compact::tokens(context, self.instructions.as_str());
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
        let compact::Reduced { window, estimate } =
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

    async fn archive_context(&self, messages: &[Message]) -> Result<u64, Error> {
        let history = messages.to_vec();
        let artifacts = self.context.artifacts();
        tokio::task::spawn_blocking(move || {
            let bytes = serde_json::to_vec(&history)?;
            artifacts.save_history(&bytes)
        })
        .await
        .map_err(|e| Error::Context(format!("archive worker failed: {e}")))?
        .map_err(|e| Error::Context(format!("cannot preserve original history: {e}")))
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

    pub async fn interrupt(&mut self, mut on_event: impl Reporter) {
        self.wakes_paused = true;
        self.recover(&mut on_event).await;
    }

    pub async fn settle_recording(&mut self, mut on_event: impl Reporter) {
        self.settle_recording_with(&mut on_event).await;
    }

    async fn settle_recording_with(&mut self, on_event: &mut impl Reporter) {
        self.journal.settle_recording().await;
        if let Some(start) = self.delivery {
            self.delivered(start).await;
            self.delivery = None;
        }
        if let Some(reason) = self.journal.take_recording_notice() {
            on_event.event(Event::RecordingStopped(reason));
        }
        if let Some(publication) = self.publication.take() {
            if let Some(receipt) = publication.completed {
                on_event.event(receipt.event());
            }
            self.publish_since(publication.start, on_event);
        }
    }

    async fn delivered(&self, start: usize) {
        if let Some(agents) = self.context.agents() {
            agents
                .delivered(
                    &self.journal.history()[start..],
                    self.journal.recording_warning().is_none(),
                )
                .await;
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
        self.journal
            .finish(|| self.context.jobs.take_notifications())
            .await;
        self.rebase_context();
        Finish {
            recording_notice: self.journal.take_recording_notice().map(str::to_owned),
            cleanup_error: (!cleanup_errors.is_empty()).then(|| cleanup_errors.join("; ")),
        }
    }

    #[must_use]
    pub fn wake_cause(&self) -> &'static str {
        if self.context.jobs.agent_wake() {
            "agent"
        } else {
            "job"
        }
    }

    pub async fn jobs_ready(&self) {
        if self.wakes_paused {
            return std::future::pending().await;
        }
        self.context.jobs.wake_ready().await;
        tokio::time::sleep(WAKE_COALESCING).await;
    }

    pub async fn wake(&mut self, mut on_event: impl Reporter) -> Result<(), Error> {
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
        self.respond(&mut on_event).await
    }

    fn conversation_request<'a>(&'a self, tools: &'a [tool::Definition]) -> provider::Request<'a> {
        self.routing.request(
            provider::History::Shared(self.journal.model_context().shared()),
            tools,
            self.instructions.as_str(),
            Some(self.cache()),
        )
    }

    pub async fn prewarm(&mut self, mut on_event: impl Reporter) {
        self.resolve_model().await;
        if self.routing.validate_effort().is_err() {
            return;
        }
        self.refresh_instructions();
        on_event.event(Event::Accounting(self.accounting()));
        on_event.flush().await;
        let definitions = tool::definitions(&self.context);
        let request = self.conversation_request(&definitions);
        let _ = self
            .routing
            .transport
            .prewarm(&self.routing.client, &self.routing.store, &request)
            .await;
    }

    async fn respond(&mut self, on_event: &mut impl Reporter) -> Result<(), Error> {
        self.routing
            .transport
            .begin_turn()
            .await
            .map_err(Error::Model)?;
        let mut recovered = false;
        loop {
            self.refresh_model(on_event).await;
            self.routing.validate_effort()?;
            let continuing = handoff::continuing(self.journal.model_context().messages());
            if !continuing {
                while let Some(held) = self.inbox.next() {
                    self.add_input(held, true, on_event).await?;
                }
            }
            self.refresh_instructions();
            Self::check_history_size(self.journal.bytes())?;
            let accounting = self.accounting();
            on_event.event(Event::Accounting(accounting));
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
                    Err(Error::Context(_)) if accounting.context_tokens < budget.window() => {
                        self.compaction.defer(accounting.context_tokens, budget);
                        on_event.event(Event::CompactionNoop);
                    }
                    Err(error) => return Err(error),
                }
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
                    self.compact_with(on_event, true).await?;
                    continue;
                }
                result => result?,
            };
            on_event.event(Event::Responded(assistant.usage));
            let continues = assistant.continues;
            let refused = assistant.refused;
            let require_receipts =
                assistant.has_multiple_calls() && self.journal.recording_warning().is_none();
            self.push(Message::Assistant(assistant), on_event).await;
            if refused {
                self.wakes_paused = true;
                return Err(Error::Refused);
            }
            if !self.journal.calls_pending() && !continues {
                return Ok(());
            }
            Self::check_history_size(self.journal.bytes())?;
            on_event.flush().await;
            self.run_calls(require_receipts, on_event).await?;
            if !continues {
                self.report_jobs(on_event).await;
            }
        }
    }

    async fn recover(&mut self, on_event: &mut impl Reporter) {
        self.settle_recording_with(on_event).await;
        let start = self.journal.history().len();
        if self.journal.recover(INTERRUPTED).await {
            self.rebase_context();
            self.publication = Some(Publication {
                start,
                completed: None,
            });
            self.settle_recording_with(on_event).await;
        }
    }

    fn take_jobs(&self) -> impl Iterator<Item = Message> + use<> {
        self.context
            .jobs
            .take_notifications()
            .into_iter()
            .map(Message::Notification)
    }

    async fn report_jobs(&mut self, on_event: &mut impl Reporter) {
        self.settle_recording_with(on_event).await;
        let jobs: Vec<_> = self.take_jobs().collect();
        if !jobs.is_empty() {
            self.stage_publication(jobs, None);
            self.settle_recording_with(on_event).await;
        }
    }

    fn stage_append(&mut self, messages: Vec<Message>) -> &[Message] {
        let start = self.journal.history().len();
        let appended = self.journal.stage_append(messages);
        compact::appended(&mut self.context_tokens, appended);
        for message in appended {
            match message {
                Message::ToolResult(result) => {
                    self.context.jobs.dismiss_finished(&result.waited_jobs);
                }
                Message::Notification(Notification {
                    kind: NotificationKind::AgentEvent { .. },
                    ..
                }) => {
                    self.delivery.get_or_insert(start);
                }
                Message::Swarm(_) => {
                    if let Some(agents) = self.context.agents() {
                        agents.activate_swarm();
                    }
                }
                Message::User(text) => {
                    if let Some(agents) = self.context.agents() {
                        agents.user_input(text);
                    }
                }
                _ => (),
            }
        }
        appended
    }

    async fn push(&mut self, message: Message, on_event: &mut impl Reporter) {
        self.publish(vec![message], None, on_event).await;
    }

    async fn publish(
        &mut self,
        messages: Vec<Message>,
        completed: Option<tools::Receipt>,
        on_event: &mut impl Reporter,
    ) {
        self.settle_recording_with(on_event).await;
        self.stage_publication(messages, completed);
        self.settle_recording_with(on_event).await;
    }

    fn stage_publication(&mut self, messages: Vec<Message>, completed: Option<tools::Receipt>) {
        let start = self.journal.history().len();
        self.stage_append(messages);
        self.publication = Some(Publication { start, completed });
    }

    fn publish_since(&self, start: usize, on_event: &mut impl Reporter) {
        for message in &self.journal.history()[start..] {
            match message {
                Message::Media(image) => on_event.event(Event::Media(image)),
                Message::ToolResult(result) => {
                    for file in &result.generated {
                        on_event.event(Event::Media(file));
                    }
                }
                Message::Assistant(assistant) => {
                    for part in &assistant.parts {
                        if let Content::Media(file) = &part.content {
                            on_event.event(Event::Media(file));
                        }
                    }
                }
                Message::Notification(note) => on_event.event(Event::Notification(note)),
                _ => {}
            }
        }
        on_event.event(Event::Accounting(self.accounting()));
    }
}

impl Drop for Session {
    fn drop(&mut self) {
        self.context.stop();
        self.journal
            .close_on_drop(self.context.jobs.take_notifications());
    }
}

struct ReviewReporter<'a, R> {
    reporter: &'a mut R,
}
impl<R: Reporter> crate::approval::Report for ReviewReporter<'_, R> {
    fn notice(&mut self, notice: crate::approval::Notice<'_>) {
        self.reporter.event(match notice {
            crate::approval::Notice::Review(review) => Event::Review(review),
            crate::approval::Notice::Ask(answer) => Event::Approval(answer),
            crate::approval::Notice::RecordingStopped(reason) => Event::RecordingStopped(reason),
        });
    }
    fn flush(&mut self) -> std::pin::Pin<Box<dyn std::future::Future<Output = ()> + Send + '_>> {
        Box::pin(self.reporter.flush())
    }
}

#[cfg(test)]
mod tests;
