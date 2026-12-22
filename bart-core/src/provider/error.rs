use std::{
    fmt::{self, Write as _},
    time::{Duration, UNIX_EPOCH},
};

use reqwest::{StatusCode, header};
use serde_json::Value;
use tokio::time;

use super::{CONTEXT_LENGTH_EXCEEDED, ERROR_BODY_TIMEOUT, Resolved, unix_now};

const MAX_ERROR_BODY_BYTES: usize = 64 * 1024;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Retry {
    No,
    After(Option<Duration>),
    Reset(Duration),
}

const LONGEST_WAIT: Duration = Duration::from_secs(120);
const MAX_RESET_WAIT: Duration = Duration::from_hours(31 * 24);

#[derive(Debug)]
pub enum Error {
    Transport(reqwest::Error),
    Http {
        status: StatusCode,
        message: String,
        retry: Retry,
    },
    Failed {
        code: String,
        message: String,
    },
    Incomplete(String),
    OutputLimit {
        reason: String,
        partial: Box<crate::history::Assistant>,
    },
    DisallowedToolCall,
    ContextOverflow(String),
    Interrupted(String),
    Invalid(String),
    Limit(String),
    Credential(String),
}

impl Error {
    pub(crate) fn is_size_rejection(&self) -> bool {
        matches!(
            self,
            Self::ContextOverflow(_)
                | Self::Http {
                    status: StatusCode::PAYLOAD_TOO_LARGE,
                    ..
                }
        )
    }

    pub(super) fn api(code: String, message: String) -> Self {
        if context_overflow(&code, &message) {
            Self::ContextOverflow(message)
        } else {
            Self::Failed { code, message }
        }
    }

    pub(crate) fn media_file(error: std::io::Error) -> Error {
        Error::Failed {
            code: "media_file".into(),
            message: error.to_string(),
        }
    }

    pub(super) fn encode_request(error: serde_json::Error) -> Error {
        Error::Invalid(format!("cannot encode the request: {error}"))
    }

    pub(super) fn wrong_credential() -> Self {
        Self::Credential("the credential does not belong to this provider".into())
    }

    pub(super) fn reject_credential<'a>(
        &self,
        credential: Option<&'a Resolved>,
    ) -> Option<&'a crate::auth::command::Issued> {
        if let Some(Resolved::Issued(issued)) = credential
            && issued.refreshable()
            && matches!(
                self,
                Self::Http {
                    status: StatusCode::UNAUTHORIZED,
                    ..
                }
            )
        {
            issued.reject();
            return Some(issued);
        }
        None
    }

    // A server that echoes what it was sent would print the credential.
    pub(super) fn sanitized(mut self, credential: Option<&Resolved>) -> Self {
        if let Self::Transport(error) = self {
            return Self::Transport(error.without_url());
        }
        let secret = match credential.map(Resolved::material) {
            Some(super::MaterialRef::Key(key)) => key.expose(),
            _ => "",
        };
        let clean = |text: &mut String| *text = crate::terminal_text::printable(text, &[secret]);
        match &mut self {
            Self::Http { message, .. }
            | Self::Incomplete(message)
            | Self::OutputLimit {
                reason: message, ..
            }
            | Self::ContextOverflow(message)
            | Self::Interrupted(message)
            | Self::Invalid(message)
            | Self::Limit(message) => {
                clean(message);
            }
            Self::Failed { code, message } => {
                clean(code);
                clean(message);
            }
            Self::Transport(_) | Self::Credential(_) | Self::DisallowedToolCall => {}
        }
        self
    }
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Transport(error) => write!(f, "request failed: {error}"),
            Self::Http {
                status, message, ..
            } => write!(f, "HTTP {status}: {message}"),
            Self::Failed { code, message } => write!(f, "response failed ({code}): {message}"),
            Self::Incomplete(reason) | Self::OutputLimit { reason, .. } => {
                write!(f, "response incomplete: {reason}")
            }
            Self::DisallowedToolCall => {
                f.write_str("invalid provider response: tool call in a request with tools disabled")
            }
            Self::ContextOverflow(message) => {
                write!(f, "the context window was exceeded: {message}")
            }
            Self::Interrupted(problem) => write!(f, "response interrupted: {problem}"),
            Self::Invalid(problem) => write!(f, "invalid provider response: {problem}"),
            Self::Limit(problem) => write!(f, "response exceeds a safety limit: {problem}"),
            Self::Credential(problem) => f.write_str(problem),
        }
    }
}

