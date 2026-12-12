use std::io;

use tokio::io::{AsyncBufRead, AsyncBufReadExt as _};

use super::{MAX_FRAME_BYTES, protocol::PythonMessage};

pub(super) struct Reader<R> {
    inner: R,
    frame: Vec<u8>,
}

impl<R: AsyncBufRead + Unpin> Reader<R> {
    pub(super) fn new(inner: R) -> Self {
        Self {
            inner,
            frame: Vec::new(),
        }
    }

    pub(super) async fn peek(&mut self) -> io::Result<Option<PythonMessage>> {
        while self.frame.last() != Some(&b'\n') {
            let room = MAX_FRAME_BYTES - self.frame.len();
            if room == 0 {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    format!("interpreter frame exceeds {MAX_FRAME_BYTES} bytes (including LF)"),
                ));
            }
            let available = self.inner.fill_buf().await?;
            if available.is_empty() {
                return if self.frame.is_empty() {
                    Ok(None)
                } else {
                    Err(io::Error::new(
                        io::ErrorKind::UnexpectedEof,
                        "incomplete interpreter frame",
                    ))
                };
            }
            let available = &available[..available.len().min(room)];
            let take = memchr::memchr(b'\n', available).map_or(available.len(), |at| at + 1);
            self.frame.extend_from_slice(&available[..take]);
            self.inner.consume(take);
        }
        serde_json::from_slice(&self.frame)
            .map(Some)
            .map_err(io::Error::other)
    }

    pub(super) fn consume(&mut self) {
        if self.frame.capacity() > super::PROGRAM_OUTPUT_BYTES {
            self.frame = Vec::new();
        } else {
            self.frame.clear();
        }
    }
}
