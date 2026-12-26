use std::{ops::Range, sync::Arc};

use crate::{
    conversation::{Conversation, Estimate, Exchange, ModelContext},
    history::{Message, Notification, Review, ToolCall, ToolDefinition as Definition, ToolResult},
    record::{Meta, PendingWrite, RecordedPrompt, Recorder},
};

pub(super) const MAX_HISTORY_BYTES: usize = 512 * 1024 * 1024;

#[derive(Default)]
pub(super) struct Restored {
    pub(super) conversation: Conversation,
    pub(super) name: Option<String>,
    pub(super) prompt: Option<RecordedPrompt>,
}

pub struct Journal {
    conversation: Conversation,
    bytes: usize,
    name: Option<String>,
    recorded_prompt: Option<RecordedPrompt>,
    resume_notices: Range<usize>,
    recorder: Option<Recorder>,
    write: Write,
}

enum Write {
    Idle,
    Pending(PendingWrite),
    Faulted { reason: String, unreported: bool },
}

impl Journal {
    pub(super) fn new(recorder: Option<Recorder>) -> Self {
        Self {
            conversation: Conversation::default(),
            bytes: 0,
            name: None,
            recorded_prompt: None,
            resume_notices: 0..0,
            recorder,
            write: Write::Idle,
        }
    }

