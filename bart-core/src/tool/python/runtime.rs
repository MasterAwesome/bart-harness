use crate::{
    child::Prepared,
    tool::{Context, process::confined},
};
use sha2::{Digest, Sha256};
use std::{
    collections::BTreeMap,
    fmt::Write as _,
    fs, io,
    path::{Path, PathBuf},
    process::Stdio,
    time::Duration,
};
use tokio::io::AsyncWriteExt as _;

pub(super) const VERSION: &str = "3.15.2";
const RELEASE: &str = "20261201";
const DOWNLOAD_LIMIT: u64 = 128 * 1024 * 1024;

fn asset() -> io::Result<(String, &'static str)> {
    let arch = std::env::consts::ARCH;
    let platform = match std::env::consts::OS {
        "macos" => "apple-darwin",
        "linux" => {
            // Bart is static, but CPython needs the host's glibc or musl loader.
            let glibc = match arch {
                "x86_64" => "/lib64/ld-linux-x86-64.so.2",
                "aarch64" => "/lib/ld-linux-aarch64.so.1",
                _ => "",
            };
            if Path::new(glibc).exists() {
                "unknown-linux-gnu"
            } else {
                "unknown-linux-musl"
            }
        }
        other => return Err(io::Error::other(format!("no managed Python for {other}"))),
    };
    let target = format!("{arch}-{platform}");
    let digest = match target.as_str() {
        "aarch64-apple-darwin" => {
            "ac90c9e182067ede2a0d1d7009002a10863d3c3ae2ed1a6bf89335c5b055455c"
        }
        "aarch64-unknown-linux-gnu" => {
            "ed8f7de4fd83959d83d58b520ef1eba66362215f391b57dc0f06e531053af66d"
        }
        "aarch64-unknown-linux-musl" => {
            "18f60eab06c1bee89a55d6fa150b9365701a92b743918d3ef1e0574abc50f4ec"
        }
        "x86_64-apple-darwin" => "509706470d5e0a253d2e1b0c3fecca2d784c2179d39bca328a4b24795ad6de66",
        "x86_64-unknown-linux-gnu" => {
            "45b4e4173efa8ffffa57af181517e4d62fed031c26e6dcff7962b356a0e34e21"
        }
        "x86_64-unknown-linux-musl" => {
            "c6451acb97a6dea3c9f2c2a4c19296b784875371a66666a54d2058ff83ae3eee"
        }
        _ => return Err(io::Error::other(format!("no managed Python for {target}"))),
    };
    Ok((format!("cpython-{VERSION}+{RELEASE}-{target}"), digest))
}

enum Probe {
    Ready,
    Missing,
    Old(String),
    Unusable,
}

impl Probe {
    fn reason(&self) -> String {
        match self {
            Self::Missing => "No system python3 was found.".into(),
            Self::Old(version) => {
                format!("Found Python {version}. Bart needs Python 3.10 or newer.")
            }
            Self::Unusable => "The system python3 could not run Bart’s Python 3.10+ check.".into(),
            Self::Ready => unreachable!(),
        }
    }
}

