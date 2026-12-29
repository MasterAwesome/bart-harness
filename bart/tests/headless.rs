#![cfg(target_os = "linux")]

mod fixtures;

use bart_core::provider::mock::{self, Reply};
use serde_json::{Value, json};
use std::{
    fs,
    path::Path,
    process::{Output, Stdio},
    sync::{Arc, Mutex},
    time::Duration,
};
use tempfile::tempdir;
use tokio::{
    io::{AsyncBufReadExt as _, AsyncReadExt as _, AsyncWriteExt as _, BufReader, Lines},
    process::{Child, ChildStdin, ChildStdout, Command},
    time::timeout,
};

fn local_provider(config: &Path) {
    fs::create_dir_all(config).unwrap();
    fs::write(
        config.join("providers.json"),
        r#"{"local":{"protocol":"chat","url":"http://127.0.0.1:1/v1","key":false}}"#,
    )
    .unwrap();
}

fn bart(root: &Path) -> Command {
    let mut cmd = Command::new(fixtures::BART);
    cmd.current_dir(root)
        .env("HOME", root)
        .env("XDG_CONFIG_HOME", root.join("config"))
        .env("XDG_STATE_HOME", root.join("state"))
        .kill_on_drop(true)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    cmd
}

async fn run(cmd: &mut Command) -> Output {
    timeout(
        Duration::from_secs(60),
        cmd.spawn().unwrap().wait_with_output(),
    )
    .await
    .unwrap()
    .unwrap()
}

#[test]
fn termination_signals_exit_with_their_status_while_stdin_is_open() {
    fixtures::run("headless_signals.py", &["default"]);
}

#[test]
fn an_inherited_ignored_hangup_stays_ignored() {
    fixtures::run("headless_signals.py", &["ignored"]);
}

#[tokio::test]
async fn relative_xdg_directories_fall_back_to_home() {
    let dir = tempdir().unwrap();
    let home = dir.path().join("home");
    let project = dir.path().join("project");
    fs::create_dir_all(&project).unwrap();
    mock::serve(&home.join(".config/bart"), vec![Reply::text("hello")]).await;
    let output = timeout(
        Duration::from_secs(5),
        run(bart(&project)
            .args(["--provider", "mock", "--model", "m", "--prompt", "hi"])
            .env("HOME", &home)
            .env("XDG_CONFIG_HOME", "config")
            .env("XDG_STATE_HOME", "state")),
    )
    .await
    .unwrap();
    assert!(output.status.success(), "{output:?}");
    assert_eq!(output.stdout, b"hello\n");
    assert!(home.join(".local/state/bart/sessions").is_dir());
    assert!(fs::read_dir(&project).unwrap().next().is_none());
}

#[tokio::test]
async fn a_jailed_project_holding_bart_records_through_a_symlink_is_refused_before_any_session() {
    let dir = tempdir().unwrap();
    let project = dir.path().join("project");
    fs::create_dir_all(project.join("records")).unwrap();
    local_provider(&dir.path().join("config/bart"));
    std::os::unix::fs::symlink(project.join("records"), dir.path().join("state")).unwrap();
    let output = run(bart(dir.path())
        .args([
            "--jail",
            "--provider",
            "local",
            "--model",
            "fixture",
            "--prompt",
            "hi",
        ])
        .current_dir(&project))
    .await;
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        !output.status.success() && stderr.contains("session records"),
        "{stderr}"
    );
    assert!(!project.join("records/bart").exists());
}

struct Chat {
    dir: tempfile::TempDir,
    requests: Arc<Mutex<Vec<Value>>>,
}

impl Chat {
    async fn new(replies: Vec<Reply>) -> Self {
        let dir = tempdir().unwrap();
        let (_, requests) = mock::serve(&dir.path().join("config/bart"), replies).await;
        Self { dir, requests }
    }

    fn command(&self) -> Command {
        let mut cmd = bart(self.dir.path());
        cmd.args(["--provider", "mock", "--model", "m"]);
        cmd
    }

