use std::{
    fmt::Write as _,
    fs::{self, File, OpenOptions},
    io::{self, Read, Seek, SeekFrom, Write},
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
pub(super) const JOB_SUCCESS_TAIL_LINES: usize = 8;
pub(super) const JOB_SUCCESS_TAIL_BYTES: usize = 1024;
pub(super) const JOB_FAILURE_TAIL_LINES: usize = 35;
pub(super) const JOB_FAILURE_TAIL_BYTES: usize = 3 * 1024;

pub(super) fn trim_excerpt_to_bytes(text: &str, limit: usize) -> &str {
    if text.len() <= limit {
        return text;
    }
    let start = text.len() - limit;
    if let Some(end) = text.as_bytes()[start - 1..]
        .iter()
        .position(|&b| b == b'\n')
    {
        &text[start + end..]
    } else {
        &text[text.ceil_char_boundary(start)..]
    }
}

#[derive(Default)]
struct Tail {
    text: String,
    newlines: usize,
    truncated: bool,
}

impl Tail {
    fn part(&mut self, chunk: &str, terminated: bool) {
        if !chunk.is_empty() {
            let newlines = std::mem::take(&mut self.newlines);
            if chunk.len() >= JOB_FAILURE_TAIL_BYTES {
                self.truncated |=
                    !self.text.is_empty() || newlines > 0 || chunk.len() > JOB_FAILURE_TAIL_BYTES;
                self.text.clear();
            } else {
                if newlines >= JOB_FAILURE_TAIL_LINES {
                    self.truncated = true;
                    self.text.clear();
                }
                self.text.extend(std::iter::repeat_n(
                    '\n',
                    newlines.min(JOB_FAILURE_TAIL_LINES - 1),
                ));
            }
            let chunk_tail = trim_excerpt_to_bytes(chunk, JOB_FAILURE_TAIL_BYTES);
            self.text.push_str(chunk_tail);
            if self.text.len() > 2 * JOB_FAILURE_TAIL_BYTES {
                let keep = trim_excerpt_to_bytes(&self.text, JOB_FAILURE_TAIL_BYTES).len();
                self.text.drain(..self.text.len() - keep);
                self.truncated = true;
            }
        }
        if terminated {
            self.newlines = (self.newlines + 1).min(JOB_FAILURE_TAIL_LINES);
        }
    }

    fn render(&self, max_lines: usize, max_bytes: usize) -> (String, bool) {
        let suffix = trim_excerpt_to_bytes(&self.text, max_bytes);
        let start = suffix
            .rmatch_indices('\n')
            .nth(max_lines - 1)
            .map_or(0, |(i, _)| i + 1);
        let excerpt = &suffix[start..];
        (
            excerpt.to_owned(),
            self.truncated || excerpt.len() < self.text.len(),
        )
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum SaveProblem {
    FileLimit,
    SessionLimit,
    Io(io::ErrorKind),
    Other,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum SavedLog {
    Complete,
    Partial(SaveProblem),
    Missing(SaveProblem),
}

pub(super) struct JobReport {
    pub(super) excerpt: String,
    pub(super) truncated: bool,
    pub(super) priority: bool,
    pub(super) capture_failure: Option<CaptureFailure>,
    pub(super) saved_log: SavedLog,
    pub(super) stream_failures: [Option<SaveProblem>; 3],
    pub(super) saved: SavedArtifact,
}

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
    Command(CommandName),
    JobResult(u32),
    Media {
        number: u64,
        format: file_format::FileFormat,
    },
    Paste(u64),
    History(u64),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum CommandName {
    Process { cell: u64, call: u32 },
    Job(u32),
}

impl CommandName {
    pub(super) fn attributes(self, outcome: crate::history::JobOutcome) -> String {
        use crate::history::JobOutcome;
        let status = match outcome {
            JobOutcome::Exit(code) => format!(r#"exit="{code}""#),
            JobOutcome::Signal(signal) => format!(r#"signal="{signal}""#),
            JobOutcome::Killed => r#"outcome="killed""#.into(),
            JobOutcome::Unknown => r#"outcome="unknown""#.into(),
        };
        match self {
            Self::Process { .. } => format!(r#"ref="{}" {status}"#, self.reference()),
            Self::Job(id) => format!(r#"id="{id}" {status}"#),
        }
    }

    pub(super) fn reference(self) -> String {
        match self {
            Self::Process { cell, call } => format!("bart.cells[{cell}].run[{call}]"),
            Self::Job(id) => format!("bart.jobs[{id}]"),
        }
    }
}

impl super::Artifacts {
    pub fn read_paste(dir: &Path, id: u64, limit: u64) -> io::Result<String> {
        let file = crate::persist::open(&dir.join(Name::Paste(id).file()))?;
        String::from_utf8(crate::persist::read_to(&file, limit)?).map_err(io::Error::other)
    }

    #[must_use]
    pub fn paste_id(file_name: &std::ffi::OsStr) -> Option<u64> {
        file_name
            .to_str()?
            .strip_prefix("paste-")?
            .strip_suffix(".txt")?
            .parse()
            .ok()
    }
}

impl Name {
    fn file(self) -> String {
        match self {
            Self::Code(cell) => format!("code-{cell}.py"),
            Self::Output(cell) => format!("output-{cell}.log"),
            Self::Status(cell) => format!("status-{cell}.jsonl"),
            Self::Command(CommandName::Process { cell, call }) => format!("run-{cell}-{call}.log"),
            Self::Command(CommandName::Job(id)) => format!("job-{id}.log"),
            Self::JobResult(id) => format!("job-{id}.json"),
            Self::Media { number, format } => format!("media-{number}.{}", format.extension()),
            Self::Paste(id) => format!("paste-{id}.txt"),
            Self::History(id) => format!("history-{id}.json"),
        }
    }

    pub(crate) fn reference(self) -> String {
        match self {
            Self::Code(cell) => format!("bart.cells[{cell}].code"),
            Self::Output(cell) => format!("bart.cells[{cell}].output"),
            Self::Status(cell) => format!("bart.cells[{cell}].status"),
            Self::Command(name) => name.reference(),
            Self::JobResult(id) => format!("bart.jobs[{id}]"),
            Self::Media { number, .. } => format!("bart.media[{number}]"),
            Self::Paste(id) => format!("bart.pastes[{id}]"),
            Self::History(id) => format!("bart.history[{id}]"),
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
    writer: Option<crate::record::WeakWriterHandle>,
    cells: std::sync::atomic::AtomicU64,
    media: std::sync::atomic::AtomicU64,
    highest_job: u32,
    histories: std::sync::atomic::AtomicU64,
}

impl Storage {
    pub(in crate::tool) fn open(
        dir: &Path,
        writer: Option<crate::record::WeakWriterHandle>,
    ) -> io::Result<Arc<Self>> {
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
            writer,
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

    pub(in crate::tool) fn try_lease_writer(
        &self,
    ) -> io::Result<Option<crate::record::WriterLease>> {
        self.writer
            .as_ref()
            .map(crate::record::WeakWriterHandle::try_lease_writer)
            .transpose()
    }

    pub(in crate::tool) fn reserve(&self, bytes: u64) -> bool {
        let mut usage = self
            .usage
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if usage.saturating_add(bytes) > MAX_SESSION_BYTES {
            return false;
        }
        *usage += bytes;
        true
    }

    fn release(&self, bytes: u64) {
        *self
            .usage
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) -= bytes;
    }
}

enum Target {
    File { file: File, pending: Vec<u8> },
    Buffer(Vec<u8>),
}

impl Target {
    fn file(file: File) -> Self {
        Self::File {
            file,
            pending: Vec::new(),
        }
    }

    fn flush(&mut self) -> io::Result<()> {
        if let Self::File { file, pending } = self {
            file.write_all(pending)?;
            pending.clear();
        }
        Ok(())
    }
}

struct Artifact {
    storage: Arc<Storage>,
    lease: Option<crate::record::WriterLease>,
    path: PathBuf,
    reference: String,
    target: io::Result<Target>,
    written: usize,
    omission: Option<ArtifactOmission>,
}

impl Artifact {
    fn named(storage: &Arc<Storage>, name: Name) -> io::Result<Self> {
        Self::create(storage.dir.join(name.file()), name.reference(), storage)
    }

    fn append(
        storage: &Arc<Storage>,
        name: Name,
        omission: Option<ArtifactOmission>,
    ) -> io::Result<Self> {
        let path = storage.dir.join(name.file());
        let lease = storage.try_lease_writer()?;
        let file = OpenOptions::new().append(true).open(&path)?;
        let written = usize::try_from(file.metadata()?.len()).unwrap_or(usize::MAX);
        Ok(Self {
            written,
            omission,
            ..Self::new(storage, path, name.reference(), lease, Target::file(file))
        })
    }

    fn create(path: PathBuf, reference: String, storage: &Arc<Storage>) -> io::Result<Self> {
        let lease = storage.try_lease_writer()?;
        let file = File::create_new(&path)?;
        Ok(Self::new(
            storage,
            path,
            reference,
            lease,
            Target::file(file),
        ))
    }

    fn buffered(path: PathBuf, reference: String, storage: &Arc<Storage>) -> io::Result<Self> {
        Ok(Self::new(
            storage,
            path,
            reference,
            storage.try_lease_writer()?,
            Target::Buffer(Vec::new()),
        ))
    }

    fn new(
        storage: &Arc<Storage>,
        path: PathBuf,
        reference: String,
        lease: Option<crate::record::WriterLease>,
        target: Target,
    ) -> Self {
        Self {
            storage: Arc::clone(storage),
            lease,
            path,
            reference,
            target: Ok(target),
            written: 0,
            omission: None,
        }
    }

    fn buffer(&self) -> Option<&[u8]> {
        match &self.target {
            Ok(Target::Buffer(bytes)) => Some(bytes),
            _ => None,
        }
    }

    fn write(&mut self, text: &[u8], end: &[u8]) {
        if let Some(Target::File { pending: bytes, .. } | Target::Buffer(bytes)) =
            self.admit(text.len() + end.len())
        {
            bytes.extend_from_slice(text);
            bytes.extend_from_slice(end);
        }
    }

    fn admit(&mut self, length: usize) -> Option<&mut Target> {
        let target = self.target.as_mut().ok()?;
        if self.omission.is_some() {
            return None;
        }
        if length > MAX_FILE_BYTES.saturating_sub(self.written) {
            self.omission = Some(ArtifactOmission::FileLimit);
            return None;
        }
        if matches!(target, Target::File { .. }) && !self.storage.reserve(length as u64) {
            self.omission = Some(ArtifactOmission::SessionLimit);
            return None;
        }
        self.written += length;
        Some(target)
    }

    fn pending(&self) -> usize {
        match &self.target {
            Ok(Target::File { pending, .. }) => pending.len(),
            _ => 0,
        }
    }

    fn flush(&mut self) {
        if let Ok(target) = &mut self.target
            && let Err(error) = target.flush()
        {
            self.target = Err(error);
        }
    }

    async fn flush_live(&mut self) {
        if self.pending() == 0 {
            return;
        }
        let target = std::mem::replace(
            &mut self.target,
            Err(io::Error::other(
                "artifact flush interrupted; saved prefix may be incomplete",
            )),
        );
        let lease = self.lease.clone();
        self.target = tokio::task::spawn_blocking(move || {
            let _lease = lease;
            let mut target = target?;
            target.flush()?;
            Ok(target)
        })
        .await
        .unwrap_or_else(|error| Err(io::Error::other(error)));
    }

    fn finalize(&mut self) {
        self.flush();
        if let Ok(Target::File { file, .. }) = &self.target
            && let Err(error) = file
                .sync_all()
                .and_then(|()| File::open(&self.storage.dir)?.sync_all())
        {
            self.target = Err(error);
        }
    }

    fn completeness(&self) -> Completeness {
        match (&self.target, &self.omission) {
            (Err(error), None | Some(ArtifactOmission::FileLimit)) => {
                Completeness::Incomplete(ArtifactOmission::WriteFailed(error.to_string()))
            }
            (_, Some(reason)) => Completeness::Incomplete(reason.clone()),
            (Ok(_), None) => Completeness::Complete,
        }
    }

    fn save_problem(&self) -> Option<SaveProblem> {
        match self.completeness() {
            Completeness::Complete => None,
            Completeness::Incomplete(ArtifactOmission::SessionLimit) => {
                Some(SaveProblem::SessionLimit)
            }
            Completeness::Incomplete(ArtifactOmission::FileLimit) => Some(SaveProblem::FileLimit),
            Completeness::Incomplete(_) => Some(match &self.target {
                Err(error) => SaveProblem::Io(error.kind()),
                Ok(_) => SaveProblem::Other,
            }),
        }
    }

    fn complete(&self) -> bool {
        self.target.is_ok() && self.omission.is_none()
    }

    fn describe(&self, what: &str) -> String {
        let reference = &self.reference;
        let Completeness::Incomplete(omission) = self.completeness() else {
            return format!("{what}: {reference}");
        };
        let reason = match omission {
            ArtifactOmission::FileLimit => format!(
                "file limit reached ({} MiB); the saved prefix may be shorter",
                MAX_FILE_BYTES / (1024 * 1024)
            ),
            ArtifactOmission::SessionLimit => session_limit().to_string(),
            ArtifactOmission::WriteFailed(error) => format!("save failed: {error}"),
            _ => "an earlier part was not saved".to_owned(),
        };
        format!("{what}: {reference}, incomplete: {reason}")
    }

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
    save_classified(storage, name, bytes).map_err(|(_, error)| error)
}

pub(super) fn save_classified(
    storage: &Arc<Storage>,
    name: Name,
    bytes: &[u8],
) -> Result<PathBuf, (SaveProblem, io::Error)> {
    let mut output =
        Artifact::named(storage, name).map_err(|error| (SaveProblem::Io(error.kind()), error))?;
    if let Some(Target::File { file, .. }) = output.admit(bytes.len())
        && let Err(error) = file.write_all(bytes)
    {
        output.target = Err(error);
    }
    output.finalize();
    if let Some(problem) = output.save_problem() {
        let error = io::Error::other(output.describe("saving"));
        output.remove();
        return Err((problem, error));
    }
    Ok(output.path)
}

pub(in crate::tool) struct StatusWriter {
    storage: Arc<Storage>,
    name: Name,
    resumed: bool,
    artifact: Option<io::Result<Artifact>>,
}

impl StatusWriter {
    pub(super) fn write(&mut self, call: u32, result: &super::process::ProgramResult) {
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
            use serde_json::json;
            let mut value = json!({"process": call, "returncode": result.code});
            if !matches!(result.outcome, crate::history::JobOutcome::Exit(_)) {
                value["outcome"] = json!(result.outcome);
            }
            if result.timed_out {
                value["timed_out"] = json!(true);
            }
            if let Some(reason) = &result.cleanup_error {
                value["cleanup_error"] = json!(reason);
            }
            if let Some(reason) = &result.stdout_file.incomplete {
                value["stdout_file_incomplete"] = json!(reason);
            }
            if let Some(reason) = &result.stderr_file.incomplete {
                value["stderr_file_incomplete"] = json!(reason);
            }
            if let Some(id) = result.adopted {
                value["retained_job"] = json!(id);
            }
            artifact.write(format!("{value}\n").as_bytes(), b"");
            artifact.flush();
        }
    }

    pub(in crate::tool) fn finish(mut self, omitted: u64) -> String {
        let Some(artifact) = self.artifact.take() else {
            return String::new();
        };
        let mut tag = String::from("<run");
        if omitted > 0 {
            let _ = write!(tag, r#" omitted="{omitted}""#);
        }
        let problem = match artifact {
            Ok(mut artifact) => {
                artifact.finalize();
                if artifact.complete() {
                    return if omitted > 0 {
                        format!(r#"{tag} records="{}"/>"#, artifact.reference)
                    } else {
                        String::new()
                    };
                }
                artifact.describe("records")
            }
            Err(error) => format!("records not saved: {error}"),
        };
        format!("{tag}>{}</run>", crate::xml::text(problem))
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

pub(in crate::tool) struct CellFiles {
    cell: u64,
    collector: Collector,
    status: StatusWriter,
}

impl CellFiles {
    fn new(cell: u64, collector: Collector) -> Self {
        let status = StatusWriter {
            storage: Arc::clone(&collector.output.storage),
            name: Name::Status(cell),
            resumed: collector.resumed,
            artifact: None,
        };
        Self {
            cell,
            collector,
            status,
        }
    }

    pub(in crate::tool) fn into_parts(self) -> (u64, Collector, StatusWriter) {
        (self.cell, self.collector, self.status)
    }

    pub(in crate::tool) async fn open(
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
            let mut collector = Collector::new(budget, &storage, Name::Output(cell))?;
            collector.preview = true;
            Ok(Self::new(cell, collector))
        })
        .await
        .map_err(io::Error::other)?
    }

    pub(in crate::tool) async fn reopen(
        budget: usize,
        storage: &Arc<Storage>,
        cell: u64,
        earlier: SavedArtifact,
    ) -> io::Result<Self> {
        let storage = Arc::clone(storage);
        let lease = storage.try_lease_writer()?;
        tokio::task::spawn_blocking(move || {
            let _lease = lease;
            let name = Name::Output(cell);
            let omission = match earlier.completeness {
                Completeness::Complete => None,
                Completeness::Incomplete(omission) => Some(omission),
            };
            let output = Artifact::append(&storage, name, omission)?;
            let mut collector = Collector::with(budget, name, output, []);
            collector.chars = earlier.chars;
            collector.resumed = true;
            collector.previous_bytes = earlier.bytes;
            collector.bytes = collector.previous_bytes;
            Ok(Self::new(cell, collector))
        })
        .await
        .map_err(io::Error::other)?
    }
}

pub(super) type CommandOutput = Collector<3>;

struct Preview {
    start: usize,
    end: usize,
    close: &'static str,
}

impl Preview {
    fn clip(&self, head: &mut String, budget: usize) -> &'static str {
        let limit = head.len().min(budget.saturating_sub(self.close.len() + 1));
        if limit <= self.start {
            head.truncate(self.start);
            return "";
        }
        let limit = head.floor_char_boundary(limit);
        let fragment = &head[self.start..limit];
        let Some((opening, _)) = fragment.split_once('\n') else {
            head.truncate(self.start);
            return "";
        };
        if opening.ends_with("/>") {
            return "";
        }
        if head.len() > limit {
            let cut = fragment.rfind('\n').map_or(limit, |i| self.start + i + 1);
            head.truncate(if cut >= limit / 2 { cut } else { limit });
        }
        self.close
    }
}

pub(in crate::tool) struct Collector<const STREAMS: usize = 0> {
    streams: [io::Result<Artifact>; STREAMS],
    capture_failure: Option<CaptureFailure>,
    budget: usize,
    head: String,
    tail: Tail,
    bytes: usize,
    chars: usize,
    overflowed: bool,
    preview: bool,
    fragments: Vec<Preview>,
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
        Ok(Self::with(
            budget,
            name,
            Artifact::named(storage, name)?,
            [],
        ))
    }
}

impl CommandOutput {
    pub(super) fn finish_run(mut self) -> SavedArtifact {
        self.output.finalize();
        self.saved()
    }

    pub(super) fn finish_job(mut self, clean_success: bool) -> JobReport {
        self.output.finalize();
        let saved = self.saved();
        let stream_failures = self.streams.each_ref().map(|stream| match stream {
            Ok(artifact) => artifact.save_problem(),
            Err(error) => Some(SaveProblem::Io(error.kind())),
        });
        let priority =
            !clean_success || !saved.is_complete() || stream_failures.iter().any(Option::is_some);
        let (max_lines, max_bytes) = if priority {
            (JOB_FAILURE_TAIL_LINES, JOB_FAILURE_TAIL_BYTES)
        } else {
            (JOB_SUCCESS_TAIL_LINES, JOB_SUCCESS_TAIL_BYTES)
        };
        let (excerpt, truncated) = self.tail.render(max_lines, max_bytes);
        let saved_log = match self.output.save_problem() {
            None => SavedLog::Complete,
            Some(problem)
                if File::open(&saved.path)
                    .and_then(|file| file.metadata())
                    .is_ok_and(|info| info.len() > 0) =>
            {
                SavedLog::Partial(problem)
            }
            Some(problem) => SavedLog::Missing(problem),
        };
        JobReport {
            excerpt,
            truncated,
            priority,
            capture_failure: self.capture_failure,
            saved_log,
            stream_failures,
            saved,
        }
    }

    pub(super) async fn open_job(
        budget: usize,
        storage: &Arc<Storage>,
        id: u32,
    ) -> io::Result<Self> {
        let storage = Arc::clone(storage);
        let lease = storage.try_lease_writer()?;
        tokio::task::spawn_blocking(move || {
            let _lease = lease;
            Self::create(budget, &storage, CommandName::Job(id))
        })
        .await
        .map_err(io::Error::other)?
    }

    pub(super) fn open_run(
        budget: usize,
        storage: &Arc<Storage>,
        name: CommandName,
    ) -> io::Result<Self> {
        Self::command(budget, storage, name, Artifact::buffered)
    }

    pub(super) fn create(
        budget: usize,
        storage: &Arc<Storage>,
        name: CommandName,
    ) -> io::Result<Self> {
        Self::command(budget, storage, name, Artifact::create)
    }

    fn command(
        budget: usize,
        storage: &Arc<Storage>,
        name: CommandName,
        create: impl Fn(PathBuf, String, &Arc<Storage>) -> io::Result<Artifact>,
    ) -> io::Result<Self> {
        let path = storage.dir.join(Name::Command(name).file());
        let output = create(path, name.reference(), storage)?;
        let streams = RAW_STREAMS.map(|stream| {
            let reference = match name {
                CommandName::Process { cell, call } => {
                    format!("bart.cells[{cell}].{stream}[{call}]")
                }
                CommandName::Job(id) if stream == "combined" => {
                    format!("bart.jobs[{id}].output_file.path")
                }
                CommandName::Job(id) => format!("bart.jobs[{id}].{stream}_file.path"),
            };
            create(output.path.with_extension(stream), reference, storage)
        });
        Ok(Self::with(budget, Name::Command(name), output, streams))
    }

    pub(super) fn stream_bytes(&mut self, source: usize, bytes: &[u8]) {
        for index in [source, 2] {
            if let Ok(artifact) = &mut self.streams[index] {
                artifact.write(bytes, b"");
            }
        }
    }

    pub(super) fn saved_streams(&self, ended: [bool; 2]) -> [SavedStream; 3] {
        let ended = [ended[0], ended[1], ended[0] && ended[1]];
        std::array::from_fn(|i| {
            let incomplete = match &self.streams[i] {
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

    pub(super) fn finish_streams(&mut self, ended: [bool; 2]) -> [SavedStream; 3] {
        for artifact in self.streams.iter_mut().flatten() {
            artifact.finalize();
        }
        self.saved_streams(ended)
    }

    pub(super) fn pack_run(&mut self) -> Option<usize> {
        let Name::Command(CommandName::Process { cell, call }) = self.name else {
            return None;
        };
        let display = self.output.buffer()?;
        let display_len = display.len();
        let streams = &mut self.streams;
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
                if error.kind() == io::ErrorKind::StorageFull {
                    artifact.omission = Some(ArtifactOmission::SessionLimit);
                }
                artifact.target = Err(io::Error::new(error.kind(), error.to_string()));
            }
            return None;
        }
        Some(display_len)
    }

    pub(in crate::tool) fn link(&mut self, id: u32) -> io::Result<()> {
        let storage = Arc::clone(&self.output.storage);
        let linked = storage.dir.join(Name::Command(CommandName::Job(id)).file());
        if self.output.buffer().is_none() {
            return fs::hard_link(&self.output.path, linked);
        }
        let mut artifacts = std::iter::once(&mut self.output)
            .chain(
                self.streams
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
        let result =
            (|| {
                for artifact in &artifacts {
                    let mut file = tempfile::NamedTempFile::new_in(&storage.dir)?;
                    file.write_all(artifact.buffer().ok_or_else(|| {
                        io::Error::other("cannot link incomplete command output")
                    })?)?;
                    file.as_file().sync_all()?;
                    let file = file
                        .persist_noclobber(&artifact.path)
                        .map_err(|error| error.error)?;
                    prepared.push(file);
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
                artifact.target = Ok(Target::file(file));
            }
        } else {
            for artifact in &artifacts[..prepared.len()] {
                let _ = fs::remove_file(&artifact.path);
            }
            storage.release(bytes);
        }
        result
    }
}

impl<const STREAMS: usize> Collector<STREAMS> {
    fn with(
        budget: usize,
        name: Name,
        output: Artifact,
        streams: [io::Result<Artifact>; STREAMS],
    ) -> Self {
        Self {
            streams,
            capture_failure: None,
            budget,
            head: String::new(),
            tail: Tail::default(),
            bytes: 0,
            chars: 0,
            overflowed: false,
            preview: false,
            fragments: Vec::new(),
            previous_bytes: 0,
            resumed: false,
            name,
            output,
            last_flush: std::time::Instant::now(),
        }
    }

    pub(in crate::tool) fn discard(self) {
        for artifact in self.streams.into_iter().flatten() {
            artifact.remove();
        }
        self.output.remove();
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

    pub(in crate::tool) fn budget(&self) -> usize {
        self.budget
    }

    pub(in crate::tool) fn position(&self) -> usize {
        self.bytes - self.previous_bytes
    }

    pub(in crate::tool) fn preview_boundary(&mut self, kind: u8, pending: usize) {
        let position = self.position() + pending;
        let close = match kind {
            b'r' => "</read>",
            b'c' => "</run>",
            b'j' => "</job>",
            b'h' => "</head>",
            b't' => "</tail>",
            b'd' => "</diagnostic>",
            b'e' => {
                if position <= self.budget
                    && let Some(last) = self
                        .fragments
                        .iter_mut()
                        .rev()
                        .find(|p| p.end == usize::MAX)
                {
                    last.end = position;
                }
                return;
            }
            _ => return,
        };
        if position < self.budget {
            self.fragments.push(Preview {
                start: position,
                end: usize::MAX,
                close,
            });
        }
    }

    pub(in crate::tool) fn reserve_page(&mut self) -> usize {
        self.preview = false;
        self.budget.saturating_sub(self.bytes - self.previous_bytes)
    }

    fn cell(&self) -> Option<u64> {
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
        if STREAMS != 0 {
            self.tail.part(line, terminated);
        } else if !self.overflowed {
            let head = &mut self.head;
            let room = self.budget.saturating_sub(head.len());
            let end = line.floor_char_boundary(room.min(line.len()));
            head.push_str(&line[..end]);
            if end == line.len() && (!terminated || head.len() < self.budget) {
                if terminated {
                    head.push('\n');
                }
            } else {
                self.overflowed = true;
                truncate_prefix(head, self.budget);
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
            for artifact in self.streams.iter_mut().flatten() {
                artifact.flush_live().await;
            }
            self.output.flush_live().await;
            self.last_flush = std::time::Instant::now();
        })
        .await
        .is_ok()
    }

    pub(in crate::tool) async fn flush(&mut self) {
        let due = self.last_flush.elapsed() >= std::time::Duration::from_millis(100);
        for artifact in self
            .streams
            .iter_mut()
            .flatten()
            .chain(std::iter::once(&mut self.output))
        {
            if due || artifact.pending() >= 64 * 1024 {
                artifact.flush_live().await;
            }
        }
        if due {
            self.last_flush = std::time::Instant::now();
        }
    }

    /// Keep output bytes and host-authored delivery metadata separate. The saved
    /// artifact contains captured output only, never an inserted omission notice.
    pub(in crate::tool) fn finish(mut self) -> (String, String, SavedArtifact) {
        self.output.finalize();
        let saved = self.saved();
        let mut head = std::mem::take(&mut self.head);
        let mut notes = String::new();
        if self.overflowed {
            if self.preview && saved.is_complete() {
                if self.bytes > self.budget.saturating_mul(2) {
                    truncate_prefix(&mut head, LARGE_CELL_PREVIEW);
                } else {
                    let line_start = head.rfind('\n').map_or(0, |i| i + 1);
                    let end = head.floor_char_boundary(line_start + PARTIAL_LINE_PREVIEW);
                    head.truncate(end);
                }
            }
            let mut budget = self.budget;
            let mut closing = Vec::new();
            for part in &self.fragments {
                if part.start < head.len() && head.len() < part.end {
                    let tag = part.clip(&mut head, budget);
                    if !tag.is_empty() {
                        budget = budget.saturating_sub(tag.len() + 1);
                        closing.push(tag);
                    }
                }
            }
            let shown = self.previous_bytes + head.len();
            for tag in closing.into_iter().rev() {
                if !head.ends_with('\n') {
                    head.push('\n');
                }
                head.push_str(tag);
            }
            let cell = self.cell();
            let (shown, recovery) = cell.map_or((shown, Recovery::Unsaved(cell)), |cell| {
                self.output.storage.remember(cell, &saved, Some(shown))
            });
            let _ = writeln!(notes, "{}", truncation(shown, self.bytes, recovery));
        }
        self.append_integrity_notes(&mut notes);
        (head, notes, saved)
    }

    fn append_integrity_notes(&self, notes: &mut String) {
        if !self.output.complete() {
            let _ = writeln!(
                notes,
                "{}",
                crate::xml::line("output", self.output.describe("saved"))
            );
        }
        match &self.capture_failure {
            Some(CaptureFailure::Read(error)) => {
                let _ = writeln!(
                    notes,
                    "{}",
                    crate::xml::line(
                        "output",
                        format!(
                            "{error}; {} incomplete; total output size unknown",
                            self.output.reference
                        )
                    )
                );
            }
            Some(CaptureFailure::DrainDeadline) => {
                let _ = writeln!(
                    notes,
                    "{}",
                    crate::xml::line(
                        "output",
                        format!(
                            "drain deadline before EOF; {} incomplete; total output size unknown",
                            self.output.reference
                        )
                    )
                );
            }
            None => {}
        }
    }
}

pub(in crate::tool) const HOST_METADATA_BYTES: usize = 24 * 1024;
pub(in crate::tool) const HOST_METADATA_BOUNDARY: &str = "\n";

pub(in crate::tool) fn render(prefix: &str, notes: &str) -> String {
    if notes.is_empty() {
        return prefix.to_owned();
    }
    let omitted = r#"<output notes="omitted"/>"#;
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
    let omitted = total.saturating_sub(shown);
    let mut tag = format!(r#"<output omitted-bytes="{omitted}""#);
    match recovery {
        Recovery::Saved { cell, complete } => {
            if !complete {
                tag.push_str(r#" saved="partial""#);
            }
            if shown < total {
                let _ = write!(tag, r#" next="bart.cells[{cell}].remaining()""#);
            } else {
                let _ = write!(tag, r#" cell="{cell}""#);
            }
        }
        Recovery::Unsaved(cell) => {
            tag.push_str(r#" saved="false""#);
            if let Some(cell) = cell {
                let _ = write!(tag, r#" cell="{cell}""#);
            }
        }
    }
    tag.push_str("/>");
    tag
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
        let reserve = truncation(0, total, recovery()).len() + 2;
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
        let end = shown + text.len();
        let notice = if end < total || !saved.is_complete() {
            truncation(end, total, recovery())
        } else if text.is_empty() {
            r#"<output end="true"/>"#.into()
        } else {
            String::new()
        };
        Ok(Self { text, notice })
    }
}

impl Storage {
    pub(in crate::tool) fn remember(
        &self,
        cell: u64,
        saved: &SavedArtifact,
        shown: Option<usize>,
    ) -> (usize, Recovery) {
        let mut outputs = self
            .outputs
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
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
        let unknown = || {
            format!(
                "bart.cells[{cell}] has no continuation cursor; use read(bart.cells[{cell}].output)"
            )
        };
        loop {
            let (saved, shown) = {
                let outputs = self
                    .outputs
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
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
                            "cannot continue bart.cells[{cell}]: {error}; use read(bart.cells[{cell}].output)"
                        )
                    })?;
            let mut outputs = self
                .outputs
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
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