impl Error {
    #[must_use]
    pub fn retry(&self) -> Retry {
        match self {
            Self::Transport(error) if transient(error) => Retry::After(None),
            Self::Interrupted(_) => Retry::After(None),
            Self::Http { retry, .. } => *retry,
            Self::Failed { code, .. }
                if matches!(
                    code.as_str(),
                    "server_error"
                        | "server_is_overloaded"
                        | "overloaded"
                        | "overloaded_error"
                        | "api_error"
                        | "UNAVAILABLE"
                        | "INTERNAL"
                        | "rate_limit_exceeded"
                        | "slow_down"
                ) =>
            {
                Retry::After(None)
            }
            Self::Transport(_)
            | Self::Failed { .. }
            | Self::Incomplete(_)
            | Self::OutputLimit { .. }
            | Self::DisallowedToolCall
            | Self::ContextOverflow(_)
            | Self::Invalid(_)
            | Self::Limit(_)
            | Self::Credential(_) => Retry::No,
        }
    }
}

/// reqwest reports a connection lost while streaming the body as a decode error, so only bad
/// JSON or framing (hyper's `InvalidData` and `InvalidInput`) counts as malformed.
fn transient(error: &reqwest::Error) -> bool {
    if error.is_builder() || error.is_redirect() {
        return false;
    }
    let mut source = std::error::Error::source(error);
    while let Some(cause) = source {
        if cause.is::<serde_json::Error>()
            || cause.downcast_ref::<std::io::Error>().is_some_and(|io| {
                matches!(
                    io.kind(),
                    std::io::ErrorKind::InvalidData | std::io::ErrorKind::InvalidInput
                )
            })
        {
            return false;
        }
        source = cause.source();
    }
    error.is_timeout()
        || error.is_connect()
        || error.is_request()
        || error.is_body()
        || error.is_decode()
}

impl std::error::Error for Error {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Transport(error) => Some(error),
            _ => None,
        }
    }
}

pub(super) async fn read_http_error(response: reqwest::Response) -> (Rejection, Option<Vec<u8>>) {
    let rejection = Rejection::new(response.status(), response.headers());
    let collected = crate::http_body::read(
        response,
        MAX_ERROR_BODY_BYTES,
        time::Instant::now() + ERROR_BODY_TIMEOUT,
    )
    .await;
    (rejection, collected.ok())
}

pub(super) async fn http_error(response: reqwest::Response) -> Error {
    let (rejection, body) = read_http_error(response).await;
    rejection.body(body.as_deref())
}

pub(super) struct Rejection {
    status: StatusCode,
    reset: Option<i64>,
    retry_after: Option<String>,
}

impl Rejection {
    pub(super) fn status(&self) -> StatusCode {
        self.status
    }

    pub(super) fn new(status: StatusCode, headers: &header::HeaderMap) -> Self {
        Self {
            status,
            reset: exhausted_reset(headers),
            retry_after: headers
                .get(header::RETRY_AFTER)
                .and_then(|value| value.to_str().ok())
                .map(str::to_owned),
        }
    }

    pub(super) fn body(self, body: Option<&[u8]>) -> Error {
        match body {
            Some(bytes) => self.event(&serde_json::from_slice(bytes).unwrap_or_default()),
            None => self.failure(&Value::Null, "[incomplete HTTP body]".into(), unix_now()),
        }
    }

