use std::{path::Path, process::Command};

pub(super) const BART: &str = env!("CARGO_BIN_EXE_bart");

#[track_caller]
pub(super) fn run(script: &str, args: &[&str]) {
    let dir = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures");
    let output = Command::new("python3")
        .env_remove("PYTHONOPTIMIZE")
        .arg("-B")
        .arg(dir.join(script))
        .arg(BART)
        .args(args)
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "{script} {args:?}\n{}{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
}
