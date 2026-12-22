use std::{num::NonZeroU64, path::Path, sync::Arc, time::Duration};

use reqwest::Client;
use tokio::time::Instant;

use super::{ContextBudget, Settings};
use crate::{
    auth::Store,
    preferences::{Change, Current},
    provider::{self, Model, Request},
    tool::{self, Confinement, WebRoute},
};

const CATALOG_RETRY_INTERVAL: Duration = Duration::from_secs(30);

pub(super) struct Routing {
    pub(super) client: Client,
    pub(super) transport: crate::provider::Transport,
    pub(super) store: Store,
    settings: Settings,
    pub(super) preferences: crate::preferences::State,
    pub(super) catalog: Catalog,
    turn_output: Option<provider::Generation>,
}

pub(super) enum Catalog {
    NotLooked,
    Failed { retry_at: Instant, reason: String },
    Looked(Option<Model>),
}

impl Catalog {
    async fn load(client: &Client, store: &Store, settings: &Settings, retry: bool) -> Self {
        let lookup = || provider::model(client, store, &settings.provider, &settings.model);
        let mut result = lookup().await;
        if retry
            && let Err(error @ (provider::Error::Interrupted(_) | provider::Error::Transport(_))) =
                &result
            && matches!(error.retry(), provider::Retry::After(None))
        {
            tokio::time::sleep(super::request::backoff(0)).await;
            result = lookup().await;
        }
        match result {
            Ok(model) => Self::Looked(model),
            Err(error) => Self::Failed {
                reason: error.to_string(),
                retry_at: Instant::now() + CATALOG_RETRY_INTERVAL,
            },
        }
    }

    pub(super) async fn prepare(
        client: &Client,
        store: &Store,
        settings: &Settings,
        requested_tier: Option<&str>,
    ) -> Result<Self, String> {
        let persistent = settings.reasoning_effort.as_deref() == Some(provider::PERSISTENT);
        if !persistent && requested_tier.is_none() {
            return Ok(Self::NotLooked);
        }
        let capabilities = settings.provider.capabilities();
        if persistent && !capabilities.persistent_reasoning {
            return Err("persistent reasoning requires a Responses provider".into());
        }
        if requested_tier.is_some() && !capabilities.service_tiers {
            return Err("a service tier requires a Responses provider".into());
        }
        let catalog = Self::load(client, store, settings, true).await;
        catalog.validate(settings)?;
        if let Some(tier) = requested_tier {
            catalog.validate_tier(settings, tier)?;
        }
        Ok(catalog)
    }

    fn model(&self) -> Option<&Model> {
        match self {
            Self::Looked(entry) => entry.as_ref(),
            Self::NotLooked | Self::Failed { .. } => None,
        }
    }

    fn validate_tier(&self, settings: &Settings, tier: &str) -> Result<(), String> {
        if let Self::Failed { reason, .. } = self {
            return Err(format!("cannot verify service tier {tier:?}: {reason}"));
        }
        if settings
            .provider
            .effective_tier(self.model(), Some(tier))
            .is_none()
        {
            return Err(format!(
                "{} on {} does not advertise service tier {tier:?}",
                settings.model,
                settings.provider.name()
            ));
        }
        Ok(())
    }

    fn validate(&self, settings: &Settings) -> Result<(), String> {
        if settings.reasoning_effort.as_deref() != Some(provider::PERSISTENT) {
            return Ok(());
        }
        if settings.provider.protocol() != provider::Protocol::Responses {
            return Err("persistent reasoning requires a Responses provider".into());
        }
        if let Self::Looked(Some(model)) = self
            && model.supports_effort(provider::PERSISTENT) == Some(false)
        {
            return Err(format!(
                "{} on {} does not support persistent reasoning",
                settings.model,
                settings.provider.name()
            ));
        }
        Ok(())
    }
}

pub(super) struct Preferred {
    pub(super) confinement: Option<(Confinement, crate::mcp::Config)>,
    pub(super) warning: Option<String>,
}

impl Routing {
    pub(super) fn new(
        client: Client,
        store: Store,
        settings: Settings,
        preferences: crate::preferences::State,
        cwd: std::path::PathBuf,
    ) -> Self {
        Self {
            client,
            transport: crate::provider::Transport::new(cwd),
            store,
            settings,
            preferences,
            catalog: Catalog::NotLooked,
            turn_output: None,
        }
    }

    pub(super) fn settings(&self) -> &Settings {
        &self.settings
    }

    pub(super) fn preferences(&self) -> Arc<Current> {
        self.preferences.snapshot()
    }

    pub(super) fn select(&mut self, settings: Settings, catalog: Catalog) {
        if !self.settings.same_model(&settings) {
            self.preferences.set_tier(None);
        }
        self.settings = settings;
        self.catalog = catalog;
    }

    pub(super) async fn entry(&mut self) -> Option<&Model> {
        if matches!(self.catalog, Catalog::NotLooked)
            || matches!(self.catalog, Catalog::Failed { retry_at, .. } if Instant::now() >= retry_at)
        {
            let retry = self
                .preferences()
                .effective
                .context_override(self.settings.provider.name(), &self.settings.model)
                .is_none();
            self.catalog = Catalog::load(&self.client, &self.store, &self.settings, retry).await;
        }
        self.cached()
    }

    pub(super) fn cached(&self) -> Option<&Model> {
        self.catalog.model()
    }

    pub(super) fn validate_effort(&self) -> Result<(), super::Error> {
        self.catalog
            .validate(&self.settings)
            .map_err(super::Error::Unsupported)
    }

    pub(super) fn modalities(&self) -> provider::Modalities {
        let mut modes = self.preferences().effective.modalities(
            &self.settings.provider,
            &self.settings.model,
            self.cached(),
        );
        modes.turn_output = self.turn_output;
        modes
    }