    pub fn entries(&self) -> impl Iterator<Item = crate::history::Entry<'_>> {
        self.conversation.entries()
    }

    pub(crate) fn retained(&self) -> crate::conversation::Retained {
        self.conversation.retained()
    }

    pub fn history(&self) -> &[Message] {
        self.conversation.history()
    }

    pub(super) fn usage(&self) -> crate::conversation::UsageSummary {
        self.conversation.usage()
    }

    pub(crate) fn model_context(&self) -> ModelContext<'_> {
        self.conversation.context()
    }

    pub(crate) fn compactions(&self) -> u64 {
        self.conversation.compactions()
    }

    pub fn reviews(&self) -> &std::collections::VecDeque<Review> {
        self.conversation.reviews()
    }

    pub fn name(&self) -> Option<&str> {
        self.name.as_deref()
    }

    pub fn recording_warning(&self) -> Option<&str> {
        match &self.write {
            Write::Faulted { reason, .. } => Some(reason),
            Write::Idle | Write::Pending(_) => None,
        }
    }

    pub(super) fn bytes(&self) -> usize {
        self.bytes
    }

    pub fn user_messages(&self) -> Vec<(usize, Arc<str>)> {
        self.history()
            .iter()
            .enumerate()
            .filter_map(|(index, message)| match message {
                Message::User(text) => Some((index, Arc::clone(text))),
                _ => None,
            })
            .collect()
    }

    pub fn resume_notifications(&self) -> impl Iterator<Item = &Notification> {
        let current = !self.history()[self.resume_notices.end..]
            .iter()
            .any(|message| matches!(message, Message::User(_)));
        self.history()[self.resume_notices.clone()]
            .iter()
            .take(if current { usize::MAX } else { 0 })
            .filter_map(|message| match message {
                Message::Notification(note) => Some(note),
                _ => None,
            })
    }

    pub(super) fn recorder(&self) -> Option<&Recorder> {
        match self.write {
            Write::Idle | Write::Pending(_) => self.recorder.as_ref(),
            Write::Faulted { .. } => None,
        }
    }

    fn stage(&mut self, write: impl FnOnce(&Recorder) -> PendingWrite) {
        if let Some(recorder) = self.recorder() {
            self.write = Write::Pending(write(recorder));
        }
    }

    pub(crate) fn take_recording_notice(&mut self) -> Option<&str> {
        match &mut self.write {
            Write::Faulted {
                reason, unreported, ..
            } if *unreported => {
                *unreported = false;
                Some(reason)
            }
            _ => None,
        }
    }

    pub(crate) async fn settle_recording(&mut self) {
        let Write::Pending(pending) = &mut self.write else {
            return;
        };
        self.write = match pending.as_mut().await {
            Ok(()) => Write::Idle,
            Err(error) => Write::Faulted {
                reason: format!(
                    "recording stopped ({error}); this session will not be resumable past this point"
                ),
                unreported: true,
            },
        };
    }

    #[cfg(test)]
    pub(super) async fn append(&mut self, messages: Vec<Message>) -> &[Message] {
        self.settle_recording().await;
        self.stage_append(messages)
    }

    pub(super) fn stage_append(&mut self, messages: Vec<Message>) -> &[Message] {
        let start = self.history().len();
        if !messages.is_empty() {
            self.stage(|recorder| recorder.append_batch(messages.clone()));
            self.apply(messages);
        }
        &self.history()[start..]
    }

    fn apply(&mut self, messages: Vec<Message>) {
        for message in messages {
            self.bytes = self
                .bytes
                .saturating_add(crate::history::message_len(&message));
            self.conversation.push(message);
        }
    }

    pub(super) fn calls_pending(&self) -> bool {
        matches!(self.conversation.exchange(), Exchange::Open(_))
    }

    pub(super) fn dispatch(&mut self) -> Option<ToolCall> {
        self.conversation.dispatch()
    }

    pub(super) fn unstarted(&self, output: &str) -> Vec<Message> {
        let Exchange::Open(step) = self.conversation.exchange() else {
            return Vec::new();
        };
        let output: Arc<str> = output.into();
        step.remaining(self.history())
            .map(|call| ToolResult::failed(call, Arc::clone(&output)).into())
            .collect()
    }

    pub(super) async fn rename(&mut self, name: String) {
        self.settle_recording().await;
        self.stage(|recorder| recorder.rename(&name));
        self.name = Some(name);
    }

    pub(super) async fn describe(&mut self, meta: &Meta) {
        self.settle_recording().await;
        self.stage(|recorder| recorder.describe(meta));
    }

    pub(super) async fn record_prompt(&mut self, instructions: &str, definitions: &[Definition]) {
        if self.recorder().is_none()
            || self.recorded_prompt.as_ref().is_some_and(|recorded| {
                recorded.instructions == instructions && recorded.tools == definitions
            })
        {
            return;
        }
        self.settle_recording().await;
        let prompt = RecordedPrompt {
            instructions: instructions.to_owned(),
            tools: definitions.to_vec(),
        };
        self.stage(|recorder| recorder.prompt(&prompt));
        self.recorded_prompt = Some(prompt);
    }

    pub(crate) async fn review(&mut self, review: &Review) {
        self.settle_recording().await;
        self.stage(|recorder| recorder.review(review));
        self.conversation.review(review.clone());
    }

    pub(super) async fn rewind(&mut self, at: usize) -> Result<Arc<str>, String> {
        self.settle_recording().await;
        let Some(Message::User(text)) = self.history().get(at) else {
            return Err("that message is no longer in the conversation".into());
        };
        let text = Arc::clone(text);
        self.stage(|recorder| recorder.rewind(at));
        self.conversation.rewind(at);
        self.resume_notices = 0..0;
        self.bytes = total_bytes(self.history());
        Ok(text)
    }

    pub(super) async fn checkpoint(&mut self, window: Vec<Message>, estimate: Estimate) {
        self.settle_recording().await;
        self.stage(|recorder| recorder.compact(&window, estimate));
        self.conversation.compact(window, estimate);
    }

    pub(super) async fn recover(&mut self, output: &str) -> bool {
        self.settle_recording().await;
        match self.conversation.exchange() {
            Exchange::Closed => false,
            Exchange::Open(step) => {
                let skipped: Arc<str> = "<not-run>turn ended before dispatch</not-run>".into();
                let messages = step
                    .remaining(self.history())
                    .enumerate()
                    .map(|(index, call)| {
                        let reason = if index == 0 && step.dispatched() {
                            Arc::from(output)
                        } else {
                            Arc::clone(&skipped)
                        };
                        ToolResult::failed(call, reason).into()
                    })
                    .collect();
                self.stage_append(messages);
                true
            }
            Exchange::Incomplete => {
                let (history, window) = self.conversation.recover(output);
                self.bytes = total_bytes(self.history());
                let changed = !history.is_empty() || !window.is_empty();
                if changed {
                    self.stage(|recorder| recorder.repair(history, window));
                }
                changed
            }
        }
    }

    pub(super) async fn resume(&mut self, meta: Option<&Meta>, restored: Restored) {
        let Restored {
            mut conversation,
            name,
            prompt,
        } = restored;
        self.settle_recording().await;
        let recovered = conversation.resumed();
        self.bytes = total_bytes(conversation.history());
        self.conversation = conversation;
        self.name = name;
        self.recorded_prompt = prompt;
        let start = self.history().len();
        self.stage(|recorder| {
            recorder.opening(
                meta,
                recovered.repairs,
                recovered.window_repairs,
                &recovered.notices,
            )
        });
        self.apply(
            recovered
                .notices
                .into_iter()
                .map(Message::Notification)
                .collect(),
        );
        self.resume_notices = start..self.history().len();
    }

    pub(super) async fn flush_exit(&mut self, notifications: impl FnOnce() -> Vec<Notification>) {
        self.recover(crate::conversation::INTERRUPTED_BY_EXIT).await;
        self.settle_recording().await;
        self.stage_append(
            notifications()
                .into_iter()
                .map(Message::Notification)
                .collect(),
        );
        self.settle_recording().await;
    }

    pub(super) async fn finish(&mut self, notifications: impl FnOnce() -> Vec<Notification>) {
        self.flush_exit(notifications).await;
        self.recorder = None;
    }

    pub(super) fn close_on_drop(&mut self, notifications: Vec<Notification>) {
        let healthy = self.recorder().is_some();
        if let Some(recorder) = self.recorder.take() {
            recorder.close(if healthy {
                notifications.clone()
            } else {
                Vec::new()
            });
        }
        self.apply(
            notifications
                .into_iter()
                .map(Message::Notification)
                .collect(),
        );
    }
}

impl crate::approval::Record for Journal {
    fn history(&self) -> &[Message] {
        self.history()
    }

    fn settle(&mut self) -> std::pin::Pin<Box<dyn std::future::Future<Output = ()> + Send + '_>> {
        Box::pin(self.settle_recording())
    }

    fn record<'a>(
        &'a mut self,
        review: &'a Review,
    ) -> std::pin::Pin<Box<dyn std::future::Future<Output = ()> + Send + 'a>> {
        Box::pin(self.review(review))
    }

    fn take_notice(&mut self) -> Option<&str> {
        self.take_recording_notice()
    }
}

#[cfg(test)]
mod tests;

#[cfg(test)]
impl Journal {
    pub(crate) fn of(history: Vec<Message>) -> Self {
        let mut journal = Self::new(None);
        journal.apply(history);
        journal
    }
}

pub(super) fn total_bytes(messages: &[Message]) -> usize {
    messages
        .iter()
        .map(crate::history::message_len)
        .fold(0, usize::saturating_add)
}
