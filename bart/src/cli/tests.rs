use super::*;

fn parsed(line: &[&str]) -> Result<Invocation, clap::Error> {
    parse(["bart"].iter().chain(line).map(std::ffi::OsString::from))
}

#[test]
fn the_command_line_refuses_ambiguity_and_keeps_prompts_verbatim() {
    for line in [
        &["--model", "a", "--model", "b"][..],
        &["--resume", "--session", "x"],
        &["--no-network"],
        &["--model"],
        &["--model", ""],
        &["--prompt", "  "],
        &["--approval", "sometimes"],
        &["--surprise"],
        &["login", "chatgpt", "--url", "http://x"],
        &["login", "chat:local"],
        &[
            "login",
            "work",
            "--header",
            "x-tenant: a",
            "--header-command",
            "X-Tenant",
            "date",
        ],
        &["login", "work", "--header", "x-key: one\ntwo"],
        &["login", "work", "--header", "Host: example.com"],
        &["login", "work", "--header", "missing-colon"],
        &["login", "work", "--header-command", "x-key", "echo '"],
        &[
            "login",
            "work",
            "--header",
            "x-key: a",
            "--key-command",
            "--",
            "date",
        ],
        &["login", "chatgpt", "--header", "x-key: a"],
        &["login", "work", "--device"],
        &["login", "work", "--key-command"],
        &["login", "work", "--key-command", "--"],
        &["login", "work", "--", "op", "read"],
        &["login", "chatgpt", "--key-command", "--", "op"],
        &["login", "chatgpt", "--device", "--key-command", "--", "op"],
        &[
            "login",
            "chat:x",
            "--url",
            "http://h",
            "--no-key",
            "--key-command",
            "--",
            "op",
        ],
        &["mcp", "add", "x"],
        &["mcp", "add", "x", "--url", "http://x", "--", "server"],
        &[
            "mcp",
            "add",
            "x",
            "--header",
            "X-Key: value",
            "--",
            "server",
        ],
        &["mcp", "add", "x", "-H", "X-Key: value", "--", "server"],
        &[
            "mcp",
            "add",
            "x",
            "--bearer-token-env",
            "TOKEN",
            "--",
            "server",
        ],
        &["mcp", "add", "x", "--url", "http://x", "--env", "K=v"],
        &["models", "a", "b"],
    ] {
        assert!(parsed(line).is_err(), "{line:?}");
    }
    for line in [
        &["mcp", "add", "x", "--", "server"][..],
        &["mcp", "add", "x", "--env", "K=v", "--", "server"],
        &[
            "mcp",
            "add",
            "x",
            "--",
            "server",
            "--header",
            "X-Key: value",
        ],
        &[
            "mcp",
            "add",
            "x",
            "--url",
            "http://x",
            "--header",
            "X-Key: value",
        ],
        &[
            "mcp",
            "add",
            "x",
            "--url",
            "http://x",
            "--bearer-token-env",
            "TOKEN",
        ],
    ] {
        assert!(parsed(line).is_ok(), "{line:?}");
    }
    #[cfg(unix)]
    {
        use std::os::unix::ffi::OsStringExt as _;
        let invalid = std::ffi::OsString::from_vec(vec![0xff]);
        assert!(parse(["bart".into(), "--prompt".into(), invalid.clone()]).is_err());
        assert!(parse(["bart".into(), "mcp".into(), "get".into(), invalid]).is_err());
    }
    let Ok(Invocation::Chat(chat)) = parsed(&["--prompt", "--model", "--session", "x"]) else {
        panic!("a prompt that starts with a dash");
    };
    assert_eq!(chat.prompt.as_deref(), Some("--model"));
    assert_eq!(chat.resume, Resume::Session("x".into()));
    #[cfg(target_os = "linux")]
    {
        let Ok(Invocation::Chat(chat)) = parsed(&["--jail", "--no-network"]) else {
            panic!("a jail without network");
        };
        assert_eq!(chat.jail, Some(Network::Off));
    }
    assert_eq!(parsed(&["models"]).unwrap(), Invocation::Models(None));
    assert_eq!(
        parsed(&["models", "fixture"]).unwrap(),
        Invocation::Models(Some("fixture".into()))
    );
    assert_eq!(
        parsed(&["login", "chat:local", "--url", "http://h/v1", "--no-key"]).unwrap(),
        Invocation::Login(Login::Custom {
            name: "local".into(),
            config: Custom {
                protocol: HttpProtocol::Chat,
                url: "http://h/v1".into(),
                key: false,
            },
            source: None,
        })
    );
    assert_eq!(
        parsed(&[
            "login",
            "work",
            "--key-command",
            "--",
            "op",
            "read",
            "--no-newline",
            "op://v/k"
        ])
        .unwrap(),
        Invocation::Login(Login::Key {
            name: "work".into(),
            source: Some(CredentialSource::Command {
                argv: vec![
                    "op".into(),
                    "read".into(),
                    "--no-newline".into(),
                    "op://v/k".into()
                ]
                .try_into()
                .unwrap()
            }),
        })
    );
    assert_eq!(
        parsed(&[
            "login",
            "responses:gw",
            "--url",
            "http://h/v1",
            "--key-command",
            "--",
            "get-token"
        ])
        .unwrap(),
        Invocation::Login(Login::Custom {
            name: "gw".into(),
            config: Custom {
                protocol: HttpProtocol::Responses,
                url: "http://h/v1".into(),
                key: true,
            },
            source: Some(CredentialSource::Command {
                argv: vec!["get-token".into()].try_into().unwrap()
            }),
        })
    );
    assert_eq!(
        parsed(&["login", "work"]).unwrap(),
        Invocation::Login(Login::Key {
            name: "work".into(),
            source: None
        })
    );
}

#[test]
fn keeping_background_jobs_requires_a_persistent_unsandboxed_prompt() {
    for args in [
        vec!["--json", "--keep-background-jobs"],
        vec!["-p", "test", "--keep-background-jobs", "--temporary"],
        vec!["-p", "test", "--keep-background-jobs", "--jail"],
    ] {
        assert!(parsed(&args).is_err(), "{args:?}");
    }
    let Invocation::Chat(chat) = parsed(&["-p", "test", "--keep-background-jobs"]).unwrap() else {
        panic!()
    };
    assert!(chat.keep_background_jobs);
    assert_eq!(chat.prompt.as_deref(), Some("test"));
}

#[tokio::test]
async fn headless_runs_refuse_manual_approval_before_starting() {
    let dir = crate::tool::test_support::TempDir::new("headless-manual");
    let refuse = async |line: &[&str]| {
        let Invocation::Chat(options) = parsed(line).unwrap() else {
            panic!("chat options");
        };
        let services = bart_core::runtime::Services::in_config(dir.path(), crate::bart_exe());
        let error = chat::run(&services, options, None).await.unwrap_err();
        assert!(error.contains("manual approval"), "{error}");
    };
    refuse(&["--prompt", "go", "--approval", "manual"]).await;
    std::fs::write(
        dir.path().join("settings.json"),
        r#"{"permissions":{"approval":{"mode":"manual"}}}"#,
    )
    .unwrap();
    refuse(&["--prompt", "go"]).await;
}
