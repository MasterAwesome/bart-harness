use std::{num::NonZeroU64, path::Path, time::Duration};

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
    preferences: Current,
    pub(super) catalog: Catalog,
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
    ) -> Result<Self, String> {
        if settings.reasoning_effort.as_deref() != Some(provider::PERSISTENT) {
            return Ok(Self::NotLooked);
        }
        if settings.provider.protocol() != provider::Protocol::Responses {
            return Err("persistent reasoning requires a Responses provider".into());
        }
        let catalog = Self::load(client, store, settings, true).await;
        catalog.validate(settings)?;
        Ok(catalog)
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
        preferences: Current,
        cwd: std::path::PathBuf,
    ) -> Self {
        Self {
            client,
            transport: crate::provider::Transport::new(cwd),
            store,
            settings,
            preferences,
            catalog: Catalog::NotLooked,
        }
    }

    pub(super) fn settings(&self) -> &Settings {
        &self.settings
    }

    pub(super) fn preferences(&self) -> &Current {
        &self.preferences
    }

    pub(super) fn select(&mut self, settings: Settings, catalog: Catalog) {
        if self.settings.provider != settings.provider || self.settings.model != settings.model {
            self.preferences.effective.service_tier = None;
        }
        self.settings = settings;
        self.catalog = catalog;
    }

    pub(super) async fn entry(&mut self) -> Option<&Model> {
        if matches!(self.catalog, Catalog::NotLooked)
            || matches!(self.catalog, Catalog::Failed { retry_at, .. } if Instant::now() >= retry_at)
        {
            let retry = self
                .preferences
                .effective
                .context_override(self.settings.provider.name(), &self.settings.model)
                .is_none();
            self.catalog = Catalog::load(&self.client, &self.store, &self.settings, retry).await;
        }
        self.cached()
    }

    pub(super) fn cached(&self) -> Option<&Model> {
        match &self.catalog {
            Catalog::Looked(entry) => entry.as_ref(),
            Catalog::NotLooked | Catalog::Failed { .. } => None,
        }
    }

    pub(super) fn validate_effort(&self) -> Result<(), super::Error> {
        self.catalog
            .validate(&self.settings)
            .map_err(super::Error::Unsupported)
    }

    pub(super) fn modalities(&self) -> provider::Modalities {
        self.preferences.effective.modalities(
            &self.settings.provider,
            &self.settings.model,
            self.cached(),
        )
    }

    pub(super) fn context_budget(&self) -> Result<ContextBudget, super::Error> {
        let entry = self.cached();
        let preferences = &self.preferences.effective;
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

    pub(super) fn web_route(
        &self,
        diagnostics: Option<std::sync::Arc<crate::diagnostics::Log>>,
    ) -> Option<WebRoute> {
        let choice = self.preferences.effective.search.as_ref()?;
        let provider = provider::Provider::named(&choice.provider, self.store.config_dir()).ok()?;
        provider.capabilities().web_search.then(|| WebRoute {
            client: self.client.clone(),
            store: self.store.clone(),
            provider,
            model: choice.model.clone(),
            effort: choice.effort.clone(),
            summaries: self.preferences.effective.reasoning_summaries.enabled(),
            diagnostics,
        })
    }

    pub(super) fn request<'a>(
        &'a self,
        history: &'a [crate::history::Message],
        tools: &'a [tool::Definition],
        instructions: &'a str,
        cache: Option<crate::provider::Cache<'a>>,
    ) -> Request<'a> {
        let entry = self.cached();
        Request {
            provider: &self.settings.provider,
            model: &self.settings.model,
            instructions,
            history,
            tools: provider::Tools::Functions(tools),
            modalities: self.modalities(),
            tool_input: self
                .preferences
                .effective
                .tool_input(self.settings.provider.name()),
            service_tier: self
                .settings
                .provider
                .effective_tier(entry, self.preferences.effective.service_tier.as_deref()),
            reasoning_effort: self
                .settings
                .reasoning_effort
                .as_deref()
                .or_else(|| entry.and_then(|model| model.default_effort.as_deref())),
            summaries: self.preferences.effective.reasoning_summaries.enabled()
                && entry.and_then(|model| model.summaries).unwrap_or_else(|| {
                    self.settings.provider.protocol() != provider::Protocol::Responses
                        || self.settings.reasoning_effort.is_some()
                        || entry.is_some_and(|model| {
                            model.default_effort.is_some() || !model.efforts().is_empty()
                        })
                }),
            verbosity: entry.and_then(|model| model.verbosity.as_deref()),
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
            self.preferences.effective.service_tier.clone_from(tier);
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
            let mut proposed = self.preferences.effective.clone();
            change.apply(&mut proposed)?;
            proposed.window(provider, model, entry.as_ref())?;
        }
        let config = self.store.config_dir().to_owned();
        let lock = crate::persist::lock(&config.join("settings.json"))
            .await
            .map_err(|error| format!("cannot lock settings: {error}"))?;
        let mut preferences = self.preferences.clone();
        let change = change.clone();
        let cwd = cwd.to_owned();
        let (preferences, preferred) = tokio::task::spawn_blocking(move || {
            let _lock = lock;
            preferences.saved = crate::preferences::Preferences::load(&config)
                .map_err(|error| format!("cannot read settings: {error}"))?;
            preferences.apply(&change)?;
            let next = preferences.effective.permissions.confinement()?;
            let retry_mcp = mcp_pending
                && matches!(
                    change,
                    Change::Sandbox(_)
                        | Change::Network(_)
                        | Change::Approval(_)
                        | Change::Reviewer(_)
                );
            let confinement = if next == confinement && !retry_mcp {
                None
            } else {
                tool::check_confinement(&cwd, &config, next)?;
                Some((next, crate::mcp::Config::load(&crate::mcp::path(&config))?))
            };
            let warning = match preferences.saved.save(&config) {
                Ok(()) => None,
                Err(crate::persist::ReplaceError::Replaced(error)) => Some(format!(
                    "settings applied, but crash durability is uncertain: {error}"
                )),
                Err(crate::persist::ReplaceError::Unchanged(error)) => {
                    return Err(format!("cannot save settings: {error}"));
                }
            };
            Ok::<_, String>((
                preferences,
                Preferred {
                    confinement,
                    warning,
                },
            ))
        })
        .await
        .map_err(|error| format!("settings worker failed: {error}"))??;
        self.preferences = preferences;
        Ok(preferred)
    }
}

