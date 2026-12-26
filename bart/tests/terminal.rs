mod fixtures;

#[test]
#[ignore = "needs tmux"]
fn owned_conversation_preserves_shell_and_draft_through_streaming_resize() {
    fixtures::run("owned_terminal.py", &[]);
}

#[test]
#[ignore = "needs tmux"]
fn signals_and_job_control_leave_the_terminal_and_children_clean() {
    fixtures::run("terminal_signals.py", &[]);
}

#[test]
fn live_settings_and_approvals_use_the_current_session_and_painted_frame() {
    fixtures::run("painted_review.py", &[]);
}
