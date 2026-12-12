use std::sync::{Arc, Mutex, MutexGuard};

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
        file.label = format!("[attachment {}]", self.media.len() + 1);
        if !InputSize::draft(&self.text, self.media.iter().chain([&file]))
            .with_pastes(file.label.len() + self.pasted_bytes)
            .fits()
        {
            return Err(FULL.into());
        }
        self.text.push_str(&file.label);
        self.media.push(file);
        Ok(())
    }

    pub fn resolve_skill(&mut self) -> Result<(), String> {
        if self.skills.is_empty()
            && let Some(skill) = super::skills::resolve(&self.text)?
        {
            self.skills.push(skill);
        }
        Ok(())
    }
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
        Self::draft(&input.text, &input.media).with_pastes(
            input.pasted_bytes.saturating_add(
                input
                    .skills
                    .iter()
                    .map(|skill| skill.text.len())
                    .sum::<usize>(),
            ),
        )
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
}

pub fn fits<'a>(inputs: impl IntoIterator<Item = &'a Input>, draft: InputSize) -> bool {
    let mut usage = InputSize::default();
    for input in inputs {
        usage.add(InputSize::input(input));
    }
    usage.add(draft);
    usage.fits()
}

#[derive(Default)]
struct Waiting {
    inputs: std::collections::VecDeque<Input>,
    usage: InputSize,
}

#[derive(Clone, Default)]
pub struct Inbox(Arc<Mutex<Waiting>>);

pub(super) struct HeldInput {
    inbox: Inbox,
    input: Option<Input>,
    usage: InputSize,
}

impl HeldInput {
    pub(super) fn input(&self) -> &Input {
        self.input.as_ref().expect("reserved input")
    }
    pub(super) fn release(mut self) -> Input {
        self.input.take().expect("reserved input")
    }
}

impl Drop for HeldInput {
    fn drop(&mut self) {
        let mut waiting = self.inbox.lock();
        if let Some(input) = self.input.take() {
            waiting.inputs.push_front(input);
        } else {
            waiting.usage.remove(self.usage);
        }
    }
}

impl Inbox {
    pub fn push(&self, input: Input) -> Result<(), Input> {
        let mut waiting = self.lock();
        let mut usage = waiting.usage;
        usage.add(InputSize::input(&input));
        if !usage.fits() {
            return Err(input);
        }
        waiting.usage = usage;
        waiting.inputs.push_back(input);
        Ok(())
    }

    pub(super) fn reserve(&self, input: Input) -> Result<HeldInput, Input> {
        let mut waiting = self.lock();
        let usage = InputSize::input(&input);
        let mut total = waiting.usage;
        total.add(usage);
        if !total.fits() {
            return Err(input);
        }
        waiting.usage = total;
        Ok(HeldInput {
            inbox: self.clone(),
            input: Some(input),
            usage,
        })
    }

    pub fn pop(&self) -> Option<Input> {
        let mut waiting = self.lock();
        let input = waiting.inputs.pop_front()?;
        waiting.usage.remove(InputSize::input(&input));
        Some(input)
    }

    pub(super) fn next(&self) -> Option<HeldInput> {
        let input = self.lock().inputs.pop_front()?;
        let usage = InputSize::input(&input);
        Some(HeldInput {
            inbox: self.clone(),
            input: Some(input),
            usage,
        })
    }

    pub fn remove(&self, input: &Input) -> Option<Input> {
        let mut waiting = self.lock();
        let index = waiting
            .inputs
            .iter()
            .rposition(|pending| pending == input)?;
        let input = waiting.inputs.remove(index)?;
        waiting.usage.remove(InputSize::input(&input));
        Some(input)
    }

    pub fn take(&self) -> Vec<Input> {
        let mut waiting = self.lock();
        let inputs: Vec<_> = waiting.inputs.drain(..).collect();
        for input in &inputs {
            waiting.usage.remove(InputSize::input(input));
        }
        inputs
    }

    pub fn is_empty(&self) -> bool {
        self.lock().inputs.is_empty()
    }

    fn lock(&self) -> MutexGuard<'_, Waiting> {
        self.0.lock().expect(crate::NOT_POISONED)
    }
}
