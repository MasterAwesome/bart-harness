use std::sync::{Arc, Mutex, MutexGuard, Weak};
use tokio_util::sync::CancellationToken;

use crate::{
    history::InlineMedia,
    session::{Envelope, Incoming},
};

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Input {
    pub text: String,
    pub media: Vec<InlineMedia>,
    pub pasted_bytes: usize,
    pub skills: Vec<crate::history::Skill>,
}

impl From<String> for Input {
    fn from(text: String) -> Self {
        Self {
            text,
            media: Vec::new(),
            pasted_bytes: 0,
            skills: Vec::new(),
        }
    }
}

impl Input {
    pub fn with_files(text: String, paths: Vec<std::path::PathBuf>) -> Result<Self, String> {
        let mut input = Self::from(text);
        for path in paths {
            input.attach(&path)?;
        }
        Ok(input)
    }

    pub fn attach(&mut self, path: &std::path::Path) -> Result<(), String> {
        if self.media.len() >= MAX_ATTACHMENTS {
            return Err(FULL.into());
        }
        let mut file = InlineMedia::read(path)?;
        file.label = format!(r#"<attachment n="{}"/>"#, self.media.len() + 1);
        if !InputSize::draft(&self.text, self.media.iter().chain([&file]))
            .with_pastes(file.label.len().saturating_add(self.pasted_bytes))
            .fits()
        {
            return Err(FULL.into());
        }
        self.text.push_str(&file.label);
        self.media.push(file);
        Ok(())
    }

    pub fn resolve_skill(&mut self) -> Result<(), String> {
        let first_label = self.media.first().map(|file| file.label.as_str());
        if self.skills.is_empty()
            && let Some(skill) = super::skills::resolve(&self.text, first_label)?
        {
            self.skills.push(skill);
        }
        Ok(())
    }

    fn prepare(mut self) -> Result<Prepared, RejectedInput> {
        if let Err(reason) = self.resolve_skill() {
            return Err(self.reject(InputError::Invalid(reason)));
        }
        Ok(Prepared {
            usage: InputSize::input(&self),
            input: self,
        })
    }

    #[must_use]
    pub fn reject(self, reason: InputError) -> RejectedInput {
        RejectedInput {
            input: self,
            reason,
        }
    }
}

#[derive(Debug)]
pub struct RejectedInput {
    pub input: Input,
    pub reason: InputError,
}

#[derive(Debug, PartialEq, Eq, thiserror::Error)]
pub enum InputError {
    #[error("the session is not running")]
    Closed,
    #[error("{FULL}")]
    Full,
    #[error("the turn stopped; send the input again")]
    Paused,
    #[error("{0}")]
    Invalid(String),
}

const MAX_BYTES: usize = 32 * 1024 * 1024;
const MAX_ATTACHMENTS: usize = 16;
const MAX_INPUTS: usize = 64;
pub const FULL: &str =
    "pending input budget exceeded (32 MiB, 16 attachments or 64 messages); input not accepted";

#[derive(Clone, Copy, Default)]
pub struct InputSize {
    bytes: usize,
    media: usize,
    inputs: usize,
}

impl InputSize {
    fn input(input: &Input) -> Self {
        let extra = input
            .skills
            .iter()
            .fold(input.pasted_bytes, |bytes, skill| {
                bytes.saturating_add(skill.text.len())
            });
        Self::draft(&input.text, &input.media).with_pastes(extra)
    }

    pub fn draft<'a>(
        text: &str,
        media: impl IntoIterator<Item = &'a crate::history::InlineMedia>,
    ) -> Self {
        let mut size = Self {
            bytes: text.len(),
            media: 0,
            inputs: 1,
        };
        for image in media {
            size.bytes = size
                .bytes
                .saturating_add(image.bytes().len() + image.label.len() + image.media_type().len());
            size.media += 1;
        }
        size
    }

