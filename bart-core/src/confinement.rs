use std::{
    collections::BTreeMap,
    path::{Path, PathBuf},
};

use crate::child::Prepared as Command;

#[cfg(target_os = "linux")]
mod linux;

const ENVIRONMENT: [(&str, &str); 4] = [
    ("TERM", "dumb"),
    ("NO_COLOR", "1"),
    ("PAGER", "cat"),
    ("GIT_PAGER", "cat"),
];

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Confinement {
    Unrestricted,
    Jailed(Network),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Escape {
    Offered,
    Withheld,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, serde::Deserialize, serde::Serialize)]
#[serde(rename_all = "lowercase")]
pub enum Network {
    On,
    Off,
}

impl Confinement {
    pub fn jailed(self) -> bool {
        matches!(self, Self::Jailed(..))
    }

    pub fn network(self) -> Network {
        match self {
            Self::Unrestricted => Network::On,
            Self::Jailed(network) => network,
        }
    }

    pub(crate) fn escape(self, mode: crate::approval::Mode) -> Escape {
        match (self, mode) {
            (Self::Unrestricted, _) | (_, crate::approval::Mode::None) => Escape::Withheld,
            (Self::Jailed(_), _) => Escape::Offered,
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            Self::Unrestricted => "sandbox off",
            Self::Jailed(Network::On) => "sandbox on",
            Self::Jailed(Network::Off) => "sandbox on, network off",
        }
    }
}

#[derive(Clone)]
pub struct Roots {
    pub config: PathBuf,
    pub state: PathBuf,
    pub permanent: Option<PathBuf>,
}

impl Roots {
    pub fn check(&self, cwd: &Path, confinement: Confinement) -> Result<(), String> {
        check_paths(cwd, &self.config, confinement, Some(self))
    }
}

#[derive(Clone)]
pub struct Place {
    pub cwd: PathBuf,
    pub executable: PathBuf,
    pub spill_dir: PathBuf,
    pub roots: Option<std::sync::Arc<Roots>>,
    pub confinement: Confinement,
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum Descendants {
    Retain,
    Reap,
}

pub fn check(cwd: &Path, config: &Path, confinement: Confinement) -> Result<(), String> {
    check_paths(cwd, config, confinement, None)
}

fn check_paths(
    cwd: &Path,
    config: &Path,
    confinement: Confinement,
    roots: Option<&Roots>,
) -> Result<(), String> {
    if confinement.jailed() {
        if config
            .canonicalize()
            .is_ok_and(|config| cwd.starts_with(config))
        {
            return Err("sandbox cannot run in Bart's credential directory".into());
        }
        check_jail(cwd, roots)?;
    }
    Ok(())
}

#[cfg(target_os = "linux")]
use linux::command as jailed_command;

#[cfg(target_os = "linux")]
fn check_jail(project: &Path, roots: Option<&Roots>) -> Result<(), String> {
    let project = project
        .canonicalize()
        .map_err(|error| crate::terminal_text::io_reason(&error))?;
    for (path, _) in linux::protected_paths(roots)? {
        if path.starts_with(&project) || project.starts_with(&path) {
            return Err("sandbox working directory overlaps a protected path: Bart's settings or session records, or cargo credentials".into());
        }
    }
    linux::tools(&project).map(drop)
}

#[cfg(not(target_os = "linux"))]
const UNSUPPORTED: &str = "--jail needs Linux, for bubblewrap and systemd-run";

#[cfg(not(target_os = "linux"))]
fn check_jail(_: &Path, _: Option<&Roots>) -> Result<(), String> {
    Err(UNSUPPORTED.into())
}

#[cfg(not(target_os = "linux"))]
fn jailed_command(
    _: Program<'_>,
    _: &Place,
    _: &BTreeMap<String, String>,
    _: &Path,
    _: Descendants,
) -> Result<Command, String> {
    Err(UNSUPPORTED.into())
}

pub(crate) fn system_python(place: &Place) -> Result<Option<std::ffi::OsString>, String> {
    #[cfg(target_os = "linux")]
    if place.confinement.jailed() {
        return Ok(linux::tools(&place.cwd)?
            .python3
            .map(PathBuf::into_os_string));
    }
    let _ = place;
    Ok(Some("python3".into()))
}

#[derive(Clone, Copy)]
pub(crate) enum Program<'a> {
    Named(&'a str),
    ManagedPython(&'a Path),
}

pub(crate) fn launch(
    program: &str,
    place: &Place,
    env: &BTreeMap<String, String>,
    cwd: &Path,
    descendants: Descendants,
) -> Result<Command, String> {
    Program::Named(program).launch(place, env, cwd, descendants)
}

impl Program<'_> {
    pub(crate) fn launch(
        self,
        place: &Place,
        env: &BTreeMap<String, String>,
        cwd: &Path,
        descendants: Descendants,
    ) -> Result<Command, String> {
        match std::fs::metadata(cwd) {
            Ok(metadata) if metadata.is_dir() => {}
            Ok(_) => {
                return Err(format!(
                    "cannot enter working directory {}: Not a directory",
                    cwd.display()
                ));
            }
            Err(error) => {
                return Err(format!(
                    "cannot enter working directory {}: {}",
                    cwd.display(),
                    crate::terminal_text::io_reason(&error)
                ));
            }
        }
        let mut command = match place.confinement {
            Confinement::Unrestricted => {
                let mut command = match self {
                    Self::Named(name) => Command::new(&place.executable, name),
                    Self::ManagedPython(prefix) => {
                        Command::new(&place.executable, prefix.join("bin/python3"))
                    }
                }
                .map_err(|error| crate::terminal_text::io_reason(&error))?;
                command.envs(ENVIRONMENT).envs(env);
                if descendants == Descendants::Retain {
                    command.retain_descendants();
                }
                command
            }
            Confinement::Jailed(..) => jailed_command(self, place, env, cwd, descendants)?,
        };
        command.current_dir(cwd);
        Ok(command)
    }
}
