mod format;

use std::{
    collections::HashMap,
    fs::{self, DirBuilder, File, OpenOptions},
    future::Future,
    io::{self, Write},
    os::unix::fs::{DirBuilderExt, MetadataExt, OpenOptionsExt, PermissionsExt},
    path::{Component, Path, PathBuf},
    pin::Pin,
    sync::{Arc, Condvar, LazyLock, Mutex},
    time::{SystemTime, UNIX_EPOCH},
};

use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use crate::history::Message;
use format::NestedHeader;
pub(crate) use format::RecordedPrompt;
use format::{Entries, Entry, Header, Timed};

const RECORD: &str = "session.jsonl";
const PREVIEW_CHARS: usize = 80;
const MAX_REPLAY_BYTES: usize = 512 * 1024 * 1024;

pub(crate) type PendingWrite = Pin<Box<dyn Future<Output = io::Result<()>> + Send + Sync>>;

use crate::conversation::{Conversation, Repairs};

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
    dir: PathBuf,
    summaries: Arc<Mutex<Summaries>>,
    closed_nonempty: ClosedNonempty,
}

pub struct Resumed {
    pub id: String,
    pub(crate) record: Recorder,
    pub previous: Meta,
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
    description: Result<Description, String>,
}

impl Sessions {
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
        recorder.closed_nonempty = Some((path, self.closed_nonempty.clone()));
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
            record.closed_nonempty = Some((path, self.closed_nonempty.clone()));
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

    pub fn fork(&self, id: &str) -> io::Result<Resumed> {
        let source_dir = self.dir(id);
        let source_path = self.record(id)?;
        let source_file = crate::persist::open(&source_path)?;
        let new_id = crate::random::uuid_v7()?;
        let destination = self.dir(&new_id);
        let staging = tempfile::Builder::new()
            .permissions(fs::Permissions::from_mode(0o700))
            .tempdir_in(&source_dir)?;
        let paths = ForkPaths {
            source: &source_dir.join("output"),
            destination: &destination.join("output"),
        };
        copy_output_dir(
            &source_dir.join("output"),
            &staging.path().join("output"),
            &paths,
        )?;
        copy_record_file(&source_file, &staging.path().join(RECORD), &paths, true)?;
        let board_root = self.resolve_root(&source_dir)?;
        crate::agent::supervisor::swarm::snapshot(&board_root, staging.path())?;
        let source_agents = source_dir.join("agents");
        if source_agents.try_exists()? {
            let dest_agents = staging.path().join("agents");
            DirBuilder::new().mode(0o700).create(&dest_agents)?;
            for entry in fs::read_dir(&source_agents)? {
                let entry = entry?;
                if !entry.file_type()?.is_dir() {
                    continue;
                }
                let name = entry.file_name();
                if name.to_str().is_none_or(|name| name.starts_with('.')) {
                    continue;
                }
                let child_source = entry.path();
                let child_record = child_source.join(RECORD);
                let child_file = crate::persist::open(&child_record).map_err(|error| {
                    io::Error::new(
                        error.kind(),
                        format!("cannot copy {}: {error}", child_record.display()),
                    )
                })?;
                let child_staging = dest_agents.join(&name);
                DirBuilder::new().mode(0o700).create(&child_staging)?;
                let child_paths = ForkPaths {
                    source: &child_source.join("output"),
                    destination: &destination.join("agents").join(&name).join("output"),
                };
                copy_output_dir(
                    &child_source.join("output"),
                    &child_staging.join("output"),
                    &child_paths,
                )?;
                copy_record_file(
                    &child_file,
                    &child_staging.join(RECORD),
                    &child_paths,
                    false,
                )?;
            }
        }
        let resumed = self.resume_file(
            &new_id,
            destination.join(RECORD),
            crate::persist::open_append(&staging.path().join(RECORD))?,
        )?;
        if resumed.conversation.history().is_empty() {
            return Err(io::Error::other("nothing to fork yet"));
        }
        fs::rename(staging.path(), destination)?;
        let _ = staging.keep();
        File::open(&self.dir)?.sync_all()?;
        Ok(resumed)
    }