    #[must_use]
    pub fn with_pastes(mut self, bytes: usize) -> Self {
        self.bytes = self.bytes.saturating_add(bytes);
        self
    }

    fn add(&mut self, other: Self) {
        self.bytes = self.bytes.saturating_add(other.bytes);
        self.media = self.media.saturating_add(other.media);
        self.inputs = self.inputs.saturating_add(other.inputs);
    }

    fn remove(&mut self, other: Self) {
        self.bytes -= other.bytes;
        self.media -= other.media;
        self.inputs -= other.inputs;
    }

    fn fits(self) -> bool {
        self.bytes <= MAX_BYTES && self.media <= MAX_ATTACHMENTS && self.inputs <= MAX_INPUTS
    }

    pub fn remaining<'a>(mut self, pending: impl IntoIterator<Item = &'a Input>) -> Option<usize> {
        for input in pending {
            self.add(Self::input(input));
        }
        self.fits().then(|| MAX_BYTES - self.bytes)
    }
}

#[derive(Clone)]
pub struct Submission(Arc<Prepared>, Delivery);

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Delivery {
    Send,
    Steer,
    FollowUp,
}

pub struct InputId(Weak<Prepared>);

impl InputId {
    #[must_use]
    pub fn matches(&self, submitted: &Submission) -> bool {
        std::ptr::eq(self.0.as_ptr(), Arc::as_ptr(&submitted.0))
    }
}

#[derive(Clone)]
struct Prepared {
    input: Input,
    usage: InputSize,
}

impl Submission {
    #[must_use]
    pub fn delivery(&self) -> Delivery {
        self.1
    }

    #[must_use]
    pub fn id(&self) -> InputId {
        InputId(Arc::downgrade(&self.0))
    }

    #[must_use]
    pub fn into_input(self) -> Input {
        Arc::unwrap_or_clone(self.0).input
    }
}

impl std::ops::Deref for Submission {
    type Target = Input;

    fn deref(&self) -> &Input {
        &self.0.input
    }
}

enum Pending {
    Input(Submission, Option<bool>),
    Control(Box<Envelope>, Option<bool>),
}

impl Pending {
    fn input(&self) -> Option<&Submission> {
        match self {
            Self::Input(input, _) => Some(input),
            Self::Control(..) => None,
        }
    }
}

#[derive(Default)]
struct Waiting {
    active: bool,
    switching: Option<CancellationToken>,
    items: std::collections::VecDeque<Pending>,
    paused: bool,
    closed: bool,
    usage: InputSize,
}

impl Waiting {
    fn eligible(&self, start: usize, first: bool) -> Option<usize> {
        if self.paused {
            return None;
        }
        let mut follow_up = None;
        for (index, item) in self.items.iter().enumerate().skip(start) {
            let Some(input) = item.input() else { break };
            if input.delivery() != Delivery::FollowUp {
                return Some(index);
            }
            if first {
                follow_up.get_or_insert(index);
            }
        }
        follow_up
    }

    fn interrupt(&mut self, resend: bool) {
        let target = self
            .items
            .iter()
            .enumerate()
            .find_map(|(index, item)| match item {
                Pending::Input(..) => self.eligible(index, true),
                Pending::Control(envelope, _) => envelope.is_compact().then_some(index),
            });
        if let Some(Pending::Input(_, cancel) | Pending::Control(_, cancel)) =
            target.and_then(|index| self.items.get_mut(index))
        {
            *cancel = Some(resend);
        }
    }

    fn pop(&mut self, index: usize) -> Option<Submission> {
        self.items.get(index)?.input()?;
        match self.items.remove(index)? {
            Pending::Input(input, _) => Some(input),
            Pending::Control(..) => None,
        }
    }

    fn admit(
        &mut self,
        prepared: Prepared,
        delivery: Delivery,
    ) -> Result<Submission, RejectedInput> {
        if self.closed {
            return Err(prepared.input.reject(InputError::Closed));
        }
        let mut total = self.usage;
        total.add(prepared.usage);
        if !total.fits() {
            return Err(prepared.input.reject(InputError::Full));
        }
        self.usage = total;
        Ok(Submission(Arc::new(prepared), delivery))
    }

