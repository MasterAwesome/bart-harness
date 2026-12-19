use std::sync::{Arc, Mutex, MutexGuard, Weak};

use super::{Error, Event, Reporter, Session};
use crate::history::InlineMedia;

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
            return Err(self.reject(reason));
        }
        Ok(Prepared {
            usage: InputSize::input(&self),
            input: self,
        })
    }

    pub fn reject(self, reason: impl Into<String>) -> RejectedInput {
        RejectedInput {
            input: self,
            reason: reason.into(),
        }
    }
}

#[derive(Debug)]
pub struct RejectedInput {
    pub input: Input,
    pub reason: String,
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
pub struct Submission(Arc<Prepared>);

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

#[derive(Default)]
struct Waiting {
    inputs: std::collections::VecDeque<Submission>,
    usage: InputSize,
}

impl Waiting {
    fn admit(&mut self, prepared: Prepared) -> Result<Submission, RejectedInput> {
        let mut total = self.usage;
        total.add(prepared.usage);
        if !total.fits() {
            return Err(prepared.input.reject(FULL));
        }
        self.usage = total;
        Ok(Submission(Arc::new(prepared)))
    }

    fn remove(&mut self, index: usize) -> Option<Submission> {
        let input = self.inputs.remove(index)?;
        self.usage.remove(input.0.usage);
        Some(input)
    }

    fn drain(&mut self) -> Vec<Submission> {
        let inputs: Vec<_> = self.inputs.drain(..).collect();
        for input in &inputs {
            self.usage.remove(input.0.usage);
        }
        inputs
    }
}

#[derive(Clone, Default)]
pub struct Inbox(Arc<Mutex<Waiting>>);

pub(super) struct HeldInput {
    inbox: Inbox,
    input: Submission,
    released: bool,
}

impl HeldInput {
    pub(super) fn input(&self) -> &Submission {
        &self.input
    }

    pub(super) fn release(mut self) -> Submission {
        self.released = true;
        self.input.clone()
    }
}

impl Drop for HeldInput {
    fn drop(&mut self) {
        let mut waiting = self.inbox.lock();
        if self.released {
            waiting.usage.remove(self.input.0.usage);
        } else {
            waiting.inputs.push_front(self.input.clone());
        }
    }
}

impl Inbox {
    pub fn push(&self, input: Input) -> Result<Submission, RejectedInput> {
        let prepared = input.prepare()?;
        let mut waiting = self.lock();
        let submitted = waiting.admit(prepared)?;
        waiting.inputs.push_back(submitted.clone());
        Ok(submitted)
    }

    fn hold(&self, input: Submission) -> HeldInput {
        HeldInput {
            inbox: self.clone(),
            input,
            released: false,
        }
    }

    pub(super) fn reserve(&self, input: Input) -> Result<HeldInput, RejectedInput> {
        let prepared = input.prepare()?;
        self.lock()
            .admit(prepared)
            .map(|accepted| self.hold(accepted))
    }

    pub(super) fn next(&self) -> Option<HeldInput> {
        let input = self.lock().inputs.pop_front()?;
        Some(self.hold(input))
    }

    #[must_use]
    pub fn withdraw(&self, id: &InputId) -> bool {
        let mut waiting = self.lock();
        let Some(index) = waiting
            .inputs
            .iter()
            .rposition(|pending| id.matches(pending))
        else {
            return false;
        };
        waiting.remove(index).is_some()
    }

    #[must_use]
    pub fn first(&self) -> Option<InputId> {
        self.lock().inputs.front().map(Submission::id)
    }

    fn claim(&self, first: &InputId) -> Option<HeldInput> {
        let mut waiting = self.lock();
        if !first.matches(waiting.inputs.front()?) {
            return None;
        }
        waiting.inputs.pop_front().map(|input| self.hold(input))
    }

    pub fn take(&self) -> Vec<Input> {
        let inputs = self.lock().drain();
        inputs.into_iter().map(Submission::into_input).collect()
    }

    pub fn is_empty(&self) -> bool {
        self.lock().inputs.is_empty()
    }

    fn lock(&self) -> MutexGuard<'_, Waiting> {
        self.0
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }
}

pub struct Turn<'a> {
    session: &'a mut Session,
    held: HeldInput,
}

impl Turn<'_> {
    #[must_use]
    pub fn submission(&self) -> &Submission {
        &self.held.input
    }

    pub async fn run(self, report: impl Reporter) -> Result<(), Error> {
        self.session.run_turn(self.held, report).await
    }
}

impl Session {
    pub fn next_turn(&mut self) -> Option<Turn<'_>> {
        let held = self.inbox.next()?;
        Some(Turn {
            session: self,
            held,
        })
    }

    pub fn claim(&mut self, first: &InputId) -> Option<Turn<'_>> {
        let held = self.inbox.claim(first)?;
        Some(Turn {
            session: self,
            held,
        })
    }

    pub async fn turn(&mut self, input: Input, mut on_event: impl Reporter) -> Result<(), Error> {
        match self.inbox.reserve(input) {
            Ok(held) => self.run_turn(held, on_event).await,
            Err(RejectedInput { input, reason }) => {
                on_event.event(Event::InputRejected(&input));
                on_event.flush().await;
                Err(Error::Context(reason))
            }
        }
    }
}
