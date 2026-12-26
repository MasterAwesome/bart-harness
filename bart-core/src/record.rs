mod fork;
mod format;
mod replay;
mod writer;

use std::{
    collections::HashMap,
    fs::{self, DirBuilder, File},
    io,
    os::unix::fs::{DirBuilderExt, PermissionsExt},
    path::{Component, Path, PathBuf},
    sync::{Arc, Mutex},
    time::SystemTime,
};

use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use crate::{
    conversation::{Conversation, Repairs},
    history::Message,
};

use format::{Entries, Entry, Header, NestedHeader};
use replay::{Parsed, parse};
use writer::Writer;

pub(crate) use fork::{ForkPaths, copy_record_file};
pub(crate) use format::RecordedPrompt;
pub use replay::{Inspection, InspectionScope};
pub(crate) use writer::{ForkGuard, PendingWrite, Recorder, WeakWriterHandle, WriterLease};

pub(crate) const RECORD: &str = "session.jsonl";
const PREVIEW_CHARS: usize = 80;

type ProjectCache = HashMap<String, Cached>;
type Summaries = HashMap<PathBuf, Arc<ProjectCache>>;
type ClosedNonempty = Arc<Mutex<Option<(PathBuf, Identity)>>>;

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Meta {
    pub cwd: PathBuf,
    pub provider: String,
    pub model: String,
    pub effort: Option<String>,
}

#[derive(Clone)]
pub struct Sessions {
    root: PathBuf,
    permanent: Option<PathBuf>,
    dir: PathBuf,
    summaries: Arc<Mutex<Summaries>>,
    closed_nonempty: ClosedNonempty,
}

pub struct Resumed {
    pub(crate) id: String,
    pub(crate) record: Recorder,
    pub(crate) previous: Meta,
    pub name: Option<String>,
    pub(crate) prompt: Option<RecordedPrompt>,
    pub(crate) conversation: Conversation,
}

pub(crate) struct PendingNested {
    id: String,
    directory: tempfile::TempDir,
}

impl PendingNested {
    pub(crate) fn commit(self) -> String {
        let _ = self.directory.keep();
        self.id
    }
}

#[derive(Clone)]
pub struct Summary {
    pub id: String,
    pub modified: SystemTime,
    pub description: Result<Description, String>,
    pub in_use: bool,
    pub here: bool,
}

#[derive(Clone, Debug, Serialize)]
pub struct Description {
    pub meta: Meta,
    pub preview: String,
}

#[derive(Clone, PartialEq, Eq)]
struct Identity {
    size: u64,
    modified: SystemTime,
}

#[derive(Clone)]
struct Cached {
    identity: Identity,
    summary: Result<(Description, bool), String>,
}

impl Sessions {
    pub(crate) fn with_permanent(mut self, state: PathBuf) -> Self {
        self.permanent = Some(state);
        self
    }

    pub(crate) fn permanent(&self) -> Option<PathBuf> {
        self.permanent.clone()
    }

    pub(crate) fn root(&self) -> &Path {
        &self.root
    }

