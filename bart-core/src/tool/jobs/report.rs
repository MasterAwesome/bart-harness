use super::{COMBINED_EXCERPT_BYTES, Notice};
use std::{fmt::Write as _, io::ErrorKind};

use crate::history::{Notification, NotificationKind};
use crate::tool::{
    execution::Argv,
    output::{self, CaptureFailure, JobReport, SaveProblem, SavedLog},
    process::JobStatus,
};

pub(super) enum Pending {
    Plain(Notification),
    Agent(Notice),
    Matched {
        id: u32,
        body: String,
        partial: bool,
    },
    Finished(Box<Finished>),
}

impl Pending {
    fn render(self, grant: usize) -> Notification {
        match self {
            Self::Plain(note) => note,
            Self::Agent(notice) => notice.render(grant),
            Self::Matched { id, body, partial } => {
                let text = if grant < body.len() {
                    format!(r#"<match job="{id}" preview="omitted"/>"#)
                } else if body.is_empty() {
                    format!(r#"<match job="{id}"/>"#)
                } else {
                    let attr = if partial { r#" partial="true""# } else { "" };
                    format!("<match job=\"{id}\"{attr}>\n{body}\n</match>")
                };
                Notification {
                    text: text.into(),
                    kind: NotificationKind::JobMatched { id },
                }
            }
            Self::Finished(job) => job.render(grant),
        }
    }
}

pub(super) fn render_batch(pending: Vec<Pending>) -> Vec<Notification> {
    let mut priority = Vec::new();
    let mut successes = Vec::new();
    for (index, item) in pending.iter().enumerate() {
        match item {
            Pending::Agent(Notice::Tagged { body, .. }) => priority.push((body.len(), index)),
            Pending::Agent(Notice::SwarmFinished(batch)) => {
                if let Some(reports) = &batch.reports {
                    priority.push((reports.len(), index));
                }
            }
            Pending::Plain(_) | Pending::Agent(Notice::Reply(_)) => (),
            Pending::Matched { body, .. } => priority.push((body.len(), index)),
            Pending::Finished(job) => {
                let group = if job.report.priority || job.result_problem.is_some() {
                    &mut priority
                } else {
                    &mut successes
                };
                group.push((job.report.excerpt.len(), index));
            }
        }
    }
    let mut remaining = COMBINED_EXCERPT_BYTES;
    let mut grants = vec![0; pending.len()];
    for mut group in [priority, successes] {
        group.sort_unstable();
        for (pos, &(need, index)) in group.iter().enumerate() {
            let grant = need.min(remaining / (group.len() - pos));
            grants[index] = grant;
            remaining -= grant;
        }
    }
    pending
        .into_iter()
        .zip(grants)
        .map(|(item, grant)| item.render(grant))
        .collect()
}

pub(super) struct Finished {
    pub(super) id: u32,
    pub(super) command: Argv,
    pub(super) status: JobStatus,
    pub(super) report: JobReport,
    pub(super) result_problem: Option<SaveProblem>,
}

impl Finished {
    pub(super) fn render(self, grant: usize) -> Notification {
        let id = self.id;
        let report = self.report;
        let excerpt = output::trim_excerpt_to_bytes(&report.excerpt, grant);
        let mut notes = Vec::new();
        let status = &self.status;
        let mut problems = Vec::new();
        if status.timed_out {
            problems.push("timed out");
        }
        if status.cancelled {
            problems.push("cancelled");
        }
        if status.status_unavailable && status.outcome != crate::history::JobOutcome::Unknown {
            problems.push("exit status unavailable");
        }
        if status.cleanup == super::Cleanup::Unconfirmed {
            problems.push("cleanup unconfirmed; processes may still be running");
        }
        if !problems.is_empty() {
            notes.push(crate::xml::line("warning", problems.join("; ")));
        }
        if let Some(failure) = &report.capture_failure {
            let cause = match failure {
                CaptureFailure::Read(_) => "reading output failed",
                CaptureFailure::DrainDeadline => "output did not finish in time",
            };
            notes.push(crate::xml::line(
                "output",
                format!("capture incomplete: {cause}; total size unknown"),
            ));
        }
        storage_notes(&mut notes, &report, self.result_problem);
        let mut attrs = output::CommandName::Job(id).attributes(status.outcome);
        if report.saved.bytes > 0 && report.excerpt.is_empty() {
            attrs.push_str(r#" preview="blank""#);
        } else if excerpt.is_empty() && !report.excerpt.is_empty() {
            attrs.push_str(r#" preview="omitted""#);
        } else if report.truncated || excerpt.len() < report.excerpt.len() {
            let _ = write!(attrs, r#" tail="{}""#, excerpt.lines().count());
        }
        let body = output::render(excerpt, &notes.join("\n"));
        let text = if body.is_empty() {
            format!("<job {attrs}/>")
        } else {
            format!("<job {attrs}>\n{body}\n</job>")
        };
        Notification {
            text: text.into(),
            kind: NotificationKind::JobFinished {
                id,
                outcome: self.status.outcome,
                command: self.command.label(),
                capture: report.saved,
            },
        }
    }
}

pub(super) fn storage_reason(problem: SaveProblem) -> &'static str {
    match problem {
        SaveProblem::FileLimit => "file size limit reached",
        SaveProblem::SessionLimit => "session storage limit reached",
        SaveProblem::Io(ErrorKind::NotFound) => "storage location missing",
        SaveProblem::Io(ErrorKind::PermissionDenied | ErrorKind::ReadOnlyFilesystem) => {
            "storage not writable"
        }
        SaveProblem::Io(ErrorKind::StorageFull | ErrorKind::QuotaExceeded) => "storage full",
        SaveProblem::Io(ErrorKind::AlreadyExists) => "file already exists",
        SaveProblem::Io(ErrorKind::TimedOut) => "saving timed out",
        SaveProblem::Io(_) | SaveProblem::Other => "save failed",
    }
}

fn storage_notes(notes: &mut Vec<String>, report: &JobReport, result: Option<SaveProblem>) {
    let mut groups: Vec<(SaveProblem, Vec<&str>)> = Vec::new();
    let mut add = |problem: SaveProblem, effect| {
        if let Some((_, effects)) = groups.iter_mut().find(|(cause, _)| *cause == problem) {
            effects.push(effect);
        } else {
            groups.push((problem, vec![effect]));
        }
    };
    match report.saved_log {
        SavedLog::Complete => (),
        SavedLog::Partial(problem) => add(problem, "saved log may be incomplete"),
        SavedLog::Missing(problem) => add(problem, "log unavailable"),
    }
    let streams = report.stream_failures;
    if let [Some(problem), Some(second), Some(third)] = streams
        && problem == second
        && second == third
    {
        add(problem, "raw output incomplete");
    } else {
        for (problem, effect) in streams.into_iter().zip([
            "stdout incomplete",
            "stderr incomplete",
            "combined output incomplete",
        ]) {
            if let Some(problem) = problem {
                add(problem, effect);
            }
        }
    }
    if let Some(problem) = result {
        add(problem, "saved result unavailable");
    }
    for (problem, effects) in groups {
        notes.push(crate::xml::line(
            "output",
            format!("{}: {}", storage_reason(problem), effects.join("; ")),
        ));
    }
}
