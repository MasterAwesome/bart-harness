use super::*;

pub(super) trait ReadScript: Send {
    fn read(&mut self) -> futures_util::future::BoxFuture<'_, Result<Option<Request>, String>>;
    fn reject(&mut self, request: Cause, reason: &str) -> Result<(), String>;
}

impl<S: Script> ReadScript for S {
    fn read(&mut self) -> futures_util::future::BoxFuture<'_, Result<Option<Request>, String>> {
        Box::pin(self.next())
    }
    fn reject(&mut self, request: Cause, reason: &str) -> Result<(), String> {
        self.rejected(request, reason)
    }
}

pub(super) enum Source<'a> {
    Interactive(&'a Events),
    Script {
        reader: &'a mut dyn ReadScript,
        failed: &'a tokio::sync::Notify,
    },
}

enum Action<'a> {
    Control(Envelope, &'a Events),
    Turn(HeldInput),
    Compact,
    Interrupt(bool),
    Closed,
}

impl<'a> Source<'a> {
    pub(super) fn reject(&mut self, cause: Cause, reason: &str) -> Result<(), String> {
        match self {
            Self::Script { reader, .. } => reader.reject(cause, reason),
            Self::Interactive(_) => Ok(()),
        }
    }

    async fn next(&mut self, inbox: &Inbox, busy: bool) -> Result<Action<'a>, String> {
        let (reader, failed) = match self {
            Self::Interactive(events) => {
                return Ok(match inbox.receive().await {
                    Incoming::Turn(held) => Action::Turn(held),
                    Incoming::Interrupt(resend) => Action::Interrupt(resend),
                    Incoming::Control(command) => Action::Control(command, events),
                });
            }
            Self::Script { reader, failed } => (reader, failed),
        };
        loop {
            if !busy && let Some(held) = inbox.next() {
                return Ok(Action::Turn(held));
            }
            let request = tokio::select! {
                biased;
                () = failed.notified() => return Ok(Action::Closed),
                request = reader.read() => request?,
            };
            match request {
                None => return Ok(Action::Closed),
                Some(Request::Interrupt) if busy => return Ok(Action::Interrupt(false)),
                Some(Request::Interrupt) => {}
                Some(Request::Compact) if busy => {
                    reader.reject(Cause::Compact, "a turn is running; retry after turn_done")?;
                }
                Some(Request::Compact) => return Ok(Action::Compact),
                Some(Request::User(input)) => {
                    if let Err(e) = inbox.push(input) {
                        reader.reject(Cause::User, &e.reason.to_string())?;
                    }
                }
            }
        }
    }
}

async fn interrupted(signal: &mut Option<watch::Receiver<bool>>) -> Option<bool> {
    let Some(signal) = signal else {
        return std::future::pending().await;
    };
    signal.changed().await.ok()?;
    Some(*signal.borrow_and_update())
}

#[derive(Default)]
struct Naming {
    attempted: bool,
    task: tokio::task::JoinSet<Option<String>>,
}

enum Work {
    Turn(HeldInput),
    Compact,
    Wake,
}

impl Work {
    async fn run(
        self,
        session: &mut Session,
        report: &mut Report<'_>,
        naming: &mut Naming,
    ) -> Result<Outcome, String> {
        let result = match self {
            Self::Turn(mut held) => {
                report.started(Cause::User, Some(held.start()))?;
                let result = session.run_turn(held, &mut *report).await.map(|_| ());
                if result.is_ok()
                    && report.can_name()
                    && !std::mem::replace(&mut naming.attempted, true)
                    && let Some(task) = session.suggest_name()
                {
                    naming.task.spawn(task);
                }
                result
            }
            Self::Compact => {
                report.started(Cause::Compact, None)?;
                report.flush_pending().await;
                session.compact(report).await
            }
            Self::Wake => {
                report.started(session.wake_cause(), None)?;
                report.flush_pending().await;
                session.wake(report).await
            }
        };
        Ok(Outcome::Ended(result.err()))
    }
}

pub(super) enum Outcome {
    Interrupt(bool),
    Ended(Option<agent::Error>),
    Closed,
}

pub(super) async fn drive_session(
    session: &mut Session,
    mut source: Source<'_>,
    mut signal: Option<watch::Receiver<bool>>,
    report: &mut Report<'_>,
) -> Result<(), String> {
    let mut naming = Naming::default();
    let inbox = session.inbox();
    while let Some(work) = idle(
        session,
        &mut source,
        &mut signal,
        &mut naming,
        &inbox,
        report,
    )
    .await?
    {
        let outcome = tokio::select! {
            biased;
            signal = interrupted(&mut signal) => signal.map_or(Outcome::Closed, Outcome::Interrupt),
            result = work.run(session, report, &mut naming) => result?,
            outcome = busy(&mut source, &inbox) => outcome?,
        };
        if let Some(signal) = &mut signal {
            inbox.idle();
            signal.mark_unchanged();
        }
        if !report.finish(session, outcome, &mut source).await? {
            break;
        }
    }
    Ok(())
}

