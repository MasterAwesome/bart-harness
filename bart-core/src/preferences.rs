use std::{collections::BTreeMap, io, path::Path, sync::Arc};

use crate::{
    confinement::Network,
    provider::{Capability, Generation, GenerationMethod, Generator, Modalities, Model, Provider},
};
use serde::{Deserialize, Serialize};
use tokio::sync::watch;

const MAX_BYTES: u64 = 64 * 1024;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "kebab-case")]
pub enum ReasoningText {
    #[default]
    Inline,
    Details,
    Off,
}

impl ReasoningText {
    #[must_use]
    pub fn enabled(self) -> bool {
        self != Self::Off
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "kebab-case")]
pub enum InputMode {
    #[default]
    Function,
    Custom,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum Python {
    #[default]
    System,
    Managed,
    Custom(std::path::PathBuf),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Serialize)]
#[serde(transparent)]
pub struct CompactionThreshold(Option<u8>);

impl CompactionThreshold {
    pub const MIN: u8 = 40;
    pub const DEFAULT: Self = Self(None);
    pub const MAX: u8 = 85;
    pub const STEP: u8 = 5;

    fn is_auto(&self) -> bool {
        self.0.is_none()
    }

    #[must_use]
    pub const fn new(percent: u8) -> Option<Self> {
        if percent >= Self::MIN && percent <= Self::MAX {
            Some(Self(Some(percent)))
        } else {
            None
        }
    }

    #[must_use]
    pub const fn percent(self) -> Option<u8> {
        self.0
    }

    #[must_use]
    pub const fn step(self, backwards: bool) -> Self {
        let Some(percent) = self.0 else {
            return Self(Some(if backwards { Self::MAX } else { Self::MIN }));
        };
        let next = if backwards {
            (percent - 1) / Self::STEP * Self::STEP
        } else {
            (percent / Self::STEP + 1) * Self::STEP
        };
        match Self::new(next) {
            Some(threshold) => threshold,
            None => Self::DEFAULT,
        }
    }
}

impl Default for CompactionThreshold {
    fn default() -> Self {
        Self::DEFAULT
    }
}

impl<'de> Deserialize<'de> for CompactionThreshold {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let Some(value) = Option::<u8>::deserialize(deserializer)? else {
            return Ok(Self::DEFAULT);
        };
        Self::new(value).ok_or_else(|| {
            serde::de::Error::custom(format!(
                "compaction_threshold must be between {} and {}",
                Self::MIN,
                Self::MAX
            ))
        })
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Deserialize, Serialize)]
#[serde(default)]
pub struct Preferences {
    #[serde(skip_serializing_if = "BTreeMap::is_empty")]
    pub models: BTreeMap<String, BTreeMap<String, ModelPreferences>>,
    #[serde(skip_serializing_if = "BTreeMap::is_empty")]
    pub tool_input: BTreeMap<String, InputMode>,
    pub permissions: Permissions,
    #[serde(skip)]
    pub service_tier: Option<String>,
    #[serde(skip_serializing_if = "CompactionThreshold::is_auto")]
    pub compaction_threshold: CompactionThreshold,
    pub wait_for_reset: bool,
    pub reasoning_summaries: ReasoningText,
    pub diffs: bool,
    pub subagents: bool,
    pub python: Python,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub search: Option<crate::choice::Choice>,
    #[serde(skip_serializing_if = "BTreeMap::is_empty")]
    pub generation: BTreeMap<Generation, Generator>,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Deserialize, Serialize)]
#[serde(default, deny_unknown_fields)]
pub struct Permissions {
    pub approval: crate::approval::Approval,
    pub sandbox: Sandbox,
}

#[derive(Clone, Debug, PartialEq, Eq, Deserialize, Serialize)]
#[serde(default, deny_unknown_fields)]
pub struct Sandbox {
    pub enabled: bool,
    pub network: crate::confinement::Network,
}

impl Default for Sandbox {
    fn default() -> Self {
        Self {
            enabled: false,
            network: crate::confinement::Network::On,
        }
    }
}

impl Permissions {
    pub fn confinement(&self) -> Result<crate::confinement::Confinement, String> {
        if !self.sandbox.enabled {
            return Ok(crate::confinement::Confinement::Unrestricted);
        }
        if !cfg!(target_os = "linux") {
            return Err("sandbox needs Linux".into());
        }
        Ok(crate::confinement::Confinement::Jailed(
            self.sandbox.network,
        ))
    }
}

