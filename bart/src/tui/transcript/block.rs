use super::*;

pub(in crate::tui) struct Block {
    pub(super) kind: Kind,
    pub(in crate::tui) rows: Arc<Vec<RenderRow>>,
}

pub(super) struct JobRow {
    pub(super) detail: DetailSequence,
    pub(super) label: Clean,
    pub(super) outcome: Outcome,
    pub(super) subject: Clean,
    pub(super) nested: bool,
}

pub(super) enum Outcome {
    Command(JobOutcome),
    Agent(AgentOutcome),
}

pub(super) enum Kind {
    User,
    Prose(u64),
    Reasoning,
    Tools { calls: Vec<Call>, nested: bool },
    Job(JobRow),
    Diff,
    Notice,
    Compaction,
}

impl Block {
    pub(super) fn new(kind: Kind, text: impl Into<RenderText>) -> Self {
        Self {
            kind,
            rows: Arc::new(text.into().lines),
        }
    }

    pub(in crate::tui) fn layout_dependent(&self) -> bool {
        matches!(&self.kind, Kind::Tools { calls, .. } if !calls.is_empty())
            || matches!(self.kind, Kind::Job(_) | Kind::Reasoning)
    }

    pub(in crate::tui) fn rows(
        &self,
        width: u16,
        reasoning: crate::preferences::ReasoningText,
    ) -> std::borrow::Cow<'_, [RenderRow]> {
        if matches!(self.kind, Kind::Reasoning)
            && reasoning != crate::preferences::ReasoningText::Inline
        {
            return std::borrow::Cow::Borrowed(&[]);
        }
        if let Kind::Job(job) = &self.kind {
            let mut rows = Vec::new();
            if self.rows.first().is_some_and(RenderRow::is_blank) {
                rows.push(RenderRow::literal(Line::default()));
            }
            rows.push(job_row(
                job,
                width,
                job.nested && reasoning == crate::preferences::ReasoningText::Inline,
            ));
            return rows.into();
        }
        if let Kind::Tools { calls, nested } = &self.kind
            && !calls.is_empty()
        {
            let mut rows = Vec::new();
            if self.rows.first().is_some_and(RenderRow::is_blank) {
                rows.push(RenderRow::literal(Line::default()));
            }
            rows.extend(tools(
                calls,
                None,
                width,
                0,
                *nested && reasoning == crate::preferences::ReasoningText::Inline,
            ));
            return rows.into();
        }
        std::borrow::Cow::Borrowed(&self.rows)
    }
    pub(super) fn bytes(&self) -> usize {
        let extra: usize = match &self.kind {
            Kind::Job(job) => size_of::<JobRow>() + job.label.len() + job.subject.len(),
            Kind::Tools { calls, .. } => calls
                .iter()
                .map(|call| {
                    size_of::<Call>()
                        + call.id.len()
                        + call.subject.name.len()
                        + call.subject.rest.len()
                        + call
                            .result
                            .as_ref()
                            .map_or(0, |result| result.summary.len())
                })
                .sum(),
            _ => 0,
        };
        size_of::<Self>() + self.rows.iter().map(RenderRow::bytes).sum::<usize>() + extra
    }
}
