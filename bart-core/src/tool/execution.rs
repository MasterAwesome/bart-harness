use serde::Deserialize;
use serde_json::Value;

use super::Escape;
use std::{collections::BTreeMap, time::Duration};

pub(super) const DEFAULT_SECONDS: u64 = 90;
pub(super) const COMMAND_BYTES: usize = 32 * 1024;
pub(super) const MIN_SECONDS: f64 = 1.0;
pub(super) const MAX_SECONDS: f64 = 600.0;

const MAX_REASON_BYTES: usize = 4096;

pub(super) fn sandbox_default() -> bool {
    true
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Wire {
    argv: Vec<String>,
    timeout: f64,
    #[serde(default)]
    env: BTreeMap<String, String>,
    cwd: Option<String>,
    #[serde(default = "sandbox_default")]
    sandbox: bool,
    reason: Option<String>,
    stdin_b64: Option<String>,
}

pub(super) struct Request {
    pub(super) command: Argv,
    pub(super) timeout: Duration,
    pub(super) outside: Option<String>,
    pub(super) input: Option<std::sync::Arc<[u8]>>,
}

pub(super) fn parse_timeout(timeout: f64) -> Result<Duration, String> {
    if !timeout.is_finite() || !(MIN_SECONDS..=MAX_SECONDS).contains(&timeout) {
        return Err(format!(
            "timeout must be a finite number from {MIN_SECONDS} to {MAX_SECONDS} seconds"
        ));
    }
    Duration::try_from_secs_f64(timeout).map_err(|e| e.to_string())
}

impl Request {
    pub(super) fn parse(arguments: Value, escape: Escape) -> Result<Self, String> {
        let wire: Wire =
            serde_json::from_value(arguments).map_err(|e| format!("invalid run request: {e}"))?;
        let (command, outside) = Argv::validated(
            wire.argv,
            wire.env,
            wire.cwd,
            escape,
            wire.sandbox,
            wire.reason,
        )?;
        let timeout = parse_timeout(wire.timeout).map_err(|mut error| {
            if wire.timeout > MAX_SECONDS && wire.stdin_b64.is_none() {
                error.push_str("; use bg_run() for longer commands");
            }
            error
        })?;
        if outside.is_some() && wire.stdin_b64.is_some() {
            return Err("input requires the session sandbox".into());
        }
        let input = wire.stdin_b64.map(decode_input).transpose()?;
        Ok(Self {
            command,
            timeout,
            outside,
            input,
        })
    }
}

fn decode_input(data: String) -> Result<std::sync::Arc<[u8]>, String> {
    use base64::{Engine as _, engine::general_purpose::STANDARD};
    const MAX_INPUT: usize = 4 * 1024 * 1024;
    const TOO_LARGE: &str = "input exceeds 4 MiB; pass a file instead";
    if data.len() > MAX_INPUT.div_ceil(3) * 4 {
        return Err(TOO_LARGE.into());
    }
    let bytes = STANDARD
        .decode(data)
        .map_err(|_| "invalid input encoding")?;
    if bytes.len() > MAX_INPUT {
        return Err(TOO_LARGE.into());
    }
    Ok(bytes.into())
}

#[derive(Clone)]
pub(super) struct Argv {
    args: Vec<String>,
    env: BTreeMap<String, String>,
    cwd: Option<String>,
}

impl Argv {
    #[cfg(any(test, feature = "test-support"))]
    pub(super) fn parse(argv: Vec<String>) -> Result<Self, String> {
        Self::validated(argv, BTreeMap::new(), None, Escape::Withheld, true, None)
            .map(|(argv, _)| argv)
    }

    pub(super) fn validated(
        argv: Vec<String>,
        env: BTreeMap<String, String>,
        cwd: Option<String>,
        escape: Escape,
        sandbox: bool,
        reason: Option<String>,
    ) -> Result<(Self, Option<String>), String> {
        let outside = outside(escape, sandbox, reason)?;
        if argv.first().is_none_or(String::is_empty)
            || argv.iter().any(|arg| arg.contains('\0'))
            || argv
                .iter()
                .map(|arg| arg.len().saturating_add(1))
                .sum::<usize>()
                > COMMAND_BYTES
        {
            return Err(
                "argv must be nonempty, with a nonempty executable, no NUL, and at most 32 KiB total; write large scripts or data to a file with write() and pass its path"
                    .into(),
            );
        }
        if env
            .iter()
            .any(|(key, value)| key.is_empty() || key.contains(['=', '\0']) || value.contains('\0'))
            || env
                .iter()
                .map(|(key, value)| key.len().saturating_add(value.len()).saturating_add(2))
                .sum::<usize>()
                > 64 * 1024
        {
            return Err("env must map nonempty names without '=' or NUL to strings without NUL, at most 64 KiB total".into());
        }
        if cwd.as_ref().is_some_and(|path| {
            path.is_empty() || path.contains('\0') || path.len() > COMMAND_BYTES
        }) {
            return Err("cwd must be a nonempty path without NUL, at most 32 KiB".into());
        }
        Ok((
            Self {
                args: argv,
                env,
                cwd,
            },
            outside,
        ))
    }

    pub(super) fn cwd(&self, base: &std::path::Path) -> std::path::PathBuf {
        self.cwd
            .as_ref()
            .map_or_else(|| base.to_owned(), |path| base.join(path))
    }

    pub(super) fn env(&self) -> &BTreeMap<String, String> {
        &self.env
    }

    pub(super) fn review_label(&self) -> String {
        if self.env.is_empty() && self.cwd.is_none() {
            self.label()
        } else {
            serde_json::json!({"argv": self.args, "env": self.env, "cwd": self.cwd}).to_string()
        }
    }

    pub(super) fn args(&self) -> &[String] {
        &self.args
    }
    pub(super) fn display(&self) -> String {
        crate::shell_quote::argv(&self.args)
    }

    pub(super) fn label(&self) -> String {
        match &self.cwd {
            Some(cwd) => serde_json::json!({"argv": self.args, "cwd": cwd}).to_string(),
            None => serde_json::to_string(&self.args).expect("argv strings serialize"),
        }
    }
}

fn outside(
    escape: Escape,
    sandbox: bool,
    reason: Option<String>,
) -> Result<Option<String>, String> {
    match (sandbox, reason) {
        (true, None) => Ok(None),
        (false, _) if escape == Escape::Withheld => {
            Err("sandbox=False requires a sandbox with approval enabled".into())
        }
        (true, Some(_)) => Err("reason goes with sandbox=False".into()),
        (false, Some(reason)) if !reason.trim().is_empty() && reason.len() <= MAX_REASON_BYTES => {
            Ok(Some(reason))
        }
        (false, _) => Err(format!(
            "sandbox=False needs a reason of 1 to {MAX_REASON_BYTES} bytes"
        )),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn environment_is_validated_and_present_in_review_but_not_routine_labels() {
        let command = |key: &str, value: &str| {
            Request::parse(
                serde_json::json!({"argv": ["python3"], "env": {key: value}, "timeout": 90}),
                Escape::Withheld,
            )
            .map(|request| request.command)
        };
        let checked = command("TOKEN", "sensitive-test-value").unwrap();
        assert!(!checked.label().contains("sensitive-test-value"));
        assert!(checked.review_label().contains("sensitive-test-value"));
        for key in ["", "a=b", "a\0b"] {
            assert!(command(key, "value").is_err());
        }
        assert!(command("KEY", "a\0b").is_err());
    }
}
