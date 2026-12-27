use std::{
    collections::HashMap,
    io,
    path::Path,
    process::{ExitStatus, Stdio},
    sync::{Arc, Mutex},
    time::Duration,
};

use tokio::{io::AsyncReadExt as _, sync::watch};

use super::{
    Binding, Credential, CredentialSource, Credentials, HeaderSource, HeaderValues, Secret, jwt,
};
use crate::{runtime::Services, supervise, terminal_text};

const REFRESH_MARGIN_SECS: i64 = 60;
const TIMEOUT: Duration = Duration::from_secs(if cfg!(test) { 2 } else { 30 });
const MAX_STDOUT: u64 = 64 * 1024;
const EXEC_DIAGNOSTIC_BYTES: u64 = 256;

#[derive(Default)]
pub(super) struct Cache(Mutex<HashMap<String, Arc<Slot>>>);

impl Cache {
    pub(super) fn retain(&self, credentials: &Credentials) {
        self.0
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .retain(|name, slot| matches!(credentials.providers.get(name), Some(Credential::Bound(current)) if current == &slot.binding));
    }

    fn slot(&self, name: &str, binding: &Binding) -> Arc<Slot> {
        let mut slots = self
            .0
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if let Some(slot) = slots.get(name).filter(|slot| slot.binding == *binding) {
            return Arc::clone(slot);
        }
        let slot = Arc::new(Slot::new(binding));
        slots.insert(name.to_owned(), Arc::clone(&slot));
        slot
    }
}

#[derive(Clone, Debug)]
pub(crate) enum IssueError {
    StaleBinding,
    Resolution(Arc<str>),
}

impl std::fmt::Display for IssueError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::StaleBinding => f.write_str("the saved provider or credential binding changed"),
            Self::Resolution(problem) => f.write_str(problem),
        }
    }
}

#[derive(Debug, PartialEq, Eq)]
pub(crate) enum Material {
    Key(Secret),
    Headers(HeaderValues),
}

struct Cached {
    material: Material,
    expires_at: Option<i64>,
}

impl Cached {
    fn reusable(&self) -> bool {
        self.expires_at
            .is_none_or(|exp| exp.saturating_sub(jwt::now()) > REFRESH_MARGIN_SECS)
    }
}

fn token_expiry(secret: &Secret) -> Option<i64> {
    let value = secret.expose();
    let token = match value.split_once(' ') {
        Some((scheme, token)) if scheme.eq_ignore_ascii_case("Bearer") => token.trim_start(),
        Some(_) => return None,
        None => value,
    };
    if token.starts_with('.') || token.bytes().filter(|&b| b == b'.').count() != 2 {
        return None;
    }
    jwt::expiry(&jwt::claims(token)?)
}

type Outcome = Result<Arc<Cached>, IssueError>;

enum Flight {
    Ready(Arc<Cached>),
    Run(watch::Sender<Option<Outcome>>),
    Wait(watch::Receiver<Option<Outcome>>),
}

#[derive(Default)]
enum State {
    #[default]
    Idle,
    Running(watch::Receiver<Option<Outcome>>),
    Ready(Arc<Cached>),
}

struct Slot {
    binding: Binding,
    state: Mutex<State>,
}

impl Slot {
    fn new(binding: &Binding) -> Self {
        Self {
            binding: binding.clone(),
            state: Mutex::default(),
        }
    }

    fn state(&self) -> std::sync::MutexGuard<'_, State> {
        self.state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    fn flight(&self) -> Flight {
        let mut state = self.state();
        match &*state {
            State::Ready(cached) if cached.reusable() => Flight::Ready(Arc::clone(cached)),
            State::Running(receiver) if !receiver.is_closed() => Flight::Wait(receiver.clone()),
            _ => {
                let (sender, receiver) = watch::channel(None);
                *state = State::Running(receiver);
                Flight::Run(sender)
            }
        }
    }

    async fn run(&self, executable: &Path, current: impl Fn(&Binding) -> bool) -> Outcome {
        if !current(&self.binding) {
            return Err(IssueError::StaleBinding);
        }
        let result = self.binding.material(executable).await;
        if !current(&self.binding) {
            return Err(IssueError::StaleBinding);
        }
        result
            .map(Arc::new)
            .map_err(|error| IssueError::Resolution(error.into()))
    }