#[cfg(test)]
impl Routing {
    pub(super) fn assume(&mut self, entry: Option<Model>) {
        self.catalog = Catalog::Looked(entry);
    }

    pub(super) fn preferences_mut(&mut self) -> &mut Current {
        &mut self.preferences
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        provider::{Custom, HttpProtocol, Provider},
        tool::test_support::TempDir,
    };

    #[tokio::test]
    async fn service_tier_is_session_ephemeral_and_resets_on_model_switch() {
        let dir = TempDir::new("routing-service-tier");
        let p = Provider::custom(
            "p",
            &Custom {
                protocol: HttpProtocol::Responses,
                url: "https://fixture.invalid/v1".into(),
                key: false,
            },
        )
        .unwrap();
        let mut routing = Routing::new(
            Client::new(),
            Store::new(dir.path().join("auth.json")),
            Settings {
                provider: p.clone(),
                model: "m1".into(),
                reasoning_effort: None,
            },
            Current::default(),
            dir.path().to_path_buf(),
        );
        routing
            .prefer(
                &Change::ServiceTier(Some("flex".into())),
                dir.path(),
                Confinement::Unrestricted,
                false,
            )
            .await
            .unwrap();
        assert_eq!(
            routing.preferences().effective.service_tier.as_deref(),
            Some("flex")
        );
        assert!(!dir.path().join("settings.json").exists());

        routing.select(
            Settings {
                provider: p.clone(),
                model: "m1".into(),
                reasoning_effort: Some("high".into()),
            },
            Catalog::NotLooked,
        );
        assert_eq!(
            routing.preferences().effective.service_tier.as_deref(),
            Some("flex")
        );

        routing.select(
            Settings {
                provider: p,
                model: "m2".into(),
                reasoning_effort: None,
            },
            Catalog::NotLooked,
        );
        assert_eq!(routing.preferences().effective.service_tier, None);
    }
}
