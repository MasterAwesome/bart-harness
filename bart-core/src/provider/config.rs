use std::{
    collections::BTreeMap,
    io,
    path::{Path, PathBuf},
};

use serde_json::value::{RawValue, to_raw_value};

use super::{Auth, Custom, Provider};
use crate::{
    auth::{self, Binding, Credential, CredentialSource},
    persist,
    runtime::Services,
};

const MAX_PROVIDERS_BYTES: u64 = 64 * 1024;

impl Provider {
    pub fn named(name: &str, config_dir: &Path) -> Result<Self, String> {
        match name {
            "chatgpt" => return Self::builtin(),
            "claude" => return Ok(Self::claude()),
            _ => {}
        }
        let raw = load_custom(config_dir)
            .map_err(|error| configuration(&error))?
            .remove(name)
            .ok_or_else(|| format!("no provider named {name}"))?;
        let custom: Custom = serde_json::from_str(raw.get())
            .map_err(|error| format!("{}: {error}", providers_path(config_dir).display()))?;
        Self::custom(name, &custom)
    }
}

pub fn all(config_dir: &Path) -> Result<Vec<Provider>, String> {
    let custom = load_custom(config_dir).map_err(|error| configuration(&error))?;
    [Provider::builtin()?, Provider::claude()]
        .into_iter()
        .map(Ok)
        .chain(custom.into_iter().map(|(name, raw)| {
            let custom: Custom = serde_json::from_str(raw.get())
                .map_err(|error| format!("{}: {error}", providers_path(config_dir).display()))?;
            Provider::custom(&name, &custom)
                .map_err(|error| format!("{}: {error}", providers_path(config_dir).display()))
        }))
        .collect()
}

fn configuration(error: &io::Error) -> String {
    format!("cannot read the provider configuration: {error}")
}

#[must_use]
pub(crate) fn is_builtin(name: &str) -> bool {
    matches!(name, "chatgpt" | "claude")
}

fn providers_path(config_dir: &Path) -> PathBuf {
    config_dir.join("providers.json")
}

fn load_custom(config_dir: &Path) -> io::Result<BTreeMap<String, Box<RawValue>>> {
    match persist::read(&providers_path(config_dir), MAX_PROVIDERS_BYTES)? {
        Some(bytes) => serde_json::from_slice(&bytes).map_err(io::Error::other),
        None => Ok(BTreeMap::new()),
    }
}

pub async fn save_chatgpt(
    services: &Services,
    tokens: auth::chatgpt::Tokens,
) -> Result<(), String> {
    commit_identity(services, "chatgpt", Some(Credential::Chatgpt(tokens)), None)
        .await
        .map(drop)
}

pub async fn configure(
    services: &Services,
    name: &str,
    custom: Option<Custom>,
    source: Option<CredentialSource>,
    read_key: impl FnOnce() -> Result<String, String>,
) -> Result<&'static str, String> {
    let config = services.config_dir();
    let provider = match &custom {
        Some(custom) => Provider::custom(name, custom)?,
        None => Provider::named(name, config)?,
    };
    let (credential, saved) =
        match (provider.auth(), source) {
            (Auth::ApiKey(endpoint), Some(source)) => {
                let saved = match source {
                    CredentialSource::Command { .. } => "key command",
                    CredentialSource::Headers { .. } => "credentials",
                };
                let binding = Binding {
                    endpoint: endpoint.to_string(),
                    source,
                };
                binding.verify(services).await?;
                (Some(Credential::Bound(binding)), saved)
            }
            (Auth::ApiKey(_), None) => {
                let key = auth::api_key(&read_key()?).map_err(|error| error.to_string())?;
                (Some(Credential::ApiKey { key }), "credentials")
            }
            (_, Some(CredentialSource::Command { .. })) => {
                return Err("--key-command is for providers that take an API key".into());
            }
            (_, Some(CredentialSource::Headers { .. })) => {
                return Err("custom headers are for API key providers".into());
            }
            (Auth::External, None) => return Err(
                "Configure authentication in Claude Code; Bart does not manage Claude credentials."
                    .into(),
            ),
            (Auth::Chatgpt, None) => return Err(provider.login_hint()),
            (Auth::None, None) => (None, "keyless provider"),
        };
    let update = match custom {
        Some(custom) => Some(
            CustomUpdate::prepare(config, name, Some(custom))
                .await
                .map_err(|error| format!("cannot prepare the provider: {error}"))?,
        ),
        None => None,
    };
    commit_identity(services, name, credential, update.as_ref()).await?;
    Ok(saved)
}

