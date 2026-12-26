use super::*;
use crate::provider::mock::{Reply, serve};

fn settings(provider: Provider) -> Settings {
    Settings {
        provider,
        model: "m".into(),
        reasoning_effort: None,
    }
}

async fn open(dir: &TempDir, provider: Provider) -> Session {
    delegation_runtime(dir)
        .open(settings(provider), Current::default(), SessionSource::New)
        .await
        .unwrap()
}

async fn activate(root: &mut Session) {
    root.turn(
        "/swarm coordinate the work".to_owned().into(),
        |_: Event<'_>| {},
    )
    .await
    .unwrap();
}

async fn run(root: &Session, code: &str) {
    let output = python(root, code).await;
    assert!(!output.is_error(), "{}", output.text);
}

async fn idle(root: &Session) {
    let agents = root.context.agents().unwrap();
    tokio::time::timeout(Duration::from_secs(10), async {
        while agents.active() != 0 {
            agents.changed().await;
        }
    })
    .await
    .unwrap();
}

#[tokio::test]
async fn swarm_only_delivers_addressed_posts_and_peers_cannot_delegate() {
    let dir = TempDir::new("swarm-recipients");
    let peer = "assert swarm.me == 'design' and swarm.topics() == ['release']
assert 'subagents' not in globals() and not hasattr(swarm, 'add')
assert list(swarm.find()) == ['build', 'design', 'spare']
assert swarm.read(limit=1)[0]['text'] == 'private context for board'
assert not hasattr(swarm,'topic') and not hasattr(swarm,'tasks')
note = swarm.post('@main no echo', topic='notes')
assert type(note) is int and swarm.owners('notes') == []
swarm.submit('new finding\\n\\n**details**',to='main')
swarm.submit('verify this finding',topic='release',to=['build','build'])";
    let (provider, requests) = serve(
        dir.path(),
        vec![
            Reply::text("ready"),
            Reply::python("peer", &json!({"code":peer})),
            Reply::text("done"),
            Reply::text("done"),
            Reply::text("released"),
        ],
    )
    .await;
    let mut root = open(&dir, provider).await;
    activate(&mut root).await;
    run(
        &root,
        "a = subagents.create('design')
b = subagents.create('build')
c = subagents.create('spare')
swarm.add(a, b, c)
swarm.add(a,topic='release')
assert type(swarm.post('private context for board')) is int
assert type(swarm.post('quoted @spare')) is int
assert list(swarm.find(after='build', limit=1)) == ['design']
assert swarm.me == 'main'",
    )
    .await;
    assert_eq!(requests.lock().unwrap().len(), 1);
    assert_eq!(root.context.agents().unwrap().active(), 0);
    run(
        &root,
        "assert type(swarm.submit('start',to='design')) is int",
    )
    .await;
    idle(&root).await;
    let notes = root.jobs().take_notifications();
    assert_eq!(notes.len(), 2);
    assert!(
        notes[0]
            .text
            .ends_with("from design\n\nnew finding\n\n**details**")
    );
    assert!(matches!(
        notes[1].kind,
        NotificationKind::Swarm { sender: None, .. }
    ));
    let agents = root.context.agents().unwrap();
    let posts = agents
        .board_page(None, supervisor::BoardCursor::Latest, "from:design")
        .unwrap()
        .posts;
    assert_eq!(posts.len(), 3);
    assert_eq!(posts[2].to, ["build"]);
    for filter in ["to:BUILD", "from:Design", "buiLD", "release", "verIFY this"] {
        let page = agents
            .board_page(Some("release"), supervisor::BoardCursor::Latest, filter)
            .unwrap();
        assert_eq!(page.posts.last().unwrap().id, posts[2].id);
    }
    assert_eq!(posts[2].text, "verify this finding");
    run(
        &root,
        "notes = swarm.read()
assert [n['sender'] for n in notes] == ['main', 'main', 'main', 'design', 'design', 'design']
assert notes[-1]['to'] == ['build']
assert swarm.read(after=notes[2]['id']) == notes[3:]
assert type(swarm.submit('release it', topic='release',to='design')) is int",
    )
    .await;
    idle(&root).await;
    assert_eq!(root.finish().await, Finish::default());
    let requests = requests.lock().unwrap();
    assert_eq!(requests.len(), 5);
    let receiver = requests
        .iter()
        .find(|r| {
            r["messages"].as_array().unwrap().last().unwrap()["content"]
                .to_string()
                .contains("verify this finding")
        })
        .unwrap();
    assert!(
        !receiver["messages"]
            .to_string()
            .contains("private context for board")
    );
    let post = receiver["messages"].as_array().unwrap().last().unwrap()["content"]
        .as_str()
        .unwrap();
    assert!(post.ends_with("from design · release\n\nverify this finding"));
    assert!(receiver["tools"].to_string().contains("swarm: Swarm"));
    assert!(!receiver["tools"].to_string().contains("class subagents"));
}

