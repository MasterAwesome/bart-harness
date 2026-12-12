use std::{
    fmt::Write as _,
    fs::{self, File, OpenOptions},
    io::{self, BufWriter, Read, Seek, SeekFrom, Write},
    os::unix::fs::MetadataExt as _,
    path::{Path, PathBuf},
    sync::{Arc, Mutex},
};

use crate::history::{ArtifactOmission, Completeness, SavedArtifact};

pub(in crate::tool) const MAX_FILE_BYTES: usize = 64 * 1024 * 1024;

const MAX_SESSION_BYTES: u64 = 2 * 1024 * 1024 * 1024;
const MAX_CONTINUATIONS: usize = 16_384;
const LARGE_CELL_PREVIEW: usize = 12 * 1024;
const PARTIAL_LINE_PREVIEW: usize = 8 * 1024;

pub(crate) mod runs;

fn session_limit() -> io::Error {
    io::Error::new(
        io::ErrorKind::StorageFull,
        "session artifact limit reached (2 GiB); no evidence deleted",
    )
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Name {
    Code(u64),
    Output(u64),
    Status(u64),
    Process {
        cell: u64,
        call: u32,
    },
    Job(u32),
    JobResult(u32),
    Media {
        number: u64,
        format: file_format::FileFormat,
    },
    Paste(u64),
    History(u64),
}

impl Name {
    fn file(self) -> String {
        match self {
            Self::Code(cell) => format!("code-{cell}.py"),
            Self::Output(cell) => format!("output-{cell}.log"),
            Self::Status(cell) => format!("status-{cell}.jsonl"),
            Self::Process { cell, call } => format!("run-{cell}-{call}.log"),
            Self::Job(id) => format!("job-{id}.log"),
            Self::JobResult(id) => format!("job-{id}.json"),
            Self::Media { number, format } => format!("media-{number}.{}", format.extension()),
            Self::Paste(id) => format!("paste-{id}.txt"),
            Self::History(id) => format!("history-{id}.json"),
        }
    }

    pub(crate) fn reference(self) -> String {
        match self {
            Self::Code(cell) => format!("cell[{cell}].code"),
            Self::Output(cell) => format!("cell[{cell}].output"),
            Self::Status(cell) => format!("cell[{cell}].status"),
            Self::Process { cell, call } => format!("cell[{cell}].run[{call}]"),
            Self::Job(id) | Self::JobResult(id) => format!("job[{id}]"),
            Self::Media { number, .. } => format!("media[{number}]"),
            Self::Paste(id) => format!("paste[{id}]"),
            Self::History(id) => format!("history[{id}]"),
        }
    }
}

/// Numbers never repeat within a session, across resumes and rewinds.
#[derive(Default)]
struct Highest {
    history: u64,
    cell: u64,
    media: u64,
    job: u32,
}

impl Highest {
    fn see(&mut self, file: &str) {
        let number = |prefix: &str| {
            file.strip_prefix(prefix)?
                .split(['.', '-'])
                .next()?
                .parse::<u64>()
                .ok()
        };
        if let Some(history) = number("history-") {
            self.history = self.history.max(history);
        } else if let Some(cell) = number("code-")
            .or_else(|| number("output-"))
            .or_else(|| number("status-"))
        {
            self.cell = self.cell.max(cell);
        } else if let Some(media) = number("media-") {
            self.media = self.media.max(media);
        } else if let Some(job) = number("job-").and_then(|job| u32::try_from(job).ok()) {
            self.job = self.job.max(job);
        }
    }
}

fn next(counter: &std::sync::atomic::AtomicU64, kind: &str) -> io::Result<u64> {
    let ordering = std::sync::atomic::Ordering::Relaxed;
    counter
        .try_update(ordering, ordering, |highest| highest.checked_add(1))
        .map(|highest| highest + 1)
        .map_err(|_| io::Error::other(format!("{kind} numbers are exhausted; start a new session")))
}

pub(in crate::tool) struct Storage {
    dir: PathBuf,
    usage: Mutex<u64>,
    runs: Mutex<Option<runs::Store>>,
    outputs: Mutex<std::collections::BTreeMap<u64, SavedOutput>>,
    writer: std::sync::OnceLock<crate::record::WeakWriterHandle>,
    cells: std::sync::atomic::AtomicU64,
    media: std::sync::atomic::AtomicU64,
    highest_job: u32,
    histories: std::sync::atomic::AtomicU64,
}

impl Storage {
    pub(in crate::tool) fn open(dir: &Path) -> io::Result<Arc<Self>> {
        let mut bytes = 0_u64;
        let mut highest = Highest::default();
        let mut linked = std::collections::HashSet::new();
        for entry in fs::read_dir(dir)? {
            let entry = entry?;
            let metadata = entry.metadata()?;
            highest.see(&entry.file_name().to_string_lossy());
            if metadata.nlink() == 1 || linked.insert((metadata.dev(), metadata.ino())) {
                bytes = bytes.saturating_add(metadata.len());
            }
        }
        Ok(Arc::new(Self {
            dir: dir.to_owned(),
            usage: Mutex::new(bytes),
            runs: Mutex::default(),
            outputs: Mutex::default(),
            writer: std::sync::OnceLock::new(),
            cells: highest.cell.into(),
            media: highest.media.into(),
            highest_job: highest.job,
            histories: highest.history.into(),
        }))
    }

    pub(in crate::tool) fn next_history(&self) -> io::Result<u64> {
        next(&self.histories, "history")
    }

    pub(in crate::tool) fn next_cell(&self) -> io::Result<u64> {
        next(&self.cells, "cell")
    }

    pub(in crate::tool) fn next_media(&self) -> io::Result<u64> {
        next(&self.media, "media")
    }

    pub(in crate::tool) fn highest_job(&self) -> u32 {
        self.highest_job
    }

    pub(in crate::tool) fn dir(&self) -> &Path {
        &self.dir
    }

    pub(in crate::tool) fn bind(&self, writer: crate::record::WeakWriterHandle) {
        assert!(
            self.writer.set(writer).is_ok(),
            "artifact storage already bound to a record writer"
        );
    }

    pub(in crate::tool) fn try_lease_writer(
        &self,
    ) -> io::Result<Option<crate::record::WriterLease>> {
        self.writer
            .get()
            .map(crate::record::WeakWriterHandle::try_lease_writer)
            .transpose()
    }

    pub(in crate::tool) fn reserve(&self, bytes: u64) -> bool {
        let mut usage = self.usage.lock().expect(crate::NOT_POISONED);
        if usage.saturating_add(bytes) > MAX_SESSION_BYTES {
            return false;
        }
        *usage += bytes;
        true
    }

    fn release(&self, bytes: u64) {
        *self.usage.lock().expect(crate::NOT_POISONED) -= bytes;
    }
}

enum Target {
    File(BufWriter<File>),
    Buffer(Vec<u8>),
}

struct Artifact {
    storage: Arc<Storage>,
    session_capped: bool,
    path: PathBuf,
    reference: String,
    earlier: Option<ArtifactOmission>,
    target: io::Result<Target>,
    written: usize,
    capped: bool,
    pending: Vec<u8>,
    lease: Option<crate::record::WriterLease>,
}

impl Artifact {
    fn named(storage: &Arc<Storage>, name: Name) -> io::Result<Self> {
        Self::create(storage.dir.join(name.file()), name.reference(), storage)
    }

    fn append(
        storage: &Arc<Storage>,
        name: Name,
        earlier: Option<ArtifactOmission>,
    ) -> io::Result<Self> {
        let path = storage.dir.join(name.file());
        let file = OpenOptions::new().append(true).open(&path)?;
        let written = usize::try_from(file.metadata()?.len()).unwrap_or(usize::MAX);
        Ok(Self {
            storage: Arc::clone(storage),
            lease: storage.try_lease_writer()?,
            session_capped: false,
            path,
            reference: name.reference(),
            earlier,
            target: Ok(Target::File(BufWriter::new(file))),
            written,
            capped: false,
            pending: Vec::new(),
        })
    }

    fn create(path: PathBuf, reference: String, storage: &Arc<Storage>) -> io::Result<Self> {
        let lease = storage.try_lease_writer()?;
        let file = OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&path)?;
        Ok(Self {
            storage: Arc::clone(storage),
            lease,
            session_capped: false,
            path,
            reference,
            earlier: None,
            target: Ok(Target::File(BufWriter::new(file))),
            written: 0,
            capped: false,
            pending: Vec::new(),
        })
    }

    fn buffered(path: PathBuf, reference: String, storage: &Arc<Storage>) -> io::Result<Self> {
        Ok(Self {
            lease: storage.try_lease_writer()?,
            storage: Arc::clone(storage),
            path,
            reference,
            earlier: None,
            session_capped: false,
            target: Ok(Target::Buffer(Vec::new())),
            written: 0,
            capped: false,
            pending: Vec::new(),
        })
    }

    fn buffer(&self) -> Option<&[u8]> {
        match &self.target {
            Ok(Target::Buffer(bytes)) => Some(bytes),
            _ => None,
        }
    }

    fn write(&mut self, text: &[u8], end: &[u8]) {
        let length = text.len() + end.len();
        if !self.admit(length) {
            return;
        }
        let bytes = match &mut self.target {
            Ok(Target::Buffer(bytes)) => bytes,
            _ => &mut self.pending,
        };
        bytes.extend_from_slice(text);
        bytes.extend_from_slice(end);
    }

    fn admit(&mut self, length: usize) -> bool {
        if self.target.is_err() || self.capped || self.session_capped || self.earlier.is_some() {
            return false;
        }
        if self.written + length > MAX_FILE_BYTES {
            self.capped = true;
            return false;
        }
        if self.buffer().is_none() && !self.storage.reserve(length as u64) {
            self.session_capped = true;
            return false;
        }
        self.written += length;
        true
    }

    fn flush(&mut self) {
        if let Ok(Target::File(file)) = &mut self.target
            && let Err(error) = file
                .write_all(&std::mem::take(&mut self.pending))
                .and_then(|()| file.flush())
        {
            self.target = Err(error);
        }
    }

    async fn flush_live(&mut self) {
        if self.target.is_err() || self.pending.is_empty() {
            return;
        }
        let file = std::mem::replace(
            &mut self.target,
            Err(io::Error::other(
                "artifact flush interrupted; saved prefix may be incomplete",
            )),
        );
        let pending = std::mem::take(&mut self.pending);
        let lease = self.lease.clone();
        self.target = tokio::task::spawn_blocking(move || {
            let _lease = lease;
            let Target::File(mut file) = file? else {
                unreachable!("only files buffer pending writes")
            };
            file.write_all(&pending)?;
            file.flush()?;
            Ok(Target::File(file))
        })
        .await
        .unwrap_or_else(|error| Err(io::Error::other(error)));
    }

    fn finalize(&mut self) {
        self.flush();
        if let Ok(Target::File(file)) = &self.target
            && let Err(error) = file.get_ref().sync_all().and_then(|()| {
                File::open(
                    self.path
                        .parent()
                        .expect("an artifact path has a directory"),
                )?
                .sync_all()
            })
        {
            self.target = Err(error);
        }
    }

    fn completeness(&self) -> Completeness {
        if let Some(omission) = &self.earlier {
            return Completeness::Incomplete(omission.clone());
        }
        if self.session_capped {
            return Completeness::Incomplete(ArtifactOmission::SessionLimit);
        }
        match (&self.target, self.capped) {
            (Err(error), _) => {
                Completeness::Incomplete(ArtifactOmission::WriteFailed(error.to_string()))
            }
            (Ok(_), true) => Completeness::Incomplete(ArtifactOmission::FileLimit),
            (Ok(_), false) => Completeness::Complete,
        }
    }

    fn complete(&self) -> bool {
        self.completeness() == Completeness::Complete
    }

    fn describe(&self, what: &str) -> String {
        let reason = if self.earlier.is_some() {
            Some("an earlier part was not saved".to_owned())
        } else if self.session_capped {
            Some("session artifact limit reached (2 GiB); no evidence deleted".to_owned())
        } else {
            match (&self.target, self.capped) {
                (Err(error), _) => Some(format!("save failed: {error}")),
                (Ok(_), true) => Some(format!(
                    "file limit reached ({} MiB); the saved prefix may be shorter",
                    MAX_FILE_BYTES / (1024 * 1024)
                )),
                (Ok(_), false) => None,
            }
        };
        let reference = &self.reference;
        reason.map_or_else(
            || format!("{what}: {reference}"),
            |reason| format!("{what}: {reference}, incomplete: {reason}"),
        )
    }
}

