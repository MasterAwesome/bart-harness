use super::*;
use crate::tool::Network;

#[test]
#[ignore = "downloads managed Python and needs a systemd user session and bubblewrap"]
fn managed_python_can_import_without_exposing_private_state() {
    let dir = TempDir::new("managed-jail");
    fs::create_dir(dir.path().join("bart")).unwrap();
    fs::write(dir.path().join("bart/secret"), "hidden").unwrap();
    let result = std::process::Command::new(std::env::current_exe().unwrap())
        .args([
            "--ignored",
            "--exact",
            "tool::python::tests::managed_python_install_and_offline_fallback",
        ])
        .env("BART_TEST_MANAGED_MODE", "jail")
        .env("XDG_STATE_HOME", dir.path())
        .output()
        .unwrap();
    assert!(result.status.success(), "{result:?}");
}

#[tokio::test]
#[ignore = "needs a systemd user session and bubblewrap"]
async fn a_jail_can_read_saved_cells_outside_the_project_but_not_other_files() {
    let dir = TempDir::new("context-archive-jail");
    let project = dir.path().join("project");
    fs::create_dir(&project).unwrap();
    let context = Arc::new(
        Context::new(
            project,
            crate::tool::test_support::executable(),
            dir.path().join("saved"),
            1000,
            Confinement::Jailed(Network::On, crate::tool::Escape::Withheld),
            Arc::default(),
        )
        .unwrap(),
    );
    cell(&context, "print('retained evidence')").await;
    let read = cell(
        &context,
        "print(read(cell[1].output) == run([\"bash\", \"-c\", f'cat {cell[1].output}'], check=True).stdout)",
    )
    .await;
    assert_eq!(read.text.lines().next(), Some("True"), "{}", read.text);
    assert!(!read.is_error(), "{}", read.text);
    let shell = cell(&context, "r=run([\"bash\", \"-c\", 'X=kept; echo \"${X}\"'], check=True); assert r.stdout_file.incomplete is None; assert read(r.stdout_file.path) == 'kept\\n'; print(r)").await;
    assert!(
        !shell.is_error() && shell.text.lines().any(|line| line == "kept"),
        "{}",
        shell.text
    );
    let outside = dir.path().join("unrelated");
    fs::write(&outside, "must not read").unwrap();
    let hidden = cell(
        &context,
        &format!("assert read({:?}) is None", outside.display().to_string()),
    )
    .await;
    assert!(
        !hidden.is_error()
            && !hidden.text.contains("must not read")
            && hidden.text.contains("file or symlink target not found"),
        "{}",
        hidden.text
    );
}

#[tokio::test]
#[ignore = "needs a systemd user session and bubblewrap"]
async fn a_jail_without_network_reaches_no_host_service_and_no_web_search() {
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    let probe = format!(
        "import socket\n\
         def reaches():\n    try:\n        socket.create_connection(('127.0.0.1', {port}), 2).close()\n        return True\n    except OSError:\n        return False\n\
         def searches():\n    try:\n        return callable(web_search)\n    except NameError:\n        return 'absent'\n\
         child = run([\"python3\", \"-c\", \"import socket; socket.create_connection((\\\"127.0.0.1\\\", {port}), 2)\"], check=False).return_code == 0\n\
         print(reaches(), child, searches() == 'absent')"
    );
    for (network, expected) in [
        (Network::On, "True True False"),
        (Network::Off, "False False True"),
    ] {
        let dir = TempDir::new("python-jail-network");
        let context = session(
            dir.path(),
            Confinement::Jailed(network, crate::tool::Escape::Withheld),
            10_000,
        );
        context.route_web(Some(crate::tool::WebRoute {
            client: reqwest::Client::new(),
            store: crate::auth::Store::new(dir.path().join("auth.json")),
            provider: crate::provider::Provider::named("chatgpt", dir.path()).unwrap(),
            model: "m".into(),
            effort: None,
            summaries: true,
            diagnostics: None,
        }));
        let result = cell(&context, &probe).await;
        assert_eq!(
            result.text.lines().next(),
            Some(expected),
            "{network:?}: {}",
            result.text
        );
    }
}