    async fn session(&self) -> Session {
        let mut child = self
            .command()
            .arg("--json")
            .stdin(Stdio::piped())
            .spawn()
            .unwrap();
        let output = BufReader::new(child.stdout.take().unwrap()).lines();
        let input = child.stdin.take().unwrap();
        let mut session = Session {
            child,
            input,
            output,
        };
        let first = session.next().await;
        assert_eq!(first["type"], "session");
        assert_ne!(first["id"].as_str().unwrap(), "");
        session
    }
}

struct Session {
    child: Child,
    input: ChildStdin,
    output: Lines<BufReader<ChildStdout>>,
}

impl Session {
    async fn next(&mut self) -> Value {
        timeout(Duration::from_secs(15), async {
            if let Some(line) = self.output.next_line().await.unwrap() {
                return serde_json::from_str(&line).unwrap();
            }
            let mut reason = String::new();
            self.child
                .stderr
                .as_mut()
                .unwrap()
                .read_to_string(&mut reason)
                .await
                .unwrap();
            panic!("JSON session ended early, stderr={reason}");
        })
        .await
        .expect("waited for a JSON event")
    }

    async fn until(&mut self, kind: &str) -> Value {
        loop {
            let event = self.next().await;
            if event["type"] == kind {
                return event;
            }
            assert_ne!(event["type"], "turn_done", "expected {kind}, got {event}");
        }
    }

    async fn send(&mut self, message: Value) {
        self.input
            .write_all(format!("{message}\n").as_bytes())
            .await
            .unwrap();
    }

    async fn user(&mut self, text: &str) {
        self.send(json!({"type": "user", "text": text})).await;
    }

    async fn eof(self) {
        drop(self.input);
        let output = timeout(Duration::from_secs(10), self.child.wait_with_output())
            .await
            .unwrap()
            .unwrap();
        assert!(output.status.success(), "{output:?}");
    }
}

#[tokio::test]
async fn stdout_holds_only_kept_responses_and_a_closed_stdout_ends_the_run() {
    fn replies() -> Vec<Reply> {
        let mut call = Reply::python("c", &json!({"code":"1"}));
        call.chunks.insert(
            0,
            json!({"choices": [{"index": 0, "delta": {"content": "BEFORE THE TOOL"}}]}),
        );
        vec![Reply::cut_off("DISCARDED"), call, Reply::text("FINAL\n")]
    }

    fn closed_pipe() -> Stdio {
        let (_, writer) = std::io::pipe().unwrap();
        writer.into()
    }

    let chat = Chat::new(replies()).await;
    let output = run(chat.command().args(["-p", "go"])).await;
    assert!(output.status.success(), "{output:?}");
    assert_eq!(output.stdout, b"BEFORE THE TOOL\nFINAL\n");
    assert!(String::from_utf8_lossy(&output.stderr).contains("partial response is discarded"));

    let chat = Chat::new(replies()).await;
    let failed = run(chat.command().args(["-p", "go"]).stdout(closed_pipe())).await;
    assert_eq!(failed.status.code(), Some(1), "{failed:?}");
    assert!(String::from_utf8_lossy(&failed.stderr).contains("cannot write to stdout"));
    assert_eq!(
        chat.requests.lock().unwrap().len(),
        2,
        "kept asking the model with stdout closed"
    );

    let chat = Chat::new(vec![Reply::text("PLAIN")]).await;
    let mut child = chat
        .command()
        .arg("--json")
        .stdin(Stdio::piped())
        .stdout(closed_pipe())
        .spawn()
        .unwrap();
    let mut input = child.stdin.take().unwrap();
    input
        .write_all(b"{\"type\":\"user\",\"text\":\"plain\"}\n")
        .await
        .unwrap();
    let failed = timeout(Duration::from_secs(30), child.wait_with_output())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(failed.status.code(), Some(1), "{failed:?}");
    drop(input);
}

