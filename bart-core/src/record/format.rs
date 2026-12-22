use std::{
    fs::File,
    io::{self, BufRead as _, BufReader, Read as _},
};

use serde::{Deserialize, Serialize};

use super::{Meta, Repairs};
use crate::{
    conversation::Estimate,
    history::{Message, Review, ToolDefinition},
};

const VERSION: u64 = 1;
pub(super) const MAX_LINE_BYTES: u64 = 256 * 1024 * 1024;

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct NestedHeader {
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub delegated: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub agent_name: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub role: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub generation_id: Option<String>,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub ephemeral: bool,
}

#[derive(Serialize, Deserialize)]
pub(super) struct Header {
    version: u64,
    #[serde(flatten)]
    pub(super) meta: Meta,
    pub(super) project: String,
    #[serde(flatten)]
    pub(super) nested: NestedHeader,
}

impl Header {
    pub(super) fn new(meta: &Meta, project: &str) -> Self {
        Self {
            version: VERSION,
            meta: meta.clone(),
            project: project.to_owned(),
            nested: NestedHeader::default(),
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct RecordedPrompt {
    pub(crate) instructions: String,
    pub(crate) tools: Vec<ToolDefinition>,
}

#[derive(Serialize, Deserialize)]
#[serde(tag = "event", content = "data", rename_all = "snake_case")]
pub(super) enum Entry {
    Session(Header),
    Metadata(Meta),
    Name(String),
    Prompt(RecordedPrompt),
    Messages(Vec<Message>),
    Rewind(usize),
    Compact {
        window: Vec<Message>,
        estimate: Estimate,
    },
    Review(Review),
    Repair {
        history: Repairs,
        window: Repairs,
    },
}

pub(super) struct Entries<'a> {
    reader: BufReader<&'a File>,
    consumed: u64,
    pub(super) complete: u64,
    pub(super) index: usize,
    line: Vec<u8>,
    ended: bool,
}

impl<'a> Entries<'a> {
    pub(super) fn new(file: &'a File) -> Self {
        Self {
            reader: BufReader::new(file),
            consumed: 0,
            complete: 0,
            index: 0,
            line: Vec::new(),
            ended: false,
        }
    }

    pub(super) fn tail(file: &'a File, complete: u64, index: usize) -> io::Result<Self> {
        use std::io::{Seek as _, SeekFrom};
        let mut entries = Self::new(file);
        entries.reader.seek(SeekFrom::Start(complete))?;
        entries.consumed = complete;
        entries.complete = complete;
        entries.index = index;
        Ok(entries)
    }

    fn read_line(&mut self) -> io::Result<bool> {
        self.line.clear();
        let length = (&mut self.reader)
            .take(MAX_LINE_BYTES + 1)
            .read_until(b'\n', &mut self.line)?;
        self.consumed += length as u64;
        if length as u64 > MAX_LINE_BYTES {
            return Err(io::Error::new(
                io::ErrorKind::FileTooLarge,
                "session record line exceeds the 256 MiB bound",
            ));
        }
        if self.line.last() != Some(&b'\n') {
            return Ok(false);
        }
        self.index += 1;
        Ok(true)
    }

    pub(super) fn last_name(mut self) -> io::Result<Option<String>> {
        #[derive(Deserialize)]
        struct Name<'a> {
            event: &'a str,
            data: String,
        }
        self.read_timed()?;
        let mut last = None;
        while self.read_line()? {
            if let Ok(Name {
                event: "name",
                data,
            }) = serde_json::from_slice(&self.line)
            {
                last = Some(data);
            }
        }
        Ok(last)
    }

    pub(super) fn read_timed(&mut self) -> io::Result<Option<Timed<Entry>>> {
        if !self.read_line()? {
            return Ok(None);
        }
        let entry = self.decode()?;
        self.complete = self.consumed;
        Ok(Some(entry))
    }

    fn decode(&self) -> io::Result<Timed<Entry>> {
        let entry = serde_json::from_slice::<Timed<Entry>>(&self.line).map_err(|error| {
            let error = io::Error::other(format!(
                "the record is malformed at line {}: {error}",
                self.index
            ));
            if self.index == 1 {
                header_error(&self.line, error)
            } else {
                error
            }
        })?;
        match (&entry.entry, self.index) {
            (Entry::Session(header), 1) if header.version == VERSION => Ok(entry),
            (Entry::Session(header), 1) => Err(io::Error::other(format!(
                "the record uses session format {}; this Bart reads format {VERSION}",
                header.version
            ))),
            (Entry::Session(_), line) => Err(io::Error::other(format!(
                "the record has a second session header at line {line}"
            ))),
            (_, 1) => Err(io::Error::other(
                "the record does not start with a versioned session header",
            )),
            _ => Ok(entry),
        }
    }
}

fn header_error(line: &[u8], parse_error: io::Error) -> io::Error {
    let Ok(value) = serde_json::from_slice::<serde_json::Value>(line) else {
        return parse_error;
    };
    let version = (value.get("event").and_then(serde_json::Value::as_str) == Some("session"))
        .then(|| value.pointer("/data/version"))
        .flatten();
    match version.and_then(serde_json::Value::as_u64) {
        Some(VERSION) => parse_error,
        Some(other) => io::Error::other(format!(
            "the record uses session format {other}; this Bart reads format {VERSION}"
        )),
        None => io::Error::other("the record does not start with a versioned session header"),
    }
}

impl Iterator for Entries<'_> {
    type Item = io::Result<Entry>;

    fn next(&mut self) -> Option<Self::Item> {
        if self.ended {
            return None;
        }
        let entry = self
            .read_timed()
            .transpose()
            .map(|entry| entry.map(|timed| timed.entry));
        self.ended = !matches!(entry, Some(Ok(_)));
        entry
    }
}

#[derive(Serialize, Deserialize)]
pub(super) struct Timed<T> {
    #[serde(flatten)]
    pub(super) entry: T,
    pub(super) time_ms: u64,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub(super) serial_tools: bool,
}