    fn drain(&mut self, all: bool) -> Vec<Submission> {
        let mut removed = Vec::new();
        self.items.retain(|item| {
            let Some(input) = item.input() else {
                return true;
            };
            if !all && input.delivery() == Delivery::FollowUp {
                return true;
            }
            self.usage.remove(input.0.usage);
            removed.push(input.clone());
            false
        });
        removed
    }
}

#[derive(Default)]
struct Mailbox {
    waiting: Mutex<Waiting>,
    changed: tokio::sync::Notify,
}

#[derive(Clone, Default)]
pub(crate) struct Inbox(Arc<Mailbox>);

pub(crate) struct HeldInput {
    inbox: Inbox,
    input: Submission,
    restore: bool,
}

impl HeldInput {
    pub(crate) fn start(&mut self) -> InputId {
        self.input.1 = Delivery::Send;
        self.input.id()
    }

    pub(super) fn input(&self) -> &Submission {
        &self.input
    }

    pub(super) fn release(mut self) -> Submission {
        self.restore = false;
        self.input.clone()
    }
}

impl Drop for HeldInput {
    fn drop(&mut self) {
        let mut waiting = self.inbox.lock();
        if self.restore {
            waiting
                .items
                .push_front(Pending::Input(self.input.clone(), None));
            self.inbox.0.changed.notify_one();
        } else {
            waiting.usage.remove(self.input.0.usage);
        }
    }
}

impl Inbox {
    pub(crate) fn push(&self, input: Input) -> Result<Submission, RejectedInput> {
        self.submit(input, Delivery::Send)
    }

    pub(crate) fn submit(
        &self,
        input: Input,
        delivery: Delivery,
    ) -> Result<Submission, RejectedInput> {
        let prepared = input.prepare()?;
        let mut waiting = self.lock();
        if waiting
            .switching
            .as_ref()
            .is_some_and(CancellationToken::is_cancelled)
            || waiting.paused && delivery == Delivery::Steer
        {
            return Err(prepared.input.reject(InputError::Paused));
        }
        let submitted = waiting.admit(prepared, delivery)?;
        waiting.paused = false;
        waiting
            .items
            .push_back(Pending::Input(submitted.clone(), None));
        drop(waiting);
        self.0.changed.notify_one();
        Ok(submitted)
    }

    pub(crate) fn control<T>(
        &self,
        value: T,
        envelope: impl FnOnce(T) -> Envelope,
    ) -> Result<(), T> {
        let mut waiting = self.lock();
        if waiting.closed {
            return Err(value);
        }
        waiting
            .items
            .push_back(Pending::Control(Box::new(envelope(value)), None));
        drop(waiting);
        self.0.changed.notify_one();
        Ok(())
    }

    pub(crate) fn close(&self) {
        let mut waiting = self.lock();
        waiting.closed = true;
        waiting.items.retain(|item| item.input().is_some());
    }

    pub(crate) fn interrupt(&self, resend: bool, signal: &tokio::sync::watch::Sender<bool>) {
        let mut waiting = self.lock();
        if waiting.active {
            signal.send_replace(resend);
        } else {
            waiting.interrupt(resend);
        }
    }

    pub(crate) fn cancel_switch(&self) {
        let mut waiting = self.lock();
        if waiting.active {
            return;
        }
        let mut switching = waiting.switching.is_some();
        for item in &waiting.items {
            let Pending::Control(command, _) = item else {
                return;
            };
            if command.is_compact() {
                return;
            }
            switching |= command.is_switch();
        }
        if switching {
            waiting.switching.get_or_insert_default().cancel();
        }
    }

