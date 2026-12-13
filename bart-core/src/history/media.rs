use serde::{Deserialize, Serialize};
use sha2::{Digest as _, Sha256};
use std::{path::Path, sync::Arc};

pub const MAX_MEDIA_BYTES: usize = 32 * 1024 * 1024;

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct InlineMedia {
    pub(crate) format: file_format::FileFormat,
    bytes: Arc<Vec<u8>>,
    pub label: String,
}

impl InlineMedia {
    pub fn bytes(&self) -> &[u8] {
        &self.bytes
    }

    pub fn media_type(&self) -> &str {
        normalize(self.format.media_type())
    }

    pub fn extension(&self) -> &str {
        self.format.extension()
    }

    pub fn digest(&self) -> [u8; 32] {
        digest(&self.bytes)
    }

    pub fn read(path: &Path) -> Result<Self, String> {
        let bytes = crate::persist::open(path)
            .and_then(|file| crate::persist::read_to(&file, MAX_MEDIA_BYTES as u64))
            .map_err(|e| format!("cannot attach {}: {e}", path.display()))?;
        Self::new(bytes, None, String::new())
    }

    pub fn new(bytes: Vec<u8>, advertised: Option<&str>, label: String) -> Result<Self, String> {
        if bytes.len() > MAX_MEDIA_BYTES {
            return Err("media exceeds 32 MiB".into());
        }
        let format = file_format::FileFormat::from_bytes(&bytes);
        let mime = normalize(format.media_type());
        if !matches!(
            mime,
            "image/png"
                | "image/jpeg"
                | "image/gif"
                | "image/webp"
                | "image/heic"
                | "image/heif"
                | "audio/mpeg"
                | "audio/wav"
                | "audio/flac"
                | "audio/ogg"
                | "audio/aac"
                | "audio/mp4"
                | "video/mp4"
                | "video/quicktime"
                | "video/webm"
                | "video/mpeg"
                | "video/x-msvideo"
                | "application/pdf"
        ) && !matches!(
            format.extension(),
            "docx" | "pptx" | "xlsx" | "odt" | "ods" | "odp"
        ) {
            return Err(format!("unsupported binary file ({mime})"));
        }
        if advertised.is_some_and(|value| {
            let essence = value.split_once(';').map_or(value, |(kind, _)| kind);
            normalize(&essence.trim().to_ascii_lowercase()) != mime
        }) {
            return Err(format!("MIME type does not match file contents ({mime})"));
        }
        Ok(Self {
            format,
            bytes: Arc::new(bytes),
            label,
        })
    }
}

fn normalize(mime: &str) -> &str {
    match mime {
        "image/jpg" | "image/pjpeg" => "image/jpeg",
        "image/x-png" => "image/png",
        "audio/vnd.wave" | "audio/x-wav" | "audio/wave" => "audio/wav",
        "audio/mp3" | "audio/x-mp3" => "audio/mpeg",
        "audio/x-flac" => "audio/flac",
        "audio/x-m4a" => "audio/mp4",
        other => other,
    }
}

fn digest(bytes: &[u8]) -> [u8; 32] {
    Sha256::digest(bytes).into()
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Media {
    pub number: u64,
    pub digest: [u8; 32],
    pub route: Option<[u8; 32]>,
    pub call_id: Option<String>,
    pub path: std::path::PathBuf,
    pub media_type: String,
    pub label: String,
    pub byte_len: usize,
}

impl Media {
    pub(super) fn base64_len(&self) -> usize {
        self.byte_len.div_ceil(3).saturating_mul(4)
    }

    pub fn base64(&self) -> std::io::Result<String> {
        use base64::{Engine as _, engine::general_purpose::STANDARD};
        crate::persist::open(&self.path)
            .and_then(|file| crate::persist::read_to(&file, MAX_MEDIA_BYTES as u64))
            .and_then(|bytes| {
                if digest(&bytes) != self.digest {
                    return Err(std::io::Error::other("saved media has changed"));
                }
                Ok(STANDARD.encode(bytes))
            })
            .map_err(|error| {
                std::io::Error::other(format!(
                    "cannot load media {}: {error}",
                    self.path.display()
                ))
            })
    }
}