#[tokio::test]
async fn a_job_and_a_user_can_each_start_the_next_json_turn_without_joining_answers() {
    for user in [false, true] {
        let dir = tempdir().unwrap();
        let release = dir.path().join("release");
        let code =
            "j = bg_run(['sh', '-c', 'while [ ! -f release ]; do sleep .01; done; echo FINISHED'])";
        let (_, requests) = mock::serve_with(
            &dir.path().join("config/bart"),
            vec![
                Reply::python("start", &json!({"code":code})),
                Reply {
                    delay: Duration::from_millis(400),
                    ..Reply::text("First.")
                },
                Reply::text("Second."),
            ],
            move |index| {
                let release = release.clone();
                async move {
                    if index == Some(1) {
                        fs::write(release, "").unwrap();
                    }
                }
            },
        )
        .await;
        let chat = Chat { dir, requests };
        let mut session = chat.session().await;
        session.user("start").await;
        assert_eq!(session.until("turn_started").await["cause"], "user");
        assert_eq!(session.until("turn_done").await["message"], "First.");
        if user {
            session.user("review").await;
        }
        assert_eq!(
            session.until("turn_started").await["cause"],
            if user { "user" } else { "job" }
        );
        assert_eq!(session.until("job_finished").await["id"], 1);
        assert_eq!(session.until("turn_done").await["message"], "Second.");
        session.eof().await;
        let requests = chat.requests.lock().unwrap();
        assert_eq!(requests.len(), 3);
        let messages = requests[2]["messages"].as_array().unwrap();
        let index = messages.len() - 1 - usize::from(user);
        assert!(
            messages[index]["content"]
                .as_str()
                .unwrap()
                .contains("FINISHED")
        );
        if user {
            assert_eq!(messages[index + 1]["content"], "review");
        }
    }
}

#[tokio::test]
async fn one_turn_wait_consumes_matches_and_exits_but_not_a_timeout() {
    let code = r"success = bg_run(['echo', 'success-ready'], notify='ready')
failed = bg_run(['sh', '-c', 'echo failure-ready; exit 7'], notify='ready')
print(success.wait().returncode, failed.wait().returncode)
script = 'echo slow-$1; while [ ! -f release ]; do sleep .01; done; printf %4096d 0; echo expired'
slow = bg_run(['sh', '-c', script, 'sh', 'ready'], notify='ready')
try:
    slow.wait(timeout=1)
except BartError as error:
    print(error)
Path('release').touch()
import time
while slow.outcome is None:
    time.sleep(.01)";
    let chat = Chat::new(vec![
        Reply::python("wait", &json!({"code":code})),
        Reply::text("Finished."),
    ])
    .await;
    let output = run(chat.command().args(["-p", "start"])).await;
    assert!(output.status.success(), "{output:?}");
    let requests = chat.requests.lock().unwrap();
    assert_eq!(requests.len(), 2);
    let messages = requests[1]["messages"].as_array().unwrap();
    let tool = &messages[messages.len() - 2];
    assert_eq!(tool["role"], "tool");
    let text = tool["content"].as_str().unwrap();
    assert!(
        text.lines().any(|line| line == "0 7") && text.contains("still running"),
        "{text}"
    );
    let notification = messages.last().unwrap()["content"].as_str().unwrap();
    assert!(
        notification.contains("expired")
            && notification.contains("slow-ready")
            && !notification.contains("success-ready")
            && !notification.contains("failure-ready")
            && !notification.contains("exit 7"),
        "{notification}"
    );
}

#[tokio::test]
async fn a_json_session_reports_turns_and_jobs_and_eof_stops_outstanding_jobs() {
    let job = r#"bg_run([sys.executable, "-c", "import socket; s=socket.socket(socket.AF_UNIX); s.connect('job.sock'); s.recv(1)"])"#;
    let chat = Chat::new(vec![
        Reply::error(400, "request failed"),
        Reply::refusal("Declined"),
        Reply::python("job", &json!({"code":job})),
        Reply::text("later input answered"),
    ])
    .await;
    let listener = tokio::net::UnixListener::bind(chat.dir.path().join("job.sock")).unwrap();
    let mut session = chat.session().await;
    session.user("fail").await;
    assert_eq!(session.until("turn_done").await["status"], "failed");
    session.user("refuse").await;
    let refused = session.until("turn_done").await;
    assert_eq!(refused["status"], "failed");
    assert_eq!(refused["message"], "Declined");
    assert_ne!(refused["error"].as_str().unwrap(), "");
    session.user("run").await;
    let started = session.until("tool_started").await;
    assert_eq!(started["code"], job);
    let finished = session.until("tool_finished").await;
    assert_eq!(finished["id"], started["id"]);
    assert!(finished.get("elapsed_ms").is_none());
    let done = session.until("turn_done").await;
    assert_eq!(done["status"], "completed", "{done}");
    assert_eq!(done["message"], "later input answered");
    assert_eq!(done["jobs_running"], json!([1]));
    let (mut job, _) = timeout(Duration::from_secs(5), listener.accept())
        .await
        .unwrap()
        .unwrap();
    session.eof().await;
    let bytes = timeout(Duration::from_secs(3), job.read(&mut [0]))
        .await
        .expect("job outlived the session")
        .unwrap();
    assert_eq!(bytes, 0);
}

