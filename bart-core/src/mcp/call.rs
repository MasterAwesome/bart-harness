use rmcp::{
    model::{CallToolRequestParams, CallToolResult, ContentBlock, ResourceContents},
    service::ServiceError,
};
use serde_json::{Map, Value};

use super::{Registry, find, oauth};

const MAX_NOTE_FIELD_CHARS: usize = 200;

#[derive(Clone, Copy, serde::Serialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum CallStatus {
    NotSent,
    ToolError,
    Unknown,
}

pub(crate) struct CallFailure {
    pub(crate) status: CallStatus,
    pub(crate) message: String,
}

impl CallFailure {
    fn not_sent(message: String) -> Self {
        Self {
            status: CallStatus::NotSent,
            message,
        }
    }
}

pub struct Outcome {
    pub result: Result<Value, String>,
    pub notes: Vec<String>,
    pub media: Vec<(String, String)>,
}

impl Registry {
    pub async fn call(
        &self,
        server: &str,
        tool: &str,
        arguments: Map<String, Value>,
    ) -> Result<Outcome, String> {
        self.dispatch(server, tool, arguments, None)
            .await
            .map_err(|error| error.message)
    }

    pub(crate) async fn dispatch(
        &self,
        server: &str,
        tool: &str,
        arguments: Map<String, Value>,
        limit: Option<&tokio::sync::Semaphore>,
    ) -> Result<Outcome, CallFailure> {
        let connection = self
            .connection(server)
            .await
            .map_err(CallFailure::not_sent)?;
        find(&connection, server, tool).map_err(CallFailure::not_sent)?;
        let clean = |message: String| {
            let stored = self.starter.as_ref().map_or_else(Vec::new, |starter| {
                oauth::stored_secrets(server, &starter.services)
            });
            let secrets: Vec<_> = connection.secrets.iter().chain(&stored).collect();
            super::clean(&message, &secrets)
        };
        let _permit = match limit {
            Some(limit) => Some(
                limit
                    .acquire()
                    .await
                    .map_err(|_| CallFailure::not_sent("batch closed".to_owned()))?,
            ),
            None => None,
        };
        let result = connection
            .peer
            .call_tool(CallToolRequestParams::new(tool.to_owned()).with_arguments(arguments))
            .await
            .map_err(|error| {
                let status = if matches!(error, ServiceError::McpError(_)) {
                    CallStatus::ToolError
                } else {
                    CallStatus::Unknown
                };
                CallFailure {
                    status,
                    message: clean(format!("server {server:?}, tool {tool:?} failed: {error}")),
                }
            })?;
        let mut outcome = Outcome::from_reply(result);
        outcome.result = outcome
            .result
            .map_err(|text| clean(format!("server {server:?}, tool {tool:?}: {text}")));
        Ok(outcome)
    }
}

impl Outcome {
    fn from_reply(reply: CallToolResult) -> Self {
        let structured = reply.structured_content;
        let mut notes = Vec::new();
        let mut media = Vec::new();
        let mut text: Option<String> = None;
        let mut append = |part: String| {
            if let Some(text) = &mut text {
                text.push('\n');
                text.push_str(&part);
            } else {
                text = Some(part);
            }
        };
        for block in reply.content {
            match block {
                ContentBlock::Text(part) => {
                    let duplicate = structured.as_ref().is_some_and(|value| {
                        serde_json::from_str::<Value>(&part.text)
                            .is_ok_and(|parsed| &parsed == value)
                    });
                    if !duplicate {
                        append(part.text);
                    }
                }
                ContentBlock::Audio(audio) => media.push((audio.mime_type, audio.data)),
                ContentBlock::Image(image) => media.push((image.mime_type, image.data)),
                ContentBlock::ResourceLink(link) => {
                    notes.push(unshown(
                        "resource_link",
                        &link.uri,
                        link.mime_type.as_deref(),
                    ));
                }
                ContentBlock::Resource(embedded) => match embedded.resource {
                    ResourceContents::TextResourceContents { text, .. } => append(text),
                    ResourceContents::BlobResourceContents {
                        uri,
                        mime_type,
                        blob,
                        ..
                    } => match mime_type {
                        Some(mime) if mime != "application/octet-stream" => {
                            media.push((mime, blob));
                        }
                        mime => notes.push(unshown("resource", &uri, mime.as_deref())),
                    },
                    _ => notes.push(unshown("resource", "", None)),
                },
                _ => notes.push(unshown("content", "", None)),
            }
        }
        let text = text.unwrap_or_default();
        let result = if reply.is_error == Some(true) {
            Err(if text.is_empty() {
                structured.map_or_else(
                    || "tool reported an error".to_owned(),
                    |value| value.to_string(),
                )
            } else {
                text
            })
        } else if let Some(value) = structured {
            if !text.is_empty() {
                notes.insert(0, text);
            }
            Ok(value)
        } else {
            Ok(Value::String(text))
        };
        Self {
            result,
            notes,
            media,
        }
    }
}

fn unshown(kind: &str, uri: &str, mime: Option<&str>) -> String {
    let mut note = kind.to_owned();
    for field in std::iter::once(uri).chain(mime) {
        note.push(' ');
        note.extend(
            field
                .chars()
                .take(MAX_NOTE_FIELD_CHARS)
                .map(|c| if c.is_control() { ' ' } else { c }),
        );
    }
    note.push_str(" not shown");
    crate::xml::line("mcp", note)
}
