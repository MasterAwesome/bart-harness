use std::{fs, time::Instant};

use super::*;
use crate::tool::test_support::{TempDir, wait_until_dead};

fn sh(script: &str, dir: &Path) -> Vec<String> {
    ["sh", "-c", script, "sh", dir.to_str().unwrap()]
        .map(str::to_owned)
        .to_vec()
}

const ENDPOINT: &str = "https://fixture.invalid/v1";

async fn resolve(
    services: &Services,
    name: &str,
    endpoint: &str,
    argv: &[String],
    current: impl Fn(&Binding) -> bool,
) -> Result<Issued, IssueError> {
    super::resolve(
        services,
        name,
        &Binding {
            endpoint: endpoint.into(),
            source: CredentialSource::Command {
                argv: argv.to_vec().try_into().unwrap(),
            },
        },
        current,
    )
    .await
}

async fn verify(argv: &[String]) -> Result<(), String> {
    Binding {
        endpoint: ENDPOINT.into(),
        source: CredentialSource::Command {
            argv: argv.to_vec().try_into()?,
        },
    }
    .material(&crate::tool::test_support::executable())
    .await
    .map(drop)
}

async fn issue(services: &Services, argv: &[String]) -> Result<Issued, IssueError> {
    resolve(services, "test", ENDPOINT, argv, |_| true).await
}

fn runs(dir: &Path) -> usize {
    fs::read_to_string(dir.join("runs"))
        .unwrap()
        .lines()
        .count()
}

async fn save(services: &Services, credential: Credential) {
    services
        .store()
        .update(async |credentials| {
            credentials.providers.insert("test".into(), credential);
            Ok(())
        })
        .await
        .unwrap();
}

fn token_with_expiry(exp: i64) -> String {
    use base64::{Engine, engine::general_purpose::URL_SAFE_NO_PAD};
    let payload = URL_SAFE_NO_PAD.encode(serde_json::json!({"exp": exp}).to_string());
    format!("e30.{payload}.sig")
}

