mod exchange;
mod payloads;
mod recovery;
pub(crate) use exchange::Exchange;
pub(crate) use recovery::INTERRUPTED_BY_EXIT;

use std::{collections::VecDeque, sync::Arc};

use serde::{Deserialize, Serialize};

use crate::history::{Cost, Entry, Media, Message, Review, ToolCall, Usage, checkpoint};

#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct UsageSummary {
    pub last: Option<Usage>,
    pub output_tokens: Option<u64>,
    pub cost: Option<Cost>,
}

impl UsageSummary {
    fn observe(&mut self, message: &Message) {
        let usage = match message {
            Message::Assistant(assistant) => {
                self.last = assistant.usage;
                self.last
            }
            Message::Notification(note) => match note.kind {
                crate::history::NotificationKind::AgentEvent { usage, .. }
                | crate::history::NotificationKind::Swarm { usage, .. } => usage,
                _ => None,
            },
            _ => None,
        };
        if let Some(usage) = usage {
            self.output_tokens = Some(
                self.output_tokens
                    .unwrap_or(0)
                    .saturating_add(usage.output_tokens),
            );
            if let Some(cost) = usage.cost {
                self.cost = Some(self.cost.map_or(cost, |sum| sum + cost));
            }
        }
    }

    fn of(history: &[Message]) -> Self {
        let mut summary = Self::default();
        for message in history {
            summary.observe(message);
        }
        summary
    }
}

const MAX_REVIEW_BYTES: usize = 16 * 1024 * 1024;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct Estimate {
    pub(crate) messages: usize,
    pub(crate) tokens: u64,
}

pub(crate) type Repairs = Vec<(usize, Message)>;

#[derive(Clone, Copy)]
pub(crate) enum Anchor {
    Unmeasured,
    Reported { after: usize, usage: Usage },
    Checkpoint(Estimate),
}

#[derive(Clone, Copy)]
pub(crate) struct ModelContext<'a> {
    pub(crate) original: &'a Arc<Vec<Message>>,
    messages: &'a Arc<Vec<Message>>,
    anchor: Anchor,
    reports: &'a [(usize, Usage)],
    route: Option<(&'a crate::provider::Provider, &'a str)>,
    inserted: &'a [usize],
}

impl<'a> ModelContext<'a> {
    pub(crate) fn shared(self) -> &'a Arc<Vec<Message>> {
        self.messages
    }

    pub(crate) fn messages(self) -> &'a [Message] {
        self.messages
    }

    fn matches_route(self, after: usize) -> bool {
        self.route.is_none_or(|(provider, model)| matches!(&self.messages[after - 1], Message::Assistant(a) if a.provider == provider.name() && a.protocol == provider.protocol() && a.model == model))
    }

    pub(crate) fn measurements(self) -> impl Iterator<Item = Estimate> + 'a {
        self.reports
            .iter()
            .copied()
            .filter(move |&(after, _)| self.matches_route(after))
            .map(|(after, usage)| Estimate {
                messages: after,
                tokens: usage.input_tokens.saturating_add(usage.output_tokens),
            })
    }

    pub(crate) fn for_route(
        mut self,
        provider: &'a crate::provider::Provider,
        model: &'a str,
    ) -> Self {
        self.route = Some((provider, model));
        if let Anchor::Reported { after, .. } = self.anchor
            && !self.matches_route(after)
        {
            self.anchor = Anchor::Unmeasured;
        }
        self
    }

    pub(crate) fn anchor(self) -> Anchor {
        self.anchor
    }

    pub(crate) fn adjustments(self) -> impl Iterator<Item = &'a Message> {
        self.inserted.iter().map(move |&at| &self.messages[at])
    }
}

#[derive(Clone)]
struct Checkpoint {
    estimate: Estimate,
    inserted: Vec<usize>,
}

#[derive(Clone, Default)]
struct Reports {
    valid: Vec<(usize, Usage)>,
    // Whole-context accounting falls back to content (or its checkpoint) if
    // a repair invalidated its latest anchor. Earlier prefixes still have evidence.
    latest_invalidated: bool,
}