    async fn issue(
        self: &Arc<Self>,
        executable: &Path,
        current: impl Fn(&Binding) -> bool,
    ) -> Result<Issued, IssueError> {
        let issued = |cached| Issued {
            cached,
            slot: Arc::clone(self),
        };
        loop {
            let outcome = match self.flight() {
                Flight::Ready(cached) => Ok(cached),
                Flight::Wait(mut receiver) => {
                    if receiver.changed().await.is_err() {
                        continue;
                    }
                    let Some(outcome) = receiver.borrow().clone() else {
                        continue;
                    };
                    outcome
                }
                Flight::Run(sender) => {
                    let outcome = self.run(executable, current).await;
                    let mut state = self.state();
                    *state = match &outcome {
                        Ok(cached) => State::Ready(Arc::clone(cached)),
                        Err(_) => State::Idle,
                    };
                    sender.send_replace(Some(outcome.clone()));
                    return outcome.map(issued);
                }
            };
            if !current(&self.binding) {
                return Err(IssueError::StaleBinding);
            }
            return outcome.map(issued);
        }
    }
}

pub(crate) struct Issued {
    cached: Arc<Cached>,
    slot: Arc<Slot>,
}

impl Issued {
    pub(crate) fn material(&self) -> &Material {
        &self.cached.material
    }

    pub(crate) fn refreshable(&self) -> bool {
        match &self.slot.binding.source {
            CredentialSource::Headers { headers } => headers
                .values()
                .any(|s| matches!(s, HeaderSource::Command { .. })),
            CredentialSource::Command { .. } => true,
        }
    }

    pub(crate) fn reject(&self) {
        let mut state = self.slot.state();
        if matches!(&*state, State::Ready(cached) if Arc::ptr_eq(cached, &self.cached)) {
            *state = State::Idle;
        }
    }

    pub(crate) async fn refresh(
        &self,
        services: &Services,
        current: impl Fn(&Binding) -> bool,
    ) -> Result<Self, IssueError> {
        self.slot.issue(services.executable(), current).await
    }
}

impl std::fmt::Debug for Issued {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("Issued(<redacted>)")
    }
}

pub(crate) async fn resolve(
    services: &Services,
    name: &str,
    binding: &Binding,
    current: impl Fn(&Binding) -> bool,
) -> Result<Issued, IssueError> {
    services
        .store()
        .bindings
        .slot(name, binding)
        .issue(services.executable(), current)
        .await
}

impl Binding {
    async fn material(&self, executable: &Path) -> Result<Cached, String> {
        match &self.source {
            CredentialSource::Command { argv } => {
                let key = argv.key(executable).await?;
                Ok(Cached {
                    expires_at: token_expiry(&key),
                    material: Material::Key(key),
                })
            }
            CredentialSource::Headers { headers } => resolve_headers(executable, headers).await,
        }
    }

    pub(crate) async fn verify(&self, services: &Services) -> Result<(), String> {
        self.material(services.executable()).await.map(drop)
    }
}

async fn resolve_headers(
    executable: &Path,
    headers: &super::HeaderSources,
) -> Result<Cached, String> {
    if headers.is_empty() {
        return Err("no credential headers supplied".into());
    }
    let mut values = HeaderValues::new();
    let mut expires_at = None;
    for (key, source) in headers {
        let key = super::header_name(key)?;
        if values.contains_key(&key) {
            return Err(format!("duplicate header {key}"));
        }
        let resolved = match source {
            HeaderSource::Literal(secret) => super::header_value(secret.expose())?,
            HeaderSource::Command { command } => {
                let (program, arguments) = command.parts()?;
                let output = output(executable, program, arguments).await?;
                let line = output
                    .strip_suffix("\r\n")
                    .or_else(|| output.strip_suffix('\n'))
                    .unwrap_or(&output);
                let value = super::header_value(line)?;
                if let Some(exp) = token_expiry(&value) {
                    expires_at = Some(expires_at.map_or(exp, |old: i64| old.min(exp)));
                }
                value
            }
        };
        values.insert(key, resolved);
    }
    Ok(Cached {
        material: Material::Headers(values),
        expires_at,
    })
}

#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct Helper(Vec<String>);

impl TryFrom<Vec<String>> for Helper {
    type Error = String;

    fn try_from(argv: Vec<String>) -> Result<Self, String> {
        let helper = Self(argv);
        helper.parts()?;
        Ok(helper)
    }
}

struct Group(tokio::process::Child);

impl Drop for Group {
    fn drop(&mut self) {
        supervise::kill_group(self.0.id());
    }
}

