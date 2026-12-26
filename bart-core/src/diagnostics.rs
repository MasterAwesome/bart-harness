use std::{
    collections::VecDeque,
    fs::{self, File, OpenOptions},
    io::{self, Read as _, Seek as _, Write as _},
    os::unix::fs::OpenOptionsExt as _,
    path::{Path, PathBuf},
    sync::{Arc, Mutex, MutexGuard},
    time::{Instant, SystemTime, UNIX_EPOCH},
};

use serde::Serialize;
use serde_json::{Value, json};
use tokio::sync::watch;

type Callback = dyn Fn(std::fmt::Arguments<'_>) + Send + Sync;

#[derive(Clone, Default)]
pub(crate) struct Sink(Option<Arc<Callback>>);

impl Sink {
    pub(crate) fn new(callback: impl Fn(std::fmt::Arguments<'_>) + Send + Sync + 'static) -> Self {
        Self(Some(Arc::new(callback)))
    }

    pub(crate) fn report(&self, message: std::fmt::Arguments<'_>) {
        if let Some(callback) = &self.0 {
            callback(message);
        }
    }
}

const MAX_BYTES: u64 = 8 * 1024 * 1024;
const REPAIR_CHUNK: usize = 4096;
const QUEUE_CAPACITY: usize = 128;

pub(crate) struct Log {
    queue: Arc<Mutex<Queue>>,
    written: watch::Receiver<u64>,
}

struct Queue {
    run: Arc<str>,
    idle: Option<Writer>,
    stopped: bool,
    dropped: u64,
    rows: VecDeque<Row>,
    next: u64,
    accepted: u64,
}

#[derive(Serialize)]
struct Row {
    data: Value,
    event: &'static str,
    request_id: u64,
    run_id: Arc<str>,
    time_ms: u64,
}

struct Writer {
    path: PathBuf,
    file: File,
    bytes: u64,
    sink: Sink,
    progress: watch::Sender<u64>,
    line: Vec<u8>,
}

#[derive(Clone, Copy, Serialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum RetryKind {
    Reset,
    After,
    No,
}

#[derive(Clone, Copy, Serialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum Outcome {
    Completed,
    Cancelled,
    TransportError,
    HttpError,
    Interrupted,
    InvalidResponse,
    LimitExceeded,
    ProviderFailed,
    Incomplete,
    ContextOverflow,
    CredentialError,
}

#[derive(Clone, Copy, Serialize)]
#[serde(rename_all = "snake_case")]
enum Phase {
    AwaitingHeaders,
    Streaming,
    ErrorBody,
}

pub(crate) struct Attempts<'a> {
    log: &'a Arc<Log>,
    next: u32,
    previous: Option<u64>,
}

impl<'a> Attempts<'a> {
    pub(crate) fn new(log: &'a Arc<Log>, attempt: u32) -> Self {
        Self {
            log,
            next: attempt,
            previous: None,
        }
    }

    pub(crate) fn start(&mut self, request: &crate::provider::Request<'_>) -> Trace {
        let trace = self.log.start(json!({
            "provider": label(request.provider.name()),
            "model": label(request.model),
            "web_search": matches!(request.tools, crate::provider::Tools::WebSearch),
            "requested_service_tier": request.service_tier.map(label),
            "reasoning_effort": request.reasoning_effort.map(label),
            "summaries": request.summaries,
            "tool_input": request.tool_input,
            "attempt": self.next,
            "retry_of": self.previous,
        }));
        self.next = self.next.saturating_add(1);
        self.previous = Some(trace.id);
        trace
    }

    pub(crate) async fn drain(&self) {
        self.log.drain().await;
    }

    pub(crate) fn retry(&self, delay: std::time::Duration, reset: bool) {
        if let Some(id) = self.previous {
            self.log.retry(id, delay, reset);
        }
    }

    pub(crate) fn renumber_next(&mut self, attempt: u32) {
        self.next = attempt;
    }
}

pub(crate) struct Trace {
    log: Arc<Log>,
    id: u64,
    started: Instant,
    last_report: Instant,
    status: Option<u16>,
    headers: Option<u64>,
    first_chunk: Option<u64>,
    last_chunk: Option<u64>,
    first_generation: Option<u64>,
    last_generation: Option<u64>,
    chunks: u64,
    wire_bytes: u64,
    text_bytes: u64,
    reasoning_bytes: u64,
    argument_bytes: u64,
    request_bytes: usize,
    outcome: Option<Outcome>,
}

fn lock(queue: &Mutex<Queue>) -> MutexGuard<'_, Queue> {
    queue
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

