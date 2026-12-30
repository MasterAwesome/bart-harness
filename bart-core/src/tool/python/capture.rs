use std::{fmt::Write as _, time::Duration};

use similar::TextDiff;

use super::{Refusal, host::End};
use crate::{
    history::InlineMedia,
    tool::{
        Diff, Output, Run, Status,
        output::{CellFiles, Collector, CommandName, StatusWriter},
    },
};

const DIFF_TIMEOUT: Duration = Duration::from_millis(100);

pub(super) struct Earlier {
    pub(super) cell: u64,
    pub(super) output: Box<Output>,
    pub(super) continued: bool,
}

pub(super) struct EarlierNotes {
    cell: u64,
    notes: String,
}

pub(super) struct Capture {
    pub(super) cell: u64,
    pub(super) continued: bool,
    pub(super) collector: Collector,
    pub(super) effects: Effects,
    pub(super) stream: crate::tool::live::Stream,
}

impl Capture {
    pub(super) fn new(files: CellFiles, live: &Run) -> Box<Self> {
        let (cell, collector, status) = files.into_parts();
        let effects = Effects::new(status, collector.budget());
        Box::new(Self {
            cell,
            continued: false,
            collector,
            effects,
            stream: live.progress().stream(),
        })
    }

    pub(super) fn inherit(&mut self, earlier: Earlier) -> EarlierNotes {
        self.collector.line(earlier.prefix().trim_end_matches('\n'));
        self.collector
            .line(&format!(r#"<cell id="{}" part="result"/>"#, self.cell));
        let output = *earlier.output;
        self.effects.jobs = output.jobs;
        self.effects.waited_jobs = output.waited_jobs;
        self.effects.media = output.media;
        self.effects.generated = output.generated;
        self.effects.diffs = output.diffs;
        EarlierNotes {
            cell: earlier.cell,
            notes: output.notes,
        }
    }

    pub(super) fn continuation(files: CellFiles, processes: u32, live: &Run) -> Box<Self> {
        let mut capture = Self::new(files, live);
        capture.continued = true;
        capture.effects.processes = processes;
        capture.collector.line(&format!(
            r#"<cell id="{}" part="continuation" from="earlier call"/>"#,
            capture.cell
        ));
        capture
    }

    pub(super) async fn finish(
        mut self: Box<Self>,
        end: End,
        timeout: Duration,
        restart: Option<&'static str>,
        prior: Option<EarlierNotes>,
    ) -> Output {
        let cell = self.cell;
        tokio::task::spawn_blocking(move || {
            self.stream.finish(|line| self.collector.line(line));
            let (mut text, delivery, saved) = self.collector.finish();
            let (notice, summaries) = self.effects.process_summaries.finish(text.len());
            // Trim trailing newlines only when all output fits. Otherwise the
            // displayed byte count must still match the text we kept.
            if delivery.is_empty() {
                text.truncate(text.trim_end_matches('\n').len());
            }
            let (mut notes, status) = result_notes(
                end,
                timeout,
                &self.effects.changed,
                restart,
                cell,
                !delivery.is_empty(),
            );
            for job in self.effects.launched {
                if !self.effects.waited_jobs.contains(&job) {
                    separate(&mut notes);
                    let _ = write!(notes, r#"<started job="{job}"/>"#);
                }
            }
            for summary in &summaries {
                separate(&mut notes);
                notes.push_str(summary);
            }
            if !notice.is_empty() {
                separate(&mut notes);
                notes.push_str(&notice);
            }

            if !delivery.is_empty() {
                separate(&mut notes);
                notes.push_str(&delivery);
            }
            for file in &self.effects.generated {
                separate(&mut notes);
                let _ = write!(
                    notes,
                    r#"<media ref="bart.media[{}]" type="{}"/>"#,
                    file.number,
                    crate::xml::attr(&file.media_type)
                );
            }
            notes.truncate(notes.trim_end_matches('\n').len());
            if let Some(EarlierNotes {
                cell: earlier,
                notes: prior,
            }) = prior.filter(|prior| !prior.notes.is_empty())
            {
                let current = std::mem::take(&mut notes);
                notes = format!(
                    "<cell id=\"{earlier}\" part=\"notes\"/>\n{}",
                    prior.trim_matches('\n')
                );
                if !current.is_empty() {
                    separate(&mut notes);
                    let _ = write!(notes, r#"<cell id="{cell}" part="notes"/>"#);
                    separate(&mut notes);
                    notes.push_str(&current);
                }
            }
            let prefix_len = Some(text.len());
            let text = crate::tool::output::render(&text, &notes);
            Output {
                notes,
                prefix_len,
                text,
                status,
                yield_swarm: self.effects.yield_swarm,
                jobs: self.effects.jobs,
                waited_jobs: self.effects.waited_jobs,
                media: self.effects.media,
                generated: self.effects.generated,
                saved: Some(saved),
                cell: Some(cell),
                diffs: self.effects.diffs,
                activities: crate::tool::Activities::default(),
            }
        })
        .await
        .unwrap_or_else(|_| Output {
            cell: Some(cell),
            ..Output::error(format!(
                r#"<cell id="{cell}">collection failed; effects may remain</cell>"#
            ))
        })
    }
}

fn result_notes(
    end: End,
    timeout: Duration,
    changed: &[String],
    restart: Option<&str>,
    cell: u64,
    clipped: bool,
) -> (String, Status) {
    let mut notes = restart.map_or_else(String::new, |reason| {
        format!(
            r#"<cell id="{cell}" python="restarted" reason="{}"/>"#,
            crate::xml::attr(reason)
        )
    });
    let seconds = timeout.as_secs();
    let status = match end {
        End::Done { failed: false, .. } => Status::Succeeded,
        _ => Status::Failed,
    };
    let (attributes, hint) = match end {
        End::Done {
            interrupted: false, ..
        } => {
            if status == Status::Succeeded || (!clipped && changed.is_empty()) {
                return (notes, status);
            }
            (r#"state="failed""#.to_owned(), "")
        }
        End::Done { failed, .. } => {
            let (state, hint) = if failed {
                ("failed", "The next cell has a fresh timer.")
            } else {
                ("completed", "")
            };
            (
                format!(
                    r#"state="{state}" timeout_s="{seconds}" interrupt="requested" python="retained""#
                ),
                hint,
            )
        }
        End::Cancelled => (r#"state="cancelled" python="retained""#.to_owned(), ""),
        End::Discarded => (r#"state="discarded" reason="restart""#.to_owned(), ""),
        End::TimedOut => (
            format!(r#"at_timeout="running" timeout_s="{seconds}""#),
            "New code waits for this cell unless you restart and discard Python state.",
        ),
        End::Broken(error) => (
            format!(
                r#"python="lost" error="{}""#,
                crate::xml::attr(&error.to_string())
            ),
            "The next cell starts a fresh interpreter.",
        ),
        End::Exited => (
            r#"python="lost" reason="exit""#.to_owned(),
            "The next cell starts a fresh interpreter.",
        ),
    };
    separate(&mut notes);
    let _ = write!(notes, r#"<cell id="{cell}" {attributes}"#);
    let report_effects = status == Status::Failed && !changed.is_empty();
    if report_effects || !hint.is_empty() {
        notes.push('>');
        notes.push_str(hint);
        if report_effects {
            if !hint.is_empty() {
                notes.push(' ');
            }
            let _ = write!(
                notes,
                "Changes not rolled back: {}",
                crate::xml::text(changed.join("; "))
            );
        }
        notes.push_str("</cell>");
    } else {
        notes.push_str("/>");
    }
    (notes, status)
}

impl Earlier {
    fn prefix(&self) -> String {
        let prefix = &self.output.text[..self.output.prefix_len.unwrap_or(self.output.text.len())];
        if self.continued {
            return prefix.to_owned();
        }
        let mut text = format!(r#"<cell id="{}" part="result"/>"#, self.cell);
        if !prefix.is_empty() {
            text.push('\n');
            text.push_str(prefix);
        }
        text
    }
}

pub(super) fn denied_prior(refusal: Refusal) -> Output {
    let Some(earlier) = refusal.earlier else {
        return Output::error(refusal.reason);
    };
    let prefix = earlier.prefix();
    let mut prior = *earlier.output;
    prior.cell = None;
    separate(&mut prior.notes);
    prior.notes.push_str(&refusal.reason);
    prior.prefix_len = Some(prefix.len());
    prior.text = crate::tool::output::render(&prefix, &prior.notes);
    prior.status = Status::Failed;
    prior
}

pub(super) struct ProcessSummaries {
    record: StatusWriter,
    lines: Vec<ProcessSummary>,
    bytes: usize,
    limit: usize,
    omitted: u64,
}

struct ProcessSummary {
    reference: String,
    heading: String,
    details: Option<String>,
    displayed_at: Option<usize>,
}

impl ProcessSummaries {
    const OMISSION_RESERVE: usize = 80;

    fn new(record: StatusWriter, budget: usize) -> Self {
        Self {
            record,
            lines: Vec::new(),
            bytes: 0,
            limit: (budget / 2).saturating_sub(Self::OMISSION_RESERVE),
            omitted: 0,
        }
    }

    fn push(&mut self, reference: CommandName, result: &crate::tool::process::ProgramResult) {
        match reference {
            CommandName::Job(_) => {
                if result.code != 0 {
                    self.note(reference, &reference.attributes(result.outcome), None);
                }
                return;
            }
            CommandName::Process { call, .. } => self.record.write(call, result),
        }
        let details = result.details();
        if result.outcome != crate::history::JobOutcome::Exit(0)
            || result.timed_out
            || details.is_some()
        {
            let mut problems = Vec::new();
            if result.timed_out {
                problems.push("timed out");
            }
            if let Some(details) = details.as_deref() {
                problems.push(details);
            }
            self.note(
                reference,
                &reference.attributes(result.outcome),
                (!problems.is_empty()).then(|| crate::xml::text(problems.join("; "))),
            );
        }
    }

    fn note(&mut self, reference: CommandName, attributes: &str, details: Option<String>) {
        let tag = match reference {
            CommandName::Process { .. } => "run",
            CommandName::Job(_) => "job",
        };
        let heading = match &details {
            Some(body) => format!("<{tag} {attributes}>{body}</{tag}>"),
            None => format!("<{tag} {attributes}/>"),
        };
        let bytes = heading.len() + 1;
        if self.omitted > 0 || self.lines.len() == 64 || self.bytes + bytes > self.limit {
            self.omitted += 1;
        } else {
            self.bytes += bytes;
            self.lines.push(ProcessSummary {
                reference: reference.reference(),
                heading,
                details,
                displayed_at: None,
            });
        }
    }

    pub(super) fn displayed(&mut self, reference: &str, end: usize) {
        if let Some(summary) = self
            .lines
            .iter_mut()
            .rev()
            .find(|s| s.reference == reference)
        {
            summary.displayed_at.get_or_insert(end);
        }
    }

    fn finish(self, shown: usize) -> (String, Vec<String>) {
        let mut lines = Vec::new();
        for summary in self.lines {
            if summary.displayed_at.is_none_or(|end| end > shown) {
                lines.push(summary.heading);
            } else if let Some(details) = summary.details {
                lines.push(format!(
                    r#"<warning ref="{}">{details}</warning>"#,
                    summary.reference
                ));
            }
        }
        let notice = self.record.finish(self.omitted);
        (notice, lines)
    }
}

pub(super) struct Effects {
    pub(super) process_summaries: ProcessSummaries,
    pub(super) processes: u32,
    pub(super) yield_swarm: bool,
    jobs: Vec<u32>,
    launched: Vec<u32>,
    waited_jobs: Vec<u32>,
    media: Vec<InlineMedia>,
    pub(super) generated: Vec<crate::history::Media>,
    pub(super) changed: Vec<String>,
    pub(super) diffs: Vec<Diff>,
}

impl Effects {
    pub(super) fn launched(&mut self, id: u32) {
        self.jobs.push(id);
        self.launched.push(id);
    }

    pub(super) fn command(
        &mut self,
        name: CommandName,
        result: &crate::tool::process::ProgramResult,
    ) {
        match name {
            CommandName::Process { .. } => self.jobs.extend(result.adopted),
            CommandName::Job(id) if self.waited_jobs.contains(&id) => return,
            CommandName::Job(id) => self.waited_jobs.push(id),
        }
        self.process_summaries.push(name, result);
    }

    pub(super) fn attach(&mut self, file: InlineMedia) -> Result<(), String> {
        let bytes = self
            .media
            .iter()
            .map(|item| item.bytes().len())
            .sum::<usize>();
        if self.media.len() >= 16 || bytes + file.bytes().len() > crate::history::MAX_MEDIA_BYTES {
            return Err("a cell can show at most 16 files totaling 32 MiB".into());
        }
        self.media.push(file);
        Ok(())
    }

    fn new(status: StatusWriter, budget: usize) -> Self {
        Self {
            process_summaries: ProcessSummaries::new(status, budget),
            processes: 0,
            yield_swarm: false,
            jobs: Vec::new(),
            launched: Vec::new(),
            waited_jobs: Vec::new(),
            media: Vec::new(),
            generated: Vec::new(),
            changed: Vec::new(),
            diffs: Vec::new(),
        }
    }
}

pub(super) fn diff(path: String, before: &str, after: &str) -> Option<Diff> {
    let mut config = TextDiff::configure();
    config.timeout(DIFF_TIMEOUT);
    let (old, new) = (line_bound(before), line_bound(after));
    let changes = if old + new <= (before.len() + after.len()) / size_of::<[&str; 2]>() {
        config
            .newline_terminated(true)
            .diff_slices(&lines(before, old), &lines(after, new))
    } else {
        config.diff_lines(before, after)
    };
    let hunks = changes.unified_diff().context_radius(3).to_string();
    (!hunks.is_empty()).then_some(Diff { path, hunks })
}

fn line_bound(text: &str) -> usize {
    let bytes = text.as_bytes();
    memchr::memchr_iter(b'\n', bytes).count()
        + memchr::memchr_iter(b'\r', bytes).count()
        + usize::from(!text.is_empty() && !text.ends_with(['\r', '\n']))
}

fn lines(text: &str, capacity: usize) -> Vec<&str> {
    let bytes = text.as_bytes();
    let mut start = 0;
    let mut lines = Vec::with_capacity(capacity);
    for at in memchr::memchr2_iter(b'\n', b'\r', bytes) {
        if bytes[at] == b'\r' && bytes.get(at + 1) == Some(&b'\n') {
            continue;
        }
        lines.push(&text[start..=at]);
        start = at + 1;
    }
    if start < text.len() {
        lines.push(&text[start..]);
    }
    lines
}

pub(super) fn separate(text: &mut String) {
    text.truncate(text.trim_end_matches('\n').len());
    if !text.is_empty() {
        text.push('\n');
    }
}
