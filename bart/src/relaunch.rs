#[cfg(feature = "tui")]
use crate::agent::Settings;
use crate::preferences::Preferences;

#[cfg(feature = "tui")]
use std::{os::unix::process::CommandExt, path::PathBuf, process::Command};

const SETTINGS_ENV: &str = "BART_SESSION_SETTINGS";

#[derive(serde::Serialize, serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Transfer {
    session: String,
    pub(crate) preferences: Preferences,
    pub(crate) choice: crate::choice::Choice,
}

pub(crate) fn settings(id: &str) -> Result<Option<Transfer>, String> {
    let Some(value) = std::env::var_os(SETTINGS_ENV) else {
        return Ok(None);
    };
    let value = value.to_str().ok_or("session settings must be UTF-8")?;
    if value.len() > 8192 {
        return Err("session settings exceed 8 KiB".into());
    }
    let transfer: Transfer = serde_json::from_str(value)
        .map_err(|error| format!("invalid session settings: {error}"))?;
    Ok((transfer.session == id).then_some(transfer))
}

#[cfg(feature = "tui")]
pub(crate) struct Plan {
    command: Result<Command, serde_json::Error>,
}

#[cfg(feature = "tui")]
impl Plan {
    pub(crate) fn new(
        cwd: PathBuf,
        id: &str,
        binary: PathBuf,
        settings: &Settings,
        preferences: &Preferences,
    ) -> Self {
        let command = serde_json::to_string(&Transfer {
            session: id.into(),
            preferences: preferences.clone(),
            choice: settings.choice(),
        })
        .map(|value| {
            let mut command = Command::new(binary);
            command
                .current_dir(cwd)
                .args(["--session", id])
                .env(SETTINGS_ENV, value);
            command
        });
        Self { command }
    }

    pub(crate) fn execute(self) -> std::io::Error {
        match self.command {
            Ok(mut command) => command.exec(),
            Err(error) => std::io::Error::other(error),
        }
    }
}

pub(crate) fn command(cwd: &std::path::Path, id: &str) -> String {
    use bart_core::host::quote;
    format!(
        "cd {} && bart --session {}",
        quote(&cwd.to_string_lossy()),
        quote(id)
    )
}

pub(crate) fn start_error(error: bart_core::runtime::StartError) -> String {
    match error {
        bart_core::runtime::StartError::DifferentDirectory { cwd, id } => format!(
            "session is in another directory; run: {}",
            command(&cwd, &id)
        ),
        other => other.to_string(),
    }
}
