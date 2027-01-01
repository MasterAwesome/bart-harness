use std::{collections::HashMap, sync::Mutex};

use reqwest::StatusCode;
use serde_json::Value;

use super::{Capability, HttpProtocol, ImageDetail, Request, error::context_overflow};
use crate::history::Message;

const MAX_PROFILES: usize = 4096;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, PartialOrd, Ord)]
pub(super) enum MediaResolution {
    Omit,
    Global,
    #[default]
    PerPart,
}

impl MediaResolution {
    const fn downgrade(self) -> Option<Self> {
        match self {
            Self::PerPart => Some(Self::Global),
            Self::Global => Some(Self::Omit),
            Self::Omit => None,
        }
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(super) struct Sent {
    pub(super) verbosity: bool,
    pub(super) image_detail: Option<ImageDetail>,
    pub(super) media_resolution: Option<MediaResolution>,
}

impl Sent {
    pub(super) fn responses(request: &Request, history: &[Message]) -> Self {
        Self {
            verbosity: request.verbosity.is_some(),
            image_detail: Self::detail(request.image_detail, history),
            media_resolution: None,
        }
    }

    pub(super) fn detail(detail: ImageDetail, history: &[Message]) -> Option<ImageDetail> {
        (detail != ImageDetail::Omit && history.iter().any(|message| {
            matches!(message, Message::Media(media) if Capability::input(&media.media_type) == Capability::Image)
        })).then_some(detail)
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(super) struct Profile {
    verbosity_unsupported: bool,
    max_image_detail: Option<ImageDetail>,
    media_resolution: Option<MediaResolution>,
}

impl Profile {
    pub(super) fn apply<'a>(self, request: &Request<'a>) -> Request<'a> {
        Request {
            verbosity: self.verbosity(request.verbosity),
            image_detail: self.image_detail(request.image_detail),
            ..*request
        }
    }

    fn verbosity(self, requested: Option<&str>) -> Option<&str> {
        (!self.verbosity_unsupported).then_some(requested).flatten()
    }

    fn image_detail(self, requested: ImageDetail) -> ImageDetail {
        self.max_image_detail
            .map_or(requested, |limit| requested.min(limit))
    }

    pub(super) fn media_resolution(self) -> MediaResolution {
        self.media_resolution.unwrap_or(MediaResolution::PerPart)
    }

    pub(super) fn merge(self, other: Self) -> Self {
        fn lower<T: Ord>(a: Option<T>, b: Option<T>) -> Option<T> {
            match (a, b) {
                (Some(a), Some(b)) => Some(a.min(b)),
                (value, None) | (None, value) => value,
            }
        }
        Self {
            verbosity_unsupported: self.verbosity_unsupported || other.verbosity_unsupported,
            max_image_detail: lower(self.max_image_detail, other.max_image_detail),
            media_resolution: lower(self.media_resolution, other.media_resolution),
        }
    }
}

type EndpointKey = (HttpProtocol, String);

#[derive(Default)]
pub(super) struct Profiles(Mutex<HashMap<EndpointKey, HashMap<String, Profile>>>);

impl Profiles {
    pub(super) fn profile(&self, protocol: HttpProtocol, endpoint: &str, model: &str) -> Profile {
        let profiles = self
            .0
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        profiles
            .get(&(protocol, endpoint.to_owned()))
            .and_then(|models| models.get(model))
            .copied()
            .unwrap_or_default()
    }
}

pub(super) fn downgrade(status: StatusCode, body: Option<&[u8]>, sent: Sent) -> Option<Profile> {
    if !matches!(
        status,
        StatusCode::BAD_REQUEST | StatusCode::UNPROCESSABLE_ENTITY
    ) || (!sent.verbosity && sent.image_detail.is_none() && sent.media_resolution.is_none())
    {
        return None;
    }
    let bytes = body?;
    let signals = Signals::parse(bytes);
    if signals.excluded() {
        return None;
    }
    let drop_verbosity = sent.verbosity && signals.rejects_verbosity();
    let next_detail = sent
        .image_detail
        .filter(|&detail| signals.rejects_image_detail(detail))
        .and_then(ImageDetail::downgrade);
    let next_media = sent
        .media_resolution
        .filter(|_| signals.rejects_media_resolution())
        .and_then(MediaResolution::downgrade);
    if !drop_verbosity && next_detail.is_none() && next_media.is_none() {
        return None;
    }
    Some(Profile {
        verbosity_unsupported: drop_verbosity,
        max_image_detail: next_detail,
        media_resolution: next_media,
    })
}

impl Profiles {
    pub(super) fn confirm(
        &self,
        protocol: HttpProtocol,
        endpoint: &str,
        model: &str,
        learned: Profile,
    ) {
        if learned == Profile::default() {
            return;
        }
        let key = (protocol, endpoint.to_owned());
        let mut profiles = self
            .0
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let known = profiles
            .get(&key)
            .is_some_and(|models| models.contains_key(model));
        let total: usize = profiles.values().map(HashMap::len).sum();
        if !known && total >= MAX_PROFILES {
            profiles.clear();
        }
        let entry = profiles
            .entry(key)
            .or_default()
            .entry(model.to_owned())
            .or_default();
        *entry = entry.merge(learned);
    }
}

#[derive(Default)]
struct Signals {
    codes: Vec<String>,
    params: Vec<String>,
    texts: Vec<String>,
}

const AUTH_CODES: [&str; 4] = [
    "api_key_invalid",
    "authentication_error",
    "permission_denied",
    "permission_error",
];

const CONTENT_POLICY_CODES: [&str; 12] = [
    "content_filter",
    "content_moderation",
    "content_policy_violation",
    "image_content_policy_violation",
    "responsibleaipolicyviolation",
    "moderation_blocked",
    "cyber_policy",
    "safety",
    "prohibited_content",
    "blocklist",
    "image_safety",
    "content_blocked",
];

const SCHEMA_REJECTION_CODES: &[&str] = &[
    "unsupported_parameter",
    "unknown_parameter",
    "unsupported_value",
    "invalid_value",
    "extra_forbidden",
    "literal_error",
    "enum",
];

const SCHEMA_REJECTION_PHRASES: &[&str] = &[
    "unknown name",
    "unknown field",
    "unknown parameter",
    "unrecognized",
    "unsupported parameter",
    "unsupported value",
    "invalid value",
    "invalid parameter",
    "invalid field",
    "invalid json payload",
    "not supported",
    "does not support",
    "only supports",
    "extra inputs are not permitted",
    "unexpected keyword",
    "unexpected field",
    "unexpected parameter",
    "no such field",
    "must be one of",
    "expected one of",
    "is not one of",
    "input should be",
    "not a valid value",
    "not a valid enum",
    "not a valid option",
    "not a valid choice",
    "not allowed",
    "not permitted",
    "invalid enum",
    "supported values are",
    "cannot find field",
];

impl Signals {
    fn parse(bytes: &[u8]) -> Self {
        let mut signals = Self::default();
        if let Ok(value) = serde_json::from_slice::<Value>(bytes) {
            signals.collect(&value, 0);
        } else if let Ok(text) = std::str::from_utf8(bytes) {
            signals.push_text(text);
        }
        signals
    }

    fn collect(&mut self, value: &Value, depth: u8) {
        if depth > 2 {
            return;
        }
        let root = value
            .as_array()
            .and_then(|rows| rows.first())
            .unwrap_or(value);
        let error = &root["error"];
        let inner = &error["innererror"];
        let metadata = &error["metadata"];

        for code in [
            &root["code"],
            &root["error_type"],
            &error["code"],
            &error["type"],
            &error["status"],
            &error["error_type"],
            &inner["code"],
            &metadata["error_type"],
        ] {
            if let Some(code) = code.as_str() {
                self.push_code(code);
            }
        }

        for param in [&error["param"], &root["param"]] {
            if let Some(param) = param.as_str() {
                self.push_param(param);
            }
        }

        if let Some(details) = error["details"].as_array() {
            for detail in details {
                if let Some(reason) = detail["reason"].as_str() {
                    self.push_code(reason);
                }
                if let Some(violations) = detail["fieldViolations"].as_array() {
                    for violation in violations {
                        if let Some(field) = violation["field"].as_str() {
                            self.push_param(field);
                        }
                        if let Some(description) = violation["description"].as_str() {
                            self.push_text(description);
                        }
                    }
                }
            }
        }

        if let Some(items) = root["detail"].as_array() {
            for item in items {
                if let Some(kind) = item["type"].as_str() {
                    self.push_code(kind);
                }
                if let Some(msg) = item["msg"].as_str() {
                    self.push_text(msg);
                }
                if let Some(loc) = item["loc"].as_array() {
                    let path = loc
                        .iter()
                        .filter_map(|segment| {
                            segment
                                .as_str()
                                .map(str::to_owned)
                                .or_else(|| segment.as_i64().map(|n| n.to_string()))
                        })
                        .collect::<Vec<_>>()
                        .join(".");
                    if !path.is_empty() {
                        self.push_param(&path);
                    }
                }
            }
        } else if let Some(detail) = root["detail"].as_str() {
            self.push_text(detail);
        }

        if let Some(errors) = root["errors"].as_array() {
            for item in errors {
                if let Some(message) = item["message"].as_str() {
                    self.push_text(message);
                }
            }
        }

        for text in [
            &error["message"],
            &inner["message"],
            &root["message"],
            error,
        ] {
            if let Some(text) = text.as_str() {
                self.push_text(text);
            }
        }

        if let Some(raw) = metadata["raw"].as_str() {
            if let Ok(nested) = serde_json::from_str::<Value>(raw) {
                self.collect(&nested, depth + 1);
            } else {
                self.push_text(raw);
            }
        }
    }

    fn push_code(&mut self, value: &str) {
        let normalized = value.trim().to_ascii_lowercase();
        if !normalized.is_empty() {
            self.codes.push(normalized);
        }
    }

    fn push_param(&mut self, value: &str) {
        let normalized = value.trim().to_ascii_lowercase();
        if !normalized.is_empty() {
            self.params.push(normalized);
        }
    }

    fn push_text(&mut self, value: &str) {
        let normalized = value.trim().to_ascii_lowercase();
        if !normalized.is_empty() {
            self.texts.push(normalized);
        }
    }

    fn excluded(&self) -> bool {
        if self.codes.iter().any(|code| {
            AUTH_CODES.contains(&code.as_str()) || CONTENT_POLICY_CODES.contains(&code.as_str())
        }) {
            return true;
        }
        if self
            .texts
            .iter()
            .any(|text| text.contains("incorrect api key provided"))
        {
            return true;
        }
        if self.codes.iter().any(|code| context_overflow(code, "")) {
            return true;
        }
        self.texts.iter().any(|text| {
            self.codes.iter().any(|code| context_overflow(code, text)) || context_overflow("", text)
        })
    }

    fn is_schema_rejection(&self) -> bool {
        self.codes
            .iter()
            .any(|code| SCHEMA_REJECTION_CODES.contains(&code.as_str()))
            || self.texts.iter().any(|text| {
                SCHEMA_REJECTION_PHRASES
                    .iter()
                    .any(|phrase| text.contains(phrase))
            })
    }

    fn rejects_verbosity(&self) -> bool {
        if !self.params.is_empty() {
            return self.params.iter().any(|param| {
                matches!(
                    param.as_str(),
                    "verbosity" | "text.verbosity" | "body.text.verbosity" | "text" | "body.text"
                )
            });
        }
        self.is_schema_rejection()
            && self.texts.iter().any(|text| {
                has_word(text, "verbosity")
                    || text.contains("parameter: 'text'")
                    || text.contains("parameter: \"text\"")
            })
    }

    fn rejects_image_detail(&self, sent: ImageDetail) -> bool {
        if !self.params.is_empty() {
            return self
                .params
                .iter()
                .any(|param| param == "detail" || param.ends_with(".detail"));
        }
        self.is_schema_rejection()
            && self.texts.iter().any(|text| {
                has_word(text, "detail")
                    || has_word(text, "image_detail")
                    || (sent == ImageDetail::Original
                        && (text.contains("'original'") || text.contains("\"original\"")))
            })
    }

    fn rejects_media_resolution(&self) -> bool {
        let mentions =
            |text: &String| text.contains("mediaresolution") || text.contains("media_resolution");
        self.params.iter().any(mentions)
            || (self.is_schema_rejection()
                && self
                    .texts
                    .iter()
                    .any(|text| mentions(text) || text.contains("media resolution")))
    }
}

fn has_word(haystack: &str, needle: &str) -> bool {
    let bytes = haystack.as_bytes();
    let is_word = |byte: u8| byte.is_ascii_alphanumeric() || byte == b'_';
    let mut start = 0;
    while let Some(offset) = haystack[start..].find(needle) {
        let at = start + offset;
        let end = at + needle.len();
        let left_ok = at == 0 || !is_word(bytes[at - 1]);
        let right_ok = end == bytes.len() || !is_word(bytes[end]);
        if left_ok && right_ok {
            return true;
        }
        start = at + haystack[at..].chars().next().map_or(1, char::len_utf8);
    }
    false
}

#[cfg(test)]
mod tests {
    use super::*;

    fn retry_success(
        profiles: &Profiles,
        protocol: HttpProtocol,
        endpoint: &str,
        model: &str,
        status: StatusCode,
        body: Option<&[u8]>,
        sent: Sent,
    ) -> Option<Profile> {
        let before = profiles.profile(protocol, endpoint, model);
        let learned = downgrade(status, body, sent)?;
        assert_eq!(profiles.profile(protocol, endpoint, model), before);
        profiles.confirm(protocol, endpoint, model, learned);
        Some(learned)
    }

    #[test]
    fn openai_verbosity_and_detail_rejections_downgrade_and_cache() {
        let profiles = Profiles::default();
        let endpoint = "https://negotiate-openai.invalid/v1";
        let model = "legacy-responses";

        let verbosity_err = br#"{"error":{"message":"Unsupported value: 'low' is not supported with this model. Supported values are: 'medium'.","type":"invalid_request_error","param":"text.verbosity","code":"unsupported_value"}}"#;
        assert!(
            retry_success(
                &profiles,
                HttpProtocol::Responses,
                endpoint,
                model,
                StatusCode::BAD_REQUEST,
                Some(verbosity_err),
                Sent {
                    verbosity: true,
                    image_detail: None,
                    media_resolution: None,
                },
            )
            .is_some()
        );
        assert_eq!(
            profiles
                .profile(HttpProtocol::Responses, endpoint, model)
                .verbosity(Some("low")),
            None
        );
        assert_eq!(
            profiles.profile(HttpProtocol::Chat, endpoint, model),
            Profile::default()
        );
        assert!(
            retry_success(
                &profiles,
                HttpProtocol::Responses,
                endpoint,
                model,
                StatusCode::BAD_REQUEST,
                Some(verbosity_err),
                Sent {
                    verbosity: false,
                    image_detail: None,
                    media_resolution: None,
                },
            )
            .is_none()
        );

        let original_err = br#"{"error":{"message":"Invalid value: 'original'. Supported values are: 'low', 'high', 'auto'.","type":"invalid_request_error","param":"input[0].content[1].detail","code":"invalid_value"}}"#;
        assert!(
            retry_success(
                &profiles,
                HttpProtocol::Responses,
                endpoint,
                model,
                StatusCode::BAD_REQUEST,
                Some(original_err),
                Sent {
                    verbosity: false,
                    image_detail: Some(ImageDetail::Original),
                    media_resolution: None,
                },
            )
            .is_some()
        );
        assert_eq!(
            profiles
                .profile(HttpProtocol::Responses, endpoint, model)
                .image_detail(ImageDetail::Original),
            ImageDetail::High
        );

        let detail_err = br#"{"error":{"message":"Unknown parameter: 'input[0].content[1].detail'.","type":"invalid_request_error","param":"input[0].content[1].detail","code":"unknown_parameter"}}"#;
        assert!(
            retry_success(
                &profiles,
                HttpProtocol::Responses,
                endpoint,
                model,
                StatusCode::BAD_REQUEST,
                Some(detail_err),
                Sent {
                    verbosity: false,
                    image_detail: Some(ImageDetail::High),
                    media_resolution: None,
                },
            )
            .is_some()
        );
        assert_eq!(
            profiles
                .profile(HttpProtocol::Responses, endpoint, model)
                .image_detail(ImageDetail::Original),
            ImageDetail::Omit
        );
        assert_eq!(
            profiles
                .profile(HttpProtocol::Chat, endpoint, model)
                .image_detail(ImageDetail::High),
            ImageDetail::High
        );
    }

    #[test]
    fn openrouter_pydantic_and_top_level_text_rejections_downgrade() {
        let profiles = Profiles::default();
        let openrouter_err = br#"{"error":{"code":400,"message":"Provider returned error","metadata":{"raw":"{\"error\":{\"message\":\"Unsupported parameter: 'text.verbosity'\",\"param\":\"text.verbosity\"}}"}}}"#;
        assert!(
            retry_success(
                &profiles,
                HttpProtocol::Responses,
                "https://negotiate-or.invalid/v1",
                "m1",
                StatusCode::BAD_REQUEST,
                Some(openrouter_err),
                Sent {
                    verbosity: true,
                    image_detail: None,
                    media_resolution: None,
                },
            )
            .is_some()
        );
        assert_eq!(
            profiles
                .profile(
                    HttpProtocol::Responses,
                    "https://negotiate-or.invalid/v1",
                    "m1"
                )
                .verbosity(Some("low")),
            None
        );

        let pydantic_err = br#"{"detail":[{"type":"extra_forbidden","loc":["body","text","verbosity"],"msg":"Extra inputs are not permitted"}]}"#;
        assert!(
            retry_success(
                &profiles,
                HttpProtocol::Responses,
                "https://negotiate-vllm.invalid/v1",
                "m2",
                StatusCode::UNPROCESSABLE_ENTITY,
                Some(pydantic_err),
                Sent {
                    verbosity: true,
                    image_detail: Some(ImageDetail::Original),
                    media_resolution: None,
                },
            )
            .is_some()
        );
        let learned = profiles.profile(
            HttpProtocol::Responses,
            "https://negotiate-vllm.invalid/v1",
            "m2",
        );
        assert_eq!(learned.verbosity(Some("low")), None);
        assert_eq!(
            learned.image_detail(ImageDetail::Original),
            ImageDetail::Original
        );

        let top_level_text_err = br#"{"error":{"message":"Unknown parameter: 'text'.","type":"invalid_request_error","param":"text"}}"#;
        assert!(
            retry_success(
                &profiles,
                HttpProtocol::Responses,
                "https://negotiate-vllm.invalid/v1",
                "m3",
                StatusCode::BAD_REQUEST,
                Some(top_level_text_err),
                Sent {
                    verbosity: true,
                    image_detail: None,
                    media_resolution: None,
                },
            )
            .is_some()
        );
        assert_eq!(
            profiles
                .profile(
                    HttpProtocol::Responses,
                    "https://negotiate-vllm.invalid/v1",
                    "m3"
                )
                .verbosity(Some("low")),
            None
        );

        let flattened_literal_err = br#"{"error":{"message":"detail: Input should be 'auto', 'low' or 'high'","type":"invalid_request_error"}}"#;
        assert!(
            retry_success(
                &profiles,
                HttpProtocol::Responses,
                "https://negotiate-vllm.invalid/v1",
                "m4",
                StatusCode::BAD_REQUEST,
                Some(flattened_literal_err),
                Sent {
                    verbosity: false,
                    image_detail: Some(ImageDetail::Original),
                    media_resolution: None,
                },
            )
            .is_some()
        );
        assert_eq!(
            profiles
                .profile(
                    HttpProtocol::Responses,
                    "https://negotiate-vllm.invalid/v1",
                    "m4"
                )
                .image_detail(ImageDetail::Original),
            ImageDetail::High
        );
    }

    #[test]
    fn gemini_array_and_object_media_resolution_rejections_step_down() {
        let profiles = Profiles::default();
        let endpoint = "https://negotiate-gemini.invalid/v1beta";
        let model = "m-legacy";

        let per_part_err = br#"[{"error":{"code":400,"message":"Invalid JSON payload received. Unknown name \"mediaResolution\" at 'contents[0].parts[0]': Cannot find field.","status":"INVALID_ARGUMENT"}}]"#;
        assert!(
            retry_success(
                &profiles,
                HttpProtocol::Gemini,
                endpoint,
                model,
                StatusCode::BAD_REQUEST,
                Some(per_part_err),
                Sent {
                    verbosity: false,
                    image_detail: None,
                    media_resolution: Some(MediaResolution::PerPart),
                },
            )
            .is_some()
        );
        assert_eq!(
            profiles
                .profile(HttpProtocol::Gemini, endpoint, model)
                .media_resolution(),
            MediaResolution::Global
        );

        let global_err = br#"{"error":{"code":400,"message":"Invalid JSON payload received. Unknown name \"mediaResolution\" at 'generation_config': Cannot find field.","status":"INVALID_ARGUMENT"}}"#;
        assert!(
            retry_success(
                &profiles,
                HttpProtocol::Gemini,
                endpoint,
                model,
                StatusCode::BAD_REQUEST,
                Some(global_err),
                Sent {
                    verbosity: false,
                    image_detail: None,
                    media_resolution: Some(MediaResolution::Global),
                },
            )
            .is_some()
        );
        assert_eq!(
            profiles
                .profile(HttpProtocol::Gemini, endpoint, model)
                .media_resolution(),
            MediaResolution::Omit
        );
    }

    #[test]
    fn unrelated_400s_are_never_masked_as_downgrades() {
        let profiles = Profiles::default();
        let endpoint = "https://negotiate-safe.invalid/v1";
        let model = "m-safe";
        let all_sent = Sent {
            verbosity: true,
            image_detail: Some(ImageDetail::Original),
            media_resolution: Some(MediaResolution::PerPart),
        };
        for body in [
            &br#"{"error":{"param":"input[0].type","message":"Invalid value: 'text'.","code":"invalid_value"}}"#[..],
            &br#"{"error":{"message":"Invalid value: original image format not supported"}}"#[..],
            &br#"{"error":{"param":"input","message":"Invalid value: 'original'."}}"#[..],
            &br#"{"error":{"message":"Invalid request: see details below","type":"invalid_request_error"}}"#[..],
            &br#"{"error":{"message":"Invalid image: could not decode original image","type":"invalid_request_error"}}"#[..],
            &br#"{"error":{"message":"Invalid request: check error detail","type":"invalid_request_error"}}"#[..],
            &br#"{"error":{"code":400,"message":"API key not valid","status":"INVALID_ARGUMENT","details":[{"reason":"API_KEY_INVALID"}]}}"#[..],
            &br#"{"error":{"message":"This model's maximum context length is 128000 tokens. Your request resulted in 140000 tokens.","code":"context_length_exceeded"}}"#[..],
            &br#"{"error":{"code":"context_length_exceeded"}}"#[..],
            &br#"{"error":{"message":"Blocked by safety policy; verbosity or detail cannot bypass","code":"content_policy_violation"}}"#[..],
            &br#"{"detail":"Not found"}"#[..],
        ] {
            assert!(
                retry_success(&profiles,
                    HttpProtocol::Responses,
                    endpoint,
                    model,
                    StatusCode::BAD_REQUEST,
                    Some(body),
                    all_sent,
                )
                .is_none(),
                "{}",
                String::from_utf8_lossy(body)
            );
        }
        assert_eq!(
            profiles.profile(HttpProtocol::Responses, endpoint, model),
            Profile::default()
        );
    }
}