    fn summaries(&self) -> std::sync::MutexGuard<'_, Summaries> {
        self.summaries.lock().expect(crate::NOT_POISONED)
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
            let description = cached
                .and_then(|cache| cache.get(&id))
                .filter(|cached| cached.identity == identity)
                .map_or_else(
                    || summarize_file(&file).map_err(|error| error.to_string()),
                    |cached| cached.description.clone(),
                );
            project.insert(
                id.clone(),
                Cached {
                    identity,
                    description: description.clone(),
                },
            );
            found.push(Summary {
                id,
                modified,
                description,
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
                return Err(io::Error::other(format!("no session named {id:?}")));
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
        incomplete.ok_or_else(|| io::Error::other(format!("no session named {id:?}")))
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
            .expect(crate::NOT_POISONED)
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

    fn record(&self, id: &str) -> io::Result<PathBuf> {
        Ok(Self::checked_dir(&self.dir, id)?.join(RECORD))
    }

    fn checked_dir(root: &Path, id: &str) -> io::Result<PathBuf> {
        let mut components = Path::new(id).components();
        match (components.next(), components.next()) {
            (Some(Component::Normal(_)), None) => Ok(root.join(id)),
            _ => Err(io::Error::other(format!("no session named {id:?}"))),
        }
    }
}

#[derive(Default)]
struct Retained {
    history: Vec<usize>,
    bytes: usize,
    window: Option<RetainedWindow>,
    checkpoints: Vec<RetainedCheckpoint>,
}

#[derive(Clone)]
struct RetainedWindow {
    bytes: usize,
    messages: Vec<usize>,
}

struct RetainedCheckpoint {
    through: usize,
    window: RetainedWindow,
}

impl Retained {
    fn bytes(&self) -> usize {
        self.checkpoints.iter().map(|s| s.window.bytes).fold(
            self.bytes
                .saturating_add(self.window.as_ref().map_or(0, |w| w.bytes)),
            usize::saturating_add,
        )
    }

    fn apply(&mut self, entry: &Entry) -> io::Result<()> {
        let charge = |message: &Message| {
            crate::history::message_len(message).saturating_add(size_of::<Message>())
        };
        match entry {
            Entry::Messages(messages) => {
                for message in messages {
                    let bytes = charge(message);
                    self.history.push(bytes);
                    self.bytes = self.bytes.saturating_add(bytes);
                    if let Some(window) = &mut self.window {
                        window.bytes = window.bytes.saturating_add(bytes);
                        window.messages.push(bytes);
                    }
                }
            }
            Entry::Rewind(kept) => {
                if *kept > self.history.len() {
                    return Err(io::Error::other("rewind is outside history"));
                }
                self.history.truncate(*kept);
                self.bytes = self.history.iter().copied().fold(0, usize::saturating_add);
                self.checkpoints.retain(|saved| saved.through <= *kept);
                self.window = self.checkpoints.last().map(|saved| {
                    let mut window = saved.window.clone();
                    let suffix = &self.history[saved.through..];
                    window.messages.extend_from_slice(suffix);
                    window.bytes = window
                        .bytes
                        .saturating_add(suffix.iter().copied().fold(0, usize::saturating_add));
                    window
                });
            }
            Entry::Compact { window, estimate } => {
                if estimate.messages > window.len() {
                    return Err(io::Error::other("checkpoint is outside window"));
                }
                let window = RetainedWindow {
                    bytes: window.iter().map(charge).fold(0, usize::saturating_add),
                    messages: window.iter().map(charge).collect(),
                };
                self.checkpoints.push(RetainedCheckpoint {
                    through: self.history.len(),
                    window: window.clone(),
                });
                self.window = Some(window);
            }
            Entry::Repair { history, window } => {
                for (at, message) in history {
                    if *at > self.history.len() {
                        return Err(io::Error::other("repair is outside history"));
                    }
                    let bytes = charge(message);
                    for saved in &mut self.checkpoints {
                        if *at < saved.through {
                            saved.through += 1;
                        }
                    }
                    self.history.insert(*at, bytes);
                    self.bytes = self.bytes.saturating_add(bytes);
                }
                for (at, message) in window {
                    let Some(target) = &mut self.window else {
                        return Err(io::Error::other("repair has no compacted window"));
                    };
                    if *at > target.messages.len() {
                        return Err(io::Error::other("repair is outside window"));
                    }
                    let bytes = charge(message);
                    if let Some(saved) = self.checkpoints.last_mut()
                        && *at < saved.window.messages.len()
                    {
                        saved.window.messages.insert(*at, bytes);
                        saved.window.bytes = saved.window.bytes.saturating_add(bytes);
                    }
                    target.messages.insert(*at, bytes);
                    target.bytes = target.bytes.saturating_add(bytes);
                }
            }
            Entry::Session(_)
            | Entry::Metadata(_)
            | Entry::Name(_)
            | Entry::Prompt(_)
            | Entry::Review(_) => {}
        }
        if self.bytes() > MAX_REPLAY_BYTES {
            return Err(io::Error::new(
                io::ErrorKind::FileTooLarge,
                "retained session replay exceeds the 512 MiB bound",
            ));
        }
        Ok(())
    }
}

#[derive(Default)]
struct Parsed {
    retained: Retained,
    complete: u64,
    name: Option<String>,
    prompt: Option<RecordedPrompt>,
    meta: Option<Meta>,
    project: Option<String>,
    conversation: Conversation,
}

#[derive(Clone, Copy)]
pub enum InspectionScope {
    Recent,
    Full,
}

pub struct Inspection {
    identity: (u64, u64),
    dir: PathBuf,
    lines: usize,
    parsed: Box<Parsed>,
    start: u64,
    appended: Option<usize>,
}

impl Inspection {
    pub(crate) fn read(
        dir: &Path,
        previous: Option<Self>,
        scope: InspectionScope,
    ) -> io::Result<Self> {
        let recent = matches!(scope, InspectionScope::Recent);
        let file = crate::persist::open(&dir.join(RECORD))?;
        let meta = file.metadata()?;
        let identity = (meta.dev(), meta.ino());
        let mut log = if let Some(mut log) = previous.filter(|log| {
            log.dir == dir
                && log.identity == identity
                && log.parsed.complete <= meta.len()
                && (recent || log.start == 0)
        }) {
            const MAX_INLINE_APPEND: u64 = 64 * 1024;
            log.appended = (meta.len() - log.parsed.complete <= MAX_INLINE_APPEND)
                .then(|| log.parsed.conversation.history().len());
            log
        } else {
            let start = if recent {
                recent_start(&file, meta.len())?
            } else {
                0
            };
            Self {
                identity,
                dir: dir.to_owned(),
                lines: usize::from(start != 0),
                start,
                appended: None,
                parsed: Box::new(Parsed {
                    complete: start,
                    ..Parsed::default()
                }),
            }
        };
        let mut entries = Entries::tail(&file, log.parsed.complete, log.lines)?;
        while let Some(timed) = entries.read_timed()? {
            match &timed.entry {
                Entry::Repair { .. } | Entry::Rewind(_) if log.start != 0 => {
                    return Self::read(dir, None, InspectionScope::Full);
                }
                Entry::Repair { .. }
                | Entry::Rewind(_)
                | Entry::Compact { .. }
                | Entry::Review(_) => log.appended = None,
                _ => {}
            }
            log.parsed.apply(timed)?;
        }
        log.parsed.complete = entries.complete;
        log.lines = entries.index;
        Ok(log)
    }

    #[must_use]
    pub fn partial(&self) -> bool {
        self.start != 0
    }

    #[must_use]
    pub fn appended(&self) -> Option<&[Message]> {
        self.parsed.conversation.history().get(self.appended?..)
    }

    #[must_use]
    pub fn bytes(&self) -> usize {
        self.parsed.retained.bytes()
    }

    pub fn entries(&self) -> impl Iterator<Item = crate::history::Entry<'_>> {
        self.parsed.conversation.entries()
    }

    #[must_use]
    pub fn reviews(&self) -> &std::collections::VecDeque<crate::history::Review> {
        self.parsed.conversation.reviews()
    }
}

fn recent_start(file: &File, len: u64) -> io::Result<u64> {
    use std::os::unix::fs::FileExt as _;
    const TAIL: usize = 256 * 1024;
    if len <= TAIL as u64 {
        return Ok(0);
    }
    Entries::new(file).read_timed()?;
    let mut bytes = vec![0; TAIL];
    let start = len - TAIL as u64;
    file.read_exact_at(&mut bytes, start)?;
    let mut offset = start;
    let mut assistant = None;
    for line in bytes.split_inclusive(|b| *b == b'\n') {
        if offset != start && line.ends_with(b"\n") {
            if line.starts_with(br#"{"event":"messages","data":[{"role":"user""#) {
                return Ok(offset);
            }
            if assistant.is_none()
                && line.starts_with(br#"{"event":"messages","data":[{"role":"assistant""#)
            {
                assistant = Some(offset);
            }
        }
        offset += line.len() as u64;
    }
    Ok(assistant.unwrap_or(0))
}

impl Parsed {
    fn apply(&mut self, timed: Timed<Entry>) -> io::Result<()> {
        let entry = timed.entry;
        self.retained.apply(&entry)?;
        match entry {
            Entry::Name(latest) => self.name = Some(latest),
            Entry::Prompt(latest) => self.prompt = Some(latest),
            Entry::Session(header) => {
                self.meta = Some(header.meta);
                self.project = Some(header.project);
            }
            Entry::Metadata(latest) => self.meta = Some(latest),
            Entry::Messages(messages) => self.conversation.replay(messages, timed.serial_tools),
            Entry::Rewind(kept) => self.conversation.rewind(kept),
            Entry::Compact { window, estimate } => self.conversation.compact(window, estimate),
            Entry::Repair { history, window } => self.conversation.repair(history, window),
            Entry::Review(review) => self.conversation.review(review),
        }
        Ok(())
    }
}

fn parse(mut entries: Entries<'_>) -> io::Result<Parsed> {
    let mut parsed = Parsed::default();
    while let Some(timed) = entries.read_timed()? {
        parsed.apply(timed)?;
    }
    parsed.complete = entries.complete;
    parsed.conversation.share_payloads();
    Ok(parsed)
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
    summarize_file(&crate::persist::open(path)?)
}

fn summarize_file(file: &File) -> io::Result<Description> {
    let Outline {
        meta,
        first_user,
        name,
        ..
    } = Outline::read(file)?;
    let meta = meta.ok_or_else(|| io::Error::other("record has no session description"))?;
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
    Ok(Description { meta, preview })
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

type Release = Arc<(Mutex<bool>, Condvar)>;
static CLOSING: LazyLock<Mutex<HashMap<(u64, u64), Release>>> = LazyLock::new(Mutex::default);

pub(crate) struct WeakWriterHandle(std::sync::Weak<tokio::sync::Mutex<Writer>>);

#[derive(Clone)]
pub(crate) struct WriterLease {
    _writer: Arc<tokio::sync::Mutex<Writer>>,
}

impl WeakWriterHandle {
    pub(crate) async fn automatic_name(self, base: String) -> Option<String> {
        let path = self
            .0
            .upgrade()?
            .lock()
            .await
            .closed_nonempty
            .as_ref()?
            .0
            .clone();
        tokio::task::spawn_blocking(move || {
            let project = path.parent()?.parent()?;
            let highest = fs::read_dir(project)
                .ok()?
                .flatten()
                .filter(|e| e.file_type().is_ok_and(|kind| kind.is_dir()))
                .map(|e| e.path().join(RECORD))
                .filter(|candidate| *candidate != path)
                .filter_map(|candidate| {
                    let file = crate::persist::open(&candidate).ok()?;
                    let name = Entries::new(&file).last_name().ok()??;
                    let rest = name.strip_prefix(&base)?;
                    if rest.is_empty() {
                        return Some(1);
                    }
                    let suffix = rest.strip_prefix('-')?;
                    suffix
                        .bytes()
                        .all(|c| c.is_ascii_digit())
                        .then(|| suffix.parse::<u64>().ok())?
                        .map(|n| n.max(1))
                })
                .max();
            match highest {
                None => Some(base),
                Some(n) => Some(format!("{base}-{}", n.checked_add(1)?)),
            }
        })
        .await
        .ok()?
    }

    pub(crate) fn try_lease_writer(&self) -> io::Result<WriterLease> {
        self.0
            .upgrade()
            .map(|writer| WriterLease { _writer: writer })
            .ok_or_else(|| io::Error::other("session is closed; artifact save refused"))
    }
}

pub(crate) struct Recorder {
    writer: Arc<tokio::sync::Mutex<Writer>>,
    identity: Option<(u64, u64)>,
    released: Release,
    project: String,
}

impl Drop for Recorder {
    fn drop(&mut self) {
        self.mark_closing();
    }
}

impl Recorder {
    pub(crate) fn weak_writer(&self) -> WeakWriterHandle {
        WeakWriterHandle(Arc::downgrade(&self.writer))
    }

    fn from_writer(writer: Writer, project: String) -> Self {
        Self {
            identity: writer.file.metadata().ok().map(|m| (m.dev(), m.ino())),
            released: writer.released.clone(),
            writer: Arc::new(tokio::sync::Mutex::new(writer)),
            project,
        }
    }

    pub(crate) fn project(&self) -> &str {
        &self.project
    }

    fn mark_closing(&self) {
        if let Some(identity) = self.identity {
            CLOSING
                .lock()
                .expect(crate::NOT_POISONED)
                .insert(identity, self.released.clone());
        }
    }

    pub(crate) fn opening(
        &self,
        meta: Option<&Meta>,
        history: Repairs,
        window: Repairs,
        notices: &[crate::history::Notification],
    ) -> PendingWrite {
        let mut entries = Vec::new();
        if let Some(meta) = meta {
            entries.push(Entry::Metadata(meta.clone()));
        }
        if !history.is_empty() || !window.is_empty() {
            entries.push(Entry::Repair { history, window });
        }
        if !notices.is_empty() {
            entries.push(Entry::Messages(
                notices.iter().cloned().map(Message::Notification).collect(),
            ));
        }
        let writer = Arc::clone(&self.writer);
        Box::pin(async move {
            let mut writer = writer.lock_owned().await;
            tokio::task::spawn_blocking(move || {
                entries.into_iter().try_for_each(|entry| writer.line(entry))
            })
            .await
            .map_err(io::Error::other)?
        })
    }

    fn line(&self, entry: Entry) -> PendingWrite {
        let writer = Arc::clone(&self.writer);
        Box::pin(async move {
            let mut writer = writer.lock_owned().await;
            tokio::task::spawn_blocking(move || writer.line(entry))
                .await
                .map_err(io::Error::other)?
        })
    }

    pub(crate) fn append_batch(&self, messages: Vec<Message>) -> PendingWrite {
        self.line(Entry::Messages(messages))
    }

    pub(crate) fn rename(&self, name: &str) -> PendingWrite {
        self.line(Entry::Name(name.to_owned()))
    }
    pub(crate) fn prompt(&self, prompt: &RecordedPrompt) -> PendingWrite {
        self.line(Entry::Prompt(prompt.clone()))
    }
    pub(crate) fn describe(&self, meta: &Meta) -> PendingWrite {
        self.line(Entry::Metadata(meta.clone()))
    }
    pub(crate) fn review(&self, review: &crate::history::Review) -> PendingWrite {
        self.line(Entry::Review(review.clone()))
    }
    pub(crate) fn rewind(&self, kept: usize) -> PendingWrite {
        self.line(Entry::Rewind(kept))
    }
    pub(crate) fn repair(&self, history: Repairs, window: Repairs) -> PendingWrite {
        self.line(Entry::Repair { history, window })
    }

    pub(crate) fn compact(
        &self,
        window: &[Message],
        estimate: crate::conversation::Estimate,
    ) -> PendingWrite {
        self.line(Entry::Compact {
            window: window.to_vec(),
            estimate,
        })
    }

    pub(crate) fn close(
        self,
        notifications: Vec<crate::history::Notification>,
    ) -> Option<tokio::task::JoinHandle<()>> {
        self.mark_closing();
        if notifications.is_empty() {
            return None;
        }
        Some(tokio::task::spawn_blocking(move || {
            let mut writer = self.writer.clone().blocking_lock_owned();
            let notifications = notifications
                .into_iter()
                .map(Message::Notification)
                .collect();
            if let Err(error) = writer.line(Entry::Messages(notifications)) {
                crate::terminal_text::stderr_line(format_args!(
                    "bart: cannot write the session record: {error}"
                ));
            }
        }))
    }
}

struct Writer {
    released: Release,
    retained: Retained,
    file: File,
    stopped: bool,
    closed_nonempty: Option<(PathBuf, ClosedNonempty)>,
}

impl Drop for Writer {
    // A forked child shares the file; closing ours alone would keep the lock until it execs.
    fn drop(&mut self) {
        if !self.retained.history.is_empty()
            && !self.stopped
            && let Some((path, cache)) = &self.closed_nonempty
            && let Ok(metadata) = self.file.metadata()
            && let Ok(modified) = metadata.modified()
        {
            *cache.lock().expect(crate::NOT_POISONED) = Some((
                path.clone(),
                Identity {
                    size: metadata.len(),
                    modified,
                },
            ));
        }
        let _ = self.file.unlock();
        if let Ok(metadata) = self.file.metadata() {
            let mut closing = CLOSING.lock().expect(crate::NOT_POISONED);
            let identity = (metadata.dev(), metadata.ino());
            if closing
                .get(&identity)
                .is_some_and(|released| Arc::ptr_eq(released, &self.released))
            {
                closing.remove(&identity);
            }
        }
        *self.released.0.lock().expect(crate::NOT_POISONED) = true;
        self.released.1.notify_all();
    }
}

impl Writer {
    fn lock(file: File) -> io::Result<Self> {
        let metadata = file.metadata()?;
        let closing = CLOSING
            .lock()
            .expect(crate::NOT_POISONED)
            .get(&(metadata.dev(), metadata.ino()))
            .cloned();
        if let Some(released) = closing {
            drop(
                released
                    .1
                    .wait_while(released.0.lock().expect(crate::NOT_POISONED), |done| !*done)
                    .expect(crate::NOT_POISONED),
            );
        }
        match file.try_lock() {
            Ok(()) => Ok(Self {
                file,
                retained: Retained::default(),
                stopped: false,
                closed_nonempty: None,
                released: Arc::default(),
            }),
            Err(std::fs::TryLockError::WouldBlock) => Err(io::Error::other(
                "the session is open in another Bart process",
            )),
            Err(std::fs::TryLockError::Error(error)) => Err(error),
        }
    }

    fn create(path: &Path, meta: &Meta, project: &str) -> io::Result<Self> {
        Self::create_with_header(path, Header::new(meta, project))
    }

    fn create_with_header(path: &Path, header: Header) -> io::Result<Self> {
        let existing = path.ancestors().skip(1).find(|dir| dir.exists());
        if let Some(dir) = path.parent() {
            DirBuilder::new().recursive(true).mode(0o700).create(dir)?;
        }
        let file = OpenOptions::new()
            .append(true)
            .create_new(true)
            .mode(0o600)
            .open(path)?;
        let mut recorder = Self::lock(file)?;
        recorder.line(Entry::Session(header))?;
        for dir in path.ancestors().skip(1) {
            File::open(dir)?.sync_all()?;
            if Some(dir) == existing {
                break;
            }
        }
        Ok(recorder)
    }

    fn line(&mut self, entry: Entry) -> io::Result<()> {
        if self.stopped {
            return Err(io::Error::other(
                "an earlier write failed; the record stops at its last complete line",
            ));
        }
        let result = self
            .retained
            .apply(&entry)
            .and_then(|()| self.write_line(entry));
        if result.is_err() {
            self.stopped = true;
        }
        result
    }

    fn write_line(&mut self, entry: Entry) -> io::Result<()> {
        let time_ms = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_or(0, |elapsed| {
                u64::try_from(elapsed.as_millis()).unwrap_or(u64::MAX)
            });
        let serial_tools = matches!(&entry, Entry::Messages(messages)
            if matches!(&messages[..], [Message::Assistant(response)] if response.has_multiple_calls()));
        let entry = Timed {
            entry,
            time_ms,
            serial_tools,
        };
        let complete = self.file.metadata()?.len();
        let mut line = serde_json::to_vec(&entry).map_err(io::Error::other)?;
        line.push(b'\n');
        if line.len() as u64 > format::MAX_LINE_BYTES {
            return Err(io::Error::new(
                io::ErrorKind::FileTooLarge,
                "session record line exceeds the 256 MiB bound",
            ));
        }
        let written = self
            .file
            .write_all(&line)
            .and_then(|()| self.file.sync_data());
        if written.is_err() {
            let _ = self.file.set_len(complete);
        }
        written
    }
}

fn copy_output_dir(source: &Path, target: &Path, paths: &ForkPaths<'_>) -> io::Result<()> {
    if !source.try_exists()? {
        return Ok(());
    }
    DirBuilder::new().mode(0o700).create(target)?;
    for entry in fs::read_dir(source)? {
        let entry = entry?;
        let name = entry.file_name();
        if !entry.file_type()?.is_file() || name == crate::tool::RUN_JOURNAL {
            continue;
        }
        if name == crate::tool::RUN_DATABASE {
            crate::tool::snapshot_runs(&entry.path(), &target.join(name))?;
        } else {
            paths.copy_artifact(&entry.path(), &target.join(name))?;
        }
    }
    Ok(())
}

fn copy_record_file(
    source_file: &File,
    target_path: &Path,
    paths: &ForkPaths<'_>,
    mark_fork_name: bool,
) -> io::Result<()> {
    let writer = OpenOptions::new()
        .create_new(true)
        .write(true)
        .mode(0o600)
        .open(target_path)?;
    let mut writer = io::BufWriter::new(writer);
    let mut entries = Entries::new(source_file);
    while let Some(mut timed) = entries.read_timed()? {
        match &mut timed.entry {
            Entry::Name(name) if mark_fork_name && !name.ends_with(" (fork)") => {
                name.push_str(" (fork)");
            }
            Entry::Messages(messages)
            | Entry::Compact {
                window: messages, ..
            } => messages.iter_mut().for_each(|m| paths.message(m)),
            Entry::Repair { history, window } => history
                .iter_mut()
                .chain(window)
                .for_each(|(_, m)| paths.message(m)),
            _ => {}
        }
        serde_json::to_writer(&mut writer, &timed)?;
        writer.write_all(b"\n")?;
    }
    writer.flush()?;
    writer.get_ref().sync_all()
}

struct ForkPaths<'a> {
    source: &'a Path,
    destination: &'a Path,
}

impl ForkPaths<'_> {
    fn rebase(&self, path: &mut PathBuf) {
        if path.parent() == Some(self.source)
            && let Some(name) = path.file_name()
        {
            *path = self.destination.join(name);
        }
    }

    fn message(&self, message: &mut Message) {
        match message {
            Message::Media(image) => self.rebase(&mut image.path),
            Message::Assistant(assistant) => {
                for part in &mut assistant.parts {
                    if let crate::history::Content::Media(media) = &mut part.content {
                        self.rebase(&mut Arc::make_mut(media).path);
                    }
                }
            }
            Message::ToolResult(result) => {
                let result = Arc::make_mut(result);
                for file in &mut result.generated {
                    self.rebase(&mut file.path);
                }
                if let Some(saved) = &mut result.saved {
                    self.rebase(&mut saved.path);
                }
            }
            Message::Notification(crate::history::Notification {
                kind: crate::history::NotificationKind::JobFinished { capture, .. },
                ..
            }) => self.rebase(&mut capture.path),
            _ => {}
        }
    }

    fn copy_artifact(&self, source: &Path, target: &Path) -> io::Result<()> {
        let name = source
            .file_stem()
            .and_then(|name| name.to_str())
            .unwrap_or_default();
        let numbered = |prefix| {
            name.strip_prefix(prefix)
                .is_some_and(|id| id.parse::<u64>().is_ok())
        };
        if source.extension().is_some_and(|ext| ext == "json") && numbered("history-") {
            let mut messages: Vec<Message> =
                serde_json::from_reader(io::BufReader::new(crate::persist::open(source)?))?;
            for message in &mut messages {
                self.message(message);
            }
            fs::write(target, serde_json::to_vec(&messages)?)
        } else if source.extension().is_some_and(|ext| ext == "json") && numbered("job-") {
            crate::tool::copy_job_result(source, target, |path| self.rebase(path))
        } else {
            fs::copy(source, target).map(|_| ())
        }
    }
}

#[cfg(test)]
mod tests;