#[tokio::test]
async fn skill_commands_attach_only_at_the_prefix_and_errors_send_no_request() {
    let prompts = [
        "/missing task",
        "/../fixture-skill task",
        "/ fixture-skill task",
        "/fixture-skill[attachment 1]",
        "/tmp/x has the results",
        "Discuss /fixture-skill without invoking it",
    ];
    let chat = Chat::new(
        (0..prompts.len() + 2)
            .map(|_| Reply::text("done"))
            .collect(),
    )
    .await;
    let folder = chat.dir.path().join(".agents/skills/fixture-skill");
    fs::create_dir_all(&folder).unwrap();
    let file = folder.join("SKILL.md");
    let body = "---\nname: fixture-skill\ndescription: A test workflow\n---\nSKILL_BODY_ONLY\n";
    fs::write(&file, body).unwrap();
    let first = run(chat.command().args(["-p", "/fixture-skill inspect"])).await;
    assert!(first.status.success(), "{first:?}");
    let stderr = String::from_utf8_lossy(&first.stderr);
    assert!(
        stderr.contains("Skill: fixture-skill") && !stderr.contains("SKILL_BODY_ONLY"),
        "{stderr}"
    );
    let messages = chat.requests.lock().unwrap()[0]["messages"].clone();
    let header = format!(
        r#"<skill name="fixture-skill" base="{}">"#,
        folder.display()
    );
    assert!(
        messages
            .as_array()
            .unwrap()
            .iter()
            .filter_map(|m| m["content"].as_str())
            .any(|text| text.starts_with(&header)
                && text.contains(body)
                && text.ends_with("</skill>"))
    );
    assert!(
        !messages[0]["content"]
            .to_string()
            .contains("SKILL_BODY_ONLY")
    );
    for (index, prompt) in prompts.into_iter().enumerate() {
        let output = run(chat.command().args(["-p", prompt])).await;
        assert!(output.status.success(), "{output:?}");
        let seen = chat.requests.lock().unwrap();
        assert_eq!(seen.len(), index + 2);
        let messages = &seen[index + 1]["messages"];
        assert!(
            messages
                .as_array()
                .unwrap()
                .iter()
                .any(|m| m["role"] == "user" && m["content"] == prompt)
        );
        assert!(!messages.to_string().contains("SKILL_BODY_ONLY"));
    }
    for invalid in [vec![], vec![0xff], vec![b'x'; 65537]] {
        fs::write(&file, invalid).unwrap();
        let failed = run(chat.command().args(["-p", "/fixture-skill inspect"])).await;
        assert!(!failed.status.success(), "{failed:?}");
        assert_eq!(chat.requests.lock().unwrap().len(), prompts.len() + 1);
    }
}