#[tokio::test]
async fn swarm_validates_requests_before_creating_or_waking_workers() {
    let dir = TempDir::new("swarm-limits");
    let (provider, requests) = serve(dir.path(), vec![Reply::text("ready")]).await;
    let mut root = open(&dir, provider).await;
    activate(&mut root).await;
    let agents = root.context.agents().unwrap();
    assert!(
        agents
            .board_page(None, supervisor::BoardCursor::Latest, "")
            .unwrap()
            .posts
            .is_empty()
    );
    let path = root
        .context
        .artifacts()
        .dir()
        .with_file_name("swarm.sqlite3");
    assert!(!path.exists());
    assert!(
        serde_json::from_value::<supervisor::swarm::Request>(
            json!({"op":"read", "after":0, "limit":-1})
        )
        .is_err()
    );
    run(&root, "for read in (swarm.find, swarm.topics, lambda **kw: swarm.owners('x', **kw), swarm.read, swarm.tasks):
    for limit in (-1, 256, 2**40):
        try: read(limit=limit)
        except BartError: pass
        else: raise AssertionError((read, limit))
assert swarm.read(limit=0) == []
a = subagents.create('a')
swarm.add(a)
swarm.add(a,topic='x')
for invalid in (
    lambda: swarm.post('界' * 22000),
    lambda: swarm.submit('invalid', to=['a','missing']),
    lambda: swarm._request('post', text='invalid', topic='x', queue=True, to=['a'], urgent=False),
):
    try: invalid()
    except BartError: pass
    else: raise AssertionError('accepted invalid post')
assert not swarm.read() and not swarm.tasks()").await;
    assert_eq!(agents.active(), 0);
    assert_eq!(root.finish().await, Finish::default());
    assert_eq!(requests.lock().unwrap().len(), 1);
}

#[tokio::test]
async fn swarm_failed_completion_stops_the_queue_and_allows_reassignment() {
    let dir = TempDir::new("swarm-write-failure");
    let release = Arc::new(tokio::sync::Notify::new());
    let gate = release.clone();
    let (provider, requests) = crate::provider::mock::serve_with(
        dir.path(),
        vec![
            Reply::text("ready"),
            Reply::text("first"),
            Reply::text("second"),
            Reply::text("recovered"),
        ],
        move |post| {
            let gate = gate.clone();
            async move {
                if post == Some(1) {
                    gate.notified().await;
                }
            }
        },
    )
    .await;
    let mut root = open(&dir, provider).await;
    activate(&mut root).await;
    run(&root, "swarm.add(subagents.create('worker'))").await;
    let db = rusqlite::Connection::open(
        root.context
            .artifacts()
            .dir()
            .with_file_name("swarm.sqlite3"),
    )
    .unwrap();
    db.execute_batch("CREATE TRIGGER reject_result BEFORE UPDATE ON tasks WHEN new.state='completed' BEGIN SELECT RAISE(ABORT, 'cannot write'); END;").unwrap();
    run(
        &root,
        "swarm.submit('work',to='worker')\nswarm.submit('queued',to='worker')",
    )
    .await;
    release.notify_one();
    idle(&root).await;
    run(
        &root,
        "task = swarm.tasks()[0]
assert task['state'] == 'failed' and 'cannot write' in task['result']
assert swarm.tasks()[1]['state'] == 'stopped'",
    )
    .await;
    db.execute_batch("CREATE TRIGGER reject_failure BEFORE UPDATE ON tasks WHEN new.state='failed' BEGIN SELECT RAISE(ABORT, 'disk full'); END;").unwrap();
    run(&root, "swarm.submit('retry',to='worker')").await;
    idle(&root).await;
    let page = || {
        root.context
            .agents()
            .unwrap()
            .board_page(None, supervisor::BoardCursor::Latest, "")
    };
    assert!(page().err().unwrap().contains("disk full"));
    db.execute_batch("DROP TRIGGER reject_result; DROP TRIGGER reject_failure;")
        .unwrap();
    assert_eq!(page().unwrap().posts.len(), 3);
    run(&root, "swarm.submit('try again',to='worker')").await;
    idle(&root).await;
    run(
        &root,
        "assert swarm.tasks()[-1]['result'] == 'recovered' and not swarm.tasks(pending=True)",
    )
    .await;
    assert_eq!(root.finish().await, Finish::default());
    assert_eq!(requests.lock().unwrap().len(), 4);
}

#[tokio::test]
async fn swarm_board_pages_follow_silent_posts_without_waking_members() {
    use supervisor::{
        AgentRow,
        BoardCursor::{After, Before, Latest},
    };

    let dir = TempDir::new("swarm-board");
    let (provider, requests) = serve(dir.path(), vec![Reply::text("ready")]).await;
    let mut root = open(&dir, provider).await;
    activate(&mut root).await;
    run(
        &root,
        "a = subagents.create('a')
b = subagents.create('b')
swarm.add(a)
swarm.add(b)
swarm.add(a,topic='dev')
assert swarm.topics() == ['dev']
assert list(swarm.find()) == ['a', 'b']",
    )
    .await;
    let agents = root.context.agents().unwrap();
    let page = |cursor, query: &str| agents.board_page(Some("dev"), cursor, query).unwrap();
    assert!(page(Latest, "").posts.is_empty());
    tokio::time::timeout(Duration::from_secs(5), agents.changed())
        .await
        .unwrap();
    let reader = rusqlite::Connection::open(
        root.context
            .artifacts()
            .dir()
            .with_file_name("swarm.sqlite3"),
    )
    .unwrap();
    let snapshot = reader.unchecked_transaction().unwrap();
    let count = || {
        snapshot
            .query_row("SELECT count(*) FROM messages", [], |r| r.get::<_, i64>(0))
            .unwrap()
    };
    assert_eq!(count(), 0);
    run(
        &root,
        "for i in range(75): swarm.post(f'note {i}', topic='dev')",
    )
    .await;
    assert_eq!(count(), 0);
    assert_eq!(page(Latest, "").posts.len(), 50);
    snapshot.commit().unwrap();
    tokio::time::timeout(Duration::from_secs(5), agents.changed())
        .await
        .unwrap();
    let recent = page(Latest, "#dev");
    assert!(recent.older && !recent.newer);
    assert_eq!(recent.posts.last().unwrap().text, "note 74");
    run(&root, "swarm.post('note 75', topic='dev')").await;
    let older = page(Before(recent.posts[0].id), "#dev");
    assert!(older.newer && !older.older);
    let newer = page(After(older.posts.last().unwrap().id), "#dev");
    assert!(newer.newer && newer.older);
    let tail = page(After(newer.posts.last().unwrap().id), "#dev");
    assert!(!tail.newer && tail.older);
    let texts = older
        .posts
        .into_iter()
        .chain(newer.posts)
        .chain(tail.posts)
        .map(|p| p.text);
    assert!(texts.eq((0..76).map(|i| format!("note {i}"))));
    assert_eq!(page(Latest, "NOTE 75").posts.len(), 1);
    assert!(page(Latest, "other").posts.is_empty());
    assert_eq!(page(Latest, "75").posts.len(), 1);
    assert_eq!(page(Latest, "note ").posts.len(), 50);
    assert!(page(Latest, "note OR *").posts.is_empty());
    run(&root, "swarm.remove(a)\nb.close()").await;
    let (rows, _, total) = agents.agent_rows(None, 10);
    assert_eq!(total, 1);
    assert!(matches!(
        &rows[..],
        [AgentRow::Board { topic:None, posts:76,.. }, AgentRow::Board {topic:Some(_),posts:76,..}, AgentRow::Agent(info)]
            if info.name == "a" && !info.member
    ));
    assert_eq!(agents.active(), 0);
    assert_eq!(root.finish().await, Finish::default());
    assert_eq!(requests.lock().unwrap().len(), 1);
}

#[tokio::test]
async fn swarm_restores_owners_rotates_work_and_isolates_reused_names() {
    let dir = TempDir::new("swarm-work");
    let runtime = delegation_runtime(&dir);
    let (provider, requests) =
        serve(dir.path(), (0..6).map(|_| Reply::text("done")).collect()).await;
    let settings = settings(provider);
    let mut root = runtime
        .open(settings.clone(), Current::default(), SessionSource::New)
        .await
        .unwrap();
    let id = root.id().to_owned();
    activate(&mut root).await;
    run(
        &root,
        "a, b, c = [subagents.create(name, role=f'Analyze sample {name}') for name in ('a','b','other')]
swarm.add(a,b)
swarm.add(a,b,topic='work')
assert swarm.owners('work')==['a','b']
swarm.submit('first',topic='work')",
    )
    .await;
    idle(&root).await;
    assert_eq!(root.finish().await, Finish::default());
    drop(root);
    let agents = runtime.sessions().dir(&id).join("agents");
    crate::record::Sessions::create_nested(
        &agents,
        &settings.meta(dir.path()),
        "",
        "b".into(),
        Some("stale".into()),
        false,
    )
    .unwrap()
    .commit();
    let record = runtime.sessions().resume(&id).unwrap();
    let mut root = runtime
        .open(
            settings,
            Current::default(),
            SessionSource::Resume(Box::new(record)),
        )
        .await
        .unwrap();
    run(
        &root,
        "assert swarm.owners('work') == ['a','b']
assert swarm.find('analyze') == {'a': 'Analyze sample a', 'b':'Analyze sample b'}
assert subagents.get('b').role == 'Analyze sample b'
assert swarm.tasks()[0]['result']=='done'
assert list(swarm.find()) == ['a','b'] and len(swarm.read()) == 1
swarm.add(subagents.get('a'), subagents.get('b'),topic='work')
assert type(swarm.submit('second',topic='work')) is int",
    )
    .await;
    idle(&root).await;
    run(
        &root,
        "assert type(swarm.post('silent',topic='work')) is int
assert type(swarm.submit('fan out',to=['a','b'],topic='work')) is int",
    )
    .await;
    idle(&root).await;
    run(
        &root,
        "assert [m['to'] for m in swarm.read()] == [['a'], ['b'], [], ['a','b']]
a = subagents.get('a')
b = subagents.get('b')
a.close()
fresh = subagents.create('a')
assert list(swarm.find()) == ['b']
for invalid in (lambda: swarm.submit('leaked',to=['b','other']), lambda: swarm.submit('stale',to='a'),lambda: swarm.add(a)):
    try: invalid()
    except BartError: pass
    else: raise AssertionError('accepted invalid target')
swarm.add(fresh)
assert swarm.find('analyze') == {'b':'Analyze sample b'}
assert swarm.find('a') == {'a': None}
assert swarm.owners('work') == ['b']
assert type(swarm.submit('only b',topic='work')) is int",
    )
    .await;
    idle(&root).await;
    run(
        &root,
        "swarm.remove(b)
assert not swarm.find('analyze')
assert list(swarm.find()) == ['a']
assert type(swarm.post('quiet',topic='work')) is int
assert len(swarm.read(topic='work')) == 6
try: swarm.submit('not assigned',topic='work')
except BartError: pass
else: raise AssertionError('no subscriber')
assert len(swarm.read()) == 6",
    )
    .await;
    assert_eq!(root.finish().await, Finish::default());
    assert_eq!(requests.lock().unwrap().len(), 6);
}

#[tokio::test]
async fn swarm_waits_for_jobs_before_dispatching_queued_work() {
    let dir = TempDir::new("autonomous-worker");
    let start = "build = bg_run(['echo','result-42'])
swarm.post(build.wait().stdout.strip())
slow = bg_run(['sh','-c','while [ ! -e release ]; do sleep .01; done; echo finished'])";
    let replied = Arc::new(tokio::sync::Notify::new());
    let trigger = replied.clone();
    let (provider, requests) = crate::provider::mock::serve_with(
        dir.path(),
        vec![
            Reply::text("ready"),
            Reply::python("build", &json!({"code":start})),
            Reply::text("verified"),
            Reply::python("check", &json!({"code":"swarm.post(slow.stdout.strip())"})),
            Reply::text("urgent"),
            Reply::text("next"),
        ],
        move |post| {
            if post == Some(2) {
                trigger.notify_one();
            }
            std::future::ready(())
        },
    )
    .await;
    let mut root = open(&dir, provider).await;
    activate(&mut root).await;
    run(
        &root,
        "a = subagents.create('builder')
swarm.add(a)
swarm.submit('build',to='builder')
swarm.submit('next',to='builder')
swarm.submit('urgent',to='builder',urgent=True)",
    )
    .await;
    tokio::time::timeout(Duration::from_secs(10), replied.notified())
        .await
        .unwrap();
    run(&root, "assert a.jobs_running == 1 and a.queued == 2").await;
    std::fs::write(dir.path().join("release"), "go").unwrap();
    idle(&root).await;
    run(
        &root,
        "assert [p['text'] for p in swarm.read() if p['text'] in ('result-42','finished')] == ['result-42','finished']
assert [t['result'] for t in swarm.tasks()]==['verified','next','urgent']",
    )
    .await;
    assert_eq!(root.finish().await, Finish::default());
    let requests = requests.lock().unwrap();
    assert_eq!(requests.len(), 6);
    assert!(requests[1]["tools"].to_string().contains("def wait(self"));
}

#[tokio::test]
async fn swarm_requires_direct_worker_jobs_to_be_resolved_before_joining() {
    let dir = TempDir::new("swarm-live-service");
    let (provider, _) = serve(
        dir.path(),
        vec![
            Reply::text("ready"),
            Reply::python(
                "service",
                &json!({"code":"service = bg_run(['sleep','60'])"}),
            ),
            Reply::text("started"),
            Reply::python("stop", &json!({"code":"service.kill()"})),
            Reply::text("stopped"),
        ],
    )
    .await;
    let mut root = open(&dir, provider).await;
    activate(&mut root).await;
    run(
        &root,
        "a = subagents.create('worker')\na.ask('start service')",
    )
    .await;
    assert!(agent_notes(&root, 1).await[0].text.contains("started"));
    let denied = python(&root, "swarm.add(a)").await;
    assert!(denied.is_error() && denied.text.contains("background jobs"));
    run(&root, "a.ask('stop service')").await;
    assert!(agent_notes(&root, 1).await[0].text.contains("stopped"));
    run(
        &root,
        "swarm.add(a)\nassert list(swarm.find()) == ['worker']",
    )
    .await;
    assert_eq!(root.finish().await, Finish::default());
}

#[tokio::test]
async fn swarm_stop_cancels_queued_assignments_and_removal_revokes_live_access() {
    let dir = TempDir::new("swarm-cancel");
    let release = Arc::new(tokio::sync::Notify::new());
    let gate = release.clone();
    let started = Arc::new(tokio::sync::Notify::new());
    let trigger = started.clone();
    let (provider, requests) = crate::provider::mock::serve_with(
        dir.path(),
        vec![
            Reply::text("ready"),
            Reply::python(
                "block",
                &json!({"code":"board = swarm\nbuild = bg_run(['sleep', '60'])"}),
            ),
            Reply::text("waiting"),
            Reply::python("detached", &json!({"code":"board.post('revoked')"})),
            Reply::text("detached"),
        ],
        move |post| {
            let gate = gate.clone();
            let trigger = trigger.clone();
            async move {
                if post == Some(2) {
                    trigger.notify_one();
                    gate.notified().await;
                }
            }
        },
    )
    .await;
    let mut root = open(&dir, provider).await;
    activate(&mut root).await;
    run(
        &root,
        "a = subagents.create('worker')
swarm.add(a)
swarm.submit('wait for tests', to='worker')
swarm.submit('status?', to='worker')",
    )
    .await;
    tokio::time::timeout(Duration::from_secs(10), started.notified())
        .await
        .unwrap();
    working_on_job(root.context.agents().unwrap(), "worker").await;
    run(
        &root,
        "swarm.submit('follow up',to='worker')
assert a.queued == 2
a.stop()",
    )
    .await;
    release.notify_one();
    idle(&root).await;
    assert!(!root.jobs().has_notifications());
    run(
        &root,
        "assert [t['state'] for t in swarm.tasks()]==['stopped','stopped','stopped']",
    )
    .await;
    run(
        &root,
        "swarm.remove(a)
a.ask('check whether old board access remains')",
    )
    .await;
    assert!(agent_notes(&root, 1).await[0].text.contains("detached"));
    run(&root, "assert len(swarm.read()) == 3").await;
    assert_eq!(root.finish().await, Finish::default());
    let requests = requests.lock().unwrap();
    assert!(!requests[3]["tools"].to_string().contains("swarm: Swarm"));
    assert!(requests[3]["tools"].to_string().contains("def wait(self"));
    assert!(
        requests[4]["messages"]
            .to_string()
            .contains("not a swarm member")
    );
}

#[tokio::test]
async fn swarm_topic_work_waits_for_the_first_free_owner() {
    let dir = TempDir::new("topic-queue");
    let started = Arc::new(tokio::sync::Notify::new());
    let release = Arc::new(tokio::sync::Notify::new());
    let gate = release.clone();
    let trigger = started.clone();
    let (provider, requests) = crate::provider::mock::serve_with(
        dir.path(),
        vec![
            Reply::text("ready"),
            Reply::python("hold", &json!({"code":"slow = bg_run(['sh','-c','while [ ! -e release ]; do sleep .01; done'])"})),
            Reply::text("slow"),
            Reply::text("first"),
            Reply::text("second"),
            Reply::python("notify", &json!({"code":"swarm.submit('drained', to='main')"})),
            Reply::text("third"),
        ],
        move |post| {
            let trigger = trigger.clone();
            let gate = gate.clone();
            async move {
                if post == Some(3) {
                    trigger.notify_one();
                    gate.notified().await;
                }
            }
        },
    ).await;
    let mut root = open(&dir, provider).await;
    activate(&mut root).await;
    run(
        &root,
        "a = subagents.create('alpha')
b = subagents.create('beta')
swarm.add(a,b)
swarm.add(a, b,topic='work')
swarm.add(a, b,topic='other')
swarm.submit('hold', to='alpha')",
    )
    .await;
    working_on_job(root.context.agents().unwrap(), "alpha").await;
    run(&root, "swarm.submit('first',topic='work')").await;
    tokio::time::timeout(Duration::from_secs(10), started.notified())
        .await
        .unwrap();
    run(
        &root,
        "second = swarm.submit('second',topic='work')
swarm.submit('third',topic='other')
assert a.queued == b.queued == 0
assert [t['agent'] for t in swarm.tasks(pending=True)] == ['alpha','beta',None,None]
assert swarm.read()[-1]['to'] == []",
    )
    .await;
    release.notify_one();
    tokio::time::timeout(Duration::from_secs(10), root.jobs_ready())
        .await
        .unwrap();
    assert!(root.jobs().take_notifications()[0].text.contains("drained"));
    run(
        &root,
        "assert a.jobs_running == 1
assert [t['agent'] for t in swarm.tasks()] == ['alpha','beta','beta','beta']
assert swarm.tasks(message=second)[0]['result'] == 'second'",
    )
    .await;
    std::fs::write(dir.path().join("release"), "go").unwrap();
    idle(&root).await;
    let page = root
        .context
        .agents()
        .unwrap()
        .board_page(None, supervisor::BoardCursor::Latest, "beta")
        .unwrap();
    assert_eq!(page.posts.len(), 4);
    assert_eq!(root.finish().await, Finish::default());
    assert_eq!(requests.lock().unwrap().len(), 7);
}

#[tokio::test]
async fn swarm_reassigns_waiting_submissions_when_owners_change() {
    let dir = TempDir::new("topic-owners");
    let (provider, _) = serve(
        dir.path(),
        vec![
            Reply::text("ready"),
            Reply::python("hold", &json!({"code":"slow = bg_run(['sleep','60'])"})),
            Reply::text("working"),
            Reply::python(
                "notify",
                &json!({"code":"swarm.submit('accepted', to='main')"}),
            ),
            Reply::text("done"),
        ],
    )
    .await;
    let mut root = open(&dir, provider).await;
    activate(&mut root).await;
    run(
        &root,
        "a = subagents.create('alpha')
b = subagents.create('beta')
swarm.add(a,b)
swarm.add(a,topic='work')
swarm.add(a,topic='obsolete')
swarm.add(a,topic='only')
swarm.submit('hold', to='alpha')",
    )
    .await;
    working_on_job(root.context.agents().unwrap(), "alpha").await;
    run(
        &root,
        "swarm.submit('transfer',topic='work')
swarm.submit('drop',topic='obsolete')
swarm.submit('cancel',topic='only')
swarm.remove(a, topic='obsolete')
swarm.add(b, topic='work')
swarm.remove(a, topic='work')
assert swarm.tasks()[1]['agent'] == 'beta'
assert swarm.tasks()[2]['state'] == 'stopped'
assert swarm.owners('work') == ['beta'] and 'alpha' in swarm.find() and a.jobs_running == 1",
    )
    .await;
    tokio::time::timeout(Duration::from_secs(10), root.jobs_ready())
        .await
        .unwrap();
    run(&root, "a.stop()").await;
    idle(&root).await;
    run(
        &root,
        "assert [t['state'] for t in swarm.tasks()] == ['stopped','completed','stopped','stopped']
assert not swarm.tasks(pending=True)",
    )
    .await;
    assert_eq!(root.finish().await, Finish::default());
}

#[tokio::test]
async fn swarm_prioritizes_corrections_and_tracks_queued_work() {
    let dir = TempDir::new("board-priority");
    let release = Arc::new(tokio::sync::Notify::new());
    let gate = release.clone();
    let started = Arc::new(tokio::sync::Notify::new());
    let trigger = started.clone();
    let (provider, requests) = crate::provider::mock::serve_with(
        dir.path(),
        ["ready", "initial", "correction", "next", "last"]
            .into_iter()
            .map(Reply::text)
            .collect(),
        move |post| {
            let gate = gate.clone();
            let trigger = trigger.clone();
            async move {
                if post == Some(1) {
                    trigger.notify_one();
                    gate.notified().await;
                }
            }
        },
    )
    .await;
    let mut root = open(&dir, provider).await;
    activate(&mut root).await;
    run(
        &root,
        "a=subagents.create('api')
swarm.add(a)
swarm.add(a,topic='checkout')
swarm.add(a,topic='unrelated')
swarm.submit('first request',topic='checkout')",
    )
    .await;
    tokio::time::timeout(Duration::from_secs(10), started.notified())
        .await
        .unwrap();
    run(
        &root,
        "swarm.submit('second request',topic='checkout',to='api')
swarm.submit('third request',topic='checkout')
urgent=swarm.submit('correction',topic='checkout',to='api',urgent=True)
assert a.queued==2
pending=swarm.tasks(pending=True)
assert pending[2]['agent'] is None
assert [t['state'] for t in pending]==['running','queued','queued','queued']
assert pending[-1]['urgent'] and pending[-1]['message']==urgent",
    )
    .await;
    let agents = root.context.agents().unwrap();
    assert_eq!(agents.pending_replies(), 0);
    assert!(!root.jobs().has_notifications());
    let revision = |name: &str| {
        agents
            .agent_rows(None, 10)
            .0
            .into_iter()
            .find_map(|r| match r {
                supervisor::AgentRow::Board {
                    topic: Some(t),
                    revision,
                    ..
                } if &*t == name => Some(revision),
                _ => None,
            })
            .unwrap()
    };
    let selected = revision("checkout");
    let other = revision("unrelated");
    release.notify_one();
    idle(&root).await;
    run(
        &root,
        "assert not swarm.tasks(pending=True)
assert [t['result'] for t in swarm.tasks()]==['initial','next','last','correction']
assert swarm.tasks(message=urgent)[0]['state']=='completed'",
    )
    .await;
    assert_ne!(revision("checkout"), selected);
    assert_eq!(revision("unrelated"), other);
    assert_eq!(root.finish().await, Finish::default());
    let requests = requests.lock().unwrap();
    assert_eq!(requests.len(), 5);
    for (request, expected) in requests[1..].iter().zip([
        "Swarm #1 from main · checkout\n\nfirst request",
        "Urgent · Swarm #4 from main · checkout\n\ncorrection",
        "Swarm #2 from main · checkout\n\nsecond request",
        "Swarm #3 from main · checkout\n\nthird request",
    ]) {
        assert!(
            request["messages"].as_array().unwrap().last().unwrap()["content"]
                .as_str()
                .unwrap()
                .ends_with(expected)
        );
    }
}

#[tokio::test]
async fn swarm_inspection_follows_recent_turns_and_expands_to_earlier_assignments() {
    let dir = TempDir::new("swarm-inspection");
    let (provider, requests) = serve(
        dir.path(),
        vec![
            Reply::text("ready"),
            Reply::text(&"log line\n".repeat(40000)),
            Reply::text("verified"),
            Reply::text("published"),
        ],
    )
    .await;
    let mut root = open(&dir, provider).await;
    activate(&mut root).await;
    run(&root, "swarm.add(subagents.create('worker'))\nswarm.submit('first assignment',to='worker')\nswarm.submit('second assignment',to='worker')").await;
    idle(&root).await;
    let agents = root.context.agents().unwrap();
    let worker = agents.get("worker").unwrap();
    let (recent, _) = agents
        .inspect(&worker, None, supervisor::InspectionScope::Recent)
        .unwrap();
    let assignments = |view: &supervisor::Inspection| {
        view.entries()
            .filter_map(|entry| match entry {
                crate::history::Entry::Message(Message::User(text)) => Some(text.to_string()),
                _ => None,
            })
            .collect::<Vec<_>>()
    };
    assert!(recent.partial());
    assert!(
        assignments(&recent)
            .first()
            .unwrap()
            .contains("second assignment")
    );
    run(&root, "swarm.submit('third assignment',to='worker')").await;
    idle(&root).await;
    let (updated, _) = agents
        .inspect(&worker, Some(recent), supervisor::InspectionScope::Recent)
        .unwrap();
    assert!(
        updated
            .appended()
            .unwrap()
            .iter()
            .any(|m| matches!(m,Message::User(text) if text.contains("third assignment")))
    );
    let (expanded, _) = agents
        .inspect(&worker, Some(updated), supervisor::InspectionScope::Full)
        .unwrap();
    assert!(!expanded.partial());
    assert!(expanded.appended().is_none());
    assert_eq!(assignments(&expanded).len(), 3);
    assert!(assignments(&expanded)[0].contains("first assignment"));
    assert_eq!(root.finish().await, Finish::default());
    assert_eq!(requests.lock().unwrap().len(), 4);
}

#[tokio::test]
async fn swarm_attaches_the_skill_on_each_command_without_changing_the_cached_prefix() {
    let dir = TempDir::new("runtime-activation");
    let (provider, requests) = serve(
        dir.path(),
        vec![
            Reply::text("ready"),
            Reply::text("ready"),
            Reply::text(&"evidence ".repeat(5000)),
            Reply::text("ready"),
            Reply::text("summary"),
            Reply::text("followed up"),
            Reply::text("reenabled"),
        ],
    )
    .await;
    let mut root = open(&dir, provider).await;
    run(&root, "assert 'swarm' not in __builtins__ and not hasattr(subagents, 'swarm')\nprior = subagents\nswarm = 'local'").await;
    for text in ["explain /swarm", "/swarming with examples"] {
        root.turn(text.to_owned().into(), |_: Event<'_>| {})
            .await
            .unwrap();
    }
    run(
        &root,
        "assert swarm == 'local' and not hasattr(prior,'swarm')",
    )
    .await;
    assert!(
        root.turn("/swarm".to_owned().into(), |_: Event<'_>| {})
            .await
            .is_err()
    );
    let before = root.journal.history().len();
    for text in ["/swarm inspect", "/swarm follow up"] {
        root.turn(text.to_owned().into(), |_: Event<'_>| {})
            .await
            .unwrap();
        run(&root, "assert swarm.me == 'main' and prior is subagents").await;
    }
    root.compact(|_: Event<'_>| {}).await.unwrap();
    root.turn("check results".to_owned().into(), |_: Event<'_>| {})
        .await
        .unwrap();
    {
        let captured = requests.lock().unwrap();
        assert_eq!(captured.len(), 6);
        let ordinary = &captured[0];
        let prefix = ordinary["messages"].as_array().unwrap();
        assert!(!ordinary["tools"].to_string().contains("swarm"));
        assert!(!prefix[0]["content"].to_string().contains("swarm"));
        for req in &captured[2..4] {
            let messages = req["messages"].as_array().unwrap();
            assert!(messages.starts_with(prefix));
            let skill = messages.last().unwrap()["content"].as_str().unwrap();
            assert!(skill.starts_with(r#"<skill name="swarm">"#));
        }
        let compacted = captured[5]["messages"].to_string();
        assert_eq!(compacted.matches("<skill ").count(), 1);
        for req in [&captured[2], &captured[3], &captured[5]] {
            assert_eq!(req["tools"], ordinary["tools"]);
            assert!(!req["messages"].to_string().contains("/agents"));
        }
    }
    run(&root, "saved = swarm.post\nswarm = None").await;
    run(&root, "assert swarm.me == 'main'").await;
    root.prefer(&Change::Subagents(false), |_: Event<'_>| {})
        .await
        .unwrap();
    run(&root, "assert 'swarm' not in __builtins__").await;
    let denied = python(&root, "saved('denied')").await;
    assert!(
        denied.is_error() && denied.text.contains("swarm access is disabled"),
        "{}",
        denied.text
    );
    root.turn("/swarm reenabled".to_owned().into(), |_: Event<'_>| {})
        .await
        .unwrap();
    assert!(!root.preferences().saved.subagents);
    run(&root, "assert swarm.me == 'main'").await;
    root.prefer(&Change::Subagents(true), |_: Event<'_>| {})
        .await
        .unwrap();
    run(&root, "assert swarm.read() == []").await;
    root.rewind(before, |_: Event<'_>| {}).await.unwrap();
    run(
        &root,
        "assert 'swarm' not in __builtins__ and not hasattr(subagents, 'swarm')",
    )
    .await;
    assert_eq!(root.finish().await, Finish::default());
}

#[tokio::test]
async fn swarm_introduces_roles_only_on_assignment_and_refreshes_the_team() {
    let dir = TempDir::new("swarm-introductions");
    let check = "assert swarm.me == 'api'
assert swarm.objective == 'Deliver the protocol'
try: swarm._request('set_objective', text='replacement')
except BartError: pass
else: raise AssertionError('peer changed objective')
assert swarm.find('verify') == {'qa': 'Verify protocol', 'qa-2': 'Verify storage'}
assert swarm.find('PROTOCOL verify') == {'qa': 'Verify protocol'}
assert swarm.find('verify', after='qa', limit=1) == {'qa-2': 'Verify storage'}
assert swarm.find(limit=1) == {'api': 'Build protocol'}
assert 'independent' not in swarm.find()
swarm.post('directory verified')";
    let (provider, requests) = serve(
        dir.path(),
        vec![
            Reply::text("ready"),
            Reply::python("check", &json!({"code":check})),
            Reply::text("verified"),
            Reply::text("continued"),
            Reply::text("refreshed"),
        ],
    )
    .await;
    let mut root = open(&dir, provider).await;
    activate(&mut root).await;
    run(
        &root,
        "a = subagents.create('api', role='Build protocol')
b = subagents.create('qa', role='Verify protocol')
c = subagents.create('qa-2', role='Verify storage')
d = subagents.create('independent', role='Unrelated work')
swarm.add(a, b, c)
assert swarm.objective is None
swarm.objective = 'Deliver the protocol'
swarm.add(b, c, topic='checks')
swarm.post('silent context', topic='notes')
assert a.role == 'Build protocol' and a.status == 'idle'
assert len(swarm.read()) == 1",
    )
    .await;
    assert_eq!(requests.lock().unwrap().len(), 1);
    run(&root, "swarm.submit('first',to='api')").await;
    idle(&root).await;
    run(
        &root,
        "assert swarm.read()[-1]['text'] == 'directory verified'
swarm.submit('next',to='api')",
    )
    .await;
    idle(&root).await;
    run(
        &root,
        "swarm.remove(c)\nswarm.add(d)\nswarm.add(d, topic='界'*2800)\nswarm.objective = 'Verify the rollout'",
    )
    .await;
    assert_eq!(requests.lock().unwrap().len(), 4);
    run(&root, "swarm.submit('last',to='api')").await;
    idle(&root).await;
    assert_eq!(root.finish().await, Finish::default());
    let captured = requests.lock().unwrap();
    assert_eq!(captured.len(), 5);
    let messages = |index: usize| captured[index]["messages"].as_array().unwrap();
    let delivery = |index: usize| {
        let message = messages(index).last().unwrap();
        assert_eq!(message["role"], "user");
        message["content"].as_str().unwrap()
    };
    let first = delivery(1);
    for expected in [
        "api",
        "Build protocol",
        "Deliver the protocol",
        "Topics: checks",
        "qa",
        "Verify protocol",
        "Verify storage",
        "first",
    ] {
        assert!(first.contains(expected), "{first}");
    }
    assert!(
        !first.contains("Unrelated work")
            && !first.contains("silent context")
            && !first.contains("notes")
    );
    assert!(!delivery(3).contains("Verify protocol"));
    assert!(delivery(4).contains("Verify the rollout"));
    assert!(delivery(4).contains("2 owned") && delivery(4).contains("swarm.topics()"));
    assert!(!delivery(4).contains('界'));
    assert!(delivery(4).contains("Unrelated work") && !delivery(4).contains("Verify storage"));
    assert!(first.find("Build protocol").unwrap() < first.find("first").unwrap());
    assert!(
        !messages(1)[0]["content"]
            .to_string()
            .contains("Build protocol")
    );
    for index in 2..captured.len() {
        assert_eq!(captured[1]["tools"], captured[index]["tools"]);
        assert!(messages(index).starts_with(messages(index - 1)));
    }
}

#[tokio::test]
async fn swarm_introduces_the_full_team_or_directory_after_resume() {
    let dir = TempDir::new("large-swarm");
    let runtime = delegation_runtime(&dir);
    let (provider, requests) = serve(dir.path(), vec![
        Reply::text("ready"),
        Reply::python("find", &json!({"code":"assert swarm.find('Lunar') == {'orbit': 'Lunar dynamics'}\nswarm.post('checked')"})),
        Reply::text("verified"),
        Reply::text("reviewed"),
        Reply::text("updated"),
    ]).await;
    let settings = settings(provider);
    let mut root = runtime
        .open(settings.clone(), Current::default(), SessionSource::New)
        .await
        .unwrap();
    let id = root.id().to_owned();
    activate(&mut root).await;
    run(
        &root,
        "swarm.objective = 'Check the lunar dataset'
orbit = subagents.create('orbit', role='Lunar dynamics')
qa = subagents.create('qa', role='Verify data')
others = [subagents.create(f'other-{i}', role='Unrelated math ' + 'x'*140) for i in range(32)]
swarm.add(orbit, qa, *others)
swarm.add(orbit, qa,topic='review')
assert swarm.tasks() == []
assert type(swarm.post('for reference',topic='review')) is int",
    )
    .await;
    assert_eq!(requests.lock().unwrap().len(), 1);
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
    run(&root,"assert swarm.find('math',after='other-8') == {'other-9':'Unrelated math ' + 'x'*140}\nassert type(swarm.submit('check samples',topic='review')) is int").await;
    idle(&root).await;
    run(
        &root,
        "assert swarm.read()[-1]['text']=='checked'\nswarm.submit('follow up',to='qa', topic='review')",
    )
    .await;
    idle(&root).await;
    run(
        &root,
        "swarm.objective = 'Updated goal: ' + 'y'*3200
swarm.submit('check again',to='qa')",
    )
    .await;
    idle(&root).await;
    run(
        &root,
        "swarm.objective = None\nassert swarm.objective is None",
    )
    .await;
    assert_eq!(root.finish().await, Finish::default());
    let captured = requests.lock().unwrap();
    assert_eq!(captured.len(), 5);
    let delivery = |i: usize| {
        captured[i]["messages"].as_array().unwrap().last().unwrap()["content"]
            .as_str()
            .unwrap()
    };
    for i in [1, 3] {
        let message = delivery(i);
        assert!(
            message.contains("Lunar dynamics") && message.contains("Verify data"),
            "{message}"
        );
        assert!(message.contains("Unrelated math") && message.contains("Check the lunar dataset"));
    }
    let fallback = delivery(4);
    assert!(fallback.contains("Updated goal") && fallback.contains("Verify data"));
    assert!(fallback.contains("Topics: review"));
    assert!(fallback.contains("34 workers") && fallback.contains("swarm.find()"));
    assert!(!fallback.contains("Unrelated math") && !fallback.contains("Lunar dynamics"));
}

#[tokio::test]
async fn swarm_auto_enables_subagents_for_session_without_saving_or_busting_cache() {
    let dir = TempDir::new("swarm-session-subagents");
    let config = dir.path().join("config");
    let disabled = crate::preferences::Preferences {
        subagents: false,
        ..Default::default()
    };
    disabled.save(&config).unwrap();
    let runtime = delegation_runtime(&dir);
    let (provider, requests) = serve(
        dir.path(),
        vec![
            Reply::text("plain"),
            Reply::text("swarm ready"),
            Reply::text("worker done"),
        ],
    )
    .await;
    let settings = settings(provider);
    let current = Current::load(&config).unwrap();
    assert!(!current.saved.subagents && !current.effective.subagents);
    let mut root = runtime
        .open(settings.clone(), current, SessionSource::New)
        .await
        .unwrap();
    let id = root.id().to_owned();
    run(
        &root,
        "assert 'subagents' not in __builtins__ and 'swarm' not in __builtins__",
    )
    .await;
    root.turn("hello".to_owned().into(), |_: Event<'_>| {})
        .await
        .unwrap();
    let before = root.journal.history().len();
    root.turn("/swarm inspect".to_owned().into(), |_: Event<'_>| {})
        .await
        .unwrap();
    assert!(
        !crate::preferences::Preferences::load(&config)
            .unwrap()
            .subagents
    );
    assert!(!root.preferences().saved.subagents);
    assert!(!root.preferences().effective.subagents);
    {
        let captured = requests.lock().unwrap();
        assert_eq!(captured.len(), 2);
        let ordinary = &captured[0];
        let swarm_req = &captured[1];
        assert_eq!(swarm_req["tools"], ordinary["tools"]);
        let tools = ordinary["tools"].to_string();
        assert!(!tools.contains("class subagents"));
        assert!(!tools.contains("swarm: Swarm"));
        assert!(!tools.contains("def wait(self"));
        let prefix = ordinary["messages"].as_array().unwrap();
        assert!(!prefix[0]["content"].to_string().contains("## Subagents"));
        let messages = swarm_req["messages"].as_array().unwrap();
        assert!(messages.starts_with(prefix));
        let skill = messages.last().unwrap()["content"].as_str().unwrap();
        assert!(skill.starts_with(r#"<skill name="swarm">"#));
    }
    run(
        &root,
        "qa = subagents.create('qa', role='Verify results')
swarm.add(qa)
swarm.submit('check result',to='qa')
assert swarm.me == 'main' and qa.role == 'Verify results'",
    )
    .await;
    idle(&root).await;
    run(
        &root,
        "assert [t['result'] for t in swarm.tasks()] == ['worker done']",
    )
    .await;
    assert_eq!(root.finish().await, Finish::default());
    drop(root);

    let record = runtime.sessions().resume(&id).unwrap();
    let resumed_prefs = Current::load(&config).unwrap();
    assert!(!resumed_prefs.saved.subagents);
    let mut resumed = runtime
        .open(
            settings,
            resumed_prefs,
            SessionSource::Resume(Box::new(record)),
        )
        .await
        .unwrap();
    run(
        &resumed,
        "assert swarm.me == 'main' and list(swarm.find()) == ['qa']",
    )
    .await;
    resumed.rewind(before, |_: Event<'_>| {}).await.unwrap();
    run(
        &resumed,
        "assert 'subagents' not in __builtins__ and 'swarm' not in __builtins__",
    )
    .await;
    resumed.context.set_turn_mode(crate::tool::TurnMode::Prompt(
        crate::tool::BackgroundJobs::Stop,
    ));
    assert!(
        resumed
            .turn("/swarm headless".to_owned().into(), |_: Event<'_>| {})
            .await
            .is_err()
    );
    assert_eq!(resumed.finish().await, Finish::default());
}

#[tokio::test]
async fn swarm_topics_are_lazy_and_ownership_is_incremental() {
    let dir = TempDir::new("swarm-ownership");
    let (provider, _requests) = serve(
        dir.path(),
        vec![
            Reply::text("ready"),
            Reply::text("qa ok"),
            Reply::text("urgent ok"),
        ],
    )
    .await;
    let mut root = open(&dir, provider).await;
    activate(&mut root).await;
    run(
        &root,
        "qa = subagents.create('qa', role='Verify build')
fixer = subagents.create('fixer', role='Patch')
assert not any(hasattr(swarm, m) for m in ('spawn','members','topic'))
for bad in (
    lambda: subagents.create('bad', 'work'),
    lambda: subagents.create('bad', ephemeral=True),
    lambda: swarm.add(qa,topic='review'),
    lambda: swarm.submit('work',topic='missing'),
    lambda: swarm.submit('work',topic='missing',to='missing'),
    lambda: swarm.post('work',topic='#invalid'),
):
    try: bad()
    except (BartError,TypeError): pass
    else: raise AssertionError('unexpected success')
assert swarm.topics() == [] and subagents.get('bad') is None
swarm.add(qa, fixer)
note = swarm.post('@qa silent', topic='notes')
assert swarm.topics() == ['notes'] and swarm.owners('notes') == []
assert not swarm.tasks(message=note) and not swarm.tasks()
swarm.add(qa, topic='review')
swarm.add(fixer, topic='review')
swarm.add(fixer, topic='patch')
assert swarm.owners('review') == ['fixer','qa']
swarm.remove(fixer, topic='review')
assert swarm.owners('review') == ['qa'] and 'fixer' in swarm.find()
work = swarm.submit('check build',topic='review')
assert type(work) is int and swarm.tasks(message=work)[0]['agent'] == 'qa'",
    )
    .await;
    idle(&root).await;
    run(
        &root,
        "swarm.add(qa, topic='patch')
swarm.remove(qa)
assert swarm.owners('review') == [] and swarm.owners('patch') == ['fixer']
assert swarm.find() == {'fixer':'Patch'}
swarm.submit('fix now', to='fixer', topic='review', urgent=True)
assert fixer.name == 'fixer'",
    )
    .await;
    idle(&root).await;
    run(
        &root,
        "tasks = swarm.tasks()
assert [(t['agent'], t['state'], t['urgent'], t['result']) for t in tasks] == [
    ('qa', 'completed', False, 'qa ok'),
    ('fixer', 'completed', True, 'urgent ok'),
]",
    )
    .await;
    assert_eq!(root.finish().await, Finish::default());
}

#[tokio::test]
async fn swarm_malformed_args_preserve_python_and_subagent_handles_stay_live() {
    let dir = TempDir::new("swarm-validation-live");
    let mut delayed = Reply::text("slow");
    delayed.delay = Duration::from_secs(10);
    let (provider, _) = serve(
        dir.path(),
        vec![
            Reply::text("ready"),
            Reply::text("literal ok"),
            Reply::text("task one"),
            delayed,
        ],
    )
    .await;
    let mut root = open(&dir, provider).await;
    activate(&mut root).await;
    run(
        &root,
        "sentinel = 42
w = subagents.create('w')
swarm.add(w)
for obsolete in (lambda: swarm.post('hi', to='w'), lambda: swarm.submit('review', 'hi')):
    try: obsolete()
    except TypeError: pass
    else: raise AssertionError('expected TypeError')
for bad in (
    lambda: setattr(swarm, 'objective', ' '),
    lambda: setattr(swarm, 'objective', 'x'*8192),
    lambda: swarm.submit('hi'),
    lambda: swarm.submit('hi', to=[], topic='review'),
    lambda: swarm.submit('hi', topic='review', urgent=True),
    lambda: swarm.submit('hi', to='w', urgent=1),
    lambda: swarm.tasks(pending=1),
    lambda: swarm.tasks(message='1'),
    lambda: swarm.tasks(message=True),
    lambda: swarm.add(w, topic=123),
    lambda: swarm.remove(w, topic=123),
    lambda: subagents.create('other', provider='chatgpt'),
):
    try: bad()
    except BartError: pass
    else: raise AssertionError('expected BartError')
assert sentinel == 42
swarm.remove(w)
t = w.ask('/swarm literal prompt')",
    )
    .await;
    idle(&root).await;
    let events = root.context.jobs.take_notifications();
    assert!(
        events.iter().any(|note| note.text.contains("literal ok")),
        "{events:?}"
    );
    run(
        &root,
        "h = subagents.get('w')
assert h.task is None
t1 = w.ask('first')",
    )
    .await;
    idle(&root).await;
    run(
        &root,
        "t2 = w.ask('second')
assert h.task == t2
h.stop()",
    )
    .await;
    idle(&root).await;
    run(&root, "assert h.task is None").await;
    assert_eq!(root.finish().await, Finish::default());
}

#[tokio::test]
async fn swarm_usage_rolls_up_and_fork_clones_agents_and_board_independently() {
    let dir = TempDir::new("swarm-usage-fork");
    let mut worker_reply = Reply::text("worker done");
    worker_reply.chunks.push(json!({
        "choices": [],
        "usage": {"prompt_tokens": 120, "completion_tokens": 77}
    }));
    let (provider, _) = serve(
        dir.path(),
        vec![
            Reply::text("ready"),
            worker_reply,
            Reply::text("after wake"),
            Reply::text("fork worker"),
        ],
    )
    .await;
    let alias = dir.path().join("alias");
    std::os::unix::fs::symlink(dir.path(), &alias).unwrap();
    let runtime = crate::Runtime::from_services(
        dir.path().into(),
        alias,
        Services::new(dir.path().join("auth.json")),
    );
    let mut root = runtime
        .open(
            settings(provider.clone()),
            Current::default(),
            SessionSource::New,
        )
        .await
        .unwrap();
    activate(&mut root).await;
    run(
        &root,
        "api = subagents.create('api', role='API work')
swarm.add(api)
first_post = swarm.submit('build endpoint', to='api')",
    )
    .await;
    idle(&root).await;
    root.turn("continue".to_owned().into(), |_: Event<'_>| {})
        .await
        .unwrap();
    assert_eq!(root.accounting().usage.output_tokens, Some(77));

    let plan = runtime
        .prepare(settings(provider), Arc::default())
        .await
        .unwrap();
    let mut forked = root.fork(plan).await.unwrap();
    assert_ne!(forked.id(), root.id());
    run(
        &forked,
        "assert 'api' in swarm.find()
posts = swarm.read()
assert len(posts) == 1 and posts[0]['text'] == 'build endpoint'
second_post = swarm.submit('fork follow-up', to='api')
assert second_post > posts[0]['id']",
    )
    .await;
    idle(&forked).await;
    run(&root, "assert len(swarm.read()) == 1").await;
    assert_eq!(forked.finish().await, Finish::default());
    assert_eq!(root.finish().await, Finish::default());
}

#[tokio::test]
async fn forked_worker_has_a_distinct_provider_session_that_survives_resume() {
    use crate::provider::{Custom, CustomUpdate, HttpProtocol};

    let dir = TempDir::new("swarm-fork-identity");
    let protocol = HttpProtocol::Responses;
    let replies = ["ready", "source answer", "fork answer", "resumed answer"]
        .map(|text| protocol_reply(protocol, text));
    let (mock, requests) = serve(dir.path(), replies.into()).await;
    CustomUpdate::prepare(
        dir.path(),
        "mock",
        Some(Custom {
            protocol,
            url: mock.endpoint().unwrap().to_string(),
            key: false,
        }),
    )
    .await
    .unwrap()
    .save()
    .unwrap();
    let settings = settings(Provider::named("mock", dir.path()).unwrap());
    let runtime = delegation_runtime(&dir);
    let mut root = runtime
        .open(settings.clone(), Current::default(), SessionSource::New)
        .await
        .unwrap();
    let id = root.id().to_owned();
    activate(&mut root).await;
    run(
        &root,
        "a = subagents.create('api')
swarm.add(a)
swarm.add(a, topic='work')
swarm.submit('start', to='api')",
    )
    .await;
    idle(&root).await;
    let generation = root
        .context
        .agents()
        .unwrap()
        .get("api")
        .unwrap()
        .generation;
    assert_eq!(root.finish().await, Finish::default());
    drop(root);

    let mut fork_id = None;
    for post in ["continue", "finish"] {
        let source = match fork_id.as_deref() {
            None => SessionSource::Fork(id.clone()),
            Some(branch) => {
                SessionSource::Resume(Box::new(runtime.sessions().resume(branch).unwrap()))
            }
        };
        let mut branch = runtime
            .open(settings.clone(), Current::default(), source)
            .await
            .unwrap();
        assert_eq!(
            branch
                .context
                .agents()
                .unwrap()
                .get("api")
                .unwrap()
                .generation,
            generation
        );
        run(
            &branch,
            &format!(
                "assert swarm.owners('work') == ['api']
swarm.submit('{post}', to='api')"
            ),
        )
        .await;
        idle(&branch).await;
        assert_eq!(branch.finish().await, Finish::default());
        fork_id = Some(branch.id().to_owned());
    }

    let requests = requests.lock().unwrap();
    assert_eq!(requests.len(), 4);
    let keys: Vec<_> = requests
        .iter()
        .map(|r| r["prompt_cache_key"].as_str().unwrap())
        .collect();
    assert_eq!(keys[0], id);
    assert_ne!(keys[0], keys[1]);
    assert_ne!(Some(keys[2]), fork_id.as_deref());
    assert_ne!(keys[1], keys[2]);
    assert_eq!(keys[2], keys[3]);
    assert!(requests[2]["input"].to_string().contains("source answer"));
    assert!(requests[3]["input"].to_string().contains("fork answer"));
}

async fn gated_swarm(dir: &TempDir, replies: Vec<Reply>) -> (Session, Arc<tokio::sync::Notify>) {
    let release = Arc::new(tokio::sync::Notify::new());
    let gate = release.clone();
    let (provider, _) = crate::provider::mock::serve_with(dir.path(), replies, move |post| {
        let gate = gate.clone();
        async move {
            if post == Some(1) {
                gate.notified().await;
            }
        }
    })
    .await;
    let mut root = open(dir, provider).await;
    activate(&mut root).await;
    run(&root, "a = subagents.create('api')\nswarm.add(a)").await;
    (root, release)
}

#[tokio::test]
async fn fork_settles_the_latest_name_and_refuses_a_failed_recording() {
    let dir = TempDir::new("fork-recording");
    let (provider, _) = serve(dir.path(), vec![Reply::text("answer")]).await;
    let runtime = delegation_runtime(&dir);
    let prepare = || runtime.prepare(settings(provider.clone()), Arc::default());
    let mut root = prepare()
        .await
        .unwrap()
        .open(SessionSource::New)
        .await
        .unwrap();
    let id = root.id().to_owned();
    root.turn("question".to_owned().into(), |_: Event<'_>| {})
        .await
        .unwrap();
    root.journal.rename("latest".into()).await;
    let mut branch = root.fork(prepare().await.unwrap()).await.unwrap();
    assert_eq!(branch.journal().name(), Some("latest (fork)"));
    assert_eq!(branch.finish().await, Finish::default());

    assert_eq!(root.finish().await, Finish::default());
    let path = runtime.sessions().record(&id).unwrap();
    root.journal = Journal::new(Some(crate::record::Recorder::read_only(&path)));
    root.journal.rename("unsaved".into()).await;
    let result = root.fork(prepare().await.unwrap()).await;
    assert!(
        matches!(result, Err(crate::runtime::StartError::Failed(reason)) if reason.contains("recording stopped"))
    );
    assert_eq!(runtime.sessions().list_here().unwrap().len(), 2);
}

#[tokio::test]
async fn fork_waits_for_agent_work_and_accepts_idle_members() {
    let dir = TempDir::new("swarm-fork-busy");
    let (mut root, release) = gated_swarm(
        &dir,
        vec![
            Reply::text("ready"),
            Reply::text("done"),
            Reply::text("summary"),
        ],
    )
    .await;
    let runtime = delegation_runtime(&dir);
    let prepare = || runtime.prepare(root.settings().clone(), Arc::default());
    let blocked = prepare().await.unwrap();
    let allowed = prepare().await.unwrap();
    let view = root.view();
    assert!(matches!(
        prepare()
            .await
            .unwrap()
            .open(SessionSource::Fork(view.id().to_owned()))
            .await,
        Err(crate::runtime::StartError::Locked { id }) if id == view.id()
    ));
    run(&root, "swarm.submit('first', to='api')").await;
    let result = root.fork(blocked).await;
    assert!(
        matches!(result, Err(crate::runtime::StartError::Busy(reason)) if reason.contains("api"))
    );
    release.notify_one();
    idle(&root).await;
    root.wake(|_: Event<'_>| {}).await.unwrap();
    let mut branch = root.fork(allowed).await.unwrap();
    run(
        &branch,
        "assert 'api' in swarm.find() and swarm.tasks()[0]['result']=='done'",
    )
    .await;
    assert_eq!(branch.finish().await, Finish::default());
    assert_eq!(root.finish().await, Finish::default());
}

async fn check_batch_usage(queued: bool) {
    let dir = TempDir::new("swarm-batch-usage");
    let mut first = Reply::text("first");
    first
        .chunks
        .push(json!({"choices": [], "usage": {"prompt_tokens": 120, "completion_tokens": 77}}));
    let mut second = Reply::text("second");
    second
        .chunks
        .push(json!({"choices": [], "usage": {"prompt_tokens": 30, "completion_tokens": 11}}));
    let (mut root, release) = gated_swarm(
        &dir,
        vec![Reply::text("ready"), first, second, Reply::text("root")],
    )
    .await;
    run(&root, "swarm.submit('first', to='api')").await;
    if !queued {
        release.notify_one();
        idle(&root).await;
    }
    run(&root, "swarm.submit('second', to='api')").await;
    if queued {
        release.notify_one();
    }
    idle(&root).await;
    run(
        &root,
        "assert [t['result'] for t in swarm.tasks()] == ['first','second']",
    )
    .await;
    if queued {
        root.turn("continue".to_owned().into(), |_: Event<'_>| {})
            .await
            .unwrap();
        assert_eq!(root.accounting().usage.output_tokens, Some(88));
    }
    assert_eq!(root.finish().await, Finish::default());
    assert_eq!(root.accounting().usage.output_tokens, Some(88));
}

#[tokio::test]
async fn queued_assignments_each_contribute_usage() {
    Box::pin(check_batch_usage(true)).await;
}

#[tokio::test]
async fn unread_completion_usage_carries_into_next_batch() {
    Box::pin(check_batch_usage(false)).await;
}

#[tokio::test]
async fn rewind_preserves_explicit_delegation_suspension() {
    let dir = TempDir::new("swarm-rewind");
    let (provider, _) = serve(
        dir.path(),
        vec![Reply::text("ready"), Reply::text("answer")],
    )
    .await;
    let mut root = open(&dir, provider).await;
    activate(&mut root).await;
    let at = root.journal.history().len();
    root.turn("next".to_owned().into(), |_: Event<'_>| {})
        .await
        .unwrap();
    root.prefer(&Change::Subagents(false), |_: Event<'_>| {})
        .await
        .unwrap();
    run(&root, "assert 'swarm' not in __builtins__").await;
    root.rewind(at, |_: Event<'_>| {}).await.unwrap();
    assert!(!root.preferences().effective.subagents);
    run(
        &root,
        "assert 'swarm' not in __builtins__ and 'subagents' not in __builtins__",
    )
    .await;
    assert_eq!(root.finish().await, Finish::default());
}

#[tokio::test]
async fn temporary_worker_unavailability_preserves_ownership() {
    let dir = TempDir::new("swarm-transient");
    let (provider, _) = serve(dir.path(), vec![Reply::text("ready")]).await;
    let runtime = delegation_runtime(&dir);
    let settings = settings(provider);
    let mut root = runtime
        .open(settings.clone(), Current::default(), SessionSource::New)
        .await
        .unwrap();
    let id = root.id().to_owned();
    activate(&mut root).await;
    run(
        &root,
        "a = subagents.create('alpha')
swarm.add(a)
swarm.add(a, topic='work')
assert swarm.owners('work') == ['alpha']",
    )
    .await;
    let generation = root
        .context
        .agents()
        .unwrap()
        .get("alpha")
        .unwrap()
        .generation;
    assert_eq!(root.finish().await, Finish::default());
    drop(root);
    let path = runtime
        .sessions()
        .dir(&id)
        .join("agents")
        .join(generation)
        .join("session.jsonl");
    let temp = path.with_file_name("unavailable");
    std::fs::rename(&path, &temp).unwrap();
    assert!(runtime.sessions().fork(&id, None).is_err());
    let r = runtime.sessions().resume(&id).unwrap();
    let mut second = runtime
        .open(
            settings.clone(),
            Current::default(),
            SessionSource::Resume(Box::new(r)),
        )
        .await
        .unwrap();
    assert_eq!(second.finish().await, Finish::default());
    drop(second);
    std::fs::rename(&temp, &path).unwrap();
    let r = runtime.sessions().resume(&id).unwrap();
    let mut third = runtime
        .open(
            settings,
            Current::default(),
            SessionSource::Resume(Box::new(r)),
        )
        .await
        .unwrap();
    run(
        &third,
        "assert subagents.get('alpha') is not None
assert swarm.owners('work') == ['alpha']",
    )
    .await;
    assert_eq!(third.finish().await, Finish::default());
}

#[tokio::test]
async fn ownership_removal_reassigns_stranded_work() {
    let dir = TempDir::new("swarm-stranded");
    let (provider, _) = serve(dir.path(), vec![
        Reply::text("ready"),
        Reply::python("hold_a", &json!({"code":"slow = bg_run(['sleep','60'])"})),
        Reply::text("first"),
        Reply::python("hold_b", &json!({"code":"slow = bg_run(['sh','-c','while [ ! -e release ]; do sleep .01; done'])"})),
        Reply::text("second"),
        Reply::text("third"),
    ]).await;
    let mut root = open(&dir, provider).await;
    activate(&mut root).await;
    run(
        &root,
        "a = subagents.create('alpha')
b = subagents.create('beta')
swarm.add(a, b)
swarm.add(a, b, topic='work')
swarm.submit('one', to='alpha')",
    )
    .await;
    let agents = root.context.agents().unwrap();
    working_on_job(agents, "alpha").await;
    run(&root, "swarm.submit('two',to='beta')").await;
    working_on_job(agents, "beta").await;
    run(&root, "swarm.submit('third',topic='work')\na.stop()").await;
    tokio::time::timeout(Duration::from_secs(10), async {
        while agents.active() != 1 {
            agents.changed().await;
        }
    })
    .await
    .unwrap();
    run(
        &root,
        "swarm.remove(b,topic='work')\nassert swarm.owners('work')==['alpha']",
    )
    .await;
    std::fs::write(dir.path().join("release"), b"").unwrap();
    idle(&root).await;
    run(
        &root,
        "assert swarm.tasks()[-1]['state']=='completed',swarm.tasks()",
    )
    .await;
    assert_eq!(root.finish().await, Finish::default());
}

#[tokio::test]
async fn failed_result_recovery_reassigns_waiting_work() {
    let dir = TempDir::new("swarm-recover");
    let (mut root, release) = gated_swarm(
        &dir,
        vec![
            Reply::text("ready"),
            Reply::text("first"),
            Reply::text("second"),
        ],
    )
    .await;
    run(&root, "swarm.add(a, topic='work')").await;
    let db = rusqlite::Connection::open(
        root.context
            .artifacts()
            .dir()
            .with_file_name("swarm.sqlite3"),
    )
    .unwrap();
    db.execute_batch("CREATE TRIGGER reject_result BEFORE UPDATE ON tasks WHEN new.state IN ('completed','failed') BEGIN SELECT RAISE(ABORT, 'cannot write'); END;").unwrap();
    run(
        &root,
        "swarm.submit('first',to='api')\nswarm.submit('second',topic='work')",
    )
    .await;
    release.notify_one();
    idle(&root).await;
    db.execute_batch("DROP TRIGGER reject_result;").unwrap();
    run(&root, "assert swarm.tasks()[0]['state']=='failed'").await;
    idle(&root).await;
    run(
        &root,
        "assert swarm.tasks()[-1]['state']=='completed',swarm.tasks()",
    )
    .await;
    assert_eq!(root.finish().await, Finish::default());
}

#[tokio::test]
async fn cancelled_followup_preserves_completion_wake() {
    let dir = TempDir::new("swarm-cancel");
    let (mut root, release) = gated_swarm(
        &dir,
        vec![
            Reply::text("ready"),
            Reply::text("first"),
            Reply::python("hold", &json!({"code":"slow = bg_run(['sleep','60'])"})),
            Reply::text("second"),
        ],
    )
    .await;
    run(
        &root,
        "swarm.submit('first', to='api')\nswarm.submit('second', to='api')",
    )
    .await;
    release.notify_one();
    working_on_job(root.context.agents().unwrap(), "api").await;
    run(&root, "a.stop()").await;
    idle(&root).await;
    run(
        &root,
        "assert [t['state'] for t in swarm.tasks()] == ['completed', 'stopped']",
    )
    .await;
    assert!(
        root.context.jobs.has_notifications(),
        "no wake after one success and one cancellation"
    );
    assert_eq!(root.finish().await, Finish::default());
}
