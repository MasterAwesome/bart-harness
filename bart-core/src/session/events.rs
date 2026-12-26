use super::{engine::Outcome, *};
use crate::agent::Event as AgentEvent;
use crate::history::{Entry, Notification, Review, ToolCall, ToolResult};
use crate::provider::Delta;
use std::collections::VecDeque;
use std::path::PathBuf;
use std::time::Duration;

pub type PreferenceResult = Result<Option<String>, Error>;

pub enum Event {
    SkillAttached(crate::history::Skill),
    RegistryReplaced,
    Started(Option<InputId>),
    Accounting(crate::agent::Accounting),
    Limits(crate::provider::Limits),
    Renamed(String),
    Switched(Result<Settings, String>),
    Notice(String),
    Ended {
        error: Option<agent::Error>,
        rejected: Vec<Input>,
    },
    Interrupted {
        resend: bool,
        rejected: Vec<Input>,
    },
    Delivering {
        text: String,
        skills: Vec<crate::history::Skill>,
    },
    Messages(Vec<(usize, Arc<str>)>),
    Rewound(Result<(String, Box<Snapshot>, crate::agent::Accounting), String>),

    MessageBoundary,
    Review(crate::history::Review),
    Approval(crate::approval::Answer),
    Reasoning(String),
    Text(String),
    ToolBytes(usize),
    Generating(crate::provider::Generation),
    Media(crate::history::Media),
    ToolStarted {
        call: ToolCall,
        live: u64,
    },
    ToolFinished(Arc<ToolResult>),
    Compacting,
    CompactingBytes(usize),
    CompactionText(String),
    CompactionNoop,
    Compacted {
        report: String,
        summary: String,
    },
    Responded(Option<crate::history::Usage>),
    Notification(Notification),
    Steered(Submission),
    WaitingForReset {
        message: String,
        delay: Duration,
    },
    Retrying {
        message: String,
        delay: Duration,
        discarded: bool,
    },
    RecordingStopped(String),
}

pub struct Snapshot {
    retained: crate::conversation::Retained,
    pub output: PathBuf,
    pub live: Arc<crate::tool::Live>,
    pub preferences: Arc<crate::preferences::Current>,
}

impl Snapshot {
    pub fn new(session: &Session) -> Self {
        Self {
            retained: session.journal().retained(),
            live: session.live(),
            preferences: session.preferences(),
            output: session.tool_context().artifacts().dir().to_owned(),
        }
    }

    pub fn entries(&self) -> impl Iterator<Item = Entry<'_>> {
        self.retained.entries()
    }

    #[must_use]
    pub fn reviews(&self) -> &VecDeque<Review> {
        &self.retained.reviews
    }
}

struct Batch {
    events: Vec<Event>,
    _slot: OwnedSemaphorePermit,
}

pub struct Receiver(mpsc::UnboundedReceiver<Batch>);

impl Receiver {
    pub async fn recv(&mut self) -> Option<Vec<Event>> {
        self.0.recv().await.map(|batch| batch.events)
    }

    pub fn try_recv(&mut self) -> Result<Vec<Event>, mpsc::error::TryRecvError> {
        self.0.try_recv().map(|batch| batch.events)
    }
}

pub(super) struct Events {
    queue: mpsc::UnboundedSender<Batch>,
    stream: Arc<Semaphore>,
}

impl Events {
    pub(super) fn channel() -> (Self, Receiver) {
        let (queue, receiver) = mpsc::unbounded_channel();
        (
            Self {
                queue,
                stream: Arc::new(Semaphore::new(8)),
            },
            Receiver(receiver),
        )
    }

    pub(super) async fn closed(&self) {
        self.queue.closed().await;
    }

    pub(super) fn send(&self, events: Vec<Event>, slot: OwnedSemaphorePermit) {
        if !events.is_empty() {
            let _ = self.queue.send(Batch {
                events,
                _slot: slot,
            });
        }
    }
}

enum Output<'a> {
    Interactive(&'a Events),
    Script {
        update: &'a mut (dyn FnMut(Update<'_>) -> Result<(), String> + Send),
        failed: &'a tokio::sync::Notify,
    },
}

pub(super) struct Report<'a> {
    output: Output<'a>,
    pending: Vec<Event>,
    rejected: Vec<Input>,
    error: Option<String>,
}

impl<'a> Report<'a> {
    fn new(output: Output<'a>) -> Self {
        Self {
            output,
            pending: Vec::new(),
            rejected: Vec::new(),
            error: None,
        }
    }

    pub(super) fn interactive(queue: &'a Events) -> Self {
        Self::new(Output::Interactive(queue))
    }

