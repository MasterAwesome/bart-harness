use super::*;

#[tokio::test]
async fn ending_a_session_stops_jobs_python_and_mcp_even_with_a_shared_context() {
    use crate::provider::mock::{Reply, serve};
    use crate::tool::test_support::wait_until_dead;
    let dir = TempDir::new("agent-job-lifecycle");
    let (provider, _) = serve(dir.path(), vec![
            Reply::python("a", &json!({ "code": "import os\nprint(os.getpid())\nbg_run([\"bash\", \"-c\", 'echo $$ > child; printf READY; sleep 300'])" })),
            Reply::text("started"),
        ]).await;
    let mut session = session_on(provider, dir.path());
    let context = Arc::clone(&session.context);
    let config = crate::mcp::Config::parse(
        &json!({"mcpServers":{"fx":{
            "command":"python3", "args":["-c", include_str!("../../mcp/fixtures/server.py")]
        }}})
        .to_string(),
    )
    .unwrap();
    let mcp = crate::mcp::Registry::start(
        &config,
        crate::tool::test_support::place(dir.path(), crate::tool::Confinement::Unrestricted),
        &Client::new(),
        &Services::new(dir.path().join("auth.json")),
    );
    context
        .reconfine(Confinement::Unrestricted, || Arc::clone(&mcp))
        .await
        .1
        .unwrap();
    let grandchild = mcp
        .call("fx", "spawn", serde_json::Map::new())
        .await
        .unwrap()
        .result
        .unwrap();
    turn(&mut session, "start").await;
    let python = session
        .journal()
        .history()
        .iter()
        .find_map(|message| match message {
            Message::ToolResult(result) => result.output.lines().next().map(str::to_owned),
            _ => None,
        })
        .unwrap();
    tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            let id = context.live.jobs()[0].id;
            if context.live.snapshot(id).unwrap().output.ends_with("READY") {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .unwrap();
    let child = std::fs::read_to_string(dir.path().join("child")).unwrap();
    assert_eq!(session.finish().await, Default::default());
    drop(session);
    wait_until_dead(python.trim()).await;
    wait_until_dead(child.trim()).await;
    assert!(!context.jobs.any());
    wait_until_dead(grandchild.as_str().unwrap()).await;
    assert!(
        context
            .mcp()
            .call("fx", "echo", serde_json::Map::new())
            .await
            .is_err()
    );
    context.stop();
    assert!(mcp.is_empty());
}

#[cfg(target_os = "linux")]
#[tokio::test]
#[ignore = "needs a systemd user session and bubblewrap"]
async fn entering_the_jail_keeps_the_configured_mcp_servers() {
    let dir = TempDir::new("jail-keeps-mcp");
    let config = dir.path().join("config");
    std::fs::create_dir(&config).unwrap();
    std::fs::write(
        crate::mcp::path(&config),
        json!({ "mcpServers": { "fx": { "command": "python3", "args": ["-c", include_str!("../../mcp/fixtures/server.py")] } } })
            .to_string(),
    )
    .unwrap();
    let project = dir.path().join("project");
    std::fs::create_dir(&project).unwrap();
    let mut session = session_in(
        Provider::named("chatgpt", &config).unwrap(),
        &project,
        &config,
    );
    session
        .prefer(&Change::Sandbox(true), |_: Event<'_>| {})
        .await
        .unwrap();
    assert!(session.context.confinement().jailed());
    assert_eq!(session.context.mcp().names(), ["fx"]);
}

fn assert_job_wire(protocol: crate::provider::HttpProtocol, request: &serde_json::Value) {
    use crate::provider::HttpProtocol;
    let (tool, batch, user) = match protocol {
        HttpProtocol::Chat => {
            let messages = request["messages"].as_array().unwrap();
            let tail = &messages[messages.len() - 3..];
            (&tail[0], &tail[1]["content"], &tail[2]["content"])
        }
        HttpProtocol::Responses => {
            let messages = request["input"].as_array().unwrap();
            let tail = &messages[messages.len() - 3..];
            (
                &tail[0],
                &tail[1]["content"][0]["text"],
                &tail[2]["content"][0]["text"],
            )
        }
        HttpProtocol::Messages => {
            let blocks = &request["messages"].as_array().unwrap().last().unwrap()["content"];
            (&blocks[0], &blocks[1]["text"], &blocks[2]["text"])
        }
        HttpProtocol::Gemini => {
            let contents = request["contents"].as_array().unwrap();
            let tail = &contents[contents.len() - 2..];
            assert_eq!(tail[0]["parts"].as_array().unwrap().len(), 1);
            (
                &tail[0]["parts"][0]["functionResponse"],
                &tail[1]["parts"][0]["text"],
                &tail[1]["parts"][1]["text"],
            )
        }
    };
    assert!(
        tool.to_string().contains("job-started"),
        "{protocol:?}: {tool}"
    );
    let text = batch.as_str().unwrap();
    assert!(
        text.contains("first-match") && text.contains("end-one") && text.contains("end-two"),
        "{protocol:?}: {text}"
    );
    assert!(!text.contains("child processes still run"));
    assert_eq!(
        text.lines().filter(|line| *line == "first-match").count(),
        1
    );
    assert_eq!(user, "user-followup");
}

#[tokio::test]
async fn providers_receive_one_job_input_after_the_tool_results_before_the_user() {
    use crate::provider::{Custom, HttpProtocol, mock::serve};
    for protocol in [
        HttpProtocol::Chat,
        HttpProtocol::Responses,
        HttpProtocol::Messages,
        HttpProtocol::Gemini,
    ] {
        let dir = TempDir::new("job-protocols");
        let (mock, requests) = serve(dir.path(), vec![protocol_reply(protocol, "Done")]).await;
        let provider = Provider::custom(
            "mock",
            &Custom {
                protocol,
                url: mock.endpoint().unwrap().to_string(),
                key: false,
            },
        )
        .unwrap();
        let mut session = session_on(provider, dir.path());
        let parent = python(&session, "b = bg_run(['bash', '-c', '(while [ ! -f release ]; do sleep .01; done; echo end-two) &'])").await;
        assert!(!parent.is_error(), "{}", parent.text);
        tokio::time::timeout(Duration::from_secs(5), session.jobs().wake_ready())
            .await
            .unwrap();
        std::fs::write(dir.path().join("release"), "").unwrap();
        let jobs = python(
            &session,
            r"
script = 'echo first-$(echo match); for x in 1 2 3 4 5 6 7 8 9; do echo $x; done; echo end-one'
a = bg_run(['sh', '-c', script], notify='first-')",
        )
        .await;
        assert!(!jobs.is_error(), "{}", jobs.text);
        assert_eq!(session.jobs().settled().await, tool::Cleanup::Settled);
        session
            .journal
            .append(vec![
                Message::User("start".into()),
                assistant(
                    "mock",
                    vec![Part {
                        content: Content::ToolCall(call(
                            "launch",
                            "python",
                            json!({"code":"launch"}),
                        )),
                        replay: None,
                    }],
                ),
                tool_result("launch", "job-started", [parent.jobs, jobs.jobs].concat()),
            ])
            .await;
        let mut events = Vec::new();
        session
            .turn("user-followup".to_owned().into(), |event: Event<'_>| {
                if let Event::Notification(note) = event {
                    events.push(note.kind.clone());
                }
            })
            .await
            .unwrap();
        assert_eq!(events.len(), 4);
        assert!(
            events
                .iter()
                .any(|e| matches!(e, NotificationKind::JobCommandExited { .. }))
        );
        assert!(
            events
                .iter()
                .any(|e| matches!(e, NotificationKind::JobMatched { .. }))
        );
        assert!(!session.jobs().has_notifications());
        let requests = requests.lock().unwrap();
        let request = &requests[0];
        assert_job_wire(protocol, request);
    }
}

async fn session_releasing_job_on_first_request(
    dir: &Path,
    protocol: crate::provider::HttpProtocol,
    responses: Vec<crate::provider::mock::Reply>,
) -> (Session, Arc<std::sync::Mutex<Vec<serde_json::Value>>>) {
    use crate::provider::{Custom, mock::serve_with};
    let release = dir.join("release");
    let jobs = Arc::new(std::sync::OnceLock::<Arc<tool::Jobs>>::new());
    let hook = Arc::clone(&jobs);
    let (server, requests) = serve_with(dir, responses, move |index| {
        let hook = Arc::clone(&hook);
        let release = release.clone();
        async move {
            if index == Some(0) {
                std::fs::write(release, "").unwrap();
                tokio::time::timeout(Duration::from_secs(5), hook.get().unwrap().wake_ready())
                    .await
                    .unwrap();
            }
        }
    })
    .await;
    let custom = Custom {
        protocol,
        url: server.endpoint().unwrap().to_string(),
        key: false,
    };
    let session = session_on(Provider::custom("mock", &custom).unwrap(), dir);
    assert!(jobs.set(session.jobs()).is_ok());
    (session, requests)
}

#[tokio::test]
async fn watcher_joins_the_followup_after_all_tools_and_before_steering() {
    use crate::provider::{HttpProtocol, mock::Reply};
    let dir = TempDir::new("watcher-followup");
    let (mut session, requests) = session_releasing_job_on_first_request(
        dir.path(),
        HttpProtocol::Chat,
        vec![
            Reply::python_calls([("one", json!({"code":"1"})), ("two", json!({"code":"2"}))]),
            Reply::text("Ready."),
            Reply::text("Stopped."),
        ],
    )
    .await;
    let started = python(&session, r"w = bg_run(['sh', '-c', 'while [ ! -f release ]; do sleep .01; done; echo LISTENING_1; echo LISTENING_2; sleep 30'], notify='LISTENING')").await;
    assert!(!started.is_error(), "{}", started.text);
    assert!(!session.jobs().has_notifications());
    let inbox = session.inbox();
    let mut events = vec![];
    session
        .turn("start".to_owned().into(), |event: Event<'_>| match event {
            Event::ToolStarted { call, .. } if call.id == "one" => {
                inbox.push("check port".to_owned().into()).unwrap();
            }
            Event::ToolFinished { .. } => events.push("result"),
            Event::Notification(_) => events.push("notice"),
            Event::Steered(_) => events.push("steer"),
            _ => (),
        })
        .await
        .unwrap();
    assert_eq!(events, ["result", "result", "notice", "steer"]);
    assert!(!session.jobs().has_notifications());
    session.jobs().stop_all();
    assert_eq!(session.jobs().settled().await, tool::Cleanup::Settled);
    session.wake(|_: Event<'_>| {}).await.unwrap();
    let requests = requests.lock().unwrap();
    let [_, followup, wake] = requests.as_slice() else {
        panic!("unexpected requests")
    };
    let inputs = user_messages(followup);
    assert_eq!(inputs.len(), 3);
    assert!(inputs[1].contains("LISTENING_1") && !inputs[1].contains("LISTENING_2"));
    assert_eq!(inputs[2], "check port");
    let messages = followup["messages"].as_array().unwrap();
    let last = &messages[messages.len() - 4..];
    assert_eq!(last[0]["tool_call_id"], "one");
    assert_eq!(last[1]["tool_call_id"], "two");
    assert_eq!(user_messages(wake).len(), 4);
}

async fn assert_in_flight_job_notification(reason: &str) {
    use crate::provider::HttpProtocol;
    let dir = TempDir::new("turn-in-flight-job-notification");
    let refusal = reason == "refusal";
    let mut responses = vec![messages_reply(reason, "Initial response.", 50)];
    if reason == "pause_turn" {
        responses.push(messages_reply("end_turn", "End of response.", 50));
    }
    let initial = responses.len();
    if !refusal {
        responses.push(messages_reply("end_turn", "Handled job notification.", 50));
    }
    let (mut session, seen) =
        session_releasing_job_on_first_request(dir.path(), HttpProtocol::Messages, responses).await;
    session.routing.assume(Some(model(32_000)));
    let started = python(
        &session,
        r"bg_run(['sh', '-c', 'while [ ! -e release ]; do sleep .01; done; printf IN_FLIGHT_JOB'])",
    )
    .await;
    assert!(!started.is_error(), "{}", started.text);
    let (mut responded, mut notifications) = (0, 0);
    let run = session.turn("Finish up.".to_owned().into(), |event: Event<'_>| {
        responded += usize::from(matches!(event, Event::Responded(_)));
        notifications += usize::from(matches!(event, Event::Notification(_)));
    });
    let result = tokio::time::timeout(Duration::from_secs(10), run)
        .await
        .unwrap();
    if refusal {
        assert!(matches!(result, Err(Error::Refused)), "{result:?}");
    } else {
        result.unwrap();
    }
    assert_eq!(
        (seen.lock().unwrap().len(), responded, notifications),
        (initial, initial, 0)
    );
    assert!(session.context.jobs.has_notifications());
    if refusal {
        assert!(futures_util::FutureExt::now_or_never(session.jobs_ready()).is_none());
    } else {
        session.jobs_ready().await;
        session
            .wake(|event: Event<'_>| {
                notifications += usize::from(matches!(event, Event::Notification(_)));
            })
            .await
            .unwrap();
        session
            .wake(|_: Event<'_>| panic!("stale wake"))
            .await
            .unwrap();
        let captured = seen.lock().unwrap().clone();
        assert_eq!(captured.len(), initial + 1);
        assert!(
            captured[..initial]
                .iter()
                .all(|request| !request.to_string().contains("IN_FLIGHT_JOB"))
        );
        assert_eq!(notifications, 1);
        assert!(!session.context.jobs.has_notifications());
        assert!(captured[initial].to_string().contains("IN_FLIGHT_JOB"));
        let history = session.journal().history();
        assert!(matches!(
            &history[history.len() - 2],
            Message::Notification(note) if matches!(note.kind, NotificationKind::JobFinished { .. })
        ));
        let Message::Assistant(final_reply) = history.last().unwrap() else {
            panic!()
        };
        assert!(final_reply.parts.iter().any(|part| matches!(
            &part.content,
            crate::history::Content::Text(text) if text.as_ref() == "Handled job notification."
        )));
    }
    let _ = session.finish().await;
}