impl Helper {
    fn parts(&self) -> Result<(&str, &[String]), String> {
        let (program, arguments) = self
            .0
            .split_first()
            .filter(|(p, _)| !p.is_empty())
            .ok_or("a credential command needs a program")?;
        if self.0.iter().any(|arg| arg.contains('\0')) {
            return Err("a credential command cannot contain NUL bytes".into());
        }
        if program.contains('/') && !Path::new(program).is_absolute() {
            return Err(
                "a credential command's program must be a name found on PATH or an absolute path"
                    .into(),
            );
        }
        Ok((program, arguments))
    }

    async fn key(&self, executable: &Path) -> Result<Secret, String> {
        let (program, arguments) = self.parts()?;
        let output = output(executable, program, arguments).await?;
        super::api_key(&output).map_err(|_| {
            format!(
                "credential command `{}` {}",
                terminal_text::printable(program, &[]),
                if output.trim_ascii().is_empty() {
                    "printed no key"
                } else {
                    "did not print one token of printable ASCII of at most 4096 bytes"
                }
            )
        })
    }
}

async fn output(executable: &Path, program: &str, arguments: &[String]) -> Result<String, String> {
    let shown = terminal_text::printable(program, &[]);
    let failed = |problem: &str| format!("credential command `{shown}` {problem}");
    let launcher = supervise::detached_via(executable, program);
    let mut command = tokio::process::Command::from(launcher);
    let mut child = Group(
        command
            .args(arguments)
            .current_dir(
                std::env::var_os("HOME")
                    .filter(|path| Path::new(path).is_absolute())
                    .unwrap_or_else(|| "/".into()),
            )
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(true)
            .spawn()
            .map_err(|error| failed(&format!("cannot start: {error}")))?,
    );
    let (Some(stdout), Some(stderr)) = (child.0.stdout.take(), child.0.stderr.take()) else {
        return Err(failed("cannot capture output"));
    };
    let finished = async {
        let output = async {
            let mut output = Vec::new();
            stdout
                .take(MAX_STDOUT + 1)
                .read_to_end(&mut output)
                .await
                .map_err(|error| failed(&format!("cannot read stdout: {error}")))?;
            if output.len() as u64 > MAX_STDOUT {
                return Err(failed("printed more than 64 KiB"));
            }
            Ok(output)
        };
        let errors = async {
            stderr_prefix(stderr)
                .await
                .map_err(|error| failed(&format!("cannot read stderr: {error}")))
        };
        let (output, errors) = tokio::try_join!(output, errors)?;
        let status = child
            .0
            .wait()
            .await
            .map_err(|error| failed(&format!("cannot wait: {error}")))?;
        Ok::<_, String>((status, output, errors))
    };
    let (status, output, errors) = tokio::time::timeout(TIMEOUT, finished)
        .await
        .map_err(|_| failed(&format!("timed out after {}s", TIMEOUT.as_secs())))??;
    if !status.success() {
        return Err(failed(&exit_problem(status, &errors)));
    }
    String::from_utf8(output).map_err(|_| failed("did not print valid UTF-8"))
}

async fn stderr_prefix(mut stderr: tokio::process::ChildStderr) -> io::Result<Vec<u8>> {
    let mut prefix = Vec::new();
    (&mut stderr)
        .take(EXEC_DIAGNOSTIC_BYTES)
        .read_to_end(&mut prefix)
        .await?;
    if tokio::io::copy(&mut stderr, &mut tokio::io::sink()).await? != 0 {
        prefix.clear();
    }
    Ok(prefix)
}

fn exit_problem(status: ExitStatus, stderr: &[u8]) -> String {
    let stderr = String::from_utf8_lossy(stderr);
    if status.code() == Some(127)
        && let Some(reason) = stderr
            .trim_ascii()
            .strip_prefix(supervise::DETACHED_EXEC_FAILED)
    {
        use rustix::io::Errno;
        for (errno, label) in [
            (Errno::NOENT, "not found"),
            (Errno::ACCESS, "permission denied"),
            (Errno::NOEXEC, "invalid executable format"),
        ] {
            if reason == io::Error::from(errno).to_string() {
                return format!("cannot run: {label}");
            }
        }
    }
    status.code().map_or_else(
        || "was terminated by a signal".into(),
        |code| format!("exited with status {code}"),
    )
}

#[cfg(test)]
mod tests;
