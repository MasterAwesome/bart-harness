use std::{
    io,
    path::{Path, PathBuf},
};

use serde::{Deserialize, Serialize};

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Choice {
    pub provider: String,
    pub model: String,
    pub effort: Option<String>,
}

impl From<&crate::record::Meta> for Choice {
    fn from(meta: &crate::record::Meta) -> Self {
        Self {
            provider: meta.provider.clone(),
            model: meta.model.clone(),
            effort: meta.effort.clone(),
        }
    }
}

impl Choice {
    pub(crate) fn settings(self, config: &Path) -> Result<crate::agent::Settings, String> {
        Ok(crate::agent::Settings {
            provider: crate::provider::Provider::named(&self.provider, config)?,
            model: self.model,
            reasoning_effort: self.effort,
        })
    }
}

const MAX_BYTES: u64 = 4096;

fn path(state_dir: &Path) -> PathBuf {
    state_dir.join("last-choice.json")
}

pub fn load(state_dir: &Path) -> io::Result<Option<Choice>> {
    let path = path(state_dir);
    crate::persist::read(&path, MAX_BYTES)?
        .map(|bytes| {
            serde_json::from_slice(&bytes)
                .map_err(|error| io::Error::other(format!("{}: {error}", path.display())))
        })
        .transpose()
}

pub fn save(state_dir: &Path, choice: &Choice) -> Result<(), crate::ReplaceError> {
    crate::persist::replace_json(&path(state_dir), choice, MAX_BYTES)
}

pub async fn remember(state: &Path, settings: &crate::agent::Settings) -> Result<(), String> {
    let state = state.to_owned();
    let choice = settings.choice();
    tokio::task::spawn_blocking(move || save(&state, &choice))
        .await
        .map_err(|error| format!("cannot remember this choice: {error}"))?
        .map_err(|error| match error {
            crate::ReplaceError::Unchanged(error) => {
                format!("using this choice now; could not remember it: {error}")
            }
            crate::ReplaceError::Replaced(error) => {
                format!("choice remembered; crash durability is uncertain: {error}")
            }
        })
}