#[tokio::test]
async fn expiring_key_refreshes_once_for_concurrent_requests_without_rejection() {
    let dir = TempDir::new("key-command-expiry");
    let services = Services::new(dir.path().join("auth.json"));
    let argv = sh(r#"echo run >> "$1/runs"; cat "$1/token""#, dir.path());
    let token = dir.path().join("token");
    fs::write(&token, token_with_expiry(jwt::now() + 30)).unwrap();
    let old = issue(&services, &argv).await.unwrap();
    let fresh = token_with_expiry(jwt::now() + 3600);
    fs::write(token, &fresh).unwrap();
    let (a, b) = tokio::try_join!(issue(&services, &argv), issue(&services, &argv)).unwrap();
    assert_eq!(a.material(), &Material::Key(Secret(fresh)));
    assert_eq!(a.material(), b.material());
    old.reject();
    assert_eq!(
        issue(&services, &argv).await.unwrap().material(),
        a.material()
    );
    assert_eq!(runs(dir.path()), 2);
}

#[tokio::test]
async fn earliest_command_header_expiry_refreshes_the_set_but_literals_do_not() {
    let dir = TempDir::new("header-command-expiry");
    let services = Services::new(dir.path().join("auth.json"));
    let command = |script: &str| HeaderSource::Command {
        command: sh(script, dir.path()).try_into().unwrap(),
    };
    let token = dir.path().join("token");
    fs::write(&token, token_with_expiry(jwt::now() + 30)).unwrap();
    let binding = Binding {
        endpoint: ENDPOINT.into(),
        source: CredentialSource::Headers {
            headers: [
                (
                    "authorization".into(),
                    command(r#"echo run >> "$1/runs"; echo "Bearer $(cat "$1/token")""#),
                ),
                (
                    "x-key".into(),
                    command(&format!("echo {}", token_with_expiry(jwt::now() + 3600))),
                ),
                (
                    "x-static".into(),
                    HeaderSource::Literal(Secret(token_with_expiry(1))),
                ),
            ]
            .into(),
        },
    };
    let resolve = || super::resolve(&services, "test", &binding, |_| true);
    resolve().await.unwrap();
    fs::write(token, "opaque").unwrap();
    resolve().await.unwrap();
    resolve().await.unwrap();
    assert_eq!(runs(dir.path()), 2);
}

#[tokio::test]
async fn shared_cache_rejects_only_the_issued_generation_even_for_identical_keys() {
    let dir = TempDir::new("key-command-cache");
    let services = Services::new(dir.path().join("auth.json"));
    let clone = services.clone();
    let argv = sh(
        r#"echo run >> "$1/runs"; printf '  same-key\n'"#,
        dir.path(),
    );
    let (first, old) = tokio::try_join!(issue(&services, &argv), issue(&clone, &argv)).unwrap();
    assert_eq!(first.material(), &Material::Key(Secret("same-key".into())));
    assert_eq!(old.material(), first.material());
    assert_eq!(runs(dir.path()), 1);

    first.reject();
    let fresh = issue(&clone, &argv).await.unwrap();
    assert_eq!(fresh.material(), first.material());
    assert_eq!(runs(dir.path()), 2);
    old.reject();
    assert_eq!(
        issue(&services, &argv).await.unwrap().material(),
        fresh.material()
    );
    assert_eq!(runs(dir.path()), 2);
}

#[tokio::test]
async fn concurrent_resolvers_share_one_failure_but_a_later_call_runs_again() {
    let dir = TempDir::new("key-command-shared-failure");
    let services = Services::new(dir.path().join("auth.json"));
    let argv = sh(r#"echo run >> "$1/runs"; exit 3"#, dir.path());
    let outcomes = futures_util::future::join_all((0..6).map(|_| issue(&services, &argv))).await;
    assert_eq!(runs(dir.path()), 1);
    for outcome in outcomes {
        assert_eq!(
            outcome.unwrap_err().to_string(),
            "credential command `sh` exited with status 3"
        );
    }
    assert!(issue(&services, &argv).await.is_err());
    assert_eq!(runs(dir.path()), 2);
}

#[tokio::test]
async fn a_stale_flight_never_publishes_or_caches_the_key() {
    let dir = TempDir::new("key-command-stale-flight");
    let services = Services::new(dir.path().join("auth.json"));
    let argv = sh(
        r#"echo run >> "$1/runs"
        touch "$1/started"
        while [ ! -f "$1/release" ]; do sleep 0.01; done
        cat "$1/key""#,
        dir.path(),
    );
    let current = std::cell::Cell::new(true);
    let leader = resolve(&services, "test", ENDPOINT, &argv, |_| current.get());
    let waiter = issue(&services, &argv);
    let change = async {
        let started = dir.path().join("started");
        let key = dir.path().join("key");
        let release = dir.path().join("release");
        while !started.exists() {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        current.set(false);
        fs::write(key, "stale-key").unwrap();
        fs::write(release, "").unwrap();
    };
    let (leader, waiter, ()) = tokio::time::timeout(Duration::from_secs(5), async {
        tokio::join!(biased; leader, waiter, change)
    })
    .await
    .unwrap();
    assert!(matches!(leader, Err(IssueError::StaleBinding)));
    assert!(matches!(waiter, Err(IssueError::StaleBinding)));
    assert_eq!(runs(dir.path()), 1);

    fs::write(dir.path().join("key"), "fresh-key").unwrap();
    assert_eq!(
        issue(&services, &argv).await.unwrap().material(),
        &Material::Key(Secret("fresh-key".into()))
    );
    let cached = resolve(&services, "test", ENDPOINT, &argv, |_| current.get()).await;
    assert!(matches!(cached, Err(IssueError::StaleBinding)));
    assert_eq!(runs(dir.path()), 2);
}

#[tokio::test]
async fn store_read_forgets_a_replaced_command_and_argv_changes_start_a_new_slot() {
    let dir = TempDir::new("key-command-replaced");
    let path = dir.path().join("auth.json");
    let services = Services::new(path.clone());
    let writer = Services::new(path);
    let argv = sh(r#"echo run >> "$1/runs"; echo key"#, dir.path());
    let command = Credential::Bound(Binding {
        endpoint: ENDPOINT.into(),
        source: CredentialSource::Command {
            argv: argv.clone().try_into().unwrap(),
        },
    });
    save(&writer, command.clone()).await;
    services.store().load().unwrap();
    issue(&services, &argv).await.unwrap();
    save(
        &writer,
        Credential::ApiKey {
            key: super::super::api_key("static-key").unwrap(),
        },
    )
    .await;
    assert!(matches!(
        services.store().load().unwrap().providers["test"],
        Credential::ApiKey { .. }
    ));
    save(&writer, command).await;
    issue(&services, &argv).await.unwrap();
    assert_eq!(runs(dir.path()), 2);

    let changed = sh("echo different-key", dir.path());
    save(
        &writer,
        Credential::Bound(Binding {
            endpoint: ENDPOINT.into(),
            source: CredentialSource::Command {
                argv: changed.clone().try_into().unwrap(),
            },
        }),
    )
    .await;
    services.store().load().unwrap();
    assert_eq!(
        issue(&services, &changed).await.unwrap().material(),
        &Material::Key(Secret("different-key".into()))
    );
}

#[tokio::test]
async fn saving_a_different_endpoint_evicts_the_cached_key_without_a_read() {
    let dir = TempDir::new("key-command-saved");
    let services = Services::new(dir.path().join("auth.json"));
    let writer = services.store().clone();
    let argv = sh(r#"echo run >> "$1/runs"; echo key"#, dir.path());
    let mut credentials = Credentials::default();
    let command = Credential::Bound(Binding {
        endpoint: ENDPOINT.into(),
        source: CredentialSource::Command {
            argv: argv.clone().try_into().unwrap(),
        },
    });
    credentials.providers.insert("test".into(), command.clone());
    writer.lock().await.unwrap().save(&credentials).unwrap();
    issue(&services, &argv).await.unwrap();
    assert_eq!(runs(dir.path()), 1);

    credentials.providers.insert(
        "test".into(),
        Credential::Bound(Binding {
            endpoint: "https://replacement.invalid/v1".into(),
            source: CredentialSource::Command {
                argv: argv.clone().try_into().unwrap(),
            },
        }),
    );
    writer.lock().await.unwrap().save(&credentials).unwrap();
    credentials.providers.insert("test".into(), command);
    writer.lock().await.unwrap().save(&credentials).unwrap();
    issue(&services, &argv).await.unwrap();
    assert_eq!(runs(dir.path()), 2);
}

#[tokio::test]
async fn neither_login_nor_resolution_discloses_child_diagnostics() {
    let dir = TempDir::new("key-command-diagnostics");
    let services = Services::new(dir.path().join("auth.json"));
    let argv = sh(
        r#"if [ -f "$1/ready" ]; then echo key; exit; fi
        echo stdout-secret
        printf '%05000d\n' 0 >&2
        printf '\033[31mvault is locked; stdout-secret; other-secret\n' >&2
        exit 3"#,
        dir.path(),
    );
    let login = verify(&argv).await.unwrap_err().to_string();
    assert_eq!(login, "credential command `sh` exited with status 3");
    let runtime = issue(&services, &argv).await.unwrap_err().to_string();
    assert_eq!(runtime, "credential command `sh` exited with status 3");
    fs::write(dir.path().join("ready"), "").unwrap();
    assert_eq!(
        issue(&services, &argv).await.unwrap().material(),
        &Material::Key(Secret("key".into()))
    );
}

#[tokio::test]
async fn login_rejects_invalid_commands_and_reports_why_a_helper_produced_no_key() {
    let dir = TempDir::new("key-command-invalid");
    for argv in [
        vec![],
        vec!["./key".into()],
        vec!["sh".into(), "a\0b".into()],
    ] {
        assert!(Helper::try_from(argv.clone()).is_err());
        for wire in [
            serde_json::json!({"type":"command","endpoint":ENDPOINT,"argv":argv}),
            serde_json::json!({"type":"headers","endpoint":ENDPOINT,"headers":{"x-key":{"command":argv}}}),
        ] {
            let Credential::Bound(binding) = serde_json::from_value(wire).unwrap() else {
                panic!("expected a bound credential");
            };
            assert!(
                binding
                    .material(&crate::tool::test_support::executable())
                    .await
                    .is_err()
            );
        }
    }
    let output = verify(&sh("echo empty-vault >&2", dir.path()))
        .await
        .unwrap_err()
        .to_string();
    assert!(output.ends_with("printed no key"), "{output}");
    let output = verify(&sh("echo two words", dir.path()))
        .await
        .unwrap_err()
        .to_string();
    assert!(output.contains("did not print one token"), "{output}");
}

#[tokio::test]
async fn runtime_reports_only_known_exec_diagnostics() {
    use std::os::unix::fs::PermissionsExt as _;

    let dir = TempDir::new("key-command-exec");
    let services = Services::new(dir.path().join("auth.json"));
    let path = dir.path().join("key-command");
    let argv = [path.to_str().unwrap().to_owned()];
    let missing = issue(&services, &argv).await.unwrap_err().to_string();
    assert!(missing.ends_with("cannot run: not found"), "{missing}");
    fs::write(&path, "#!/bin/sh\necho key").unwrap();
    fs::set_permissions(&path, fs::Permissions::from_mode(0o600)).unwrap();
    let denied = issue(&services, &argv).await.unwrap_err().to_string();
    assert!(
        denied.ends_with("cannot run: permission denied"),
        "{denied}"
    );

    let spoofed = sh(
        "echo 'bart: cannot execute detached process: private detail' >&2; exit 127",
        dir.path(),
    );
    let err = issue(&services, &spoofed).await.unwrap_err().to_string();
    assert_eq!(err, "credential command `sh` exited with status 127");
}

#[tokio::test]
async fn the_command_runs_without_a_terminal_or_stdin_from_home_and_keeps_literal_arguments() {
    let dir = TempDir::new("key-command-environment");
    let home = std::env::var_os("HOME")
        .filter(|path| Path::new(path).is_absolute())
        .unwrap_or_else(|| "/".into());
    let mut argv = sh(
        r#"[ "$(pwd -P)" = "$(cd "$3" && pwd -P)" ] || exit 10
        read -r line && exit 11
        sh -c ': </dev/tty' 2>/dev/null && exit 12
        [ "$2" = '$HOME; $(false)' ] || exit 13
        echo ok"#,
        dir.path(),
    );
    argv.push("$HOME; $(false)".into());
    argv.push(home.into_string().unwrap());
    verify(&argv).await.unwrap();
}

async fn descendant(dir: &Path) -> String {
    let path = dir.join("pid");
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        if let Ok(text) = fs::read_to_string(&path)
            && text.trim().parse::<u32>().is_ok_and(|pid| pid > 0)
        {
            return text.trim().into();
        }
        assert!(
            Instant::now() < deadline,
            "the command did not spawn a descendant"
        );
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
}

#[tokio::test]
async fn timeout_and_oversized_stdout_kill_the_group() {
    for (after_spawn, failure) in [
        ("wait", "timed out after 2s"),
        ("yes", "printed more than 64 KiB"),
    ] {
        let dir = TempDir::new("key-command-kill");
        let argv = sh(
            &format!(r#"sleep 60 & echo $! > "$1/pid"; {after_spawn}"#),
            dir.path(),
        );
        let err = verify(&argv).await.unwrap_err().to_string();
        assert!(err.ends_with(failure), "{err}");
        wait_until_dead(&descendant(dir.path()).await).await;
    }
}

#[tokio::test]
async fn cancelling_a_resolution_kills_the_group_and_allows_another_run() {
    let dir = TempDir::new("key-command-cancel");
    let services = Services::new(dir.path().join("auth.json"));
    let argv = sh(
        r#"if [ -f "$1/pid" ]; then echo key; exit; fi; sleep 60 & echo $! > "$1/pid"; wait"#,
        dir.path(),
    );
    let running = {
        let (services, argv) = (services.clone(), argv.clone());
        tokio::spawn(async move { issue(&services, &argv).await })
    };
    let pid = descendant(dir.path()).await;
    let (issued, ()) = tokio::join!(issue(&services, &argv), async {
        running.abort();
        assert!(running.await.unwrap_err().is_cancelled());
    },);
    wait_until_dead(&pid).await;
    assert_eq!(
        issued.unwrap().material(),
        &Material::Key(Secret("key".into()))
    );
}
