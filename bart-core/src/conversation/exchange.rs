use crate::history::{Message, Part, ToolCall};

#[derive(Default)]
pub(crate) enum Exchange {
    #[default]
    Closed,
    Open(OpenStep),
    Incomplete,
}

pub(crate) struct OpenStep {
    assistant: usize,
    next: usize,
    dispatched: bool,
}

impl OpenStep {
    fn at(history: &[Message], assistant: usize, start: usize) -> Exchange {
        let Some(Message::Assistant(response)) = history.get(assistant) else {
            return Exchange::Incomplete;
        };
        match response
            .parts
            .iter()
            .enumerate()
            .skip(start)
            .find(|(_, part)| part.call().is_some())
        {
            Some((next, _)) => Exchange::Open(Self {
                assistant,
                next,
                dispatched: false,
            }),
            None => Exchange::Closed,
        }
    }

    pub(crate) fn remaining<'a>(
        &self,
        history: &'a [Message],
    ) -> impl Iterator<Item = &'a ToolCall> + use<'a> {
        let parts = match history.get(self.assistant) {
            Some(Message::Assistant(response)) => response.parts.as_slice(),
            _ => &[],
        };
        parts.iter().skip(self.next).filter_map(Part::call)
    }

    pub(crate) fn dispatched(&self) -> bool {
        self.dispatched
    }
}

impl Exchange {
    pub(crate) fn observe(&mut self, history: &[Message]) {
        let Some((message, before)) = history.split_last() else {
            return;
        };
        *self = match (&*self, message) {
            (Self::Closed, Message::Assistant(_)) => OpenStep::at(history, before.len(), 0),
            (Self::Open(step), Message::ToolResult(result))
                if step
                    .remaining(history)
                    .next()
                    .is_some_and(|call| call.id == result.call_id) =>
            {
                OpenStep::at(history, step.assistant, step.next + 1)
            }
            (_, Message::ToolResult(_)) | (Self::Open(_) | Self::Incomplete, _) => Self::Incomplete,
            (Self::Closed, _) => Self::Closed,
        };
    }

    pub(super) fn dispatch(&mut self, history: &[Message]) -> Option<ToolCall> {
        let Self::Open(step) = self else { return None };
        if step.dispatched {
            return None;
        }
        let call = step.remaining(history).next()?;
        step.dispatched = true;
        Some(call.clone())
    }
}
