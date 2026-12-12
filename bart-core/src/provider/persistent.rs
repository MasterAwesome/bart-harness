use super::{HttpEndpoint, Protocol, Request, Tools};
use crate::history::{Content, Message};

pub const PERSISTENT: &str = "persistent";

pub(super) enum ReasoningMode<'a> {
    Fixed(Option<&'a str>),
    CodexPersistent,
    HostedPersistent,
}

impl<'a> Request<'a> {
    pub(super) fn reasoning_mode(&self) -> ReasoningMode<'a> {
        match self.reasoning_effort {
            Some(PERSISTENT) if !matches!(self.tools, Tools::Functions(_)) => {
                ReasoningMode::Fixed(None)
            }
            Some(PERSISTENT) if self.provider.http().is_some_and(HttpEndpoint::codex) => {
                ReasoningMode::CodexPersistent
            }
            Some(PERSISTENT) => ReasoningMode::HostedPersistent,
            effort => ReasoningMode::Fixed(effort),
        }
    }
}

pub(super) fn timing_item(item: &serde_json::Value) -> bool {
    matches!(
        item["type"].as_str(),
        Some("reasoning_deadline" | "current_time_reminder" | "clock_call" | "clock_call_output")
    )
}

pub(crate) fn retained_deadline(history: &[Message], tail_start: usize) -> Option<Message> {
    for (index, message) in history.iter().enumerate().rev() {
        let Message::Assistant(assistant) = message else {
            continue;
        };
        if assistant.protocol != Protocol::Responses {
            return None;
        }
        let deadline = assistant.parts.iter().rev().find(|part| {
            part.replay
                .as_ref()
                .is_some_and(|item| item["type"] == "reasoning_deadline")
        });
        let active = assistant.continues
            || assistant
                .parts
                .iter()
                .any(|part| matches!(part.content, Content::ToolCall(_)));
        if let Some(part) = deadline {
            if index >= tail_start
                || (!active
                    && assistant
                        .parts
                        .iter()
                        .any(|part| matches!(part.content, Content::Text(_))))
            {
                return None;
            }
            let mut retained = assistant.clone();
            retained.parts = vec![part.clone()];
            retained.usage = None;
            retained.continues = false;
            return Some(Message::Assistant(retained));
        }
        if !active {
            return None;
        }
    }
    None
}
