use super::*;
use crate::tool::test_support::TempDir;

impl Storage {
    pub(in crate::tool) fn exhaust_quota(&self) {
        *self.usage.lock().unwrap() = MAX_SESSION_BYTES;
    }
}

#[tokio::test]
async fn a_huge_unicode_line_shows_an_exact_prefix_and_saves_the_whole_capture() {
    let dir = TempDir::new("output-clip");
    let budget = 16 * 1024 + 3;
    let storage = Storage::open(dir.path(), None).unwrap();
    let mut collector =
        Collector::new(budget, &storage, crate::tool::output::Name::Output(2)).unwrap();
    let line = "😀".repeat(16 * 1024);
    collector.line(&line);
    let path = collector.path().to_path_buf();
    let (text, notes, complete) = collector.finish();
    assert!(complete.is_complete());
    assert!(
        text.len() < budget + 200,
        "{} bytes under a {budget}-byte budget",
        text.len()
    );
    assert_eq!(text, line[..16 * 1024]);
    assert_eq!(
        notes,
        "<output omitted-bytes=\"49153\" next=\"bart.cells[2].remaining()\"/>\n"
    );
    assert!(!text.contains("<output "));
    assert_eq!(
        render("output", "\nfirst note\n\nsecond note\n"),
        "output\n\nfirst note\n\nsecond note"
    );
    let full = fs::read_to_string(path).unwrap();
    assert_eq!(full, format!("{line}\n"), "the file keeps it whole");
    let mut combined = text;
    let mut pages = 0;
    while combined.len() < full.len() {
        let page = storage.remaining(2, budget).await.unwrap();
        assert!(!page.text.is_empty());
        assert!(page.text.len() + page.notice.len() + 2 <= budget);
        combined.push_str(&page.text);
        pages += 1;
    }
    assert!(pages >= 3);
    assert_eq!(combined, full);
    assert!(storage.remaining(2, budget).await.unwrap().text.is_empty());
    assert!(
        storage
            .remaining(99, budget)
            .await
            .err()
            .unwrap()
            .contains("read(bart.cells[99].output)")
    );
    let mut collector = Collector::new(4096, &storage, Name::Output(3)).unwrap();
    collector.line("heading");
    collector.line(&"x".repeat(40 * 1024));
    let (mut combined, _, saved) = collector.finish();
    assert!(combined.len() >= 2048 && combined.starts_with("heading\nxxx"));
    let full = fs::read_to_string(saved.path).unwrap();
    while combined.len() < full.len() {
        let page = storage.remaining(3, 4096).await.unwrap();
        assert!(!page.text.is_empty());
        combined.push_str(&page.text);
    }
    assert_eq!(combined, full);
}

#[test]
fn one_file_stops_at_its_limit_and_says_so() {
    let dir = TempDir::new("output-file-cap");
    let mut collector = Collector::new(
        100,
        &Storage::open(dir.path(), None).unwrap(),
        crate::tool::output::Name::Output(3),
    )
    .unwrap();
    let line = "x".repeat(1024 * 1024 - 1);
    for _ in 0..70 {
        collector.line(&line);
    }
    collector.line("IMPORTANT_TAIL");
    let path = collector.path().to_path_buf();
    let (text, notes, complete) = collector.finish();
    assert!(!complete.is_complete());
    assert!(
        !text.contains("IMPORTANT_TAIL"),
        "no synthetic tail is shown"
    );
    assert!(
        notes.contains("bart.cells[3].output, incomplete: file limit reached (64 MiB)"),
        "{notes}"
    );

    assert_eq!(fs::metadata(path).unwrap().len(), MAX_FILE_BYTES as u64);
}

#[test]
fn numbers_continue_after_the_highest_saved_file_of_each_kind() {
    let dir = TempDir::new("output-numbers");
    let storage = Storage::open(dir.path(), None).unwrap();
    let cell = storage.next_cell().unwrap();
    save(&storage, Name::Code(cell), b"x").unwrap();
    save(&storage, Name::Output(storage.next_cell().unwrap()), b"y").unwrap();
    save(
        &storage,
        Name::Media {
            number: storage.next_media().unwrap(),
            format: file_format::FileFormat::from_bytes(crate::history::test_support::PNG),
        },
        b"z",
    )
    .unwrap();
    save(&storage, Name::Command(CommandName::Job(7)), b"w").unwrap();
    assert!(
        save(&storage, Name::Code(cell), b"again").is_err(),
        "a saved file is never replaced"
    );
    let reopened = Storage::open(dir.path(), None).unwrap();
    assert_eq!(
        (
            reopened.next_cell().unwrap(),
            reopened.next_media().unwrap(),
            reopened.highest_job()
        ),
        (3, 2, 7)
    );
}