impl Log {
    pub(crate) fn open(dir: &Path, sink: Sink) -> io::Result<Self> {
        let path = dir.join("diagnostics.jsonl");
        let mut file = open(&path)?;
        let mut bytes = file.metadata()?.len();
        if bytes > 0 {
            let mut chunk = [0; REPAIR_CHUNK];
            let mut offset = bytes;
            let mut truncated = 0;
            while offset > 0 {
                let n = usize::try_from(offset)
                    .unwrap_or(usize::MAX)
                    .min(REPAIR_CHUNK);
                offset -= n as u64;
                file.seek(io::SeekFrom::Start(offset))?;
                file.read_exact(&mut chunk[..n])?;
                if let Some(at) = chunk[..n].iter().rposition(|&byte| byte == b'\n') {
                    truncated = offset + at as u64 + 1;
                    break;
                }
            }
            if truncated != bytes {
                bytes = truncated;
                file.set_len(bytes)?;
            }
        }
        let (progress, written) = watch::channel(0);
        let writer = Writer {
            path,
            file,
            bytes,
            progress,
            sink,
            line: Vec::new(),
        };
        Ok(Self {
            queue: Arc::new(Mutex::new(Queue {
                run: format!("{}-{}", epoch_ms(), std::process::id()).into(),
                idle: Some(writer),
                dropped: 0,
                stopped: false,
                rows: VecDeque::new(),
                next: 0,
                accepted: 0,
            })),
            written,
        })
    }

    fn start(self: &Arc<Self>, details: Value) -> Trace {
        let mut queue = lock(&self.queue);
        queue.next = queue.next.saturating_add(1);
        let id = queue.next;
        self.enqueue(queue, id, "start", details);
        Trace {
            log: Arc::clone(self),
            id,
            started: Instant::now(),
            last_report: Instant::now(),
            status: None,
            headers: None,
            first_chunk: None,
            last_chunk: None,
            first_generation: None,
            last_generation: None,
            chunks: 0,
            wire_bytes: 0,
            text_bytes: 0,
            reasoning_bytes: 0,
            argument_bytes: 0,
            request_bytes: 0,
            outcome: None,
        }
    }

    fn write(&self, id: u64, event: &'static str, data: Value) {
        self.enqueue(lock(&self.queue), id, event, data);
    }

    fn retry(&self, id: u64, delay: std::time::Duration, reset: bool) {
        self.write(
            id,
            "retry",
            json!({"delay_ms": delay.as_millis(), "quota_reset": reset}),
        );
    }

    async fn drain(&self) {
        let accepted = lock(&self.queue).accepted;
        let _ = self
            .written
            .clone()
            .wait_for(|&count| count >= accepted)
            .await;
    }

    pub(crate) fn stop(&self) {
        let mut queue = lock(&self.queue);
        queue.stopped = true;
        self.dispatch(queue);
    }

    pub(crate) async fn close(&self) {
        self.stop();
        let mut written = self.written.clone();
        while written.changed().await.is_ok() {}
    }

    fn enqueue(
        &self,
        mut pending: MutexGuard<'_, Queue>,
        id: u64,
        event: &'static str,
        data: Value,
    ) {
        if pending.stopped || self.written.has_changed().is_err() {
            return;
        }
        if pending.rows.len() == QUEUE_CAPACITY {
            pending.dropped = pending.dropped.saturating_add(1);
            return;
        }
        let run_id = pending.run.clone();
        pending.rows.push_back(Row {
            data,
            event,
            request_id: id,
            run_id,
            time_ms: epoch_ms(),
        });
        pending.accepted = pending.accepted.saturating_add(1);
        self.dispatch(pending);
    }

    fn dispatch(&self, mut pending: MutexGuard<'_, Queue>) {
        let Some(writer) = pending.idle.take() else {
            return;
        };
        drop(pending);
        let queue = self.queue.clone();
        let sink = writer.sink.clone();
        let job = scopeguard::guard(
            move || writer.run(&queue),
            move |run| {
                if let Err(error) = std::thread::Builder::new()
                    .name("bart-diagnostics".into())
                    .spawn(run)
                {
                    sink.report(format_args!("bart: diagnostic logging stopped: {error}"));
                }
            },
        );
        if let Ok(rt) = tokio::runtime::Handle::try_current() {
            rt.spawn_blocking(move || {
                let run = scopeguard::ScopeGuard::into_inner(job);
                run();
            });
        }
    }
}

impl Drop for Log {
    fn drop(&mut self) {
        self.stop();
    }
}

impl Writer {
    fn run(mut self, queue: &Mutex<Queue>) {
        let dropped = loop {
            let mut pending = lock(queue);
            let Some(row) = pending.rows.pop_front() else {
                if !pending.stopped {
                    pending.idle = Some(self);
                    return;
                }
                break pending.dropped;
            };
            drop(pending);
            if let Err(error) = self.write(&row) {
                let mut pending = lock(queue);
                pending.stopped = true;
                let dropped = pending.dropped;
                let discarded = std::mem::take(&mut pending.rows);
                drop(pending);
                drop(discarded);
                self.sink
                    .report(format_args!("bart: diagnostic logging stopped: {error}"));
                break dropped;
            }
        };
        if dropped > 0 {
            self.sink.report(format_args!(
                "bart: diagnostic queue full, dropped {dropped} rows"
            ));
        }
    }

