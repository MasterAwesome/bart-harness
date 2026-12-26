use super::{Event, Reporter, Session, compact};
use crate::history::{Content, Message, Notification, NotificationKind, ToolCall};

const INTERRUPTED: &str =
    "<interrupted>effects unknown; Python state kept unless a restart is reported</interrupted>";

pub(super) struct Publication {
    start: usize,
    completed: Option<ToolCall>,
}

impl Session {
    pub(crate) async fn settle_recording(&mut self, mut on_event: impl Reporter) {
        self.settle_recording_with(&mut on_event).await;
    }

    pub(super) async fn settle_recording_with(&mut self, on_event: &mut dyn Reporter) {
        self.journal.settle_recording().await;
        if let Some(start) = self.delivery {
            self.delivered(start).await;
            self.delivery = None;
        }
        if let Some(reason) = self.journal.take_recording_notice() {
            on_event.event(Event::RecordingStopped(reason));
        }
        if let Some(publication) = self.publication.take() {
            self.publish_since(&publication, on_event);
        }
    }

    pub(super) async fn delivered(&self, start: usize) {
        if let Some(agents) = self.context.agents() {
            agents
                .delivered(
                    &self.journal.history()[start..],
                    self.journal.recording_warning().is_none(),
                )
                .await;
        }
    }

    pub(super) async fn recover(&mut self, on_event: &mut dyn Reporter) {
        self.settle_recording_with(on_event).await;
        let start = self.journal.history().len();
        if self.journal.recover(INTERRUPTED).await {
            self.rebase_context();
            self.publication = Some(Publication {
                start,
                completed: None,
            });
            self.settle_recording_with(on_event).await;
        }
    }

    pub(super) fn take_jobs(&self) -> impl Iterator<Item = Message> + use<> {
        self.context
            .jobs
            .take_notifications()
            .into_iter()
            .map(Message::Notification)
    }

    pub(super) async fn report_jobs(&mut self, on_event: &mut dyn Reporter) {
        self.settle_recording_with(on_event).await;
        let jobs: Vec<_> = self.take_jobs().collect();
        if !jobs.is_empty() {
            self.stage_publication(jobs, None);
            self.settle_recording_with(on_event).await;
        }
    }

    pub(super) fn stage_append(&mut self, messages: Vec<Message>) -> &[Message] {
        let start = self.journal.history().len();
        let appended = self.journal.stage_append(messages);
        compact::appended(&mut self.context_tokens, appended);
        for message in appended {
            match message {
                Message::ToolResult(result) => {
                    self.context.jobs.dismiss_finished(&result.waited_jobs);
                }
                Message::Notification(Notification {
                    kind: NotificationKind::AgentEvent { .. },
                    ..
                }) => {
                    self.delivery.get_or_insert(start);
                }
                Message::Swarm(_) => {
                    if let Some(agents) = self.context.agents() {
                        agents.activate_swarm();
                    }
                }
                Message::User(text) => {
                    if let Some(agents) = self.context.agents() {
                        agents.user_input(text);
                    }
                }
                _ => (),
            }
        }
        appended
    }

    pub(super) async fn push(&mut self, message: Message, on_event: &mut dyn Reporter) {
        self.publish(vec![message], None, on_event).await;
    }

    pub(super) async fn publish(
        &mut self,
        messages: Vec<Message>,
        completed: Option<ToolCall>,
        on_event: &mut dyn Reporter,
    ) {
        self.settle_recording_with(on_event).await;
        self.stage_publication(messages, completed);
        self.settle_recording_with(on_event).await;
    }

    pub(super) fn stage_publication(
        &mut self,
        messages: Vec<Message>,
        completed: Option<ToolCall>,
    ) {
        let start = self.journal.history().len();
        self.stage_append(messages);
        self.publication = Some(Publication { start, completed });
    }

    fn publish_since(&self, publication: &Publication, on_event: &mut dyn Reporter) {
        let appended = &self.journal.history()[publication.start..];
        if let (Some(call), [Message::ToolResult(result), ..]) = (&publication.completed, appended)
        {
            on_event.event(Event::ToolFinished { call, result });
        }
        for message in appended {
            match message {
                Message::Media(image) => on_event.event(Event::Media(image)),
                Message::ToolResult(result) => {
                    for file in &result.generated {
                        on_event.event(Event::Media(file));
                    }
                }
                Message::Assistant(assistant) => {
                    for part in &assistant.parts {
                        if let Content::Media(file) = &part.content {
                            on_event.event(Event::Media(file));
                        }
                    }
                }
                Message::Notification(note) => on_event.event(Event::Notification(note)),
                _ => {}
            }
        }
        on_event.event(Event::Accounting(self.accounting()));
    }
}