impl Artifact {
    fn remove(&self) {
        if fs::remove_file(&self.path).is_ok() {
            self.storage.release(self.written as u64);
        }
    }
}

pub(in crate::tool) fn save(
    storage: &Arc<Storage>,
    name: Name,
    bytes: &[u8],
) -> io::Result<PathBuf> {
    let mut output = Artifact::named(storage, name)?;
    if output.admit(bytes.len())
        && let Ok(Target::File(file)) = &mut output.target
        && let Err(error) = file.write_all(bytes)
    {
        output.target = Err(error);
    }
    output.finalize();
    if !output.complete() {
        let error = io::Error::other(output.describe("saving"));
        output.remove();
        return Err(error);
    }
    Ok(output.path.clone())
}

pub(in crate::tool) struct StatusWriter {
    storage: Arc<Storage>,
    name: Name,
    resumed: bool,
    artifact: Option<io::Result<Artifact>>,
}

impl StatusWriter {
    pub(in crate::tool) fn write(&mut self, value: &serde_json::Value) {
        let artifact = self.artifact.get_or_insert_with(|| {
            if self.resumed && self.storage.dir.join(self.name.file()).try_exists()? {
                Artifact::append(
                    &self.storage,
                    self.name,
                    Some(ArtifactOmission::CaptureFailed(
                        "earlier collection's status completeness was not rechecked".into(),
                    )),
                )
            } else {
                Artifact::named(&self.storage, self.name)
            }
        });
        if let Ok(artifact) = artifact {
            artifact.write(format!("{value}\n").as_bytes(), b"");
            artifact.flush();
        }
    }