#[tokio::test]
async fn skill_contents_count_toward_the_attachment_budget_before_a_turn_starts() {
    let chat = Chat::new(vec![Reply::text("accepted")]).await;
    let skill = chat.dir.path().join(".agents/skills/fixture-skill");
    fs::create_dir_all(&skill).unwrap();
    fs::write(skill.join("SKILL.md"), "x".repeat(16 * 1024)).unwrap();
    let image = chat.dir.path().join("photo.png");
    fs::write(&image, b"\x89PNG\r\n\x1a\n").unwrap();
    let file = fs::File::options().write(true).open(&image).unwrap();
    file.set_len(32 * 1024 * 1024 - 8 * 1024).unwrap();
    let cli = run(chat
        .command()
        .args(["-p", "/fixture-skill inspect", "--attach"])
        .arg(&image))
    .await;
    assert!(!cli.status.success());
    assert!(String::from_utf8_lossy(&cli.stderr).contains(bart_core::agent::INPUT_FULL));

    let mut session = chat.session().await;
    let request = json!({"type":"user", "text":"/fixture-skill", "parts":[{"path":image}]});
    session.send(request.clone()).await;
    let rejected = session.until("request_rejected").await;
    assert_eq!(rejected["request"], "user");
    assert_eq!(rejected["error"], bart_core::agent::INPUT_FULL);
    assert!(chat.requests.lock().unwrap().is_empty());
    file.set_len(1024).unwrap();
    session.send(request).await;
    assert_eq!(session.until("turn_done").await["message"], "accepted");
    session.eof().await;
    let seen = chat.requests.lock().unwrap();
    assert_eq!(seen.len(), 1);
    let header = format!(r#"<skill name="fixture-skill" base="{}">"#, skill.display());
    assert!(
        seen[0]["messages"]
            .as_array()
            .unwrap()
            .iter()
            .any(|message| {
                message["content"]
                    .as_str()
                    .is_some_and(|body| body.starts_with(&header))
            })
    );
}

#[tokio::test]
async fn idle_mcp_startup_failures_are_reported_once_without_secrets_or_terminal_controls() {
    let dir = tempdir().unwrap();
    let config = dir.path().join("config/bart");
    local_provider(&config);
    fs::write(
        config.join("settings.json"),
        r#"{"models":{"local":{"fixture":{"context_window":100000}}}}"#,
    )
    .unwrap();
    let secret = "synthetic-mcp-headless-secret";
    let code = r"import os,sys; print('x'*10000 + os.environ['API_TOKEN'] + '\x1b[31m broken cause', file=sys.stderr, flush=True); sys.exit(3)";
    let broken = json!({"command": "python3", "args": ["-c", code], "env": {"API_TOKEN": secret}});
    let mcp = json!({"mcpServers": {"broken": broken}});
    fs::write(config.join("mcp.json"), mcp.to_string()).unwrap();
    let mut child = bart(dir.path())
        .args(["--provider", "local", "--model", "fixture", "--json"])
        .stdin(Stdio::piped())
        .spawn()
        .unwrap();
    let mut stderr = BufReader::new(child.stderr.take().unwrap());
    let mut seen = String::new();
    timeout(Duration::from_secs(10), async {
        while !seen.contains("MCP broken:") {
            assert_ne!(stderr.read_line(&mut seen).await.unwrap(), 0, "{seen}");
        }
        drop(child.stdin.take());
        stderr.read_to_string(&mut seen).await.unwrap();
        assert!(child.wait().await.unwrap().success(), "{seen}");
    })
    .await
    .unwrap();
    assert_eq!(seen.matches("MCP broken:").count(), 1, "{seen}");
    assert!(
        seen.contains("broken cause") && !seen.contains(secret) && !seen.contains('\x1b'),
        "{seen}"
    );
    assert!(seen.len() < 5000);
}

#[tokio::test]
async fn provider_rejections_report_the_cause_without_unrelated_body_fields() {
    let rejection = || Reply {
        status: 400,
        chunks: vec![json!({
            "error": {"code":"invalid_model", "debug":"private-debug-payload"},
            "request": {"prompt":"private-request-payload"}
        })],
        ..Reply::text("")
    };
    let chat = Chat::new(vec![rejection(), rejection()]).await;
    let output = run(chat.command().args(["-p", "go"])).await;
    assert!(!output.status.success());
    let mut session = chat.session().await;
    session.user("go").await;
    let done = session.until("turn_done").await;
    assert_eq!(done["status"], "failed");
    for shown in [
        std::str::from_utf8(&output.stderr).unwrap(),
        done["error"].as_str().unwrap(),
    ] {
        assert!(
            shown.contains("400") && shown.contains("invalid_model"),
            "{shown}"
        );
        assert!(!shown.contains("private-"), "{shown}");
    }
    session.eof().await;
}

#[tokio::test]
async fn invalid_steering_preserves_the_turn_and_accepted_skills_keep_their_contents() {
    let code = r#"run(["bash", "-c", "while [ ! -e release ]; do sleep .01; done"], check=True)"#;
    let chat = Chat::new(vec![
        Reply::python("wait", &json!({"code":code})),
        Reply::text("answered:valid"),
    ])
    .await;
    let broken = chat.dir.path().join(".agents/skills/broken");
    fs::create_dir_all(&broken).unwrap();
    fs::write(broken.join("SKILL.md"), "").unwrap();
    let mut session = chat.session().await;
    session.user("hold").await;
    session.until("tool_started").await;
    session.user("/broken").await;
    let invalid = session.until("request_rejected").await;
    assert_eq!(invalid["request"], "user");
    assert!(invalid["error"].as_str().unwrap().contains("/broken"));
    let skill = broken.join("SKILL.md");
    fs::write(&skill, "original skill body").unwrap();
    session.user("/broken valid").await;
    session.send(json!({"type":"compact"})).await;
    let rejected = session.until("request_rejected").await;
    assert_eq!(rejected["request"], "compact");
    fs::write(&skill, "changed skill body").unwrap();
    fs::write(chat.dir.path().join("release"), "").unwrap();
    let recovered = session.until("turn_done").await;
    assert_eq!(recovered["status"], "completed", "{recovered}");
    assert_eq!(recovered["message"], "answered:valid");
    session.eof().await;
    let seen = chat.requests.lock().unwrap();
    assert_eq!(seen.len(), 2);
    let messages = seen[1]["messages"].as_array().unwrap();
    assert!(
        messages
            .iter()
            .any(|m| m["role"] == "user" && m["content"] == "/broken valid")
    );
    let header = format!(r#"<skill name="broken" base="{}">"#, broken.display());
    let bodies: Vec<_> = messages
        .iter()
        .filter_map(|m| m["content"].as_str())
        .filter(|text| text.starts_with(&header))
        .collect();
    assert_eq!(bodies.len(), 1);
    assert!(bodies[0].contains("original skill body"));
}

#[tokio::test]
async fn unconfirmed_mcp_cleanup_fails_headless_without_hiding_an_earlier_error() {
    async fn check(json_mode: bool) {
        let dir = tempdir().unwrap();
        let config = dir.path().join("config/bart");
        local_provider(&config);
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}/mcp", listener.local_addr().unwrap());
        let config_json = json!({"mcpServers":{"held":{"url":url}}});
        fs::write(config.join("mcp.json"), config_json.to_string()).unwrap();
        let mut command = bart(dir.path());
        if json_mode {
            command.arg("--json");
        }
        let mut child = command
            .args(["--provider", "local", "--model", "fixture"])
            .stdin(Stdio::piped())
            .spawn()
            .unwrap();
        let (mut socket, _) = listener.accept().await.unwrap();
        let mut method = [0; 5];
        socket.read_exact(&mut method).await.unwrap();
        assert_eq!(&method, b"POST ");
        drop(child.stdin.take());
        let output = child.wait_with_output().await.unwrap();
        let error = String::from_utf8_lossy(&output.stderr);
        assert_eq!(output.status.code(), Some(1), "{error}");
        assert_eq!(error.matches("shutdown unconfirmed").count(), 1, "{error}");
        assert_eq!(error.contains("needs a prompt"), !json_mode, "{error}");
    }
    tokio::time::timeout(Duration::from_secs(15), async {
        tokio::join!(check(true), check(false));
    })
    .await
    .unwrap();
}

#[tokio::test]
async fn inherited_jail_rejects_background_survival_before_opening_a_session() {
    let dir = tempdir().unwrap();
    fs::create_dir_all(dir.path().join("config/bart")).unwrap();
    fs::write(
        dir.path().join("config/bart/settings.json"),
        r#"{"permissions":{"sandbox":{"enabled":true}}}"#,
    )
    .unwrap();
    let output = run(bart(dir.path()).args(["--prompt", "test", "--keep-background-jobs"])).await;
    assert!(!output.status.success());
    assert!(
        String::from_utf8_lossy(&output.stderr)
            .contains("--keep-background-jobs cannot be used in a jail")
    );
    assert!(!dir.path().join("state/bart/sessions").exists());
}