pub(crate) struct CustomUpdate {
    path: PathBuf,
    _lock: persist::Lock,
    after: Vec<u8>,
    changed: bool,
}

impl CustomUpdate {
    pub(crate) async fn prepare(
        config_dir: &Path,
        name: &str,
        custom: Option<Custom>,
    ) -> io::Result<Self> {
        let path = providers_path(config_dir);
        let lock = persist::lock(&path).await?;
        let before = persist::read(&path, MAX_PROVIDERS_BYTES)?;
        let mut providers: BTreeMap<String, Box<RawValue>> = before
            .as_ref()
            .map(|bytes| serde_json::from_slice(bytes))
            .transpose()?
            .unwrap_or_default();
        let changed = match custom {
            Some(custom) => {
                let value = to_raw_value(&custom).map_err(io::Error::other)?;
                providers.insert(name.into(), value);
                true
            }
            None => providers.remove(name).is_some(),
        };
        let after = serde_json::to_vec_pretty(&providers)?;
        if after.len() as u64 > MAX_PROVIDERS_BYTES {
            return Err(io::Error::other(
                "the provider configuration would pass 64 KiB; it is unchanged",
            ));
        }
        Ok(Self {
            path,
            _lock: lock,
            after,
            changed,
        })
    }

    pub(crate) fn save(&self) -> Result<(), String> {
        if self.changed {
            persist::replace(&self.path, &self.after).map_err(|error| {
                let state = match &error {
                    persist::ReplaceError::Unchanged(_) => "the previous provider configuration remains unchanged",
                    persist::ReplaceError::Replaced(_) => "the provider configuration replacement is visible, but its durability is uncertain",
                };
                format!("cannot write provider configuration: {error}; {state}")
            })?;
        }
        Ok(())
    }
}

pub(super) async fn commit_identity(
    services: &Services,
    name: &str,
    credential: Option<Credential>,
    update: Option<&CustomUpdate>,
) -> Result<bool, String> {
    let locked = services
        .store()
        .lock()
        .await
        .map_err(|error| error.to_string())?;
    let mut after = locked.load().map_err(|error| error.to_string())?;
    let saving = credential.is_some();
    let previous = match credential {
        Some(value) => after.providers.insert(name.to_owned(), value),
        None => after.providers.remove(name),
    };
    locked
        .save(&after)
        .map_err(|error| format!("{error}; provider configuration was not changed"))?;
    if let Some(Credential::Chatgpt(old)) = &previous {
        services.providers.cookies.remove(&old.account_id);
    }
    if let Some(update) = update {
        update.save().map_err(|error| {
            let state = match (saving, previous.is_some()) {
                (true, _) => "credentials were saved",
                (false, true) => "credentials were removed",
                (false, false) => "no credentials were stored",
            };
            format!("{error}; {state} for {name}")
        })?;
    }
    Ok(previous.is_some())
}

pub async fn logout(services: &Services, name: &str) -> Result<&'static str, String> {
    let config = services.config_dir();
    let update = CustomUpdate::prepare(config, name, None)
        .await
        .map_err(|error| {
            format!("cannot prepare provider removal: {error}; credentials were not changed")
        })?;
    let had_credential = commit_identity(services, name, None, Some(&update)).await?;
    let done = match (had_credential, update.changed) {
        (false, false) => return Err(format!("nothing is stored for {name}")),
        (true, true) => "provider and its key",
        (true, false) => "credentials",
        (false, true) => "provider",
    };
    Ok(done)
}
