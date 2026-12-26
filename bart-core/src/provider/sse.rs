use super::{Error, RESPONSE_BYTES};

#[derive(Default)]
pub(super) struct Decoder {
    event: Vec<u8>,
    line: usize,
    received: usize,
    after_cr: bool,
    started: bool,
}

impl Decoder {
    pub(super) fn push<T>(
        &mut self,
        mut bytes: &[u8],
        mut emit: impl FnMut(&str) -> Result<Option<T>, Error>,
    ) -> Result<Option<T>, Error> {
        while !bytes.is_empty() {
            if std::mem::take(&mut self.after_cr)
                && let Some(rest) = bytes.strip_prefix(b"\n")
            {
                bytes = rest;
                continue;
            }
            let end = memchr::memchr2(b'\r', b'\n', bytes).unwrap_or(bytes.len());
            if self.received + self.event.len() + end > RESPONSE_BYTES {
                return Err(Error::Limit(format!(
                    "response larger than {} MiB",
                    RESPONSE_BYTES >> 20
                )));
            }
            self.event.extend_from_slice(&bytes[..end]);
            if end == bytes.len() {
                break;
            }
            self.after_cr = bytes[end] == b'\r';
            bytes = &bytes[end + 1..];
            let line = &self.event[self.line..];
            let line = if std::mem::replace(&mut self.started, true) {
                line
            } else {
                line.strip_prefix(b"\xEF\xBB\xBF").unwrap_or(line)
            };
            if line.is_empty() {
                if self.line != 0 {
                    let data = &self.event[..self.line - 1];
                    self.received += data.len();
                    if let Some(value) = emit(&String::from_utf8_lossy(data))? {
                        return Ok(Some(value));
                    }
                }
                self.event.clear();
                self.line = 0;
            } else if let Some(data) = line
                .strip_prefix(b"data:")
                .or_else(|| (line == b"data").then_some(&[][..]))
            {
                let len = data.strip_prefix(b" ").unwrap_or(data).len();
                let start = self.event.len() - len;
                self.event.copy_within(start.., self.line);
                self.event.truncate(self.line + len);
                self.event.push(b'\n');
                self.line = self.event.len();
            } else {
                self.event.truncate(self.line);
            }
        }
        Ok(None)
    }
}