impl Reports {
    fn push(&mut self, after: usize, usage: Usage) {
        self.valid.push((after, usage));
        self.latest_invalidated = false;
    }

    fn repair(&mut self, at: usize) {
        let keep = self.valid.partition_point(|&(after, _)| after <= at);
        self.latest_invalidated |= keep < self.valid.len();
        self.valid.truncate(keep);
    }

    fn latest(&self) -> Option<(usize, Usage)> {
        if self.latest_invalidated {
            None
        } else {
            self.valid.last().copied()
        }
    }
}

#[derive(Clone, Default)]
enum Selected {
    #[default]
    Original,
    Compacted {
        messages: Arc<Vec<Message>>,
        checkpoint: Checkpoint,
        reports: Reports,
    },
}

impl Selected {
    fn reset_runtime(&mut self) {
        if let Self::Compacted {
            messages,
            checkpoint,
            ..
        } = self
            && let Some(Message::Checkpoint(saved)) = Arc::make_mut(messages)
                .iter_mut()
                .find(|m| matches!(m, Message::Checkpoint(_)))
        {
            let before = saved.estimated_tokens();
            Arc::make_mut(saved).state = "Python reset; bindings gone.".into();
            checkpoint.estimate.tokens = checkpoint
                .estimate
                .tokens
                .saturating_sub(before)
                .saturating_add(saved.estimated_tokens());
        }
    }

    fn repair_window(&mut self, window: Repairs) {
        if let Selected::Compacted {
            messages,
            checkpoint,
            reports,
        } = self
        {
            for (at, message) in window {
                reports.repair(at);
                if at < checkpoint.estimate.messages {
                    for previous in &mut checkpoint.inserted {
                        if *previous >= at {
                            *previous += 1;
                        }
                    }
                    checkpoint.inserted.push(at);
                    checkpoint.estimate.messages += 1;
                }
                Arc::make_mut(messages).insert(at, message);
            }
        }
    }
}

// A later summary must never survive a rewind into the turns it summarizes.
struct SavedSelection {
    through: usize,
    selected: Selected,
}

#[derive(Default)]
pub(crate) struct Conversation {
    history: Arc<Vec<Message>>,
    exchange: Exchange,
    attachments: Vec<Media>,
    serial_tail: bool,
    selected: Selected,
    checkpoints: Vec<SavedSelection>,
    // Valid provider measurements, indexed by the end of their original history.
    // Unlike assistant usage retained for billing, these are invalidated by repairs.
    reports: Reports,
    usage: UsageSummary,
    compactions: u64,
    reviews: Arc<VecDeque<Review>>,
    review_bytes: usize,
}

pub(crate) struct Retained {
    history: Arc<Vec<Message>>,
    summaries: Vec<(usize, Arc<str>)>,
    pub(crate) reviews: Arc<VecDeque<Review>>,
}

impl Retained {
    pub(crate) fn entries(&self) -> impl Iterator<Item = Entry<'_>> {
        entries(
            &self.history,
            self.summaries.iter().map(|(at, text)| (*at, text)),
        )
    }
}

fn entries<'a>(
    history: &'a [Message],
    summaries: impl Iterator<Item = (usize, &'a Arc<str>)>,
) -> impl Iterator<Item = Entry<'a>> {
    let mut summaries = summaries.peekable();
    let mut at = 0;
    std::iter::from_fn(move || {
        if let Some((_, summary)) = summaries.next_if(|(through, _)| *through == at) {
            return Some(Entry::Compact(summary));
        }
        let message = history.get(at)?;
        at += 1;
        Some(Entry::Message(message))
    })
}

impl Conversation {
    #[cfg(test)]
    pub(crate) fn of(history: Vec<Message>) -> Self {
        let mut conversation = Self::default();
        for message in history {
            conversation.push(message);
        }
        conversation
    }

    fn summaries(&self) -> impl Iterator<Item = (usize, &Arc<str>)> {
        self.checkpoints.iter().filter_map(|saved| {
            let Selected::Compacted { messages, .. } = &saved.selected else {
                return None;
            };
            Some((saved.through, &checkpoint(messages)?.summary))
        })
    }

