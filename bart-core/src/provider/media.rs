use super::{Error, Generation, Model, Protocol, Provider, generate::Routes};
use crate::history::{Content, InlineMedia, Media, Message};
use base64::{Engine as _, engine::general_purpose::STANDARD};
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
    TextOutput,
    FunctionCalling,
}

impl Capability {
    pub const INPUTS: [Self; 5] = [
        Self::Image,
        Self::Audio,
        Self::Video,
        Self::Pdf,
        Self::Document,
    ];

    pub const CONTROLS: [Self; 2] = [Self::FunctionCalling, Self::TextOutput];

    pub const MEDIA: [Self; 8] = [
        Self::Image,
        Self::Audio,
        Self::Video,
        Self::Pdf,
        Self::Document,
        Self::ImageOutput,
        Self::AudioOutput,
        Self::VideoOutput,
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
            Self::TextOutput => "Text output",
            Self::FunctionCalling => "Function calling",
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
    pub(super) routes: Routes,
    pub(crate) turn_output: Option<Generation>,
}

impl Modalities {
    #[must_use]
    pub fn with_defaults(mut self) -> Self {
        for key in [
            Capability::Image,
            Capability::FunctionCalling,
            Capability::TextOutput,
        ] {
            if self.get(key).is_none() {
                self.set(key, true);
            }
        }
        self
    }

    #[must_use]
    pub fn functions(self) -> bool {
        self.get(Capability::FunctionCalling) != Some(false)
    }

    pub(super) fn mixed(self) -> bool {
        self.get(Capability::TextOutput) != Some(false)
    }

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

