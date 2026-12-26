use super::*;
use std::time::Duration;

fn fixture(dir: &std::path::Path, provider: crate::provider::Provider) -> Session {
    Session::new_ephemeral(
        reqwest::Client::new(),
        crate::runtime::Services::new(dir.join("auth.json")),
        Settings {
            provider,
            model: "m".into(),
            reasoning_effort: None,
        },
        crate::preferences::Current::default(),
        crate::tool::test_support::context(dir, crate::tool::Confinement::Unrestricted, 1000),
        "fixture".into(),
    )
}

#[tokio::test]
async fn interrupt_before_input_acceptance_only_commits_the_retry() {
    tokio::time::timeout(Duration::from_secs(5), async {
        let dir = crate::tool::test_support::TempDir::new("session-resend-before-accept");
        let (entered, release) = (
            Arc::new(tokio::sync::Notify::new()),
            Arc::new(tokio::sync::Notify::new()),
        );
        let gates = (entered.clone(), release.clone());
        let mut first = true;
        let (provider, requests) = crate::provider::mock::serve_with(
            dir.path(),
            vec![crate::provider::mock::Reply::text("answer")],
            move |index| {
                let wait = index.is_none() && std::mem::take(&mut first);
                let (entered, release) = gates.clone();
                async move {
                    if wait {
                        entered.notify_one();
                        release.notified().await;
                    }
                }
            },
        )
        .await;
        let mut session = fixture(dir.path(), provider);
        let (queue, mut events) = Events::channel();
        let (handle, signal) =
            connect(&session, CancellationToken::new(), CancellationToken::new());
        let task = tokio::spawn(async move {
            let mut report = Report::interactive(&queue);
            drive_session(
                &mut session,
                Source::Interactive(&queue),
                Some(signal),
                &mut report,
            )
            .await
            .unwrap();
            session.journal().user_messages()
        });
        let first = handle
            .submit("same prompt".to_owned().into(), Delivery::Send)
            .unwrap();
        entered.notified().await;
        let second = handle
            .submit("same prompt".to_owned().into(), Delivery::Steer)
            .unwrap();
        handle.interrupt(true);
        'boundary: loop {
            for event in events.recv().await.unwrap() {
                match event {
                    Event::Delivering { .. } => panic!("unaccepted input reached the transcript"),
                    Event::Interrupted {
                        resend: true,
                        rejected,
                    } => {
                        assert!(rejected.is_empty());
                        break 'boundary;
                    }
                    _ => {}
                }
            }
        }
        assert!(requests.lock().unwrap().is_empty());
        release.notify_one();

        let mut delivered = Vec::new();
        let mut steered = Vec::new();
        let mut started = false;
        'ended: loop {
            for event in events.recv().await.unwrap() {
                match event {
                    Event::Delivering { text, .. } => delivered.push(text),
                    Event::Started(Some(id)) => {
                        assert!(id.matches(&first));
                        started = true;
                    }
                    Event::Steered(input) => {
                        assert!(second.id().matches(&input));
                        steered.push(input.text.clone());
                    }
                    Event::Ended { error, .. } => {
                        assert!(error.is_none(), "{error:?}");
                        break 'ended;
                    }
                    _ => {}
                }
            }
        }
        assert!(started);
        assert_eq!(delivered, ["same prompt"]);
        assert_eq!(steered, ["same prompt"]);
        drop(handle);
        let history = task.await.unwrap();
        assert_eq!(history.len(), 2);
        assert!(history.iter().all(|(_, text)| &**text == "same prompt"));
        assert_eq!(requests.lock().unwrap().len(), 1);
    })
    .await
    .unwrap();
}

