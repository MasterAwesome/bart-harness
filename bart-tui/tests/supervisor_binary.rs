mod fixtures;

#[test]
fn supervisor_mode_is_hidden() {
    let output = std::process::Command::new(fixtures::BART)
        .arg("--help")
        .output()
        .unwrap();
    assert!(output.status.success());
    assert!(!String::from_utf8_lossy(&output.stdout).contains("bart-process-supervisor"));
}

#[test]
fn bart_death_or_group_termination_cleans_descendants_without_zombie_leaks_or_foreign_kills() {
    for mode in ["kill", "group-term"] {
        fixtures::run("process-lifetime.py", &[mode]);
    }
}

#[test]
fn malformed_control_requests_report_failure_after_cleaning_the_scope() {
    fixtures::run("supervisor_control.py", &[]);
}

#[test]
fn keeping_jobs_survives_the_actual_cli_exit_but_not_cancellation() {
    fixtures::run("keep_background.py", &[]);
}
