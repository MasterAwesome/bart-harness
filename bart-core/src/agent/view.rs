use std::sync::Arc;

use super::{LiveSettings, Session, supervisor::AgentSupervisor};
use crate::{
    mcp::Registry,
    tool::{Artifacts, Confinement, Environment, Jobs},
};

#[derive(Clone)]
pub struct View {
    environment: Arc<Environment>,
    jobs: Arc<Jobs>,
    agents: Option<Arc<AgentSupervisor>>,
    artifacts: Artifacts,
    pub(crate) settings: LiveSettings,
    id: Arc<str>,
}

impl Session {
    #[must_use]
    pub fn view(&self) -> View {
        View {
            environment: self.context.environment.clone(),
            jobs: self.context.jobs.clone(),
            agents: self.context.agents().cloned(),
            artifacts: self.context.artifacts(),
            settings: self.live_settings(),
            id: self.id.clone(),
        }
    }
}

impl View {
    #[must_use]
    pub fn preferences(&self) -> Arc<crate::preferences::Current> {
        self.settings.current()
    }

    pub fn id(&self) -> &str {
        &self.id
    }

    #[must_use]
    pub fn agents(&self) -> Option<&Arc<AgentSupervisor>> {
        self.agents.as_ref()
    }

    #[must_use]
    pub fn registry(&self) -> Arc<Registry> {
        self.environment.mcp()
    }

    #[must_use]
    pub fn running_jobs(&self) -> usize {
        self.jobs.running_count()
    }

    #[must_use]
    pub fn has_jobs(&self) -> bool {
        self.jobs.any()
    }

    #[must_use]
    pub fn artifacts(&self) -> Artifacts {
        self.artifacts.clone()
    }

    #[must_use]
    pub fn confinement(&self) -> Confinement {
        self.environment.confinement()
    }

    #[must_use]
    pub fn mcp_pending(&self) -> bool {
        self.environment.mcp_pending()
    }
}