    fn write(&mut self, row: &Row) -> io::Result<()> {
        self.line.clear();
        serde_json::to_writer(&mut self.line, row)?;
        self.line.push(b'\n');
        if self.bytes + self.line.len() as u64 > MAX_BYTES {
            fs::rename(&self.path, self.path.with_extension("jsonl.1"))?;
            self.file = open(&self.path)?;
            self.bytes = 0;
        }
        if let Err(error) = self.file.write_all(&self.line) {
            let _ = self.file.set_len(self.bytes);
            return Err(error);
        }
        self.bytes += self.line.len() as u64;
        self.progress
            .send_modify(|count| *count = count.saturating_add(1));
        Ok(())
    }
}

impl Trace {
    fn elapsed(&self) -> u64 {
        u64::try_from(self.started.elapsed().as_millis()).unwrap_or(u64::MAX)
    }

    pub(crate) fn provider_error(
        &self,
        response_failed: bool,
        status: Option<u16>,
        usage_limit: bool,
        reset_timestamp: bool,
        retry_after: bool,
        retry: RetryKind,
    ) {
        self.log.write(
            self.id,
            "provider_error",
            json!({
                "event_type": if response_failed { "response.failed" } else { "error" },
                "status": status,
                "usage_limit": usage_limit,
                "reset_timestamp": reset_timestamp,
                "retry_after": retry_after,
                "retry": retry,
            }),
        );
    }

    pub(crate) fn body(&mut self, bytes: usize) {
        self.request_bytes = bytes;
    }

    pub(crate) fn headers(&mut self, status: u16) {
        self.status = Some(status);
        self.headers = Some(self.elapsed());
        self.snapshot("headers");
    }

    pub(crate) fn retry_headers(&mut self) {
        self.status = None;
        self.headers = None;
    }

    pub(crate) fn chunk(&mut self, bytes: usize) {
        if bytes == 0 {
            return;
        }
        let elapsed = self.elapsed();
        self.first_chunk.get_or_insert(elapsed);
        self.last_chunk = Some(elapsed);
        self.chunks = self.chunks.saturating_add(1);
        self.wire_bytes = self.wire_bytes.saturating_add(bytes as u64);
    }

    pub(crate) fn generation(&mut self, text: usize, reasoning: usize, arguments: usize) {
        if text == 0 && reasoning == 0 && arguments == 0 {
            return;
        }
        let elapsed = self.elapsed();
        self.first_generation.get_or_insert(elapsed);
        self.last_generation = Some(elapsed);
        self.text_bytes = self.text_bytes.saturating_add(text as u64);
        self.reasoning_bytes = self.reasoning_bytes.saturating_add(reasoning as u64);
        self.argument_bytes = self.argument_bytes.saturating_add(arguments as u64);
    }

    pub(crate) fn next_report(&self) -> Instant {
        self.last_report + std::time::Duration::from_secs(5)
    }

    pub(crate) fn snapshot(&mut self, event: &'static str) {
        self.last_report = Instant::now();
        let elapsed = self.elapsed();
        let phase = match self.status {
            None => Phase::AwaitingHeaders,
            Some(status) if status == 101 || (200..300).contains(&status) => Phase::Streaming,
            Some(_) => Phase::ErrorBody,
        };
        let quiet_since = self.last_chunk.or(self.headers).unwrap_or(0);
        self.log.write(
            self.id,
            event,
            json!({
                "phase": phase,
                "elapsed_ms": elapsed,
                "http_status": self.status,
                "headers_ms": self.headers,
                "request_bytes": self.request_bytes,
                "first_chunk_ms": self.first_chunk,
                "last_chunk_ms": self.last_chunk,
                "network_quiet_ms": elapsed.saturating_sub(quiet_since),
                "first_generation_ms": self.first_generation,
                "last_generation_ms": self.last_generation,
                "chunks": self.chunks,
                "wire_bytes": self.wire_bytes,
                "text_bytes": self.text_bytes,
                "reasoning_bytes": self.reasoning_bytes,
                "argument_bytes": self.argument_bytes,
                "outcome": self.outcome,
            }),
        );
    }

    pub(crate) fn finish(&mut self, outcome: Outcome) {
        self.outcome = Some(outcome);
        self.snapshot("finished");
    }
}

impl Drop for Trace {
    fn drop(&mut self) {
        if self.outcome.is_none() {
            self.finish(Outcome::Cancelled);
        }
    }
}

fn label(s: &str) -> &str {
    &s[..s.floor_char_boundary(s.len().min(128))]
}

fn open(path: &Path) -> io::Result<File> {
    OpenOptions::new()
        .read(true)
        .append(true)
        .create(true)
        .mode(0o600)
        .open(path)
}

fn epoch_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| u64::try_from(d.as_millis()).unwrap_or(u64::MAX))
}

#[cfg(test)]
mod tests;
