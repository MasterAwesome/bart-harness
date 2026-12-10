use std::{
    collections::BTreeMap,
    fmt, io,
    os::unix::fs::PermissionsExt,
    path::{Path, PathBuf},
    sync::Arc,
};

use serde::{Deserialize, Serialize};

use crate::persist::{self, Lock};

pub(crate) mod callback;
pub mod chatgpt;
pub mod command;
pub mod refresh;

const GROUP_OR_OTHER_BITS: u32 = 0o077;
const MAX_STORE_BYTES: u64 = 1024 * 1024;
const MAX_API_KEY_BYTES: usize = 4096;

#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(transparent)]
pub struct Secret(String);

impl Secret {
    #[must_use]
    pub fn expose(&self) -> &str {
        &self.0
    }
}

impl fmt::Debug for Secret {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("Secret(<redacted>)")
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum Credential {
    ApiKey {
        key: Secret,
    },
    Chatgpt(chatgpt::Tokens),
    #[serde(untagged)]
    Bound(Binding),
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Binding {
    pub endpoint: String,
    #[serde(flatten)]
    pub source: CredentialSource,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum CredentialSource {
    Command { argv: command::Helper },
    Headers { headers: HeaderSources },
}

pub type HeaderSources = BTreeMap<String, HeaderSource>;
pub(crate) type HeaderValues = BTreeMap<String, Secret>;

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(untagged, deny_unknown_fields)]
pub enum HeaderSource {
    Literal(Secret),
    Command { command: command::Helper },
}

pub fn header_name(input: &str) -> Result<String, String> {
    let name = reqwest::header::HeaderName::from_bytes(input.as_bytes())
        .map_err(|_| "invalid HTTP header name")?;
    match name.as_str() {
        "accept"
        | "accept-encoding"
        | "anthropic-version"
        | "connection"
        | "content-length"
        | "content-type"
        | "host"
        | "keep-alive"
        | "proxy-authorization"
        | "proxy-connection"
        | "te"
        | "trailer"
        | "transfer-encoding"
        | "upgrade" => Err(format!("Bart manages header {name}")),
        _ => Ok(name.to_string()),
    }
}

pub fn header_value(text: &str) -> Result<Secret, String> {
    let text = text.trim_matches([' ', '\t']);
    if text.is_empty()
        || text.len() > 4096
        || !text.bytes().all(|b| b == b' ' || b.is_ascii_graphic())
    {
        return Err(
            "a header value must be one nonempty line of printable ASCII of at most 4096 bytes"
                .into(),
        );
    }
    Ok(Secret(text.into()))
}

#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(transparent)]
pub struct SecretValue(pub serde_json::Value);

impl fmt::Debug for SecretValue {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("SecretValue(<redacted>)")
    }
}

#[derive(Debug, Default, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Credentials {
    pub providers: BTreeMap<String, Credential>,
    pub mcp: BTreeMap<String, SecretValue>,
}

#[derive(Debug)]
pub enum Error {
    Io(io::Error),
    Replace(persist::ReplaceError),
    NotPrivate(PathBuf),
    Malformed {
        path: PathBuf,
        line: usize,
        column: usize,
    },
    InvalidApiKey,
    Login(String),
    Http {
        status: reqwest::StatusCode,
        message: String,
    },
    Transport(reqwest::Error),
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Io(error) => write!(f, "credential store: {error}"),
            Self::Replace(persist::ReplaceError::Unchanged(error)) => write!(
                f,
                "credential store: {error}; the previous credentials are unchanged"
            ),
            Self::Replace(persist::ReplaceError::Replaced(error)) => write!(
                f,
                "credential store: {error}; the new credentials are in place, but their durability is uncertain"
            ),
            Self::NotPrivate(path) => write!(
                f,
                "{} is accessible by group or others; run `chmod 600` on it",
                path.display()
            ),
            Self::Malformed { path, line, column } => {
                write!(
                    f,
                    "credential store {} is malformed at line {line}, column {column}; fix it, or move it aside (it holds every provider and MCP sign-in) and sign in again with `bart login <provider>`",
                    path.display()
                )
            }
            Self::InvalidApiKey => f.write_str("an API key must be one token of printable ASCII"),
            Self::Login(problem) => write!(f, "login failed: {problem}"),
            Self::Http { status, message } => {
                write!(f, "authorization server returned {status}: {message}")
            }
            Self::Transport(error) => write!(f, "cannot reach the authorization server: {error}"),
        }
    }
}

impl std::error::Error for Error {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Io(error) => Some(error),
            Self::Replace(error) => Some(error),
            Self::Transport(error) => Some(error),
            _ => None,
        }
    }
}

