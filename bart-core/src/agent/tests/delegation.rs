use super::*;

#[tokio::test]
async fn subagents_select_providers_and_models_and_use_their_own_effort_defaults() {
    use crate::provider::{
        Custom, HttpProtocol,
        mock::{Reply, serve_catalog},
    };
    let dir = TempDir::new("subagent-routing");
    let reply = json!({"type":"message", "id":"msg", "role":"assistant", "status":"completed", "content":[{"type":"output_text", "text":"done"}]});
    let (primary, same, _, _) = serve_catalog(
        dir.path(),
        vec![responses_reply("a", &reply)],
        json!({"data":[{"id":"a", "context_window":64000, "service_tiers":["flex"], "reasoning":{"default_effort":"low"}}]}),
    ).await;
    let provider = Provider::custom(
        "primary",
        &Custom {
            protocol: HttpProtocol::Responses,
            url: primary.endpoint().unwrap().to_string(),
            key: false,
        },
    )
    .unwrap();
    let (_, other, _, _) = serve_catalog(
        dir.path(),
        vec![
            Reply::text("done"),
            Reply::text("done"),
            Reply::text("done"),
        ],
        json!({"data":[
            {"id":"b", "display_name":"Fixture B", "context_window":64000, "reasoning":{"default_effort":"medium", "supported_efforts":["low","medium"]}},
            {"id":"c", "context_window":64000, "reasoning":{"supported_efforts":[]}}
        ]}),
    )
    .await;
    let settings = Settings {
        provider,
        model: "a".into(),
        reasoning_effort: Some("high".into()),
    };
    let mut preferences = Current::default();
    preferences.effective.service_tier = Some("flex".into());
    let mut root = delegation_runtime(&dir)
        .open(settings, preferences, SessionSource::New)
        .await
        .unwrap();
    let invalid = python(&root, "subagents.create('first', provider='missing')").await;
    assert!(invalid.is_error() && invalid.text.contains("no provider named"));
    let catalog = python(
        &root,
        "catalog = subagents.models()
assert catalog['primary'] == {'a': None}
assert catalog['mock'] == {'b': ['low', 'medium'], 'c': None}
assert subagents.models('fixture') == {'mock': {'b': ['low', 'medium']}}
assert subagents.models('MOCK') == {'mock': catalog['mock']}
assert subagents.models('B')['mock'] == {'b': ['low', 'medium']}
assert subagents.models('no-such-model') == {}",
    )
    .await;
    assert!(!catalog.is_error(), "{}", catalog.text);
    for code in [
        "a = subagents.create('first')\na.ask('check')\nassert (a.provider, a.model, a.effort) == ('primary', 'a', None)",
        "b = subagents.create('second', provider='mock', model='b')\nb.ask('check')\nassert subagents.get('second').provider == 'mock'",
        "c = subagents.oneoff('third', 'check', provider='mock', model='b', effort='low')\nassert c.effort == 'low'",
        "d = subagents.oneoff('fourth', 'check', provider='mock', model='c', effort=catalog['mock']['c'])",
    ] {
        let output = python(&root, code).await;
        assert!(!output.is_error(), "{}", output.text);
        tokio::time::timeout(Duration::from_secs(10), root.jobs_ready())
            .await
            .unwrap();
        root.report_jobs(&mut |_: Event<'_>| {}).await;
        let Some(Message::Notification(note)) = root.journal().history().last() else {
            panic!()
        };
        assert!(note.text.contains("done"), "{note:?}");
    }
    assert_eq!(root.finish().await, Finish::default());
    let same = same.lock().unwrap();
    assert_eq!(same[0]["reasoning"]["effort"], "low");
    assert_eq!(same[0]["service_tier"], "flex");
    let other = other.lock().unwrap();
    assert_eq!(other[0]["model"], "b");
    assert_eq!(other[0]["reasoning_effort"], "medium");
    assert_eq!(other[1]["reasoning_effort"], "low");
    assert_eq!(other[2]["model"], "c");
    assert!(other[2].get("reasoning_effort").is_none());
}

#[tokio::test]
async fn subagents_python_lifecycle_and_notifications() {
    use crate::provider::mock::{self, Reply};
    let dir = TempDir::new("subagents");
    let runtime = delegation_runtime(&dir);
    let (provider, requests) = mock::serve(
        dir.path(),
        vec![
            Reply::python(
                "child",
                &json!({"code":"n = 42\nsubagents.create('nested')"}),
            ),
            Reply::text("checked <one>"),
            Reply::text("root received it"),
            Reply::python("again", &json!({"code":"print(n)"})),
            Reply::text("second"),
            Reply::text("one-off"),
            Reply::text("done"),
        ],
    )
    .await;
    let settings = Settings {
        provider,
        model: "m".into(),
        reasoning_effort: None,
    };
    let mut root = runtime
        .open(settings.clone(), Current::default(), SessionSource::New)
        .await
        .unwrap();
    let output = python(
        &root,
        "n = 99\na = subagents.create('check')\nassert a.status == 'idle'\nprint(a.ask('/swarm literal prompt'))",
    )
    .await;
    assert_eq!(output.text, "1");
    tokio::time::timeout(Duration::from_secs(10), root.jobs_ready())
        .await
        .unwrap();
    let mut notes = vec![];
    root.wake(|event: Event<'_>| {
        if let Event::Notification(note) = event {
            notes.push(note.clone());
        }
    })
    .await
    .unwrap();
    assert_eq!(notes.len(), 1);
    assert!(
        matches!(
            &notes[0].kind,
            NotificationKind::AgentEvent {
                task_id: 1,
                woke: true,
                state: crate::history::AgentOutcome::Completed,
                ..
            }
        ),
        "{notes:?}"
    );
    assert!(notes[0].text.contains("checked &lt;one&gt;"), "{notes:?}");
    root.wake(|_: Event<'_>| panic!("duplicate wake"))
        .await
        .unwrap();
    let agents = root.context.agents().unwrap();
    let info = agents.get("check").unwrap();
    let (history, _) = agents
        .inspect(&info, None, supervisor::InspectionScope::Full)
        .unwrap();
    let output = python(
        &root,
        "assert n == 99 and a.status == 'idle'\nprint(a.ask('second'))",
    )
    .await;
    assert_eq!(output.text, "2");
    tokio::time::timeout(Duration::from_secs(10), root.jobs().wake_ready())
        .await
        .unwrap();
    assert!(root.jobs().take_notifications()[0].text.contains("second"));
    let (extended, _) = agents
        .inspect(&info, Some(history), supervisor::InspectionScope::Full)
        .unwrap();
    let (full, _) = agents
        .inspect(&info, None, supervisor::InspectionScope::Full)
        .unwrap();
    assert_eq!(extended.entries().count(), full.entries().count());
    check_oneoff(&mut root, &runtime).await;
    check_agent_resume(root, &runtime, settings).await;
    let requests = requests.lock().unwrap();
    assert_eq!(requests.len(), 7);
    assert_eq!(user_messages(&requests[0]), ["/swarm literal prompt"]);
    assert!(requests[6]["messages"].to_string().contains("one-off"));
    for index in [0, 3, 5] {
        let instructions = requests[index]["messages"][0]["content"].as_str().unwrap();
        assert!(!instructions.contains("## Subagents"));
        let tools = requests[index]["tools"].to_string();
        assert!(!tools.contains("class subagents"));
        assert!(tools.contains("def wait(self"));
        assert!(!tools.contains("resume_on"));
    }
    assert!(requests[1]["messages"].to_string().contains("NameError"));
    assert!(
        requests[2]["messages"]
            .to_string()
            .contains("checked &lt;one&gt;")
    );
    assert!(requests[4]["messages"].to_string().contains("42"));
}

#[tokio::test]
async fn concurrent_subagent_creation_only_keeps_registered_directories() {
    let dir = TempDir::new("agent-admission");
    let runtime = delegation_runtime(&dir);
    let (provider, _) = crate::provider::mock::serve(dir.path(), Vec::new()).await;
    let settings = Settings {
        provider,
        model: "m".into(),
        reasoning_effort: None,
    };
    let mut root = runtime
        .open(settings.clone(), Current::default(), SessionSource::New)
        .await
        .unwrap();
    let id = root.id().to_owned();
    let agents = root.context.agents().unwrap();
    let create = |name: String| agents.create(name, None, supervisor::AgentRoute::default(), None);
    let (left, right) = tokio::join!(create("same".into()), create("same".into()));
    assert_ne!(left.is_ok(), right.is_ok());
    futures_util::future::try_join_all((0..12).map(|n| create(format!("worker-{n}"))))
        .await
        .unwrap();
    assert_eq!(agents.list().len(), 13);
    let row = supervisor::AgentRow::Agent(agents.get("worker-6").unwrap());
    let (neighbors, _, total) = agents.agent_rows(Some(&row), 1);
    assert_eq!(total, 13);
    assert_eq!(
        neighbors
            .iter()
            .filter_map(|a| match a {
                supervisor::AgentRow::Agent(info) => Some(info.name.as_str()),
                supervisor::AgentRow::Board { .. } => None,
            })
            .collect::<Vec<_>>(),
        ["worker-5", "worker-6", "worker-7"]
    );
    let output = python(
        &root,
        "page = subagents.list(limit=3)
assert [a.name for a in page] == ['same', 'worker-0', 'worker-1']
assert [a.name for a in subagents.list(after=page[-1].name, limit=2)] == ['worker-10', 'worker-11']
assert len(subagents.list()) == 13 and not subagents.list(limit=0)",
    )
    .await;
    assert!(!output.is_error(), "{}", output.text);
    assert_eq!(root.finish().await, Finish::default());
    drop(root);
    let record = runtime.sessions().resume(&id).unwrap();
    let mut root = runtime
        .open(
            settings,
            Current::default(),
            SessionSource::Resume(Box::new(record)),
        )
        .await
        .unwrap();
    let agents = root.context.agents().unwrap();
    let roster = agents.list();
    assert_eq!(roster.len(), 13);
    let dirs = runtime.sessions().dir(&id).join("agents");
    assert_eq!(std::fs::read_dir(&dirs).unwrap().count(), roster.len());
    let workspace_file = dir.path().join("work");
    std::fs::write(&workspace_file, "keep").unwrap();
    for info in &roster {
        let private = dirs.join(&info.generation);
        std::os::unix::fs::symlink(dir.path(), private.join("link")).unwrap();
    }
    futures_util::future::try_join_all(
        roster
            .iter()
            .map(|info| agents.close(&info.name, &info.generation)),
    )
    .await
    .unwrap();
    assert!(agents.list().is_empty());
    assert_eq!(std::fs::read_dir(&dirs).unwrap().count(), 0);
    assert_eq!(std::fs::read_to_string(workspace_file).unwrap(), "keep");
    assert_eq!(root.finish().await, Finish::default());
}

async fn completed_oneoff(runtime: &crate::Runtime, reply: &str) -> (Session, String) {
    use crate::provider::mock::{self, Reply};
    let (provider, _) = mock::serve(runtime.cwd(), vec![Reply::text(reply)]).await;
    let settings = Settings {
        provider,
        model: "m".into(),
        reasoning_effort: None,
    };
    let root = runtime
        .open(settings, Current::default(), SessionSource::New)
        .await
        .unwrap();
    let output = python(&root, "subagents.oneoff('review', 'inspect')").await;
    assert!(!output.is_error(), "{}", output.text);
    tokio::time::timeout(Duration::from_secs(10), root.jobs().wake_ready())
        .await
        .unwrap();
    let generation = root
        .context
        .agents()
        .unwrap()
        .get("review")
        .unwrap()
        .generation;
    (root, generation)
}

#[tokio::test]
async fn sandbox_change_delivers_and_closes_completed_oneoff() {
    let dir = TempDir::new("oneoff-reconfine");
    let runtime = delegation_runtime(&dir);
    let (mut root, generation) = completed_oneoff(&runtime, "review complete").await;
    let path = runtime
        .sessions()
        .dir(root.id())
        .join("agents")
        .join(generation);
    let jailed = Confinement::Jailed(crate::confinement::Network::On);
    let (_, restart) = root
        .context
        .reconfine(jailed, || {
            crate::mcp::Registry::start(
                &crate::mcp::Config::default(),
                root.context.place(),
                &root.routing.client,
                runtime.services(),
            )
        })
        .await;
    restart.unwrap();
    root.prefer(&Change::Sandbox(false), |_: Event<'_>| {})
        .await
        .unwrap();
    assert!(
        root.journal()
            .history()
            .iter()
            .any(|message| matches!(message,
                Message::Notification(note) if note.text.contains("review complete")
            ))
    );
    assert!(root.context.agents().unwrap().list().is_empty());
    assert!(!path.exists());
    assert_eq!(root.finish().await, Finish::default());
}

#[tokio::test]
async fn oneoff_reports_cleanup_failure_and_allows_close_after_resume() {
    for on_exit in [false, true] {
        Box::pin(check_failed_close(on_exit)).await;
    }
}

async fn check_failed_close(on_exit: bool) {
    let dir = TempDir::new("retained-oneoff");
    let runtime = delegation_runtime(&dir);
    let (mut root, generation) = completed_oneoff(&runtime, &"x".repeat(8192)).await;
    let settings = root.settings().clone();
    let id = root.id().to_owned();
    let path = runtime.sessions().dir(&id).join("agents").join(&generation);
    let held = runtime.sessions().open_nested(&path).unwrap();
    if !on_exit {
        root.report_jobs(&mut |_: Event<'_>| {}).await;
        tokio::time::timeout(Duration::from_secs(10), root.jobs().wake_ready())
            .await
            .unwrap();
        root.report_jobs(&mut |_: Event<'_>| {}).await;
    }
    assert_eq!(root.finish().await, Finish::default());
    drop(root);
    let record = runtime.sessions().resume(&id).unwrap();
    let [
        ..,
        Message::Notification(reply),
        Message::Notification(error),
    ] = record.conversation.history()
    else {
        panic!("expected the result followed by the cleanup error")
    };
    assert!(reply.text.contains(&"x".repeat(8192)));
    assert!(
        error.text.contains("close") && error.text.contains("review"),
        "{error:?}"
    );
    let mut resumed = runtime
        .open(
            settings,
            Current::default(),
            SessionSource::Resume(Box::new(record)),
        )
        .await
        .unwrap();
    let agents = resumed.context.agents().unwrap();
    let info = agents.get("review").unwrap();
    assert_eq!(info.generation, generation);
    assert!(
        agents
            .inspect(&info, None, supervisor::InspectionScope::Full)
            .is_ok()
    );
    let output = python(&resumed, "a = subagents.get('review')\na.close()").await;
    assert!(output.is_error() && path.is_dir());
    assert!(agents.ask("review", &generation, "late".into()).is_err());
    drop(held);
    let output = python(&resumed, "a.close()").await;
    assert!(!output.is_error(), "{}", output.text);
    assert!(!path.exists());
    assert_eq!(resumed.finish().await, Finish::default());
}

#[tokio::test]
async fn subagent_queues_followups_in_order_and_replies_to_each_prompt() {
    use crate::provider::mock::{Reply, serve_with};
    let dir = TempDir::new("subagent-queue");
    let started = Arc::new(tokio::sync::Notify::new());
    let release = Arc::new(tokio::sync::Notify::new());
    let (provider, requests) = serve_with(
        dir.path(),
        vec![
            Reply::text("first reply"),
            Reply::text("second reply"),
            Reply::text("third reply"),
            Reply::text("fourth reply"),
        ],
        {
            let started = started.clone();
            let release = release.clone();
            move |post| {
                let started = started.clone();
                let release = release.clone();
                async move {
                    if post == Some(0) {
                        started.notify_one();
                        release.notified().await;
                    }
                }
            }
        },
    )
    .await;
    let settings = Settings {
        provider,
        model: "m".into(),
        reasoning_effort: None,
    };
    let mut root = delegation_runtime(&dir)
        .open(settings, Current::default(), SessionSource::New)
        .await
        .unwrap();
    let limit = Duration::from_secs(10);
    let output = python(
        &root,
        "a = subagents.create('worker')\na.ask('first prompt')",
    )
    .await;
    assert!(!output.is_error(), "{}", output.text);
    tokio::time::timeout(limit, started.notified())
        .await
        .unwrap();
    let output = python(&root, "print(a.ask('second prompt'), a.ask('third prompt'))\nassert subagents.get('worker').task == 1 and a.queued == 2").await;
    assert_eq!(output.text, "2 3");
    assert_eq!(root.context.agents().unwrap().active(), 1);
    assert!(!root.jobs().has_notifications());
    release.notify_one();
    let mut notes = agent_notes(&root, 3).await;
    let agents = root.context.agents().unwrap();
    assert_eq!(agents.active(), 0);
    let output = python(
        &root,
        "assert a.status == 'idle' and a.queued == 0\nprint(a.ask('fourth prompt'))",
    )
    .await;
    assert_eq!(output.text, "4");
    notes.extend(agent_notes(&root, 1).await);
    assert_eq!(root.finish().await, Finish::default());
    let requests = requests.lock().unwrap();
    assert_eq!(requests.len(), 4);
    for (index, label) in ["first", "second", "third", "fourth"].iter().enumerate() {
        assert!(
            matches!(notes[index].kind, NotificationKind::AgentEvent { task_id, state: crate::history::AgentOutcome::Completed, .. } if task_id == (index + 1) as u64)
        );
        assert!(notes[index].text.contains(&format!("{label} reply")));
        let messages = requests[index]["messages"].as_array().unwrap();
        assert_eq!(
            messages.last().unwrap()["content"],
            format!("{label} prompt")
        );
    }
    assert!(requests[3]["messages"].to_string().contains("first reply"));
}

#[tokio::test]
async fn subagent_stop_cancels_queued_work_and_shutdown_joins_pending_approvals() {
    use crate::provider::mock::{self, Reply};
    let dir = TempDir::new("subagent-stop");
    let question = || Reply::python("child", &json!({"code":"print('child')"}));
    let (provider, _) = mock::serve(
        dir.path(),
        vec![question(), Reply::text("reused"), question(), question()],
    )
    .await;
    let settings = Settings {
        provider,
        model: "m".into(),
        reasoning_effort: None,
    };
    let mut preferences = Current::default();
    preferences.effective.permissions.approval = crate::approval::Approval::Manual;
    let mut root = delegation_runtime(&dir)
        .open(settings, preferences, SessionSource::New)
        .await
        .unwrap();
    root.interactive();
    let agents = root.context.agents().unwrap().clone();
    let approval = || async {
        loop {
            if let Some(answer) = agents.approval() {
                return answer;
            }
            agents.changed().await;
        }
    };
    let limit = Duration::from_secs(10);
    let first = agents
        .create(
            "review".into(),
            None,
            supervisor::AgentRoute::default(),
            None,
        )
        .await
        .unwrap();
    let first_task = agents
        .ask("review", &first.generation, "first".into())
        .unwrap();
    let (origin, answer) = tokio::time::timeout(limit, approval()).await.unwrap();
    assert!(origin.contains("review") && answer.prompt().contains("print('child')"));
    assert!(agents.ensure_idle().is_err());
    let observed = agents.get("review").unwrap();
    let output = python(&root, "a = subagents.get('review')\na.ask('queued')").await;
    assert!(!output.is_error(), "{}", output.text);
    assert!(agents.stop_observed(&observed).is_err());
    assert!(answer.pending());
    let output = python(&root, "a.stop()").await;
    assert!(!output.is_error(), "{}", output.text);
    let jobs = root.jobs();
    let stopped = agent_notes(&root, 2).await;
    assert!(!answer.pending());
    for (id, note) in (1..=2).zip(stopped) {
        assert!(
            matches!(note.kind, NotificationKind::AgentEvent { state: crate::history::AgentOutcome::Stopped, task_id, .. } if task_id == id)
        );
    }
    agents
        .ask("review", &first.generation, "retry".into())
        .unwrap();
    assert!(
        agents
            .stop("review", &first.generation, Some(first_task))
            .is_err()
    );
    tokio::time::timeout(limit, jobs.wake_ready())
        .await
        .unwrap();
    assert!(jobs.take_notifications()[0].text.contains("reused"));
    let output = python(&root, "b = subagents.create('other')\nb.ask('work')").await;
    assert!(!output.is_error(), "{}", output.text);
    let (_, answer) = tokio::time::timeout(limit, approval()).await.unwrap();
    let output = tokio::time::timeout(limit, python(&root, "b.ask('cancel on close')\nb.close()"))
        .await
        .unwrap();
    assert!(!output.is_error(), "{}", output.text);
    assert!(!answer.pending() && agents.get("other").is_none());
    assert!(agents.get("review").is_some());
    let notes = jobs.take_notifications();
    assert_eq!(notes.len(), 2);
    assert!(notes.iter().all(|note| matches!(
        note.kind,
        NotificationKind::AgentEvent {
            state: crate::history::AgentOutcome::Stopped,
            ..
        }
    )));
    agents
        .ask("review", &first.generation, "last".into())
        .unwrap();
    let (_, answer) = tokio::time::timeout(limit, approval()).await.unwrap();
    assert_eq!(
        tokio::time::timeout(limit, root.finish()).await.unwrap(),
        Finish::default()
    );
    assert!(!answer.pending());
    assert_eq!(agents.active(), 0);
    assert!(!jobs.has_notifications());
}

async fn check_agent_resume(mut root: Session, runtime: &crate::Runtime, settings: Settings) {
    let output = python(&root, "assert subagents.get('temp') is None\na.close()\nc = subagents.create('check')\nassert a.status == 'killed' and c.status == 'idle'\na.stop()").await;
    assert!(
        output.is_error() && output.text.contains("closed"),
        "{}",
        output.text
    );
    let generation = root
        .context
        .agents()
        .unwrap()
        .get("check")
        .unwrap()
        .generation;
    assert_eq!(root.finish().await, Finish::default());
    let id = root.id().to_owned();
    drop(root);
    let agents_dir = runtime.sessions().dir(&id).join("agents");
    let record = runtime.sessions().resume(&id).unwrap();
    let mut resumed = runtime
        .open(
            settings,
            Current::default(),
            SessionSource::Resume(Box::new(record)),
        )
        .await
        .unwrap();
    let restored = resumed.context.agents().unwrap().list();
    assert_eq!(restored.len(), 1);
    assert_eq!(restored[0].generation, generation);
    assert_eq!(std::fs::read_dir(&agents_dir).unwrap().count(), 1);
    assert_eq!(resumed.finish().await, Finish::default());
}

#[tokio::test]
async fn subagent_reports_each_turn_and_accepts_followups_while_a_build_server_runs() {
    use crate::{
        history::AgentOutcome,
        provider::mock::{Reply, serve},
        tool::test_support::wait_until_dead,
    };
    let dir = TempDir::new("subagent-build-server");
    let (provider, requests) = serve(
        dir.path(),
        vec![
            Reply::python(
                "build",
                &json!({"code":"run(['bash', '-c', 'sleep 60 & echo $! > pid'], check=True)"}),
            ),
            Reply::text("build done"),
            Reply::text("checked the build"),
        ],
    )
    .await;
    let settings = Settings {
        provider,
        model: "m".into(),
        reasoning_effort: None,
    };
    let mut root = delegation_runtime(&dir)
        .open(settings, Current::default(), SessionSource::New)
        .await
        .unwrap();
    let agents = root.context.agents().unwrap().clone();
    let jobs = root.jobs();
    let limit = Duration::from_secs(10);
    let output = python(&root, "a = subagents.create('build')\na.ask('x' * 70000)").await;
    assert!(!output.is_error(), "{}", output.text);
    let mut previous: Option<supervisor::AgentInfo> = None;
    for (id, reply) in [(1, "build done"), (2, "checked the build")] {
        if let Some(observed) = &previous {
            let settings = root.settings();
            let disable = root
                .preferences()
                .effective
                .capabilities(&settings.provider, &settings.model, None)
                .change(crate::provider::Capability::FunctionCalling, Some(false));
            root.prefer(&disable, |_: Event<'_>| {}).await.unwrap();
            agents
                .ask("build", &observed.generation, "check it".into())
                .unwrap();
            assert!(agents.stop_observed(observed).is_err());
        }
        tokio::time::timeout(limit, jobs.wake_ready())
            .await
            .unwrap();
        let notes = jobs.take_notifications();
        assert_eq!(notes.len(), 1, "{notes:?}");
        assert!(notes[0].text.contains(reply), "{notes:?}");
        assert!(
            matches!(notes[0].kind, NotificationKind::AgentEvent { task_id, state: AgentOutcome::Completed, .. } if task_id == id)
        );
        assert_eq!(agents.active(), 0);
        let info = agents.get("build").unwrap();
        assert_eq!(
            (info.status, info.task, info.jobs_running),
            (supervisor::AgentStatus::Idle, None, 1)
        );
        assert!(agents.ensure_idle().is_err());
        assert!(agents.guard_fork().is_err());
        if let Some(observed) = &previous {
            assert!(agents.stop_observed(observed).is_err());
            assert_eq!(agents.get("build").unwrap().jobs_running, 1);
            agents.stop_observed(&info).unwrap();
        }
        previous = Some(info);
    }
    let pid = std::fs::read_to_string(dir.path().join("pid")).unwrap();
    assert!(!jobs.has_notifications());
    wait_until_dead(pid.trim()).await;
    let generation = agents.get("build").unwrap().generation;
    check_close(&mut root, &generation).await;
    let requests = requests.lock().unwrap();
    assert_eq!(requests.len(), 3);
    assert!(
        requests[0]["tools"]
            .as_array()
            .is_some_and(|tools| !tools.is_empty())
    );
    assert!(requests[2]["tools"].as_array().is_none_or(Vec::is_empty));
}

#[tokio::test]
async fn oneoff_waits_for_jobs_and_stops_survivors_before_delivery() {
    use crate::{
        provider::mock::{Reply, serve},
        tool::test_support::wait_until_dead,
    };
    let dir = TempDir::new("oneoff-commands");
    let code = "build = bg_run(['bash', '-c', 'sleep 60 & echo $! > server; exit 7'])
other = bg_run(['sh', '-c', 'echo $$ > other; exec sleep 60'])
checks = bg_run(['sh', '-c', 'while [ ! -s other ] || [ ! -s server ]; do sleep .01; done; echo checked-$((6*7))'])
checks.wait()";
    let (provider, requests) = serve(
        dir.path(),
        vec![
            Reply::python("build", &json!({"code":code})),
            Reply::python(
                "again",
                &json!({"code":"assert checks.returncode == 0\nchecks.wait()"}),
            ),
            Reply::python("failed", &json!({"code":"raise ValueError(123 * 100)"})),
            Reply::text("build failed"),
        ],
    )
    .await;
    let settings = Settings {
        provider,
        model: "m".into(),
        reasoning_effort: None,
    };
    let mut root = delegation_runtime(&dir)
        .open(settings, Current::default(), SessionSource::New)
        .await
        .unwrap();
    let output = python(
        &root,
        "assert 'resume_on' not in globals()\na = subagents.oneoff('build', 'check')",
    )
    .await;
    assert!(!output.is_error(), "{}", output.text);
    tokio::time::timeout(Duration::from_secs(10), root.jobs_ready())
        .await
        .unwrap();
    for name in ["server", "other"] {
        let pid = std::fs::read_to_string(dir.path().join(name)).unwrap();
        wait_until_dead(pid.trim()).await;
    }
    root.report_jobs(&mut |_: Event<'_>| {}).await;
    let Some(Message::Notification(note)) = root.journal().history().last() else {
        panic!()
    };
    assert!(note.text.contains("build failed"), "{note:?}");
    assert!(root.context.agents().unwrap().get("build").is_none());
    assert_eq!(root.finish().await, Finish::default());
    let requests = requests.lock().unwrap();
    let first = requests[1]["messages"].to_string();
    assert!(first.contains("checked-42"), "{first}");
    assert!(requests[3]["messages"].to_string().contains("12300"));
}

#[tokio::test]
async fn subagent_stop_and_close_interrupt_suspended_assignments() {
    use crate::{
        history::AgentOutcome,
        provider::mock::{Reply, serve},
    };
    let dir = TempDir::new("subagent-suspended");
    let command = || {
        Reply::python(
            "child",
            &json!({"code":"test = bg_run(['sleep', '60'])\ntest.wait()"}),
        )
    };
    let (provider, requests) = serve(dir.path(), vec![command(), command()]).await;
    let settings = Settings {
        provider,
        model: "m".into(),
        reasoning_effort: None,
    };
    let mut root = delegation_runtime(&dir)
        .open(settings, Current::default(), SessionSource::New)
        .await
        .unwrap();
    let agents = root.context.agents().unwrap();
    for action in ["stop", "close"] {
        let info = agents
            .create(action.into(), None, supervisor::AgentRoute::default(), None)
            .await
            .unwrap();
        agents
            .ask(action, &info.generation, "start".into())
            .unwrap();
        working_on_job(agents, action).await;
        let code = format!(
            "a = subagents.get('{action}')\nassert a.jobs_running == 1\na.ask('queued')\na.{action}()"
        );
        let output = python(&root, &code).await;
        assert!(!output.is_error(), "{}", output.text);
        for note in agent_notes(&root, 2).await {
            assert!(
                matches!(
                    note.kind,
                    NotificationKind::AgentEvent {
                        state: AgentOutcome::Stopped,
                        ..
                    }
                ),
                "{note:?}"
            );
        }
        assert_eq!(agents.active(), 0);
        if action == "stop" {
            assert_eq!(agents.get(action).unwrap().jobs_running, 0);
            agents.close(action, &info.generation).await.unwrap();
        }
        assert!(agents.get(action).is_none());
    }
    assert_eq!(root.finish().await, Finish::default());
    assert_eq!(requests.lock().unwrap().len(), 2);
}

#[tokio::test]
async fn delegated_review_uses_root_authority_and_child_jobs_finish_the_same_assignment() {
    use crate::provider::mock::{Reply, serve};
    let dir = TempDir::new("delegated-review");
    let runtime = delegation_runtime(&dir);
    let mut reply = Reply::python(
        "child",
        &json!({"code":"build = bg_run(['sh', '-c', 'echo signal; while [ ! -e release ]; do sleep .01; done; echo DONE-$((21*2))'], notify='signal')\nbuild.wait()"}),
    );
    reply
        .chunks
        .push(json!({"choices":[],"usage":{"prompt_tokens":30,"completion_tokens":5}}));
    let mut final_reply = Reply::text("job processed");
    final_reply
        .chunks
        .push(json!({"choices":[],"usage":{"prompt_tokens":42,"completion_tokens":9}}));
    let (provider, requests) = serve(
        dir.path(),
        vec![
            Reply::text("ready"),
            reply,
            Reply::text(r#"{"constraint_conflict":false,"risk_level":"low","user_authorization":"high","outcome":"allow","rationale":"routine"}"#),
            final_reply,
        ],
    ).await;
    let settings = Settings {
        provider,
        model: "m".into(),
        reasoning_effort: None,
    };
    let mut root = runtime
        .open(settings, Current::default(), SessionSource::New)
        .await
        .unwrap();
    let id = root.id().to_owned();
    root.live_settings()
        .prefer(&Change::Reviewer(crate::choice::Choice {
            provider: "mock".into(),
            model: "fixture".into(),
            effort: None,
        }))
        .await
        .unwrap();
    turn(&mut root, "owner request").await;
    let agents = root.context.agents().unwrap().clone();
    agents
        .create(
            "test".into(),
            None,
            supervisor::AgentRoute::default(),
            Some("assistant assignment".into()),
        )
        .await
        .unwrap();
    let limit = Duration::from_secs(10);
    let info = working_on_job(&agents, "test").await;
    assert_eq!(info.status, supervisor::AgentStatus::Working);
    assert!(
        agents
            .ask("test", &info.generation, "follow-up".into())
            .is_err()
    );
    assert!(!root.jobs().has_notifications());
    std::fs::write(dir.path().join("release"), "").unwrap();
    tokio::time::timeout(limit, root.jobs_ready())
        .await
        .unwrap();
    assert_eq!(root.wake_cause(), crate::session::Cause::Agent);
    root.report_jobs(&mut |_: Event<'_>| {}).await;
    let Some(Message::Notification(note)) = root.journal().history().last() else {
        panic!()
    };
    assert!(note.text.contains("job processed"), "{note:?}");
    assert!(matches!(
        note.kind,
        NotificationKind::AgentEvent {
            task_id: 1,
            woke: false,
            oneoff: true,
            ..
        }
    ));
    assert_eq!(root.accounting().usage.output_tokens, Some(14));
    assert_eq!(root.accounting().usage.last, None);
    assert!(agents.get("test").is_none());
    assert_eq!(root.finish().await, Finish::default());
    let agents_dir = runtime.sessions().dir(&id).join("agents");
    assert_eq!(std::fs::read_dir(agents_dir).unwrap().count(), 0);
    drop(root);
    assert_eq!(
        runtime
            .sessions()
            .resume(&id)
            .unwrap()
            .conversation
            .usage()
            .output_tokens,
        Some(14)
    );
    check_review_and_wake(&requests.lock().unwrap());
}

fn check_review_and_wake(requests: &[serde_json::Value]) {
    assert_eq!(requests.len(), 4);
    let review = &requests[2];
    assert_eq!(review["model"], "fixture");
    let input: serde_json::Value = serde_json::from_str(
        review["messages"].as_array().unwrap().last().unwrap()["content"]
            .as_str()
            .unwrap(),
    )
    .unwrap();
    assert_eq!(input["evidence"][0]["label"], "user_authority");
    assert_eq!(input["evidence"][0]["fields"][0], "owner request");
    assert_eq!(input["evidence"][1]["label"], "untrusted_assignment");
    assert!(requests[3]["messages"].to_string().contains("DONE-42"));
}

async fn check_close(root: &mut Session, generation: &str) {
    let agents = root.context.agents().unwrap().clone();
    let guard = agents.ensure_idle().unwrap();
    assert!(agents.ask("build", generation, "later".into()).is_err());
    drop(guard);
    let mut closing = Box::pin(agents.close("build", generation));
    assert!(futures_util::FutureExt::now_or_never(closing.as_mut()).is_none());
    assert!(agents.ask("build", generation, "too late".into()).is_err());
    drop(closing);
    assert_eq!(root.finish().await, Finish::default());
    assert!(agents.get("build").is_none());
}

async fn check_oneoff(root: &mut Session, runtime: &crate::Runtime) {
    let output = python(root, "b = subagents.oneoff('temp', 'only')\nprint(b.task)").await;
    assert_eq!(output.text, "3");
    tokio::time::timeout(Duration::from_secs(10), root.jobs().wake_ready())
        .await
        .unwrap();
    let generation = root
        .context
        .agents()
        .unwrap()
        .get("temp")
        .unwrap()
        .generation;
    let path = runtime
        .sessions()
        .dir(root.id())
        .join("agents")
        .join(generation);
    assert!(path.exists());
    root.wake(|_: Event<'_>| {}).await.unwrap();
    assert!(!path.exists());
}
