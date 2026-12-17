//! User-typed shell commands (`!command` in the composer).
//!
//! These run locally on the user's behalf and are shown in the transcript only; they are never
//! sent to the model.

use std::{io::Read as _, path::PathBuf, process::Stdio, time::Duration};
use tokio::{process::Command, sync::mpsc, time::timeout};

/// A command that never finishes should not wedge the composer forever.
pub(super) const TIMEOUT: Duration = Duration::from_secs(120);
/// Output kept for display; the rest is drained and dropped.
const OUTPUT_LIMIT: usize = 64 * 1024;
/// Daemons started by the command (for example `adb start-server`) inherit our pipe and keep it
/// open after the shell exits, so only wait this long for trailing output once it is gone.
const DRAIN: Duration = Duration::from_millis(250);

pub(super) struct Run {
    pub(super) command: String,
    pub(super) output: String,
    pub(super) truncated: bool,
    pub(super) outcome: Outcome,
}

pub(super) enum Outcome {
    Success,
    Exited(i32),
    Signaled,
    TimedOut,
    Failed(String),
}

/// Runs `command` with `sh -c` in `cwd`, merging stdout and stderr in the order they were written.
pub(super) async fn run(command: String, cwd: PathBuf) -> Run {
    let mut run = Run {
        command,
        output: String::new(),
        truncated: false,
        outcome: Outcome::Success,
    };
    let (mut reader, writer) = match std::io::pipe() {
        Ok(pipe) => pipe,
        Err(error) => {
            run.outcome = Outcome::Failed(format!("cannot create pipe: {error}"));
            return run;
        }
    };
    let spawned = writer.try_clone().and_then(|stderr| {
        Command::new("sh")
            .arg("-c")
            .arg(&run.command)
            .current_dir(cwd)
            .stdin(Stdio::null())
            .stdout(writer)
            .stderr(stderr)
            .kill_on_drop(true)
            .spawn()
    });
    // The command (and with it our copies of the write end) is dropped here, so the pipe closes
    // when the last process holding it exits.
    let mut child = match spawned {
        Ok(child) => child,
        Err(error) => {
            run.outcome = Outcome::Failed(format!("cannot start sh: {error}"));
            return run;
        }
    };
    // A detached thread rather than `spawn_blocking`: a daemon holding the pipe must not make the
    // runtime wait for this read when Bart exits.
    let (chunks, mut received) = mpsc::unbounded_channel::<Vec<u8>>();
    std::thread::spawn(move || {
        let mut buffer = [0; 8192];
        while let Ok(count) = reader.read(&mut buffer) {
            if count == 0 || chunks.send(buffer[..count].to_vec()).is_err() {
                break;
            }
        }
    });

    let mut bytes = Vec::new();
    let mut collect = |chunk: Vec<u8>, run: &mut Run| {
        let room = OUTPUT_LIMIT - bytes.len();
        run.truncated |= chunk.len() > room;
        bytes.extend_from_slice(&chunk[..chunk.len().min(room)]);
    };
    let waited = timeout(TIMEOUT, async {
        loop {
            tokio::select! {
                status = child.wait() => break status,
                Some(chunk) = received.recv() => collect(chunk, &mut run),
            }
        }
    })
    .await;
    match waited {
        Ok(Ok(status)) => {
            run.outcome = match status.code() {
                Some(0) => Outcome::Success,
                Some(code) => Outcome::Exited(code),
                None => Outcome::Signaled,
            };
        }
        Ok(Err(error)) => run.outcome = Outcome::Failed(format!("cannot wait for sh: {error}")),
        Err(_) => {
            let _ = child.kill().await;
            run.outcome = Outcome::TimedOut;
        }
    }
    let _ = timeout(DRAIN, async {
        while let Some(chunk) = received.recv().await {
            collect(chunk, &mut run);
        }
    })
    .await;
    run.output = String::from_utf8_lossy(&bytes).into_owned();
    run
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;

    async fn sh(command: &str) -> Run {
        run(command.into(), std::env::temp_dir()).await
    }

    #[tokio::test]
    async fn merges_streams_in_order_and_reports_exit_codes() {
        let result = sh("echo out; echo err >&2; echo again; exit 3").await;
        assert_eq!(result.output, "out\nerr\nagain\n");
        assert!(matches!(result.outcome, Outcome::Exited(3)));
        assert!(matches!(sh("true").await.outcome, Outcome::Success));
    }

    #[tokio::test]
    async fn runs_in_the_given_directory() {
        let dir = std::fs::canonicalize(std::env::temp_dir()).unwrap();
        let result = run("pwd -P".into(), dir.clone()).await;
        assert_eq!(result.output.trim(), dir.to_str().unwrap());
    }

    #[tokio::test]
    async fn does_not_wait_for_background_processes_holding_the_pipe() {
        let started = std::time::Instant::now();
        let result = sh("echo done; sleep 3 &").await;
        assert_eq!(result.output, "done\n");
        assert!(started.elapsed() < Duration::from_secs(2));
    }

    #[tokio::test]
    async fn caps_output_and_does_not_block_on_a_full_pipe() {
        let result = sh("head -c 300000 /dev/zero | tr '\\0' x").await;
        assert_eq!(result.output.len(), OUTPUT_LIMIT);
        assert!(result.truncated);
    }

    #[tokio::test]
    async fn signals_and_missing_commands_are_distinguished() {
        assert!(matches!(sh("kill -9 $$").await.outcome, Outcome::Signaled));
        let missing = sh("definitely-not-a-command-bart").await;
        assert!(matches!(missing.outcome, Outcome::Exited(127)));
        assert!(missing.output.contains("not found"));
    }

    #[tokio::test]
    async fn stdin_is_closed() {
        assert_eq!(sh("cat; echo eof").await.output, "eof\n");
    }
}