    pub(in crate::tool) fn finish(mut self, omitted: u64) -> String {
        match self.artifact.take() {
            Some(Ok(mut artifact)) => {
                artifact.finalize();
                if omitted == 0 && artifact.complete() {
                    String::new()
                } else {
                    let records = artifact.describe("all records");
                    if omitted > 0 {
                        bart!(Run, "{omitted} more not shown; {records}")
                    } else {
                        bart!(Run, "{records}")
                    }
                }
            }
            Some(Err(error)) => {
                let failure = bart!(Run, "records not saved; {error}");
                if omitted > 0 {
                    format!("{}\n{failure}", bart!(Run, "{omitted} more not shown"))
                } else {
                    failure
                }
            }
            None => String::new(),
        }
    }
}

impl Drop for StatusWriter {
    fn drop(&mut self) {
        if let Some(Ok(mut artifact)) = self.artifact.take() {
            artifact.finalize();
        }
    }
}

pub(super) enum CaptureFailure {
    Read(io::Error),
    DrainDeadline,
}

#[derive(Debug, serde::Serialize, serde::Deserialize)]
pub(in crate::tool) struct SavedStream {
    pub(in crate::tool) path: PathBuf,
    pub(in crate::tool) incomplete: Option<String>,
}

const RAW_STREAMS: [&str; 3] = ["stdout", "stderr", "combined"];

