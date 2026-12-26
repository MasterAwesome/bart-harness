use std::{
    fs::File,
    io,
    os::unix::fs::MetadataExt,
    path::{Path, PathBuf},
};

use super::{
    Meta, RECORD, RecordedPrompt,
    format::{Entries, Entry, Timed},
};
use crate::{conversation::Conversation, history::Message};

const MAX_REPLAY_BYTES: usize = 512 * 1024 * 1024;

#[derive(Default)]
pub(super) struct Retained {
    pub(super) history: Vec<usize>,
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

    pub(super) fn apply(&mut self, entry: &Entry) -> io::Result<()> {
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
                let messages: Vec<_> = window.iter().map(charge).collect();
                let window = RetainedWindow {
                    bytes: messages.iter().copied().fold(0, usize::saturating_add),
                    messages,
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
pub(super) struct Parsed {
    pub(super) retained: Retained,
    pub(super) complete: u64,
    pub(super) name: Option<String>,
    pub(super) prompt: Option<RecordedPrompt>,
    pub(super) meta: Option<Meta>,
    pub(super) project: Option<String>,
    pub(super) conversation: Conversation,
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

pub(super) fn parse(mut entries: Entries<'_>) -> io::Result<Parsed> {
    let mut parsed = Parsed::default();
    while let Some(timed) = entries.read_timed()? {
        parsed.apply(timed)?;
    }
    parsed.complete = entries.complete;
    parsed.conversation.share_payloads();
    Ok(parsed)
}
