use super::{ReadEvent, Stdin};
use crate::tui::{palette, paste};
use std::{
    io,
    time::{Duration, Instant},
};
use termina::{
    Event, Parser,
    event::{KeyCode, KeyEvent, KeyEventKind, Modifiers},
};

const PASTE: &[u8] = b"\x1b[200~";
const END: &[u8] = b"\x1b[201~";
const ESCAPE_DELAY: Duration = Duration::from_millis(10);

#[derive(Default)]
enum Capture {
    #[default]
    Keys,
    Paste(Vec<u8>),
    Oversized,
}

#[derive(Default)]
pub(super) struct Decoder {
    parser: Parser,
    probe: Option<palette::Probe>,
    raw: Vec<u8>,
    offset: usize,
    capture: Capture,
    color_fragment: Option<usize>,
    escape: Option<Instant>,
}

impl Decoder {
    pub(super) fn new() -> Self {
        Self {
            probe: palette::Probe::start(),
            ..Self::default()
        }
    }

    fn theme_deadline(&self) -> Option<Instant> {
        self.probe.as_ref().and_then(palette::Probe::deadline)
    }

    pub(super) async fn recv(&mut self, stdin: &mut Stdin) -> io::Result<ReadEvent> {
        loop {
            if let Some(event) = self.next() {
                return Ok(event);
            }
            self.raw.drain(..self.offset);
            self.offset = 0;
            let deadline = self.theme_deadline().into_iter().chain(self.escape).min();
            if let Some(at) = deadline {
                tokio::select! {
                    () = tokio::time::sleep_until(at.into()) => {}
                    result = stdin.read(&mut self.raw) => result?,
                }
            } else {
                stdin.read(&mut self.raw).await?;
            }
            tokio::task::consume_budget().await;
        }
    }

    fn next(&mut self) -> Option<ReadEvent> {
        loop {
            if self.theme_deadline().is_some_and(|at| at <= Instant::now()) {
                return Some(ReadEvent::Theme(Box::new(self.probe.take()?.finish())));
            }
            if let Some(event) = self.parser.pop() {
                return Some(match event {
                    Event::Csi(_) | Event::Dcs(_) | Event::Osc(_) => continue,
                    Event::Key(KeyEvent {
                        code: KeyCode::Char('z'),
                        modifiers: Modifiers::CONTROL,
                        kind: KeyEventKind::Press,
                        ..
                    }) => ReadEvent::Suspend,
                    event => ReadEvent::Terminal(event),
                });
            }
            if !matches!(self.capture, Capture::Keys) {
                return self.paste();
            }
            let raw = &self.raw[self.offset..];
            if raw.is_empty() {
                return None;
            }
            if raw == b"\x1b" {
                let at = self
                    .escape
                    .get_or_insert_with(|| Instant::now() + ESCAPE_DELAY);
                if Instant::now() < *at {
                    return None;
                }
            }
            self.escape = None;
            if raw.starts_with(PASTE) {
                self.offset += PASTE.len();
                self.capture = Capture::Paste(Vec::new());
                return self.paste();
            }
            if raw.len() > 1 && PASTE.starts_with(raw) {
                return None;
            }
            if let Some(reply) = raw.strip_prefix(b"\x1b]") {
                let (len, text) = color_reply(reply, &mut self.color_fragment)?;
                self.offset += 2 + len;
                if let (Some(probe), Some(text)) = (&mut self.probe, text) {
                    probe.reply(text);
                }
                continue;
            }
            let len = memchr::memchr(0x1b, &raw[1..]).map_or(raw.len(), |i| i + 1);
            self.parser.parse(&raw[..len], false);
            self.offset += len;
        }
    }

    fn paste(&mut self) -> Option<ReadEvent> {
        let raw = &self.raw[self.offset..];
        let end = memchr::memmem::find(raw, END);
        let len = end.unwrap_or_else(|| raw.len().saturating_sub(END.len() - 1));
        if let Capture::Paste(bytes) = &mut self.capture {
            if bytes.len() + len <= paste::MAX_RAW_BYTES {
                bytes.extend_from_slice(&raw[..len]);
            } else {
                self.capture = Capture::Oversized;
            }
        }
        self.offset += len;
        end?;
        self.offset += END.len();
        let text = match std::mem::take(&mut self.capture) {
            Capture::Paste(bytes) => paste::normalize(bytes),
            _ => None,
        };
        Some(match text {
            Some(text) => ReadEvent::Terminal(Event::Paste(text)),
            None => ReadEvent::Refused("paste exceeds the 1 MiB draft limit; paste refused"),
        })
    }
}

fn color_reply<'a>(
    raw: &'a [u8],
    fragment: &mut Option<usize>,
) -> Option<(usize, Option<&'a str>)> {
    let Some(end) = memchr::memchr2(b'\x07', 0x1b, raw) else {
        let prefix = raw
            .iter()
            .take_while(|c| c.is_ascii_hexdigit() || matches!(c, b';' | b':' | b'/' | b'r' | b'g'))
            .count();
        if prefix == raw.len() && prefix < 64 {
            fragment.get_or_insert(prefix);
            return None;
        }
        return Some((fragment.take().unwrap_or(prefix), None));
    };
    *fragment = None;
    let count = match &raw[end..] {
        [0x1b] => return None,
        [0x1b, b'\\', ..] => 2,
        [b'\x07', ..] => 1,
        _ => return Some((end, None)),
    };
    Some((end + count, str::from_utf8(&raw[..end]).ok()))
}
