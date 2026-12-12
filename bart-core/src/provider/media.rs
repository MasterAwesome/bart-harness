use super::{Model, Protocol, Provider};
use crate::history::{Content, Media, Message};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sha2::{Digest as _, Sha256};
use std::borrow::Cow;

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Capability {
    Image,
    Audio,
    Video,
    Pdf,
    Document,
    ImageOutput,
    AudioOutput,
    VideoOutput,
}

impl Capability {
    pub const INPUTS: [Self; 5] = [
        Self::Image,
        Self::Audio,
        Self::Video,
        Self::Pdf,
        Self::Document,
    ];

    pub fn label(self) -> &'static str {
        match self {
            Self::Image => "Image input",
            Self::Audio => "Audio input",
            Self::Video => "Video input",
            Self::Pdf => "PDF input",
            Self::Document => "Document input",
            Self::ImageOutput => "Image output",
            Self::AudioOutput => "Audio output",
            Self::VideoOutput => "Video output",
        }
    }

    pub fn input(mime: &str) -> Self {
        match mime.split('/').next() {
            Some("image") => Self::Image,
            Some("audio") => Self::Audio,
            Some("video") => Self::Video,
            _ if mime == "application/pdf" => Self::Pdf,
            _ => Self::Document,
        }
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Modalities {
    known: u16,
    supported: u16,
    image_blocks: bool,
}

impl Modalities {
    pub(crate) fn require_input(self, mime: &str) -> Result<(), String> {
        let kind = Capability::input(mime);
        self.require(kind)?;
        if self.image_blocks
            && kind == Capability::Image
            && !matches!(
                mime,
                "image/png" | "image/jpeg" | "image/webp" | "image/gif"
            )
        {
            return Err(format!(
                "{mime} is unsupported on this route. Use PNG, JPEG, WebP or GIF."
            ));
        }
        Ok(())
    }

    pub fn set(&mut self, key: Capability, value: bool) {
        let bit = 1 << key as u8;
        self.known |= bit;
        self.supported = (self.supported & !bit) | if value { bit } else { 0 };
    }

    pub fn get(self, key: Capability) -> Option<bool> {
        let bit = 1 << key as u8;
        (self.known & bit != 0).then_some(self.supported & bit != 0)
    }

    pub(crate) fn vision() -> Self {
        let mut value = Self::default();
        value.set(Capability::Image, true);
        value
    }

    pub(super) fn parse(input: Option<&Value>, output: Option<&Value>) -> Self {
        use Capability::*;
        let mut result = Self::default();
        'lists: for (list, image, audio, video) in [
            (input, Image, Audio, Video),
            (output, ImageOutput, AudioOutput, VideoOutput),
        ] {
            let Some(items) = list.and_then(Value::as_array) else {
                continue;
            };
            let mut modes = Self::default();
            let mut recognized = false;
            for item in items {
                let Some(kind) = item.as_str().or_else(|| item.get("type")?.as_str()) else {
                    continue 'lists;
                };
                let is = |name| kind.eq_ignore_ascii_case(name);
                if is("image") {
                    modes.set(image, true);
                } else if is("audio") || (audio == AudioOutput && is("speech")) {
                    modes.set(audio, true);
                } else if is("video") {
                    modes.set(video, true);
                } else if is("file") || is("document") {
                    modes.set(Document, true);
                    modes.set(Pdf, true);
                } else if is("pdf") {
                    modes.set(Pdf, true);
                } else if !is("text") && !is("speech") {
                    continue;
                }
                recognized = true;
            }
            if recognized {
                for key in [image, audio, video] {
                    result.set(key, modes.get(key) == Some(true));
                }
                if image == Image {
                    result.set(Pdf, modes.get(Pdf) == Some(true));
                    result.set(Document, modes.get(Document) == Some(true));
                }
            }
        }
        result
    }

    pub fn require(self, cap: Capability) -> Result<(), String> {
        match self.get(cap) {
            Some(true) => Ok(()),
            Some(false) => Err(format!(
                "{} is disabled or unsupported by this model",
                cap.label()
            )),
            None => Err(format!(
                "{} is unknown. Configure /settings → {}",
                cap.label(),
                cap.label()
            )),
        }
    }

    pub fn any_input(self) -> bool {
        [
            Capability::Image,
            Capability::Audio,
            Capability::Video,
            Capability::Pdf,
            Capability::Document,
        ]
        .iter()
        .any(|&key| self.get(key) == Some(true))
    }
}

impl Provider {
    pub fn media_scope(&self) -> String {
        format!(
            "{:?} {}",
            self.protocol(),
            self.endpoint().map_or(self.name(), reqwest::Url::as_str)
        )
    }

    pub(crate) fn media_route(&self, model: &str) -> [u8; 32] {
        Sha256::digest(format!(
            "{}\0{}\0{}",
            self.name(),
            self.media_scope(),
            model
        ))
        .into()
    }