    pub(super) fn event(self, event: &Value) -> Error {
        let now = unix_now();
        let event = event
            .as_array()
            .and_then(|rows| rows.first())
            .unwrap_or(event);
        let error = &event["error"];
        let message = error_message(event, now);
        if matches!(
            self.status,
            StatusCode::BAD_REQUEST | StatusCode::UNPROCESSABLE_ENTITY
        ) && context_overflow(
            error["code"]
                .as_str()
                .or_else(|| event["code"].as_str())
                .unwrap_or_default(),
            &message,
        ) {
            return Error::ContextOverflow(message);
        }
        self.failure(error, message, now)
    }

    fn failure(self, error: &Value, message: String, now: i64) -> Error {
        Error::Http {
            status: self.status,
            message,
            retry: http_retry(
                self.status,
                self.retry_after.as_deref(),
                error,
                self.reset,
                now,
            ),
        }
    }
}

pub(super) fn context_overflow(code: &str, message: &str) -> bool {
    match code {
        CONTEXT_LENGTH_EXCEEDED | "context_window_exceeded" => return true,
        "429"
        | "rate_limit_error"
        | "rate_limit_exceeded"
        | "usage_limit_reached"
        | "RESOURCE_EXHAUSTED" => return false,
        _ => (),
    }
    let message = message.to_ascii_lowercase();
    message.contains("prompt is too long")
        || (message.contains("input token count")
            && message.contains("exceeds the maximum number of tokens"))
        || message.contains(CONTEXT_LENGTH_EXCEEDED)
        || (message.contains("maximum context length")
            && (message.contains("requested")
                || message.contains("exceed")
                || message.contains("resulted in")))
}

fn exhausted_reset(headers: &header::HeaderMap) -> Option<i64> {
    let value = |name: String| headers.get(name)?.to_str().ok().map(str::trim);
    ["primary", "secondary"]
        .into_iter()
        .filter(|window| {
            value(format!("x-codex-{window}-used-percent"))
                .and_then(|used| used.parse::<f64>().ok())
                .is_some_and(|used| used >= 100.0)
        })
        .filter_map(|window| value(format!("x-codex-{window}-reset-at"))?.parse().ok())
        .max()
}

fn http_retry(
    status: StatusCode,
    retry_after: Option<&str>,
    error: &Value,
    header_reset: Option<i64>,
    now: i64,
) -> Retry {
    let named = |names: &[&str]| {
        [&error["type"], &error["code"]]
            .into_iter()
            .filter_map(Value::as_str)
            .any(|name| names.contains(&name))
    };
    if named(&[
        "insufficient_quota",
        "usage_not_included",
        "credit_balance_exhausted",
        "organization_spend_limit_exceeded",
        "project_spend_limit_exceeded",
        "organization_usage_limit_exceeded",
    ]) {
        return Retry::No;
    }
    let usage_limit = named(&["usage_limit_reached"]);
    let resets_at = error["resets_at"]
        .as_i64()
        .or(header_reset.filter(|_| usage_limit));
    let retry_after = retry_after.and_then(|value| retry_after_wait(value.trim(), now));
    quota_retry(status, retry_after, resets_at, usage_limit, now)
}

pub(super) fn quota_retry(
    status: StatusCode,
    retry_after: Option<Duration>,
    resets_at: Option<i64>,
    usage_limit: bool,
    now: i64,
) -> Retry {
    if status != StatusCode::TOO_MANY_REQUESTS && !status.is_server_error() {
        return Retry::No;
    }
    let wait = retry_after.or_else(|| {
        resets_at.map(|resets_at| {
            Duration::from_secs(resets_at.saturating_sub(now).max(0).cast_unsigned())
        })
    });
    let quota = status == StatusCode::TOO_MANY_REQUESTS
        && (usage_limit || resets_at.is_some() || wait.is_some_and(|wait| wait > LONGEST_WAIT));
    match wait {
        Some(wait) if quota && !wait.is_zero() && wait <= MAX_RESET_WAIT => Retry::Reset(wait),
        Some(wait) if wait <= LONGEST_WAIT => Retry::After(Some(wait)),
        None if !usage_limit => Retry::After(None),
        _ => Retry::No,
    }
}