pub(in crate::tool) struct Collector {
    streams: Option<[io::Result<Artifact>; 3]>,
    capture_failure: Option<CaptureFailure>,
    budget: usize,
    head: String,
    lines: usize,
    bytes: usize,
    chars: usize,
    overflowed: bool,
    preview: bool,
    previous_bytes: usize,
    resumed: bool,
    name: Name,
    output: Artifact,
    last_flush: std::time::Instant,
}

impl Collector {
    pub(in crate::tool) fn new(
        budget: usize,
        storage: &Arc<Storage>,
        name: Name,
    ) -> io::Result<Self> {
        Ok(Self::with(budget, name, Artifact::named(storage, name)?))
    }

    fn with(budget: usize, name: Name, output: Artifact) -> Self {
        Self {
            streams: None,
            capture_failure: None,
            budget,
            head: String::new(),
            lines: 0,
            bytes: 0,
            chars: 0,
            overflowed: false,
            preview: false,
            previous_bytes: 0,
            resumed: false,
            name,
            output,
            last_flush: std::time::Instant::now(),
        }
    }

    pub(in crate::tool) async fn open(
        budget: usize,
        storage: &Arc<Storage>,
        name: Name,
    ) -> io::Result<Self> {
        let storage = Arc::clone(storage);
        let lease = storage.try_lease_writer()?;
        tokio::task::spawn_blocking(move || {
            let _lease = lease;
            Self::new(budget, &storage, name)
        })
        .await
        .map_err(io::Error::other)?
    }

    pub(in crate::tool) fn open_run(
        budget: usize,
        storage: &Arc<Storage>,
        name: Name,
    ) -> io::Result<Self> {
        let output = Artifact::buffered(storage.dir.join(name.file()), name.reference(), storage)?;
        Ok(Self::with(budget, name, output))
    }

    pub(in crate::tool) async fn reopen(
        budget: usize,
        storage: &Arc<Storage>,
        name: Name,
        earlier: SavedArtifact,
    ) -> io::Result<Self> {
        let storage = Arc::clone(storage);
        let lease = storage.try_lease_writer()?;
        tokio::task::spawn_blocking(move || {
            let _lease = lease;
            let omission = match earlier.completeness {
                Completeness::Complete => None,
                Completeness::Incomplete(omission) => Some(omission),
            };
            let output = Artifact::append(&storage, name, omission)?;
            let mut collector = Self::with(budget, name, output);
            collector.chars = earlier.chars;
            collector.resumed = true;
            collector.previous_bytes = earlier.bytes;
            collector.bytes = collector.previous_bytes;
            Ok(collector)
        })
        .await
        .map_err(io::Error::other)?
    }

