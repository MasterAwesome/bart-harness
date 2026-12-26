use super::*;
use crate::{
    agent::Settings,
    preferences::Current,
    provider::mock::{Reply, serve},
    tool::{
        BackgroundJobs, Confinement,
        test_support::{TempDir, context_with, wait_until_dead},
    },
};
use serde_json::json;
use std::time::Duration;

#[derive(Clone, Copy, PartialEq, Eq)]
enum Helper {
    Run,
    Background,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum FinalReply {
    Succeeds,
    Fails,
    BrokenOutput,
}

#[tokio::test]
async fn prompt_exit_stops_background_jobs() {
    check_prompt_lifetime(
        Helper::Background,
        BackgroundJobs::Stop,
        FinalReply::Succeeds,
    )
    .await;
}

#[tokio::test]
async fn prompt_exit_stops_adopted_descendants() {
    check_prompt_lifetime(Helper::Run, BackgroundJobs::Stop, FinalReply::Succeeds).await;
}

#[tokio::test]
async fn keep_prompt_releases_background_jobs_and_python() {
    check_prompt_lifetime(
        Helper::Background,
        BackgroundJobs::Keep,
        FinalReply::Succeeds,
    )
    .await;
}

#[tokio::test]
async fn keep_prompt_releases_adopted_descendants_and_python() {
    check_prompt_lifetime(Helper::Run, BackgroundJobs::Keep, FinalReply::Succeeds).await;
}

#[tokio::test]
async fn failed_keep_prompt_stops_jobs() {
    check_prompt_lifetime(Helper::Background, BackgroundJobs::Keep, FinalReply::Fails).await;
    check_prompt_lifetime(
        Helper::Background,
        BackgroundJobs::Keep,
        FinalReply::BrokenOutput,
    )
    .await;
}

async fn check_prompt_lifetime(helper: Helper, jobs_policy: BackgroundJobs, reply: FinalReply) {
    let dir = TempDir::new("headless-retained");
    let keep = jobs_policy == BackgroundJobs::Keep;
    let fail = reply != FinalReply::Succeeds;
    let (function, extra) = match helper {
        Helper::Run => ("run", ", check=True"),
        Helper::Background => ("bg_run", ""),
    };
    let command = "(while [ ! -e release ]; do sleep .01; done; echo AFTER; echo AFTER-ERR >&2; echo done > finished) & echo $! > daemon; exit 0";
    let code = format!(
        "{function}([\"bash\",\"-c\",{command:?}]{extra})\nimport os, time\nwhile not os.path.exists('daemon'): time.sleep(.01)"
    );
    let code = format!(
        "{code}\nimport socket\ns = socket.socket(socket.AF_UNIX)\ns.bind('client.sock')\ns.listen()\nb = bg_run(['bash', '-c', 'echo finite'])\nb.wait()\nassert b.returncode == 0"
    );
    let final_reply = if reply == FinalReply::Fails {
        Reply::error(400, "request failed")
    } else {
        Reply::text("done")
    };
    let (provider, requests) = serve(
        dir.path(),
        vec![Reply::python("start", &json!({"code":code})), final_reply],
    )
    .await;
    let session = Session::new_ephemeral(
        reqwest::Client::new(),
        bart_core::runtime::Services::in_config(dir.path(), crate::bart_exe()),
        Settings {
            provider,
            model: "m".into(),
            reasoning_effort: None,
        },
        Current::default(),
        context_with(
            dir.path(),
            crate::bart_exe(),
            Confinement::Unrestricted,
            1000,
        ),
        "fixture".into(),
    );
    let jobs = session.jobs();
    let mut buffer = [0_u8; 64];
    let mut stdout: &mut [u8] = if reply == FinalReply::BrokenOutput {
        &mut []
    } else {
        &mut buffer
    };
    let mut stderr = Vec::new();
    let result = tokio::time::timeout(
        Duration::from_secs(5),
        Box::pin(run_with(
            session,
            Mode::Prompt {
                prompt: Some("build".into()),
                attach: Vec::new(),
                jobs: jobs_policy,
            },
            Terminations::listen(|| {}).await.unwrap(),
            Streams {
                out: &mut stdout,
                err: &mut stderr,
                out_tty: false,
                err_tty: false,
            },
        )),
    )
    .await;
    assert!(
        result.as_ref().is_ok_and(|result| result.is_err() == fail),
        "{result:?}"
    );
    if reply == FinalReply::BrokenOutput {
        assert!(
            result
                .unwrap()
                .unwrap_err()
                .contains("cannot write to stdout")
        );
    }
    assert!(
        std::os::unix::net::UnixStream::connect(dir.path().join("client.sock")).is_err(),
        "Python client socket remained open"
    );
    let pid = std::fs::read_to_string(dir.path().join("daemon")).unwrap();
    if keep && !fail {
        let pid = rustix::process::Pid::from_raw(pid.trim().parse().unwrap()).unwrap();
        assert!(rustix::process::test_kill_process(pid).is_ok());
        std::fs::write(dir.path().join("release"), "").unwrap();
    }
    let dead = tokio::time::timeout(Duration::from_secs(5), wait_until_dead(pid.trim())).await;
    jobs.stop_all();
    jobs.settled().await;
    assert!(dead.is_ok(), "the session left pid {pid} running");
    if keep && !fail {
        assert_eq!(
            std::fs::read_to_string(dir.path().join("finished")).unwrap(),
            "done\n"
        );
        assert_no_detached_output(dir.path());
    }
    let requests = requests.lock().unwrap();
    assert_eq!(requests.len(), 2);
    let shown = serde_json::to_string(&*requests).unwrap();
    assert!(
        helper != Helper::Run || shown.contains("left processes running as bart.jobs["),
        "{shown}"
    );
}

fn assert_no_detached_output(directory: &std::path::Path) {
    for suffix in ["stdout", "stderr"] {
        let mut found = false;
        for entry in std::fs::read_dir(directory.join("spill")).unwrap() {
            let path = entry.unwrap().path();
            if path.extension().is_some_and(|ext| ext == suffix) {
                found = true;
                let bytes = std::fs::read(&path).unwrap();
                assert!(
                    !String::from_utf8_lossy(&bytes).contains("AFTER"),
                    "captured detached output in {path:?}"
                );
            }
        }
        assert!(found, "no {suffix} captures");
    }
}