#[test]
fn exhausted_numbers_refuse_instead_of_wrapping() {
    let dir = TempDir::new("output-exhausted");
    fs::write(dir.path().join(format!("code-{}.py", u64::MAX)), "x").unwrap();
    fs::write(dir.path().join(format!("media-{}.png", u64::MAX)), "x").unwrap();
    let storage = Storage::open(dir.path(), None).unwrap();
    assert!(storage.next_cell().is_err());
    assert!(storage.next_cell().is_err(), "the counter stays exhausted");
    assert!(storage.next_media().is_err());
}

#[tokio::test]
async fn reopening_an_incomplete_output_keeps_it_incomplete_and_counts_from_its_start() {
    let dir = TempDir::new("output-reopen");
    let filler = fs::File::create(dir.path().join("filler")).unwrap();
    filler.set_len(MAX_SESSION_BYTES - 2000).unwrap();
    let storage = Storage::open(dir.path(), None).unwrap();
    let mut first = Collector::new(100, &storage, Name::Output(1)).unwrap();
    first.line("EARLY");
    first.line(&"m".repeat(3500));
    let earlier = first.saved();
    assert!(!earlier.is_complete());
    let (_, _, finished) = first.finish();
    assert_eq!(finished.chars, earlier.chars);
    let mut more = CellFiles::reopen(100, &storage, 1, earlier.clone())
        .await
        .unwrap()
        .collector;
    more.line(&"z".repeat(800));
    let (text, notes, saved) = more.finish();
    assert!(
        !saved.is_complete(),
        "a reopened output with a hole stays incomplete"
    );
    assert_eq!(saved.chars, earlier.chars + 801);
    assert_eq!(text, "z".repeat(100));
    assert!(notes.contains(r#"omitted-bytes="4208""#));
    assert_eq!(saved.bytes, earlier.bytes + 801);
    assert!(
        notes.contains("bart.cells[1].output, incomplete"),
        "{notes}"
    );
    assert!(
        !fs::read_to_string(dir.path().join("output-1.log"))
            .unwrap()
            .contains('z'),
        "nothing is saved after the hole"
    );
    let dir = TempDir::new("output-resume-sequence");
    let storage = Storage::open(dir.path(), None).unwrap();
    let mut first = Collector::new(128, &storage, Name::Output(1)).unwrap();
    first.line(&"x".repeat(500));
    let (mut combined, _, saved) = first.finish();
    let mut short = CellFiles::reopen(128, &storage, 1, saved)
        .await
        .unwrap()
        .collector;
    short.line("middle");
    let (_, notes, saved) = short.finish();
    assert!(notes.is_empty());
    assert_eq!(saved.bytes, 508);
    let mut last = CellFiles::reopen(128, &storage, 1, saved)
        .await
        .unwrap()
        .collector;
    last.line(&"y".repeat(700));
    last.line("SENTINEL");
    let (_, _, saved) = last.finish();
    let full = fs::read_to_string(saved.path).unwrap();
    assert_eq!(saved.bytes, full.len());
    while combined.len() < full.len() {
        let page = storage.remaining(1, 128).await.unwrap();
        assert!(!page.text.is_empty(), "{}", page.notice);
        combined.push_str(&page.text);
    }
    assert_eq!(combined, full);
    assert!(combined.ends_with("SENTINEL\n"));
}

#[tokio::test]
async fn raw_stream_artifacts_obey_quotas_and_report_capture_and_save_failures() {
    for failure in ["file", "session", "create", "capture"] {
        let dir = TempDir::new("raw-output-bounds");
        let storage = Storage::open(dir.path(), None).unwrap();
        if failure == "create" {
            fs::write(dir.path().join("run-1-1.stdout"), b"existing").unwrap();
        }
        let mut collector =
            CommandOutput::create(100, &storage, CommandName::Process { cell: 1, call: 1 })
                .unwrap();
        match failure {
            "file" => {
                let bytes = vec![b'x'; 64 * 1024];
                for _ in 0..=MAX_FILE_BYTES / bytes.len() {
                    collector.stream_bytes(0, &bytes);
                    collector.flush().await;
                }
            }
            "session" => {
                assert!(storage.reserve(MAX_SESSION_BYTES));
                collector.stream_bytes(0, b"not admitted");
            }
            "create" => collector.stream_bytes(0, b"must not overwrite"),
            "capture" => {
                collector.stream_bytes(0, b"prefix");
                collector.capture_failed(CaptureFailure::DrainDeadline);
            }
            _ => unreachable!(),
        }
        let [stdout, _, combined] = collector.finish_streams([true; 2]);
        assert!(stdout.incomplete.is_some(), "{failure}: {stdout:?}");
        assert_eq!(combined.incomplete.is_none(), failure == "create");
        let saved = fs::read(stdout.path).unwrap();
        match failure {
            "file" => assert_eq!(saved.len(), MAX_FILE_BYTES),
            "session" => assert!(saved.is_empty()),
            "create" => assert_eq!(saved, b"existing"),
            "capture" => assert_eq!(saved, b"prefix"),
            _ => unreachable!(),
        }
    }
}

#[test]
fn multiline_prefix_never_resumes_after_an_omitted_unicode_character() {
    let dir = TempDir::new("output-prefix-unicode");
    let mut collector = Collector::new(
        5,
        &Storage::open(dir.path(), None).unwrap(),
        Name::Output(1),
    )
    .unwrap();
    collector.line("abc");
    collector.line("😀rest");
    collector.line("TAIL");
    let (text, notes, saved) = collector.finish();
    assert_eq!(text, "abc\n");
    assert!(notes.contains(r#"omitted-bytes="14""#));
    assert!(saved.is_complete());
    assert_eq!(
        fs::read_to_string(saved.path).unwrap(),
        "abc\n😀rest\nTAIL\n"
    );
}

#[test]
fn display_omission_and_incomplete_capture_are_distinct_and_not_saved_as_source() {
    for failure in [
        CaptureFailure::DrainDeadline,
        CaptureFailure::Read(io::Error::other("lost pipe")),
    ] {
        let dir = TempDir::new("output-capture-prefix");
        let mut collector = Collector::new(
            4,
            &Storage::open(dir.path(), None).unwrap(),
            Name::Output(1),
        )
        .unwrap();
        collector.line("captured");
        collector.capture_failed(failure);
        let (text, notes, saved) = collector.finish();
        assert_eq!(text, "capt");
        assert!(!saved.is_complete());
        assert!(notes.contains(r#"omitted-bytes="5""#));
        assert!(notes.contains(r#"saved="partial""#));
        assert!(notes.contains("total output size unknown"));
        assert_eq!(fs::read_to_string(saved.path).unwrap(), "captured\n");
    }
}

#[test]
fn short_and_exact_budget_output_need_no_delivery_notice() {
    for budget in [6, 20] {
        let dir = TempDir::new("output-prefix-short");
        let mut collector = Collector::new(
            budget,
            &Storage::open(dir.path(), None).unwrap(),
            Name::Output(1),
        )
        .unwrap();
        collector.line("hello");
        let (text, notes, saved) = collector.finish();
        assert_eq!(text, "hello\n");
        assert!(notes.is_empty());
        assert!(saved.is_complete());
    }
}

#[tokio::test]
async fn job_tail_recovers_the_end_past_48k_and_applies_outcome_limits() {
    let dir = TempDir::new("job-tail-limits");
    let storage = Storage::open(dir.path(), None).unwrap();

    let mut success_lines = CommandOutput::open_job(48 * 1024, &storage, 1)
        .await
        .unwrap();
    for i in 1..=2000 {
        success_lines.line(&format!("line-{i:04}-padding-to-exceed-48k-easily"));
    }
    success_lines.line("FINAL_LINE");
    let report = success_lines.finish_job(true);
    assert!(!report.priority);
    assert!(report.truncated);
    assert_eq!(report.saved_log, SavedLog::Complete);
    assert_eq!(report.excerpt.lines().count(), JOB_SUCCESS_TAIL_LINES);
    assert!(report.excerpt.len() <= JOB_SUCCESS_TAIL_BYTES);
    assert!(report.excerpt.ends_with("FINAL_LINE"));
    assert!(
        fs::read_to_string(&report.saved.path)
            .unwrap()
            .contains("line-0001-padding")
    );

    let mut success_bytes = CommandOutput::open_job(48 * 1024, &storage, 2)
        .await
        .unwrap();
    for i in 1..=5 {
        success_bytes.line(&format!("b{i}-{}", "x".repeat(400)));
    }
    let report = success_bytes.finish_job(true);
    assert!(report.truncated);
    assert!(report.excerpt.len() <= JOB_SUCCESS_TAIL_BYTES);
    assert_eq!(report.excerpt.lines().count(), 2);
    assert!(report.excerpt.contains("b4-") && report.excerpt.contains("b5-"));

    let mut success_unicode = CommandOutput::open_job(48 * 1024, &storage, 3)
        .await
        .unwrap();
    let long = format!("{}END", "😀".repeat(16 * 1024));
    success_unicode.part(&long, false);
    let report = success_unicode.finish_job(true);
    assert!(report.truncated);
    assert!(report.excerpt.len() <= JOB_SUCCESS_TAIL_BYTES);
    assert!(report.excerpt.ends_with("END"));

    let mut failure_lines = CommandOutput::open_job(48 * 1024, &storage, 4)
        .await
        .unwrap();
    for i in 1..=100 {
        failure_lines.line(&format!("f-{i:03}"));
    }
    let report = failure_lines.finish_job(false);
    assert!(report.priority);
    assert!(report.truncated);
    assert_eq!(report.excerpt.lines().count(), JOB_FAILURE_TAIL_LINES);
    assert!(report.excerpt.len() <= JOB_FAILURE_TAIL_BYTES);
    assert!(report.excerpt.starts_with("f-066\n") && report.excerpt.ends_with("f-100"));

    let mut failure_bytes = CommandOutput::open_job(48 * 1024, &storage, 5)
        .await
        .unwrap();
    for i in 1..=6 {
        failure_bytes.line(&format!("e{i}-{}", "y".repeat(900)));
    }
    let report = failure_bytes.finish_job(false);
    assert!(report.truncated);
    assert!(report.excerpt.len() <= JOB_FAILURE_TAIL_BYTES);
    assert_eq!(report.excerpt.lines().count(), 3);
    assert!(report.excerpt.contains("e4-") && report.excerpt.contains("e6-"));

    let mut trailing = CommandOutput::open_job(48 * 1024, &storage, 6)
        .await
        .unwrap();
    trailing.line("REAL_END");
    for _ in 0..60 {
        trailing.part("", true);
    }
    let report = trailing.finish_job(true);
    assert_eq!(report.excerpt, "REAL_END");
}

#[tokio::test]
async fn job_tail_preserves_output_on_save_and_capture_failures() {
    let dir = TempDir::new("job-tail-failures");
    let storage = Storage::open(dir.path(), None).unwrap();
    assert!(storage.reserve(MAX_SESSION_BYTES));
    let mut unsaved = CommandOutput::open_job(48 * 1024, &storage, 1)
        .await
        .unwrap();
    unsaved.line("EARLY");
    unsaved.line("LAST_IN_MEMORY");
    let report = unsaved.finish_job(true);
    assert_eq!(
        report.saved_log,
        SavedLog::Missing(SaveProblem::SessionLimit)
    );
    assert_eq!(report.excerpt, "EARLY\nLAST_IN_MEMORY");
    assert!(!report.saved.is_complete());

    let dir = TempDir::new("job-tail-capture");
    let storage = Storage::open(dir.path(), None).unwrap();
    let mut partial = CommandOutput::open_job(48 * 1024, &storage, 2)
        .await
        .unwrap();
    for i in 1..=20 {
        partial.line(&format!("p-{i:02}"));
    }
    partial.capture_failed(CaptureFailure::DrainDeadline);
    let report = partial.finish_job(true);
    assert!(matches!(
        report.capture_failure,
        Some(CaptureFailure::DrainDeadline)
    ));
    assert!(report.priority);
    assert_eq!(report.excerpt.lines().count(), 20);
}

#[tokio::test]
async fn job_recovery_requires_a_readable_prefix_after_a_write_failure() {
    let dir = TempDir::new("job-write-failure");
    let storage = Storage::open(dir.path(), None).unwrap();
    for (id, prefix) in [(1, ""), (2, "saved\n")] {
        let mut job = CommandOutput::open_job(48 * 1024, &storage, id)
            .await
            .unwrap();
        if !prefix.is_empty() {
            job.line("saved");
            job.output.flush_live().await;
        }
        job.output.target = Ok(Target::file(File::open(job.path()).unwrap()));
        for n in 0..20 {
            job.line(&format!("unsaved {n}"));
        }
        let report = job.finish_job(true);
        assert_eq!(fs::read_to_string(&report.saved.path).unwrap(), prefix);
        if prefix.is_empty() {
            assert!(matches!(report.saved_log, SavedLog::Missing(_)));
        } else {
            assert!(matches!(report.saved_log, SavedLog::Partial(_)));
        }
        assert!(!report.saved.is_complete());
        assert!(report.excerpt.contains("unsaved 0\n"));
        assert!(report.excerpt.ends_with("unsaved 19"));
    }
}

#[tokio::test]
async fn oversized_unicode_line_replaces_pending_blank_lines() {
    let dir = TempDir::new("job-tail-blank-lines");
    let storage = Storage::open(dir.path(), None).unwrap();
    let mut job = CommandOutput::open_job(48 * 1024, &storage, 1)
        .await
        .unwrap();
    job.line("earlier");
    job.line("");
    let suffix = "x".repeat(JOB_FAILURE_TAIL_BYTES - 2);
    job.line(&format!("😀{suffix}"));
    let report = job.finish_job(false);
    assert!(report.truncated);
    assert_eq!(report.excerpt, suffix);
}