    pub(in crate::tool) async fn open_cell(
        budget: usize,
        storage: &Arc<Storage>,
        code: &str,
    ) -> io::Result<Self> {
        let storage = Arc::clone(storage);
        let code = code.to_owned();
        let lease = storage.try_lease_writer()?;
        tokio::task::spawn_blocking(move || {
            let _lease = lease;
            let cell = storage.next_cell()?;
            save(&storage, Name::Code(cell), code.as_bytes())?;
            let mut collector = Self::new(budget, &storage, Name::Output(cell))?;
            collector.preview = true;
            Ok(collector)
        })
        .await
        .map_err(io::Error::other)?
    }

    pub(super) async fn start_streams(&mut self) {
        let storage = Arc::clone(&self.output.storage);
        let path = self.output.path.clone();
        let create = if self.output.buffer().is_some() {
            Artifact::buffered
        } else {
            Artifact::create
        };
        let references = RAW_STREAMS.map(|stream| match self.name {
            Name::Process { cell, call } => format!("cell[{cell}].{stream}[{call}]"),
            Name::Job(id) if stream == "combined" => format!("job[{id}].output_file.path"),
            Name::Job(id) => format!("job[{id}].{stream}_file.path"),
            _ => unreachable!("only command collectors capture streams"),
        });
        self.streams = Some(
            tokio::task::spawn_blocking(move || {
                std::array::from_fn(|i| {
                    create(
                        path.with_extension(RAW_STREAMS[i]),
                        references[i].clone(),
                        &storage,
                    )
                })
            })
            .await
            .expect("stream artifact worker"),
        );
    }

    pub(super) fn stream_bytes(&mut self, source: usize, bytes: &[u8]) {
        if let Some(streams) = &mut self.streams {
            for index in [source, 2] {
                if let Ok(artifact) = &mut streams[index] {
                    artifact.write(bytes, b"");
                }
            }
        }
    }

    pub(super) fn saved_streams(&self, ended: [bool; 2]) -> [SavedStream; 3] {
        let ended = [ended[0], ended[1], ended[0] && ended[1]];
        std::array::from_fn(|i| {
            let incomplete = match &self.streams.as_ref().expect("streams started")[i] {
                Err(error) => Some(format!("cannot save stream: {error}")),
                Ok(artifact) if !artifact.complete() => Some(artifact.describe("saved prefix")),
                Ok(_) if self.capture_failure.is_some() => {
                    Some("output capture failed before completion".to_owned())
                }
                Ok(_) if !ended[i] => Some("capture has not reached EOF".to_owned()),
                Ok(_) => None,
            };
            SavedStream {
                path: self.output.path.with_extension(RAW_STREAMS[i]),
                incomplete,
            }
        })
    }

    pub(super) fn finish_streams(&mut self, ended: [bool; 2]) -> Option<[SavedStream; 3]> {
        self.streams.as_ref()?;
        for artifact in self.streams.iter_mut().flatten().flatten() {
            artifact.finalize();
        }
        Some(self.saved_streams(ended))
    }

    pub(in crate::tool) fn discard(self) {
        for artifact in self.streams.into_iter().flatten().flatten() {
            artifact.remove();
        }
        self.output.remove();
    }

    pub(super) fn pack_run(&mut self) -> Option<usize> {
        let Name::Process { cell, call } = self.name else {
            return None;
        };
        let display = self.output.buffer()?;
        let display_len = display.len();
        let streams = self.streams.as_mut().expect("process streams started");
        let [stdout, stderr, combined] = streams
            .each_ref()
            .map(|stream| stream.as_ref().ok().and_then(Artifact::buffer));
        let saved = runs::Key::new(cell, call).and_then(|key| {
            self.output
                .storage
                .save_run(key, [Some(display), stdout, stderr, combined])
        });
        if let Err(error) = saved {
            for artifact in std::iter::once(&mut self.output)
                .chain(streams.iter_mut().filter_map(|stream| stream.as_mut().ok()))
            {
                artifact.session_capped = error.kind() == io::ErrorKind::StorageFull;
                artifact.target = Err(io::Error::new(error.kind(), error.to_string()));
            }
            return None;
        }
        Some(display_len)
    }

