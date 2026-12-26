use bart_core::{
    Runtime,
    agent::{Finish, Input, InputError},
    auth::CredentialSource,
    choice::{self, Choice},
    mcp,
    preferences::Current,
    provider::{
        self, Custom, HttpProtocol,
        mock::{self, Reply},
    },
    runtime::{Resume, Selection, StartError},
    session::{self, Event, Receiver},
};
use serde_json::json;
use std::{fs, path::Path, time::Duration};
use tokio::time::timeout;

fn runtime(root: &Path) -> Runtime {
    let cwd = root.join("project");
    let config = root.join("config");
    fs::create_dir_all(&cwd).unwrap();
    Runtime::new(
        cwd,
        config,
        root.join("state"),
        env!("CARGO_BIN_EXE_bart").into(),
    )
}

fn selection() -> Selection {
    Selection {
        provider: Some("mock".into()),
        model: Some("m".into()),
        reasoning_effort: None,
    }
}

async fn ask(handle: &session::Handle, events: &mut Receiver, question: &str, answer: &str) {
    handle
        .submit(Input::from(question.to_owned()), session::Delivery::Send)
        .unwrap();
    let mut response = String::new();
    while let Some(batch) = events.recv().await {
        for event in batch {
            match event {
                Event::Text(text) => response.push_str(&text),
                Event::Ended { error, .. } => {
                    assert!(error.is_none(), "{error:?}");
                    assert_eq!(response, answer);
                    return;
                }
                Event::RecordingStopped(reason) => panic!("{reason}"),
                _ => {}
            }
        }
    }
    panic!("session ended without a reply")
}

#[tokio::test]
async fn embedded_sessions_close_and_resume_independently() {
    timeout(
        Duration::from_secs(30),
        Box::pin(async {
            let dir = tempfile::tempdir().unwrap();
            let a = runtime(&dir.path().join("a"));
            let b = runtime(&dir.path().join("b"));
            for (host, answer) in [(&a, "first answer"), (&b, "second answer")] {
                mock::serve(
                    host.services().config_dir(),
                    vec![Reply::text(answer), Reply::text("Title")],
                )
                .await;
            }
            let fixture = include_str!("../../bart-core/src/mcp/fixtures/server.py");
            fs::write(
                a.services().config_dir().join("mcp.json"),
                json!({
                    "mcpServers": {"local": {"command": "python3", "args": ["-c", fixture]}}
                })
                .to_string(),
            )
            .unwrap();

            let (first, second) = tokio::join!(
                a.start(Resume::No, selection()),
                b.start(Resume::No, selection())
            );
            let first = first.unwrap();
            let second = second.unwrap();
            let id = first.id().to_owned();
            let registry = first.registry();
            let mut changes = registry.changes();
            while matches!(registry.states()[0].1, mcp::State::Starting) {
                changes.changed().await.unwrap();
            }
            assert!(registry.catalog("local").is_some());
            assert!(second.registry().is_empty());

            let (mut one, sender_a, mut events_a) = session::spawn(first);
            let (two, sender_b, mut events_b) = session::spawn(second);
            assert_eq!(sender_a.state().id(), id);
            ask(&sender_a, &mut events_a, "first question", "first answer").await;
            assert_eq!(one.stop().await.unwrap(), Finish::default());
            assert!(registry.is_empty());
            a.services().drain().await;

            ask(&sender_b, &mut events_b, "second question", "second answer").await;
            drop(two);
            let unsent = Input::from("not sent".to_owned());
            let Err(rejected) = sender_b.submit(unsent.clone(), session::Delivery::Send) else {
                panic!("accepted input after driver shutdown");
            };
            assert_eq!(rejected.reason, InputError::Closed);
            assert_eq!(rejected.input, unsent);
            assert!(sender_b.send(session::Command::Compact).is_err());
            let second_id = sender_b.state().id();
            let mut again = b
                .start(Resume::Session(second_id.to_owned()), Selection::default())
                .await
                .unwrap();
            assert_eq!(again.id(), second_id);
            sender_b.closed().await;
            assert_eq!(
                again.journal().user_messages()[0].1.as_ref(),
                "second question"
            );
            assert_eq!(again.finish().await, Finish::default());
            b.services().drain().await;

            let mut reopened = a.start(Resume::Latest, Selection::default()).await.unwrap();
            assert_eq!(reopened.id(), id);
            assert_eq!(
                reopened.journal().user_messages()[0].1.as_ref(),
                "first question"
            );
            assert_eq!(reopened.finish().await, Finish::default());
            a.services().drain().await;
        }),
    )
    .await
    .unwrap();
}