    #[must_use]
    pub fn new(root: &Path, cwd: &Path) -> Self {
        let digest = Sha256::digest(cwd.as_os_str().as_encoded_bytes());
        let name: String = cwd
            .file_name()
            .map(|name| name.to_string_lossy().into_owned())
            .unwrap_or_default()
            .chars()
            .map(|c| {
                if c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.') {
                    c
                } else {
                    '_'
                }
            })
            .take(40)
            .collect();
        let hash = u32::from_be_bytes([digest[0], digest[1], digest[2], digest[3]]);
        Self {
            root: root.to_owned(),
            permanent: None,
            dir: root.join(format!("{name}-{hash:08x}")),
            summaries: Arc::default(),
            closed_nonempty: Arc::default(),
        }
    }

    #[must_use]
    pub fn dir(&self, id: &str) -> PathBuf {
        self.dir.join(id)
    }

    pub(crate) fn resolve_root(&self, path: &Path) -> io::Result<PathBuf> {
        let relative = path.strip_prefix(&self.root).map_err(io::Error::other)?;
        Ok(self.root.canonicalize()?.join(relative))
    }

    pub(crate) fn create(&self, meta: &Meta, project: &str) -> io::Result<(String, Recorder)> {
        let id = crate::random::uuid_v7()?;
        let path = self.dir.join(&id).join(RECORD);
        let mut recorder = Writer::create(&path, meta, project)?;
        recorder.project = Some((path, self.clone()));
        Ok((id, Recorder::from_writer(recorder, project.to_owned())))
    }

    pub(crate) fn create_nested(
        root: &Path,
        meta: &Meta,
        project: &str,
        name: String,
        role: Option<String>,
        ephemeral: bool,
    ) -> io::Result<PendingNested> {
        if let Err(error) = DirBuilder::new().mode(0o700).create(root)
            && (error.kind() != io::ErrorKind::AlreadyExists || !root.symlink_metadata()?.is_dir())
        {
            return Err(error);
        }
        let id = crate::random::uuid_v7()?;
        let dir = tempfile::Builder::new()
            .prefix(&id)
            .rand_bytes(0)
            .permissions(fs::Permissions::from_mode(0o700))
            .tempdir_in(root)?;
        let mut header = Header::new(meta, project);
        header.nested = NestedHeader {
            delegated: true,
            agent_name: Some(name),
            role,
            generation_id: Some(id.clone()),
            ephemeral,
        };
        Writer::create_with_header(&dir.path().join(RECORD), header)?;
        File::open(root)?.sync_all()?;
        Ok(PendingNested { id, directory: dir })
    }

    pub(crate) fn delete_nested(root: &Path, id: &str) -> io::Result<()> {
        if !root.symlink_metadata()?.is_dir() {
            return Err(io::Error::other("invalid agents directory"));
        }
        Self::delete_in(root, id)
    }

    pub fn resume(&self, id: &str) -> io::Result<Resumed> {
        let path = self.record(id)?;
        self.resume_file(id, path.clone(), crate::persist::open_append(&path)?)
    }

    pub(crate) fn nested_header(dir: &Path) -> io::Result<(NestedHeader, Meta)> {
        let file = crate::persist::open(&dir.join(RECORD))?;
        match Entries::new(&file).next().transpose()? {
            Some(Entry::Session(header)) => Ok((header.nested, header.meta)),
            _ => Err(io::Error::other("missing subagent header")),
        }
    }

    pub(crate) fn open_nested(&self, dir: &Path) -> io::Result<Resumed> {
        let path = dir.join(RECORD);
        let file = crate::persist::open_append(&path)?;
        let (Some(root), Some(generation)) = (
            dir.ancestors().nth(2).and_then(Path::file_name),
            dir.file_name(),
        ) else {
            return Err(io::Error::other("invalid subagent directory"));
        };
        let digest = Sha256::new()
            .chain_update(root.as_encoded_bytes())
            .chain_update([0])
            .chain_update(generation.as_encoded_bytes())
            .finalize();
        let mut bytes = [0; 16];
        bytes.copy_from_slice(&digest[..16]);
        let id = uuid::Builder::from_custom_bytes(bytes)
            .into_uuid()
            .to_string();
        self.resume_file_inner(&id, path, file, false)
    }

    fn resume_file(&self, id: &str, path: PathBuf, file: File) -> io::Result<Resumed> {
        self.resume_file_inner(id, path, file, true)
    }

    fn resume_file_inner(
        &self,
        id: &str,
        path: PathBuf,
        file: File,
        cache_close: bool,
    ) -> io::Result<Resumed> {
        let mut record = Writer::lock(file)?;
        let Parsed {
            meta,
            project,
            conversation,
            name,
            prompt,
            complete,
            retained,
        } = parse(Entries::new(&record.file))?;
        let (previous, project) = meta
            .zip(project)
            .ok_or_else(|| io::Error::other("the record does not describe its session"))?;
        record.file.set_len(complete)?;
        record.retained = retained;
        if cache_close {
            record.project = Some((path, self.clone()));
        }
        Ok(Resumed {
            id: id.to_owned(),
            record: Recorder::from_writer(record, project),
            previous,
            name,
            prompt,
            conversation,
        })
    }

    fn summaries(&self) -> std::sync::MutexGuard<'_, Summaries> {
        self.summaries
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    fn scan_project(
        &self,
        dir: &Path,
        cached: Option<&ProjectCache>,
        found: &mut Vec<Summary>,
    ) -> io::Result<ProjectCache> {
        let mut project = ProjectCache::new();
        let entries = match fs::read_dir(dir) {
            Ok(entries) => entries,
            Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(project),
            Err(error) => return Err(error),
        };
        for entry in entries {
            let Some(entry) = dir_entry(entry)? else {
                continue;
            };
            let Some(id) = entry.file_name().to_str().map(str::to_owned) else {
                continue;
            };
            let path = entry.path().join(RECORD);
            let file = match crate::persist::open(&path) {
                Ok(file) => file,
                Err(error) => {
                    let modified = match entry.metadata().and_then(|meta| meta.modified()) {
                        Ok(modified) => modified,
                        Err(meta_err) if meta_err.kind() == io::ErrorKind::NotFound => continue,
                        Err(meta_err) => return Err(meta_err),
                    };
                    let missing = error.kind() == io::ErrorKind::NotFound;
                    found.push(Summary {
                        id,
                        modified,
                        description: Err(if missing {
                            "session.jsonl is missing".into()
                        } else {
                            error.to_string()
                        }),
                        in_use: !missing,
                        here: dir == self.dir,
                    });
                    continue;
                }
            };
            let metadata = file.metadata()?;
            let modified = metadata.modified()?;
            let identity = Identity {
                size: metadata.len(),
                modified,
            };
            let in_use = in_use(&file)?;
            let summary = cached
                .and_then(|cache| cache.get(&id))
                .filter(|cached| cached.identity == identity)
                .map_or_else(
                    || summarize_file(&file).map_err(|error| error.to_string()),
                    |cached| cached.summary.clone(),
                );
            project.insert(
                id.clone(),
                Cached {
                    identity,
                    summary: summary.clone(),
                },
            );
            found.push(Summary {
                id,
                modified,
                description: summary.map(|(description, _)| description),
                in_use,
                here: dir == self.dir,
            });
        }
        Ok(project)
    }

    fn sort_summaries(found: &mut [Summary]) -> io::Result<()> {
        let total = found.iter().fold(0usize, |acc, summary| {
            acc.saturating_add(summary_bytes(summary))
        });
        if total > 128 * 1024 * 1024 {
            return Err(io::Error::other(
                "session listing exceeds the 128 MiB safety limit",
            ));
        }
        found.sort_by_key(|summary| std::cmp::Reverse(summary.modified));
        Ok(())
    }

    pub fn list_here(&self) -> io::Result<Vec<Summary>> {
        let cached = self.summaries().get(&self.dir).cloned();
        let mut found = Vec::new();
        let project = self.scan_project(&self.dir, cached.as_deref(), &mut found)?;
        Self::sort_summaries(&mut found)?;
        self.summaries().insert(self.dir.clone(), Arc::new(project));
        Ok(found)
    }

    pub fn list_all(&self) -> io::Result<Vec<Summary>> {
        let projects = match fs::read_dir(&self.root) {
            Ok(entries) => entries,
            Err(error) if error.kind() == io::ErrorKind::NotFound => {
                self.summaries().clear();
                return Ok(Vec::new());
            }
            Err(error) => return Err(error),
        };
        let cached = self.summaries().clone();
        let mut refreshed = HashMap::new();
        let mut found = Vec::new();
        for project in projects {
            let Some(project) = dir_entry(project)? else {
                continue;
            };
            let dir = project.path();
            let entries =
                self.scan_project(&dir, cached.get(&dir).map(AsRef::as_ref), &mut found)?;
            refreshed.insert(dir, Arc::new(entries));
        }
        Self::sort_summaries(&mut found)?;
        *self.summaries() = refreshed;
        Ok(found)
    }

    pub fn latest(&self) -> io::Result<Option<String>> {
        let entries = match fs::read_dir(&self.dir) {
            Ok(entries) => entries,
            Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
            Err(error) => return Err(error),
        };
        let mut latest = None;
        for entry in entries {
            let Some(entry) = dir_entry(entry)? else {
                continue;
            };
            let modified = match fs::metadata(entry.path().join(RECORD)) {
                Ok(metadata) => metadata.modified()?,
                Err(error) if error.kind() == io::ErrorKind::NotFound => {
                    match entry.metadata().and_then(|meta| meta.modified()) {
                        Ok(modified) => modified,
                        Err(meta_err) if meta_err.kind() == io::ErrorKind::NotFound => continue,
                        Err(meta_err) => return Err(meta_err),
                    }
                }
                Err(error) => return Err(error),
            };
            if latest.as_ref().is_none_or(|(time, _)| modified > *time) {
                latest = Some((modified, entry.file_name().to_string_lossy().into_owned()));
            }
        }
        Ok(latest.map(|(_, id)| id))
    }

    pub fn locate(&self, id: &str) -> io::Result<Self> {
        if self.record(id)?.is_file() {
            return Ok(self.clone());
        }
        let mut incomplete = None;
        let entries = match fs::read_dir(&self.root) {
            Ok(entries) => entries,
            Err(error) if error.kind() == io::ErrorKind::NotFound => {
                return Err(io::Error::new(
                    io::ErrorKind::NotFound,
                    format!("no session named {id:?}"),
                ));
            }
            Err(error) => return Err(error),
        };
        for project in entries {
            let dir = project?.path();
            if dir.join(id).is_dir() {
                let located = Self {
                    dir,
                    ..self.clone()
                };
                if located.record(id)?.is_file() {
                    return Ok(located);
                }
                incomplete.get_or_insert(located);
            }
        }
        incomplete.ok_or_else(|| {
            io::Error::new(io::ErrorKind::NotFound, format!("no session named {id:?}"))
        })
    }

    pub fn directory(&self, id: &str) -> io::Result<PathBuf> {
        Ok(summarize(&self.record(id)?)?.meta.cwd)
    }

    pub fn delete(&self, id: &str) -> io::Result<()> {
        Self::delete_in(&self.dir, id)
    }

    fn delete_in(root: &Path, id: &str) -> io::Result<()> {
        let dir = Self::checked_dir(root, id)?;
        let _record = match crate::persist::open(&dir.join(RECORD)) {
            Ok(file) => Some(Writer::lock(file)?),
            Err(error) if error.kind() == io::ErrorKind::NotFound => None,
            Err(error) => return Err(error),
        };
        fs::remove_dir_all(dir)
    }

    pub fn delete_if_empty(&self, id: &str) -> io::Result<bool> {
        let path = self.record(id)?;
        let record = Writer::lock(crate::persist::open(&path)?)?;
        let metadata = record.file.metadata()?;
        let identity = Identity {
            size: metadata.len(),
            modified: metadata.modified()?,
        };
        if self
            .closed_nonempty
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .as_ref()
            .is_some_and(|(closed, known)| *closed == path && *known == identity)
        {
            return Ok(true);
        }
        let outline = Outline::read(&record.file)?;
        if outline.messages == 0 && outline.name.is_none() {
            fs::remove_dir_all(self.dir(id))?;
            Ok(false)
        } else {
            Ok(true)
        }
    }

    pub(crate) fn record(&self, id: &str) -> io::Result<PathBuf> {
        Ok(Self::checked_dir(&self.dir, id)?.join(RECORD))
    }

    fn checked_dir(root: &Path, id: &str) -> io::Result<PathBuf> {
        let mut components = Path::new(id).components();
        match (components.next(), components.next()) {
            (Some(Component::Normal(_)), None) => Ok(root.join(id)),
            _ => Err(io::Error::new(
                io::ErrorKind::NotFound,
                format!("no session named {id:?}"),
            )),
        }
    }
}