impl Default for Preferences {
    fn default() -> Self {
        Self {
            models: BTreeMap::new(),
            tool_input: BTreeMap::new(),
            permissions: Permissions::default(),
            service_tier: None,
            compaction_threshold: CompactionThreshold::DEFAULT,
            wait_for_reset: true,
            reasoning_summaries: ReasoningText::Inline,
            diffs: true,
            subagents: true,
            python: Python::System,
            search: None,
            generation: BTreeMap::new(),
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Deserialize, Serialize)]
#[serde(try_from = "u64")]
pub struct ContextWindow(u64);

impl TryFrom<u64> for ContextWindow {
    type Error = String;

    fn try_from(value: u64) -> Result<Self, String> {
        const MINIMUM: u64 = 10_000;
        if value < MINIMUM {
            return Err(format!(
                "context window must be at least the minimum of {MINIMUM} tokens"
            ));
        }
        Ok(Self(value))
    }
}

impl ContextWindow {
    pub fn get(self) -> u64 {
        self.0
    }

    pub(crate) fn validate(self, catalog: Option<&Model>) -> Result<(), String> {
        if let Some(maximum) = catalog.and_then(|m| m.max_context_window)
            && self.get() > maximum
        {
            return Err(format!(
                "context window exceeds the maximum of {maximum} tokens"
            ));
        }
        Ok(())
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
#[derive(Default)]
pub struct ModelPreferences {
    #[serde(skip_serializing_if = "Option::is_none")]
    context_window: Option<ContextWindow>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    media: BTreeMap<String, BTreeMap<Capability, bool>>,
}

pub struct Capabilities<'a> {
    provider: &'a Provider,
    model: &'a str,
    detected: Modalities,
    overrides: Option<&'a BTreeMap<Capability, bool>>,
    native: Option<(Generation, GenerationMethod)>,
}

pub struct Support {
    pub detected: Option<bool>,
    pub automatic: Option<bool>,
    pub setting: Option<bool>,
}

impl Support {
    pub fn editable(&self) -> bool {
        self.detected != Some(false)
    }

    pub fn assumed(&self) -> bool {
        self.detected.is_none() && self.setting.is_none() && self.automatic == Some(true)
    }

    pub fn effective(&self) -> Option<bool> {
        if self.editable() {
            self.setting.or(self.automatic)
        } else {
            Some(false)
        }
    }
}

impl Capabilities<'_> {
    pub fn get(&self, key: Capability) -> Support {
        let detected = self.detected.get(key);
        let default_on = matches!(
            key,
            Capability::Image | Capability::FunctionCalling | Capability::TextOutput
        );
        let setting = self
            .overrides
            .filter(|_| Capability::INPUTS.contains(&key) || Capability::CONTROLS.contains(&key))
            .and_then(|settings| settings.get(&key).copied());
        Support {
            detected,
            automatic: detected.or(default_on.then_some(true)),
            setting,
        }
    }

    pub fn controls(&self) -> impl Iterator<Item = Capability> + use<> {
        let mixed = self
            .native
            .is_some_and(|(_, method)| method != GenerationMethod::Hosted);
        Capability::INPUTS.into_iter().chain(
            Capability::CONTROLS
                .into_iter()
                .filter(move |&key| key != Capability::TextOutput || mixed),
        )
    }

    pub fn change(&self, key: Capability, setting: Option<bool>) -> Change {
        Change::Media {
            provider: self.provider.name().to_owned(),
            model: self.model.to_owned(),
            scope: self.provider.media_scope(),
            key,
            setting,
        }
    }

    pub fn modalities(&self, network: Network) -> Modalities {
        let mut modes = self.detected;
        for key in Capability::INPUTS.into_iter().chain(Capability::CONTROLS) {
            if let Some(value) = self.get(key).effective() {
                modes.set(key, value);
            }
        }
        if network != Network::Off {
            modes.turn_output = self.native.map(|(kind, _)| kind);
        }
        modes
    }
}

impl Preferences {
    #[must_use]
    pub fn tool_input(&self, provider: &str) -> InputMode {
        self.tool_input.get(provider).copied().unwrap_or_default()
    }