async fn probe(context: &Context, interpreter: &std::ffi::OsStr) -> Result<Probe, String> {
    use tokio::io::AsyncReadExt as _;
    let mut command = confined("/bin/sh", context)?;
    command.args(["-c", r#"exec "$@""#, "bart-probe"]).arg(interpreter)
        .args(["-I", "-c", "import sys\nif sys.version_info < (3, 10):\n print(sys.version.split()[0]); sys.exit(43)\nimport json, pathlib, threading\nsys.exit(42)"])
        .stdin(Stdio::null()).stdout(Stdio::piped()).stderr(Stdio::null());
    let mut child = context
        .spawn(&mut command)
        .await
        .map_err(|e| e.to_string())?;
    let (_, stdout, _) = child.pipes();
    let check = async {
        Ok::<_, io::Error>(match child.wait().await?.code() {
            Some(42) => Probe::Ready,
            Some(127) => Probe::Missing,
            Some(43) => {
                let mut version = String::new();
                stdout
                    .expect("piped probe output")
                    .take(32)
                    .read_to_string(&mut version)
                    .await?;
                let version = version.trim();
                if !version.is_empty() && version.bytes().all(|c| c.is_ascii_digit() || c == b'.') {
                    Probe::Old(version.into())
                } else {
                    Probe::Unusable
                }
            }
            _ => Probe::Unusable,
        })
    };
    tokio::time::timeout(Duration::from_secs(5), check)
        .await
        .unwrap_or(Ok(Probe::Unusable))
        .map_err(|e| e.to_string())
}

pub(in crate::tool) async fn validate_interpreter(
    context: &Context,
    path: &Path,
) -> Result<(), String> {
    if !path.is_absolute() || path.is_dir() {
        return Err("Enter the full path to the executable, not a directory.".into());
    }
    if !path.is_file() {
        return Err("File not found. Check the executable path.".into());
    }
    match probe(context, path.as_os_str()).await? {
        Probe::Ready => Ok(()),
        Probe::Old(version) => Err(format!("Found Python {version}; Bart requires 3.10+.")),
        _ => Err(format!(
            "Cannot run {} as Python 3.10+ in the current environment",
            path.display()
        )),
    }
}

pub(super) async fn command(
    context: &Context,
    progress: &crate::tool::live::Progress,
    gate: Option<&mut crate::approval::Gate<'_>>,
) -> Result<(Prepared, Option<fs::File>), String> {
    use crate::preferences::Python;
    let setting = context.configuration().python.clone();
    let reason = match setting {
        Python::Custom(path) => {
            return Ok((
                confined(path.to_str().ok_or("Python path must be UTF-8")?, context)?,
                None,
            ));
        }
        Python::System => {
            let result = match crate::confinement::system_python(&context.place())? {
                Some(system) => probe(context, &system).await?,
                None => Probe::Missing,
            };
            if matches!(result, Probe::Ready) {
                return Ok((confined("python3", context)?, None));
            }
            Some(result.reason())
        }
        Python::Managed => None,
    };
    let root = match &context.roots {
        Some(roots) => roots
            .permanent
            .as_ref()
            .unwrap_or(&roots.state)
            .join("python"),
        None => crate::auth::xdg_base("XDG_STATE_HOME", ".local/state")
            .map_err(|e| e.to_string())?
            .join("bart/python"),
    };
    let (prefix, lease) = managed(&root, progress, reason.as_deref(), gate)
        .await
        .map_err(|e| format!("cannot install managed Python: {e}"))?;
    Ok((
        crate::confinement::Program::ManagedPython(&prefix).launch(
            &context.place(),
            &BTreeMap::new(),
            &context.cwd,
            crate::confinement::Descendants::Reap,
        )?,
        Some(lease),
    ))
}

async fn managed(
    root: &Path,
    progress: &crate::tool::live::Progress,
    reason: Option<&str>,
    gate: Option<&mut crate::approval::Gate<'_>>,
) -> io::Result<(PathBuf, fs::File)> {
    let (name, digest) = asset()?;
    let prefix = root.join(format!("{name}-{}", &digest[..12]));
    if let (Some(reason), Some(gate)) = (reason, gate.filter(|g| g.interactive))
        && !prefix.join("bin/python3").is_file()
        && !gate
            .confirm_python(format!(
                "Python setup\n{reason}\nDownload Python {VERSION} from Astral for Bart, or choose a local interpreter in settings."
            ))
            .await
    {
        return Err(io::Error::new(
            io::ErrorKind::Interrupted,
            "Python download cancelled",
        ));
    }
    let _lock = crate::persist::lock(&root.join("install")).await?;
    if !prefix.join("bin/python3").is_file() {
        let url = format!(
            "https://github.com/astral-sh/python-build-standalone/releases/download/{RELEASE}/{name}-install_only_stripped.tar.gz"
        );
        let activity = progress.scoped_activity(&format!("Downloading Python {VERSION}…"));
        let result = install(root, &prefix, &url, digest, DOWNLOAD_LIMIT, |title| {
            activity.rename(title);
        })
        .await;
        activity.finish(result.is_ok());
        result?;
    }
    let root = root.to_owned();
    let leased = prefix.clone();
    let lease = tokio::task::spawn_blocking(move || prune_and_lease(&root, &leased))
        .await
        .map_err(io::Error::other)??;
    Ok((prefix, lease))
}

fn prune_and_lease(root: &Path, prefix: &Path) -> io::Result<fs::File> {
    for entry in fs::read_dir(root)? {
        let entry = entry?;
        if entry
            .file_name()
            .as_encoded_bytes()
            .starts_with(b"cpython-")
            && entry.path() != prefix
            && entry.file_type()?.is_dir()
        {
            let directory = fs::File::open(entry.path())?;
            match directory.try_lock() {
                Ok(()) => fs::remove_dir_all(entry.path())?,
                Err(fs::TryLockError::WouldBlock) => (),
                Err(fs::TryLockError::Error(error)) => return Err(error),
            }
        }
    }
    let lease = fs::File::open(prefix)?;
    lease.lock_shared()?;
    Ok(lease)
}

async fn install(
    root: &Path,
    prefix: &Path,
    url: &str,
    digest: &str,
    limit: u64,
    mut status: impl FnMut(String),
) -> io::Result<()> {
    let stage = tempfile::tempdir_in(root)?;
    let archive = stage.path().join("archive.tar.gz");
    let mut response = reqwest::Client::builder()
        .https_only(url.starts_with("https://"))
        .redirect(reqwest::redirect::Policy::limited(5))
        .connect_timeout(Duration::from_secs(15))
        .read_timeout(Duration::from_secs(30))
        .build()
        .map_err(io::Error::other)?
        .get(url)
        .timeout(Duration::from_secs(90))
        .send()
        .await
        .and_then(reqwest::Response::error_for_status)
        .map_err(io::Error::other)?;
    let total = response.content_length().filter(|n| *n != 0);
    let too_large = || {
        io::Error::new(
            io::ErrorKind::InvalidData,
            format!("Python archive exceeds {limit} bytes"),
        )
    };
    if total.is_some_and(|length| length > limit) {
        return Err(too_large());
    }
    let mut hash = Sha256::new();
    let mut file = tokio::fs::File::create(&archive).await?;
    let mut received = 0u64;
    let mut last = None;
    while let Some(chunk) = response.chunk().await.map_err(io::Error::other)? {
        received = received
            .checked_add(chunk.len() as u64)
            .filter(|&length| length <= limit)
            .ok_or_else(too_large)?;
        file.write_all(&chunk).await?;
        hash.update(chunk);
        let unit = total.map_or(received >> 20, |n| {
            (received.saturating_mul(100) / n).min(100)
        });
        if last != Some(unit) {
            last = Some(unit);
            let label = if total.is_some() {
                let bars = (unit / 10) as usize;
                format!("[{}{}] {unit}%", "━".repeat(bars), "─".repeat(10 - bars))
            } else {
                format!("{unit} MiB")
            };
            status(format!("Downloading Python {VERSION} {label}"));
        }
    }
    file.flush().await?;
    drop(file);
    let mut actual = String::new();
    for byte in hash.finalize() {
        write!(actual, "{byte:02x}").expect("write to String");
    }
    if actual != digest {
        return Err(io::Error::other("archive SHA-256 mismatch"));
    }
    status(format!("Installing Python {VERSION}…"));
    let stage = tokio::task::spawn_blocking(move || {
        let file = fs::File::open(archive)?;
        let decoder = flate2::read::GzDecoder::new(io::BufReader::new(file));
        tar::Archive::new(decoder).unpack(stage.path())?;
        io::Result::Ok(stage)
    })
    .await
    .map_err(io::Error::other)??;
    tokio::fs::rename(stage.path().join("python"), prefix).await?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::io::AsyncReadExt as _;

    #[tokio::test]
    async fn incomplete_or_unverified_archives_are_not_installed() {
        let dir = tempfile::tempdir().unwrap();
        for length in [4, 40] {
            let socket = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let url = format!("http://{}", socket.local_addr().unwrap());
            let server = tokio::spawn(async move {
                let (mut stream, _) = socket.accept().await.unwrap();
                assert!(stream.read(&mut [0; 1024]).await.unwrap() > 0);
                stream
                    .write_all(
                        format!("HTTP/1.1 200 OK\r\nContent-Length: {length}\r\n\r\njunk")
                            .as_bytes(),
                    )
                    .await
                    .unwrap();
            });
            let error = install(
                dir.path(),
                &dir.path().join("prefix"),
                &url,
                "invalid",
                DOWNLOAD_LIMIT,
                |_| {},
            )
            .await
            .unwrap_err();
            if length == 4 {
                assert!(error.to_string().contains("SHA-256"), "{error}");
            }
            server.await.unwrap();
            assert_eq!(dir.path().read_dir().unwrap().count(), 0);
        }
    }

    #[tokio::test]
    async fn redirected_download_enforces_declared_and_streamed_limits() {
        let dir = tempfile::tempdir().unwrap();
        for body in [
            "Content-Length: 5\r\n\r\n",
            "Transfer-Encoding: chunked\r\n\r\n3\r\nabc\r\n2\r\nde\r\n0\r\n\r\n",
        ] {
            let origin = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let release = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let url = format!("http://{}", origin.local_addr().unwrap());
            let location = release.local_addr().unwrap();
            let server = tokio::spawn(async move {
                for (socket, response) in [
                    (
                        origin,
                        format!(
                            "HTTP/1.1 302 Found\r\nLocation: http://{location}/asset\r\nContent-Length: 0\r\n\r\n"
                        ),
                    ),
                    (release, format!("HTTP/1.1 200 OK\r\n{body}")),
                ] {
                    let (mut stream, _) = socket.accept().await.unwrap();
                    assert!(stream.read(&mut [0; 1024]).await.unwrap() > 0);
                    stream.write_all(response.as_bytes()).await.unwrap();
                }
            });
            let error = install(
                dir.path(),
                &dir.path().join("prefix"),
                &url,
                "invalid",
                4,
                |_| {},
            )
            .await
            .unwrap_err();
            assert_eq!(error.kind(), io::ErrorKind::InvalidData, "{error}");
            server.await.unwrap();
            assert_eq!(dir.path().read_dir().unwrap().count(), 0);
        }
    }
}
