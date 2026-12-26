use super::*;

#[tokio::test]
async fn abandoned_direct_inputs_never_reach_a_later_turn() {
    use crate::provider::mock::{Reply, serve_with};
    use tokio::sync::oneshot;

    struct Closed;
    impl Reporter for Closed {
        fn event(&mut self, _: Event<'_>) {
            panic!("reported to a closed sink");
        }

        fn failed(&self) -> bool {
            true
        }
    }

    tokio::time::timeout(Duration::from_secs(5), async {
        let dir = TempDir::new("direct-admission");
        let (started, entered) = oneshot::channel();
        let (release, wait) = oneshot::channel();
        let mut gate = Some((started, wait));
        let (provider, requests) =
            serve_with(dir.path(), vec![Reply::text("answer")], move |index| {
                let gate = gate.take();
                async move {
                    if let Some((started, wait)) = gate {
                        assert!(index.is_none());
                        started.send(()).unwrap();
                        wait.await.unwrap();
                    }
                }
            })
            .await;
        let mut session = Session::new_ephemeral(
            reqwest::Client::new(),
            crate::runtime::Services::new(dir.path().join("auth")),
            Settings {
                provider,
                model: "m".into(),
                reasoning_effort: None,
            },
            crate::preferences::Current::default(),
            crate::tool::test_support::context(
                dir.path(),
                crate::tool::Confinement::Unrestricted,
                1000,
            ),
            "fixture".into(),
        );

        assert!(
            session
                .turn("failed".to_owned().into(), Closed)
                .await
                .is_err()
        );
        tokio::select! {
            result = session.turn("cancelled".to_owned().into(), |_: Event<'_>| {}) => {
                panic!("admission should have waited on catalog lookup: {result:?}");
            }
            result = entered => result.unwrap(),
        }
        release.send(()).unwrap();
        turn(&mut session, "confirmed").await;
        let requests = requests.lock().unwrap();
        assert_eq!(requests.len(), 1);
        assert_eq!(user_messages(&requests[0]), ["confirmed"]);
    })
    .await
    .unwrap();
}

#[test]
fn canceled_admissions_restore_queued_input_but_never_requeue_staged_input_or_jobs() {
    use crate::tool::test_support::blocked_worker;
    use futures_util::FutureExt as _;
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .max_blocking_threads(1)
        .build()
        .unwrap();
    runtime.block_on(async {
        let dir = TempDir::new("input-journal-cancel");
        let mut session = session(dir.path());
        let context = session.context.clone();
        let call = call(
            "background",
            "python",
            json!({"code":"j = bg_run([\"bash\", \"-c\", 'sleep infinity']); j.kill()"}),
        );
        let live = context.live.start("background", "", None);
        let output = tool::run(&call, &context, &live, None).await;
        assert!(!output.is_error(), "{}", output.text);
        let job = output.jobs[0];
        context.jobs.settled().await;
        let sessions = crate::record::Sessions::new(&dir.path().join("records"), dir.path());
        let (id, record) = sessions
            .create(&session.settings().meta(dir.path()), "")
            .unwrap();
        session.journal = Journal::new(Some(record));
        session
            .journal
            .append(vec![Message::User("earlier".into())])
            .await;
        session.rebase_context();
        let published = std::sync::Mutex::new(None);
        let inbox = session.inbox();
        let mut delivered = Vec::new();
        let accepted = std::sync::Mutex::new(Vec::new());
        let mut report = |event: Event<'_>| {
            match event {
                Event::InputAccepted(input) => {
                    accepted.lock().unwrap().push((false, input.text.clone()));
                }
                Event::Steered(input) => accepted.lock().unwrap().push((true, input.text.clone())),
                _ => {}
            }
            if let Event::Accounting(accounting) = event {
                *published.lock().unwrap() = Some(accounting);
            }
            if let Event::Notification(note) = event
                && let Some(id) = note.terminal_job()
            {
                delivered.push(id);
            }
        };
        let worker = blocked_worker().await;
        inbox.push("retry before staging".to_owned().into()).unwrap();
        let held = inbox.next().unwrap();
        assert!(
            session
                .add_input(held, false, &mut report)
                .now_or_never()
                .is_none()
        );
        assert_eq!(session.journal.history().len(), 1);
        assert!(accepted.lock().unwrap().is_empty());
        assert!(
            published.lock().unwrap().is_none(),
            "no snapshot before staging"
        );
        assert!(session.report_jobs(&mut report).now_or_never().is_none());
        assert!(
            !inbox.is_empty(),
            "the reservation must return when admission is canceled"
        );
        worker.release().await;
        session
            .add_input(inbox.next().unwrap(), false, &mut report)
            .await
            .unwrap();
        assert!(inbox.is_empty());

        let worker = blocked_worker().await;
        inbox.push("accepted before persistence".to_owned().into()).unwrap();
        let held = inbox.next().unwrap();
        assert!(
            session
                .add_input(held, true, &mut report)
                .now_or_never()
                .is_none()
        );
        assert!(
            inbox.is_empty(),
            "staging synchronously acknowledges the reservation"
        );
        assert!(matches!(session.journal.history(), [Message::User(_), Message::Notification(note), Message::User(_), Message::User(_)] if note.terminal_job() == Some(job)));
        assert_eq!(
            *accepted.lock().unwrap(),
            [
                (false, "retry before staging".to_owned()),
                (true, "accepted before persistence".to_owned())
            ],
            "publish admission before the cancellable persistence wait",
        );
        assert_eq!(
            *published.lock().unwrap(),
            Some(session.accounting()),
            "publish before canceled persistence wait"
        );
        assert_eq!(
            session.accounting().context_tokens,
            compact::tokens(
                session.journal.model_context(),
                session.instructions.as_str()
            )
        );
        worker.release().await;
        session.settle_recording(&mut report).await;
        let other = python(&session, "bg_run(['true'])").await.jobs[0];
        context.jobs.settled().await;
        let worker = blocked_worker().await;
        assert!(session.report_jobs(&mut report).now_or_never().is_none());
        worker.release().await;
        session.report_jobs(&mut report).await;
        assert_eq!(session.finish().await, Default::default());
        assert_eq!(delivered, [job, other]);
        let resumed = sessions.resume(&id).unwrap();
        assert_eq!(resumed.conversation.history(), session.journal.history());
        for input in ["retry before staging", "accepted before persistence"] {
            assert_eq!(
                resumed
                    .conversation
                    .history()
                    .iter()
                    .filter(|m| matches!(m, Message::User(text) if text.as_ref() == input))
                    .count(),
                1
            );
        }
        assert_eq!(
            resumed
                .conversation
                .history()
                .iter()
                .filter(
                    |m| matches!(m, Message::Notification(note) if note.terminal_job() == Some(job))
                )
                .count(),
            1
        );
    });
}
