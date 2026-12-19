use std::io::ErrorKind;

use crate::history::{Notification, NotificationKind};
use crate::tool::{
    execution::Argv,
    output::{self, CaptureFailure, JobReport, SaveProblem, SavedLog},
    process::JobStatus,
};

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
        if let Some(summary) = preview(id, &report, excerpt) {
            notes.push(summary);
        }
        if let Some(failure) = &report.capture_failure {
            let cause = match failure {
                CaptureFailure::Read(_) => "reading output failed",
                CaptureFailure::DrainDeadline => "output did not finish in time",
            };
            notes.push(bart!(
                Output,
                "capture incomplete: {cause}; total size unknown"
            ));
        }
        storage_notes(&mut notes, &report, self.result_problem);
        let body = output::render(excerpt, &notes.join("\n"));
        let mut text = heading(id, &self.command, &self.status);
        if !body.is_empty() {
            text.push('\n');
            text.push_str(&body);
        }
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

fn heading(id: u32, command: &Argv, status: &JobStatus) -> String {
    let display = command.display();
    let first = display.lines().next().unwrap_or_default();
    let mut summary = first[..first.floor_char_boundary(200)].to_owned();
    if summary.len() < display.len() {
        summary.push_str(" …");
    }
    let mut state = format!("{} after {:.1}s", status.outcome.label(), status.elapsed);
    if status.timed_out {
        state.push_str("; timed out");
    }
    if status.cancelled {
        state.push_str("; cancelled");
    }
    if status.status_unavailable {
        state.push_str("; exit status unavailable");
    }
    if status.cleanup == super::Cleanup::Unconfirmed {
        state.push_str("; cleanup unconfirmed; processes may still be running");
    }
    bart!(Ref, "job[{id}] {state}; {summary}")
}

fn preview(id: u32, report: &JobReport, excerpt: &str) -> Option<String> {
    let total = report.saved.bytes;
    if total == 0 {
        return report
            .saved
            .is_complete()
            .then(|| bart!(Output, "empty output"));
    }
    let shown = excerpt.len();
    let summary = if report.excerpt.is_empty() {
        format!("{total} bytes of blank output captured")
    } else if excerpt.is_empty() {
        "preview omitted".to_owned()
    } else if !report.truncated && shown == report.excerpt.len() {
        return None;
    } else if report.capture_failure.is_some() {
        format!("last {shown} captured bytes shown")
    } else {
        format!("last {shown}/{total} bytes shown")
    };
    Some(match report.saved_log {
        SavedLog::Missing(_) => bart!(Output, "{summary}"),
        SavedLog::Complete | SavedLog::Partial(_) => {
            bart!(Output, "{summary}; read(job[{id}], offset=-50)")
        }
    })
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
        notes.push(bart!(
            Output,
            "{}: {}",
            storage_reason(problem),
            effects.join("; ")
        ));
    }
}
