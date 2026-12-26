use std::io::{self, Cursor};

use serde_json::Value;
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt, BufReader},
    process::{ChildStderr, ChildStdin, ChildStdout},
};

use super::{
    capture::{Effects, diff},
    helpers::ProgramTask,
    jsonl,
    protocol::{Helper, HostMessage, PythonMessage},
};
use crate::tool::output::Collector;

pub(super) struct Channel {
    pub(super) requests: ChildStdin,
    pub(super) replies: jsonl::Reader<BufReader<ChildStdout>>,
    pub(super) exchange: Exchange,
    pub(super) process: Option<ProgramTask>,
}

impl Channel {
    pub(super) async fn reply(&mut self, message: &HostMessage<'_>) -> io::Result<()> {
        self.exchange.queue(message)?;
        self.send().await
    }

    pub(super) async fn send(&mut self) -> io::Result<()> {
        self.requests.write_all_buf(&mut self.exchange.unsent).await
    }
}

pub(super) struct CellOutput {
    marker: Vec<u8>,
    frame: Vec<u8>,
    bytes: Vec<u8>,
    pub(super) synchronized: u64,
    pub(super) ended: bool,
}

pub(super) struct Done {
    pub(super) cell: u64,
    pub(super) failed: bool,
    pub(super) inventory: Value,
}

#[derive(Default)]
pub(super) struct Exchange {
    pub(super) done: Option<Done>,
    pub(super) awaiting: bool,
    pub(super) cancelled: bool,
    unsent: Cursor<Vec<u8>>,
}

impl Exchange {
    pub(super) fn queue(&mut self, message: &HostMessage<'_>) -> io::Result<()> {
        let line = self.unsent.get_mut();
        line.clear();
        serde_json::to_writer(&mut *line, message).map_err(io::Error::other)?;
        line.push(b'\n');
        self.unsent.set_position(0);
        self.awaiting = false;
        Ok(())
    }
}

impl CellOutput {
    pub(super) fn new(marker: &[u8]) -> Self {
        Self {
            marker: [b"\n", marker, b"\n"].concat(),
            frame: [b"\0", marker, b":"].concat(),
            bytes: Vec::with_capacity(64 * 1024),
            synchronized: 0,
            ended: false,
        }
    }

    pub(super) async fn read(&mut self, output: &mut ChildStderr) -> io::Result<usize> {
        output.read_buf(&mut self.bytes).await
    }

    pub(super) fn capture(
        &mut self,
        collector: &mut Collector,
        stream: &mut crate::tool::live::Stream,
    ) {
        if self.ended || self.bytes.is_empty() {
            return;
        }
        let end = memchr::memmem::find(&self.bytes, &self.marker);
        let mut data = &self.bytes[..end.unwrap_or(self.bytes.len())];
        let mut incomplete = false;
        while let Some(at) = memchr::memmem::find(data, &self.frame) {
            stream.render(&data[..at], |line, end| collector.part(line, end));
            data = &data[at..];
            let [kind, 0, rest @ ..] = &data[self.frame.len()..] else {
                incomplete = true;
                break;
            };
            match kind {
                b'p' => self.synchronized += 1,
                _ => collector.preview_boundary(*kind, stream.pending_bytes()),
            }
            data = rest;
        }
        let consumed = if let Some(at) = end {
            stream.render(data, |line, end| collector.part(line, end));
            self.ended = true;
            at + self.marker.len()
        } else if incomplete {
            self.bytes.len() - data.len()
        } else {
            let kept = partial(data, &self.marker).max(partial(data, &self.frame));
            stream.render(&data[..data.len() - kept], |line, end| {
                collector.part(line, end);
            });
            self.bytes.len() - kept
        };
        self.bytes.drain(..consumed);
    }

    pub(super) fn finish(
        &mut self,
        collector: &mut Collector,
        stream: &mut crate::tool::live::Stream,
    ) {
        if !self.ended {
            stream.render(&self.bytes, |line, end| collector.part(line, end));
            self.bytes.clear();
        }
    }
}

fn partial(data: &[u8], marker: &[u8]) -> usize {
    let tail = &data[data.len().saturating_sub(marker.len())..];
    memchr::memrchr(marker[0], tail)
        .map(|at| &tail[at..])
        .filter(|suffix| marker.starts_with(suffix))
        .map_or(0, <[u8]>::len)
}

pub(super) enum Transition {
    Continue,
    Call(Helper),
    Activity(super::protocol::Activity),
}

pub(super) async fn transition(
    reply: PythonMessage,
    channel: &mut Channel,
    effects: &mut Effects,
    cell: u64,
) -> std::io::Result<Transition> {
    let next = match reply {
        PythonMessage::Done {
            failed,
            changed,
            inventory,
        } => {
            channel.exchange.done = Some(Done {
                cell,
                failed,
                inventory,
            });
            effects.changed = changed;
            Transition::Continue
        }
        PythonMessage::Interrupt {} => Transition::Continue,
        PythonMessage::DiffSummary { path, summary } => {
            effects.diffs.push(crate::tool::Diff {
                path,
                hunks: summary,
            });
            channel.exchange.queue(&HostMessage::Result(Value::Null))?;
            Transition::Continue
        }
        PythonMessage::Diff {
            path,
            before,
            after,
        } => {
            let rendered = tokio::task::spawn_blocking(move || diff(path, &before, &after))
                .await
                .map_err(std::io::Error::other)?;
            effects.diffs.extend(rendered);
            channel.exchange.queue(&HostMessage::Result(Value::Null))?;
            Transition::Continue
        }
        PythonMessage::Activity(activity) => Transition::Activity(activity),
        PythonMessage::Call(call) => Transition::Call(call),
    };
    channel.exchange.awaiting = !matches!(next, Transition::Continue);
    channel.replies.consume();
    Ok(next)
}
