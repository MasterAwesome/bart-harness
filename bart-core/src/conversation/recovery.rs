use std::{collections::HashSet, sync::Arc};

use crate::{
    conversation::Repairs,
    history::{Message, Notification, NotificationKind, ToolResult},
};

pub(crate) struct Recovered {
    pub(crate) repairs: Repairs,
    pub(crate) window_repairs: Repairs,
    pub(crate) notices: Vec<Notification>,
}

pub(crate) const INTERRUPTED_BY_EXIT: &str =
    "interrupted when Bart exited before a result was recorded; any effects are unknown.";

pub(super) fn notices(history: &[Message]) -> Vec<Notification> {
    let mut finished = HashSet::new();
    for message in history {
        match message {
            Message::Notification(notification) => {
                finished.extend(notification.terminal_job());
            }
            Message::ToolResult(result) => {
                finished.extend(result.waited_jobs.iter().copied());
            }
            _ => {}
        }
    }
    let lost: Vec<u32> = history
        .iter()
        .flat_map(|message| match message {
            Message::ToolResult(result) => result.jobs.as_slice(),
            _ => &[],
        })
        .copied()
        .filter(|job| !finished.contains(job))
        .collect();
    let mut notices = Vec::new();
    if history
        .iter()
        .any(|message| matches!(message, Message::ToolResult(_)))
    {
        notices.push(Notification { text: bart!(const Session, "resumed in a new process; Python state is gone, files and earlier effects remain").to_owned().into(), kind: NotificationKind::Recovery });
    }
    for job in lost {
        notices.push(Notification {
            text: bart!(
                Job,
                "job[{job}] lost when Bart restarted; it may still be running"
            )
            .into(),
            kind: NotificationKind::JobLost { id: job },
        });
    }
    notices
}

pub(super) fn orphaned_calls(history: &[Message], output: &str, serial_tail: bool) -> Repairs {
    let mut added = Vec::new();
    for (index, message) in history.iter().enumerate() {
        let Message::Assistant(assistant) = message else {
            continue;
        };
        let mut calls = assistant.calls();
        let mut end = index + 1;
        while let Some(Message::ToolResult(result)) = history.get(end) {
            if calls.next().is_none_or(|call| call.id != result.call_id) {
                break;
            }
            end += 1;
        }
        if !matches!(history.get(end), Some(Message::ToolResult(_))) {
            for (offset, call) in calls.enumerate() {
                let reason = if serial_tail && end == history.len() && offset > 0 {
                    bart!(const NotRun, "Bart exited before this call could start")
                } else {
                    output
                };
                let result = ToolResult::failed(call, Arc::from(reason));
                added.push((end + added.len(), result.into()));
            }
            continue;
        }
        let mut answered = HashSet::new();
        let mut end = index + 1;
        while let Some(Message::ToolResult(result)) = history.get(end) {
            answered.insert(result.call_id.as_str());
            end += 1;
        }
        for call in assistant
            .calls()
            .filter(|call| !answered.contains(call.id.as_str()))
        {
            let result = ToolResult::failed(call, Arc::from(output));
            added.push((end + added.len(), result.into()));
        }
    }
    added
}