#[tokio::test]
#[ignore = "needs a systemd user session and bubblewrap"]
async fn an_interpreter_offering_escape_has_sandbox_on_run_and_bg_run() {
    let dir = TempDir::new("python-jail-escape");
    let context = session(
        dir.path(),
        Confinement::Jailed(Network::On, crate::tool::Escape::Offered),
        10_000,
    );
    text(
        &context,
        "import inspect\n['sandbox' in inspect.signature(f).parameters for f in (run, bg_run)]",
        "[True, True]",
    )
    .await;
}

#[tokio::test]
#[ignore = "needs a systemd user session and bubblewrap"]
async fn command_cwd_does_not_move_the_jail_write_boundary() {
    let dir = TempDir::new("python-jail-cwd");
    fs::create_dir(dir.path().join(".git")).unwrap();
    fs::write(dir.path().join(".git/config"), "protected").unwrap();
    let context = session(
        dir.path(),
        Confinement::Jailed(Network::On, crate::tool::Escape::Withheld),
        4000,
    );
    let output = cell(&context, r#"
base = pathlib.Path.cwd()
program = 'from pathlib import Path; import os; assert os.getcwd() == "/etc"; Path(' + repr(str(base/'allowed')) + ').write_text("ok")'
run(['python3', '-c', program], cwd='/etc', check=True)
j = bg_run(['python3', '-c', program], cwd='/etc')
r = run(['python3', '-c', 'from pathlib import Path; Path("config").write_text("bad")'], cwd=base/'.git', check=False)
assert r.return_code != 0
assert (base/'.git/config').read_text() == 'protected'
"#).await;
    assert!(!output.is_error(), "{}", output.text);
    time::timeout(Duration::from_secs(5), context.jobs.wake_ready())
        .await
        .unwrap();
    text(&context, "assert j.return_code == 0", "").await;
    assert_eq!(
        fs::read_to_string(dir.path().join("allowed")).unwrap(),
        "ok"
    );
}

#[tokio::test]
#[ignore = "needs a systemd user session and bubblewrap"]
async fn jailed_commands_adopt_and_python_interrupts_in_its_own_namespace() {
    let dir = TempDir::new("python-jail-lifetime");
    let context = session_with_timeout(
        dir.path(),
        Confinement::Jailed(Network::On, crate::tool::Escape::Withheld),
        10000,
        Duration::from_secs(1),
    );
    let adopted = cell(
        &context,
        "r = run([\"bash\", \"-c\", 'sleep 30 >/dev/null 2>&1 & exit 7'], check=False)\nassert r.return_code == 7, r.return_code\nprint(r)",
    )
    .await;
    assert!(
        !adopted.is_error() && adopted.text.contains("left processes running as job["),
        "{}",
        adopted.text
    );
    let id = context.live.jobs()[0].job.unwrap();
    let killed = cell(&context, &format!("assert job[{id}].kill() is None")).await;
    assert!(
        !killed.is_error() && killed.text.contains("cancellation requested"),
        "{}",
        killed.text
    );
    assert_eq!(context.jobs.running_count(), 0);
    let exit = cell(
        &context,
        "saved=42; r=run([\"bash\", \"-c\", 'exit 3'], check=False); assert r.return_code==3",
    )
    .await;
    assert!(!exit.is_error(), "{}", exit.text);
    let interrupted = call(&json!({"code": "while True: pass"}), &context).await;
    assert!(
        interrupted.is_error() && interrupted.text.contains("KeyboardInterrupt"),
        "{}",
        interrupted.text
    );
    text(&context, "saved", "42").await;
}

#[tokio::test]
async fn negative_read_offset_tails_zero_size_procfs_files() {
    let dir = TempDir::new("python-proc-tail");
    let context = session(dir.path(), Confinement::Unrestricted, 10_000);
    let output = cell(
        &context,
        "text = read('/proc/self/status', offset=-1)\nassert text and len(text.splitlines()) == 1\nprint('proc-ok')",
    )
    .await;
    assert!(
        !output.is_error() && output.text.trim() == "proc-ok",
        "{}",
        output.text
    );
}