    pub(in crate::tool) fn link(&mut self, name: Name) -> io::Result<()> {
        let storage = Arc::clone(&self.output.storage);
        let linked = storage.dir.join(name.file());
        if self.output.buffer().is_none() {
            return fs::hard_link(&self.output.path, linked);
        }
        let mut artifacts = std::iter::once(&mut self.output)
            .chain(
                self.streams
                    .as_mut()
                    .expect("process streams started")
                    .iter_mut()
                    .filter_map(|stream| stream.as_mut().ok()),
            )
            .collect::<Vec<_>>();
        let bytes = artifacts
            .iter()
            .map(|artifact| artifact.written as u64)
            .sum();
        if !storage.reserve(bytes) {
            return Err(session_limit());
        }
        let mut prepared = Vec::new();
        let result = (|| {
            for artifact in &artifacts {
                let mut file = tempfile::NamedTempFile::new_in(&storage.dir)?;
                file.write_all(artifact.buffer().expect("buffered process artifact"))?;
                file.as_file().sync_all()?;
                let file = file
                    .persist_noclobber(&artifact.path)
                    .map_err(|error| error.error)?;
                prepared.push(BufWriter::new(file));
            }
            fs::hard_link(&artifacts[0].path, &linked)?;
            File::open(&storage.dir)
                .and_then(|dir| dir.sync_all())
                .inspect_err(|_| {
                    let _ = fs::remove_file(&linked);
                })
        })();
        if result.is_ok() {
            for (artifact, file) in artifacts.iter_mut().zip(prepared) {
                artifact.target = Ok(Target::File(file));
            }
        } else {
            for artifact in &artifacts[..prepared.len()] {
                let _ = fs::remove_file(&artifact.path);
            }
            storage.release(bytes);
        }
        result
    }

    pub(in crate::tool) fn saved(&self) -> SavedArtifact {
        let completeness = match (&self.capture_failure, self.output.completeness()) {
            (Some(CaptureFailure::Read(error)), Completeness::Complete) => {
                Completeness::Incomplete(ArtifactOmission::CaptureFailed(error.to_string()))
            }
            (Some(CaptureFailure::DrainDeadline), Completeness::Complete) => {
                Completeness::Incomplete(ArtifactOmission::DrainDeadline)
            }
            (_, completeness) => completeness,
        };
        let saved = SavedArtifact {
            path: self.output.path.clone(),
            completeness,
            chars: self.chars,
            bytes: self.bytes,
        };
        if let Some(cell) = self.cell() {
            self.output.storage.remember(cell, &saved, None);
        }
        saved
    }

    pub(in crate::tool) fn status_writer(&self) -> StatusWriter {
        StatusWriter {
            storage: Arc::clone(&self.output.storage),
            name: Name::Status(self.cell().expect("process status belongs to a cell")),
            resumed: self.resumed,
            artifact: None,
        }
    }

    pub(in crate::tool) fn budget(&self) -> usize {
        self.budget
    }

    pub(in crate::tool) fn reserve_page(&mut self) -> usize {
        self.preview = false;
        self.budget.saturating_sub(self.bytes - self.previous_bytes)
    }

    pub(in crate::tool) fn cell(&self) -> Option<u64> {
        match self.name {
            Name::Output(cell) => Some(cell),
            _ => None,
        }
    }

    pub(super) fn storage(&self) -> &Arc<Storage> {
        &self.output.storage
    }

    pub(in crate::tool) fn path(&self) -> &Path {
        &self.output.path
    }

    pub(in crate::tool) fn line(&mut self, text: &str) {
        for line in text.split('\n') {
            self.part(line, true);
        }
    }

    pub(in crate::tool) fn part(&mut self, line: &str, terminated: bool) {
        let newline = usize::from(terminated);
        self.lines = self.lines.saturating_add(newline);
        self.bytes = self
            .bytes
            .saturating_add(line.len())
            .saturating_add(newline);
        self.chars = self
            .chars
            .saturating_add(line.chars().count())
            .saturating_add(newline);
        self.output
            .write(line.as_bytes(), if terminated { b"\n" } else { b"" });
        if !self.overflowed {
            let room = self.budget.saturating_sub(self.head.len());
            let end = line.floor_char_boundary(room.min(line.len()));
            self.head.push_str(&line[..end]);
            if end == line.len() && (!terminated || self.head.len() < self.budget) {
                if terminated {
                    self.head.push('\n');
                }
            } else {
                self.overflowed = true;
                truncate_prefix(&mut self.head, self.budget);
            }
        }
    }

    pub(super) fn capture_failed(&mut self, failure: CaptureFailure) {
        self.capture_failure = Some(failure);
    }