fn dir_entry(entry: io::Result<fs::DirEntry>) -> io::Result<Option<fs::DirEntry>> {
    let entry = match entry {
        Ok(entry) => entry,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(error),
    };
    match entry.file_type() {
        Ok(kind) if kind.is_dir() => Ok(Some(entry)),
        Ok(_) => Ok(None),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(error),
    }
}

fn summary_bytes(summary: &Summary) -> usize {
    let description = match &summary.description {
        Ok(d) => d
            .preview
            .len()
            .saturating_add(d.meta.cwd.as_os_str().len())
            .saturating_add(d.meta.provider.len())
            .saturating_add(d.meta.model.len())
            .saturating_add(d.meta.effort.as_deref().map_or(0, str::len)),
        Err(error) => error.len(),
    };
    std::mem::size_of::<Summary>()
        .saturating_add(summary.id.len())
        .saturating_add(description)
}

fn in_use(file: &File) -> io::Result<bool> {
    match file.try_lock_shared() {
        Ok(()) => {
            file.unlock()?;
            Ok(false)
        }
        Err(std::fs::TryLockError::WouldBlock) => Ok(true),
        Err(std::fs::TryLockError::Error(error)) => Err(error),
    }
}

fn summarize(path: &Path) -> io::Result<Description> {
    summarize_file(&crate::persist::open(path)?).map(|(description, _)| description)
}