    pub fn capabilities<'a>(
        &'a self,
        provider: &'a Provider,
        model: &'a str,
        catalog: Option<&Model>,
    ) -> Capabilities<'a> {
        let overrides = self
            .models
            .get(provider.name())
            .and_then(|models| models.get(model))
            .filter(|entry| !entry.media.is_empty())
            .and_then(|entry| entry.media.get(&provider.media_scope()));
        let native = self.generation.iter().find_map(|(&kind, generator)| {
            generator
                .in_turn(kind, provider, model)
                .then_some((kind, generator.method()))
        });
        Capabilities {
            provider,
            model,
            detected: provider.detected(catalog),
            overrides,
            native,
        }
    }

    pub fn context_override(&self, provider: &str, model: &str) -> Option<ContextWindow> {
        self.models.get(provider)?.get(model)?.context_window
    }

    pub fn window(
        &self,
        provider: &str,
        model: &str,
        catalog: Option<&Model>,
    ) -> Result<Option<u64>, String> {
        if let Some(value) = self.context_override(provider, model) {
            value.validate(catalog)?;
            return Ok(Some(value.get()));
        }
        Ok(catalog.and_then(|m| m.context_window))
    }

    pub fn load(config: &Path) -> io::Result<Self> {
        let path = config.join("settings.json");
        match crate::persist::read(&path, MAX_BYTES)? {
            Some(bytes) => serde_json::from_slice(&bytes)
                .map_err(|error| io::Error::other(format!("{}: {error}", path.display()))),
            None => Ok(Self::default()),
        }
    }

    pub fn save(&self, config: &Path) -> Result<(), crate::ReplaceError> {
        crate::persist::replace_pretty_json(&config.join("settings.json"), self, MAX_BYTES)
    }
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Current {
    pub saved: Preferences,
    pub effective: Preferences,
}

impl Current {
    pub fn override_permissions(
        &mut self,
        approval: Option<crate::approval::Mode>,
        jail: Option<crate::confinement::Network>,
    ) -> Result<(), &'static str> {
        if let Some(mode) = approval {
            self.effective.permissions.approval.set_mode(mode)?;
        }
        if let Some(network) = jail {
            self.effective.permissions.sandbox.enabled = true;
            if network == crate::confinement::Network::Off {
                self.effective.permissions.sandbox.network = network;
            }
        }
        Ok(())
    }

    pub fn load(config: &Path) -> io::Result<Self> {
        let saved = Preferences::load(config)?;
        Ok(Self {
            effective: saved.clone(),
            saved,
        })
    }

    pub fn apply(&mut self, change: &Change) -> Result<(), &'static str> {
        if !matches!(change, Change::ServiceTier(_)) {
            change.apply(&mut self.saved)?;
        }
        change.apply(&mut self.effective)
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Change {
    Media {
        provider: String,
        model: String,
        scope: String,
        key: Capability,
        setting: Option<bool>,
    },
    ContextWindow {
        provider: String,
        model: String,
        tokens: Option<ContextWindow>,
    },
    Approval(crate::approval::Mode),
    Reviewer(crate::choice::Choice),
    Sandbox(bool),
    Network(crate::confinement::Network),
    ServiceTier(Option<String>),
    CompactionThreshold(CompactionThreshold),
    ToolInput {
        provider: String,
        mode: InputMode,
    },
    WaitForReset(bool),
    ReasoningSummaries(ReasoningText),
    Diffs(bool),
    Subagents(bool),
    Python(Python),
    Search(Option<crate::choice::Choice>),
    Generator(Generation, Option<Generator>),
}

impl Change {
    #[must_use]
    pub fn live(&self) -> bool {
        matches!(self, Self::Approval(_) | Self::Reviewer(_) | Self::Diffs(_))
    }

