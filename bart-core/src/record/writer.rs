use std::{
    collections::HashMap,
    fs::{self, DirBuilder, File, OpenOptions},
    future::Future,
    io::{self, Write},
    os::unix::fs::{DirBuilderExt, MetadataExt, OpenOptionsExt},
    path::{Path, PathBuf},
    pin::Pin,
    sync::{Arc, Condvar, LazyLock, Mutex},
    time::{SystemTime, UNIX_EPOCH},
};

use super::{
    Identity, Meta, RECORD, RecordedPrompt, Sessions,
    format::{self, Entries, Entry, Header, Timed},
    replay::Retained,
};
use crate::{conversation::Repairs, history::Message};

pub(crate) type PendingWrite = Pin<Box<dyn Future<Output = io::Result<()>> + Send + Sync>>;
type Release = Arc<(Mutex<bool>, Condvar)>;
static CLOSING: LazyLock<Mutex<HashMap<(u64, u64), Release>>> = LazyLock::new(Mutex::default);

pub(crate) struct WeakWriterHandle(std::sync::Weak<tokio::sync::Mutex<Writer>>);

#[derive(Clone)]
pub(crate) struct WriterLease {
    _writer: Arc<tokio::sync::Mutex<Writer>>,
}

impl WeakWriterHandle {
    pub(crate) async fn automatic_name(self, base: String) -> Option<String> {
        let (path, sessions) = self.0.upgrade()?.lock().await.project.clone()?;
        tokio::task::spawn_blocking(move || {
            let project = path.parent()?.parent()?;
            let cache = sessions.summaries().get(project).cloned();
            let highest = fs::read_dir(project)
                .ok()?
                .flatten()
                .filter(|e| e.file_type().is_ok_and(|kind| kind.is_dir()))
                .map(|e| e.path().join(RECORD))
                .filter(|candidate| *candidate != path)
                .filter_map(|candidate| {
                    let cached = cache.as_ref().and_then(|project| {
                        project.get(candidate.parent()?.file_name()?.to_str()?)
                    });
                    let name = if let Some(cached) = cached
                        && let Ok((description, named)) = &cached.summary
                        && (!named || description.preview.chars().count() <= super::PREVIEW_CHARS)
                        && let Ok(metadata) = candidate.metadata()
                        && metadata.len() == cached.identity.size
                        && metadata.modified().ok() == Some(cached.identity.modified)
                    {
                        if !named {
                            return None;
                        }
                        description.preview.clone()
                    } else {
                        let file = crate::persist::open(&candidate).ok()?;
                        Entries::new(&file).last_name().ok()??
                    };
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
    pub(crate) sink: crate::diagnostics::Sink,
}

pub(crate) struct ForkGuard(tokio::sync::OwnedMutexGuard<Writer>);

impl ForkGuard {
    pub(crate) fn locate_in(&self, sessions: &mut Sessions) -> bool {
        let Some((_, project)) = &self.0.project else {
            return false;
        };
        if project.root != sessions.root {
            return false;
        }
        sessions.dir.clone_from(&project.dir);
        true
    }

    pub(crate) fn verify(&self, source: &File) -> io::Result<()> {
        let expected = self.0.file.metadata()?;
        let actual = source.metadata()?;
        if (actual.dev(), actual.ino()) != (expected.dev(), expected.ino()) {
            return Err(io::Error::other("the source session record was replaced"));
        }
        Ok(())
    }
}

impl Drop for Recorder {
    fn drop(&mut self) {
        self.mark_closing();
    }
}

impl Recorder {
    pub(crate) async fn fork_guard(&self) -> ForkGuard {
        ForkGuard(self.writer.clone().lock_owned().await)
    }

    pub(crate) fn weak_writer(&self) -> WeakWriterHandle {
        WeakWriterHandle(Arc::downgrade(&self.writer))
    }

    pub(super) fn from_writer(writer: Writer, project: String) -> Self {
        Self {
            identity: writer.file.metadata().ok().map(|m| (m.dev(), m.ino())),
            released: writer.released.clone(),
            writer: Arc::new(tokio::sync::Mutex::new(writer)),
            project,
            sink: crate::diagnostics::Sink::default(),
        }
    }

    pub(crate) fn project(&self) -> &str {
        &self.project
    }

    fn mark_closing(&self) {
        if let Some(identity) = self.identity {
            CLOSING
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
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
        self.write(entries)
    }

    fn line(&self, entry: Entry) -> PendingWrite {
        self.write([entry])
    }

    fn write(
        &self,
        entries: impl IntoIterator<Item = Entry> + Send + Sync + 'static,
    ) -> PendingWrite {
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

    pub(crate) fn close(self, notifications: Vec<crate::history::Notification>) {
        if notifications.is_empty() {
            return;
        }
        self.mark_closing();
        let close = move || {
            let mut writer = self.writer.clone().blocking_lock_owned();
            let notifications = notifications
                .into_iter()
                .map(Message::Notification)
                .collect();
            if let Err(error) = writer.line(Entry::Messages(notifications)) {
                drop(writer);
                self.sink.report(format_args!(
                    "bart: cannot write the session record: {error}"
                ));
            }
        };
        if let Ok(runtime) = tokio::runtime::Handle::try_current() {
            runtime.spawn_blocking(close);
        } else {
            close();
        }
    }
}

pub(super) struct Writer {
    released: Release,
    pub(super) retained: Retained,
    pub(super) file: File,
    stopped: bool,
    pub(super) project: Option<(PathBuf, Sessions)>,
}

impl Drop for Writer {
    // A forked child shares the file; closing ours alone would keep the lock until it execs.
    fn drop(&mut self) {
        if !self.retained.history.is_empty()
            && !self.stopped
            && let Some((path, sessions)) = &self.project
            && let Ok(metadata) = self.file.metadata()
            && let Ok(modified) = metadata.modified()
        {
            *sessions
                .closed_nonempty
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner) = Some((
                path.clone(),
                Identity {
                    size: metadata.len(),
                    modified,
                },
            ));
        }
        let _ = self.file.unlock();
        if let Ok(metadata) = self.file.metadata() {
            let mut closing = CLOSING
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            let identity = (metadata.dev(), metadata.ino());
            if closing
                .get(&identity)
                .is_some_and(|released| Arc::ptr_eq(released, &self.released))
            {
                closing.remove(&identity);
            }
        }
        *self
            .released
            .0
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = true;
        self.released.1.notify_all();
    }
}

impl Writer {
    pub(super) fn lock(file: File) -> io::Result<Self> {
        let metadata = file.metadata()?;
        let closing = CLOSING
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .get(&(metadata.dev(), metadata.ino()))
            .cloned();
        if let Some(released) = closing {
            drop(
                released
                    .1
                    .wait_while(
                        released
                            .0
                            .lock()
                            .unwrap_or_else(std::sync::PoisonError::into_inner),
                        |done| !*done,
                    )
                    .unwrap_or_else(std::sync::PoisonError::into_inner),
            );
        }
        match file.try_lock() {
            Ok(()) => Ok(Self {
                file,
                retained: Retained::default(),
                stopped: false,
                project: None,
                released: Arc::default(),
            }),
            Err(std::fs::TryLockError::WouldBlock) => Err(io::Error::new(
                io::ErrorKind::WouldBlock,
                "the session is open in another Bart process",
            )),
            Err(std::fs::TryLockError::Error(error)) => Err(error),
        }
    }

    pub(super) fn create(path: &Path, meta: &Meta, project: &str) -> io::Result<Self> {
        Self::create_with_header(path, Header::new(meta, project))
    }

    pub(super) fn create_with_header(path: &Path, header: Header) -> io::Result<Self> {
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