fn retry_after_wait(value: &str, now: i64) -> Option<Duration> {
    if let Ok(seconds) = value.parse::<u64>() {
        return Some(Duration::from_secs(seconds));
    }
    let at = httpdate::parse_http_date(value).ok()?;
    let at = at.duration_since(UNIX_EPOCH).ok()?.as_secs().cast_signed();
    Some(Duration::from_secs((at - now).max(0).cast_unsigned()))
}

fn error_message(event: &Value, now: i64) -> String {
    let error = &event["error"];
    let mut message = [
        &error["message"],
        &event["message"],
        &error["detail"],
        &event["detail"],
        &error["code"],
        &error["type"],
        &error["status"],
    ]
    .into_iter()
    .filter_map(Value::as_str)
    .find(|message| !message.trim().is_empty())
    .unwrap_or("provider returned no structured error details")
    .to_owned();
    if let Some(resets_at) = error["resets_at"].as_i64() {
        let wait = resets_at.saturating_sub(now).max(0);
        let _ = write!(
            message,
            " (resets in {}h {}m)",
            wait / 3600,
            wait % 3600 / 60
        );
    }
    message
}

#[cfg(test)]
mod tests {
    use reqwest::{StatusCode, header::HeaderMap};
    use serde_json::json;

    use super::*;

    #[test]
    fn http_failures_report_structured_diagnostics_without_dumping_bodies() {
        for (body, expected) in [
            (
                r#"{"detail":"deployment unavailable"}"#,
                "deployment unavailable",
            ),
            (
                r#"{"error":{"detail":"missing model","code":"invalid"}}"#,
                "missing model",
            ),
            (
                r#"{"message":"try again","detail":"secondary"}"#,
                "try again",
            ),
            (
                r#"{"detail":{"debug":"private"},"error":{"code":"invalid"}}"#,
                "invalid",
            ),
            (
                "<html>private</html>",
                "provider returned no structured error details",
            ),
        ] {
            let error = Rejection::new(StatusCode::BAD_REQUEST, &HeaderMap::new())
                .body(Some(body.as_bytes()));
            assert_eq!(
                error.to_string(),
                format!("HTTP 400 Bad Request: {expected}")
            );
        }
    }

    #[test]
    fn rate_and_output_limits_do_not_trigger_compaction() {
        let quota = Rejection::new(StatusCode::TOO_MANY_REQUESTS, &HeaderMap::new())
            .event(&json!({"error":{"message":"prompt is too long for remaining quota"}}));
        assert!(!quota.is_size_rejection());
        let streamed = Error::api(
            "rate_limit_error".into(),
            "Prompt is too long for remaining quota".into(),
        );
        assert!(!streamed.is_size_rejection());
        let output = Error::api(
            "INVALID_ARGUMENT".into(),
            "Requested output exceeds the maximum number of tokens allowed".into(),
        );
        assert!(!output.is_size_rejection());
    }

    #[test]
    fn http_400_context_overflow_detected_for_openai_anthropic_and_gemini() {
        let cases = [
            json!({"error": {"message": "This model's maximum context length is 128000 tokens. However, your messages resulted in 135000 tokens."}}),
            json!({
                "error": {
                    "code": "context_length_exceeded",
                    "message": "Your input exceeds the context window."
                }
            }),
            json!({
                "type": "error",
                "error": {
                    "type": "invalid_request_error",
                    "message": "prompt is too long: 210000 tokens > 200000 maximum"
                }
            }),
            json!({
                "error": {
                    "code": 400,
                    "message": "The input token count (1050000) exceeds the maximum number of tokens allowed (1048576).",
                    "status": "INVALID_ARGUMENT"
                }
            }),
        ];
        for body in cases {
            let bytes = serde_json::to_vec(&body).unwrap();
            let err = Rejection::new(StatusCode::BAD_REQUEST, &HeaderMap::new()).body(Some(&bytes));
            assert!(
                matches!(err, Error::ContextOverflow(_)),
                "expected ContextOverflow for {body}, got {err:?}"
            );
        }
    }
}
