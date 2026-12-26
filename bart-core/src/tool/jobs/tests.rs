use super::*;
use crate::history::AgentOutcome;

#[tokio::test(start_paused = true)]
async fn cleanup_deadline_does_not_claim_reserved_scopes_stopped() {
    let jobs = Arc::new(Jobs::after(0));
    let reserved = jobs
        .reserve(&super::super::execution::Argv::parse(vec!["unsettled scope".into()]).unwrap())
        .unwrap();
    jobs.stop_all();
    assert!(reserved.cancel.is_cancelled());
    let cleanup = jobs.settled().await;
    assert_eq!(cleanup, Cleanup::Unconfirmed);
    assert!(cleanup.notice().contains("some may remain"));
    assert!(jobs.keep_background().await.is_err());
    drop(reserved);
    assert_eq!(jobs.settled().await, Cleanup::Settled);
}

#[tokio::test]
async fn finished_jobs_keep_their_result_when_background_jobs_are_released() {
    use crate::tool::{
        Confinement, Escape,
        process::Launch,
        test_support::{TempDir, context},
    };
    let dir = TempDir::new("finished-job-handoff");
    let context = context(dir.path(), Confinement::Unrestricted, 1000);
    let request = Request::parse(
        serde_json::json!({"argv": ["sh", "-c", "printf finished; exit 7"]}),
        Escape::Withheld,
    )
    .unwrap();
    let started = context
        .jobs
        .start_command(request, &context, Launch::Session)
        .await
        .unwrap();
    assert_eq!(context.jobs.settled().await, Cleanup::Settled);
    context.jobs.keep_background().await.unwrap();
    let Snapshot::Finished(result) = context.jobs.snapshot(started.id, &context).await.unwrap()
    else {
        panic!("job still running");
    };
    assert_eq!(result.code, 7);
    let notices = context.jobs.take_notifications();
    assert!(notices.iter().any(|notice| matches!(notice.kind,
        NotificationKind::JobFinished { id, .. } if id == started.id)));
    assert!(
        !notices
            .iter()
            .any(|notice| matches!(notice.kind, NotificationKind::JobDetached { .. }))
    );
    let path = dir.path().join(format!("spill/job-{}.stdout", started.id));
    assert_eq!(std::fs::read(path).unwrap(), b"finished");
}

