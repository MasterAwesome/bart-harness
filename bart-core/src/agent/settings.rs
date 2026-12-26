use super::{ContextBudget, Event, Reporter, Session, compact, routing};
use crate::{
    history::{Message, Notification, NotificationKind},
    preferences::{Change, Current},
    provider::Provider,
    record::Meta,
    tool::{self, Confinement},
};
use std::{
    path::{Path, PathBuf},
    sync::Arc,
};

#[derive(Clone)]
pub(crate) struct LiveSettings {
    state: crate::preferences::State,
    config: PathBuf,
}

impl LiveSettings {
    #[must_use]
    pub(crate) fn current(&self) -> Arc<Current> {
        self.state.snapshot()
    }

    pub(crate) async fn prefer(&self, change: &Change) -> Result<Option<String>, String> {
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
    pub(super) fn same_model(&self, other: &Self) -> bool {
        self.provider == other.provider && self.model == other.model
    }

    #[must_use]
    pub fn choice(&self) -> crate::choice::Choice {
        crate::choice::Choice {
            provider: self.provider.name().to_owned(),
            model: self.model.clone(),
            effort: self.reasoning_effort.clone(),
        }
    }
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
    pub async fn switch(
        &mut self,
        settings: Settings,
        mut on_event: impl Reporter,
    ) -> Result<(), String> {
        let catalog = tokio::select! {
            biased;
            () = self.inbox.switch_cancelled() => return Err("model switch cancelled".into()),
            catalog = self.routing.prepare_switch(&settings) => catalog?,
        };
        self.journal
            .describe(&settings.meta(&self.context.cwd))
            .await;
        if let Some(agents) = self.context.agents() {
            agents.select(&settings);
        }
        self.routing.select(settings, catalog, &self.context);
        self.instructions.refresh(&self.context);
        self.rebase_context();
        on_event.event(Event::Accounting(self.accounting()));
        self.settle_recording_with(&mut on_event).await;
        Ok(())
    }

    pub(super) async fn refresh_model(&mut self, on_event: &mut dyn Reporter) {
        let before = self.routing.context_budget().ok();
        self.routing.resolve_model(&self.context).await;
        self.report_budget_change(before, on_event).await;
    }

    async fn report_budget_change(
        &self,
        before: Option<ContextBudget>,
        on_event: &mut dyn Reporter,
    ) {
        let accounting = self.accounting();
        if accounting.context_budget != before {
            on_event.event(Event::Accounting(accounting));
            on_event.flush().await;
        }
    }

    pub(super) fn refresh_instructions(&mut self) {
        if self.instructions.refresh(&self.context) {
            self.rebase_context();
        }
    }

    pub(super) fn route_context(&self) -> crate::conversation::ModelContext<'_> {
        let settings = self.settings();
        self.journal
            .model_context()
            .for_route(&settings.provider, &settings.model)
    }

    pub(super) fn rebase_context(&mut self) {
        self.context_tokens = compact::tokens(self.route_context(), self.instructions.as_str());
    }

    pub fn preferences(&self) -> Arc<Current> {
        self.routing.preferences()
    }

    pub(crate) fn live_settings(&self) -> LiveSettings {
        LiveSettings {
            state: self.routing.preferences.clone(),
            config: self.routing.services.config_dir().to_owned(),
        }
    }

    pub async fn prefer(
        &mut self,
        change: &Change,
        mut on_event: impl Reporter,
    ) -> Result<Option<String>, String> {
        self.apply_preference(change, &mut on_event).await
    }

    async fn apply_preference(
        &mut self,
        change: &Change,
        on_event: &mut dyn Reporter,
    ) -> Result<Option<String>, String> {
        self.settle_recording_with(on_event).await;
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
        let result = self.routing.prefer(change, &self.context).await;
        let routing::Preferred {
            confinement,
            mut warning,
        } = match result {
            Ok(preferred) => preferred,
            Err(error) => {
                self.report_budget_change(before, on_event).await;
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
            self.apply_confinement(confinement, &mcp, admission, &mut warning, on_event)
                .await;
        }
        self.routing.configure_tools(&self.context);
        self.refresh_instructions();
        on_event.event(Event::Accounting(self.accounting()));
        Ok(warning)
    }

    pub(super) async fn apply_confinement(
        &mut self,
        confinement: Confinement,
        mcp: &crate::mcp::Config,
        admission: Option<tokio::sync::OwnedRwLockWriteGuard<()>>,
        warning: &mut Option<String>,
        on_event: &mut dyn Reporter,
    ) {
        let mcp = || {
            crate::mcp::Registry::start(
                mcp,
                tool::Place {
                    confinement,
                    ..self.context.place()
                },
                &self.routing.client,
                &self.routing.services,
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
}