async fn busy(source: &mut Source<'_>, inbox: &Inbox) -> Result<Outcome, String> {
    loop {
        match source.next(inbox, true).await? {
            Action::Closed => return Ok(Outcome::Closed),
            Action::Interrupt(resend) => return Ok(Outcome::Interrupt(resend)),
            Action::Control(Envelope { control, slot }, events) => match control {
                Control::Command(command) => {
                    events.send(vec![refused(&command)], slot);
                }
                Control::Fork(_, reply) => {
                    let _ = reply.send(Err(Error::Busy));
                }
                Control::Prefer(_, reply) => {
                    let _ = reply.send(Err(Error::Busy));
                }
            },
            Action::Turn(_) | Action::Compact => {}
        }
    }
}

async fn idle(
    session: &mut Session,
    source: &mut Source<'_>,
    signal: &mut Option<watch::Receiver<bool>>,
    naming: &mut Naming,
    inbox: &Inbox,
    report: &mut Report<'_>,
) -> Result<Option<Work>, String> {
    loop {
        let action = tokio::select! {
            biased;
            signal = interrupted(signal) => signal.map_or(Action::Closed, Action::Interrupt),
            action = source.next(inbox, false) => action?,
            () = session.jobs_ready() => {
                if signal.is_none() || inbox.try_wake() {
                    return Ok(Some(Work::Wake));
                }
                continue;
            }
            result = naming.task.join_next(), if !naming.task.is_empty() => {
                if let Some(Ok(Some(title))) = result && session.journal().name().is_none() {
                    let _ = session.rename(&title, &mut *report).await;
                    report.flush_pending().await;
                }
                continue;
            }
        };
        match action {
            Action::Closed => return Ok(None),
            Action::Turn(held) => return Ok(Some(Work::Turn(held))),
            Action::Compact => return Ok(Some(Work::Compact)),
            Action::Interrupt(resend) => {
                report
                    .finish(session, Outcome::Interrupt(resend), source)
                    .await?;
            }
            Action::Control(envelope, events) => {
                if let Some(work) = dispatch(session, envelope, events, naming).await {
                    return Ok(Some(work));
                }
            }
        }
    }
}

async fn dispatch(
    session: &mut Session,
    Envelope { control, slot }: Envelope,
    events: &Events,
    naming: &mut Naming,
) -> Option<Work> {
    let mut pending = Vec::new();
    let mut report = |event: agent::Event<'_>| pending.extend(events::owned_event(event));
    match control {
        Control::Fork(plan, reply) => {
            if reply.is_closed() {
                return None;
            }
            session.settle_recording(&mut report).await;
            if !reply.is_closed() {
                naming.task.abort_all();
                let _ = reply.send(
                    session
                        .fork(*plan)
                        .await
                        .map_err(|error| Error::Start(Box::new(error))),
                );
            }
        }
        Control::Prefer(change, reply) => {
            if reply.is_closed() {
                return None;
            }
            let before = session.tool_context().mcp();
            let result = session
                .prefer(&change, &mut report)
                .await
                .map_err(Error::Failed);
            if !Arc::ptr_eq(&before, &session.tool_context().mcp()) {
                pending.push(Event::RegistryReplaced);
            }
            let _ = reply.send(result);
        }
        Control::Command(command) => match command {
            Command::Compact => return Some(Work::Compact),
            Command::Rename(name) => match session.rename(&name, &mut report).await {
                Ok(()) => naming.task.abort_all(),
                Err(error) => pending.push(Event::Notice(error.to_string())),
            },
            Command::Switch(settings) => {
                let result = session.switch(settings.clone(), &mut report).await;
                session.inbox().switched();
                pending.push(Event::Switched(result.map(|()| settings)));
            }
            Command::Messages => {
                session.settle_recording(&mut report).await;
                pending.push(Event::Messages(session.journal().user_messages()));
            }
            Command::Rewind(at) => {
                naming.task.abort_all();
                let result = session
                    .rewind(at, &mut report)
                    .await
                    .map(|text| (text, Box::new(Snapshot::new(session)), session.accounting()));
                pending.push(Event::Rewound(result));
            }
        },
    }
    events.send(pending, slot);
    None
}

fn refused(command: &Command) -> Event {
    match command {
        Command::Rename(_) => Event::Notice("cannot rename during a turn".into()),
        Command::Compact => Event::Notice(
            "cannot compact while the model is running; interrupt it and try again".into(),
        ),
        Command::Rewind(_) => Event::Rewound(Err(
            "cannot rewind while the model is running; interrupt it and try again".into(),
        )),
        Command::Switch(_) => Event::Switched(Err(
            "cannot switch models while the model is running; interrupt it and try again".into(),
        )),
        Command::Messages => Event::Notice(
            "cannot open rewind while the model is running; interrupt it and try again".into(),
        ),
    }
}
