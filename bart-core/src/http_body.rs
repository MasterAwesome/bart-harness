use reqwest::Response;
use tokio::time::{Instant, timeout_at};

#[derive(Debug)]
pub(crate) enum Error {
    Transport(reqwest::Error),
    Deadline,
    Overflow,
}

pub(crate) async fn read(
    mut response: Response,
    limit: usize,
    deadline: Instant,
) -> Result<Vec<u8>, Error> {
    let size = response.content_length().unwrap_or_default();
    if size > limit as u64 {
        return Err(Error::Overflow);
    }
    let mut bytes = Vec::with_capacity(usize::try_from(size).unwrap_or_default().min(64 * 1024));
    while let Some(chunk) = timeout_at(deadline, response.chunk())
        .await
        .map_err(|_| Error::Deadline)?
        .map_err(Error::Transport)?
    {
        if chunk.len() > limit - bytes.len() {
            return Err(Error::Overflow);
        }
        bytes.extend_from_slice(&chunk);
    }
    Ok(bytes)
}