    pub fn detected(&self, model: Option<&Model>) -> Modalities {
        use Capability::*;
        let mut modes = model.map_or_else(Modalities::default, |model| model.media);
        let protocol = self.protocol();
        modes.image_blocks = matches!(protocol, Protocol::Messages | Protocol::Claude);
        let unsupported: &[_] = match protocol {
            Protocol::Claude => &[Audio, Video, Pdf, Document],
            Protocol::Messages => &[Audio, Video, Document],
            Protocol::Gemini | Protocol::Chat => &[Document],
            Protocol::Responses => &[],
        };
        for &key in unsupported {
            modes.set(key, false);
        }
        modes
    }
}

pub(super) fn project<'a>(request: &'a super::Request) -> Cow<'a, [Message]> {
    let mut history = Cow::Borrowed(request.history);
    let route = request.provider.media_route(request.model);
    for (index, message) in request.history.iter().enumerate() {
        match message {
            Message::Media(file)
                if file.route.is_some_and(|origin| origin != route)
                    || request.modalities.require_input(&file.media_type).is_err() =>
            {
                history.to_mut()[index] = Message::Instruction(
                    bart!(
                        Media,
                        "media[{}] omitted; {} unavailable on this route",
                        file.number,
                        file.media_type
                    )
                    .into(),
                );
            }
            Message::Assistant(assistant)
                if assistant
                    .parts
                    .iter()
                    .any(|p| matches!(p.content, Content::Media(_))) =>
            {
                let mut projected = assistant.clone();
                for part in &mut projected.parts {
                    if let Content::Media(file) = &part.content {
                        part.content = Content::Text(
                            bart!(Media, "saved {} as media[{}]", file.media_type, file.number)
                                .into(),
                        );
                        part.replay = None;
                    }
                }
                history.to_mut()[index] = Message::Assistant(projected);
            }
            _ => {}
        }
    }
    ordered(history, true)
}

pub(super) fn ordered(history: Cow<'_, [Message]>, labels: bool) -> Cow<'_, [Message]> {
    if !history
        .windows(2)
        .any(|pair| matches!(pair, [Message::User(_), Message::Media(_)]))
    {
        return history;
    }
    let mut ordered = Vec::with_capacity(history.len());
    let mut messages = history.iter().peekable();
    while let Some(message) = messages.next() {
        let Message::User(text) = message else {
            ordered.push(message.clone());
            continue;
        };
        let mut rest = text.as_ref();
        while let Some(Message::Media(file)) = messages.peek() {
            if file.call_id.is_some() || file.label.is_empty() {
                break;
            }
            let Some((before, after)) = rest.split_once(&file.label) else {
                break;
            };
            let before = if labels {
                &rest[..rest.len() - after.len()]
            } else {
                before
            };
            if !before.is_empty() {
                ordered.push(Message::User(before.to_owned().into()));
            }
            let mut attachment = file.clone();
            attachment.label.clear();
            ordered.push(Message::Media(attachment));
            rest = after;
            messages.next();
        }
        if !rest.is_empty() {
            ordered.push(Message::User(rest.to_owned().into()));
        }
    }
    Cow::Owned(ordered)
}

fn filename(file: &Media) -> std::io::Result<&str> {
    file.path
        .file_name()
        .and_then(|name| name.to_str())
        .ok_or_else(|| std::io::Error::other("invalid attachment filename"))
}

pub(super) fn chat_part(file: &Media) -> std::io::Result<Value> {
    Ok(match Capability::input(&file.media_type) {
        Capability::Image => json!({"type":"image_url","image_url":{"url":file.url()?}}),
        Capability::Video => json!({"type":"video_url","video_url":{"url":file.url()?}}),
        Capability::Audio => {
            let format = file
                .path
                .extension()
                .and_then(|s| s.to_str())
                .ok_or_else(|| std::io::Error::other("missing audio format"))?;
            json!({"type": "input_audio", "input_audio": {"data": file.base64()?, "format": format}})
        }
        _ => json!({"type":"file","file":{"filename":filename(file)?,"file_data":file.url()?}}),
    })
}

pub(super) fn responses_part(file: &Media, provider: &Provider) -> std::io::Result<Value> {
    Ok(match Capability::input(&file.media_type) {
        Capability::Image => json!({"type":"input_image","image_url":file.url()?}),
        Capability::Audio if provider.openrouter() => chat_part(file)?,
        Capability::Audio => json!({"type":"input_audio","audio_url":file.url()?}),
        Capability::Video => json!({"type":"input_video","video_url":file.url()?}),
        _ => json!({"type":"input_file","filename":filename(file)?,"file_data":file.url()?}),
    })
}

impl Provider {
    pub(super) fn openrouter(&self) -> bool {
        self.endpoint()
            .is_some_and(|url| super::at(url, "openrouter.ai", "/api/v1"))
    }
}