#[tokio::test]
async fn jobs_arriving_during_final_reply_wait_for_a_new_turn_unless_refused() {
    for reason in ["end_turn", "pause_turn", "refusal"] {
        assert_in_flight_job_notification(reason).await;
    }
}

#[tokio::test]
async fn chat_gets_the_job_outcome_and_storage_consequences_without_internal_errors() {
    use crate::provider::mock::{Reply, serve};
    let dir = TempDir::new("chat-job-storage");
    let (provider, requests) = serve(dir.path(), vec![Reply::text("handled")]).await;
    let mut session = session_on(provider, dir.path());
    let started = python(&session, "bg_run(['sh', '-c', 'while [ ! -e release ]; do sleep .01; done; echo records=$((6*7)); exit 3'])").await;
    assert!(!started.is_error(), "{}", started.text);
    let spill = dir.path().join("spill");
    let moved = dir.path().join("moved");
    std::fs::rename(&spill, &moved).unwrap();
    std::fs::write(dir.path().join("release"), "").unwrap();
    assert_eq!(session.jobs().settled().await, tool::Cleanup::Settled);
    std::fs::rename(&moved, &spill).unwrap();
    turn(&mut session, "What happened?").await;
    session.finish().await;
    let requests = requests.lock().unwrap();
    let messages = requests[0]["messages"].as_array().unwrap();
    let notice = messages
        .iter()
        .filter_map(|m| m["content"].as_str())
        .find(|text| text.lines().any(|line| line == "records=42"))
        .unwrap();
    assert!(notice.contains(r#"exit="3""#));
    assert_eq!(notice.matches("storage location missing").count(), 1);
    assert!(notice.contains("log unavailable"));
    assert!(notice.contains("saved result unavailable"));
    for internal in ["os error", "_file.path", "saved prefix", "read(bart.jobs["] {
        assert!(!notice.contains(internal), "{notice}");
    }
}

#[tokio::test]
async fn interrupt_keeps_job_output_for_the_next_explicit_input() {
    use crate::provider::mock::{Reply, serve};
    use futures_util::FutureExt as _;
    let dir = TempDir::new("interrupt-job");
    let (provider, requests) = serve(dir.path(), vec![Reply::text("handled")]).await;
    let mut session = session_on(provider, dir.path());
    let job = python(
        &session,
        "bg_run(['sh', '-c', 'while [ ! -e release ]; do sleep .01; done; printf PAUSED_JOB'])",
    )
    .await;
    assert!(!job.is_error(), "{}", job.text);
    session.interrupt(|_: Event<'_>| {}).await;
    std::fs::write(dir.path().join("release"), "").unwrap();
    tokio::time::timeout(Duration::from_secs(5), session.jobs().wake_ready())
        .await
        .unwrap();
    assert!(session.jobs_ready().now_or_never().is_none());
    session.wake(|_: Event<'_>| {}).await.unwrap();
    assert!(requests.lock().unwrap().is_empty());
    let mut notices = Vec::new();
    session
        .turn("resume".to_owned().into(), |event: Event<'_>| {
            if let Event::Notification(note) = event {
                notices.extend(note.terminal_job());
            }
        })
        .await
        .unwrap();
    assert_eq!(notices.len(), 1);
    assert!(
        requests.lock().unwrap()[0]
            .to_string()
            .contains("PAUSED_JOB")
    );
    let job = python(&session, "bg_run(['sh', '-c', 'printf AWAKE'])").await;
    assert!(!job.is_error(), "{}", job.text);
    tokio::time::timeout(Duration::from_secs(5), session.jobs_ready())
        .await
        .unwrap();
    session.finish().await;
}

#[tokio::test]
async fn reconfine_drains_stopped_job_notifications() {
    let dir = TempDir::new("prefer-reconfine-jobs");
    let config = dir.path().join("config");
    let project = dir.path().join("project");
    std::fs::create_dir_all(&config).unwrap();
    std::fs::create_dir_all(&project).unwrap();
    let mut session = session_in(
        Provider::named("chatgpt", &config).unwrap(),
        &project,
        &config,
    );
    let started = python(&session, "bg_run(['sh', '-c', 'sleep 30'])").await;
    assert!(!started.is_error(), "{}", started.text);
    let mut notifications = 0usize;
    session
        .apply_confinement(
            Confinement::Unrestricted,
            &crate::mcp::Config::default(),
            None,
            &mut None,
            &mut |event: Event<'_>| {
                if matches!(event, Event::Notification(_)) {
                    notifications += 1;
                }
            },
        )
        .await;
    assert!(
        !session.context.jobs.has_notifications(),
        "prefer(reconfine) must drain stopped-job notifications so jobs_ready is not left armed"
    );
    assert!(
        notifications >= 2,
        "expected stopped-job and recovery notifications, got {notifications}"
    );
    let _ = session.finish().await;
}

#[tokio::test]
async fn failed_mcp_reconfinement_recovers_when_retrying_the_same_setting() {
    use futures_util::FutureExt as _;
    use tokio::io::{AsyncBufReadExt as _, AsyncReadExt as _, BufReader};

    let dir = TempDir::new("reconfine-mcp-retry");
    let config = dir.path().join("config");
    let project = dir.path().join("project");
    std::fs::create_dir_all(&config).unwrap();
    std::fs::create_dir_all(&project).unwrap();

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let held_url = format!("http://{}/mcp", listener.local_addr().unwrap());
    let old_config =
        crate::mcp::Config::parse(&json!({"mcpServers": {"fx": {"url": held_url}}}).to_string())
            .unwrap();
    let services = Services::new(config.join("auth.json"));
    let client = reqwest::Client::new();
    let old_registry = crate::mcp::Registry::start(
        &old_config,
        crate::tool::test_support::place(&project, Confinement::Unrestricted),
        &client,
        &services,
    );

    let (stream, _) = tokio::time::timeout(Duration::from_secs(5), listener.accept())
        .await
        .unwrap()
        .unwrap();
    let mut socket = BufReader::new(stream);
    let mut length = 0usize;
    loop {
        let mut line = String::new();
        assert_ne!(socket.read_line(&mut line).await.unwrap(), 0);
        if line == "\r\n" {
            break;
        }
        if let Some(value) = line.to_ascii_lowercase().strip_prefix("content-length:") {
            length = value.trim().parse().unwrap();
        }
    }
    let mut body = vec![0; length];
    socket.read_exact(&mut body).await.unwrap();

    let marker = dir.path().join("replacement-started");
    let fixture = include_str!("../../mcp/fixtures/server.py");
    let script = format!(
        "with open({:?}, 'a') as marker: marker.write('started')\n{fixture}",
        marker.to_str().unwrap()
    );
    let next_config =
        json!({"mcpServers": {"fx": {"command": "python3", "args": ["-c", script]}}}).to_string();
    std::fs::write(crate::mcp::path(&config), next_config).unwrap();

    // Attach the held registry under a distinct confinement so Change::Sandbox(false)
    // transitions confinement to Unrestricted portably (without requiring bwrap).
    let initial = Confinement::Jailed(crate::confinement::Network::On);
    let context = Context::new(
        project.clone(),
        crate::tool::test_support::place(&project, initial).executable,
        dir.path().join("output"),
        10_000,
        initial,
        old_registry,
    )
    .unwrap();
    let mut preferences = Current::default();
    preferences.effective.permissions.sandbox.enabled = true;
    preferences.saved.permissions.sandbox.enabled = true;
    let mut session = Session::new_ephemeral(
        client,
        services,
        Settings {
            provider: Provider::named("chatgpt", &config).unwrap(),
            model: "fixture".into(),
            reasoning_effort: None,
        },
        preferences,
        context,
        "reconfine-retry".into(),
    );

    let warning = session
        .prefer(&Change::Sandbox(false), |_: Event<'_>| {})
        .await
        .unwrap();
    assert!(
        warning
            .as_deref()
            .is_some_and(|w| w.contains("shutdown unconfirmed")),
        "expected unconfirmed shutdown warning, got {warning:?}"
    );
    assert!(
        !marker.exists(),
        "replacement MCP server must not start while old shutdown is unconfirmed"
    );
    assert!(
        session
            .tool_context()
            .mcp()
            .close()
            .now_or_never()
            .is_none()
    );
    assert_eq!(
        session.tool_context().confinement(),
        Confinement::Unrestricted
    );

    drop(socket);
    let warning = session
        .prefer(&Change::Sandbox(false), |_: Event<'_>| {})
        .await
        .unwrap();
    assert!(
        warning.is_none(),
        "unexpected warning on retry: {warning:?}"
    );
    assert_eq!(
        session.tool_context().confinement(),
        Confinement::Unrestricted
    );
    for change in [
        None,
        Some(Change::Sandbox(false)),
        Some(Change::Approval(Mode::Manual)),
    ] {
        if let Some(change) = change {
            let warning = session.prefer(&change, |_: Event<'_>| {}).await.unwrap();
            assert!(warning.is_none(), "{warning:?}");
        }
        let registry = session.tool_context().mcp();
        let tools = tokio::time::timeout(Duration::from_secs(10), registry.find(Some("fx"), None))
            .await
            .unwrap()
            .unwrap();
        assert!(tools.contains("echo"), "{tools}");
        assert_eq!(std::fs::read_to_string(&marker).unwrap(), "started");
    }

    assert_eq!(session.finish().await, Default::default());
}

#[tokio::test]
async fn finish_preserves_both_mcp_and_job_cleanup_errors() {
    use tokio::io::{AsyncBufReadExt as _, AsyncReadExt as _, BufReader};

    let dir = TempDir::new("finish-both-cleanup-errors");
    let config = dir.path().join("config");
    let project = dir.path().join("project");
    std::fs::create_dir_all(&config).unwrap();
    std::fs::create_dir_all(&project).unwrap();

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let held_url = format!("http://{}/mcp", listener.local_addr().unwrap());
    let mcp_config =
        crate::mcp::Config::parse(&json!({"mcpServers": {"fx": {"url": held_url}}}).to_string())
            .unwrap();
    let services = Services::new(config.join("auth.json"));
    let client = reqwest::Client::new();
    let registry = crate::mcp::Registry::start(
        &mcp_config,
        crate::tool::test_support::place(&project, Confinement::Unrestricted),
        &client,
        &services,
    );
    let (stream, _) = tokio::time::timeout(Duration::from_secs(5), listener.accept())
        .await
        .unwrap()
        .unwrap();
    let mut socket = BufReader::new(stream);
    let mut length = 0usize;
    loop {
        let mut line = String::new();
        assert_ne!(socket.read_line(&mut line).await.unwrap(), 0);
        if line == "\r\n" {
            break;
        }
        if let Some(value) = line.to_ascii_lowercase().strip_prefix("content-length:") {
            length = value.trim().parse().unwrap();
        }
    }
    let mut body = vec![0; length];
    socket.read_exact(&mut body).await.unwrap();

    let context = Context::new(
        project.clone(),
        crate::tool::test_support::place(&project, Confinement::Unrestricted).executable,
        dir.path().join("output"),
        10_000,
        Confinement::Unrestricted,
        registry,
    )
    .unwrap();
    let mut session = Session::new_ephemeral(
        client,
        services,
        Settings {
            provider: Provider::named("chatgpt", &config).unwrap(),
            model: "fixture".into(),
            reasoning_effort: None,
        },
        Current::default(),
        context,
        "both-cleanup-errors".into(),
    );
    let hold = session.jobs().hold_for_test();
    tokio::time::pause();
    let finish = session.finish().await;
    let error = finish
        .cleanup_error
        .expect("both MCP and job cleanup failures must be reported");
    assert!(error.contains("shutdown unconfirmed"), "{error}");
    assert!(
        error.contains(crate::tool::Cleanup::Unconfirmed.notice()),
        "{error}"
    );
    drop(hold);
    drop(socket);
}
