use std::{fs, path::Path, time::Instant};

use super::*;
use crate::tool::{
    Confinement, Status,
    test_support::{TempDir, context, wait_until_dead},
};
use tokio::time;

#[cfg(target_os = "linux")]
mod linux;

#[test]
fn freeform_restarts_only_on_a_first_line_directive() {
    for input in ["%restart", "%restart\n", "%restart\r\n"] {
        assert_eq!(
            (FREEFORM.arguments)(input),
            json!({"code": "", "restart": true})
        );
    }
    assert_eq!(
        (FREEFORM.arguments)("%restart\r\nx = 1\r\n"),
        json!({"code": "x = 1\r\n", "restart": true})
    );
    for input in [
        "print(1)\n",
        "%foo",
        "%restart now",
        " %restart",
        "\n%restart",
    ] {
        assert_eq!((FREEFORM.arguments)(input), json!({"code": input}));
    }
}

fn test_session(context: Context) -> Arc<Context> {
    if std::env::var_os("BART_TEST_PYTHON").is_some() {
        let prefs =
            crate::preferences::Preferences::load(&crate::auth::config_dir().unwrap()).unwrap();
        context.set_python(&prefs.python);
    }
    Arc::new(context)
}

#[tokio::test]
async fn selected_python_runtime() {
    let dir = TempDir::new("selected-python");
    let ctx = session(dir.path(), Confinement::Unrestricted, 1000);
    let check = match std::env::var("BART_TEST_PYTHON").as_deref() {
        Ok("managed") => format!("sys.version.split()[0] == {:?} and Path(sys.prefix).resolve().is_relative_to((Path(os.environ['XDG_STATE_HOME']) / 'bart/python').resolve())", super::runtime::VERSION),
        Ok("3.10") => "sys.version_info[:2] == (3, 10) and not Path(sys.prefix).resolve().is_relative_to((Path(os.environ['XDG_STATE_HOME']) / 'bart/python').resolve())".into(),
        Ok(other) => panic!("unknown test runtime: {other}"),
        Err(_) => "sys.version_info >= (3, 10)".into(),
    };
    text(
        &ctx,
        &format!("import os, sys\nfrom pathlib import Path\nprint({check})"),
        "True",
    )
    .await;
}

fn session(dir: &Path, confinement: Confinement, budget: usize) -> Arc<Context> {
    test_session(context(dir, confinement, budget))
}

fn session_with_timeout(
    dir: &Path,
    confinement: Confinement,
    budget: usize,
    timeout: Duration,
) -> Arc<Context> {
    let mut context = context(dir, confinement, budget);
    context.cell_timeout = timeout;
    test_session(context)
}

fn mcp_session(dir: &Path, registry: Arc<crate::mcp::Registry>, timeout: Duration) -> Arc<Context> {
    let mut context = Context::new(
        dir.to_path_buf(),
        crate::tool::test_support::executable(),
        dir.join("spill"),
        10_000,
        Confinement::Unrestricted,
        registry,
    )
    .unwrap();
    context.cell_timeout = timeout;
    test_session(context)
}

async fn call(arguments: &Value, context: &Arc<Context>) -> Output {
    let mut live = context.live.start(
        "python",
        arguments["code"].as_str().unwrap_or_default(),
        None,
    );
    let output = super::call(arguments, "call", context, &live, None).await;
    live.result(&output.text);
    live.finish(output.status);
    output
}

async fn cell(context: &Arc<Context>, code: &str) -> Output {
    call(&json!({ "code": code }), context).await
}

async fn text(context: &Arc<Context>, code: &str, expected: &str) {
    let output = cell(context, code).await;
    assert_eq!(output.status, Status::Succeeded, "{}", output.text);
    assert_eq!(output.text, expected, "{code}");
}

async fn python_has_expression_positions(context: &Arc<Context>) -> bool {
    let output = cell(context, "import sys; print(sys.version_info >= (3, 11))").await;
    assert_eq!(output.status, Status::Succeeded, "{}", output.text);
    output.text == "True"
}

async fn refused(context: &Arc<Context>, code: &str) {
    let output = cell(context, code).await;
    assert!(output.is_error(), "{code}: {}", output.text);
}

