use std::{num::NonZeroU64, sync::Arc, time::Duration};

use super::{Input, Submission, compact};
use crate::{
    history::{Notification, Review, ToolCall, ToolResult, Usage},
    provider::{self, Delta},
};

pub trait Reporter: Send {
    fn event(&mut self, event: Event<'_>);
    fn failed(&self) -> bool {
        false
    }
    fn flush(&mut self) -> futures_util::future::BoxFuture<'_, ()> {
        crate::ready_flush()
    }
}

impl dyn Reporter + '_ {
    pub(super) fn check(&self) -> Result<(), Error> {
        if self.failed() {
            return Err(Error::Context("event delivery failed".into()));
        }
        Ok(())
    }
}

impl<F: FnMut(Event<'_>) + Send> Reporter for F {
    fn event(&mut self, event: Event<'_>) {
        self(event);
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ContextBudget {
    window: NonZeroU64,
    compaction: crate::preferences::CompactionThreshold,
}

impl ContextBudget {
    #[must_use]
    pub const fn new(
        window: NonZeroU64,
        compaction: crate::preferences::CompactionThreshold,
    ) -> Self {
        Self { window, compaction }
    }

    #[must_use]
    pub const fn window(self) -> u64 {
        self.window.get()
    }

    #[must_use]
    pub fn compaction_threshold(self) -> u64 {
        compact::threshold(self.window(), self.compaction)
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct Accounting {
    pub context_tokens: u64,
    pub context_budget: Option<ContextBudget>,
    pub usage: super::UsageSummary,
}

#[derive(Clone, Copy)]
pub enum Event<'a> {
    Delta(Delta<'a>),
    ProviderObservation(provider::Observation),
    Review(&'a Review),
    Approval(&'a crate::approval::Answer),
    Compacting,
    CompactingBytes(usize),
    CompactionText(&'a str),
    CompactionNoop,
    Compacted {
        report: &'a str,
        summary: &'a str,
    },
    ToolStarted {
        call: &'a ToolCall,
        live: u64,
    },
    ToolFinished {
        call: &'a ToolCall,
        result: &'a Arc<ToolResult>,
    },
    Responded(Option<Usage>),
    Accounting(Accounting),
    Notification(&'a Notification),
    InputAccepted(&'a Input),
    Steered(&'a Submission),
    InputRejected(&'a Input),
    SkillAttached(&'a crate::history::Skill),
    Media(&'a crate::history::Media),
    RecordingStopped(&'a str),
    Renamed(&'a str),
    WaitingForReset {
        error: &'a provider::Error,
        delay: Duration,
    },
    Retrying {
        error: &'a provider::Error,
        delay: Duration,
        discarded: bool,
    },
}

#[derive(Debug, thiserror::Error)]
pub enum Error {
    #[error("{0}")]
    Model(#[from] provider::Error),
    #[error("{0}")]
    Unsupported(String),
    #[error("{0}")]
    Context(String),
    #[error("{0}")]
    UnknownWindow(String),
    #[error("cannot rename session: {0}")]
    Rename(String),
    #[error("{error}; it still does not fit after compacting; rewind or start a new session")]
    Overflow {
        #[source]
        error: provider::Error,
        discarded: bool,
    },
    #[error("turn stopped: an action was not approved")]
    NotApproved,
    #[error("model refused the turn")]
    Refused,
}

#[derive(Debug, Default, PartialEq, Eq)]
pub struct Finish {
    pub recording_notice: Option<String>,
    pub cleanup_error: Option<String>,
}