fn summarize_file(file: &File) -> io::Result<(Description, bool)> {
    let Outline {
        meta,
        first_user,
        name,
        ..
    } = Outline::read(file)?;
    let meta = meta.ok_or_else(|| io::Error::other("record has no session description"))?;
    let named = name.is_some();
    let mut preview = name
        .or_else(|| {
            first_user.map(|(_, text)| {
                text.split_whitespace()
                    .flat_map(|word| std::iter::once(' ').chain(word.chars()))
                    .skip(1)
                    .take(PREVIEW_CHARS + 1)
                    .collect()
            })
        })
        .unwrap_or_default();
    if let Some((end, _)) = preview.char_indices().nth(PREVIEW_CHARS) {
        preview.truncate(end);
        preview.push('…');
    }
    Ok((Description { meta, preview }, named))
}

#[derive(Default)]
struct Outline {
    name: Option<String>,
    meta: Option<Meta>,
    messages: usize,
    first_user: Option<(usize, Arc<str>)>,
}

impl Outline {
    fn read(file: &File) -> io::Result<Self> {
        let mut outline = Self::default();
        for entry in Entries::new(file) {
            outline.apply(entry?)?;
        }
        Ok(outline)
    }

    fn apply(&mut self, entry: Entry) -> io::Result<()> {
        match entry {
            Entry::Name(name) => self.name = Some(name),
            Entry::Session(header) => self.meta = Some(header.meta),
            Entry::Metadata(meta) => self.meta = Some(meta),
            Entry::Messages(messages) => {
                for message in messages {
                    if self.first_user.is_none()
                        && let Message::User(text) = message
                    {
                        self.first_user = Some((self.messages, text));
                    }
                    self.messages += 1;
                }
            }
            Entry::Rewind(kept) => {
                if kept > self.messages {
                    return Err(io::Error::other("rewind is outside history"));
                }
                self.messages = kept;
                self.first_user.take_if(|(at, _)| *at >= kept);
            }
            Entry::Repair { history, .. } => {
                for (at, _) in history {
                    if let Some((first, _)) = &mut self.first_user
                        && at <= *first
                    {
                        *first += 1;
                    }
                    self.messages += 1;
                }
            }
            Entry::Compact { .. } | Entry::Prompt(_) | Entry::Review(_) => {}
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests;
