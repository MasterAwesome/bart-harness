use super::*;
use ratatui::{Terminal, backend::TestBackend, buffer::Cell};

async fn screen(app: &mut App, runtime: &mut Frontend) -> String {
    loop {
        while app.active_task(Kind::Inspect) {
            let done = runtime.tasks.next().await.unwrap();
            let effects = app.update(Msg::Done(done));
            run_runtime_effects(app, runtime, effects);
        }
        let effects = app.update(Msg::PrepareFrame);
        run_runtime_effects(app, runtime, effects);
        if !app.active_task(Kind::Inspect) {
            break;
        }
    }
    let mut terminal = Terminal::new(TestBackend::new(80, 24)).unwrap();
    let painted = app.render_frame(&mut terminal, 0).unwrap();
    app.update(Msg::Painted(Some(painted)));
    terminal
        .backend()
        .buffer()
        .content
        .as_chunks::<80>()
        .0
        .iter()
        .map(|r| r.iter().map(Cell::symbol).collect::<String>())
        .collect::<Vec<_>>()
        .join("\n")
}

async fn open_board(dir: &std::path::Path, provider: Provider) -> (App, Frontend) {
    let mut app = fixture_app(dir, provider);
    let mut runtime = Frontend::new(app.sessions());
    let mut session = app
        .shared
        .open(
            app.active.info.settings.clone(),
            app.active.info.preferences.clone(),
            crate::agent::SessionSource::New,
        )
        .await
        .unwrap();
    session
        .rename("team", |_: crate::agent::Event<'_>| {})
        .await
        .unwrap();
    app.attach_session(*tasks::opened(session).await.unwrap());
    let effects = std::mem::take(&mut app.effects);
    run_runtime_effects(&mut app, &mut runtime, effects);
    app.insert("/swarm");
    key(&mut app, &mut runtime, KeyCode::Tab);
    assert_eq!(app.active.drafts.composer.text(), "/swarm ");
    app.insert("start team");
    key(&mut app, &mut runtime, KeyCode::Enter);
    while app.active_task(Kind::Prepare) {
        let done = runtime.tasks.next().await.unwrap();
        let effects = app.update(Msg::Done(done));
        run_runtime_effects(&mut app, &mut runtime, effects);
    }
    finish_turn(&mut app, &mut runtime).await;
    app.insert("/agents");
    key(&mut app, &mut runtime, KeyCode::Enter);
    (app, runtime)
}

#[tokio::test]
async fn swarm_prompt_shows_the_normal_steering_hint() {
    let dir = tempfile::tempdir().unwrap();
    let (provider, _) = crate::provider::mock::serve(dir.path(), vec![]).await;
    let (mut app, mut runtime) = attached_fixture(dir.path(), provider).await;
    app.insert("/swarm ");
    let command = screen(&mut app, &mut runtime).await;
    assert!(command.contains("Enter command"), "{command}");
    app.insert("review changes");
    let idle = screen(&mut app, &mut runtime).await;
    assert!(idle.contains("Enter send"), "{idle}");
    app.active.turn = Some(Turn::new());
    let prompt = screen(&mut app, &mut runtime).await;
    assert!(
        prompt.contains("Enter steer") && prompt.contains("Tab queue"),
        "{prompt}"
    );
    runtime.running.take().unwrap().driver.stop().await.unwrap();
}

#[tokio::test]
async fn agents_board_shortcut_preserves_drafts_and_hint_stays_local() {
    let dir = tempfile::tempdir().unwrap();
    let script = |id: &str, code: &str| Reply::python(id, &serde_json::json!({"code":code}));
    let (provider, requests) = crate::provider::mock::serve(
        dir.path(),
        vec![
            script("prepare", "a = subagents.create('a')"),
            Reply::text("ready"),
            script("join", "swarm.add(a)"),
            script("more", "swarm.add(subagents.create('b'))"),
            Reply::text("done"),
            script("resume", "swarm.post('resumed')"),
            Reply::text("posted"),
        ],
    )
    .await;
    let (mut app, mut runtime) = Box::pin(open_board(dir.path(), provider)).await;
    let toggle = |app: &mut App, runtime: &mut Frontend| {
        let key = KeyEvent::new(KeyCode::Char('s'), Modifiers::CONTROL);
        let effects = app.update(Msg::Input(ReadEvent::Terminal(Event::Key(key))));
        run_runtime_effects(app, runtime, effects);
    };
    toggle(&mut app, &mut runtime);
    assert!(app.active.agents.is_none());
    let first = screen(&mut app, &mut runtime).await;
    assert!(
        first
            .lines()
            .zip(first.lines().skip(1))
            .any(|(status, hints)| status.contains("1 agent")
                && !status.contains("Ctrl+S")
                && hints.contains("Ctrl+O details")
                && hints.contains("Ctrl+S agents")),
        "{first}"
    );
    post(&mut app, &mut runtime).await;
    let main = screen(&mut app, &mut runtime).await;
    assert!(
        main.contains("2 agents") && main.contains("Ctrl+S agents") && !main.contains("/agents"),
        "{main}"
    );
    app.insert("draft");
    toggle(&mut app, &mut runtime);
    assert!(
        screen(&mut app, &mut runtime)
            .await
            .contains("Message board")
    );
    toggle(&mut app, &mut runtime);
    assert!(app.active.agents.is_none());
    assert_eq!(app.active.drafts.composer.text(), "draft");
    let id = app.active.view.as_ref().unwrap().id().to_owned();
    let path = app.sessions().dir(&id).join("session.jsonl");
    runtime.running.take().unwrap().driver.stop().await.unwrap();
    assert!(!std::fs::read_to_string(path).unwrap().contains("Ctrl+S"));
    let record = app.sessions().resume(&id).unwrap();
    app.open(
        app.active.info.settings.clone(),
        OpenFrom::Start(SessionSource::Resume(Box::new(record))),
    );
    let effects = std::mem::take(&mut app.effects);
    run_runtime_effects(&mut app, &mut runtime, effects);
    while app.opening() {
        let done = runtime.tasks.next().await.unwrap();
        let effects = app.update(Msg::Done(done));
        run_runtime_effects(&mut app, &mut runtime, effects);
    }
    app.insert("continue");
    app.prepare_or_commit(Delivery::Send);
    let effects = std::mem::take(&mut app.effects);
    run_runtime_effects(&mut app, &mut runtime, effects);
    assert!(app.active.turn.is_some());
    toggle(&mut app, &mut runtime);
    assert!(app.active.agents.is_some());
    toggle(&mut app, &mut runtime);
    finish_turn(&mut app, &mut runtime).await;
    let resumed = screen(&mut app, &mut runtime).await;
    assert!(
        resumed.contains("posted")
            && resumed.contains("2 agents")
            && resumed.contains("Ctrl+S agents"),
        "{resumed}"
    );
    runtime.running.take().unwrap().driver.stop().await.unwrap();
    let failures = runtime.tasks.finish(app.sessions()).await;
    assert!(failures.is_empty(), "{failures:?}");
    let requests = requests.lock().unwrap();
    assert_eq!(requests.len(), 7);
    assert!(requests.iter().all(|r| !r.to_string().contains("Ctrl+S")));
}

#[tokio::test]
async fn agents_board_filters_and_opens_a_recipient_without_launching_more_work() {
    let dir = tempfile::tempdir().unwrap();
    let code = "a = subagents.create('api')
b = subagents.create('db')
loose = subagents.create('solo')
swarm.add(a,b)
swarm.add(b,topic='updates')
swarm.add(a,topic='routes')
swarm.post('release notes',topic='updates')
swarm.submit('inspect **the routes**',topic='routes',to='api')";
    let (provider, requests) = crate::provider::mock::serve(
        dir.path(),
        vec![
            Reply::python("create", &serde_json::json!({"code":code})),
            Reply::text("checked"),
            Reply::text("checked"),
            Reply::text("all done"),
        ],
    )
    .await;
    let (mut app, mut runtime) = Box::pin(open_board(dir.path(), provider)).await;
    finish_turn(&mut app, &mut runtime).await;
    let board = screen(&mut app, &mut runtime).await;
    assert_board_overview(&board);
    key(&mut app, &mut runtime, KeyCode::Down);
    let routes = screen(&mut app, &mut runtime).await;
    assert!(
        routes.contains("inspect the routes") && !routes.contains("release notes"),
        "{routes}"
    );
    key(&mut app, &mut runtime, KeyCode::Up);
    for c in "/to:api".chars() {
        key(&mut app, &mut runtime, KeyCode::Char(c));
    }
    key(&mut app, &mut runtime, KeyCode::Enter);
    let filtered = screen(&mut app, &mut runtime).await;
    assert!(
        filtered.contains("inspect the routes") && !filtered.contains("release notes"),
        "{filtered}"
    );
    for code in [KeyCode::Tab, KeyCode::Right, KeyCode::Enter] {
        key(&mut app, &mut runtime, code);
    }
    let transcript = screen(&mut app, &mut runtime).await;
    assert!(
        transcript.contains("checked") && !transcript.contains("Message board"),
        "{transcript}"
    );
    key(&mut app, &mut runtime, KeyCode::Left);
    assert!(
        screen(&mut app, &mut runtime)
            .await
            .contains("release notes")
    );
    for _ in 0..5 {
        key(&mut app, &mut runtime, KeyCode::Down);
    }
    let effects = app.update(Msg::Input(ReadEvent::Terminal(Event::Key(KeyEvent::new(
        KeyCode::Char('o'),
        Modifiers::CONTROL,
    )))));
    run_runtime_effects(&mut app, &mut runtime, effects);
    let _ = screen(&mut app, &mut runtime).await;
    let mut job = app
        .active
        .agents
        .as_ref()
        .unwrap()
        .view
        .transcript
        .live_tools
        .start("solo", "", Some(1));
    job.result("fresh job output");
    let details = screen(&mut app, &mut runtime).await;
    assert!(details.contains("fresh job output"), "{details}");
    key(&mut app, &mut runtime, KeyCode::Escape);
    let solo = screen(&mut app, &mut runtime).await;
    assert!(
        solo.contains("solo · idle") && solo.contains("No assignments yet"),
        "{solo}"
    );
    key(&mut app, &mut runtime, KeyCode::Up);
    key(&mut app, &mut runtime, KeyCode::Left);
    let board = screen(&mut app, &mut runtime).await;
    let mouse = click_recipient(&board, "api");
    let effects = app.update(Msg::Input(ReadEvent::Terminal(Event::Mouse(mouse))));
    run_runtime_effects(&mut app, &mut runtime, effects);
    assert!(screen(&mut app, &mut runtime).await.contains("checked"));
    key(&mut app, &mut runtime, KeyCode::Escape);
    runtime.running.take().unwrap().driver.stop().await.unwrap();
    let failures = runtime.tasks.finish(app.sessions()).await;
    assert!(failures.is_empty(), "{failures:?}");
    assert_eq!(requests.lock().unwrap().len(), 4);
}

fn assert_board_overview(board: &str) {
    for expected in [
        "Message board",
        "All messages",
        "solo",
        "main → api",
        "#updates",
        "Members",
        "db",
        "completed",
    ] {
        assert!(board.contains(expected), "missing {expected}: {board}");
    }
}

fn click_recipient(board: &str, name: &str) -> termina::event::MouseEvent {
    let target = format!("→ {name}");
    let (row, column) = board
        .lines()
        .enumerate()
        .find_map(|(row, line)| {
            let (prefix, _) = line.split_once(&target)?;
            Some((row, prefix.chars().count() + 2))
        })
        .unwrap();
    termina::event::MouseEvent {
        kind: termina::event::MouseEventKind::Down(termina::event::MouseButton::Left),
        column: column.try_into().unwrap(),
        row: row.try_into().unwrap(),
        modifiers: Modifiers::NONE,
    }
}

async fn finish_turn(app: &mut App, runtime: &mut Frontend) {
    tokio::time::timeout(Duration::from_secs(10), async {
        loop {
            let batch = runtime.events.recv().await.unwrap();
            let ended = batch.iter().any(|e| {
                if let UiEvent::Ended { error, .. } = e {
                    assert!(error.is_none(), "{error:?}");
                    return true;
                }
                false
            });
            let effects = app.update(Msg::Events(batch));
            run_runtime_effects(app, runtime, effects);
            if ended {
                break;
            }
        }
    })
    .await
    .unwrap();
}

async fn post(app: &mut App, runtime: &mut Frontend) {
    app.insert("post");
    app.prepare_or_commit(Delivery::Send);
    let effects = std::mem::take(&mut app.effects);
    run_runtime_effects(app, runtime, effects);
    finish_turn(app, runtime).await;
    let agents = app.active.view.as_ref().unwrap().agents().unwrap();
    tokio::time::timeout(Duration::from_secs(5), agents.changed())
        .await
        .unwrap();
    let effects = app.update(Msg::AgentsChanged);
    run_runtime_effects(app, runtime, effects);
}

#[tokio::test]
async fn agents_board_follows_silent_posts_until_scrolled_back() {
    let dir = tempfile::tempdir().unwrap();
    let script = |id: &str, code: &str| Reply::python(id, &serde_json::json!({"code":code}));
    let (provider, requests) = crate::provider::mock::serve(
        dir.path(),
        vec![
            script("start", "a = subagents.create('a')\nswarm.add(a)"),
            Reply::text("created"),
            script("notes", "for i in range(60): swarm.post(f'update {i:02}')"),
            Reply::text("shared"),
            script("membership", "swarm.add(a,topic='updates')"),
            Reply::text("updated"),
            script("latest", "swarm.post('new finding')"),
            Reply::text("posted"),
        ],
    )
    .await;
    let (mut app, mut runtime) = Box::pin(open_board(dir.path(), provider)).await;
    assert!(
        screen(&mut app, &mut runtime)
            .await
            .contains("No messages yet")
    );
    post(&mut app, &mut runtime).await;
    let live = screen(&mut app, &mut runtime).await;
    assert!(live.contains("update 59"), "{live}");
    key(&mut app, &mut runtime, KeyCode::PageUp);
    let earlier = screen(&mut app, &mut runtime).await;
    assert!(
        earlier.contains("paused") && !earlier.contains("update 59"),
        "{earlier}"
    );
    post(&mut app, &mut runtime).await;
    let updated = screen(&mut app, &mut runtime).await;
    assert!(
        updated.contains("#updates") && updated.contains("paused"),
        "{updated}"
    );
    post(&mut app, &mut runtime).await;
    let paused = screen(&mut app, &mut runtime).await;
    assert!(
        paused.contains("new posts") && !paused.contains("new finding"),
        "{paused}"
    );
    let posts = |screen: &str| {
        screen
            .lines()
            .skip(1)
            .filter_map(|line| line.split_once('│').map(|(_, text)| text.to_string()))
            .collect::<Vec<_>>()
    };
    assert!(posts(&paused).iter().any(|post| post.contains("update")));
    assert_eq!(posts(&paused), posts(&earlier));
    for _ in 0..12 {
        key(&mut app, &mut runtime, KeyCode::PageUp);
        if screen(&mut app, &mut runtime).await.contains("update 00") {
            break;
        }
    }
    assert!(screen(&mut app, &mut runtime).await.contains("update 00"));
    key(&mut app, &mut runtime, KeyCode::End);
    assert!(screen(&mut app, &mut runtime).await.contains("new finding"));
    key(&mut app, &mut runtime, KeyCode::Escape);
    runtime.running.take().unwrap().driver.stop().await.unwrap();
    let failures = runtime.tasks.finish(app.sessions()).await;
    assert!(failures.is_empty(), "{failures:?}");
    assert_eq!(requests.lock().unwrap().len(), 8);
}

#[tokio::test]
async fn agents_stop_visibly_rejects_an_assignment_that_finished_between_frames() {
    let dir = tempfile::tempdir().unwrap();
    let release = Arc::new(tokio::sync::Notify::new());
    let gate = release.clone();
    let script = |id: &str, code: &str| Reply::python(id, &serde_json::json!({"code":code}));
    let (provider, _) = crate::provider::mock::serve_with(
        dir.path(),
        vec![
            script("create", "swarm.add(subagents.create('api'))"),
            Reply::text("ready"),
            script("assign", "swarm.submit('check',to='api')"),
            Reply::text("done"),
            Reply::text("done"),
            Reply::text("summary"),
        ],
        move |index| {
            let gate = gate.clone();
            async move {
                if index == Some(3) {
                    gate.notified().await;
                }
            }
        },
    )
    .await;
    let (mut app, mut runtime) = Box::pin(open_board(dir.path(), provider)).await;
    let agents = app.active.view.as_ref().unwrap().agents().unwrap().clone();
    app.insert("post");
    app.prepare_or_commit(Delivery::Send);
    let effects = std::mem::take(&mut app.effects);
    run_runtime_effects(&mut app, &mut runtime, effects);
    tokio::time::timeout(Duration::from_secs(10), async {
        while agents.active() == 0 {
            agents.changed().await;
        }
    })
    .await
    .unwrap();
    key(&mut app, &mut runtime, KeyCode::Down);
    let working = screen(&mut app, &mut runtime).await;
    assert!(working.contains("s stop"), "{working}");
    release.notify_one();
    finish_turn(&mut app, &mut runtime).await;
    finish_turn(&mut app, &mut runtime).await;
    let effects = app.update(Msg::AgentsChanged);
    run_runtime_effects(&mut app, &mut runtime, effects);
    key(&mut app, &mut runtime, KeyCode::Char('s'));
    let idle = screen(&mut app, &mut runtime).await;
    assert!(
        idle.contains("Stop rejected") && idle.contains("idle"),
        "{idle}"
    );
    runtime.running.take().unwrap().driver.stop().await.unwrap();
    let failures = runtime.tasks.finish(app.sessions()).await;
    assert!(failures.is_empty(), "{failures:?}");
}

#[tokio::test]
async fn agents_board_keeps_the_selected_transcript_across_new_assignments_and_switches() {
    let dir = tempfile::tempdir().unwrap();
    let script = |id: &str, code: &str| Reply::python(id, &serde_json::json!({"code":code}));
    let (provider, requests) = crate::provider::mock::serve(
        dir.path(),
        vec![
            script(
                "start",
                "swarm.add(subagents.create('api'))\nswarm.submit('first task',to='api')",
            ),
            Reply::text("initial result"),
            Reply::text("initial result"),
            Reply::text("first summary"),
            script("next", "swarm.submit('second task',to='api')"),
            Reply::text("final result"),
            Reply::text("final result"),
            Reply::text("second summary"),
        ],
    )
    .await;
    let (mut app, mut runtime) = Box::pin(open_board(dir.path(), provider)).await;
    finish_turn(&mut app, &mut runtime).await;
    key(&mut app, &mut runtime, KeyCode::Down);
    let first = screen(&mut app, &mut runtime).await;
    let (body, footer) = first.split_once(&"─".repeat(80)).unwrap();
    assert!(
        body.contains("initial result") && footer.contains("Esc back"),
        "{first}"
    );
    post(&mut app, &mut runtime).await;
    finish_turn(&mut app, &mut runtime).await;
    let effects = app.update(Msg::AgentsChanged);
    run_runtime_effects(&mut app, &mut runtime, effects);
    for _ in 0..2 {
        let transcript = screen(&mut app, &mut runtime).await;
        for result in ["initial result", "final result"] {
            assert_eq!(transcript.matches(result).count(), 1, "{transcript}");
        }
        key(&mut app, &mut runtime, KeyCode::Up);
        assert!(screen(&mut app, &mut runtime).await.contains("second task"));
        key(&mut app, &mut runtime, KeyCode::Down);
    }
    key(&mut app, &mut runtime, KeyCode::Escape);
    runtime.running.take().unwrap().driver.stop().await.unwrap();
    let failures = runtime.tasks.finish(app.sessions()).await;
    assert!(failures.is_empty(), "{failures:?}");
    assert_eq!(requests.lock().unwrap().len(), 8);
}

#[tokio::test]
async fn agents_pane_guards_board_scroll_ctrl_c_ctrl_o_and_delegated_configure() {
    let dir = tempfile::tempdir().unwrap();
    let posts = (0..12)
        .map(|i| format!("swarm.submit('entry {i:02}',to='api')"))
        .collect::<Vec<_>>()
        .join("\n");
    let script = |id: &str, code: &str| Reply::python(id, &serde_json::json!({"code":code}));
    let (provider, _) = crate::provider::mock::serve(
        dir.path(),
        vec![
            script("s", &format!("swarm.add(subagents.create('api'))\n{posts}")),
            Reply::text("done"),
            Reply::text("done"),
            Reply::text("done"),
            Reply::text("done"),
            Reply::text("done"),
            Reply::text("done"),
            Reply::text("done"),
            Reply::text("done"),
            Reply::text("done"),
            Reply::text("done"),
            Reply::text("done"),
            Reply::text("done"),
            Reply::text("done"),
            Reply::text("summary"),
        ],
    )
    .await;
    let (mut app, mut runtime) = Box::pin(open_board(dir.path(), provider)).await;
    finish_turn(&mut app, &mut runtime).await;

    key(&mut app, &mut runtime, KeyCode::Escape);
    app.insert("keep this draft");
    let effects = app.update(Msg::Input(ReadEvent::Terminal(Event::Key(KeyEvent::new(
        KeyCode::Char('s'),
        Modifiers::CONTROL,
    )))));
    run_runtime_effects(&mut app, &mut runtime, effects);
    while app.active_task(Kind::Inspect) {
        let done = runtime.tasks.next().await.unwrap();
        let effects = app.update(Msg::Done(done));
        run_runtime_effects(&mut app, &mut runtime, effects);
    }

    key(&mut app, &mut runtime, KeyCode::PageUp);
    let effects = app.update(Msg::Input(ReadEvent::Terminal(Event::Key(KeyEvent::new(
        KeyCode::Char('o'),
        Modifiers::CONTROL,
    )))));
    run_runtime_effects(&mut app, &mut runtime, effects);
    assert!(
        app.active.surface.is_none(),
        "Ctrl+O on board must not open an empty viewer"
    );

    let effects = app.update(Msg::Input(ReadEvent::Terminal(Event::Key(KeyEvent::new(
        KeyCode::Char('c'),
        Modifiers::CONTROL,
    )))));
    run_runtime_effects(&mut app, &mut runtime, effects);
    assert_eq!(app.active.drafts.composer.text(), "keep this draft");
    let rendered = screen(&mut app, &mut runtime).await;
    assert!(
        rendered.contains("press ctrl+c again to quit"),
        "{rendered}"
    );

    let (answer, rx) = crate::approval::Answer::python_install_for_test("Install Python?");
    app.set_approval(answer, Some("api · task 1"));
    let _ = screen(&mut app, &mut runtime).await;
    let effects = app.update(Msg::Input(ReadEvent::Terminal(Event::Key(KeyEvent::new(
        KeyCode::Char('p'),
        Modifiers::NONE,
    )))));
    assert!(
        effects
            .iter()
            .any(|effect| matches!(effect, Effect::Approve { allow: false, .. })),
        "Configure on delegated PythonInstall must reject subagent approval"
    );
    assert!(
        !effects
            .iter()
            .any(|effect| matches!(effect, Effect::Interrupt { .. })),
        "Configure on delegated PythonInstall must not interrupt main"
    );
    drop(rx);

    runtime.running.take().unwrap().driver.stop().await.unwrap();
    let failures = runtime.tasks.finish(app.sessions()).await;
    assert!(failures.is_empty(), "{failures:?}");
}

#[tokio::test]
async fn only_oneoffs_show_success_rows_and_all_results_remain_in_details() {
    use crate::history::{AgentOutcome, Notification, NotificationKind};
    let dir = tempfile::tempdir().unwrap();
    let (provider, _) = crate::provider::mock::serve(dir.path(), vec![]).await;
    let (mut app, mut runtime) = attached_fixture(dir.path(), provider).await;
    screen(&mut app, &mut runtime).await;
    let mut events = Vec::from(["alpha", "beta", "solo"].map(|name| {
        UiEvent::Notification(Notification {
            text: format!("<agent>\n{name} **result**\n</agent>").into(),
            kind: NotificationKind::AgentEvent {
                woke: name != "solo",
                oneoff: name == "solo",
                name: name.into(),
                generation: "gen".into(),
                task_id: 1,
                state: AgentOutcome::Completed,
                usage: None,
            },
        })
    }));
    events.insert(
        0,
        UiEvent::Notification(Notification {
            text: "All assignments finished".into(),
            kind: NotificationKind::Swarm {
                sender: None,
                woke: true,
                usage: None,
            },
        }),
    );
    events.insert(
        1,
        UiEvent::Notification(Notification {
            text: "Swarm #1 from api\n\nReview **the schema**".into(),
            kind: NotificationKind::Swarm {
                sender: Some("api".into()),
                woke: true,
                usage: None,
            },
        }),
    );
    app.update(Msg::Events(events));
    let chat = screen(&mut app, &mut runtime).await;
    assert!(
        chat.contains("✓ agent solo")
            && !chat.contains("alpha")
            && !chat.contains("beta")
            && !chat.contains("assignments finished")
            && !chat.contains("Ctrl+S"),
        "{chat}"
    );
    let effects = app.update(Msg::Input(ReadEvent::Terminal(Event::Key(KeyEvent::new(
        KeyCode::Char('o'),
        Modifiers::CONTROL,
    )))));
    run_runtime_effects(&mut app, &mut runtime, effects);
    let details = screen(&mut app, &mut runtime).await;
    assert!(details.contains("solo result"), "{details}");
    for name in ["beta result", "alpha result", "Review the schema"] {
        key(&mut app, &mut runtime, KeyCode::Left);
        let details = screen(&mut app, &mut runtime).await;
        assert!(details.contains(name), "{details}");
    }
    runtime.running.take().unwrap().driver.stop().await.unwrap();
}