    pub(in crate::tool) async fn flush_until(&mut self, deadline: tokio::time::Instant) -> bool {
        tokio::time::timeout_at(deadline, self.flush())
            .await
            .is_ok()
    }

    pub(in crate::tool) async fn persist_until(&mut self, deadline: tokio::time::Instant) -> bool {
        tokio::time::timeout_at(deadline, async {
            for artifact in self.streams.iter_mut().flatten().flatten() {
                artifact.flush_live().await;
            }
            self.output.flush_live().await;
            self.last_flush = std::time::Instant::now();
            self.flush().await;
        })
        .await
        .is_ok()
    }

    pub(in crate::tool) async fn flush(&mut self) {
        for artifact in self.streams.iter_mut().flatten().flatten() {
            if artifact.pending.len() >= 64 * 1024
                || self.last_flush.elapsed() >= std::time::Duration::from_millis(100)
            {
                artifact.flush_live().await;
            }
        }
        if self.output.pending.len() >= 64 * 1024
            || self.last_flush.elapsed() >= std::time::Duration::from_millis(100)
        {
            self.output.flush_live().await;
            self.last_flush = std::time::Instant::now();
        }
    }

    /// Keep output bytes and host-authored delivery metadata separate. The saved
    /// artifact contains captured output only, never an inserted omission notice.
    pub(in crate::tool) fn finish(mut self) -> (String, String, SavedArtifact) {
        self.output.finalize();
        let saved = self.saved();
        let mut notes = String::new();
        if self.overflowed {
            if self.preview && saved.is_complete() {
                if self.bytes > self.budget.saturating_mul(2) {
                    truncate_prefix(&mut self.head, LARGE_CELL_PREVIEW);
                } else {
                    let line_start = self.head.rfind('\n').map_or(0, |i| i + 1);
                    let end = self
                        .head
                        .floor_char_boundary(line_start + PARTIAL_LINE_PREVIEW);
                    self.head.truncate(end);
                }
            }
            let shown = self.previous_bytes + self.head.len();
            let cell = self.cell();
            let (shown, recovery) = cell.map_or((shown, Recovery::Unsaved(cell)), |cell| {
                self.output.storage.remember(cell, &saved, Some(shown))
            });
            let _ = writeln!(notes, "{}", truncation(shown, self.bytes, recovery));
        }
        if !self.output.complete() {
            let _ = writeln!(
                notes,
                "{}",
                bart!(Output, "{}", self.output.describe("saved"))
            );
        }
        match &self.capture_failure {
            Some(CaptureFailure::Read(error)) => {
                let _ = writeln!(
                    notes,
                    "{}",
                    bart!(
                        Output,
                        "{error}; {} incomplete; total output size unknown",
                        self.output.reference
                    )
                );
            }
            Some(CaptureFailure::DrainDeadline) => {
                let _ = writeln!(
                    notes,
                    "{}",
                    bart!(
                        Output,
                        "drain deadline before EOF; {} incomplete; total output size unknown",
                        self.output.reference
                    )
                );
            }
            None => {}
        }
        (self.head, notes, saved)
    }
}

pub(in crate::tool) const HOST_METADATA_BYTES: usize = 24 * 1024;
pub(in crate::tool) const HOST_METADATA_BOUNDARY: &str = "\n";

pub(in crate::tool) fn render(prefix: &str, notes: &str) -> String {
    if notes.is_empty() {
        return prefix.to_owned();
    }
    let omitted = bart!(const Output, "further notes omitted");
    let mut result = prefix.to_owned();
    if !prefix.is_empty() && !prefix.ends_with('\n') {
        result.push_str(HOST_METADATA_BOUNDARY);
    }
    let start = result.len();
    for line in notes.lines() {
        if result.len() - start + line.len() + 1 > HOST_METADATA_BYTES - omitted.len() - 1 {
            result.push_str(omitted);
            return result;
        }
        result.push_str(line);
        result.push('\n');
    }
    result.truncate(result.trim_end_matches('\n').len());
    result
}

pub fn thousands(value: usize) -> String {
    let digits = value.to_string();
    let mut grouped = String::with_capacity(digits.len() + digits.len() / 3);
    for (index, digit) in digits.chars().enumerate() {
        if index > 0 && (digits.len() - index).is_multiple_of(3) {
            grouped.push(',');
        }
        grouped.push(digit);
    }
    grouped
}