    pub(super) fn script(
        update: &'a mut (dyn FnMut(Update<'_>) -> Result<(), String> + Send),
        failed: &'a tokio::sync::Notify,
    ) -> Self {
        Self::new(Output::Script { update, failed })
    }

    pub(super) fn started(&mut self, cause: Cause, id: Option<InputId>) -> Result<(), String> {
        match &mut self.output {
            Output::Interactive(_) => self.pending.push(Event::Started(id)),
            Output::Script { update, .. } => update(Update::Started(cause))?,
        }
        Ok(())
    }

    pub(super) fn can_name(&self) -> bool {
        matches!(self.output, Output::Interactive(_)) && self.rejected.is_empty()
    }

    pub(super) fn flush_pending(&mut self) -> futures_util::future::BoxFuture<'_, ()> {
        if !self.pending.is_empty()
            && let Output::Interactive(queue) = self.output
        {
            if let Ok(slot) = queue.stream.clone().try_acquire_owned() {
                queue.send(std::mem::take(&mut self.pending), slot);
            } else {
                return Box::pin(async move {
                    if let Ok(slot) = queue.stream.clone().acquire_owned().await {
                        queue.send(std::mem::take(&mut self.pending), slot);
                    }
                });
            }
        }
        crate::ready_flush()
    }

    pub(super) async fn finish(
        &mut self,
        session: &mut Session,
        outcome: Outcome,
        source: &mut Source<'_>,
    ) -> Result<bool, String> {
        if let Outcome::Interrupt(_) = outcome {
            session.interrupt(&mut *self).await;
        }
        if let Some(error) = self.error.take() {
            return Err(error);
        }
        let closed = matches!(outcome, Outcome::Closed);
        if let Output::Script { update, .. } = &mut self.output {
            let outcome = match outcome {
                Outcome::Interrupt(_) => {
                    for _ in session.inbox().take() {
                        source.reject(Cause::User, "interrupted")?;
                    }
                    Completion::Interrupted
                }
                Outcome::Closed => Completion::Interrupted,
                Outcome::Ended(Some(error)) => Completion::Failed(error),
                Outcome::Ended(None) => Completion::Completed,
            };
            let context = session.tool_context();
            update(Update::Done {
                outcome,
                jobs_running: context.jobs.running_ids(),
                agents_active: context.agents().map_or(0, |agents| agents.active()),
            })?;
            return Ok(!closed);
        }
        match &outcome {
            Outcome::Ended(error) if error.is_some() || !self.rejected.is_empty() => {
                self.rejected.extend(session.inbox().pause(false));
            }
            Outcome::Interrupt(resend) => self.rejected.extend(session.inbox().pause(*resend)),
            _ => {}
        }
        let rejected = std::mem::take(&mut self.rejected);
        match outcome {
            Outcome::Closed => {}
            Outcome::Interrupt(resend) => {
                self.pending.push(Event::Interrupted { resend, rejected });
            }
            Outcome::Ended(error) => self.pending.push(Event::Ended { error, rejected }),
        }
        self.flush_pending().await;
        Ok(!closed)
    }
}

impl agent::Reporter for &mut Report<'_> {
    fn failed(&self) -> bool {
        self.error.is_some()
    }

    fn event(&mut self, event: AgentEvent<'_>) {
        if let Output::Script { update, failed } = &mut self.output {
            if self.error.is_none()
                && let Err(error) = update(Update::Event(event))
            {
                self.error = Some(error);
                failed.notify_one();
            }
            return;
        }
        match (self.pending.last_mut(), event) {
            (_, AgentEvent::InputRejected(input)) => self.rejected.push(input.clone()),
            (Some(Event::Text(before)), AgentEvent::Delta(Delta::Text(text)))
            | (Some(Event::Reasoning(before)), AgentEvent::Delta(Delta::Reasoning(text)))
            | (Some(Event::CompactionText(before)), AgentEvent::CompactionText(text)) => {
                before.push_str(text);
            }
            _ => self.pending.extend(owned_event(event)),
        }
    }

    fn flush(&mut self) -> futures_util::future::BoxFuture<'_, ()> {
        self.flush_pending()
    }
}

pub(super) fn owned_event(event: AgentEvent<'_>) -> Option<Event> {
    Some(match event {
        AgentEvent::InputAccepted(input) => Event::Delivering {
            text: input.text.clone(),
            skills: input.skills.clone(),
        },
        AgentEvent::Renamed(name) => Event::Renamed(name.to_owned()),
        AgentEvent::SkillAttached(skill) => Event::SkillAttached(skill.clone()),
        AgentEvent::Accounting(value) => Event::Accounting(value),
        AgentEvent::ProviderObservation(crate::provider::Observation::Limits(value)) => {
            Event::Limits(value)
        }
        AgentEvent::Review(review) => Event::Review(review.clone()),
        AgentEvent::Media(file) => Event::Media(file.clone()),
        AgentEvent::Approval(answer) => Event::Approval(answer.clone()),
        AgentEvent::Delta(Delta::MessageBoundary) => Event::MessageBoundary,
        AgentEvent::Delta(Delta::Text(text)) => Event::Text(text.to_owned()),
        AgentEvent::Delta(Delta::Reasoning(text)) => Event::Reasoning(text.to_owned()),
        AgentEvent::Delta(Delta::ToolBytes(bytes)) => Event::ToolBytes(bytes),
        AgentEvent::Delta(Delta::Generating(kind)) => Event::Generating(kind),
        AgentEvent::ToolStarted { call, live } => Event::ToolStarted {
            call: call.clone(),
            live,
        },
        AgentEvent::ToolFinished { result, .. } => Event::ToolFinished(Arc::clone(result)),
        AgentEvent::Compacting => Event::Compacting,
        AgentEvent::CompactingBytes(bytes) => Event::CompactingBytes(bytes),
        AgentEvent::CompactionNoop => Event::CompactionNoop,
        AgentEvent::CompactionText(text) => Event::CompactionText(text.to_owned()),
        AgentEvent::Compacted { report, summary } => Event::Compacted {
            report: report.to_owned(),
            summary: summary.to_owned(),
        },
        AgentEvent::Responded(usage) => Event::Responded(usage),
        AgentEvent::Notification(notification) => Event::Notification(notification.clone()),
        AgentEvent::Steered(text) => Event::Steered(text.to_owned()),
        AgentEvent::InputRejected(_) => return None,
        AgentEvent::RecordingStopped(reason) => Event::RecordingStopped(reason.to_owned()),
        AgentEvent::WaitingForReset { error, delay } => Event::WaitingForReset {
            message: error.to_string(),
            delay,
        },
        AgentEvent::Retrying {
            error,
            delay,
            discarded,
        } => Event::Retrying {
            message: error.to_string(),
            delay,
            discarded,
        },
    })
}