#[tokio::test]
async fn cells_keep_state_and_show_output_values_and_failures() {
    let dir = TempDir::new("python-cells");
    let context = session(dir.path(), Confinement::Unrestricted, 10_000);
    let first = cell(
        &context,
        "x = 41\nprint('hi')\nimport os\nos.system('echo child')",
    )
    .await;
    assert_eq!(first.status, Status::Succeeded, "{}", first.text);
    assert_eq!(
        first.text, "hi\nchild\n0",
        "prints, child output and the final value"
    );
    text(&context, "x + 1", "42").await;
    for code in [
        "print('visible')",
        "print('visible')\nNone",
        "print('visible')\ntime.sleep(0)",
    ] {
        text(&context, code, "visible").await;
    }
    text(&context, "0", "0").await;
    text(&context, "False", "False").await;
    text(&context, "print(None)", "None").await;
    let failed = cell(&context, "y = 1\n1 / 0").await;
    assert_eq!(failed.status, Status::Failed);
    assert!(
        failed.text.contains("].code\", line 2")
            && failed.text.contains("    1 / 0")
            && failed.text.ends_with("ZeroDivisionError: division by zero"),
        "{}",
        failed.text
    );
    text(&context, "x, y", "(41, 1)").await;
    text(
        &context,
        "pathlib.Path('a/b').name, json.dumps(re.split(',', 'p,q'))",
        "('b', '[\"p\", \"q\"]')",
    )
    .await;
    let missing = cell(&context, "textwrap.dedent('')").await;
    assert!(
        missing
            .text
            .trim_end_matches('?')
            .ends_with("forget to import 'textwrap'"),
        "a missing standard module names its import: {}",
        missing.text
    );
    let rebinding = cell(
        &context,
        "bart = globals()['edit'] = 1\nfor read in ['mine']: pass\nread",
    )
    .await;
    assert!(
        rebinding.text.starts_with("'mine'")
            && rebinding
                .text
                .contains(r#"restored_builtins="bart edit read""#),
        "a cell's rebinding works inside it and is reported: {}",
        rebinding.text
    );
    text(
        &context,
        "callable(read) and callable(edit) and callable(bart.whoami)",
        "True",
    )
    .await;
    assert!(
        cell(
            &context,
            "run([\"bash\", \"-c\", 'true'], check=True, sandbox=False)"
        )
        .await
        .text
        .ends_with("TypeError: run() got an unexpected keyword argument 'sandbox'"),
        "without an offered escape, run has no sandbox parameter"
    );
    assert!(
        cell(&context, "input()").await.text.contains("EOFError"),
        "a cell has no input"
    );
    assert_eq!(cell(&context, "pass").await.status, Status::Succeeded);
}

#[tokio::test]
async fn a_cancelled_cell_that_ignores_interrupts_is_collected_once_before_the_next_cell() {
    let dir = TempDir::new("python-cancel-resume");
    let context = session(dir.path(), Confinement::Unrestricted, 10_000);
    let code = r#"
import pathlib, signal, time
previous = signal.signal(signal.SIGINT, signal.SIG_IGN)
print("before-cancel", flush=True)
pathlib.Path("ready").touch()
while not pathlib.Path("release").exists():
    time.sleep(0.01)
signal.signal(signal.SIGINT, previous)
answer = 41
print("after-cancel")
"#;
    let ready = dir.path().join("ready");
    tokio::select! {
        output = cell(&context, code) => panic!("cell ended too early: {}", output.text),
        result = time::timeout(Duration::from_secs(10), async {
            while !ready.exists() {
                time::sleep(Duration::from_millis(10)).await;
            }
            assert!(context.python_inventory().contains("unavailable"));
        }) => result.unwrap(),
    }
    time::pause();
    time::sleep(Duration::from_secs(10)).await;
    time::resume();
    assert!(context.python_inventory().contains("still running"));
    fs::write(dir.path().join("release"), "").unwrap();
    let next = cell(&context, "print(answer + 1)").await;
    assert_eq!(next.cell, Some(2), "{}", next.text);
    let output = &next.text[..next.prefix_len.unwrap()];
    assert_eq!(output.matches("before-cancel").count(), 1, "{output}");
    assert_eq!(output.matches("after-cancel").count(), 1, "{output}");
    assert!(output.ends_with("42"), "{output}");
    assert!(next.notes.contains("cancelled"), "{}", next.notes);
    text(&context, "print(answer)", "41").await;
}

#[tokio::test]
async fn a_rewind_after_an_interrupted_cell_restarts_python_and_shows_nothing_from_before() {
    let dir = TempDir::new("python-rewind");
    let context = session(dir.path(), Confinement::Unrestricted, 10_000);
    text(&context, "x = 1\nx", "1").await;
    let interrupted = cell(
        &context,
        "print('STALE', flush=True)\nimport time\ntime.sleep(30)",
    );
    assert!(
        time::timeout(Duration::from_secs(1), interrupted)
            .await
            .is_err()
    );
    context.rewind_python().await;
    let after = cell(&context, "'x' in globals()").await;
    assert_eq!(after.status, Status::Succeeded, "{}", after.text);
    assert!(
        after.text[..after.prefix_len.unwrap()].ends_with("False"),
        "{}",
        after.text
    );
    assert!(!after.text.contains("STALE"), "{}", after.text);
    assert!(!after.text.contains("restarted"), "{}", after.text);
}

#[tokio::test]
async fn direct_arguments_and_abnormal_exits_preserve_prior_effects() {
    let dir = TempDir::new("native-run");
    let context = files(dir.path());
    let invalid = cell(
        &context,
        r#"for argv in ('echo', [], [''], ['true', '\0']):
    try:
        run(argv, check=True)
    except BartError:
        pass
    else:
        raise AssertionError('invalid argv accepted')
"#,
    )
    .await;
    assert!(!invalid.is_error(), "{}", invalid.text);
    let result = cell(&context, r#"import sys,json
r=run([sys.executable,'-c','import sys,json;print(json.dumps(sys.argv[1:]))','a ; $(touch bad) *','space name'], check=True)
assert json.loads(r.stdout)==['a ; $(touch bad) *','space name']
assert not pathlib.Path('bad').exists()
for code in (0,2,17,255):
    r=run([sys.executable,'-c',f'raise SystemExit({code})'], check=False)
    assert r.returncode==code and bool(r)==(code==0)
write('before','kept')
run([sys.executable,'-c','import os,signal;os.kill(os.getpid(),signal.SIGTERM)'], check=True)
write('after','not authorized')
"#).await;
    assert!(
        result.is_error() && result.text.contains("RunError"),
        "{}",
        result.text
    );
    assert!(dir.path().join("before").exists() && !dir.path().join("after").exists());
    let recovered = cell(
        &context,
        r#"try:
    run([sys.executable,'-c','import os,signal;os.kill(os.getpid(),signal.SIGTERM)'], check=True)
except RunError as e:
    assert e.result.returncode==-15
    print('recovered')
assert not hasattr(__import__('builtins'),'sh')
"#,
    )
    .await;
    assert!(!recovered.is_error(), "{}", recovered.text);
    let abnormal = cell(
        &context,
        r#"try:
    run([sys.executable,'-c','import os,signal;os.kill(os.getpid(),signal.SIGTERM)'], check=True)
except RunError as e:
    assert e.result.outcome=={'signal':15} and e.result.returncode==-15
else:
    raise AssertionError('signal was accepted as ordinary exit')
try:
    run(['no-such-bart-program'], check=True)
except BartError:
    pass
else:
    raise AssertionError('missing executable returned a Result')
"#,
    )
    .await;
    assert!(!abnormal.is_error(), "{}", abnormal.text);
}

#[tokio::test]
async fn run_requires_check_and_raises_on_nonzero_when_true() {
    let dir = TempDir::new("python-run-check");
    let context = files(dir.path());
    let missing_check = cell(
        &context,
        "run(['python3', '-c', 'print(123)'])\nwrite('after', 'must not run')",
    )
    .await;
    assert!(
        missing_check.is_error() && missing_check.text.contains("TypeError"),
        "{}",
        missing_check.text
    );
    assert!(!dir.path().join("after").exists());
    let output = cell(
        &context,
        "run(['python3', '-c', 'print(123); raise SystemExit(7)'], check=True)\nwrite('after', 'must not run')",
    )
    .await;
    assert!(
        output.is_error() && output.text.contains("RunError"),
        "{}",
        output.text
    );
    assert!(!dir.path().join("after").exists());
    let output = cell(
        &context,
        r#"
argv = ['python3', '-c', 'import sys; print("out"); print("err", file=sys.stderr); sys.exit(7)']
try:
    run(argv, check=True)
except RunError as error:
    r = error.result
    assert r.returncode == 7 and r.outcome == {'exit': 7}
    assert r.stdout == 'out\n' and r.stderr == 'err\n'
else:
    raise AssertionError('nonzero exit did not raise')
r = run(argv, check=False)
assert r.returncode == 7 and not r
assert r.stdout == 'out\n' and r.stderr == 'err\n'
assert run(['python3', '-c', 'pass'], check=True).returncode == 0
"#,
    )
    .await;
    assert!(!output.is_error(), "{}", output.text);
}

#[tokio::test]
async fn exec_failures_report_posix_exit_codes_and_clean_cwd_errors() {
    let dir = TempDir::new("python-exec-posix");
    let context = files(dir.path());
    fs::write(dir.path().join("plain.txt"), "not executable\n").unwrap();
    fs::create_dir(dir.path().join("subdir")).unwrap();
    let script = dir.path().join("bad-shebang.sh");
    fs::write(&script, "#!/no/such/bart/interpreter\necho hi\n").unwrap();
    fs::set_permissions(
        &script,
        <fs::Permissions as std::os::unix::fs::PermissionsExt>::from_mode(0o755),
    )
    .unwrap();
    let output = cell(
        &context,
        r"
try:
    run(['no-such-bart-program'], check=True)
except RunError as error:
    assert error.result.returncode == 127
    assert error.result.outcome == {'exit': 127}
    assert error.result.stderr.strip()
    assert 'supervisor' not in str(error).lower()
    assert 'os error' not in str(error).lower()
else:
    raise AssertionError('missing executable did not raise RunError')

missing = run(['no-such-bart-program'], check=False)
assert missing.returncode == 127
assert missing.stderr.strip()
assert 'supervisor' not in repr(missing).lower()
assert 'os error' not in repr(missing).lower()

bad_interp = run(['./bad-shebang.sh'], check=False)
assert bad_interp.returncode == 127
assert 'interpreter' in bad_interp.stderr.lower()

oversize = run(['/' + 'a' * 5_000], check=False)
assert oversize.returncode == 126
assert 0 < len(oversize.stderr) < 4096
assert '...' in oversize.stderr
assert 'supervisor' not in oversize.stderr.lower()
assert 'os error' not in oversize.stderr.lower()

for unexec in ('./plain.txt', './subdir', './plain.txt/nested'):
    try:
        run([unexec], check=True)
    except RunError as error:
        assert error.result.returncode == 126, (unexec, error.result.returncode)
    else:
        raise AssertionError(f'{unexec} did not raise RunError')
    probe = run([unexec], check=False)
    assert probe.returncode == 126, (unexec, probe.returncode)
    assert probe.stderr.strip()
    assert 'supervisor' not in repr(probe).lower()
    assert 'os error' not in repr(probe).lower()

for bad_cwd in ('no-such-cwd', 'plain.txt'):
    try:
        run(['true'], cwd=bad_cwd, check=True)
    except BartError as error:
        assert not isinstance(error, RunError)
        assert 'supervisor' not in str(error).lower()
        assert 'os error' not in str(error).lower()
    else:
        raise AssertionError(f'{bad_cwd} was accepted as cwd')

bg_missing = bg_run(['no-such-bart-program'])
",
    )
    .await;
    assert!(!output.is_error(), "{}", output.text);
    time::timeout(Duration::from_secs(5), context.jobs.wake_ready())
        .await
        .unwrap();
    let settled = cell(
        &context,
        r"
assert bg_missing.returncode == 127
assert bg_missing.stderr.strip()
assert 'supervisor' not in bg_missing.stderr.lower()
assert 'os error' not in bg_missing.stderr.lower()
",
    )
    .await;
    assert!(!settled.is_error(), "{}", settled.text);
}

#[tokio::test]
async fn run_preserves_failure_adopts_survivors_and_kills_on_timeout() {
    let dir = TempDir::new("python-sh");
    let context = session(dir.path(), Confinement::Unrestricted, 10_000);
    let result = cell(
        &context,
        "r = run([\"bash\", \"-c\", 'echo out; echo err >&2; exit 3'], check=False)\nr.stdout, r.stderr, r.returncode, bool(r)",
    )
    .await;
    assert!(!result.is_error(), "{}", result.text);
    assert!(
        result.text.contains(", 3, False)")
            && result.text.contains("out\\n")
            && result.text.contains("err\\n"),
        "{}",
        result.text
    );
    let started = Instant::now();
    let left = cell(
        &context,
        "r = run([\"bash\", \"-c\", 'sleep 30 & echo $! > pid'], check=True); print(r.returncode)",
    )
    .await;
    assert!(
        started.elapsed() < Duration::from_secs(5),
        "a leftover process held sh open"
    );
    assert!(
        left.text.contains("left processes running as bart.jobs[")
            && left.text.contains("exit=\"0\""),
        "{}",
        left.text
    );
    let id = context.live.jobs()[0].job.unwrap();
    let killed = cell(&context, &format!("assert bart.jobs[{id}].kill() is None")).await;
    assert!(
        !killed.is_error() && killed.text.contains("cancel-requested"),
        "{}",
        killed.text
    );
    wait_until_dead(fs::read_to_string(dir.path().join("pid")).unwrap().trim()).await;
    for command in ["sleep 30", "exec >&- 2>&-; sleep 30"] {
        let started = Instant::now();
        let output = cell(
            &context,
            &format!(
                "try:\n    run([\"bash\", \"-c\", {command:?}], check=True, timeout=1)\nexcept RunError as e:\n    assert e.result.timed_out\nelse:\n    raise AssertionError('timeout returned')"
            ),
        )
        .await;
        assert!(!output.is_error(), "{}", output.text);
        assert!(output.text.contains(r#"outcome="killed""#) && output.text.contains("timed out"));
        assert!(started.elapsed() < Duration::from_secs(5));
    }
    let output = cell(
        &context,
        "r=run([\"bash\", \"-c\", 'exec >&- 2>&-; sleep 1; exit 4'], check=False); assert r.returncode==4",
    )
    .await;
    assert!(!output.is_error(), "{}", output.text);
}

#[tokio::test]
async fn timeout_gracefully_interrupts_and_preserves_state() {
    let dir = TempDir::new("python-graceful-interrupt");
    let context = session_with_timeout(
        dir.path(),
        Confinement::Unrestricted,
        10_000,
        Duration::from_secs(1),
    );
    cell(&context, "x = 41").await;
    let started = Instant::now();
    let timed_out = cell(&context, "x += 1; time.sleep(30)").await;
    assert!(started.elapsed() < Duration::from_secs(3));
    assert_eq!(timed_out.status, Status::Failed);
    assert!(timed_out.notes.contains(r#"interrupt="requested""#));
    assert!(timed_out.notes.contains(r#"python="retained""#));
    assert!(timed_out.text.contains("KeyboardInterrupt"));
    text(&context, "x", "42").await;
}

#[tokio::test]
async fn json_stdout_survives_long_lines_in_tool_results_and_saved_output() {
    let dir = TempDir::new("python-json");
    let context = session(dir.path(), Confinement::Unrestricted, 64 * 1024);
    let result = cell(&context, r#"print(json.dumps("x " * 16385))"#).await;
    assert_eq!(
        serde_json::from_str::<String>(&result.text).unwrap(),
        "x ".repeat(16385)
    );
    text(
        &context,
        "json.loads(bart.cells[1].output.read_text()) == 'x ' * 16385",
        "True",
    )
    .await;
}

#[tokio::test]
async fn oversized_prints_keep_a_contiguous_cursor_and_honor_requested_pages() {
    let dir = TempDir::new("preview-pages");
    let budget = crate::tool::OUTPUT_BUDGET_BYTES;
    let context = session(dir.path(), Confinement::Unrestricted, budget);
    for (number, source) in [
        (1, "print('界' * 22000)"),
        (3, "for n in range(30000): print(n)"),
    ] {
        let first = Box::pin(cell(&context, source)).await;
        let prefix = &first.text[..first.prefix_len.unwrap()];
        let full = fs::read_to_string(&first.saved.as_ref().unwrap().path).unwrap();
        assert!(full.starts_with(prefix));
        assert!(!prefix.is_empty() && prefix.len() < budget / 2);
        let next = Box::pin(cell(
            &context,
            &format!("part = bart.cells[{number}].remaining()\npart\nprint('x' * 150000)"),
        ))
        .await;
        let page = next.text.split_once("<output ").unwrap().0;
        assert!(page.len() > budget / 2);
        assert!(full[prefix.len()..].starts_with(page.trim_end_matches('\n')));
    }
}

#[tokio::test]
async fn long_output_is_bounded_and_saved() {
    let dir = TempDir::new("python-shape");
    let context = session(dir.path(), Confinement::Unrestricted, 2000);
    let long = cell(&context, "for n in range(1, 25001): print(n)").await;
    assert!(long.text.len() < 2000 + 400, "{} bytes", long.text.len());
    assert!(
        long.text.contains("<output ") && long.text.starts_with("1\n2\n"),
        "{}",
        long.text
    );
    let saved = long.saved.as_ref().unwrap();
    assert!(saved.is_complete());
    let number = long.cell.unwrap();
    assert!(
        long.text
            .contains(&format!("bart.cells[{number}].remaining()")),
        "{}",
        long.text
    );
    text(
        &context,
        &format!("print(len(read(bart.cells[{number}].output).splitlines()))"),
        "25000",
    )
    .await;
    let path = &saved.path;
    assert_eq!(
        fs::read_to_string(path).unwrap().lines().count(),
        25_000,
        "the saved output is whole"
    );
    let full = fs::read_to_string(path).unwrap();
    assert!(full.len() > 100_000);
    let mut combined = long
        .text
        .strip_suffix(long.notes.trim())
        .unwrap()
        .to_owned();
    let mut pages = 0;
    while combined.len() < full.len() {
        let prefix = if pages == 0 {
            "print('α😀before ' * 30, end='')\n"
        } else {
            ""
        };
        let display = if pages % 2 == 0 {
            "part"
        } else {
            "print(part)"
        };
        let code = format!(
            "{prefix}part = bart.cells[{number}].remaining()\nwith open('part', 'wb') as file: size = file.write(part.encode())\n{display}"
        );
        let output = cell(&context, &code).await;
        assert!(
            !output.is_error() && output.notes.is_empty(),
            "{}",
            output.text
        );
        assert!(output.text.len() <= 2000);
        let part = fs::read_to_string(dir.path().join("part")).unwrap();
        assert_eq!(
            output.text.contains("<output "),
            combined.len() + part.len() < full.len()
        );
        assert!(!part.is_empty());
        combined.push_str(&part);
        assert!(full.starts_with(&combined));
        pages += 1;
    }
    assert!(pages > 3);
    assert_eq!(combined, full);
    text(
        &context,
        &format!("bart.cells[{number}].remaining()"),
        r#"<output end="true"/>"#,
    )
    .await;
    let unknown = cell(&context, "bart.cells[2].remaining()").await;
    assert!(unknown.is_error() && unknown.text.contains("read(bart.cells[2].output)"));
}

#[tokio::test]
async fn cells_reach_mcp_servers() {
    let dir = TempDir::new("python-mcp");
    let fixture = include_str!("../../../mcp/fixtures/server.py");
    let config = crate::mcp::Config::parse(
        &json!({ "mcpServers": { "com.example staging'$": { "command": "python3", "args": ["-c", fixture] } } })
            .to_string())
    .unwrap();
    let client = reqwest::Client::new();
    let store = crate::auth::Store::new(dir.path().join("auth.json"));
    let registry = crate::mcp::Registry::start(
        &config,
        crate::tool::test_support::place(dir.path(), crate::tool::Confinement::Unrestricted),
        &client,
        &store,
    );
    let context = mcp_session(dir.path(), registry, Duration::from_secs(1));
    let inventory = Box::pin(cell(&context, "find_state = 42\nmcp.find()")).await;
    assert!(inventory.text.contains("com.example staging'$"));
    let code = r#"mcp.find("com.example staging'$", query='echo')"#;
    let mut live = context.live.start("python", code, None);
    let scoped = super::call(&json!({"code": code}), "scope", &context, &live, None).await;
    live.finish(scoped.status);
    assert!(!scoped.is_error(), "{}", scoped.text);
    assert!(live.activities().rows.iter().any(|a| a.title == code));
    let found = cell(
        &context,
        r#"
for kwargs in ({"scope": 123}, {"query": 123}, {"scope": "\ud800"}, {"query": "\udfff"}):
    try:
        mcp.find(**kwargs)
    except BartError as error:
        assert next(iter(kwargs)) in str(error)
    else:
        raise AssertionError("find accepted invalid input")
assert find_state == 42
assert mcp.find("com.example staging'$/echo") is None
mcp.find("com.example staging'$/text")
mcp.find("com.example staging'$/fail")
"#,
    )
    .await;
    assert!(!found.is_error(), "{}", found.text);
    assert!(found.text.contains("mcp(\"com.example staging'$/echo\", {"));
    assert!(
        found
            .text
            .contains("mcp(\"com.example staging'$/text\", {text?: str})\nReturns plain text.")
    );
    assert!(found.text.contains(
        "mcp(\"com.example staging'$/fail\", {} (extra keys: forbidden))\nAlways fails."
    ));
    assert!(
        cell(&context, r#"mcp("com.example staging'$/echo", None)"#)
            .await
            .is_error()
    );
    text(
        &context,
        r#"
invoke = mcp
def batch():
    for i in range(2): invoke("com.example staging'$/echo", {"i": i})
batch()
mcp("com.example staging'$/text", {"token": "do not echo this"})
"#,
        "{\"i\":0}\n{\"i\":1}\n\"first\\nsecond\"",
    )
    .await;
    text(
        &context,
        r#"mcp("com.example staging'$/text", {"text": ""})"#,
        r#""""#,
    )
    .await;
    text(
        &context,
        r#"
structured = mcp("com.example staging'$/echo", {"a": [1, 2]})
plain = mcp("com.example staging'$/text", {})
assert type(structured) is dict and structured == {"a": [1, 2]}
assert plain == "first\nsecond"
rows = mcp.batch([("com.example staging'$/fail", {}), ["com.example staging'$/echo", {"a": [1, 2]}]])
assert len(rows) == 2 and rows[0]["status"] == "tool_error"
assert rows[1] == {"target": "com.example staging'$/echo", "status": "ok", "value": structured}
try:
    mcp.batch(["com.example staging'$/echo"])
except BartError as error:
    assert "no calls sent" in str(error)
else:
    raise AssertionError("batch accepted a bare target")
"#,
        "",
    )
    .await;
    let started = std::time::Instant::now();
    let hung = call(
        &json!({ "code": "mcp(\"com.example staging'$/hang\", {})" }),
        &context,
    )
    .await;
    assert!(
        started.elapsed() < Duration::from_secs(5),
        "the timeout covers helpers"
    );
    assert!(hung.is_error(), "{}", hung.text);
    assert!(
        !hung.notes.contains(r#"at_timeout="running""#),
        "{}",
        hung.text
    );
    text(&context, "6*7", "42").await;
    let failed = cell(&context, "r = mcp(\"com.example staging'$/fail\", {})").await;
    assert!(
        failed.is_error() && failed.text.contains("it failed"),
        "{}",
        failed.text
    );
    let assigned = cell(
        &context,
        "r = mcp(\"com.example staging'$/mixed\", {})\nassert r == {'rows': 2}",
    )
    .await;
    assert!(
        !assigned.is_error()
            && assigned.text.starts_with(
                "<mcp target=\"com.example staging'$/mixed\">\nnote: rows are capped\n"
            )
            && assigned.text.contains("file:///report.csv")
            && assigned
                .text
                .contains(r#"<media ref="bart.media[1]" shown="false"/>"#)
            && !assigned.text.contains(r#""rows":"#),
        "{}",
        assigned.text
    );
    assert!(assigned.media.is_empty());
    let viewed = cell(&context, "read(bart.media[1])").await;
    assert!(!viewed.is_error(), "{}", viewed.text);
    assert_eq!(viewed.media.len(), 1);
    let printed_mixed = cell(&context, "print(mcp(\"com.example staging'$/mixed\", {}))").await;
    assert!(
        !printed_mixed.is_error()
            && printed_mixed.text.contains(r#"{"rows":2}"#)
            && !printed_mixed.text.contains("saved as image"),
        "{}",
        printed_mixed.text
    );
    assert_eq!(printed_mixed.media.len(), 1);
    let mixed = cell(&context, "mcp(\"com.example staging'$/mixed\", {})").await;
    assert!(
        mixed
            .text
            .starts_with("<mcp target=\"com.example staging'$/mixed\">\nnote: rows are capped\n")
            && mixed.text.contains("file:///report.csv")
            && mixed.text.ends_with("\n{\"rows\":2}"),
        "{}",
        mixed.text
    );
    assert_eq!(mixed.media.len(), 1, "the image reaches the model");
    for prefix in ["", "r = "] {
        let broken = cell(
            &context,
            &format!("{prefix}mcp(\"com.example staging'$/broken\", {{}})"),
        )
        .await;
        let bare = prefix.is_empty();
        assert!(
            broken.is_error()
                && broken
                    .text
                    .starts_with("<mcp target=\"com.example staging'$/broken\">\n")
                && broken.text.contains("render failed")
                && broken.text.contains("file:///render.log")
                && (bare
                    || broken
                        .text
                        .contains(r#"<media ref="bart.media[2]" shown="false"/>"#)),
            "{}",
            broken.text
        );
        assert_eq!(broken.media.len(), usize::from(bare));
    }
    let batch_assigned = cell(
        &context,
        r#"
rows = mcp.batch([("com.example staging'$/text", {}), ("com.example staging'$/mixed", {})])
assert type(rows[0]["value"]) is str and rows[0]["value"] == "first\nsecond"
rows[0]["value"]
"#,
    )
    .await;
    assert!(
        !batch_assigned.is_error()
            && batch_assigned.text.starts_with(
                "<mcp target=\"com.example staging'$/mixed\" index=\"1\">\nnote: rows are capped\n"
            )
            && batch_assigned
                .text
                .contains(r#"<media ref="bart.media[3]" shown="false"/>"#)
            && batch_assigned.text.ends_with("\n'first\\nsecond'"),
        "{}",
        batch_assigned.text
    );
    assert!(batch_assigned.media.is_empty());
    let batch_view = cell(
        &context,
        r#"mcp.batch([
            ("com.example staging'$/echo", {"a": 1}),
            ("com.example staging'$/text", {}),
            ("com.example staging'$/text", {"text": ""}),
            ("bad\ntarget", {}),
            ("com.example staging'$/mixed", {}),
            ("com.example staging'$/broken", {}),
        ])"#,
    )
    .await;
    assert!(!batch_view.is_error(), "{}", batch_view.text);
    let (notes, value) = batch_view.text.rsplit_once('\n').unwrap();
    assert!(
        notes.contains(r#"<mcp target="com.example staging'$/mixed" index="4">"#)
            && notes.contains("note: rows are capped")
    );
    assert!(
        notes.contains(r#"<mcp target="com.example staging'$/broken" index="5">"#)
            && notes.contains("file:///render.log")
    );
    let rows: serde_json::Value = serde_json::from_str(value).unwrap();
    assert_eq!(rows.as_array().unwrap().len(), 6);
    assert_eq!(rows[0]["value"], json!({"a":1}));
    assert_eq!(rows[1]["value"], "first\nsecond");
    assert_eq!(rows[2]["value"], "");
    assert_eq!(rows[3]["status"], "not_sent");
    assert_eq!(rows[3]["target"], "bad\ntarget");
    assert_eq!(rows[4]["value"], json!({"rows":2}));
    assert_eq!(rows[5]["status"], "tool_error");
    let labels: Vec<_> = batch_view
        .media
        .iter()
        .map(|img| img.label.as_str())
        .collect();
    assert_eq!(
        labels,
        [
            "[4] com.example staging'$/mixed",
            "[5] com.example staging'$/broken",
        ]
    );
}

#[tokio::test]
async fn background_output_grows_and_ended_jobs_can_be_killed() {
    let dir = TempDir::new("python-jobs");
    let context = session(dir.path(), Confinement::Unrestricted, 10_000);
    let started = cell(&context,
        "j = bg_run([\"bash\", \"-c\", 'echo first; while [ ! -e next ]; do sleep 0.02; done; echo second; while [ ! -e release ]; do sleep 0.02; done'], notify='^first$')"
    ).await;
    time::timeout(Duration::from_secs(5), context.jobs.wake_ready())
        .await
        .unwrap();
    context.jobs.take_notifications();
    let first = cell(&context, "print(j)").await;
    assert!(
        !first.is_error() && first.text.contains("first"),
        "{}",
        first.text
    );
    assert!(!first.text.contains("second"), "{}", first.text);
    fs::write(dir.path().join("next"), "").unwrap();
    let id = context.live.jobs()[0].id;
    wait_live(&context, id, "second\n").await;
    let second = cell(&context, "print(j)").await;
    assert!(
        !second.is_error() && second.text.contains("first\nsecond"),
        "{}",
        second.text
    );
    assert_eq!(context.jobs.running_count(), 1);
    fs::write(dir.path().join("release"), "").unwrap();
    assert_eq!(started.jobs.len(), 1, "{}", started.text);
    context.jobs.wake_ready().await;
    assert_eq!(context.jobs.running_count(), 0);
    assert!(
        context.jobs.any(),
        "undelivered output is not a running job"
    );
    let mut finished = context.jobs.take_notifications();
    let notification = finished.remove(0);
    assert!(
        notification.text.contains("first\nsecond"),
        "{notification:?}"
    );
    let ended = cell(&context, "print(j)\nj.kill()\nj.kill()").await;
    assert!(
        !ended.is_error() && ended.text.contains("first\nsecond"),
        "{}",
        ended.text
    );

    let killed = cell(
        &context,
        "j = bg_run([\"bash\", \"-c\", 'sleep 30'])\nassert j.kill() is None",
    )
    .await;
    assert!(!killed.is_error(), "{}", killed.text);
    assert!(killed.text.contains(r#"state="cancel-requested""#));
    assert_eq!(context.jobs.running_count(), 0);
    context.jobs.wake_ready().await;
    let cancelled = context.jobs.take_notifications();
    assert_eq!(cancelled.len(), 1);
    let cancelled = cancelled.into_iter().next().unwrap();
    let crate::history::NotificationKind::JobFinished {
        id,
        outcome,
        command,
        ..
    } = cancelled.kind
    else {
        panic!("{:?}", cancelled.kind)
    };
    assert_eq!(
        (id, outcome, command.as_str()),
        (
            killed.jobs[0],
            crate::history::JobOutcome::Killed,
            r#"["bash","-c","sleep 30"]"#
        )
    );
    assert!(!cell(&context, "j.kill()").await.is_error());
}
async fn wait_live(context: &Arc<Context>, id: u64, word: &str) {
    time::timeout(Duration::from_secs(5), async {
        loop {
            if context
                .live
                .snapshot(id)
                .is_some_and(|snapshot| snapshot.output.ends_with(word))
            {
                return;
            }
            time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .unwrap();
}

fn files(dir: &Path) -> Arc<Context> {
    session(dir, Confinement::Unrestricted, 400_000)
}

type WriteCase<'a> = (&'a str, Option<&'a [u8]>, &'a str, &'a [u8]);

type EditCase<'a> = (&'a [u8], &'a str, &'a str, bool, Option<&'a [u8]>);

fn temporaries(dir: &Path) -> Vec<String> {
    fs::read_dir(dir)
        .unwrap()
        .map(|entry| entry.unwrap().file_name().to_string_lossy().into_owned())
        .filter(|name| name.contains(".bart-"))
        .collect()
}

fn py(text: &str) -> String {
    format!("{text:?}")
}

#[tokio::test]
async fn read_returns_complete_raw_text_and_displays_bounded_views() {
    let dir = TempDir::new("helper-read");
    fs::write(dir.path().join("crlf.txt"), "a\r\nb\r\n").unwrap();
    fs::write(dir.path().join("five.txt"), "1\n2\n3\n4\n5").unwrap();
    fs::write(
        dir.path().join("long.txt"),
        format!("{}\nend\n", "x".repeat(22_000)),
    )
    .unwrap();
    fs::write(dir.path().join("empty.txt"), "").unwrap();
    let context = files(dir.path());
    for (code, expected) in [
        ("read('crlf.txt')", vec![(1, "a"), (2, "b")]),
        (
            "read('five.txt', offset=2, limit=2)",
            vec![(2, "2"), (3, "3")],
        ),
        ("read('five.txt', limit=2)", vec![(1, "1"), (2, "2")]),
        ("read('five.txt', offset=5, limit=9)", vec![(5, "5")]),
    ] {
        let output = cell(&context, code).await;
        assert!(!output.is_error(), "{}", output.text);
        let rows: Vec<_> = output
            .text
            .lines()
            .filter_map(|row| {
                let (number, text) = row.split_once('|')?;
                Some((number.parse::<usize>().ok()?, text))
            })
            .collect();
        assert_eq!(rows, expected, "{code}");
        assert!(!output.text.contains('\r'));
    }
    text(
        &context,
        r#"data = read('crlf.txt')
assert data == 'a\r\nb\r\n'
assert data.splitlines(keepends=True) == ['a\r\n', 'b\r\n']
import copy, pickle
assert repr(copy.deepcopy(data)) == repr(data)
assert pickle.loads(pickle.dumps(data)) == data
assert json.loads(json.dumps({'data':data})) == {'data':'a\r\nb\r\n'}
assert read('five.txt', offset=2, limit=2) == '2\n3\n'
assert read('five.txt', offset=0) == read('five.txt', offset=1)
assert read('five.txt', offset=9) == read('five.txt', limit=0) == read('empty.txt') == ''
assert 'limit="0"' in repr(read('empty.txt', limit=0))
assert repr(read('empty.txt')) == '<read file="empty.txt"/>'
assert 'state="out-of-range" lines="5"' in repr(read('five.txt', offset=9))
print('stored silently')"#,
        "stored silently",
    )
    .await;
    text(
        &context,
        "print(read('five.txt'))",
        "<read file=\"five.txt\">\n1|1\n2|2\n3|3\n4|4\n5|5\n</read>",
    )
    .await;
    text(
        &context,
        "for p in ['five.txt']:\n    print(read(p))",
        "<read file=\"five.txt\">\n1|1\n2|2\n3|3\n4|4\n5|5\n</read>",
    )
    .await;
    text(&context, "s = read('five.txt')\nprint(s)", "1\n2\n3\n4\n5").await;
    text(&context, "print(read('five.txt'), end='')", "1\n2\n3\n4\n5").await;
    text(
        &context,
        "seen = []\np = print\nprint = seen.append\nprint(read('five.txt'))\nprint = p\nassert seen == ['1\\n2\\n3\\n4\\n5']",
        "",
    )
    .await;
    fs::write(
        dir.path().join("emoji.txt"),
        format!("{}\nend\n", "🙂".repeat(700)),
    )
    .unwrap();
    text(
        &context,
        "data = read('emoji.txt')\nassert data == '🙂' * 700 + '\\nend\\n'\nprint('intact')",
        "intact",
    )
    .await;
    for (code, first) in [
        ("read('long.txt')", "1:1-768|"),
        ("read('emoji.txt')", "1|"),
    ] {
        let cut = cell(&context, code).await;
        assert!(!cut.is_error(), "{}", cut.text);
        assert!(
            cut.text.contains(first) && cut.text.ends_with("2|end\n</read>"),
            "{}",
            cut.text
        );
    }
    let large = "αβγ".repeat(20) + "\n";
    fs::write(dir.path().join("many.txt"), large.repeat(3000)).unwrap();
    let output = cell(
        &context,
        r#"data = read('many.txt')
assert len(data.splitlines()) == 3000
assert data.endswith('αβγ' * 20 + '\n')
view = repr(data)
assert '3000|' in view
assert view.endswith('αβγ' * 20 + '\n</read>')
print('complete data; complete numbered representation')"#,
    )
    .await;
    assert!(!output.is_error(), "{}", output.text);
    assert_eq!(
        output.text.trim(),
        "complete data; complete numbered representation"
    );
    let name = format!("control\n\u{202e}{}", "x".repeat(180));
    fs::write(dir.path().join(&name), "RIGHT").unwrap();
    let output = cell(
        &context,
        &format!(
            "read('crlf.txt', limit=1)\nread({})\ndone = True",
            serde_json::to_string(&name).unwrap()
        ),
    )
    .await;
    assert!(!output.is_error(), "{}", output.text);
    assert_eq!(output.text.matches("RIGHT").count(), 1);
    assert_eq!(output.text.matches("crlf.txt").count(), 1);
    assert!(output.text.contains("<read file=") && output.text.contains(r"\u202e"));
    assert!(!output.text.contains('\u{202e}'));
    assert!(
        output
            .text
            .lines()
            .filter(|line| line.starts_with("<read "))
            .all(|line| line.len() <= 110)
    );
    let missing = cell(
        &context,
        "got = read('missing'); print('after', got is None)",
    )
    .await;
    assert!(!missing.is_error(), "{}", missing.text);
    assert!(
        missing
            .text
            .contains("<read file=\"missing\" state=\"missing\""),
        "{}",
        missing.text
    );
    assert!(missing.text.contains("after True"), "{}", missing.text);
    for code in [
        "read('.')",
        "read('five.txt', limit=-1)",
        "read('five.txt', offset=True)",
        "read('')",
    ] {
        refused(&context, code).await;
    }
}

#[tokio::test]
async fn read_never_returns_truncated_or_lossy_data() {
    let dir = TempDir::new("helper-read-bounds");
    let context = files(dir.path());
    for (name, bytes) in [
        ("binary", b"a\0b".as_slice()),
        ("invalid", b"a\xffb".as_slice()),
    ] {
        fs::write(dir.path().join(name), bytes).unwrap();
        refused(&context, &format!("read({name:?})")).await;
    }
    fs::write(dir.path().join("exact"), vec![b'x'; 16 * 1024 * 1024]).unwrap();
    text(&context, "data = read('exact')\nassert len(data) == 16 * 1024 * 1024\nview = repr(data)\nassert view.removesuffix('\\n</read>').endswith(data)\nprint('complete')", "complete").await;
    let mut file = fs::File::create(dir.path().join("huge")).unwrap();
    use std::io::{Seek, SeekFrom, Write};
    file.write_all(b"small\n").unwrap();
    file.seek(SeekFrom::Start(64 * 1024 * 1024 + 1)).unwrap();
    file.write_all(b"tail\n").unwrap();
    refused(&context, "read('huge')").await;
    text(
        &context,
        "assert read('huge', limit=1) == 'small\\n'\nprint('complete range')",
        "complete range",
    )
    .await;
    for code in [
        "read('huge', offset=2, limit=1)",
        "read('huge', offset=3, limit=1)",
    ] {
        let output = cell(&context, code).await;
        assert!(
            output.is_error() && output.text.contains("limit"),
            "{}",
            output.text
        );
    }
    text(
        &context,
        r#"previous = 'unchanged'
try:
    previous = read('huge')
except BartError:
    pass
assert previous == 'unchanged'
os.mkfifo('fifo')
try:
    read('fifo')
except BartError:
    print('refused without blocking')"#,
        "refused without blocking",
    )
    .await;
}

#[tokio::test]
async fn text_expression_display_respects_python_structure_and_composition() {
    let dir = TempDir::new("helper-expression");
    fs::write(dir.path().join("a.txt"), "ALPHA").unwrap();
    fs::write(dir.path().join("b.txt"), "BETA").unwrap();
    let context = files(dir.path());
    let output = cell(
        &context,
        r#""module documentation"
from __future__ import annotations
alias = read
def decorate(cls):
    assert cls.__doc__ == 'class documentation'
    return cls
@decorate
class Example:
    "class documentation"
    def method(self, x: NotDefined):
        "method documentation"
        for name in ['a.txt', 'b.txt']:
            alias(name)
        return read('b.txt')
assert __doc__ == 'module documentation'
assert Example.method.__doc__ == 'method documentation'
assert Example.method.__annotations__['x'] == 'NotDefined'
result = Example().method(None)
assert result == 'BETA'
assert str(read('a.txt')) == 'ALPHA'
print('DONE')"#,
    )
    .await;
    assert!(!output.is_error(), "{}", output.text);
    assert_eq!(output.text.matches("<read file=\"a.txt\">").count(), 1);
    assert_eq!(output.text.matches("<read file=\"b.txt\">").count(), 1);
    assert_eq!(output.text.matches("BETA").count(), 1);
    let output = cell(
        &context,
        r#"def generate():
    "generator documentation"
    read('a.txt')
    yield read('b.txt')
    read('a.txt')
g = generate()
value = next(g)
assert value == 'BETA'
try:
    next(g)
except StopIteration:
    pass
print('DONE')"#,
    )
    .await;
    assert!(!output.is_error(), "{}", output.text);
    assert_eq!(output.text.matches("<read file=\"a.txt\">").count(), 2);
    assert!(!output.text.contains("BETA"));
    let output = cell(
        &context,
        "def broken():\n    read('a.txt')\n    return 1 / 0\nbroken()\ndone = True",
    )
    .await;
    assert!(
        output.is_error()
            && output.text.contains("line 3")
            && output.text.contains("ZeroDivisionError"),
        "{}",
        output.text
    );
    let output = cell(&context, "Text = None").await;
    assert!(!output.is_error());
    let output = cell(&context, "read('a.txt')\ndone = True").await;
    assert!(
        !output.is_error() && output.text.contains("ALPHA"),
        "{}",
        output.text
    );
    let output = cell(&context, "import asyncio\nasync def asynchronous():\n    await asyncio.sleep(0)\n    read('a.txt')\n    return read('b.txt')\nvalue = asyncio.run(asynchronous())\nassert value == 'BETA'\nprint('DONE')").await;
    assert!(
        !output.is_error() && output.text.contains("ALPHA") && !output.text.contains("BETA"),
        "{}",
        output.text
    );
    text(&context, "Text('visible')\ndone = True", "visible").await;
    text(&context, "def data():\n    return Text('kept')\nvalue = data()\nassert value == 'kept'\nprint('silent')", "silent").await;
}

#[tokio::test]
async fn write_creates_or_replaces_keeping_line_endings_and_final_newlines() {
    let dir = TempDir::new("helper-write");
    let context = files(dir.path());
    let cases: [WriteCase; 10] = [
        ("new/nested/a.txt", None, "x\ny\n", b"x\ny\n"),
        ("b.txt", Some(b"old\n"), "x\ny\n", b"x\ny\n"),
        ("c.txt", Some(b"old\r\n"), "x\ny\n", b"x\r\ny\r\n"),
        ("d.bin", Some(b"\xFF\r\n"), "x\n", b"x\n"),
        ("e.txt", None, "x", b"x\n"),
        ("f.txt", None, "", b""),
        ("g.txt", Some(b""), "x", b"x\n"),
        ("h.txt", Some(b"old"), "new\n\r\n", b"new"),
        ("i.txt", Some(b"a\r\n"), "a\nb", b"a\r\nb\r\n"),
        ("j.txt", Some(b"same\n"), "same", b"same\n"),
    ];
    for (file, before, content, after) in cases {
        if let Some(before) = before {
            fs::write(dir.path().join(file), before).unwrap();
        }
        let output = cell(
            &context,
            &format!("assert write({}, {}) is None", py(file), py(content)),
        )
        .await;
        assert!(!output.is_error(), "{file}: {}", output.text);
        assert!(output.text.is_empty(), "{}", output.text);
        assert_eq!(fs::read(dir.path().join(file)).unwrap(), after, "{file}");
        assert_eq!(
            output.diffs.len(),
            usize::from(before.unwrap_or_default() != after),
            "{file}"
        );
        if let Some(diff) = output.diffs.first() {
            assert_eq!(diff.path, file);
            if before.is_some_and(|bytes| std::str::from_utf8(bytes).is_err()) {
                assert!(diff.hunks.contains("Binary"), "{}", diff.hunks);
                continue;
            }
            let shown_after: Vec<_> = diff
                .hunks
                .lines()
                .filter_map(|line| line.strip_prefix('+').or_else(|| line.strip_prefix(' ')))
                .collect();
            let shown_before: Vec<_> = diff
                .hunks
                .lines()
                .filter_map(|line| line.strip_prefix('-').or_else(|| line.strip_prefix(' ')))
                .collect();
            assert_eq!(
                shown_before,
                String::from_utf8_lossy(before.unwrap_or_default())
                    .lines()
                    .collect::<Vec<_>>()
            );
            assert_eq!(
                shown_after,
                std::str::from_utf8(after)
                    .unwrap()
                    .lines()
                    .collect::<Vec<_>>()
            );
            assert!(
                !output.text.contains("@@"),
                "diffs stay out of model output"
            );
        }
    }
    assert_eq!(temporaries(dir.path()), Vec::<String>::new());
}

#[tokio::test]
async fn edit_replaces_exactly_or_fails_without_writing() {
    let dir = TempDir::new("helper-edit");
    let context = files(dir.path());
    let cases: [EditCase; 13] = [
        (
            b"\xEF\xBB\xBFfn a() {}\nfn b() {}",
            "a()",
            "c()",
            false,
            Some(b"\xEF\xBB\xBFfn c() {}\nfn b() {}"),
        ),
        (
            b"one\r\ntwo\r\nthree\r\n",
            "one\ntwo",
            "1\n2",
            false,
            Some(b"1\r\n2\r\nthree\r\n"),
        ),
        (b"one\r\ntwo\nthree", "one\ntwo", "x", false, None),
        (b"x = 1;\nx = 1;\n", "x = 1;", "y", false, None),
        (b"aaa", "aa", "b", false, None),
        (
            b"x = 1;\nx = 1;\n",
            "x = 1;",
            "y = 2;",
            true,
            Some(b"y = 2;\ny = 2;\n"),
        ),
        (b"present", "absent", "x", false, None),
        (b"\xFFbinary", "binary", "x", false, None),
        (b"a\nb\n", "b\n", "c", false, Some(b"a\nc\n")),
        (b"a\nb", "b", "c\n", false, Some(b"a\nc")),
        (b"a\nb", "b", "c\n\n", false, Some(b"a\nc")),
        (b"a\r\nb\r\n", "b\n", "c", false, Some(b"a\r\nc\r\n")),
        (b"a\r\nb", "b", "c\n", false, Some(b"a\r\nc")),
    ];
    for (index, (before, old, new, all, after)) in cases.into_iter().enumerate() {
        let file = format!("{index}.txt");
        fs::write(dir.path().join(&file), before).unwrap();
        let code = format!(
            "assert edit({}, {}, {}, replace_all={}) is None",
            py(&file),
            py(old),
            py(new),
            if all { "True" } else { "False" }
        );
        let output = cell(&context, &code).await;
        assert_eq!(
            output.is_error(),
            after.is_none(),
            "case {index}: {}",
            output.text
        );
        assert_eq!(
            fs::read(dir.path().join(&file)).unwrap(),
            after.unwrap_or(before),
            "case {index}"
        );
        if after.is_some() {
            assert!(output.text.is_empty(), "{}", output.text);
        }
        assert_eq!(
            output.diffs.len(),
            usize::from(after.is_some()),
            "case {index}"
        );
        if let Some(diff) = output.diffs.first() {
            assert_eq!(diff.path, file);
            assert!(
                !output.text.contains("@@"),
                "diffs stay out of model output"
            );
        }
    }
    let near_miss = cell(
        &context,
        "write('hint.py', 'def alpha():\\n    timeout = 30\\n')\nedit('hint.py', '    timeout = 10', '    timeout = 60')",
    )
    .await;
    assert!(
        near_miss.is_error()
            && near_miss
                .text
                .contains("closest line 2: '    timeout = 30'"),
        "{}",
        near_miss.text
    );
    let amplified = cell(
        &context,
        &format!(
            "open('big', 'w').write('x' * 100_000)\nedit('big', 'x', {}, replace_all=True)",
            py(&"y".repeat(200))
        ),
    )
    .await;
    assert!(amplified.is_error(), "{}", amplified.text);
    assert_eq!(
        fs::read_to_string(dir.path().join("big")).unwrap(),
        "x".repeat(100_000)
    );
}

#[tokio::test]
async fn edit_ranges_select_exactly_one_match_and_preserve_surrounding_bytes() {
    let dir = TempDir::new("edit-ranges");
    let context = files(dir.path());
    text(
        &context,
        r"
for original, old, expected in [
    (b'x\nx\nx\n', 'x', [(1, 1), (2, 2), (3, 3)]),
    (b'h\r\na\r\nb\r\na\r\nb\r\nend', 'a\nb\n', [(2, 3), (4, 5)]),
    (b'a\na\na\n', 'a\na', [(1, 2), (2, 3)]),
    (b'x x', 'x', []),
    (b'ababa', 'aba', []),
    (b'x\n' * 30, 'x', []),
]:
    path = Path('input')
    path.write_bytes(original)
    try:
        edit(path, old, 'new')
    except BartError as e:
        ranges = [tuple(map(int, pair)) for pair in re.findall(r'within=\((\d+),(\d+)\)', str(e))]
        if original == b'a\na\na\n':
            assert 'replace_all=True' not in str(e)
    else:
        raise AssertionError('ambiguous edit succeeded')
    assert path.read_bytes() == original and ranges == expected
    for first, last in ranges:
        path.write_bytes(original)
        edit(path, old, 'new', within=(first, last))
        lines = original.splitlines(keepends=True)
        needle = old.encode().replace(b'\n', b'\r\n') if b'\r\n' in original else old.encode()
        selected = b''.join(lines[first-1:last]).replace(needle, b'new')
        assert path.read_bytes() == b''.join(lines[:first-1] + [selected] + lines[last:])
write('scoped', 'x\nx\nx\nx')
try:
    edit('scoped', 'x', 'y', within=(2, 3))
except BartError as e:
    assert 'replace_all=True, within=(2,3)' in str(e)
else:
    raise AssertionError('ambiguous scoped edit succeeded')
edit('scoped', 'x', 'y', replace_all=True, within=(2, 3))
assert Path('scoped').read_text() == 'x\ny\ny\nx\n'
print('ok')
",
        "ok",
    )
    .await;
}

#[tokio::test]
async fn edit_failures_keep_batch_scope_prior_effects_and_nested_tracebacks() {
    let dir = TempDir::new("edit-feedback");
    let context = files(dir.path());
    let path = dir.path().join("settings");
    let before = "title\u{2028}continued\r\ncount = 1\r\ncount = 3\r\n";
    fs::write(&path, before).unwrap();
    let failure = cell(
        &context,
        "write('receipt', 'paid')\nedit('settings', [('title', 'name'), ('count = 2', 'count = 4', (3, 3))])",
    )
    .await;
    assert!(failure.is_error());
    for detail in [
        "bart.cells[1].code:2",
        "edit #2",
        "settings",
        "closest line 3: 'count = 3'",
        "receipt",
        "not rolled back",
    ] {
        assert!(failure.text.contains(detail), "{}", failure.text);
    }
    assert_eq!(fs::read_to_string(path).unwrap(), before);
    assert_eq!(
        fs::read_to_string(dir.path().join("receipt")).unwrap(),
        "paid\n"
    );
    let nested = cell(
        &context,
        "def apply():\n    edit('settings', 'count', 'size')\napply()",
    )
    .await;
    for detail in ["in apply", "apply()", "BartError"] {
        assert!(nested.text.contains(detail), "{}", nested.text);
    }
    let chained = cell(
        &context,
        "try: raise LookupError('prior failure')\nexcept LookupError: edit('settings', 'count', 'size')",
    )
    .await;
    for detail in ["LookupError: prior failure", "BartError"] {
        assert!(chained.text.contains(detail), "{}", chained.text);
    }
}

#[tokio::test]
async fn edit_batches_match_the_original_and_report_where_they_fail() {
    let dir = TempDir::new("helper-edit-batch");
    let context = files(dir.path());
    let code_rs = dir.path().join("code.rs");
    fs::write(
        &code_rs,
        "fn one() {\n    log();\n}\nfn two() {\n    log();\n}\n",
    )
    .unwrap();
    let ambiguous = cell(&context, "edit('code.rs', '    log();', '    trace();')").await;
    assert!(ambiguous.is_error(), "{}", ambiguous.text);
    assert!(
        !cell(
            &context,
            "edit('code.rs', '    log();', '    trace();', within=(4, 6))"
        )
        .await
        .is_error()
    );
    assert_eq!(
        fs::read_to_string(&code_rs).unwrap(),
        "fn one() {\n    log();\n}\nfn two() {\n    trace();\n}\n"
    );
    fs::write(dir.path().join("f"), "α\r\nrepeat\r\nrepeat\r\nω\r\n").unwrap();
    let batch = cell(&context, "assert edit('f', edits=[{'old': 'repeat', 'new': 'α', 'replace_all': True}, ('α\\n', 'a much longer line\\n', (1, 1)), ('ω', '')]) is None").await;
    assert!(!batch.is_error(), "{}", batch.text);
    assert_eq!(
        fs::read_to_string(dir.path().join("f")).unwrap(),
        "a much longer line\r\nα\r\nα\r\n\r\n"
    );
    let unchanged = fs::read_to_string(dir.path().join("f")).unwrap();
    let noop = cell(&context, "edit('f', 'α\\n', 'α\\r\\n', replace_all=True)").await;
    assert!(!noop.is_error(), "{}", noop.text);
    assert_eq!(fs::read_to_string(dir.path().join("f")).unwrap(), unchanged);
    for code in [
        "edit('f', 'absent', 'absent')",
        "edit('f', edits=[('a much', 'b'), ('absent', 'c')])",
        "edit('f', edits=[('a much', 'x'), ('much longer', 'y')])",
        "edit('f', 'α', 'b', within=(4, 4))",
        "edit('f', 'α', 'b', within=(0, 1))",
        "edit('f', edits=[])",
        "edit('f', [])",
        "edit('f', [('x', 'y')], 'z')",
        "edit('f', [('x', 'y')], replace_all=True)",
        "edit('f', [('x', 'y')], edits=[('a', 'b')])",
        "edit('f', [('x', 'y')] * 1025)",
        "edit('f', edits=[('x', 'y')] * 1025)",
        "edit('missing/parent/f', 'x', 'y')",
    ] {
        refused(&context, code).await;
        assert_eq!(fs::read_to_string(dir.path().join("f")).unwrap(), unchanged);
    }
    assert!(!dir.path().join("missing").exists());
    fs::write(dir.path().join("many"), "x\n".repeat(100_001)).unwrap();
    let ambiguous = cell(&context, "edit('many', 'x', 'y')").await;
    assert!(ambiguous.is_error(), "{}", ambiguous.text);
    let excessive = cell(&context, "edit('many', 'x', 'y', replace_all=True)").await;
    assert!(excessive.is_error(), "{}", excessive.text);
    assert_eq!(
        fs::read_to_string(dir.path().join("many")).unwrap(),
        "x\n".repeat(100_001)
    );
    let partial = cell(&context, "write('partial', 'one')\nedit('partial', 'one', 'two')\nedit('partial', 'two', 'three')\nedit('partial', 'missing', 'four')").await;
    assert!(partial.is_error(), "{}", partial.text);
    assert_eq!(
        fs::read_to_string(dir.path().join("partial")).unwrap(),
        "three\n"
    );
    assert!(!partial.text.contains("Created ") && !partial.text.contains("Edited "));
    assert!(partial.notes.contains(r#"state="failed""#));
    assert_eq!(
        partial.notes.matches("edited ").count(),
        1,
        "{}",
        partial.notes
    );
    fs::write(dir.path().join("batch"), "one\ntwo\n").unwrap();
    let positional = cell(
        &context,
        "edit('batch', [('one', 'TWO'), {'old': 'two', 'new': 'THREE'}])",
    )
    .await;
    assert!(!positional.is_error(), "{}", positional.text);
    assert_eq!(
        fs::read_to_string(dir.path().join("batch")).unwrap(),
        "TWO\nTHREE\n"
    );
    let keyword = cell(&context, "edit('batch', edits=(('TWO', 'ten'),))").await;
    assert!(!keyword.is_error(), "{}", keyword.text);
    assert_eq!(
        fs::read_to_string(dir.path().join("batch")).unwrap(),
        "ten\nTHREE\n"
    );
}

#[tokio::test]
async fn background_notifications_match_once_and_complete() {
    use crate::history::NotificationKind;
    let dir = TempDir::new("job-notify");
    let context = session(dir.path(), Confinement::Unrestricted, 1000);
    let long = format!(
        "# {}\necho READY; while [ ! -e release ]; do sleep 0.01; done",
        "長".repeat(100)
    );
    for command in [
        "echo READY; echo READY; while [ ! -e release ]; do sleep 0.01; done; echo READY",
        "echo READY >&2; echo READY >&2; while [ ! -e release ]; do sleep 0.01; done; echo READY >&2",
        r"printf '\033[32mREADY\033[0m\n'; echo READY; while [ ! -e release ]; do sleep 0.01; done",
        long.as_str(),
    ] {
        let code = format!("job = bg_run([\"bash\", \"-c\", {command:?}], notify='^READY$')\njob");
        let output = cell(&context, &code).await;
        assert!(!output.is_error(), "{}", output.text);
        time::timeout(Duration::from_secs(5), context.jobs.wake_ready())
            .await
            .unwrap();
        let notes = context.jobs.take_notifications();
        assert_eq!(notes.len(), 1, "{notes:?}");
        assert_eq!(
            notes[0].kind,
            NotificationKind::JobMatched { id: output.jobs[0] }
        );
        assert!(
            notes[0].text.ends_with("\nREADY\n</match>"),
            "{}",
            notes[0].text
        );
        assert_eq!(context.jobs.running_count(), 1);
        fs::write(dir.path().join("release"), "").unwrap();
        time::timeout(Duration::from_secs(5), context.jobs.wake_ready())
            .await
            .unwrap();
        let notes = context.jobs.take_notifications();
        assert_eq!(notes.len(), 1, "{notes:?}");
        let NotificationKind::JobFinished {
            command: original, ..
        } = &notes[0].kind
        else {
            panic!("expected terminal job notification");
        };
        assert_eq!(
            serde_json::from_str::<Vec<String>>(original).unwrap(),
            ["bash", "-c", command]
        );
        assert!(
            notes[0]
                .text
                .starts_with(&format!(r#"<job id="{}" exit="0">"#, output.jobs[0]))
                && !notes[0].text.contains("bash -c "),
            "{}",
            notes[0].text
        );
        fs::remove_file(dir.path().join("release")).unwrap();
    }
    for pattern in ["[", "(?=READY)", r"(x)\1"] {
        let output = cell(
            &context,
            &format!("bg_run([\"bash\", \"-c\", 'touch marker'], notify={pattern:?})"),
        )
        .await;
        assert!(output.is_error(), "{}", output.text);
    }
    assert!(!dir.path().join("marker").exists());
    assert_eq!(context.jobs.running_count(), 0);
}

#[tokio::test]
async fn compile_invalid_cells_never_execute_the_prefix() {
    let dir = TempDir::new("invalid-cell-preflight");
    let context = session(dir.path(), Confinement::Unrestricted, 10_000);
    for tail in ["await missing()", "(yield 1)", "return 1", "break"] {
        let output = cell(
            &context,
            &format!("write('must-not-exist', 'changed')\n{tail}"),
        )
        .await;
        assert!(
            output.is_error() && output.text.contains("SyntaxError"),
            "{}",
            output.text
        );
        assert!(
            !context.cwd.join("must-not-exist").exists(),
            "{}",
            output.text
        );
    }
    text(&context, "value=40\nvalue+2", "42").await;
}

#[test]
fn description_distinguishes_readable_media_from_generation_routes() {
    use crate::provider::{Capability, Generation, GenerationMethod, Modalities};

    let mut surface = Surface {
        escape: false,
        mcp: true,
        web_search: false,
        generators: vec![
            (Generation::Image, GenerationMethod::Images),
            (Generation::Audio, GenerationMethod::Speech),
        ],
        modalities: Modalities::default(),
        mode: crate::tool::TurnMode::Session,
        subagents: false,
        swarm: false,
    };
    surface.modalities.set(Capability::Image, false);
    let text = definition(&surface).description;
    assert!(!text.contains("media inputs: none"));
    assert!(!text.contains("read(bart.media["));
    assert!(!text.contains("returned media"));
    assert!(!text.contains("video_gen("));
    let signature = |name: &str| text.lines().find(|line| line.contains(name)).unwrap();
    assert!(signature("image_gen(").contains("references"));
    assert!(!signature("audio_gen(").contains("references"));

    for input in [
        Capability::Audio,
        Capability::Video,
        Capability::Pdf,
        Capability::Document,
    ] {
        surface.modalities.set(input, true);
    }
    let text = definition(&surface).description;
    assert!(text.contains("previews Audio, Video, PDF, Document."));
    assert!(text.contains("read(bart.media["));
    assert!(text.contains("returned media"));
}

#[test]
fn the_description_names_only_what_the_session_has_and_its_interface_is_python() {
    for escape in [false, true] {
        for web_search in [false, true] {
            for display in [false, true] {
                for mcp in [false, true] {
                    let autonomous = escape != web_search;
                    let text = super::definition(&super::Surface {
                        generators: Vec::new(),
                        modalities: if display {
                            crate::provider::Modalities::vision()
                        } else {
                            Default::default()
                        },
                        mcp,
                        escape,
                        web_search,
                        mode: if autonomous {
                            crate::tool::TurnMode::Prompt(crate::tool::BackgroundJobs::Stop)
                        } else {
                            crate::tool::TurnMode::Session
                        },
                        subagents: false,
                        swarm: false,
                    })
                    .description;
                    let case = format!(
                        "escape={escape} web_search={web_search} display={display} mcp={mcp}"
                    );
                    assert_eq!(text.contains("sandbox: bool"), escape, "{case}");
                    assert_eq!(text.contains("sandbox=False"), escape, "{case}");
                    assert_eq!(text.contains("previews Image."), display, "{case}");
                    assert_eq!(text.contains(".wait("), autonomous, "{case}");
                    assert_eq!(text.contains("def wait(self"), autonomous, "{case}");
                    assert!(
                        !text.contains("one-line status")
                            && !text.contains("The user cannot reply")
                    );
                    assert!(!text.contains("def display("), "{case}");
                    assert_eq!(text.contains("returned media"), display && mcp, "{case}");
                    assert_eq!(text.contains("web_search"), web_search, "{case}");
                    assert_eq!(text.contains("mcp."), mcp, "{case}");
                    assert_eq!(text.contains("mcp.find("), mcp, "{case}");
                    assert_eq!(text.contains("mcp("), mcp, "{case}");
                    assert_eq!(text.contains("mcp.batch("), mcp, "{case}");
                    let (intro, block) = text.split_once("```python\n").expect("Python stub");
                    let examples = intro
                        .lines()
                        .filter(|line| line.starts_with("    "))
                        .collect::<Vec<_>>()
                        .join("\n");
                    let (stub, _) = block.split_once("```").expect("closed Python stub");
                    let mut parse = std::process::Command::new("python3")
                        .args([
                            "-I",
                            "-c",
                            "import ast, sys, textwrap; ast.parse(textwrap.dedent(sys.argv[1]), feature_version=(3, 10)); ast.parse(sys.stdin.read(), feature_version=(3, 10))",
                            &examples,
                        ])
                        .stdin(std::process::Stdio::piped())
                        .spawn()
                        .unwrap();
                    std::io::Write::write_all(&mut parse.stdin.take().unwrap(), stub.as_bytes())
                        .unwrap();
                    assert!(
                        parse.wait().unwrap().success(),
                        "{case}: the stub is not Python 3.10:\n{stub}"
                    );
                }
            }
        }
    }
}

#[tokio::test]
async fn job_wait_exists_only_in_autonomous_sessions() {
    use crate::tool::{BackgroundJobs, TurnMode};
    for (mode, can_wait) in [
        (TurnMode::Session, false),
        (TurnMode::Prompt(BackgroundJobs::Stop), true),
        (TurnMode::Subagent, true),
    ] {
        let dir = TempDir::new("python-job-wait");
        let context = session(dir.path(), Confinement::Unrestricted, 10_000);
        context.set_turn_mode(mode);
        let code = if can_wait {
            "job = bg_run(['echo', 'waited'])"
        } else {
            "job = bg_run(['true'])"
        };
        let started = cell(&context, code).await;
        assert!(!started.is_error(), "{}", started.text);
        if can_wait {
            let output = cell(&context, "r = job.wait()\nassert type(r) is Result and r.returncode == 0 and r.stdout == 'waited\\n'\nbart.jobs[job.id].wait()").await;
            assert!(!output.is_error(), "{}", output.text);
            assert_eq!(output.text, "<job id=\"1\" exit=\"0\">\nwaited\n</job>");
            assert_eq!(output.waited_jobs, [1]);
            assert!(context.jobs.has_notifications());
            let assigned = cell(&context, "bad = bg_run(['false']).wait()").await;
            assert_eq!(assigned.text, r#"<job id="2" exit="1"/>"#);
            assert_eq!(assigned.waited_jobs, [2]);
        } else {
            text(&context, "print(hasattr(job, 'wait'))", "False").await;
        }
    }
}

#[tokio::test]
async fn invalid_arguments_do_not_start_a_cell_or_cut_the_refusal_to_the_preview_budget() {
    let dir = TempDir::new("invalid-arguments");
    let context = session(dir.path(), Confinement::Unrestricted, 32);
    let mut rejected = call(&json!({"code":"print(42)", "</not-run>&":1}), &context).await;
    crate::tool::deliver(&mut rejected, &context).await;
    assert!(rejected.is_error() && rejected.cell.is_none());
    assert!(rejected.text.starts_with("<not-run>invalid arguments"));
    assert!(rejected.text.contains("&lt;/not-run&gt;&amp;"));
    assert!(rejected.text.ends_with("</not-run>"));
    let accepted = cell(&context, "print(42)").await;
    assert_eq!(accepted.cell, Some(1));
    assert_eq!(accepted.text, "42");
}

#[test]
fn cell_arguments_ignore_timeout_and_reject_other_unknown_keys() {
    assert!(Arguments::parse(&json!({"restart": true, "timeout": 30})).is_err());
    assert!(Arguments::parse(&json!({"code": 3, "timeout": 30})).is_err());
    assert!(Arguments::parse(&json!({"code": "1", "restart": "yes", "timeout": 30})).is_err());
    assert!(
        !Arguments::parse(&json!({"code": "1", "timeout": 30}))
            .unwrap()
            .restart
    );
    assert!(
        !Arguments::parse(&json!({"code": "1", "timeout": null}))
            .unwrap()
            .restart
    );
    assert!(
        Arguments::parse(&json!({"code": "", "restart": true, "timeout": 30}))
            .unwrap()
            .restart
    );
    let err = Arguments::parse(&json!({"code": "1", "cwd": "/tmp"}))
        .err()
        .unwrap();
    assert_eq!(
        err,
        "invalid arguments: unknown field `cwd`, expected `code` or `restart`"
    );
    assert!(Arguments::parse(&json!({"code": "1", "extra": 1})).is_err());
}

#[tokio::test]
async fn fixed_cell_timeout_ignores_timeout_argument_and_pauses_during_bounded_run_and_job_wait() {
    let dir = TempDir::new("python-pause-default-timeout");
    let context = session_with_timeout(
        dir.path(),
        Confinement::Unrestricted,
        10_000,
        Duration::from_secs(1),
    );
    context.set_turn_mode(crate::tool::TurnMode::Prompt(
        crate::tool::BackgroundJobs::Stop,
    ));

    let accepted = call(&json!({ "code": "print(1)", "timeout": 0 }), &context).await;
    assert_eq!(accepted.status, Status::Succeeded, "{}", accepted.text);
    assert_eq!(accepted.text, "1");
    let invalid = cell(&context, "run(['true'], check=True, timeout=900)").await;
    assert!(invalid.is_error());
    assert_eq!(
        invalid.text.trim(),
        r#"<error ref="bart.cells[2].code:1">BartError: timeout must be a finite number from 1 to 600 seconds; use bg_run() for longer commands</error>"#
    );

    let output = call(&json!({
        "code": "r1 = run(['bash', '-c', 'sleep 0.8; echo first'], timeout=5, check=True)\nr2 = run(['bash', '-c', 'sleep 0.8; echo second'], timeout=5, check=True)\nprint(r1.stdout.strip(), r2.stdout.strip())"
    }), &context)
    .await;
    assert_eq!(output.status, Status::Succeeded, "{}", output.text);
    assert!(output.text.ends_with("first second"), "{}", output.text);

    let timed_out_run = call(&json!({
        "code": "try:\n    run(['bash', '-c', 'sleep 5'], timeout=1, check=True)\nexcept RunError as e:\n    print('caught', e.result.timed_out)"
    }), &context)
    .await;
    assert_eq!(
        timed_out_run.status,
        Status::Succeeded,
        "{}",
        timed_out_run.text
    );
    assert!(
        timed_out_run.text.starts_with("caught True\n")
            && timed_out_run.text.contains(r#"outcome="killed""#)
            && timed_out_run.text.contains("timed out"),
        "{}",
        timed_out_run.text
    );

    let job_waited = call(&json!({
        "code": "try:\n    j0 = bg_run(['true'])\n    j0.wait(timeout=0)\n    raise AssertionError('expected BartError')\nexcept BartError as e:\n    assert 'bg_run' not in str(e)\n    j0.wait()\nj = bg_run(['bash', '-c', 'sleep 1.4; echo done'])\nr = j.wait(timeout=5)\nprint(r.stdout.strip())"
    }), &context)
    .await;
    assert_eq!(job_waited.status, Status::Succeeded, "{}", job_waited.text);
    assert!(job_waited.text.ends_with("done"), "{}", job_waited.text);

    let exhausted = cell(
        &context,
        "import time\ntime.sleep(0.6)\nr = run(['bash', '-c', 'sleep 1.2; echo waited'], timeout=5, check=True)\nprint(r.stdout.strip())\ntime.sleep(0.6)\nprint('unreachable')",
    )
    .await;
    assert_eq!(exhausted.status, Status::Failed, "{}", exhausted.text);
    assert!(exhausted.text.contains("waited"), "{}", exhausted.text);
    assert!(
        exhausted.text.contains("KeyboardInterrupt"),
        "{}",
        exhausted.text
    );
    assert!(
        !exhausted.text.contains("unreachable"),
        "{}",
        exhausted.text
    );
    text(&context, "r.returncode", "0").await;
}

#[tokio::test]
async fn completed_jobs_leave_room_for_foreground_commands_and_limit_launches_before_spawn() {
    let dir = TempDir::new("job-backlog");
    let context = session(dir.path(), Confinement::Unrestricted, 10000);
    let first = cell(&context, "batch = [bg_run(['true']) for _ in range(16)]").await;
    assert!(!first.is_error(), "{}", first.text);
    context.jobs.settled().await;
    text(
        &context,
        "print(run(['echo', 'foreground'], check=True).stdout.strip())",
        "foreground",
    )
    .await;
    let saturated = cell(
        &context,
        r"import time
for n in range(100):
    job_handle = bg_run(['touch', 'ran-' + str(n)])
    while job_handle.outcome is None:
        time.sleep(.01)",
    )
    .await;
    assert!(
        saturated.is_error() && saturated.text.contains("reports are waiting"),
        "{}",
        saturated.text
    );
    assert!(
        !dir.path()
            .join(format!("ran-{}", saturated.jobs.len()))
            .exists()
    );
    text(
        &context,
        "print(run(['echo', 'at-capacity'], check=True).stdout.strip())",
        "at-capacity",
    )
    .await;
    assert_eq!(
        context.jobs.take_notifications().len(),
        first.jobs.len() + saturated.jobs.len()
    );
    assert!(!cell(&context, "bg_run(['true'])").await.is_error());
    context.jobs.settled().await;
}

#[tokio::test]
async fn full_job_registry_refuses_foreground_before_spawning_and_recovers() {
    let dir = TempDir::new("python-full-jobs");
    let context = session(dir.path(), Confinement::Unrestricted, 10000);
    let result = cell(
        &context,
        "handles = [bg_run([\"bash\", \"-c\", 'sleep 30']) for _ in range(16)]\nrun([\"bash\", \"-c\", 'touch must-not-exist'], check=True)",
    )
    .await;
    assert!(
        result.is_error() && result.text.contains("16 background jobs"),
        "{}",
        result.text
    );
    assert!(!dir.path().join("must-not-exist").exists());
    assert_eq!(context.jobs.running_count(), 16);
    let ended = cell(&context, "for j in handles: j.kill()\nprint('stopped')").await;
    assert!(
        !ended.is_error() && ended.text.ends_with("stopped"),
        "{}",
        ended.text
    );
    assert_eq!(context.jobs.running_count(), 0);
}

#[tokio::test]
async fn restarting_python_kills_its_owned_descendants() {
    let dir = TempDir::new("python-restart-tree");
    let context = session(dir.path(), Confinement::Unrestricted, 10000);
    let result = cell(&context, r#"import subprocess, sys
p = subprocess.Popen([sys.executable, '-c', "import os,time; open('pid','w').write(str(os.getpid())); time.sleep(30)"], start_new_session=sys.platform == 'linux', stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL)
while not pathlib.Path('pid').exists(): time.sleep(.01)
print('ready')"#).await;
    assert!(
        !result.is_error() && result.text.ends_with("ready"),
        "{}",
        result.text
    );
    let pid = fs::read_to_string(dir.path().join("pid")).unwrap();
    let restarted = call(
        &json!({"code": "print('fresh')", "restart": true}),
        &context,
    )
    .await;
    assert!(
        !restarted.is_error() && restarted.text[..restarted.prefix_len.unwrap()].ends_with("fresh"),
        "{}",
        restarted.text
    );
    wait_until_dead(pid.trim()).await;
}

#[tokio::test]
async fn cancelling_an_unobserved_foreground_result_stops_its_adopted_descendants() {
    let dir = TempDir::new("python-shell-handoff-cancel");
    let context = session(dir.path(), Confinement::Unrestricted, 10000);
    let live = context.live.start("cancel", "", None);
    let request = crate::tool::execution::Request::parse(
        json!({"argv": ["bash", "-c", "sleep 30 & echo $! > pid"], "timeout": 10}),
        crate::tool::Escape::Withheld,
    )
    .unwrap();
    let mut pending = super::helpers::start_program(
        &request,
        crate::tool::output::CommandName::Process { cell: 1, call: 1 },
        &context,
        live.progress(),
    )
    .await
    .unwrap();
    let result = (&mut pending.task).await.unwrap();
    assert_eq!(result.code, 0);
    assert!(result.adopted.is_some(), "{result:?}");
    // The interpreter never consumed the completed worker's response.
    drop(pending);
    context.jobs.settled().await;
    wait_until_dead(fs::read_to_string(dir.path().join("pid")).unwrap().trim()).await;
    assert_eq!(context.jobs.running_count(), 0);
}

#[tokio::test]
async fn run_views_are_readable_without_loose_files_and_export_on_demand() {
    let dir = TempDir::new("python-packed-runs");
    let context = session(dir.path(), Confinement::Unrestricted, 10_000);
    let first = Box::pin(cell(&context, r#"
r = run(["python3", "-c", "import sys; sys.stdout.write('line\\n'*130000); sys.stderr.write('warn\\n')"], check=True)
assert r.stdout == 'line\n'*130000 and r.stderr == 'warn\n'
assert len(r.output) == 650005
assert r.stdout.count('\n') == 130000
assert list(bart.cells[1].run) == list(bart.cells[1].stdout) == list(bart.cells[1].stderr) == list(bart.cells[1].combined) == [1]
assert not list(bart.cells[1].code.parent.glob('run-1-*'))
print('views read')"#)).await;
    assert!(
        !first.is_error() && first.text.contains("views read"),
        "{}",
        first.text
    );
    drop(context);
    let resumed = session(dir.path(), Confinement::Unrestricted, 10_000);
    Box::pin(text(
        &resumed,
        r"
assert list(bart.cells[1].run) == [1]
assert bart.cells[1].stdout[1].read_bytes() == b'line\n'*130000
assert not list(bart.cells[1].code.parent.glob('run-1-1.log'))
assert bart.cells[1].stderr[1].read_bytes() == b'warn\n'
print('restored')",
        "restored",
    ))
    .await;
}

#[tokio::test]
async fn earlier_cells_processes_and_jobs_are_files_by_number_across_restarts() {
    let dir = TempDir::new("python-saved");
    let context = session(dir.path(), Confinement::Unrestricted, 10_000);
    let first = cell(
        &context,
        "run([\"bash\", \"-c\", 'echo one'], check=True); print(run([\"bash\", \"-c\", 'echo two'], check=True).stdout, end='')",
    )
    .await;
    let number = first.cell.unwrap();
    let started = cell(
        &context,
        "print(bg_run([\"bash\", \"-c\", 'echo jobbed']).id)",
    )
    .await;
    context.jobs.settled().await;
    let restarted = call(
        &json!({"restart": true, "code": format!(
            "assert 'echo one' in read(bart.cells[{number}].code)\nassert read(bart.cells[{number}].run[2]) == 'two\\n'\nsaved = read(bart.cells[{number}].output)\nassert 'one' in saved and 'two' in saved\nassert 'jobbed' in bart.jobs[{}].stdout\nprint('artifacts recovered')", started.jobs[0])}),
        &context,
    ).await;
    assert!(
        !restarted.is_error() && restarted.text.contains("artifacts recovered"),
        "{}",
        restarted.text
    );
    for missing in [
        "bart.cells[999]",
        "bart.cells[1].run[9]",
        "bart.media[1]",
        "bart.pastes[1]",
        "bart.cells[0]",
    ] {
        refused(&context, missing).await;
    }
    text(
        &context,
        &format!(
            "assert {number} in bart.cells and 999 not in bart.cells and 0 not in bart.cells and 'x' not in bart.cells and True not in bart.cells\nassert bart.cells.get(True) is None and bart.cells.get({number}).output == bart.cells[{number}].output\nassert ({number}, bart.cells[{number}]) in bart.cells.items() and (999, None) not in bart.cells.items()\nbart.cells[{number}].output.with_name('job-999.json').touch()\nassert 999 not in bart.jobs and bart.jobs.get(999) is None\nassert 1 not in bart.pastes and bart.pastes.get(1) is None\nassert 1 not in bart.media and bart.media.get(1, 'none') == 'none'\nassert 2 in bart.cells[{number}].run and 9 not in bart.cells[{number}].run\nassert bart.cells[{number}].run.get(9) is None and bart.cells[{number}].run.get(2) == bart.cells[{number}].run[2]\nprint('mapping ok')"
        ),
        "mapping ok",
    )
    .await;
    cell(&context, "jobs, cells, media, pastes, history = range(5)").await;
    text(
        &context,
        "print(jobs, cells, media, pastes, history, 1 in bart.cells)",
        "0 1 2 3 4 True",
    )
    .await;
}

#[tokio::test]
async fn a_call_that_only_waited_for_a_busy_cell_is_not_numbered_as_one() {
    let dir = TempDir::new("python-busy");
    let context = session_with_timeout(
        dir.path(),
        Confinement::Unrestricted,
        10_000,
        Duration::from_secs(1),
    );
    let busy = call(
        &json!({"code": "import signal, time\nsignal.signal(signal.SIGINT, signal.SIG_IGN)\ntime.sleep(60)"}),
        &context,
    )
    .await;
    assert!(
        busy.notes.contains(r#"at_timeout="running""#),
        "{}",
        busy.text
    );
    let waited = call(&json!({"code": "print('never')"}), &context).await;
    assert!(waited.is_error());
    assert!(
        waited
            .notes
            .contains(&format!(r#"waiting_for_cell="{}""#, busy.cell.unwrap()))
    );
    assert!(!waited.text.contains("never"));
    assert_eq!(
        waited.cell, None,
        "its code never ran, so nothing may point at it"
    );
    let after = call(&json!({"code": "print('ran')", "restart": true}), &context).await;
    let ran = after.cell.unwrap();
    assert!(ran > busy.cell.unwrap());
    assert!(!after.is_error() && !after.notes.contains("<not-run"));
    text(
        &context,
        &format!("code = read(bart.cells[{ran}].code)\nprint(code)"),
        "print('ran')",
    )
    .await;
}

#[tokio::test]
async fn adopted_output_reports_eof_per_stream() {
    const ISOLATED: &str = "BART_TEST_ADOPTED_EOF";
    if std::env::var_os(ISOLATED).is_none() {
        let output = std::process::Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                std::thread::current().name().unwrap(),
                "--nocapture",
            ])
            .env(ISOLATED, "1")
            .output()
            .unwrap();
        assert!(output.status.success(), "{output:?}");
        return;
    }

    let dir = TempDir::new("adoption-eof");
    let context = session(dir.path(), Confinement::Unrestricted, 10_000);
    let output = cell(&context, r#"
for redirect, stdout_eof, stderr_eof in [
    ("exec >/dev/null 2>&1;", True, True),
    ("exec >/dev/null;", True, False),
    ("exec 2>/dev/null;", False, True),
    ("", False, False),
]:
    r = run(["sh", "-c", f"echo stdout; echo stderr >&2; {redirect} sleep 30 & exit 0"], check=True)
    assert r.retained_job is not None, redirect
    j = bart.jobs[r.retained_job]
    try:
        assert r.stdout_file.path.read_bytes() == b"stdout\n"
        assert r.stderr_file.path.read_bytes() == b"stderr\n"
        for result in (r, j):
            streams = (result.stdout_file, result.stderr_file, result.output_file)
            complete = tuple(s.incomplete is None for s in streams)
            assert complete == (stdout_eof, stderr_eof, stdout_eof and stderr_eof), (redirect, streams)
    finally:
        j.kill()
"#).await;
    assert!(!output.is_error(), "{}", output.text);
}

#[tokio::test]
async fn an_adopted_foreground_job_is_reachable_and_numbered_as_a_job() {
    let dir = TempDir::new("python-adopted");
    let context = session(dir.path(), Confinement::Unrestricted, 10_000);
    let adopted = cell(
        &context,
        "r = run([\"bash\", \"-c\", 'echo before; (sleep 0.3; echo after) & exit 0'], check=True); print(r.stdout_file.path.read_text())",
    )
    .await;
    let id = *adopted
        .jobs
        .first()
        .unwrap_or_else(|| panic!("{}", adopted.text));
    context.jobs.settled().await;
    text(
        &context,
        &format!("j = bart.jobs[{id}]\nassert j.stdout == 'before\\nafter\\n' and j.stderr == ''\nassert j.outcome == {{'exit':0}} and j\nassert j.stdout_file.path == r.stdout_file.path\nt = repr(j); print('before' in t and 'after' in t)"),
        "True",
    )
    .await;
    let reopened = crate::tool::output::Storage::open(context.artifacts.dir(), None).unwrap();
    assert_eq!(
        reopened.highest_job(),
        id,
        "a reopened session numbers after it"
    );
}

#[tokio::test]
async fn read_accepts_a_binary_ppm_and_rejects_a_truncated_raster() {
    let dir = TempDir::new("python-display-ppm");
    let context = session(dir.path(), Confinement::Unrestricted, 10_000);
    let path = dir.path().join("frame.ppm");
    fs::write(&path, b"P6\n2 1\n255\n #\n\xff\x80\0").unwrap();
    let output = cell(&context, "read('frame.ppm')").await;
    assert!(!output.is_error(), "{}", output.text);
    assert_eq!(output.media.len(), 1);
    assert_eq!(output.media[0].media_type(), "image/png");
    fs::write(path, b"P6\n2 1\n255\nabc").unwrap();
    let output = cell(&context, "read('frame.ppm')").await;
    assert!(output.is_error() && output.media.is_empty());
    assert!(output.text.contains("raster size"), "{}", output.text);
}

#[tokio::test]
async fn showing_a_saved_image_again_names_it_without_its_path() {
    let dir = TempDir::new("python-image-again");
    let context = session(dir.path(), Confinement::Unrestricted, 10_000);
    fs::write(
        context.artifacts.dir().join("media-3.png"),
        crate::history::test_support::PNG,
    )
    .unwrap();
    let printed = cell(&context, "image = read(bart.media[3])\nprint(image)").await;
    let saved = context.artifacts.dir().to_string_lossy().into_owned();
    assert_eq!(printed.media.len(), 0);
    assert!(
        printed.text.contains("call read(image) bare to view"),
        "{}",
        printed.text
    );
    assert!(printed.text.contains("bart.media[3]"));
    assert!(!printed.text.contains(&saved));
    let mut shown = cell(&context, "read(image)").await;
    assert!(!shown.text.contains(&saved), "{}", shown.text);
    assert_eq!(shown.media.len(), 1);
    assert_eq!(shown.media[0].label, "bart.media[3]");
    assert!(shown.text.is_empty(), "{}", shown.text);
    let media = crate::tool::deliver(&mut shown, &context).await;
    assert_eq!(
        fs::read(&media[0].path).unwrap(),
        crate::history::test_support::PNG
    );
    let shown = call(
        &json!({"restart":true,"code":format!("read(bart.media[{}])", media[0].number)}),
        &context,
    )
    .await;
    assert_eq!(shown.media[0].bytes(), crate::history::test_support::PNG);
    assert!(!shown.text.contains("will be shown"));
}

#[tokio::test]
async fn a_busy_cell_keeps_its_number_and_shell_order_while_the_next_call_waits() {
    let dir = TempDir::new("python-busy-processes");
    let context = session_with_timeout(
        dir.path(),
        Confinement::Unrestricted,
        10_000,
        Duration::from_secs(1),
    );
    let release = dir.path().join("release");
    let busy = call(
        &json!({"code": "import pathlib, signal, time\nsignal.signal(signal.SIGINT, signal.SIG_IGN)\nrun([\"bash\", \"-c\", 'echo first'], check=True)\nwhile not pathlib.Path('release').exists():\n    time.sleep(0.05)\nprint(run([\"bash\", \"-c\", 'echo second'], check=True).stdout, end='')"}),
        &context,
    )
    .await;
    let first = busy.cell.unwrap();
    assert!(
        busy.notes.contains(r#"at_timeout="running""#),
        "{}",
        busy.text
    );
    let (next, ()) = tokio::join!(cell(&context, "print('next')"), async {
        tokio::time::sleep(Duration::from_millis(200)).await;
        fs::write(&release, "").unwrap();
    });
    assert!(
        next.text[..next.prefix_len.unwrap()].contains("second")
            && next
                .text
                .contains(&format!(r#"<cell id="{}" part="result"/>"#, first + 1))
            && next.text[..next.prefix_len.unwrap()].ends_with("next"),
        "{}",
        next.text
    );
    assert_eq!(
        next.cell,
        Some(first + 1),
        "waiting allocates no other cell"
    );
    text(
        &context,
        &format!(
            "print(read(bart.cells[{first}].run[2]) + read(bart.cells[{first}].output).splitlines()[-1])"
        ),
        "second\nsecond",
    )
    .await;
}

#[tokio::test]
async fn a_foreground_job_that_cannot_get_its_log_is_not_adopted() {
    let dir = TempDir::new("python-adopt-full");
    let context = session(dir.path(), Confinement::Unrestricted, 10_000);
    std::fs::write(context.artifacts.dir().join("job-1.log"), "existing log").unwrap();
    let result = cell(
        &context,
        r#"r=run(["bash", "-c", '(sleep 0.05; echo after; touch completed) & exit 0'], check=True)
assert pathlib.Path('completed').exists()
assert r.stdout == "after\n"
print('after')"#,
    )
    .await;
    assert!(result.jobs.is_empty(), "{}", result.text);
    assert!(
        result.text.contains("after"),
        "the foreground call waited for its descendant: {}",
        result.text
    );
}

#[tokio::test]
async fn a_matched_line_notice_stays_short_however_long_the_line() {
    let dir = TempDir::new("python-match-clip");
    let context = session(dir.path(), Confinement::Unrestricted, 10_000);
    cell(
        &context,
        "bg_run([\"bash\", \"-c\", \"printf 'x%.0s' $(seq 20000); echo\"], notify='x')",
    )
    .await;
    context.jobs.settled().await;
    let matched = context
        .jobs
        .take_notifications()
        .into_iter()
        .find(|note| {
            matches!(
                note.kind,
                crate::history::NotificationKind::JobMatched { .. }
            )
        })
        .unwrap();
    assert!(matched.text.chars().count() < 300, "{}", matched.text);
    assert!(
        matched.text.contains(r#"partial="true""#),
        "{}",
        matched.text
    );
}

#[tokio::test]
async fn every_name_the_stub_defines_exists_in_cells_with_its_parameters() {
    let dir = TempDir::new("python-stub-drift");
    let context = session(dir.path(), Confinement::Unrestricted, 1_000_000);
    let description = super::definition(&super::Surface {
        generators: Vec::new(),
        mcp: true,
        modalities: crate::provider::Modalities::vision(),
        escape: false,
        web_search: false,
        mode: crate::tool::TurnMode::Session,
        subagents: false,
        swarm: false,
    })
    .description;
    let stub = description
        .split_once("```python\n")
        .and_then(|(_, rest)| rest.split_once("```"))
        .unwrap()
        .0;
    let check = format!(
        r#"
import ast, inspect
problems = []
def params(node):
    a = node.args
    names = [x.arg for x in a.posonlyargs + a.args] + (["*" + a.vararg.arg] if a.vararg else []) + [x.arg for x in a.kwonlyargs] + (["**" + a.kwarg.arg] if a.kwarg else [])
    return names, [ast.literal_eval(d) for d in a.defaults + [d for d in a.kw_defaults if d is not None]]
declared = {{}}
body = ast.parse({stub:?}).body
private = {{node.name: node for node in body if isinstance(node, ast.ClassDef) and node.name.startswith("_")}}
for node in body:
    if isinstance(node, ast.FunctionDef):
        declared.setdefault(node.name, []).append(node)
    elif isinstance(node, ast.AnnAssign) and getattr(node.annotation, "id", None) in private:
        for member in private[node.annotation.id].body:
            if isinstance(member, ast.FunctionDef):
                name = node.target.id if member.name == "__call__" else f"{{node.target.id}}.{{member.name}}"
                member.args.posonlyargs = [a for a in member.args.posonlyargs if a.arg != "self"]
                member.args.args = [a for a in member.args.args if a.arg != "self"]
                declared.setdefault(name, []).append(member)
    elif isinstance(node, ast.ClassDef) and not node.name.startswith("_"):
        try:
            runtime = eval(node.name)
        except NameError:
            problems.append(f"class {{node.name}} is missing")
            continue
        if node.name == "Edit":
            continue
        init = inspect.signature(runtime.__init__).parameters if "__init__" in vars(runtime) else {{}}
        for member in node.body:
            name = getattr(member, "name", None) or getattr(getattr(member, "target", None), "id", None)
            if name and not name.startswith("_") and not hasattr(runtime, name) and name not in init:
                problems.append(f"{{node.name}}.{{name}} is missing")
    elif isinstance(node, ast.AnnAssign):
        try:
            eval(node.target.id)
        except NameError:
            problems.append(f"{{node.target.id}} is missing")
for name, nodes in declared.items():
    try:
        runtime = inspect.signature(eval(name)).parameters.values()
    except NameError:
        problems.append(f"{{name}} is missing")
        continue
    names = [{{p.VAR_POSITIONAL: "*", p.VAR_KEYWORD: "**"}}.get(p.kind, "") + p.name for p in runtime]
    defaults = [p.default for p in runtime if p.default is not p.empty]
    stub_names = sorted({{n for node in nodes for n in params(node)[0]}})
    if sorted(names) != stub_names:
        problems.append(f"{{name}}: runtime {{names}} vs stub {{stub_names}}")
    if len(nodes) == 1 and params(nodes[0])[1] != defaults:
        problems.append(f"{{name}}: runtime defaults {{defaults}} vs stub {{params(nodes[0])[1]}}")
print(problems)
"#
    );
    text(&context, &check, "[]").await;
}

#[tokio::test]
async fn interrupted_mcp_startup_waits_dispatch_nothing_and_leave_startup_running() {
    let dir = TempDir::new("python-mcp-starting");
    let gate = dir.path().join("gate");
    let calls = dir.path().join("calls");
    let config = crate::mcp::Config::parse(
        &json!({"mcpServers":{"fx":{
            "command":"python3", "args":["-c",include_str!("../../../mcp/fixtures/server.py")],
            "env":{"FIXTURE_START_GATE":gate,"FIXTURE_CALL_FILE":calls}
        }}})
        .to_string(),
    )
    .unwrap();
    let registry = crate::mcp::Registry::start(
        &config,
        crate::tool::test_support::place(dir.path(), Confinement::Unrestricted),
        &reqwest::Client::new(),
        &crate::auth::Store::new(dir.path().join("auth.json")),
    );
    let context = mcp_session(dir.path(), Arc::clone(&registry), Duration::from_secs(1));
    let interrupted = call(&json!({"code":"mcp('fx/echo', {})"}), &context).await;
    assert!(interrupted.is_error());
    assert!(
        !calls.exists(),
        "a cancelled readiness wait dispatches no tool"
    );
    assert!(matches!(
        registry.states()[0].1,
        crate::mcp::State::Starting
    ));
    fs::write(gate, "release").unwrap();
    for args in [r#"{"image":"not-base64"}"#, r#"{"mime":"image/jpeg"}"#] {
        let shown = cell(&context, &format!("mcp('fx/mixed', {args})")).await;
        assert!(
            !shown.is_error() && shown.media.is_empty() && shown.text.contains("not shown"),
            "{}",
            shown.text
        );
    }
    assert!(matches!(
        registry.states()[0].1,
        crate::mcp::State::Ready { .. }
    ));
    assert_eq!(
        fs::read_to_string(calls).unwrap().lines().count(),
        2,
        "no replay on presentation failure"
    );
}

#[tokio::test]
async fn writable_targets_preserve_change_and_replacement_detection() {
    let dir = TempDir::new("python-target-races");
    let context = session(dir.path(), Confinement::Unrestricted, 2000);
    let output = cell(
        &context,
        r#"
Target = write.__globals__['_Target']
for mode in ('modify', 'replace', 'metadata'):
    pathlib.Path('target').write_text('original')
    with Target('target', False) as target:
        assert target.read() == b'original'
        if mode == 'modify':
            pathlib.Path('target').write_text('external')
        elif mode == 'replace':
            pathlib.Path('replacement').write_text('external')
            os.replace('replacement', 'target')
        else:
            os.chmod('target', 0o600)
        try:
            target.commit(b'unsafe', 'probe')
        except BartError as error:
            assert 'changed' in str(error), str(error)
        else:
            raise AssertionError('concurrent change was accepted: ' + mode)
        assert pathlib.Path('target').read_text() != 'unsafe'
print('changes refused')
"#,
    )
    .await;
    assert!(!output.is_error(), "{}", output.text);
    assert!(output.text.contains("changes refused"));
}

#[tokio::test]
async fn writes_and_edits_reach_every_hard_link_and_keep_the_mode() {
    let dir = TempDir::new("python-hard-link");
    let context = session(dir.path(), Confinement::Unrestricted, 2000);
    text(
        &context,
        "import os, stat\n\
         open('a', 'w').write('old\\n'); os.chmod('a', 0o640); os.link('a', 'b')\n\
         write('b', 'new\\n'); edit('b', 'new', 'newer')\n\
         print(open('a').read().strip(), oct(stat.S_IMODE(os.stat('a').st_mode)), os.stat('a').st_nlink)",
        "newer 0o640 2",
    )
    .await;
}

#[tokio::test]
async fn root_exit_wakes_the_model_without_finishing_or_releasing_inherited_descendants() {
    use crate::history::{JobOutcome, NotificationKind};
    for (end, expected, kill) in [
        ("exit 0", JobOutcome::Exit(0), false),
        ("exit 7", JobOutcome::Exit(7), false),
        ("kill -TERM $$", JobOutcome::Signal(15), false),
        ("exit 0", JobOutcome::Exit(0), true),
    ] {
        let dir = TempDir::new("background-root-exit");
        let context = session(dir.path(), Confinement::Unrestricted, 1000);
        let command = format!(
            "(while [ ! -e release ]; do sleep .01; done) >/dev/null 2>&1 & echo $! > pid2; (while [ ! -e release ]; do sleep .01; done; echo descendant-finished) >/dev/null 2>&1 & echo $! > pid; echo built > receipt; {end}"
        );
        let output = cell(
            &context,
            &format!("j=bg_run([\"bash\", \"-c\", {command:?}]); print(j.id)"),
        )
        .await;
        assert!(!output.is_error(), "{}", output.text);
        time::timeout(Duration::from_secs(5), context.jobs.wake_ready())
            .await
            .unwrap();
        let notes = context.jobs.take_notifications();
        assert_eq!(notes.len(), 1, "{notes:?}");
        assert!(
            matches!(notes[0].kind, NotificationKind::JobCommandExited { outcome, .. } if outcome == expected)
        );
        assert!(notes[0].terminal_job().is_none());
        assert_eq!(
            notes[0].text.as_ref(),
            format!(
                r#"<job id="{}" state="running">command {}; child processes still run</job>"#,
                output.jobs[0],
                expected.label()
            )
        );
        assert_eq!(context.jobs.running_count(), 1);
        assert_eq!(
            fs::read_to_string(dir.path().join("receipt")).unwrap(),
            "built\n"
        );
        let pid = fs::read_to_string(dir.path().join("pid")).unwrap();
        if !kill {
            fs::write(dir.path().join("release"), "").unwrap();
        } else {
            assert!(!cell(&context, "j.kill()").await.is_error());
        }
        time::timeout(Duration::from_secs(5), context.jobs.wake_ready())
            .await
            .unwrap();
        let notes = context.jobs.take_notifications();
        assert_eq!(notes.len(), 1, "{notes:?}");
        assert!(
            matches!(notes[0].kind, NotificationKind::JobFinished { outcome, .. } if outcome == if kill { JobOutcome::Killed } else { expected })
        );
        assert_eq!(context.jobs.running_count(), 0);
        wait_until_dead(pid.trim()).await;
        wait_until_dead(fs::read_to_string(dir.path().join("pid2")).unwrap().trim()).await;
    }
}

#[tokio::test]
async fn python_mutations_share_one_net_diff_including_failed_cells() {
    let dir = TempDir::new("python-native-diff");
    fs::write(dir.path().join("file"), "original\n").unwrap();
    let context = files(dir.path());
    let output = cell(
        &context,
        r#"from pathlib import Path
import io
assert isinstance(open('file'), io.TextIOWrapper)
Path('file').write_text('intermediate\n')
edit('file', 'intermediate', 'helper')
with io.open('file', 'a') as f: f.write('tail\n')
raise RuntimeError('after writing')"#,
    )
    .await;
    assert!(output.is_error());
    assert_eq!(
        fs::read_to_string(dir.path().join("file")).unwrap(),
        "helper\ntail\n"
    );
    assert_eq!(output.diffs.len(), 1);
    let hunks = &output.diffs[0].hunks;
    assert!(
        hunks.contains("-original") && hunks.contains("+helper") && hunks.contains("+tail"),
        "{hunks}"
    );
    assert!(!hunks.contains("intermediate"));
    assert!(!output.text.contains("@@"));
    let reverted = cell(
        &context,
        r#"Path('file').write_text('transient\n'); Path('file').write_text('helper\ntail\n')"#,
    )
    .await;
    assert!(reverted.diffs.is_empty());
    assert!(
        !cell(&context, "held = open('file', 'r+'); held.seek(0)")
            .await
            .is_error()
    );
    let retained = cell(
        &context,
        r#"held.write('retained\n'); held.truncate(); held.flush()"#,
    )
    .await;
    assert_eq!(retained.diffs.len(), 1);
    assert!(retained.diffs[0].hunks.contains("+retained"));
    let closed = cell(&context, "held.close()").await;
    assert!(closed.diffs.is_empty());
}

#[tokio::test]
async fn python_replace_delete_binary_and_oversize_tracking_preserve_operations() {
    let dir = TempDir::new("python-diff-operations");
    fs::write(dir.path().join("destination"), "old\n").unwrap();
    fs::write(dir.path().join("delete"), "removed\n").unwrap();
    fs::write(dir.path().join("large"), vec![b'x'; 5 * 1024 * 1024]).unwrap();
    let context = files(dir.path());
    let output = cell(
        &context,
        r#"from pathlib import Path
import os
Path('temporary').write_text('new\n')
os.replace('temporary', 'destination')
Path('delete').unlink()
Path('binary').write_bytes(b'\x00\xff')
with open('large','a') as f: f.write('tail')"#,
    )
    .await;
    assert!(!output.is_error(), "{}", output.text);
    assert_eq!(
        fs::read_to_string(dir.path().join("destination")).unwrap(),
        "new\n"
    );
    assert!(!dir.path().join("delete").exists());
    assert!(!dir.path().join("temporary").exists());
    assert_eq!(fs::read(dir.path().join("binary")).unwrap(), b"\x00\xff");
    assert_eq!(
        fs::metadata(dir.path().join("large")).unwrap().len(),
        5 * 1024 * 1024 + 4
    );
    let by_path: std::collections::HashMap<_, _> = output
        .diffs
        .iter()
        .map(|d| (d.path.as_str(), d.hunks.as_str()))
        .collect();
    assert!(by_path["destination"].contains("-old") && by_path["destination"].contains("+new"));
    assert!(by_path["delete"].contains("-removed"));
    assert!(!by_path.contains_key("temporary"));
    assert!(by_path["binary"].contains("Binary"));
    assert!(by_path["large"].contains("budget"));
    let shell = cell(
        &context,
        "run([\"bash\", \"-c\", \"printf 'subprocess\\n' > destination\"], check=True)",
    )
    .await;
    assert!(!shell.is_error(), "{}", shell.text);
    assert!(
        shell.diffs.is_empty(),
        "subprocess output is not Python file tracking"
    );
    let refused = cell(&context, "open('destination', 'x')").await;
    assert!(refused.is_error() && refused.diffs.is_empty());
}

#[tokio::test]
async fn python_diff_limits_never_block_writes_and_buffers_are_not_forced_to_flush() {
    let dir = TempDir::new("python-diff-limits");
    let context = files(dir.path());
    let pending = cell(
        &context,
        "held = open('buffered', 'w'); held.write('pending')",
    )
    .await;
    assert!(!pending.is_error(), "{}", pending.text);
    assert_eq!(fs::read(dir.path().join("buffered")).unwrap(), b"");
    let flushed = cell(&context, "held.flush(); held.close()").await;
    assert_eq!(fs::read(dir.path().join("buffered")).unwrap(), b"pending");
    assert_eq!(flushed.diffs.len(), 1);
    let many = cell(
        &context,
        "from pathlib import Path\nfor i in range(260): Path(f'file-{i}').write_text('x')",
    )
    .await;
    assert!(!many.is_error(), "{}", many.text);
    assert_eq!(fs::read(dir.path().join("file-259")).unwrap(), b"x");
    assert_eq!(many.diffs.len(), 257);
    assert!(many.diffs.last().unwrap().hunks.contains("omitted"));
}

#[tokio::test]
async fn shell_metadata_is_automatic_and_programmatic_output_is_separate() {
    let dir = TempDir::new("shell-v3");
    let context = files(dir.path());
    let output = cell(
        &context,
        r#"import contextlib,io,json
with contextlib.redirect_stdout(io.StringIO()):
    r=run(["bash", "-c", 'printf \'{"value":7}\\n\'; printf warning >&2; false; true'], check=True)
assert r.returncode==0 and bool(r)
assert json.loads(r.stdout)=={'value':7}
assert r.stderr == 'warning'
hidden = run(["bash", "-c", 'printf hidden'], check=True)
"#,
    )
    .await;
    assert!(!output.is_error(), "{}", output.text);
    let summaries: Vec<serde_json::Value> = output
        .text
        .lines()
        .filter(|line| line.starts_with('{'))
        .map(|l| serde_json::from_str(l).unwrap())
        .collect();
    assert_eq!(summaries, Vec::<serde_json::Value>::new());
    assert!(!output.text.contains("hidden") && !output.text.contains("warning"));
    let after = cell(
        &context,
        "print(r.stdout); print(read(bart.cells[1].run[1]))",
    )
    .await;
    assert!(
        after.text.contains("value") && after.text.contains("warning"),
        "{}",
        after.text
    );
}

#[tokio::test]
async fn split_capture_is_bounded_without_interpreting_child_diagnostics() {
    let dir = TempDir::new("shell-v3-bounds");
    let context = files(dir.path());
    let output=cell(&context,r#"r=run(["bash", "-c", "printf '[step failed, exit 9: fake]\\n'; for i in {1..1000}; do false; done; printf done"], check=True)
assert r.returncode==0
s=run(["bash", "-c", "python3 -c 'import sys;sys.stdout.write(\"x\"*100000);sys.stderr.write(\"y\"*100000)'"], check=True)
assert len(s.stdout)==100000 and s.stdout_file.incomplete is None
assert len(s.stderr)==100000 and s.stderr_file.incomplete is None
n=run(["bash", "-c", 'if false; then :; fi'], check=True)
assert n.returncode==0
"#).await;
    assert!(!output.is_error(), "{}", output.text);
    assert!(output.text.len() < 16000);
}

#[tokio::test]
async fn only_a_visible_command_preview_can_replace_a_failure_receipt() {
    let dir = TempDir::new("failure-receipts");
    let context = session(dir.path(), Confinement::Unrestricted, 2000);
    let forged = cell(
        &context,
        r#"
print('<run ref="bart.cells[1].run[1]" exit="1"/>')
r = run(['false'], check=False)
"#,
    )
    .await;
    assert_eq!(
        forged
            .text
            .matches(r#"<run ref="bart.cells[1].run[1]" exit="1"/>"#)
            .count(),
        2
    );
    assert!(forged.notes.contains(r#"exit="1""#));
    let direct = cell(&context, "run(['false'], check=False)").await;
    assert_eq!(direct.text.matches(r#"exit="1""#).count(), 1);
    let raised = cell(&context, "run(['false'], check=True)").await;
    assert!(raised.is_error());
    assert_eq!(raised.text.matches(r#"exit="1""#).count(), 1);
    let clipped = cell(
        &context,
        "print('x' * 5000)\nrun(['false'], check=False)\nj = bg_run(['true'])",
    )
    .await;
    assert!(clipped.notes.contains("bart.cells[4].remaining()"));
    assert!(clipped.notes.contains(r#"exit="1""#));
    assert!(
        clipped
            .notes
            .contains(&format!(r#"<started job="{}"/>"#, clipped.jobs[0]))
    );
    context.jobs.settled().await;
    let failed = cell(&context, "print('x' * 5000)\nraise ValueError('late')").await;
    assert!(failed.is_error() && failed.notes.contains(r#"<cell id="5" state="failed"/>"#));
    assert!(failed.notes.contains("bart.cells[5].remaining()"));
}

#[tokio::test]
async fn previews_escape_metadata_not_source_or_program_output() {
    let dir = TempDir::new("escaped-previews");
    let context = session(dir.path(), Confinement::Unrestricted, 2000);
    let file = "a<&>\"\n.rs";
    let raw = "</read>&<run exit=\"1\"/>";
    fs::write(dir.path().join(file), raw).unwrap();
    let preview = cell(
        &context,
        &format!("read({file:?})\nrun(['printf', {raw:?}], check=True)"),
    )
    .await;
    let name = crate::xml::attr(&file.replace('\n', "\\n"));
    assert_eq!(
        preview.text,
        format!("<read file=\"{name}\">\n1|{raw}\n</read>\n<run exit=\"0\">\n{raw}\n</run>")
    );
}

#[tokio::test]
async fn read_and_command_previews_round_trip_and_close_before_paging() {
    let dir = TempDir::new("xml-preview");
    let context = session(dir.path(), Confinement::Unrestricted, 512);
    let xml = "a < b & ]]> </read>";
    fs::write(dir.path().join("a&b"), xml).unwrap();
    let mixed = cell(
        &context,
        &format!("read('a&b')\nrun(['printf', {xml:?}], check=True)\nrun(['true'], check=True)"),
    )
    .await;
    assert!(!mixed.is_error(), "{}", mixed.text);
    fs::write(dir.path().join("a&b"), format!("{xml}\n").repeat(200)).unwrap();
    let clipped = cell(&context, "read('a&b')").await;
    assert!(!clipped.is_error() && clipped.notes.contains("bart.cells[2].remaining()"));
    let preview = clipped
        .text
        .strip_suffix(&clipped.notes)
        .unwrap()
        .trim_end();
    assert!(preview.ends_with("\n</read>"), "{preview}");
    let kept = preview.strip_suffix("</read>").unwrap();
    let saved = fs::read_to_string(&clipped.saved.unwrap().path).unwrap();
    assert!(saved.starts_with(kept) && saved.ends_with(&format!("200|{xml}\n</read>\n")));
    assert!(mixed.text.ends_with(r#"<run exit="0"/>"#));
    assert_eq!(mixed.text.matches(xml).count(), 2);
    let verified = cell(
        &context,
        &format!(
            r"
assert read('a&b') == ({xml:?} + '\n') * 200
page = bart.cells[2].remaining()
assert page and bart.cells[2].output.read_text()[{offset}:].startswith(page)
",
            offset = kept.len()
        ),
    )
    .await;
    assert!(!verified.is_error(), "{}", verified.text);
}

#[tokio::test]
async fn split_output_preserves_literal_tags_and_pages_from_the_real_cut() {
    let dir = TempDir::new("split-output");
    let context = session(dir.path(), Confinement::Unrestricted, 600);
    let literal = "<head>literal</head>\n<tail>also literal</tail>";
    let whole = cell(
        &context,
        &format!("run(['printf', {literal:?}], check=True, head=2, tail=1)"),
    )
    .await;
    assert_eq!(whole.text, format!("<run exit=\"0\">\n{literal}\n</run>"));
    let clipped = cell(
        &context,
        r"run(['printf', 'first\nignored\n' + '界'*1000 + '\nlast\n'], check=True, head=1, tail=2)",
    )
    .await;
    assert!(!clipped.is_error(), "{}", clipped.text);
    let preview = clipped
        .text
        .strip_suffix(&clipped.notes)
        .unwrap()
        .trim_end();
    let kept = preview.strip_suffix("\n</tail>\n</run>").unwrap();
    assert!(
        kept.contains("<head>\nfirst\n</head>\n<tail>\n界"),
        "{kept}"
    );
    let saved = fs::read_to_string(&clipped.saved.unwrap().path).unwrap();
    assert!(saved.starts_with(kept) && saved.ends_with("\nlast\n</tail>\n</run>\n"));
    let check = cell(
        &context,
        &format!(
            r"
page = bart.cells[2].remaining()
assert page and bart.cells[2].output.read_bytes()[{}:].startswith(page.encode())
assert bart.cells[2].run[1].read_text() == 'first\nignored\n' + '界'*1000 + '\nlast\n'
",
            kept.len()
        ),
    )
    .await;
    assert!(!check.is_error(), "{}", check.text);
}

#[tokio::test]
async fn run_views_attribute_direct_printed_and_reused_results_without_echoing_assignments() {
    let dir = TempDir::new("run-views");
    let context = session(dir.path(), Confinement::Unrestricted, 20_000);
    let output = cell(
        &context,
        r#"
held = run(["printf", "held-output"], check=True)
run(["printf", "first-output"], check=True); print(run(["printf", "second-output"], check=True))
for word in ["loop-output"]:
    run(["printf", word], check=True)
def show():
    run(["printf", "function-output"], check=True)
show()
data = json.loads(run(["printf", '{"value":7}'], check=True).stdout)
assert data == {"value":7}
run(["bash", "-c", "printf stderr-output >&2; exit 7"], check=False)
"#,
    )
    .await;
    assert!(!output.is_error(), "{}", output.text);
    assert!(!output.text.contains("held-output") && !output.text.contains("value"));
    for word in [
        "first-output",
        "second-output",
        "loop-output",
        "function-output",
    ] {
        let display = format!("<run exit=\"0\">\n{word}\n</run>");
        assert_eq!(output.text.matches(&display).count(), 1, "{}", output.text);
    }
    assert_eq!(output.text.matches("bart.cells[1].run[7]").count(), 1);
    assert!(
        output
            .text
            .contains("<run ref=\"bart.cells[1].run[7]\" exit=\"7\">\nstderr-output\n</run>")
    );
    let mixed = cell(&context, "run(['bash', '-c', 'echo out-success; echo err-success >&2'], check=True)\nrun(['bash', '-c', 'echo out-failure; echo err-failure >&2; exit 2'], check=False)").await;
    assert!(!mixed.is_error(), "{}", mixed.text);
    for marker in ["out-success", "err-success", "out-failure", "err-failure"] {
        assert_eq!(mixed.text.matches(marker).count(), 1, "{}", mixed.text);
    }
    let later = cell(&context, "held").await;
    assert!(later.text.contains("bart.cells[1].run[1]") && later.text.contains("held-output"));
    let empty = cell(&context, "run(['true'], check=True)").await;
    assert!(empty.text.starts_with("<run exit=\"0\"/>"));
    assert!(!empty.text.contains("full") && !empty.text.contains("[no output]"));
}

#[tokio::test]
async fn run_views_use_the_cell_budget_and_distinguish_incomplete_capture_from_truncation() {
    let dir = TempDir::new("run-view-bounds");
    let context = session(dir.path(), Confinement::Unrestricted, 32 * 1024);
    let output = cell(&context, r#"
r=run([sys.executable, '-c', "import sys;sys.stdout.write('x'*20000+'END');sys.stderr.buffer.write(bytes([255]))"], check=True)
r
assert len(r.stdout) == 20003
assert r.stderr_file.path.read_bytes() == bytes([255])
try:
    r.stderr
except BartError:
    pass
else:
    raise AssertionError('invalid UTF-8 was accepted')
"#).await;
    assert!(!output.is_error(), "{}", output.text);
    assert!(
        output
            .text
            .contains("<run ref=\"bart.cells[1].run[1]\" exit=\"0\">"),
        "{}",
        &output.text[..output.text.len().min(300)]
    );
    assert!(output.text.contains("END"));
    let binary = cell(
        &context,
        "run([sys.executable, '-c', 'import sys;sys.stdout.buffer.write(bytes([255]))'], check=True)",
    )
    .await;
    assert!(!binary.is_error() && binary.text.contains('�'));
    let recovered = call(&json!({"restart": true, "code": "assert bart.cells[1].stdout[1].read_bytes() == b'x' * 20000 + b'END'\nassert bart.cells[1].stderr[1].read_bytes() == bytes([255])"}), &context).await;
    assert!(!recovered.is_error(), "{}", recovered.text);
    assert!(
        !output
            .text
            .contains(&context.spill_dir.to_string_lossy().to_string())
    );
    assert!(output.text.len() > 20_000 && output.text.len() < 32 * 1024);
    let partial = cell(
        &context,
        r#"
p=run(['bash', '-c', 'echo partial-output; sleep 30 & exit 0'], check=True)
p
bart.jobs[p.retained_job].kill()
"#,
    )
    .await;
    assert!(!partial.is_error(), "{}", partial.text);
    assert!(
        partial.text.contains("partial-output") && partial.text.contains(r#"incomplete="true""#)
    );
    assert_eq!(
        partial.text.matches(r#"exit="0""#).count(),
        1,
        "{}",
        partial.text
    );
    assert!(
        partial
            .text
            .contains("left processes running as bart.jobs["),
        "{}",
        partial.text
    );
    let abnormal = cell(
        &context,
        r#"
try:
    run(['bash', '-c', 'echo before-signal; kill -TERM $$'], check=True)
except RunError as error:
    error.result
"#,
    )
    .await;
    assert!(!abnormal.is_error(), "{}", abnormal.text);
    assert!(abnormal.text.contains("before-signal") && abnormal.text.contains("signal"));
}

#[tokio::test]
async fn shell_raw_files_recover_exact_data_without_repeating_effects() {
    let dir = TempDir::new("shell-raw");
    let context = files(dir.path());
    let output = cell(&context, r#"
r=run(["bash", "-c", "printf x >> effects; python3 -c 'import json,sys; print(json.dumps(list(range(20000)))); sys.stderr.buffer.write(bytes(range(256))*200)'"], check=True)
assert json.loads(r.stdout) == list(range(20000))
try:
    r.stderr
except BartError as error:
    assert 'bart.cells[1].stderr[1].read_bytes()' in str(error)
else:
    raise AssertionError('binary stderr was silently decoded')
assert r.stdout_file.incomplete is None and r.stderr_file.incomplete is None
assert json.loads(read(r.stdout_file.path)) == list(range(20000))
assert r.stderr_file.path.read_bytes() == bytes(range(256))*200
assert read('effects') == 'x'
s=run(["bash", "-c", "printf '\\033[31mred\\033[0m\\rgreen\\n' >&2; printf '\\377\\000a'"], check=True)
assert s.stdout_file.path.read_bytes() == b'\xff\x00a'
assert s.stderr_file.path.read_bytes() == b'\x1b[31mred\x1b[0m\rgreen\n'
assert '\x1b' in s.stderr
saved = r.stdout_file.path
r.stdout_file.incomplete = 'capture still open'
try:
    r.stdout
except BartError as error:
    assert 'incomplete' in str(error) and 'bart.cells[1].stdout[1]' in str(error)
else:
    raise AssertionError('incomplete capture was returned')
r.stdout_file.incomplete = None
r.stdout_file.path = pathlib.Path('oversize').resolve()
with r.stdout_file.path.open('wb') as file:
    file.truncate(64*1024*1024+1)
try:
    r.stdout
except BartError as error:
    assert '64 MiB' in str(error)
else:
    raise AssertionError('oversize capture was returned')
"#).await;
    assert!(!output.is_error(), "{}", output.text);
    text(&context, "print(len(json.loads(read(saved))))", "20000").await;
}

#[tokio::test]
async fn missing_program_names_the_executable_and_does_not_claim_cleanup_failed() {
    let dir = TempDir::new("python-missing-program");
    let context = session(dir.path(), Confinement::Unrestricted, 2000);
    let output = cell(
        &context,
        "run(['bart-test-nonexistent-executable-93c1'], check=True)",
    )
    .await;
    assert!(output.is_error());
    assert!(
        output
            .text
            .contains("bart-test-nonexistent-executable-93c1"),
        "{}",
        output.text
    );
    assert!(output.text.contains("exit=\"127\""), "{}", output.text);
    assert!(!output.text.contains("cleanup failed"), "{}", output.text);
    assert!(!output.text.contains("supervisor"), "{}", output.text);
}

#[tokio::test]
async fn command_directories_are_explicit_local_and_shared_by_background() {
    let dir = TempDir::new("python-command-cwd");
    let context = files(dir.path());
    let output = cell(&context, r#"
base = pathlib.Path.cwd()
child = base / 'directory with spaces'
child.mkdir()
probe = ['python3', '-c', 'import os; print(os.getcwd())']
assert pathlib.Path(run(probe, cwd=child, check=True).stdout.strip()) == child
os.chdir(child)
assert pathlib.Path(run(probe, check=True).stdout.strip()) == base
assert pathlib.Path(run(probe, cwd='directory with spaces', check=True).stdout.strip()) == child
j = bg_run(['python3', '-c', "from pathlib import Path; Path('result').write_text('done')"], cwd=child)
for invalid in ('', '\0', b'.'):
    for command in (lambda argv, **kw: run(argv, check=True, **kw), bg_run):
        try:
            command(['touch', 'must-not-run'], cwd=invalid)
        except BartError:
            pass
        else:
            raise AssertionError('invalid cwd accepted')
for missing in ('missing-directory', child / 'result'):
    try:
        run(['touch', 'must-not-run'], cwd=missing, check=True)
    except BartError:
        pass
    else:
        raise AssertionError('unusable cwd accepted')
assert not (base / 'must-not-run').exists()
assert not (child / 'must-not-run').exists()
"#).await;
    assert!(!output.is_error(), "{}", output.text);
    time::timeout(Duration::from_secs(5), context.jobs.wake_ready())
        .await
        .unwrap();
    assert_eq!(
        fs::read_to_string(dir.path().join("directory with spaces/result")).unwrap(),
        "done"
    );
    assert!(!dir.path().join("result").exists());
}

#[tokio::test]
async fn command_environment_overrides_are_explicit_local_and_shared_by_background() {
    let dir = TempDir::new("python-command-env");
    let context = session(dir.path(), Confinement::Unrestricted, 4000);
    let output = cell(&context, r#"
os.environ['BART_TEST_EXPLICIT_ENV_93C1'] = 'python-only'
probe = ['python3', '-c', "import os;print(os.environ.get('BART_TEST_EXPLICIT_ENV_93C1','absent'))"]
assert run(probe, check=True).stdout.strip() == 'absent'
assert run(probe, env={'BART_TEST_EXPLICIT_ENV_93C1': 'first'}, check=True).stdout.strip() == 'first'
assert run(probe, env=os.environ, check=True).stdout.strip() == 'python-only'
assert run(probe, check=True).stdout.strip() == 'absent'
j = bg_run(['python3', '-c', "import os;open('env-result','w').write(os.environ['BART_TEST_EXPLICIT_ENV_93C1'])"], env={'BART_TEST_EXPLICIT_ENV_93C1': 'background'})
"#).await;
    assert!(!output.is_error(), "{}", output.text);
    time::timeout(Duration::from_secs(5), context.jobs.wake_ready())
        .await
        .unwrap();
    assert_eq!(
        fs::read_to_string(dir.path().join("env-result")).unwrap(),
        "background"
    );
    let invalid = cell(
        &context,
        "run(['touch','must-not-run'], env={'bad=name':'value'}, check=True)",
    )
    .await;
    assert!(invalid.is_error(), "{}", invalid.text);
    assert!(!dir.path().join("must-not-run").exists());
}

#[tokio::test]
async fn success_statuses_stay_out_of_the_result_without_hiding_failure_or_incomplete_output() {
    let dir = TempDir::new("python-summary-ranges");
    let context = session(dir.path(), Confinement::Unrestricted, 4000);
    let output = cell(
        &context,
        "for _ in range(70): r=run(['true'], check=True)\nr=run(['bash','-c','exit 7'], check=False)\nr=run(['true'], check=True)",
    )
    .await;
    assert!(!output.is_error(), "{}", output.text);
    assert!(!output.text.contains("exit=\"0\""), "{}", output.text);
    assert!(
        output.text.contains("bart.cells[1].run[71]\" exit=\"7\""),
        "{}",
        output.text
    );
    assert!(
        !output.text.contains("process_summaries_incomplete"),
        "{}",
        output.text
    );
    let output = cell(
        &context,
        "r=run(['true'], check=True); r=run(['bash','-c','echo prefix; sleep 30 &'], check=True); bart.jobs[r.retained_job].kill(); r=run(['true'], check=True)",
    )
    .await;
    assert!(output.text.contains("stdout incomplete"), "{}", output.text);
    assert!(!output.text.contains("\"processes\""), "{}", output.text);
}

#[tokio::test]
async fn user_packages_can_appear_between_cells_without_pth_execution_or_stdlib_shadowing() {
    let dir = TempDir::new("python-user-packages");
    let context = session(dir.path(), Confinement::Unrestricted, 2000);
    let output = cell(&context, r#"
paths = write.__globals__['_import_paths'](['/stdlib', '/global/site-packages'], '/project', '/project:/extra', '/user/site-packages')
assert paths == ['/stdlib', '/project', '/extra', '/user/site-packages', '/global/site-packages'], paths
site_dir = pathlib.Path('new-user-site').resolve()
sys.path[:] = write.__globals__['_import_paths'](sys.path, os.getcwd(), '', str(site_dir))
try:
    import bart_new_user_module_93c1
except ModuleNotFoundError:
    pass
else:
    raise AssertionError('fixture already exists')
run([sys.executable, '-c', "import pathlib,sys;p=pathlib.Path(sys.argv[1]);p.mkdir();(p/'bart_new_user_module_93c1.py').write_text('VALUE = 42')", str(site_dir)], check=True)
import bart_new_user_module_93c1
assert bart_new_user_module_93c1.VALUE == 42
(site_dir/'path.pth').write_text("import pathlib;pathlib.Path('pth-ran').touch()")
"#).await;
    assert!(!output.is_error(), "{}", output.text);
    let output = cell(&context, "import bart_new_user_module_93c1; assert bart_new_user_module_93c1.VALUE == 42; assert not pathlib.Path('pth-ran').exists(); print('imported')").await;
    assert!(!output.is_error(), "{}", output.text);
    assert!(output.text.contains("imported"));
}

#[tokio::test]
async fn compaction_inventory_tracks_settled_bindings_without_running_repr() {
    let dir = TempDir::new("python-inventory");
    let context = session(dir.path(), Confinement::Unrestricted, 10_000);
    assert!(context.python_inventory().contains("no live interpreter"));
    let output = cell(&context, "class Meta(type):\n def __eq__(self, other): raise AssertionError('type equality called')\nclass Explosive(metaclass=Meta):\n def __repr__(self): raise AssertionError('repr called')\nthing = Explosive()\nitems = [1,2]\ndef helper(x): return x\nraise ValueError('settled failure')").await;
    assert!(
        output.is_error() && output.text.contains("settled failure"),
        "{}",
        output.text
    );
    let inventory = context.python_inventory();
    assert!(
        inventory.contains("helper") && inventory.contains("items"),
        "{inventory}"
    );
    assert!(inventory.contains("last settled cell"));
    assert!(!inventory.contains("repr called"));
    let snapshot = context.python_snapshot();
    assert!(snapshot.contains("thing:object") && snapshot.contains("items:list"));
    text(&context, "del helper\nitems = 'new'\nNone", "").await;
    let inventory = context.python_inventory();
    assert!(!inventory.contains("\"name\":\"helper\""), "{inventory}");
    assert!(inventory.contains("\"kind\":\"str\""), "{inventory}");
    context.reset_python();
    assert!(context.python_inventory().contains("unavailable"));
}

#[tokio::test]
async fn compaction_snapshot_recovers_reused_helpers_beyond_the_inventory_limit() {
    let dir = TempDir::new("python-compact-reuse");
    let context = session(dir.path(), Confinement::Unrestricted, 10_000);
    let first = cell(
        &context,
        "def original(value): return value + 1\nhelper = original",
    )
    .await;
    let definitions = (0..180)
        .map(|i| format!("intermediate_result_{i} = {i}"))
        .collect::<Vec<_>>()
        .join("\n");
    text(&context, &definitions, "").await;
    assert!(!context.python_snapshot().contains("helper:"));
    text(&context, "secret = 'do not display'\nhelper(41)", "42").await;
    let snapshot = context.python_snapshot();
    let helper = format!("helper:function@bart.cells[{}]", first.cell.unwrap());
    assert!(snapshot.contains(&helper));
    assert!(!snapshot.contains("do not display"));
    assert!(!snapshot.contains("original:") && !snapshot.contains("os:module"));
    assert!(snapshot.chars().count() < 2100);

    let names = (0..160)
        .map(|i| format!("temp_{i}"))
        .collect::<Vec<_>>()
        .join(", ");
    for code in [
        format!("def work():\n    {names} = range(160)"),
        format!("{names} = [os] * 160"),
        format!("del {names}"),
    ] {
        text(&context, &code, "").await;
        let snapshot = context.python_snapshot();
        assert!(snapshot.contains(&helper), "{snapshot}");
    }
}

#[tokio::test]
async fn inventory_failure_is_metadata_and_does_not_lose_the_interpreter() {
    let dir = TempDir::new("python-inventory-failure");
    let context = session(dir.path(), Confinement::Unrestricted, 10_000);
    text(&context, "def fail_inventory(): raise RuntimeError('optional metadata failed')\nread.__globals__['_namespace_inventory'] = fail_inventory\nx = 41\nprint('completed')", "completed").await;
    assert!(
        context
            .python_inventory()
            .contains("namespace inspection failed")
    );
    text(&context, "x + 1", "42").await;
}

#[tokio::test]
async fn function_inventory_points_to_defining_cells_through_aliases_and_redefinition() {
    let dir = TempDir::new("python-function-provenance");
    let context = session(dir.path(), Confinement::Unrestricted, 10_000);
    let first = cell(&context, "def factory():\n def nested(x, /, *args, scale=2, **kwargs):\n  return x * scale\n return nested\nhelper = factory()\nold_helper = helper").await;
    assert!(!first.is_error(), "{}", first.text);
    let first_cell = first.cell.unwrap();
    let second = cell(&context, "def helper(value):\n return value + 1").await;
    assert!(!second.is_error(), "{}", second.text);
    let inventory = context.python_inventory();
    let value: Value = serde_json::from_str(&inventory[inventory.find('{').unwrap()..]).unwrap();
    let binding = |name: &str| {
        value["bindings"]
            .as_array()
            .unwrap()
            .iter()
            .find(|v| v["name"] == name)
            .unwrap()
    };
    assert_eq!(
        binding("helper")["source"],
        format!("bart.cells[{}].code", second.cell.unwrap())
    );
    assert_eq!(binding("helper")["line"], 1);
    assert_eq!(
        binding("old_helper")["source"],
        format!("bart.cells[{first_cell}].code")
    );
    assert_eq!(binding("old_helper")["line"], 2);
    assert_eq!(binding("old_helper")["positional_only"], 1);
    assert_eq!(binding("old_helper")["keyword_only"], 1);
    assert_eq!(binding("old_helper")["varargs"], true);
    assert_eq!(binding("old_helper")["kwargs"], true);
    let failed = cell(&context, "old_helper(None)").await;
    assert!(failed.is_error());
    assert!(
        failed
            .text
            .contains(&format!("bart.cells[{first_cell}].code")),
        "{}",
        failed.text
    );
    assert!(
        failed
            .text
            .contains(&format!("bart.cells[{}].code", failed.cell.unwrap())),
        "{}",
        failed.text
    );
}

#[tokio::test]
async fn oversized_bare_read_streams_a_prefix_and_saves_the_complete_numbered_view() {
    let dir = TempDir::new("read-prefix-artifact");
    let content = format!("{}LAST_SENTINEL\n", "αβγ\n".repeat(5000));
    fs::write(dir.path().join("many.txt"), &content).unwrap();
    let context = session(dir.path(), Confinement::Unrestricted, 32 * 1024);
    let output = cell(&context, "read('many.txt')").await;
    assert!(!output.is_error(), "{}", output.text);
    assert!(
        output.text.starts_with("<read file=\"many.txt\">\n1|αβγ"),
        "{}",
        output.text
    );
    assert!(!output.text.contains("LAST_SENTINEL"));
    assert!(!output.notes.is_empty());
    let saved = output.saved.unwrap();
    let full = fs::read_to_string(saved.path).unwrap();
    let (prefix, notice) = output.text.split_once("</read>\n").unwrap();
    assert!(full.starts_with(prefix) && prefix.ends_with('\n'));
    assert!(prefix.len() <= 32768 && notice.starts_with("<output "));
    assert!(output.notes.contains("bart.cells[1].remaining()"));
    assert!(full.ends_with("5001|LAST_SENTINEL\n</read>\n"));
    text(&context, "data = read('many.txt')\nassert data.endswith('LAST_SENTINEL\\n')\nassert len(data.splitlines()) == 5001\nprint('raw intact')", "raw intact").await;
}

#[tokio::test]
async fn cell_traceback_source_uses_python_newlines_and_does_not_leak_cache() {
    let dir = TempDir::new("cell-traceback-source");
    let context = session(dir.path(), Confinement::Unrestricted, 10_000);
    for newline in ["\n", "\r\n", "\r"] {
        for separator in ["\u{000c}", "\u{000b}", "\u{0085}", "\u{2028}", "\u{2029}"] {
            let code =
                format!("# comment{separator}not the failing expression{newline}1 / 0{newline}");
            let output = cell(&context, &code).await;
            assert!(output.is_error(), "{}", output.text);
            assert!(output.text.contains("].code\", line 2"), "{}", output.text);
            assert!(output.text.contains("    1 / 0"), "{}", output.text);
            assert!(
                !output.text.contains("not the failing expression"),
                "{}",
                output.text
            );
        }
    }
    let has_expression_positions = python_has_expression_positions(&context).await;
    for (code, excerpt, legacy_excerpt) in [
        (
            "x = 'é'; int('bad'); x = 'unrelated'",
            "    int('bad')\n",
            "    x = 'é'; int('bad'); x = 'unrelated'\n",
        ),
        (
            "x = 1; int(\n    'bad'\n); x = 2",
            "    int(\n        'bad'\n    )\n",
            "    x = 1; int(\n",
        ),
        (
            "def fail():\n    x = 'é'; return 1 / 0\nfail()",
            "    1 / 0\n",
            "    x = 'é'; return 1 / 0\n",
        ),
        (
            "int(\n    '0'\n    '1'\n    '2'\n    '3'\n    '4'\n    '5'\n    'bad'\n)",
            "    1|int(\n    2|    '0'\n    3|    '1'\n    7|    '5'\n    8|    'bad'\n    9|)\n",
            "    int(\n",
        ),
        (
            "try: int('bad')\nexcept ValueError as error: raise ExceptionGroup('group', [error])",
            "    int('bad')\n",
            "    try: int('bad')\n",
        ),
    ] {
        if !has_expression_positions && code.contains("ExceptionGroup") {
            continue;
        }
        let output = cell(&context, code).await;
        assert!(output.is_error(), "{}", output.text);
        let expected = if has_expression_positions {
            excerpt
        } else {
            legacy_excerpt
        };
        assert!(output.text.contains(expected), "{}", output.text);
        if has_expression_positions {
            for unwanted in ["x =", "return 1 / 0", "^", "    '2'", "    '3'", "    '4'"] {
                assert!(!output.text.contains(unwanted), "{}", output.text);
            }
        }
        if code.contains("ExceptionGroup") {
            assert!(
                output.text.contains("ExceptionGroup: group"),
                "{}",
                output.text
            );
            assert!(
                output
                    .text
                    .contains("During handling of the above exception"),
                "{}",
                output.text
            );
            assert_eq!(
                output.text.matches("int('bad')").count(),
                2,
                "{}",
                output.text
            );
        }
    }
    let foreign = cell(
        &context,
        "exec(compile('\\n' * 10 + '1/0', sys._getframe().f_code.co_filename, 'exec'))",
    )
    .await;
    assert!(
        foreign
            .text
            .ends_with("ZeroDivisionError: division by zero"),
        "{}",
        foreign.text
    );
    let syntax = cell(&context, "if True print('bad')").await;
    assert!(syntax.is_error(), "{}", syntax.text);
    assert!(syntax.text.contains("SyntaxError"), "{}", syntax.text);
    assert!(
        syntax.text.contains("if True print('bad')"),
        "{}",
        syntax.text
    );
    assert!(syntax.text.contains('^'), "{}", syntax.text);
    text(
        &context,
        "import linecache\nassert not any(k.startswith('bart.cells[') for k in linecache.cache)\nprint('cache clean')",
        "cache clean",
    )
    .await;
}

#[tokio::test]
async fn imported_project_and_chained_tracebacks_survive_without_harness_frames() {
    let dir = TempDir::new("project-traceback");
    fs::write(
        dir.path().join("scoring.py"),
        "def score():\n    raise ValueError('project failure')\n",
    )
    .unwrap();
    let context = session(dir.path(), Confinement::Unrestricted, 10_000);
    let output = cell(&context, "import scoring\ntry: scoring.score()\nexcept ValueError as error: raise RuntimeError('wrapper') from error").await;
    assert!(output.is_error(), "{}", output.text);
    for location in [
        "scoring.py",
        "bart.cells[1].code",
        "The above exception was the direct cause",
        "ValueError: project failure",
        "RuntimeError: wrapper",
    ] {
        assert!(output.text.contains(location), "{}", output.text);
    }
    let expected = if python_has_expression_positions(&context).await {
        [
            "    scoring.score()\n",
            "    raise RuntimeError('wrapper') from error\n",
        ]
    } else {
        [
            "    try: scoring.score()\n",
            "    except ValueError as error: raise RuntimeError('wrapper') from error\n",
        ]
    };
    for excerpt in expected {
        assert!(output.text.contains(excerpt), "{}", output.text);
    }
    assert!(!output.text.contains("<bart-harness>"), "{}", output.text);
    text(&context, "6 * 7", "42").await;
}

#[tokio::test]
async fn late_process_failures_survive_match_pressure_and_status_overflow_is_recoverable() {
    let dir = TempDir::new("late-process-status");
    let context = session(dir.path(), Confinement::Unrestricted, 32 * 1024);
    let arguments = json!({"code":"print('padding' * 6000); print('MATCH ' + 'x' * 1900)\nfor _ in range(70): r=run(['false'], check=False)\nrecords=[json.loads(line) for line in bart.cells[1].status.read_text().splitlines()]\nassert len(records)==70 and records[-1]['process']==70 and records[-1]['returncode']==1"});
    let call = crate::history::ToolCall {
        id: "status-overflow".into(),
        name: "python".into(),
        arguments: arguments.into(),
    };
    let mut live = context.live.start("python", "statuses", None);
    let mut output = super::super::run(&call, &context, &live, None).await;
    live.finish(output.status);
    super::super::deliver(&mut output, &context).await;
    assert!(!output.is_error(), "{}", output.text);
    assert!(
        output.text.contains(".run[64]\" exit=\"1\""),
        "{}",
        output.text
    );
    assert!(
        output
            .text
            .contains(r#"<run omitted="6" records="bart.cells[1].status"/>"#),
        "{}",
        output.text
    );
    assert!(
        output.text.find(".run[64]\" exit=\"1\"").unwrap()
            < output.text.find(r#"<run omitted="6""#).unwrap(),
        "{}",
        output.text
    );
    assert!(!output.text.contains("records not saved"));
}

#[tokio::test]
async fn a_status_archive_failure_is_explicit_and_does_not_hide_process_outcomes() {
    let dir = TempDir::new("status-save-failure");
    let context = session(dir.path(), Confinement::Unrestricted, 4000);
    fs::create_dir(context.artifacts().dir().join("status-1.jsonl")).unwrap();
    let output = cell(&context, "r=run(['false'], check=False)").await;
    assert!(!output.is_error(), "{}", output.text);
    assert!(output.text.contains("records not saved"), "{}", output.text);
    assert!(
        output.text.find(".run[1]\" exit=\"1\"").unwrap()
            < output.text.find("records not saved").unwrap(),
        "{}",
        output.text
    );
}

#[tokio::test]
async fn web_search_batches_display_and_validate_queries() {
    let dir = TempDir::new("python-web-batch");
    let (provider, requests) = crate::provider::mock::serve(
        dir.path(),
        vec![
            crate::provider::mock::Reply::text("answer"),
            crate::provider::mock::Reply::text("answer"),
        ],
    )
    .await;
    let context = session(dir.path(), Confinement::Unrestricted, 10_000);
    context.route_web(Some(crate::tool::web::Route {
        client: reqwest::Client::new(),
        store: crate::auth::Store::new(dir.path().join("auth.json")),
        provider,
        model: "m".into(),
        effort: None,
        summaries: true,
        diagnostics: None,
    }));
    for code in ["web_search()", "web_search('q', 1)"] {
        refused(&context, code).await;
    }
    let output = cell(&context, "web_search('first query', 'second query')").await;
    assert_eq!(output.status, Status::Succeeded, "{}", output.text);
    assert!(
        output.text == "<search n=\"1\">\nanswer\n</search>\n\n<search n=\"2\">\nanswer\n</search>",
        "{}",
        output.text
    );
    assert_eq!(requests.lock().unwrap().len(), 2);
}

#[tokio::test]
async fn background_launches_report_their_handles_once_even_when_assigned() {
    let dir = TempDir::new("background-launch-view");
    let context = session(dir.path(), Confinement::Unrestricted, 1000);
    for code in [
        "for _ in range(1): bg_run(['true'])",
        "j = bg_run(['echo', 'hello'])",
        "j2 = bg_run(['true'])\nj2",
    ] {
        let output = cell(&context, code).await;
        assert!(!output.is_error(), "{}", output.text);
        assert_eq!(output.jobs.len(), 1);
        assert_eq!(output.text.lines().count(), 1, "{}", output.text);
        assert_eq!(
            output.text,
            format!("<started job=\"{}\"/>", output.jobs[0])
        );
        context.jobs.settled().await;
        context.jobs.take_notifications();
    }
    let printed = cell(&context, "print(j)").await;
    assert_eq!(printed.text, "<job id=\"2\" exit=\"0\">\nhello\n</job>");
    let bare = cell(&context, "j").await;
    assert_eq!(bare.text, "<job id=\"2\" exit=\"0\">\nhello\n</job>");
    let indexed = cell(&context, "bart.jobs[2]").await;
    assert_eq!(indexed.text, "<job id=\"2\" exit=\"0\">\nhello\n</job>");
    let looped = cell(&context, "for _ in range(1): bart.jobs[3]").await;
    assert_eq!(looped.text, "<job id=\"3\" exit=\"0\"/>");
    let refused = cell(&context, "bg_run(['true'], cwd='no-such-cwd')").await;
    assert!(
        refused.is_error() && !refused.text.contains("<started "),
        "{}",
        refused.text
    );
    assert!(
        refused.text.contains("no-such-cwd") && !refused.text.contains("supervisor"),
        "{}",
        refused.text
    );
}

#[tokio::test]
async fn live_jobs_share_result_accessors_and_retain_complete_captures_across_resume() {
    let dir = TempDir::new("job-result-streams");
    let context = session(dir.path(), Confinement::Unrestricted, 12_000);
    let started = cell(&context, r#"
j = bg_run(['bash', '-c', 'echo first; echo warning >&2; echo READY; while [ ! -e release ]; do sleep .01; done; echo final; exit 7'], notify='^READY$')
"#).await;
    assert!(!started.is_error(), "{}", started.text);
    let id = started.jobs[0];
    time::timeout(Duration::from_secs(5), context.jobs.wake_ready())
        .await
        .unwrap();
    context.jobs.take_notifications();
    let partial = cell(
        &context,
        r#"
assert j.outcome is None and j.returncode is None
for access in [lambda: j.output, lambda: j.stderr, lambda: bool(j)]:
    try:
        access()
    except BartError:
        pass
    else:
        raise AssertionError('unfinished result was accepted')
assert j.stdout_file.incomplete is not None
try:
    j.stdout
except BartError as error:
    assert f'bart.jobs[{j.id}].stdout_file.path' in str(error)
else:
    raise AssertionError('incomplete stdout was accepted')
assert b'first' in j.stdout_file.path.read_bytes()
print(j)
"#,
    )
    .await;
    assert!(!partial.is_error(), "{}", partial.text);
    assert!(partial.text.contains("running") && partial.text.contains("first"));
    fs::write(dir.path().join("release"), "").unwrap();
    context.jobs.settled().await;
    let complete = cell(
        &context,
        r#"
assert j.stdout == 'first\nREADY\nfinal\n' and j.stderr == 'warning\n'
assert j.outcome == {'exit': 7} and j.returncode == 7 and not j
assert j.stdout_file.incomplete is None and j.stderr_file.incomplete is None
assert sorted(j.output.splitlines()) == ['READY', 'final', 'first', 'warning']
assert not j.timed_out and j.cleanup_error is None
print(j)
"#,
    )
    .await;
    assert!(!complete.is_error(), "{}", complete.text);
    assert!(complete.text.contains("exit=\"7\"") && complete.text.contains("warning"));
    let notes = context.jobs.take_notifications();
    let projected = &notes.last().unwrap().text;
    assert!(projected.starts_with(&format!(r#"<job id="{id}" exit="7">"#)));
    assert!(!projected.contains(&context.spill_dir.to_string_lossy().to_string()));
    context.stop();
    drop(context);
    let context = session(dir.path(), Confinement::Unrestricted, 12_000);
    let resumed = cell(&context, &format!("j=bart.jobs[{id}]\nassert j.stdout == 'first\\nREADY\\nfinal\\n'\nassert j.stderr == 'warning\\n'\nassert j.outcome == {{'exit':7}}\nprint(j)")).await;
    assert!(!resumed.is_error(), "{}", resumed.text);
    assert!(resumed.text.contains("exit=\"7\""));
}

#[tokio::test]
async fn background_results_preserve_binary_streams_and_signal_or_cancellation_outcomes() {
    let dir = TempDir::new("job-result-outcomes");
    let context = session(dir.path(), Confinement::Unrestricted, 12_000);
    let started = cell(&context, r#"
j=bg_run([sys.executable, '-c', "import sys,os,signal;sys.stdout.buffer.write(b'x'*20000+bytes([255]));sys.stdout.flush();sys.stderr.write('diagnostic');sys.stderr.flush();os.kill(os.getpid(),signal.SIGTERM)"])
"#).await;
    assert!(!started.is_error(), "{}", started.text);
    context.jobs.settled().await;
    let finished = cell(
        &context,
        r#"
assert j.outcome == {'signal': 15} and j.returncode == -15 and not j
assert j.stderr == 'diagnostic'
assert j.stdout_file.path.read_bytes() == b'x'*20000 + bytes([255])
try:
    j.stdout
except BartError:
    pass
else:
    raise AssertionError('invalid UTF-8 was accepted')
print(j)
"#,
    )
    .await;
    assert!(!finished.is_error(), "{}", finished.text);
    assert!(
        finished.text.contains("<job id=\"1\" signal=\"15\">"),
        "{}",
        &finished.text[..finished.text.len().min(300)]
    );
    assert!(finished.text.len() < 12_400);
    assert!(finished.text.contains("diagnostic"));
    assert!(finished.text.contains("</head>\n<tail>"));
    assert!(finished.text.contains("xxxxx"));
    let stopped = cell(
        &context,
        "k=bg_run(['sleep', '30'])\nk.kill()\nassert k.outcome == 'killed' and not k",
    )
    .await;
    assert!(!stopped.is_error(), "{}", stopped.text);
}

#[tokio::test]
async fn large_command_views_keep_later_checks_visible_and_complete_logs_accessible() {
    let dir = TempDir::new("large-views");
    let context = session(
        dir.path(),
        Confinement::Unrestricted,
        crate::tool::OUTPUT_BUDGET_BYTES,
    );
    let result = Box::pin(cell(&context, r#"
for i in range(3):
    r = run([sys.executable, "-c", f"print('start{i}');print('€'*20000);print('end{i}')"], check=True)
    r
    assert r.stdout.splitlines()[1] == "€"*20000
    assert bart.cells[1].run[i+1].read_text() == r.stdout
print("verified subsequent work")
"#)).await;
    assert!(!result.is_error(), "{}", result.text);
    for i in 0..3 {
        assert!(result.text.contains(&format!("start{i}")));
        assert!(result.text.contains(&format!("end{i}")));
    }
    assert!(!result.text.contains('�'));
    assert!(result.text.contains("verified subsequent work"));
}

#[tokio::test]
async fn waiting_on_a_large_job_preserves_later_output_and_the_full_log() {
    let dir = TempDir::new("large-job");
    let context = session(dir.path(), Confinement::Unrestricted, 10_000);
    context.set_turn_mode(crate::tool::TurnMode::Prompt(
        crate::tool::BackgroundJobs::Stop,
    ));
    let result = Box::pin(cell(
        &context,
        r#"
j = bg_run([sys.executable, "-c", "print('begin'); print('work'*20000); print('finished')"])
j.wait()
assert read(j).splitlines() == ["begin", "work"*20000, "finished"]
print("verified saved job")
"#,
    ))
    .await;
    assert!(!result.is_error(), "{}", result.text);
    assert!(result.text.contains("begin"));
    assert!(result.text.contains("finished"));
    assert!(result.text.contains("verified saved job"));
}

#[tokio::test]
async fn missing_module_identifies_the_interpreter_and_allows_a_dependency_probe() {
    let dir = TempDir::new("missing-module");
    let context = files(dir.path());
    let python = Box::pin(cell(&context, "print(sys.executable)")).await;
    let failure = Box::pin(cell(&context, "import bart_missing_fixture")).await;
    assert!(failure.is_error());
    assert!(failure.text.contains(&python.text));
    assert!(failure.text.contains("bart_missing_fixture"));
    Box::pin(text(&context, "print(importlib.util.find_spec('bart_missing_fixture'), shutil.which('bart_missing_fixture'))", "None None")).await;
}

#[tokio::test]
async fn wide_line_views_keep_adjacent_rows_and_full_values_accessible() {
    let dir = TempDir::new("wide-lines");
    let context = session(dir.path(), Confinement::Unrestricted, 10_000);
    let result = Box::pin(cell(
        &context,
        r#"
data = "first\nleft" + "界"*20000 + "middle" + "x"*20000 + "right\nlast\n"
write("data", data)
read("data", limit=3)
assert read("data") == data
r = run(["cat", "data"], check=True, tail=2)
r
assert r.stdout == data == bart.cells[1].run[1].read_text()
print("checked full values")
"#,
    ))
    .await;
    assert!(!result.is_error(), "{}", result.text);
    assert!(result.text.contains("1|first"));
    for end in ["2:1-768|left界", "2:39248-40015|", "right", "last"] {
        assert_eq!(result.text.matches(end).count(), 2, "{}", result.text);
    }
    assert!(result.text.contains("checked full values"));
}

#[tokio::test]
async fn failed_build_shows_a_diagnostic_buried_between_progress_lines() {
    let dir = TempDir::new("build-diagnostic");
    let context = files(dir.path());
    let result = Box::pin(cell(&context, r#"
run([sys.executable, "-c", "print('start');print('a'*30000);print('lib.rs:5: error[E0308]: mismatched types');print('b'*30000);print('done');raise SystemExit(1)"], check=True)
"#)).await;
    assert!(result.is_error());
    assert!(
        result
            .text
            .contains("lib.rs:5: error[E0308]: mismatched types")
    );
    assert!(result.text.contains("done"));
    assert!(result.text.contains(
        "</head>\n<diagnostic>\nlib.rs:5: error[E0308]: mismatched types\n</diagnostic>\n<tail>"
    ));
}

#[tokio::test]
async fn run_error_shows_head_and_tail_for_oversized_failures() {
    let dir = TempDir::new("run-error-head-tail");
    let context = files(dir.path());
    let failed = cell(
        &context,
        r#"run(['python3', '-c', 'import sys\nprint("HEAD_FAIL: line 1")\nfor i in range(400): print(f"noise {i:03} " + "x" * 40)\nprint("TAIL_SUMMARY: done")\nsys.exit(2)'], check=True)"#,
    )
    .await;
    assert!(failed.is_error());
    assert!(failed.text.contains("HEAD_FAIL: line 1"), "{}", failed.text);
    assert!(
        failed.text.contains("TAIL_SUMMARY: done"),
        "{}",
        failed.text
    );
    assert!(!failed.text.contains("first "), "{}", failed.text);
    assert!(
        failed.text.contains("<run ref=\"bart.cells[1].run[1]\" ")
            && failed.text.contains("</head>\n<tail>"),
        "{}",
        failed.text
    );
    assert!(failed.text.len() < 8192);

    let utf8_boundary = cell(
        &context,
        r#"run(['python3', '-c', 'import sys; sys.stdout.buffer.write("€".encode() * 3000); sys.exit(1)'], check=True)"#,
    )
    .await;
    assert!(utf8_boundary.is_error());
    assert!(
        utf8_boundary
            .text
            .contains("<run ref=\"bart.cells[2].run[1]\" ")
            && !utf8_boundary.text.contains("\\x"),
        "{}",
        utf8_boundary.text
    );

    let head_at_half = cell(
        &context,
        r#"run(['python3', '-c', 'import sys; sys.stdout.write("a" * 1023 + chr(10) + chr(66) * 2500 + "Z" * 2500); sys.exit(1)'], check=True)"#,
    )
    .await;
    assert!(head_at_half.is_error());
    assert!(
        !head_at_half.text.contains("BBBB") && head_at_half.text.contains("</head>\n<tail>"),
        "{}",
        head_at_half.text
    );

    let head_below_half = cell(
        &context,
        r#"run(['python3', '-c', 'import sys; sys.stdout.write("a" * 1022 + chr(10) + chr(66) * 2500 + "Z" * 2500); sys.exit(1)'], check=True)"#,
    )
    .await;
    assert!(head_below_half.is_error());
    assert!(
        head_below_half.text.contains("BBBB"),
        "{}",
        head_below_half.text
    );
}

#[tokio::test]
async fn deleted_cwd_does_not_hang_nearby_helper() {
    let dir = TempDir::new("deleted-cwd-nearby");
    let context = files(dir.path());
    let result = tokio::time::timeout(
        Duration::from_secs(2),
        cell(
            &context,
            "import os\nos.mkdir('gone')\nos.chdir('gone')\nos.rmdir(os.getcwd())\nread('missing.txt')",
        ),
    )
    .await
    .expect("read in deleted cwd should fail promptly rather than spinning");
    assert!(!result.is_error(), "{}", result.text);
    assert!(
        result
            .text
            .contains("<read file=\"missing.txt\" state=\"missing\""),
        "{}",
        result.text
    );
}

#[tokio::test]
async fn namespace_inventory_prioritizes_newest_substantive_bindings_over_scratch_and_modules() {
    let dir = TempDir::new("inventory-priority");
    let context = session(dir.path(), Confinement::Unrestricted, 10_000);
    let setup = r#"
import os, sys, json, re, time, pathlib, collections
for c in 'abcdefghijklmnopqrstuvwxyz':
    globals()[c] = 0
for idx in range(130):
    globals()[f'var_{idx:03d}'] = idx
latest_report = {'ok': True}
"#;
    let out = cell(&context, setup).await;
    assert!(!out.is_error(), "{}", out.text);
    let inventory = context.python_inventory();
    assert!(
        inventory.contains("\"name\":\"latest_report\""),
        "newest substantive binding must be retained: {inventory}"
    );
    assert!(
        inventory.contains("\"name\":\"var_129\""),
        "recent bindings must be retained ahead of older/scratch bindings: {inventory}"
    );
    assert!(
        !inventory.contains("\"name\":\"os\""),
        "imported stdlib modules should yield slots to substantive bindings when capped: {inventory}"
    );
}

#[tokio::test]
async fn dynamic_helpers_enforce_gates_and_clear_stale_shadows_when_enabled() {
    use crate::provider::{Custom, HttpProtocol, Modalities, Provider};
    use crate::tool::WebRoute;

    let dir = TempDir::new("python-dynamic-helpers");
    fs::write(
        dir.path().join("pixel.png"),
        crate::history::test_support::PNG,
    )
    .unwrap();
    let context = session(dir.path(), Confinement::Unrestricted, 10_000);
    context.set_modalities(Modalities::default());

    let absent = cell(&context, "read('pixel.png')").await;
    assert!(absent.is_error() && absent.text.contains("Image input is unknown"));

    let bound = cell(&context, "display = 'local'\nweb_search = 'local'").await;
    assert!(!bound.is_error() && !bound.text.contains("restored_builtins="));
    text(&context, "web_search", "'local'").await;

    context.set_modalities(Modalities::vision());
    let provider = Provider::custom(
        "search",
        &Custom {
            protocol: HttpProtocol::Responses,
            url: "https://fixture.invalid/v1".into(),
            key: false,
        },
    )
    .unwrap();
    context.route_web(Some(WebRoute {
        client: reqwest::Client::new(),
        store: crate::auth::Store::new(dir.path().join("auth.json")),
        provider,
        model: "m".into(),
        effort: None,
        summaries: true,
        diagnostics: None,
    }));

    let restored = cell(
        &context,
        "stashed = read\nread('pixel.png')\nprint(callable(read), callable(web_search))",
    )
    .await;
    assert!(
        !restored.is_error() && restored.media.len() == 1 && restored.text.trim() == "True True"
    );

    context.set_modalities(Modalities::default());
    let stashed = cell(&context, "stashed('pixel.png')").await;
    assert!(stashed.is_error() && stashed.text.contains("Image input is unknown"));
}

#[tokio::test]
async fn run_slicing_combined_output_negative_read_offset_and_path_argv() {
    let dir = TempDir::new("helper-run-slice-read-tail");
    let context = session(dir.path(), Confinement::Unrestricted, 10_000);
    fs::write(
        dir.path().join("lines.txt"),
        "one\ntwo\nthree\nfour\nfive\n",
    )
    .unwrap();

    let tail_read = cell(&context, "read('lines.txt', offset=-2)").await;
    assert!(!tail_read.is_error(), "{}", tail_read.text);
    assert!(
        tail_read.text.contains("<read file=\"lines.txt\">")
            && tail_read.text.contains("4|four")
            && tail_read.text.contains("5|five")
            && !tail_read.text.contains("three"),
        "{}",
        tail_read.text
    );

    let clamped = cell(
        &context,
        "assert read('lines.txt', offset=-99) == 'one\\ntwo\\nthree\\nfour\\nfive\\n'\nprint('ok')",
    )
    .await;
    assert!(
        !clamped.is_error() && clamped.text.trim() == "ok",
        "{}",
        clamped.text
    );

    let sliced = cell(
        &context,
        r#"from pathlib import Path
run(['cat', Path('lines.txt')], head=1, tail=2, check=True)"#,
    )
    .await;
    assert!(!sliced.is_error(), "{}", sliced.text);
    assert!(
        sliced
            .text
            .contains("<head>\none\n</head>\n<tail>\nfour\nfive\n</tail>")
            && !sliced.text.contains("two")
            && !sliced.text.contains("three"),
        "{}",
        sliced.text
    );

    let edges = cell(
        &context,
        r"run(['cat', 'lines.txt'], tail=1, check=True)
run(['cat', 'lines.txt'], head=0, check=True)
run(['cat', 'lines.txt'], head=3, tail=3, check=True)
run(['sh', '-c', 'echo hidden; echo visible; exit 7'], tail=1, check=False)",
    )
    .await;
    assert!(edges.text.contains("tail=\"1\">\nfive"), "{}", edges.text);
    assert!(
        edges.text.contains("omitted-lines=\"5\"/>"),
        "{}",
        edges.text
    );
    assert!(
        edges.text.contains("one\ntwo\nthree\nfour\nfive"),
        "{}",
        edges.text
    );
    assert_eq!(
        edges.text.matches("exit=\"7\"").count(),
        1,
        "{}",
        edges.text
    );
    assert!(
        edges.text.contains("tail=\"1\">\nvisible"),
        "{}",
        edges.text
    );

    let combined = cell(
        &context,
        r"r = run(['bash', '-c', 'echo out1; echo err1 >&2; echo out2'], tail=1, check=True)
assert r.stdout == 'out1\nout2\n'
assert r.stderr == 'err1\n'
assert sorted(r.output.splitlines()) == ['err1', 'out1', 'out2']
raw = run(['printf', r'\033[31mok\r\000'], check=True)
assert raw.output == '\x1b[31mok\r\0' and raw.output_file.path.read_bytes() == raw.output.encode()
assert run(['printf', 'ok'], check=True).output == 'ok'
binary = run(['printf', r'\377'], check=True)
try:
    binary.output
except BartError as error:
    assert 'not UTF-8' in str(error) and binary.output_file.path.read_bytes() == b'\xff'
else:
    raise AssertionError('invalid combined UTF-8 was accepted')
print('verified')",
    )
    .await;
    assert!(
        !combined.is_error() && combined.text.trim() == "verified",
        "{}",
        combined.text
    );

    let blank = cell(
        &context,
        r"run(['printf', 'first\n\nthird\n'], head=2, check=True)
print('end')",
    )
    .await;
    assert!(!blank.is_error(), "{}", blank.text);
    assert!(
        blank.text.contains("head=\"2\">\nfirst\n\n</run>\nend"),
        "{}",
        blank.text
    );

    let huge = cell(
        &context,
        r#"with open('big.log', 'wb') as f:
    f.seek(65 * 1024 * 1024)
    f.write(b'\nlast line\n')
assert read('big.log', offset=-1) == 'last line\n'
read('big.log', offset=-1)"#,
    )
    .await;
    assert!(!huge.is_error(), "{}", huge.text);
    assert!(
        huge.text == "<read file=\"big.log\" tail=\"1\">\nlast line\n</read>",
        "{}",
        huge.text
    );
}

#[tokio::test]
async fn read_checks_the_current_audio_capability_and_assignment_keeps_bytes_local() {
    let dir = TempDir::new("python-audio");
    let context = session(dir.path(), Confinement::Unrestricted, 10_000);
    let make = cell(
        &context,
        r#"import wave
with wave.open("sound", "wb") as w:
    w.setparams((1, 2, 24000, 0, "NONE", ""))
    w.writeframes(bytes(32))
sound = read("sound")
assert sound.data == Path("sound").read_bytes()"#,
    )
    .await;
    assert!(!make.is_error(), "{}", make.text);
    assert!(make.media.is_empty());
    let refused = cell(&context, "read('sound')").await;
    assert!(
        refused.is_error() && refused.media.is_empty(),
        "{}",
        refused.text
    );
    assert!(refused.text.contains("binary"), "{}", refused.text);
    let mut modes = context.modalities();
    modes.set(crate::provider::Capability::Audio, true);
    context.set_modalities(modes);
    let shown = cell(&context, "read('sound')").await;
    assert!(!shown.is_error(), "{}", shown.text);
    assert_eq!(shown.media[0].media_type(), "audio/wav");
    assert_eq!(
        shown.media[0].bytes(),
        fs::read(dir.path().join("sound")).unwrap()
    );
}

#[tokio::test]
async fn subagents_python_requires_a_delegating_session() {
    let dir = TempDir::new("python-subagents-unavailable");
    let context = session(dir.path(), Confinement::Unrestricted, 1000);
    let output = cell(&context, "subagents.create('test')").await;
    assert!(
        output.is_error() && output.text.contains("NameError"),
        "{}",
        output.text
    );
}

#[tokio::test]
async fn subagents_python_disabled_by_preference() {
    let dir = TempDir::new("python-subagents-disabled");
    let context = session(dir.path(), Confinement::Unrestricted, 1000);
    context.preferences.modify(|current| {
        current.effective.subagents = false;
    });
    let output = cell(&context, r#"subagents.create("agent-0")"#).await;
    assert!(output.is_error(), "{}", output.text);
    assert!(
        output.text.contains("NameError") || output.text.contains("subagents are disabled"),
        "{}",
        output.text
    );
}