#[tokio::test]
async fn interrupt_survives_backpressure_and_returns_pending_input() {
    tokio::time::timeout(Duration::from_secs(5), async {
        let dir = crate::tool::test_support::TempDir::new("session-boundary");
        let (session, entered, _release) = stalled(dir.path()).await;
        let (mut driver, handle, mut events) = spawn(session);
        handle
            .submit("first".to_owned().into(), Delivery::Send)
            .unwrap();
        entered.await.unwrap();
        handle
            .submit("late".to_owned().into(), Delivery::Steer)
            .unwrap();
        for _ in 0..MAX_COMMANDS {
            handle.send(Command::Messages).unwrap();
        }
        assert!(matches!(
            handle.send(Command::Messages),
            Err(RejectedCommand {
                command: Command::Messages,
                reason: Error::Full,
            })
        ));
        assert_eq!(
            handle.prefer(Change::WaitForReset(false)).await,
            Err(Error::Busy)
        );
        handle.interrupt(false);
        let mut refusals = 0;
        'events: loop {
            for event in events.recv().await.unwrap() {
                match event {
                    Event::Interrupted {
                        resend: false,
                        rejected,
                    } => {
                        assert_eq!(rejected, [Input::from("late".to_owned())]);
                        break 'events;
                    }
                    Event::Notice(_) => refusals += 1,
                    Event::Ended { .. } => panic!("turn completed instead of interrupting"),
                    _ => {}
                }
            }
        }
        assert_eq!(refusals, MAX_COMMANDS);
        assert!(handle.pending().is_empty());
        assert_eq!(driver.stop().await.unwrap(), agent::Finish::default());
        let Err(rejected) = handle.submit("closed".to_owned().into(), Delivery::Send) else {
            panic!("accepted input after stop");
        };
        assert_eq!(rejected.reason, agent::InputError::Closed);
        assert_eq!(rejected.input.text, "closed");
    })
    .await
    .unwrap();
}

async fn stalled(dir: &std::path::Path) -> (Session, oneshot::Receiver<()>, oneshot::Sender<()>) {
    use crate::provider::mock::{Reply, serve_with};

    let (started, entered) = oneshot::channel();
    let (release, wait) = oneshot::channel();
    let mut gate = Some((started, wait));
    let (provider, _) = serve_with(
        dir,
        vec![Reply::text("interrupted"), Reply::text("answer")],
        move |index| {
            let gate = index.and_then(|_| gate.take());
            async move {
                if let Some((started, wait)) = gate {
                    started.send(()).unwrap();
                    let _ = wait.await;
                }
            }
        },
    )
    .await;

    (fixture(dir, provider), entered, release)
}

struct Reader {
    input: mpsc::Receiver<Request>,
    rejected: Vec<Cause>,
}

impl Script for Reader {
    async fn next(&mut self) -> Result<Option<Request>, String> {
        Ok(self.input.recv().await)
    }
    fn rejected(&mut self, request: Cause, _: &str) -> Result<(), String> {
        self.rejected.push(request);
        Ok(())
    }
}