#[tokio::test]
async fn embedded_login_runs_the_key_command_without_prompting() {
    let dir = tempfile::tempdir().unwrap();
    let host = runtime(dir.path());
    let marker = dir.path().join("verification");
    let key_command = CredentialSource::Command {
        argv: vec![
            "sh".into(),
            "-c".into(),
            r#"echo verified > "$1" && echo fixture"#.into(),
            "sh".into(),
            marker.to_str().unwrap().into(),
        ]
        .try_into()
        .unwrap(),
    };
    provider::configure(
        host.services(),
        "local",
        Some(Custom {
            protocol: HttpProtocol::Chat,
            url: "http://127.0.0.1:1/v1".into(),
            key: true,
        }),
        Some(key_command),
        || panic!("the host must not be prompted for a key"),
    )
    .await
    .unwrap();
    assert_eq!(fs::read_to_string(marker).unwrap(), "verified\n");
}

#[tokio::test]
async fn resume_rejects_missing_locked_or_misplaced_sessions() {
    timeout(
        Duration::from_secs(30),
        Box::pin(async {
            let dir = tempfile::tempdir().unwrap();
            let host = runtime(dir.path());
            fs::create_dir(dir.path().join("other")).unwrap();
            mock::serve(
                host.services().config_dir(),
                vec![Reply::text("answer"), Reply::text("Title")],
            )
            .await;
            let session = host.start(Resume::No, selection()).await.unwrap();
            let id = session.id().to_owned();
            let (mut driver, handle, mut events) = session::spawn(session);
            assert!(matches!(
                host.resume(id.clone()).await,
                Err(StartError::Locked { id: locked }) if locked == id
            ));
            assert!(matches!(
                host.resume("missing".into()).await,
                Err(StartError::NotFound { id }) if id == "missing"
            ));
            ask(&handle, &mut events, "question", "answer").await;
            assert_eq!(driver.stop().await.unwrap(), Finish::default());
            let other = Runtime::from_services(
                dir.path().join("other"),
                host.state().to_owned(),
                host.services().clone(),
            );
            assert!(matches!(
                other.resume(id.clone()).await,
                Err(StartError::DifferentDirectory { cwd, id: original })
                    if cwd == host.cwd() && original == id
            ));
            let launch = host.resume(id.clone()).await.unwrap();
            assert!(matches!(
                other.open(launch.settings, Current::default(), launch.source).await,
                Err(StartError::DifferentDirectory { cwd, .. }) if cwd == host.cwd()
            ));
            let separate = Runtime::from_services(
                host.cwd().to_owned(),
                dir.path().join("elsewhere"),
                host.services().clone(),
            );
            let launch = host.resume(id.clone()).await.unwrap();
            assert!(matches!(
                separate.open(launch.settings, Current::default(), launch.source).await,
                Err(StartError::Configuration(reason)) if reason.contains("different project")
            ));
            let mut reopened = host
                .start(Resume::Session(id.clone()), Selection::default())
                .await
                .unwrap();
            assert_eq!(reopened.id(), id);
            assert_eq!(reopened.finish().await, Finish::default());
            host.services().drain().await;
        }),
    )
    .await
    .unwrap();
}

#[tokio::test]
async fn sandbox_preparation_refuses_the_hosts_credential_directory() {
    let dir = tempfile::tempdir().unwrap();
    let host = runtime(dir.path());
    mock::serve(host.services().config_dir(), vec![]).await;
    let launch = host
        .select(Resume::No, selection(), None)
        .await
        .unwrap()
        .unwrap();
    let protected = Runtime::from_services(
        host.services().config_dir().to_owned(),
        host.state().to_owned(),
        host.services().clone(),
    );
    let mut jailed = Current::default();
    jailed.effective.permissions.sandbox.enabled = true;
    let reason = if cfg!(target_os = "linux") {
        "credential directory"
    } else {
        "needs Linux"
    };
    assert!(matches!(
        protected.prepare(launch.settings, jailed.into()).await,
        Err(StartError::Configuration(error)) if error.contains(reason)
    ));
}

#[tokio::test]
async fn temporary_runs_inherit_the_last_choice_but_do_not_overwrite_it() {
    let dir = tempfile::tempdir().unwrap();
    let permanent = dir.path().join("state");
    let saved = Choice {
        provider: "chatgpt".into(),
        model: "old".into(),
        effort: Some(provider::PERSISTENT.into()),
    };
    choice::save(&permanent, &saved).unwrap();
    let temporary = dir.path().join("temporary");
    let runtime = Runtime::new(
        dir.path().into(),
        dir.path().join("config"),
        permanent.clone(),
        env!("CARGO_BIN_EXE_bart").into(),
    )
    .with_temporary_state(Some(&temporary));
    let launch = runtime
        .select(Resume::No, Selection::default(), None)
        .await
        .unwrap();
    assert_eq!(launch.unwrap().settings.choice(), saved);
    let changed = runtime
        .select(
            Resume::No,
            Selection {
                model: Some("new".into()),
                ..Selection::default()
            },
            None,
        )
        .await
        .unwrap();
    let changed = changed.unwrap().settings;
    assert_eq!(changed.reasoning_effort, None);
    choice::remember(runtime.state(), &changed).await.unwrap();
    assert_eq!(choice::load(&temporary).unwrap(), Some(changed.choice()));
    assert_eq!(choice::load(&permanent).unwrap(), Some(saved));
}