    pub(crate) fn entries(&self) -> impl Iterator<Item = Entry<'_>> {
        entries(&self.history, self.summaries())
    }

    pub(crate) fn retained(&self) -> Retained {
        Retained {
            history: self.history.clone(),
            summaries: self
                .summaries()
                .map(|(at, text)| (at, text.clone()))
                .collect(),
            reviews: self.reviews.clone(),
        }
    }

    pub(crate) fn history(&self) -> &[Message] {
        &self.history
    }

    pub(crate) fn usage(&self) -> UsageSummary {
        self.usage
    }

    pub(crate) fn context(&self) -> ModelContext<'_> {
        let (messages, reports, checkpoint) = match &self.selected {
            Selected::Original => (&self.history, &self.reports, None),
            Selected::Compacted {
                messages,
                checkpoint,
                reports,
            } => (messages, reports, Some(checkpoint)),
        };
        let (anchor, inserted) = match (reports.latest(), checkpoint) {
            (Some((after, usage)), _) => (Anchor::Reported { after, usage }, &[][..]),
            (None, Some(checkpoint)) => (
                Anchor::Checkpoint(checkpoint.estimate),
                checkpoint.inserted.as_slice(),
            ),
            (None, None) => (Anchor::Unmeasured, &[][..]),
        };
        ModelContext {
            original: &self.history,
            messages,
            anchor,
            reports: &reports.valid,
            route: None,
            inserted,
        }
    }

    pub(crate) fn compactions(&self) -> u64 {
        self.compactions
    }

    pub(crate) fn reviews(&self) -> &VecDeque<Review> {
        &self.reviews
    }

    pub(crate) fn share_payloads(&mut self) {
        if let Selected::Compacted { messages, .. } = &mut self.selected {
            payloads::share_payloads(
                Arc::make_mut(&mut self.history).as_mut_slice(),
                Arc::make_mut(messages).as_mut_slice(),
            );
        }
    }

    pub(crate) fn replay(&mut self, messages: Vec<Message>, serial_tools: bool) {
        for message in messages {
            if !matches!(message, Message::ToolResult(_) | Message::Media(_)) {
                self.serial_tail = serial_tools && matches!(message, Message::Assistant(_));
            }
            self.push(message);
        }
    }

    pub(crate) fn exchange(&self) -> &Exchange {
        &self.exchange
    }

    pub(crate) fn dispatch(&mut self) -> Option<ToolCall> {
        self.exchange.dispatch(&self.history)
    }

    pub(crate) fn push(&mut self, message: Message) {
        match message {
            Message::Media(file)
                if file.call_id.is_some() && matches!(self.exchange, Exchange::Open(_)) =>
            {
                self.attachments.push(file);
                return;
            }
            other => self.append(other),
        }
        self.exchange.observe(&self.history);
        if !matches!(self.exchange, Exchange::Open(_)) {
            self.release_attachments();
        }
    }

    fn release_attachments(&mut self) {
        for file in std::mem::take(&mut self.attachments) {
            self.append(Message::Media(file));
        }
    }

    fn append(&mut self, message: Message) {
        self.usage.observe(&message);
        let usage = message.context_usage();
        if let Selected::Compacted {
            messages, reports, ..
        } = &mut self.selected
        {
            Arc::make_mut(messages).push(message.clone());
            if let Some(usage) = usage {
                reports.push(messages.len(), usage);
            }
        }
        if let Some(usage) = usage {
            self.reports.push(self.history.len() + 1, usage);
        }
        Arc::make_mut(&mut self.history).push(message);
    }

    pub(crate) fn rewind(&mut self, at: usize) {
        self.serial_tail = false;
        Arc::make_mut(&mut self.history).truncate(at);
        self.attachments.clear();
        self.exchange = Exchange::Closed;
        for end in 1..=self.history.len() {
            self.exchange.observe(&self.history[..end]);
        }
        self.usage = UsageSummary::of(&self.history);
        self.checkpoints.retain(|saved| saved.through <= at);
        self.reports.valid.retain(|(after, _)| *after <= at);
        self.reports.latest_invalidated = false;
        self.selected = if let Some(saved) = self.checkpoints.last() {
            let mut selected = saved.selected.clone();
            if let Selected::Compacted {
                messages, reports, ..
            } = &mut selected
            {
                let prefix = messages.len();
                Arc::make_mut(messages).extend_from_slice(&self.history[saved.through..]);
                let start = self
                    .reports
                    .valid
                    .partition_point(|&(after, _)| after <= saved.through);
                for &(after, usage) in &self.reports.valid[start..] {
                    reports.push(prefix + after - saved.through, usage);
                }
            }
            selected
        } else {
            Selected::Original
        };
        self.selected.reset_runtime();
        let kept = crate::history::call_ids(&self.history);
        Arc::make_mut(&mut self.reviews).retain(|review| kept.contains(review.call_id()));
        self.review_bytes = self.reviews.iter().map(crate::history::encoded_len).sum();
    }

    pub(crate) fn compact(&mut self, messages: Vec<Message>, checkpoint: Estimate) {
        let valid = messages[checkpoint.messages..]
            .iter()
            .enumerate()
            .filter_map(|(at, message)| match message {
                Message::Assistant(assistant) => assistant
                    .usage
                    .map(|usage| (checkpoint.messages + at + 1, usage)),
                _ => None,
            })
            .collect();
        self.selected = Selected::Compacted {
            messages: Arc::new(messages),
            checkpoint: Checkpoint {
                estimate: checkpoint,
                inserted: Vec::new(),
            },
            reports: Reports {
                valid,
                latest_invalidated: false,
            },
        };
        self.checkpoints.push(SavedSelection {
            through: self.history.len(),
            selected: self.selected.clone(),
        });
        self.compactions += 1;
    }

    pub(crate) fn repair(&mut self, history: Repairs, window: Repairs) {
        let changes_usage = history
            .iter()
            .any(|(_, message)| matches!(message, Message::Assistant(_)));
        for (at, message) in history {
            // Reports after an insertion measured a different prompt. Do not
            // restore them from saved assistant usage on rewind.
            self.reports.repair(at);
            for saved in &mut self.checkpoints {
                if at < saved.through {
                    saved.through += 1;
                }
            }
            Arc::make_mut(&mut self.history).insert(at, message);
        }
        if changes_usage {
            self.usage = UsageSummary::of(&self.history);
        }
        // Only the current checkpoint has this window's coordinates. Earlier
        // checkpoints remain valid summaries; history insertions shift their cutoffs.
        if let Some(saved) = self.checkpoints.last_mut()
            && let Selected::Compacted { messages, .. } = &saved.selected
        {
            let mut len = messages.len();
            let prefix = window
                .iter()
                .filter(|(at, _)| {
                    if *at < len {
                        len += 1;
                        true
                    } else {
                        false
                    }
                })
                .cloned()
                .collect();
            saved.selected.repair_window(prefix);
        }
        self.selected.repair_window(window);
        self.exchange = Exchange::Closed;
        self.release_attachments();
    }

    pub(crate) fn recover(&mut self, output: &str) -> (Repairs, Repairs) {
        let serial = std::mem::take(&mut self.serial_tail);
        let history = recovery::orphaned_calls(&self.history, output, serial);
        let window = match &self.selected {
            Selected::Original => Vec::new(),
            Selected::Compacted { messages, .. } => {
                recovery::orphaned_calls(messages, output, serial)
            }
        };
        self.repair(history.clone(), window.clone());
        (history, window)
    }

    pub(crate) fn resumed(&mut self) -> recovery::Recovered {
        self.selected.reset_runtime();
        let (repairs, window_repairs) = self.recover(recovery::INTERRUPTED_BY_EXIT);
        recovery::Recovered {
            repairs,
            window_repairs,
            notices: recovery::notices(&self.history),
        }
    }

    pub(crate) fn review(&mut self, review: Review) {
        self.review_bytes += crate::history::encoded_len(&review);
        let reviews = Arc::make_mut(&mut self.reviews);
        reviews.push_back(review);
        while self.review_bytes > MAX_REVIEW_BYTES
            && let Some(oldest) = reviews.pop_front()
        {
            self.review_bytes -= crate::history::encoded_len(&oldest);
        }
    }
}