#[tokio::test]
async fn only_explicit_interrupt_rejects_outstanding_script_input() {
    tokio::time::timeout(Duration::from_secs(5), async {
        for explicit in [false, true] {
            let dir = crate::tool::test_support::TempDir::new("session-script");
            let (mut session, entered, release) = stalled(dir.path()).await;
            let (sender, input) = mpsc::channel(4);
            let mut reader = Reader {
                input,
                rejected: Vec::new(),
            };
            let write = async move {
                sender
                    .send(Request::User("first".to_owned().into()))
                    .await
                    .unwrap();
                entered.await.unwrap();
                sender
                    .send(Request::User("next".to_owned().into()))
                    .await
                    .unwrap();
                sender.send(Request::Compact).await.unwrap();
                if explicit {
                    sender.send(Request::Interrupt).await.unwrap();
                }
            };
            let mut transcript = Vec::new();
            let run = script(&mut session, &mut reader, |update| {
                match update {
                    Update::Started(Cause::User) => transcript.push("user"),
                    Update::Done {
                        outcome: Completion::Interrupted,
                        ..
                    } => transcript.push("interrupted"),
                    Update::Event(_) => {}
                    _ => panic!("unexpected update"),
                }
                Ok(())
            });
            let (result, ()) = tokio::join!(run, write);
            result.unwrap();
            assert_eq!(transcript, ["user", "interrupted"]);
            if explicit {
                assert_eq!(reader.rejected, [Cause::Compact, Cause::User]);
            } else {
                assert_eq!(reader.rejected, [Cause::Compact]);
            }
            release.send(()).unwrap();
            session
                .turn("later".to_owned().into(), |_: agent::Event<'_>| {})
                .await
                .unwrap();
            let history = session.journal().user_messages();
            assert_eq!(
                history
                    .iter()
                    .map(|(_, text)| text.as_ref())
                    .collect::<Vec<_>>(),
                ["first", "later"]
            );
            assert_eq!(session.finish().await, agent::Finish::default());
        }
    })
    .await
    .unwrap();
}

#[tokio::test]
async fn late_input_and_follow_ups_advance_without_a_frontend_handshake() {
    use crate::provider::mock::{Reply, serve_with};
    tokio::time::timeout(Duration::from_secs(10), async {
        let dir = crate::tool::test_support::TempDir::new("late-start");
        let entered = Arc::new(tokio::sync::Notify::new());
        let release = Arc::new(tokio::sync::Notify::new());
        let (e, r) = (entered.clone(), release.clone());
        let (provider, requests) = serve_with(
            dir.path(),
            vec![Reply::text("a"), Reply::text("b"), Reply::text("c")],
            move |idx| {
                let (e, r) = (e.clone(), r.clone());
                async move {
                    if idx == Some(0) {
                        e.notify_one();
                        r.notified().await;
                    }
                }
            },
        )
        .await;
        let mut session = fixture(dir.path(), provider);
        session
            .rename("fixture", |_: agent::Event<'_>| {})
            .await
            .unwrap();
        let (mut driver, handle, mut events) = spawn(session);
        handle
            .submit("first".to_owned().into(), Delivery::Send)
            .unwrap();
        entered.notified().await;
        handle
            .submit("last".to_owned().into(), Delivery::FollowUp)
            .unwrap();
        handle
            .submit("second".to_owned().into(), Delivery::Steer)
            .unwrap();
        release.notify_one();
        let mut turns = Vec::new();
        let mut ended = 0;
        while ended < 3 {
            for event in events.recv().await.unwrap() {
                match event {
                    Event::Delivering { text, .. } => turns.push(text),
                    Event::Ended { error, .. } => {
                        assert!(error.is_none(), "{error:?}");
                        ended += 1;
                    }
                    _ => {}
                }
            }
        }
        assert_eq!(turns, ["first", "second", "last"]);
        assert!(handle.pending().is_empty());
        assert_eq!(requests.lock().unwrap().len(), 3);
        assert_eq!(driver.stop().await.unwrap(), agent::Finish::default());
    })
    .await
    .unwrap();
}

#[tokio::test]
async fn script_stops_before_requesting_more_work_when_its_sink_closes() {
    use crate::provider::mock::{Reply, serve};
    for during_stream in [false, true] {
        let dir = crate::tool::test_support::TempDir::new("script-sink");
        let (provider, requests) = serve(
            dir.path(),
            vec![
                Reply::python("p", &serde_json::json!({"code":"print(42*21)"})),
                Reply::text("done"),
            ],
        )
        .await;
        let mut session = fixture(dir.path(), provider);
        let (tx, input) = mpsc::channel(1);
        let mut rx = Reader {
            input,
            rejected: Vec::new(),
        };
        tx.send(Request::User("anything".to_owned().into()))
            .await
            .unwrap();
        let mut failed = false;
        let result = tokio::time::timeout(
            Duration::from_secs(10),
            script(&mut session, &mut rx, |update| {
                assert!(!failed);
                if matches!(
                    (during_stream, update),
                    (false, Update::Event(agent::Event::InputAccepted(_)))
                        | (true, Update::Event(agent::Event::Responded(_)))
                ) {
                    failed = true;
                    return Err("sink closed".into());
                }
                Ok(())
            }),
        )
        .await
        .unwrap();
        assert_eq!(result, Err("sink closed".into()));
        assert_eq!(requests.lock().unwrap().len(), usize::from(during_stream));
        assert_eq!(session.finish().await, agent::Finish::default());
    }
}

#[tokio::test]
async fn input_cannot_pass_a_model_switch_before_the_first_request() {
    use crate::provider::mock::{Reply, serve};
    tokio::time::timeout(Duration::from_secs(10), async {
        for delivery in [Delivery::Steer, Delivery::Send] {
            let dir = crate::tool::test_support::TempDir::new("ordered-switch");
            let (provider, requests) =
                serve(dir.path(), vec![Reply::text("one"), Reply::text("two")]).await;
            let mut session = fixture(dir.path(), provider.clone());
            session
                .rename("named", |_: agent::Event<'_>| {})
                .await
                .unwrap();
            let (mut driver, handle, mut events) = spawn(session);
            handle
                .submit("first".to_owned().into(), Delivery::Send)
                .unwrap();
            handle
                .send(Command::Switch(Settings {
                    provider,
                    model: "fixture".into(),
                    reasoning_effort: None,
                }))
                .unwrap();
            handle.submit("second".to_owned().into(), delivery).unwrap();
            let mut refused = false;
            let mut delivered = Vec::new();
            let mut completed = 0;
            while completed < 2 {
                for ev in events.recv().await.unwrap() {
                    match ev {
                        Event::Steered(_) => panic!("input passed the switch"),
                        Event::Switched(result) => {
                            let error = result.unwrap_err();
                            assert!(error.contains("running"), "{error}");
                            refused = true;
                        }
                        Event::Delivering { text, .. } => {
                            assert!(refused || text == "first");
                            delivered.push(text);
                        }
                        Event::Ended { error, .. } => {
                            assert!(error.is_none(), "{error:?}");
                            completed += 1;
                        }
                        _ => {}
                    }
                }
            }
            assert_eq!(delivered, ["first", "second"]);
            assert_eq!(driver.stop().await.unwrap(), agent::Finish::default());
            let requests = requests.lock().unwrap();
            assert_eq!(requests.len(), 2);
            assert!(requests.iter().all(|request| request["model"] == "m"));
        }
    })
    .await
    .unwrap();
}

#[tokio::test]
async fn interrupt_only_cancels_an_already_queued_compaction() {
    tokio::time::timeout(Duration::from_secs(5), async {
        let dir = crate::tool::test_support::TempDir::new("queued-compact");
        let (provider, _) = crate::provider::mock::serve(
            dir.path(),
            vec![crate::provider::mock::Reply::text("unused")],
        )
        .await;
        let (mut driver, handle, mut events) = spawn(fixture(dir.path(), provider));
        handle.send(Command::Compact).unwrap();
        handle.interrupt(true);
        handle.send(Command::Messages).unwrap();
        let mut seen = Vec::new();
        'done: loop {
            for event in events.recv().await.unwrap() {
                match event {
                    Event::Interrupted { resend, .. } => {
                        assert!(resend && seen.is_empty());
                        seen.push("interrupted");
                    }
                    Event::Messages(_) => {
                        assert_eq!(seen, ["interrupted"]);
                        seen.push("messages");
                        handle.interrupt(true);
                        handle.send(Command::Compact).unwrap();
                    }
                    Event::Compacting => seen.push("compacting"),
                    Event::Ended { error, .. } => {
                        assert_eq!(seen, ["interrupted", "messages", "compacting"]);
                        assert!(error.is_none(), "{error:?}");
                        break 'done;
                    }
                    _ => {}
                }
            }
        }
        driver.stop().await.unwrap();
    })
    .await
    .unwrap();
}

#[tokio::test]
async fn idle_interrupt_and_abandoned_request_leave_the_session_unchanged() {
    use futures_util::FutureExt as _;
    tokio::time::timeout(Duration::from_secs(5), async {
        let dir = crate::tool::test_support::TempDir::new("idle-control");
        let (provider, _) = crate::provider::mock::serve(
            dir.path(),
            vec![crate::provider::mock::Reply::text("done")],
        )
        .await;
        let (mut driver, handle, mut events) = spawn(fixture(dir.path(), provider));
        let current = || handle.state().preferences().effective.wait_for_reset;
        let old = current();
        assert!(
            handle
                .prefer(Change::WaitForReset(!old))
                .now_or_never()
                .is_none()
        );
        handle.interrupt(false);
        handle.send(Command::Messages).unwrap();
        'until: loop {
            for event in events.recv().await.unwrap() {
                match event {
                    Event::Interrupted { .. } => panic!("interrupted an idle session"),
                    Event::Messages(_) => break 'until,
                    _ => {}
                }
            }
        }
        assert_eq!(current(), old);
        assert_eq!(
            crate::preferences::Current::load(dir.path())
                .unwrap()
                .effective
                .wait_for_reset,
            old
        );
        handle.interrupt(false);
        handle
            .submit("next".to_owned().into(), Delivery::Steer)
            .unwrap();
        'answer: loop {
            for event in events.recv().await.unwrap() {
                match event {
                    Event::Interrupted { .. } => panic!("cancelled a later submission"),
                    Event::Ended { error, .. } => {
                        assert!(error.is_none(), "{error:?}");
                        break 'answer;
                    }
                    _ => {}
                }
            }
        }
        driver.stop().await.unwrap();
    })
    .await
    .unwrap();
}