#[tokio::test]
async fn running_jobs_are_detached_without_a_completion_notification() {
    use crate::tool::{
        Confinement, Escape,
        process::Launch,
        test_support::{TempDir, context},
    };
    let dir = TempDir::new("running-job-handoff");
    let context = context(dir.path(), Confinement::Unrestricted, 1000);
    let request = Request::parse(
        serde_json::json!({"argv": ["sh", "-c", "while [ ! -e release ]; do sleep .01; done; echo done > finished"]}),
        Escape::Withheld,
    ).unwrap();
    let started = context
        .jobs
        .start_command(request, &context, Launch::Session)
        .await
        .unwrap();
    let result = context.jobs.keep_background().await;
    std::fs::write(dir.path().join("release"), "").unwrap();
    result.unwrap();
    assert_eq!(context.jobs.running_count(), 0);
    let notices = context.jobs.take_notifications();
    assert!(notices.iter().any(|notice| matches!(notice.kind,
        NotificationKind::JobDetached { id } if id == started.id)));
    assert!(
        !notices
            .iter()
            .any(|notice| matches!(notice.kind, NotificationKind::JobFinished { .. }))
    );
    tokio::time::timeout(std::time::Duration::from_secs(5), async {
        while !dir.path().join("finished").exists() {
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
    })
    .await
    .unwrap();
}

async fn start_script(context: &Context, script: &str, notify: Option<&str>) -> u32 {
    let args = serde_json::json!({"argv": ["sh", "-c", script], "notify": notify});
    context
        .jobs
        .start_command(
            Request::parse(args, crate::tool::Escape::Withheld).unwrap(),
            context,
            crate::tool::process::Launch::Session,
        )
        .await
        .unwrap()
        .id
}

#[tokio::test]
async fn large_job_notifications_keep_the_real_tail_and_full_log() {
    use crate::tool::{
        Confinement,
        test_support::{TempDir, context},
    };
    let dir = TempDir::new("job-tail-large");
    let context = context(dir.path(), Confinement::Unrestricted, 48 * 1024);
    let script = "i=0; while [ $i -lt 3000 ]; do printf 'pad-%04d-xxxxxxxxxxxxxxxx\\n' $i; i=$((i+1)); done; echo FINAL-$i";
    let ok = start_script(&context, script, None).await;
    let fail = start_script(&context, &format!("{script}; exit 3"), None).await;
    let empty = start_script(&context, "true", None).await;
    assert_eq!(context.jobs.settled().await, Cleanup::Settled);
    let notices = context.jobs.take_notifications();
    let find = |target| {
        notices
            .iter()
            .find(|n| n.terminal_job() == Some(target))
            .unwrap()
    };
    for (id, count, exit) in [(ok, 8, 0), (fail, 35, 3)] {
        let note = find(id);
        assert!(note.text.contains(&format!(r#"exit="{exit}""#)));
        assert!(note.text.contains(&format!(r#"tail="{count}""#)));
        let full = std::fs::read_to_string(dir.path().join(format!("spill/job-{id}.log"))).unwrap();
        assert!(full.starts_with("pad-0000-") && full.ends_with("FINAL-3000\n"));
        assert!(full.len() > 48 * 1024);
        let lines: Vec<_> = full.lines().collect();
        let shown: Vec<_> = note
            .text
            .lines()
            .filter(|l| l.starts_with("pad-") || l.starts_with("FINAL-"))
            .collect();
        assert_eq!(shown, &lines[lines.len() - count..]);
    }
    assert_eq!(
        find(empty).text.as_ref(),
        format!(r#"<job id="{empty}" exit="0"/>"#)
    );
}

#[tokio::test]
async fn log_save_failure_stays_independent_from_process_exit_status() {
    use crate::tool::{
        Confinement,
        test_support::{TempDir, context},
    };
    let dir = TempDir::new("job-save-failure");
    let context = context(dir.path(), Confinement::Unrestricted, 48 * 1024);
    context.artifacts.exhaust_quota();
    let id = start_script(&context, "echo SAVED_STATUS_OK; exit 7", None).await;
    assert_eq!(context.jobs.settled().await, Cleanup::Settled);
    let notices = context.jobs.take_notifications();
    let note = notices
        .iter()
        .find(|n| n.terminal_job() == Some(id))
        .unwrap();
    assert!(
        matches!(
            note.kind,
            NotificationKind::JobFinished {
                outcome: crate::history::JobOutcome::Exit(7),
                ..
            }
        ),
        "{:?}",
        note.kind
    );
    assert!(note.text.lines().any(|line| line == "SAVED_STATUS_OK"));
    assert_eq!(note.text.matches("session storage limit").count(), 1);
    assert!(note.text.contains("log unavailable"));
    assert!(note.text.contains("saved result unavailable"));
    assert!(!note.text.contains("read(bart.jobs["));
}

#[test]
fn match_excerpt_preserves_late_and_oversized_matches_within_200_bytes() {
    let late = format!("{}NEEDLE{}", "a".repeat(400), "b".repeat(200));
    let start = late.find("NEEDLE").unwrap();
    let slice = match_excerpt(&late, start..start + 6, MATCHED_LINE_BYTES);
    assert!(slice.len() <= MATCHED_LINE_BYTES);
    assert!(slice.contains("NEEDLE"), "{slice}");
    assert!(!slice.starts_with("NEEDLE") && !slice.ends_with("NEEDLE"));

    let unicode = format!("{}MATCH{}", "😀".repeat(120), "😀".repeat(120));
    let start = unicode.find("MATCH").unwrap();
    let slice = match_excerpt(&unicode, start..start + 5, MATCHED_LINE_BYTES);
    assert!(slice.len() <= MATCHED_LINE_BYTES);
    assert!(slice.contains("😀MATCH😀"), "{slice}");

    let huge_match = format!("prefix-{}", "m".repeat(300));
    let slice = match_excerpt(&huge_match, 7..307, MATCHED_LINE_BYTES);
    assert_eq!(slice.len(), MATCHED_LINE_BYTES);
    assert!(slice.chars().all(|c| c == 'm'));
    assert_eq!(slice, &huge_match[7..7 + MATCHED_LINE_BYTES]);
}

#[tokio::test]
async fn agent_results_arrive_in_full_without_using_process_slots() {
    let jobs = Jobs::after(0);
    for id in 1..=4 {
        jobs.post(Notice::reply(
            ("tester", "generation"),
            id,
            AgentOutcome::Completed,
            None,
            &"界".repeat(2000),
            id == 4,
        ));
    }
    assert_eq!(jobs.running_count(), 0);
    jobs.dismiss_finished(&[1, 2, 3, 4]);
    assert!(jobs.agent_wake());
    let notes = jobs.take_notifications();
    assert_eq!(notes.len(), 4);
    for (index, note) in notes.into_iter().enumerate() {
        assert!(
            matches!(note.kind, NotificationKind::AgentEvent { oneoff, .. } if oneoff == (index == 3))
        );
        assert!(note.text.contains(&"界".repeat(2000)));
    }
    assert!(!jobs.has_notifications());
}

#[tokio::test]
async fn mixed_batch_shares_one_budget_and_preserves_unrecoverable_output() {
    use crate::history::JobOutcome;
    use crate::tool::{
        Confinement,
        test_support::{TempDir, context},
    };
    let dir = TempDir::new("job-batch");
    let context = context(dir.path(), Confinement::Unrestricted, 48 * 1024);
    let success = start_script(&context, "printf '%01024d\\n' 0", None).await;
    let mut failures = Vec::new();
    for _ in 0..4 {
        failures.push(
            start_script(
                &context,
                "printf '%03072dREADY\\n' 0; exit 3",
                Some("READY"),
            )
            .await,
        );
    }
    assert_eq!(context.jobs.settled().await, Cleanup::Settled);
    context.artifacts.exhaust_quota();
    let unsaved = start_script(&context, "printf '%03072dANSWER\\n' 0", None).await;
    assert_eq!(context.jobs.settled().await, Cleanup::Settled);
    context.jobs.post(Notice::reply(
        ("review", "gen"),
        1,
        AgentOutcome::Completed,
        None,
        "reviewed",
        false,
    ));
    assert!(context.jobs.agent_wake());
    let mut notes = context.jobs.take_notifications();
    assert!(notes.pop().unwrap().text.contains("reviewed"));
    let mut bytes = 0;
    let mut matched = Vec::new();
    let mut finished = Vec::new();
    for note in notes {
        let body = &note.text;
        let zeros = body.split(|c| c != '0').map(str::len).max().unwrap();
        match note.kind {
            NotificationKind::JobMatched { id } => {
                matched.push(id);
                assert!(body.contains("READY"));
                assert_eq!(zeros + "READY".len(), MATCHED_LINE_BYTES);
                bytes += zeros + "READY".len();
            }
            NotificationKind::JobFinished {
                id,
                outcome,
                capture,
                ..
            } => {
                finished.push(id);
                if id == success {
                    assert!(body.contains(r#"preview="omitted""#));
                    assert!(body.contains(&format!(r#"id="{id}""#)));
                } else if id == unsaved {
                    assert_eq!(outcome, JobOutcome::Exit(0));
                    assert!(!capture.is_complete());
                    assert!(body.contains("ANSWER"));
                    assert!(!body.contains("read(bart.jobs["));
                    bytes += zeros + "ANSWER".len();
                } else {
                    assert_eq!(outcome, JobOutcome::Exit(3));
                    assert!(body.contains("READY"));
                    assert!(zeros > 1024);
                    bytes += zeros + "READY".len();
                }
            }
            _ => panic!("unexpected notification: {note:?}"),
        }
    }
    matched.sort_unstable();
    assert_eq!(matched, failures);
    finished.sort_unstable();
    assert_eq!(finished, [vec![success], failures, vec![unsaved]].concat());
    assert!(bytes <= COMBINED_EXCERPT_BYTES, "{bytes}");
}

#[tokio::test]
async fn adopted_command_retains_the_real_tail_across_exit_and_descendant_output() {
    use crate::tool::{
        Confinement,
        output::{CommandName, CommandOutput},
        process::{Launch, Process},
        test_support::{TempDir, context},
    };
    let dir = TempDir::new("job-adopted-tail");
    let context = context(dir.path(), Confinement::Unrestricted, 48 * 1024);
    let command = super::super::execution::Argv::parse(vec![
        "sh".into(),
        "-c".into(),
        "i=0; while [ $i -lt 2500 ]; do printf 'pre-%04d-xxxxxxxxxxxxxxxx\n' $i; i=$((i+1)); done; (while [ ! -e release ]; do sleep 0.01; done; echo DESCENDANT_TAIL) &".into(),
    ])
    .unwrap();
    let collector = CommandOutput::open_run(
        48 * 1024,
        &context.artifacts,
        CommandName::Process { cell: 1, call: 1 },
    )
    .unwrap();
    let live = context.live.start("adopt", "adopt", None);
    let process = Process::spawn(&command, &context, Launch::Session)
        .await
        .unwrap();
    let result = process
        .finish_result(
            collector,
            live.progress(),
            std::time::Duration::from_secs(10),
        )
        .await
        .unwrap();
    let job_id = result.adopted.expect("adopted job");
    std::fs::write(dir.path().join("release"), "").unwrap();
    assert_eq!(context.jobs.settled().await, Cleanup::Settled);
    let notices = context.jobs.take_notifications();
    let note = notices
        .iter()
        .find(|n| matches!(n.kind, NotificationKind::JobFinished { id, .. } if id == job_id))
        .unwrap();
    assert!(note.text.contains("DESCENDANT_TAIL"), "{}", note.text);
    assert!(note.text.contains(r#"tail=""#), "{}", note.text);
}

#[tokio::test]
async fn failed_log_finalization_does_not_claim_empty_output() {
    use crate::tool::{
        Confinement,
        test_support::{TempDir, context},
    };
    let dir = TempDir::new("job-finalize-failure");
    let context = context(dir.path(), Confinement::Unrestricted, 48 * 1024);
    let id = start_script(&context, "while [ ! -e go ]; do sleep 0.01; done", None).await;
    std::fs::rename(&context.spill_dir, dir.path().join("moved")).unwrap();
    std::fs::write(dir.path().join("go"), "").unwrap();
    assert_eq!(context.jobs.settled().await, Cleanup::Settled);
    let notes = context.jobs.take_notifications();
    let note = notes.iter().find(|n| n.terminal_job() == Some(id)).unwrap();
    assert_eq!(note.text.matches("storage location missing").count(), 1);
    assert!(note.text.contains("saved result unavailable"));
    assert!(!note.text.contains("os error"));
    assert!(!note.text.contains("_file.path"));
    let entry = context
        .live
        .jobs()
        .into_iter()
        .find(|job| job.job == Some(id))
        .unwrap();
    let detail = context.live.snapshot(entry.id).unwrap();
    assert!(detail.output.contains("result not saved"));
    assert!(note.text.ends_with("</job>"), "{}", note.text);
}

#[tokio::test]
async fn a_failed_raw_stream_preserves_program_diagnostics_and_the_saved_log() {
    use crate::tool::{
        Confinement,
        test_support::{TempDir, context},
    };
    let dir = TempDir::new("job-stream-failure");
    let context = context(dir.path(), Confinement::Unrestricted, 48 * 1024);
    std::fs::write(context.spill_dir.join("job-1.stderr"), "existing").unwrap();
    let id = start_script(
        &context,
        "echo 'compiler: bad value (os error 22)' >&2; exit 4",
        None,
    )
    .await;
    assert_eq!(context.jobs.settled().await, Cleanup::Settled);
    let notes = context.jobs.take_notifications();
    let note = notes.iter().find(|n| n.terminal_job() == Some(id)).unwrap();
    assert!(
        note.text
            .lines()
            .any(|line| line == "compiler: bad value (os error 22)")
    );
    assert!(note.text.contains("stderr incomplete"));
    assert!(!note.text.contains("stdout incomplete"));
    assert!(!note.text.contains("log unavailable"));
    assert!(!note.text.contains("cannot save stream"));
    let Snapshot::Finished(result) = context.jobs.snapshot(id, &context).await.unwrap() else {
        panic!("job still running");
    };
    assert_eq!(result.code, 4);
    assert!(result.stderr_file.incomplete.is_some());
    assert!(result.output_file.is_complete());
}

#[tokio::test]
async fn capture_and_cleanup_uncertainty_survive_without_internal_error_text() {
    use crate::history::{ArtifactOmission, Completeness, JobOutcome};
    use crate::tool::{
        Confinement,
        execution::Argv,
        output::CaptureFailure,
        process::JobStatus,
        test_support::{TempDir, context},
    };
    let dir = TempDir::new("job-unknown-capture");
    let context = context(dir.path(), Confinement::Unrestricted, 48 * 1024);
    let mut collector = CommandOutput::open_job(48 * 1024, &context.artifacts, 1)
        .await
        .unwrap();
    collector.line("processed 3 records");
    let diagnostic = "internal diagnostic".repeat(1000);
    collector.capture_failed(CaptureFailure::Read(std::io::Error::other(
        diagnostic.clone(),
    )));
    let job = Finished {
        id: 1,
        command: Argv::parse(vec!["import".into()]).unwrap(),
        status: JobStatus {
            outcome: JobOutcome::Unknown,
            cancelled: false,
            timed_out: false,
            cleanup: Cleanup::Unconfirmed,
            status_unavailable: true,
        },
        report: collector.finish_job(false),
        result_problem: Some(SaveProblem::Other),
    };
    let note = job.render(1024);
    assert!(note.text.contains(r#"outcome="unknown""#));
    assert!(note.text.contains("processes may still be running"));
    assert!(note.text.contains("processed 3 records"));
    assert!(note.text.contains("capture incomplete"));
    assert!(note.text.contains("saved result unavailable"));
    assert!(!note.text.contains("internal diagnostic"));
    let NotificationKind::JobFinished { capture, .. } = note.kind else {
        panic!("missing completion")
    };
    assert_eq!(
        capture.completeness,
        Completeness::Incomplete(ArtifactOmission::CaptureFailed(diagnostic))
    );
}