impl From<io::Error> for Error {
    fn from(error: io::Error) -> Self {
        Self::Io(error)
    }
}

pub fn api_key(input: &str) -> Result<Secret, Error> {
    let key = input.trim_ascii();
    if key.is_empty() || key.len() > MAX_API_KEY_BYTES || !key.bytes().all(|b| b.is_ascii_graphic())
    {
        return Err(Error::InvalidApiKey);
    }
    Ok(Secret(key.to_owned()))
}

#[derive(Clone)]
pub struct Store {
    path: PathBuf,
    bindings: Arc<command::Cache>,
}

impl Store {
    pub fn config_dir(&self) -> &Path {
        self.path
            .parent()
            .expect("credential store path has a parent")
    }
    #[must_use]
    pub fn new(path: PathBuf) -> Self {
        Self {
            path,
            bindings: Arc::default(),
        }
    }

    pub fn load(&self) -> Result<Credentials, Error> {
        let credentials = self.read()?;
        self.bindings.retain(&credentials);
        Ok(credentials)
    }

    fn read(&self) -> Result<Credentials, Error> {
        let file = match crate::persist::open(&self.path) {
            Ok(file) => file,
            Err(error) if error.kind() == io::ErrorKind::NotFound => {
                return Ok(Credentials::default());
            }
            Err(error) => return Err(error.into()),
        };
        // The opened file, not the path, so a swap cannot bypass the check.
        if file.metadata()?.permissions().mode() & GROUP_OR_OTHER_BITS != 0 {
            return Err(Error::NotPrivate(self.path.clone()));
        }
        let text = crate::persist::read_to(&file, MAX_STORE_BYTES)?;
        serde_json::from_slice(&text).map_err(|error| Error::Malformed {
            path: self.path.clone(),
            line: error.line(),
            column: error.column(),
        })
    }

    #[cfg(test)]
    pub(crate) async fn update<R>(
        &self,
        change: impl AsyncFnOnce(&mut Credentials) -> Result<R, Error>,
    ) -> Result<R, Error> {
        let locked = self.lock().await?;
        locked.update(change).await
    }

    pub async fn lock(&self) -> Result<Locked, Error> {
        Ok(Locked {
            _lock: persist::lock(&self.path).await?,
            store: self.clone(),
        })
    }
}

pub struct Locked {
    store: Store,
    _lock: Lock,
}

impl Locked {
    pub async fn update<R>(
        self,
        change: impl AsyncFnOnce(&mut Credentials) -> Result<R, Error>,
    ) -> Result<R, Error> {
        let mut credentials = self.load()?;
        let result = change(&mut credentials).await?;
        self.save(&credentials)?;
        Ok(result)
    }

    pub fn load(&self) -> Result<Credentials, Error> {
        self.store.load()
    }

    pub fn save(&self, credentials: &Credentials) -> Result<(), Error> {
        let text = serde_json::to_vec_pretty(credentials).map_err(io::Error::other)?;
        if text.len() as u64 > MAX_STORE_BYTES {
            return Err(Error::Replace(persist::ReplaceError::Unchanged(
                io::Error::other("the credentials would exceed the store's 1 MiB limit"),
            )));
        }
        persist::replace(&self.store.path, &text).map_err(Error::Replace)?;
        self.store.bindings.retain(credentials);
        Ok(())
    }
}

pub fn open_browser(what: &str, url: &str) {
    crate::terminal_text::stderr_line(format_args!("Sign in to {what} in your browser:\n{url}\n"));
    launch_browser(url);
}

pub fn launch_browser(url: &str) {
    let opener = if cfg!(target_os = "macos") {
        "open"
    } else {
        "xdg-open"
    };
    let Ok(command) = crate::supervise::detached(opener) else {
        return;
    };
    let mut command = tokio::process::Command::from(command);
    command
        .arg(url)
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null());
    if let Ok(mut child) = command.spawn() {
        tokio::spawn(async move {
            let _ = child.wait().await;
        });
    }
}

pub fn config_dir() -> Result<PathBuf, Error> {
    Ok(xdg_base("XDG_CONFIG_HOME", ".config")?.join("bart"))
}

pub fn xdg_base(variable: &str, fallback: &str) -> io::Result<PathBuf> {
    match std::env::var_os(variable)
        .map(PathBuf::from)
        .filter(|dir| dir.is_absolute())
    {
        Some(dir) => Ok(dir),
        None => std::env::home_dir()
            .map(|home| home.join(fallback))
            .ok_or_else(|| io::Error::other("cannot locate the home directory")),
    }
}

#[must_use]
pub fn store_path(config_dir: &Path) -> PathBuf {
    config_dir.join("auth.json")
}

#[cfg(test)]
mod tests;