pub(super) fn truncate_prefix(text: &mut String, budget: usize) {
    let allowed = budget.min(text.len());
    let mut end = text.floor_char_boundary(allowed);
    if let Some(newline) = text[..end].rfind('\n')
        && newline + 1 >= allowed.div_ceil(2)
    {
        end = newline + 1;
    }
    text.truncate(end);
}

pub(super) enum Recovery {
    Saved { cell: u64, complete: bool },
    Unsaved(Option<u64>),
}

pub(super) fn truncation(shown: usize, total: usize, recovery: Recovery) -> String {
    let (cell, rest) = match recovery {
        Recovery::Saved { cell, complete } => {
            let mut rest = if complete {
                String::new()
            } else {
                "; saved copy incomplete".into()
            };
            if shown < total {
                let _ = write!(rest, "; rest: cell[{cell}].remaining()");
            }
            (Some(cell), rest)
        }
        Recovery::Unsaved(cell) => (cell, "; rest not saved".into()),
    };
    let label = cell.map_or_else(String::new, |cell| format!("cell[{cell}] "));
    bart!(Output, "{label}{shown} of {total} bytes shown{rest}")
}

struct SavedOutput {
    artifact: SavedArtifact,
    shown: Option<usize>,
}

#[derive(serde::Serialize)]
pub(in crate::tool) struct Page {
    text: String,
    notice: String,
}

impl Page {
    fn read(saved: &SavedArtifact, shown: usize, cell: u64, room: usize) -> io::Result<Self> {
        let mut file = File::open(&saved.path)?;
        let total = file.metadata()?.len() as usize;
        let recovery = || Recovery::Saved {
            cell,
            complete: saved.is_complete(),
        };
        let reserve = truncation(total, total.saturating_add(1), recovery()).len() + 2;
        file.seek(SeekFrom::Start(shown.min(total) as u64))?;
        let limit = room.saturating_sub(reserve);
        let mut bytes = Vec::new();
        file.take(limit.min(total.saturating_sub(shown)) as u64)
            .read_to_end(&mut bytes)?;
        let valid = match std::str::from_utf8(&bytes) {
            Ok(_) => bytes.len(),
            Err(error) if error.error_len().is_none() => error.valid_up_to(),
            Err(error) => return Err(io::Error::other(error)),
        };
        bytes.truncate(valid);
        let mut text = String::from_utf8(bytes).map_err(io::Error::other)?;
        if text.len() < total.saturating_sub(shown) {
            truncate_prefix(&mut text, limit);
        }
        Ok(Self {
            notice: truncation(shown + text.len(), total, recovery()),
            text,
        })
    }
}

impl Storage {
    pub(in crate::tool) fn remember(
        &self,
        cell: u64,
        saved: &SavedArtifact,
        shown: Option<usize>,
    ) -> (usize, Recovery) {
        let mut outputs = self.outputs.lock().expect(crate::NOT_POISONED);
        if !outputs.contains_key(&cell) && outputs.len() == MAX_CONTINUATIONS {
            outputs.pop_first();
        }
        let output = outputs.entry(cell).or_insert_with(|| SavedOutput {
            artifact: saved.clone(),
            shown,
        });
        if shown.is_none() {
            output.artifact = saved.clone();
        }
        if output.shown.is_none() {
            output.shown = shown;
        }
        (
            output.shown.unwrap_or_default(),
            Recovery::Saved {
                cell,
                complete: output.artifact.is_complete(),
            },
        )
    }

    pub(in crate::tool) async fn remaining(&self, cell: u64, room: usize) -> Result<Page, String> {
        let unknown =
            || format!("cell[{cell}] has no continuation cursor; use read(cell[{cell}].output)");
        loop {
            let (saved, shown) = {
                let outputs = self.outputs.lock().expect(crate::NOT_POISONED);
                let output = outputs.get(&cell).ok_or_else(unknown)?;
                (output.artifact.clone(), output.shown.ok_or_else(unknown)?)
            };
            let snapshot = saved.clone();
            let page =
                tokio::task::spawn_blocking(move || Page::read(&snapshot, shown, cell, room))
                    .await
                    .map_err(|error| error.to_string())?
                    .map_err(|error| {
                        format!(
                            "cannot continue cell[{cell}]: {error}; use read(cell[{cell}].output)"
                        )
                    })?;
            let mut outputs = self.outputs.lock().expect(crate::NOT_POISONED);
            let output = outputs.get_mut(&cell).ok_or_else(unknown)?;
            if output.shown != Some(shown) || output.artifact != saved {
                continue;
            }
            output.shown = Some(shown + page.text.len());
            return Ok(page);
        }
    }
}

#[cfg(test)]
mod tests;