    pub(super) async fn switch_cancelled(&self) {
        let token = self.lock().switching.clone();
        match token {
            Some(token) => token.cancelled().await,
            None => std::future::pending().await,
        }
    }

    pub(crate) fn switched(&self) {
        self.lock().switching = None;
    }

    pub(crate) fn try_wake(&self) -> bool {
        let mut waiting = self.lock();
        if waiting
            .items
            .iter()
            .any(|item| !waiting.paused || item.input().is_none())
        {
            return false;
        }
        waiting.active = true;
        true
    }

    pub(crate) fn idle(&self) {
        self.lock().active = false;
    }

    fn try_receive(&self) -> Option<Incoming> {
        let mut waiting = self.lock();
        if !waiting.active
            && let Some(index) = waiting.eligible(0, true)
        {
            if let Pending::Input(_, cancel) = waiting.items.get_mut(index)?
                && let Some(resend) = cancel.take()
            {
                return Some(Incoming::Interrupt(resend));
            }
            let input = waiting.pop(index)?;
            waiting.active = true;
            return Some(Incoming::Turn(self.hold(input)));
        }
        let index = waiting
            .items
            .iter()
            .position(|item| item.input().is_none())?;
        let Pending::Control(envelope, cancel) = waiting.items.remove(index)? else {
            return None;
        };
        if !waiting.active && envelope.is_switch() {
            waiting.switching.get_or_insert_default();
        }
        if !waiting.active && envelope.is_compact() {
            if let Some(resend) = cancel {
                return Some(Incoming::Interrupt(resend));
            }
            waiting.active = true;
        }
        Some(Incoming::Control(*envelope))
    }

    pub(crate) async fn receive(&self) -> Incoming {
        loop {
            if let Some(incoming) = self.try_receive() {
                return incoming;
            }
            self.0.changed.notified().await;
        }
    }

    pub(crate) fn pause(&self, resend: bool) -> Vec<Input> {
        let inputs = {
            let mut waiting = self.lock();
            if resend
                && waiting
                    .items
                    .iter()
                    .filter_map(Pending::input)
                    .any(|input| input.delivery() != Delivery::FollowUp)
            {
                return Vec::new();
            }
            waiting.paused = true;
            waiting.drain(false)
        };
        inputs.into_iter().map(Submission::into_input).collect()
    }

    pub(crate) fn pending(&self) -> Vec<Submission> {
        self.lock()
            .items
            .iter()
            .filter_map(Pending::input)
            .cloned()
            .collect()
    }

    fn hold(&self, input: Submission) -> HeldInput {
        HeldInput {
            inbox: self.clone(),
            input,
            restore: true,
        }
    }

    pub(super) fn reserve(&self, input: Input) -> Result<HeldInput, RejectedInput> {
        let prepared = input.prepare()?;
        let input = self.lock().admit(prepared, Delivery::Send)?;
        Ok(HeldInput {
            inbox: self.clone(),
            input,
            restore: false,
        })
    }

    pub(crate) fn next(&self) -> Option<HeldInput> {
        let mut waiting = self.lock();
        let index = waiting.eligible(0, false)?;
        waiting.pop(index).map(|input| self.hold(input))
    }

    #[must_use]
    pub(crate) fn withdraw(&self, id: &InputId) -> bool {
        let mut waiting = self.lock();
        let Some(input) = waiting
            .items
            .iter()
            .position(|item| item.input().is_some_and(|x| id.matches(x)))
            .and_then(|index| waiting.pop(index))
        else {
            return false;
        };
        waiting.usage.remove(input.0.usage);
        true
    }

    pub(crate) fn take(&self) -> Vec<Input> {
        let inputs = self.lock().drain(true);
        inputs.into_iter().map(Submission::into_input).collect()
    }

    pub(crate) fn is_empty(&self) -> bool {
        self.lock().eligible(0, false).is_none()
    }

    fn lock(&self) -> MutexGuard<'_, Waiting> {
        self.0
            .waiting
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }
}