    pub(super) fn context_budget(&self) -> Result<ContextBudget, super::Error> {
        let entry = self.cached();
        let preferences = &self.preferences().effective;
        let provider = self.settings.provider.name();
        let model = &self.settings.model;
        let compaction = preferences.compaction_threshold;
        preferences
            .window(provider, model, entry)
            .map_err(super::Error::Context)?
            .and_then(NonZeroU64::new)
            .map(|window| ContextBudget::new(window, compaction))
            .ok_or_else(|| {
                let reason = match &self.catalog {
                    Catalog::Failed { reason, .. } => format!("its model list could not be loaded: {reason}"),
                    _ => "its model list does not report it".into(),
                };
                super::Error::UnknownWindow(format!(
                    "the context window of {model} on {provider} is unknown ({reason}); set it with /settings, or as models.{provider}.{model}.context_window in {}",
                    self.store.config_dir().join("settings.json").display()
                ))
            })
    }

    pub(super) fn configure_tools(&mut self, context: &tool::Context) {
        context.route_web(self.web_route(context.diagnostics.clone()));
        self.turn_output = None;
        let mut routes = std::collections::BTreeMap::new();
        if context.confinement().network() != tool::Network::Off {
            let preferences = &self.preferences().effective;
            for (&kind, generator) in &preferences.generation {
                if generator.in_turn(kind, &self.settings.provider, &self.settings.model) {
                    self.turn_output = Some(kind);
                    continue;
                }
                let Ok(provider) =
                    provider::Provider::named(generator.provider(), self.store.config_dir())
                else {
                    continue;
                };
                if !generator.supported_by(&provider, kind) {
                    continue;
                }
                let text_output = generator.model().and_then(|model| {
                    preferences.media_override(&provider, model, provider::Capability::TextOutput)
                });
                routes.insert(
                    kind,
                    Arc::new(provider::GeneratorRoute {
                        client: self.client.clone(),
                        store: self.store.clone(),
                        text_output,
                        provider,
                        target: generator.clone(),
                    }),
                );
            }
        }
        context.route_generators(routes);
    }

    fn web_route(
        &self,
        diagnostics: Option<std::sync::Arc<crate::diagnostics::Log>>,
    ) -> Option<WebRoute> {
        let preferences = &self.preferences().effective;
        let choice = preferences.search.as_ref()?;
        let provider = provider::Provider::named(&choice.provider, self.store.config_dir()).ok()?;
        provider.capabilities().web_search.then(|| WebRoute {
            client: self.client.clone(),
            store: self.store.clone(),
            provider,
            model: choice.model.clone(),
            effort: choice.effort.clone(),
            summaries: preferences.reasoning_summaries.enabled(),
            diagnostics,
        })
    }

    pub(super) fn request<'a>(
        &'a self,
        history: provider::History<'a>,
        tools: &'a [tool::Definition],
        instructions: &'a str,
        cache: Option<crate::provider::Cache<'a>>,
    ) -> Request<'a> {
        let entry = self.cached();
        let preferences = &self.preferences().effective;
        Request {
            provider: &self.settings.provider,
            model: &self.settings.model,
            instructions,
            history,
            tools: provider::Tools::Functions(tools),
            modalities: self.modalities(),
            tool_input: preferences.tool_input(self.settings.provider.name()),
            service_tier: self
                .settings
                .provider
                .effective_tier(entry, preferences.service_tier.as_deref()),
            reasoning_effort: self
                .settings
                .reasoning_effort
                .as_deref()
                .or_else(|| entry.and_then(|model| model.default_effort.as_deref())),
            summaries: preferences.reasoning_summaries.enabled()
                && self
                    .settings
                    .provider
                    .supports_summaries(entry, self.settings.reasoning_effort.as_deref()),
            verbosity: self.settings.provider.default_verbosity(entry),
            image_detail: self.settings.provider.default_image_detail(entry),
            max_output_tokens: entry.and_then(|model| model.max_output_tokens),
            cache,
        }
    }

    pub(super) async fn prefer(
        &mut self,
        change: &Change,
        cwd: &Path,
        confinement: Confinement,
        mcp_pending: bool,
    ) -> Result<Preferred, String> {
        if let Change::ServiceTier(tier) = change {
            if let Some(value) = tier {
                self.entry().await;
                self.catalog.validate_tier(&self.settings, value)?;
            }
            self.preferences.set_tier(tier.clone());
            return Ok(Preferred {
                confinement: None,
                warning: None,
            });
        }
        if let Change::ContextWindow {
            provider, model, ..
        } = change
        {
            if provider != self.settings.provider.name() || model != &self.settings.model {
                return Err("context window edit belongs to another model".into());
            }
            let entry = self.entry().await.cloned();
            let mut proposed = self.preferences().effective.clone();
            change.apply(&mut proposed)?;
            proposed.window(provider, model, entry.as_ref())?;
        }
        let config = self.store.config_dir().to_owned();
        let cwd = cwd.to_owned();
        let retry_mcp = mcp_pending && matches!(change, Change::Sandbox(_) | Change::Network(_));
        let (confinement, warning) = self
            .preferences
            .save(self.store.config_dir(), change, move |effective| {
                let next = effective.permissions.confinement()?;
                if next == confinement && !retry_mcp {
                    return Ok(None);
                }
                tool::check_confinement(&cwd, &config, next)?;
                Ok(Some((
                    next,
                    crate::mcp::Config::load(&crate::mcp::path(&config))?,
                )))
            })
            .await?;
        Ok(Preferred {
            confinement,
            warning,
        })
    }
}

#[cfg(test)]
impl Routing {
    pub(super) fn assume(&mut self, entry: Option<Model>) {
        self.catalog = Catalog::Looked(entry);
    }
}