    fn parse(input: Option<&Value>, output: Option<&Value>) -> Self {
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
                } else if is("text") {
                    modes.set(TextOutput, true);
                } else if !is("speech") {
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
                } else {
                    result.set(TextOutput, modes.get(TextOutput) == Some(true));
                }
            }
        }
        result
    }

    pub(super) fn from_catalog(row: &Value) -> Self {
        use Capability::{
            Audio, AudioOutput, Document, FunctionCalling, Image, ImageOutput, Pdf, TextOutput,
            Video, VideoOutput,
        };
        let field = |name: &str, camel: &str| {
            row.get(name)
                .filter(|v| v.is_array())
                .or_else(|| row.get(camel).filter(|v| v.is_array()))
                .or_else(|| row["architecture"].get(name))
        };
        let output = field("output_modalities", "outputModalities");
        let mut modes = Self::parse(field("input_modalities", "inputModalities"), output);
        if let Some(params) = row["supported_parameters"].as_array()
            && !params.is_empty()
            && params.iter().all(Value::is_string)
        {
            modes.set(FunctionCalling, params.iter().any(|param| param == "tools"));
        }
        let flags = &row["capabilities"];
        for (key, name) in [
            (Image, "image_input"),
            (Audio, "audio_input"),
            (Video, "video_input"),
            (Pdf, "pdf_input"),
            (Document, "document_input"),
            (ImageOutput, "image_output"),
            (AudioOutput, "audio_output"),
            (VideoOutput, "video_output"),
            (TextOutput, "text_output"),
            (FunctionCalling, "function_calling"),
        ] {
            if let Some(value) = flags[name]["supported"].as_bool() {
                modes.set(key, value);
            }
        }
        modes.routes = Routes::advertised(&row["endpoints"]);
        for kind in Generation::ALL {
            if modes.get(kind.capability()).is_none() && modes.routes.dedicated(kind) {
                modes.set(kind.capability(), true);
            }
        }
        modes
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
        Capability::INPUTS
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

pub(super) fn project(request: &super::Request) -> std::sync::Arc<Vec<Message>> {
    let mut history = Cow::Borrowed(&request.history[..]);
    let route = std::cell::LazyCell::new(|| request.provider.media_route(request.model));
    for (index, message) in request.history.iter().enumerate() {
        match message {
            Message::Media(file)
                if file.route.is_some_and(|origin| origin != *route)
                    || request.modalities.require_input(&file.media_type).is_err() =>
            {
                history.to_mut()[index] = Message::Instruction(
                    format!(r#"<media ref="bart.media[{}]" type="{}" shown="false">unavailable on this route</media>"#,file.number, crate::xml::attr(&file.media_type))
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
                        if request.provider.protocol() == Protocol::Gemini
                            && request.same_model(assistant)
                            && file.route == Some(*route)
                            && request.modalities.require_input(&file.media_type).is_ok()
                            && part.replay.is_some()
                        {
                            continue;
                        }
                        part.content = Content::Text(
                            format!(
                                r#"<media ref="bart.media[{}]" type="{}"/>"#,
                                file.number,
                                crate::xml::attr(&file.media_type)
                            )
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
    match ordered(history, true) {
        Cow::Borrowed(_) => request.history.snapshot(),
        Cow::Owned(messages) => std::sync::Arc::new(messages),
    }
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

pub(super) fn message(role: &str, field: &str, parts: Vec<Value>) -> Value {
    let mut message = json!({"role": role});
    message[field] = Value::Array(parts);
    message
}

pub(super) fn append(messages: &mut Vec<Value>, role: &str, field: &str, part: Value) {
    if let Some(last) = messages.last_mut()
        && last["role"] == role
        && let Some(parts) = last[field].as_array_mut()
    {
        parts.push(part);
    } else {
        messages.push(message(role, field, vec![part]));
    }
}

pub(super) struct Input<'a> {
    pub(super) mime: &'a str,
    pub(super) name: &'a str,
    pub(super) data: String,
}

impl<'a> Input<'a> {
    pub(super) fn saved(file: &'a Media) -> std::io::Result<Self> {
        let name = file
            .path
            .file_name()
            .and_then(|n| n.to_str())
            .ok_or_else(|| std::io::Error::other("invalid attachment filename"))?;
        Ok(Self {
            name,
            mime: &file.media_type,
            data: file.base64()?,
        })
    }

    fn url(mut self) -> String {
        let prefix = format!("data:{};base64,", self.mime);
        self.data.reserve_exact(prefix.len());
        self.data.insert_str(0, &prefix);
        self.data
    }

    pub(super) fn chat(self, image_detail: super::ImageDetail) -> std::io::Result<Value> {
        let key = match Capability::input(self.mime) {
            Capability::Image => "image_url",
            Capability::Video => "video_url",
            Capability::Audio => {
                let (_, format) = self
                    .name
                    .rsplit_once('.')
                    .ok_or_else(|| std::io::Error::other("missing audio format"))?;
                let mut part = json!({"type": "input_audio", "input_audio": {"format": format}});
                part["input_audio"]["data"] = self.data.into();
                return Ok(part);
            }
            _ => {
                let mut part = json!({"type": "file", "file": {"filename": self.name}});
                part["file"]["file_data"] = self.url().into();
                return Ok(part);
            }
        };
        let mut part = json!({"type": key});
        part[key]["url"] = self.url().into();
        if key == "image_url" && image_detail != super::ImageDetail::Omit {
            part[key]["detail"] = "high".into();
        }
        Ok(part)
    }

    pub(super) fn responses(self, image_detail: super::ImageDetail) -> Value {
        let (kind, key) = match Capability::input(self.mime) {
            Capability::Image => ("input_image", "image_url"),
            Capability::Audio => ("input_audio", "audio_url"),
            Capability::Video => ("input_video", "video_url"),
            _ => ("input_file", "file_data"),
        };
        let mut part = json!({"type": kind});
        if kind == "input_file" {
            part["filename"] = self.name.into();
        }
        if kind == "input_image"
            && let Some(detail) = image_detail.wire()
        {
            part["detail"] = detail.into();
        }
        part[key] = self.url().into();
        part
    }

    pub(super) fn content(self) -> Value {
        let mut part = json!({"inlineData": {"mimeType": self.mime}});
        part["inlineData"]["data"] = self.data.into();
        part
    }
}

#[derive(Deserialize)]
pub(super) struct Attachment<'a> {
    #[serde(
        borrow,
        rename = "inlineData",
        alias = "inline_data",
        alias = "image_url",
        alias = "imageUrl",
        alias = "video_url",
        alias = "videoUrl",
        alias = "output_video"
    )]
    nested: Option<Payload<'a>>,
    #[serde(borrow, flatten)]
    direct: Payload<'a>,
}

#[derive(Deserialize)]
struct Payload<'a> {
    #[serde(default, borrow, alias = "url", alias = "result", alias = "b64_json")]
    data: Cow<'a, str>,
    #[serde(default, borrow, alias = "mimeType", alias = "mime_type")]
    mime: Cow<'a, str>,
}

impl Attachment<'_> {
    pub(super) fn file(self, kind: Generation) -> Result<InlineMedia, Error> {
        self.decode()?
            .filter(|file| kind.accepts(file))
            .ok_or_else(|| Error::Invalid(format!("expected generated {}", kind.name())))
    }

    fn decode(self) -> Result<Option<InlineMedia>, Error> {
        let Payload {
            data: encoded,
            mime,
        } = self.nested.unwrap_or(self.direct);
        if encoded.is_empty() || encoded.starts_with("http://") || encoded.starts_with("https://") {
            return Ok(None);
        }
        let data = encoded
            .split_once(";base64,")
            .map_or(encoded.as_ref(), |(_, s)| s);
        let mut fields = mime.split(';').map(str::trim);
        let format = fields.next().unwrap_or_default();
        let is_pcm = ["audio/l16", "audio/pcm", "audio/pcm16", "audio/pcm16le"]
            .iter()
            .any(|mime| format.eq_ignore_ascii_case(mime));
        let limit = if is_pcm {
            crate::history::MAX_MEDIA_BYTES - 44
        } else {
            crate::history::MAX_MEDIA_BYTES
        };
        check_length(data, limit)?;
        let mut bytes = STANDARD
            .decode(data)
            .map_err(|_| Error::Invalid("invalid generated media base64".into()))?;
        if is_pcm {
            let rate = fields
                .filter_map(|field| field.split_once('='))
                .find(|(name, _)| name.eq_ignore_ascii_case("rate"))
                .and_then(|(_, value)| value.parse().ok())
                .unwrap_or(24_000);
            bytes = wave(bytes, rate)?;
        }
        let file = InlineMedia::new(bytes, None, String::new()).map_err(Error::Invalid)?;
        if Generation::from_mime(file.media_type()).is_none() {
            return Err(Error::Invalid("unexpected generated file type".into()));
        }
        Ok(Some(file))
    }
}

pub(super) fn check_length(data: &str, remaining: usize) -> Result<(), Error> {
    if data.len() > remaining.div_ceil(3) * 4 {
        return Err(Error::Limit("media exceeds 32 MiB".into()));
    }
    Ok(())
}

pub(super) fn inline(part: &Value) -> Result<Option<InlineMedia>, Error> {
    Attachment::deserialize(part)
        .map_err(|error| Error::Invalid(format!("invalid generated media: {error}")))?
        .decode()
}

fn wave(pcm: Vec<u8>, rate: u32) -> Result<Vec<u8>, Error> {
    let size = u32::try_from(pcm.len()).map_err(|_| Error::Limit("audio too large".into()))?;
    if size == 0 || !size.is_multiple_of(2) || !(8_000..=192_000).contains(&rate) {
        return Err(Error::Invalid("invalid mono PCM16 recording".into()));
    }
    let riff_size = size
        .checked_add(36)
        .ok_or_else(|| Error::Limit("audio too large".into()))?;
    let mut bytes = Vec::with_capacity(44 + pcm.len());
    bytes.extend(b"RIFF");
    bytes.extend(riff_size.to_le_bytes());
    bytes.extend(b"WAVEfmt \x10\0\0\0\x01\0\x01\0");
    bytes.extend(rate.to_le_bytes());
    bytes.extend((rate * 2).to_le_bytes());
    bytes.extend(b"\x02\0\x10\0data");
    bytes.extend(size.to_le_bytes());
    bytes.extend(pcm);
    Ok(bytes)
}

pub(super) fn append_pcm(pcm: &mut Vec<u8>, data: &str) -> Result<(), Error> {
    check_length(
        data,
        crate::history::MAX_MEDIA_BYTES.saturating_sub(pcm.len() + 44),
    )?;
    STANDARD
        .decode_vec(data, pcm)
        .map_err(|_| Error::Invalid("invalid audio chunk".into()))?;
    if pcm.len() + 44 > crate::history::MAX_MEDIA_BYTES {
        return Err(Error::Limit("audio recording exceeds 32 MiB".into()));
    }
    Ok(())
}

pub(super) fn audio(pcm: Vec<u8>) -> Result<InlineMedia, Error> {
    InlineMedia::new(wave(pcm, 24_000)?, None, String::new()).map_err(Error::Invalid)
}