    pub fn apply(&self, preferences: &mut Preferences) -> Result<(), &'static str> {
        match self {
            Self::ContextWindow {
                provider, model, ..
            }
            | Self::Media {
                provider, model, ..
            } => {
                let models = preferences.models.entry(provider.clone()).or_default();
                let entry = models.entry(model.clone()).or_default();
                if let Self::Media {
                    scope,
                    key,
                    setting,
                    ..
                } = self
                {
                    if let Some(setting) = setting {
                        entry
                            .media
                            .entry(scope.clone())
                            .or_default()
                            .insert(*key, *setting);
                    } else if let Some(overrides) = entry.media.get_mut(scope) {
                        overrides.remove(key);
                        if overrides.is_empty() {
                            entry.media.remove(scope);
                        }
                    }
                } else if let Self::ContextWindow { tokens, .. } = self {
                    entry.context_window = *tokens;
                }
                if *entry == ModelPreferences::default() {
                    models.remove(model);
                }
                if models.is_empty() {
                    preferences.models.remove(provider);
                }
            }
            Self::Approval(mode) => return preferences.permissions.approval.set_mode(*mode),
            Self::Reviewer(reviewer) => preferences.permissions.approval.auto(reviewer.clone()),
            Self::Sandbox(enabled) => preferences.permissions.sandbox.enabled = *enabled,
            Self::Network(network) => preferences.permissions.sandbox.network = *network,
            Self::ToolInput { provider, mode } => {
                if *mode == InputMode::default() {
                    preferences.tool_input.remove(provider);
                } else {
                    preferences.tool_input.insert(provider.clone(), *mode);
                }
            }
            Self::ServiceTier(tier) => preferences.service_tier.clone_from(tier),
            Self::CompactionThreshold(threshold) => preferences.compaction_threshold = *threshold,
            Self::WaitForReset(enabled) => preferences.wait_for_reset = *enabled,
            Self::ReasoningSummaries(mode) => preferences.reasoning_summaries = *mode,
            Self::Python(runtime) => preferences.python.clone_from(runtime),
            Self::Diffs(enabled) => preferences.diffs = *enabled,
            Self::Subagents(enabled) => preferences.subagents = *enabled,
            Self::Search(route) => preferences.search.clone_from(route),
            Self::Generator(kind, choice) => {
                if let Some(generator) = choice {
                    preferences.generation.insert(*kind, generator.clone());
                } else {
                    preferences.generation.remove(kind);
                }
            }
        }
        Ok(())
    }
}

#[derive(Clone)]
pub(crate) struct State(watch::Sender<Arc<Current>>);

impl From<Current> for State {
    fn from(current: Current) -> Self {
        Arc::new(current).into()
    }
}

impl From<Arc<Current>> for State {
    fn from(current: Arc<Current>) -> Self {
        Self(watch::channel(current).0)
    }
}

impl State {
    pub(crate) fn snapshot(&self) -> Arc<Current> {
        Arc::clone(&self.0.borrow())
    }

    pub(crate) fn subscribe(&self) -> watch::Receiver<Arc<Current>> {
        self.0.subscribe()
    }

    pub(crate) fn set_tier(&self, tier: Option<String>) {
        self.0.send_if_modified(|current| {
            if current.effective.service_tier == tier {
                return false;
            }
            Arc::make_mut(current).effective.service_tier = tier;
            true
        });
    }

    #[cfg(test)]
    pub(crate) fn modify(&self, change: impl FnOnce(&mut Current)) {
        self.0.send_modify(|state| change(Arc::make_mut(state)));
    }

    pub(crate) async fn save<T: Send + 'static>(
        &self,
        config: &Path,
        change: &Change,
        prepare: impl FnOnce(&Preferences) -> Result<T, String> + Send + 'static,
    ) -> Result<(T, Option<String>), String> {
        let config = config.to_owned();
        let lock = crate::persist::lock(&config.join("settings.json"))
            .await
            .map_err(|error| format!("cannot lock settings: {error}"))?;
        let state = self.clone();
        let change = change.clone();
        tokio::task::spawn_blocking(move || {
            let _lock = lock;
            let mut next = Current {
                saved: Preferences::load(&config)
                    .map_err(|error| format!("cannot read settings: {error}"))?,
                effective: state.snapshot().effective.clone(),
            };
            next.apply(&change)?;
            let prepared = prepare(&next.effective)?;
            let warning = match next.saved.save(&config) {
                Ok(()) => None,
                Err(crate::ReplaceError::Replaced(error)) => Some(format!(
                    "settings applied, but crash durability is uncertain: {error}"
                )),
                Err(crate::ReplaceError::Unchanged(error)) => {
                    return Err(format!("cannot save settings: {error}"));
                }
            };
            state.0.send_modify(|published| {
                next.effective
                    .service_tier
                    .clone_from(&published.effective.service_tier);
                *published = Arc::new(next);
            });
            Ok((prepared, warning))
        })
        .await
        .map_err(|error| format!("settings worker failed: {error}"))?
    }
}

#[cfg(test)]
mod tests;
