use std::{
    path::PathBuf,
    sync::{Arc, Weak},
};
use tokio::{sync::mpsc, task::JoinHandle};
use tokio_util::sync::CancellationToken;

use super::{AgentSupervisor, Completion, Phase, Worker};
use crate::{
    agent::{Event, Input, Opener, Session, SessionPlan, Settings},
    history::{AgentOutcome, Content, Message, Usage},
    preferences::State,
};

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum Route {
    Parent,
    Board,
    Urgent,
}

impl Route {
    pub(super) fn board(self) -> bool {
        self != Self::Parent
    }
}

pub(super) struct Assignment {
    pub(super) id: u64,
    prompt: Arc<String>,
    pub(super) route: Route,
    cancel: CancellationToken,
}

impl Assignment {
    pub(super) fn running_phase(&self) -> Phase {
        Phase::Running(self.id, self.cancel.clone())
    }

    pub(super) fn new(id: u64, prompt: Arc<String>, route: Route) -> Self {
        Self {
            id,
            prompt,
            route,
            cancel: CancellationToken::new(),
        }
    }
}

pub(super) struct Driver {
    send: mpsc::Sender<Assignment>,
    task: JoinHandle<Result<(), String>>,
}

impl Worker {
    pub(super) fn start(
        &mut self,
        owner: &Arc<AgentSupervisor>,
        name: &str,
        forward_approvals: bool,
        task: Assignment,
    ) -> Result<(), String> {
        let driver = self.driver.get_or_insert_with(|| {
            let (send, receive) = mpsc::channel(1);
            let runtime = Runtime {
                owner: Arc::downgrade(owner),
                opener: owner.opener.clone(),
                preferences: owner.preferences.clone(),
                settings: self.settings.clone(),
                dir: owner.dir.join(&self.generation),
                name: name.into(),
                generation: self.generation.clone(),
                ephemeral: self.ephemeral,
                forward_approvals,
            };
            Driver {
                send,
                task: tokio::spawn(runtime.drive(receive)),
            }
        });
        let phase = task.running_phase();
        if driver.send.try_send(task).is_err() {
            self.detach();
            return Err("subagent driver unavailable".into());
        }
        self.phase = phase;
        self.revision += 1;
        Ok(())
    }
}

impl Driver {
    pub(super) fn finish(self) -> impl Future<Output = Result<(), String>> {
        drop(self.send);
        async move { self.task.await.map_err(|e| e.to_string())? }
    }
}

struct Runtime {
    owner: Weak<AgentSupervisor>,
    opener: Opener,
    preferences: State,
    settings: Settings,
    dir: PathBuf,
    name: String,
    generation: String,
    ephemeral: bool,
    forward_approvals: bool,
}

impl Runtime {
    async fn drive(self, mut inbox: mpsc::Receiver<Assignment>) -> Result<(), String> {
        let mut session = None;
        let mut next = inbox.recv().await;
        while let Some(task) = next {
            let mut usage = None;
            let mut result = match self.ensure_session(&mut session, &task.cancel).await {
                Ok(()) => tokio::select! {
                    biased;
                    () = task.cancel.cancelled() => Err("cancelled".to_owned()),
                    result = self.turn(&mut session, task.id, task.prompt, task.route, &mut usage) => result,
                },
                Err(error) => Err(error),
            };
            if let Err(text) = &mut result
                && let Some(child) = &mut session
            {
                child.context.jobs.stop_all();
                child.interrupt(|_: Event<'_>| {}).await;
                let cleanup = child.context.jobs.settled().await;
                if cleanup == crate::tool::Cleanup::Unconfirmed {
                    *text = format!("{}: {text}", cleanup.notice());
                }
                if task.route.board() {
                    child.report_jobs(&mut |_: Event<'_>| {}).await;
                }
            }
            if (self.ephemeral || session.as_ref().is_some_and(|child| self.can_park(child)))
                && let Some(mut child) = session.take()
            {
                let finish = child.finish_runtime().await;
                if let Some(error) = finish.cleanup_error.or(finish.recording_notice) {
                    let text = result.unwrap_or_else(|e| e);
                    result = Err(format!("cleanup: {error}\n{text}"));
                }
            }
            let Some(owner) = self.owner.upgrade() else {
                break;
            };
            let id = task.id;
            let parked = session.is_none();
            let (state, text) = match result {
                Ok(text) => (AgentOutcome::Completed, text),
                Err(text) if task.cancel.is_cancelled() => (AgentOutcome::Stopped, text),
                Err(text) => (AgentOutcome::Failed, text),
            };
            let done = Completion {
                id,
                route: task.route,
                state,
                parked,
            };
            if task.route.board() {
                next = self
                    .finish_board(&owner, done, text, task.cancel, usage)
                    .await;
            } else {
                let mut roster = owner.roster();
                owner.jobs.agent_event(
                    (&self.name, &self.generation),
                    id,
                    state,
                    usage,
                    &text,
                    self.ephemeral,
                );
                let cancelled = task.cancel.is_cancelled();
                if cancelled && let Ok(worker) = roster.worker(&self.name, &self.generation) {
                    for task in &worker.queued {
                        owner.jobs.agent_event(
                            (&self.name, &self.generation),
                            task.id,
                            AgentOutcome::Stopped,
                            None,
                            "cancelled before starting",
                            self.ephemeral,
                        );
                    }
                }
                next = roster.advance(&self.name, &self.generation, done, cancelled);
                owner.changed.notify_one();
            }
            drop(owner);
            if next.is_none() && session.is_some() {
                next = inbox.recv().await;
            }
        }
        if let Some(mut child) = session {
            let finish = child.finish_runtime().await;
            if let Some(error) = finish.cleanup_error.or(finish.recording_notice) {
                return Err(error);
            }
        }
        Ok(())
    }

    async fn finish_board(
        &self,
        owner: &Arc<AgentSupervisor>,
        done: Completion,
        text: String,
        cancel: CancellationToken,
        usage: Option<Usage>,
    ) -> Option<Assignment> {
        use super::swarm;
        let Completion { id, state, .. } = done;
        let worker = self.name.clone();
        let supervisor = owner.clone();
        let generation = self.generation.clone();
        let result = owner
            .boards
            .run(move |db| {
                let mut cancelled = cancel.is_cancelled();
                let mut topics =
                    swarm::finish(db, id, &worker, state, &text, cancelled).or_else(|error| {
                        cancelled = true;
                        let reason = format!("Could not save task result: {error}");
                        swarm::finish(db, id, &worker, AgentOutcome::Failed, &reason, true)
                    })?;
                let mut roster = supervisor.roster();
                if !cancelled && cancel.is_cancelled() {
                    drop(roster);
                    swarm::stop_queued(db, &worker, &mut topics)?;
                    cancelled = true;
                    roster = supervisor.roster();
                }
                for topic in topics {
                    roster.directory.update(topic.as_deref(), 0);
                }
                let next = roster.advance(&worker, &generation, done, cancelled);
                if next.is_none()
                    && !cancelled
                    && let Err(error) = supervisor.take_waiting(db, &mut roster, &worker)
                {
                    roster
                        .directory
                        .invalidate(Some(format!("Could not claim topic work: {error}")));
                }
                supervisor.swarm_finished(&mut roster, state, usage, next.is_none());
                Ok(next)
            })
            .await;
        let next = result.unwrap_or_else(|error| {
            let mut roster = owner.roster();
            roster.directory.unrecorded.push(id);
            if let Ok(worker) = roster.worker(&self.name, &self.generation) {
                let queued = std::mem::take(&mut worker.queued);
                roster
                    .directory
                    .unrecorded
                    .extend(queued.into_iter().map(|task| task.id));
            }
            roster
                .directory
                .invalidate(Some(format!("Could not save task result: {error}")));
            owner.swarm_finished(&mut roster, AgentOutcome::Failed, usage, true);
            roster.advance(
                &self.name,
                &self.generation,
                Completion {
                    state: AgentOutcome::Failed,
                    ..done
                },
                true,
            )
        });
        owner.changed.notify_one();
        next
    }

    fn can_park(&self, child: &Session) -> bool {
        child.context.can_park()
            && self.owner.upgrade().is_none_or(|owner| {
                owner
                    .roster()
                    .workers
                    .get(&self.name)
                    .is_none_or(|w| w.queued.is_empty())
            })
    }

    fn report(&self, id: u64, event: Event<'_>, introduction: Option<&Arc<str>>) {
        if !matches!(
            event,
            Event::Approval(_)
                | Event::InputAccepted(_)
                | Event::ToolStarted { .. }
                | Event::ToolFinished { .. }
                | Event::Notification(_)
        ) {
            return;
        }
        let Some(owner) = self.owner.upgrade() else {
            return;
        };
        let mut roster = owner.roster();
        let Ok(worker) = roster.worker(&self.name, &self.generation) else {
            return;
        };
        if worker.working_task() != Some(id) {
            return;
        }
        worker.revision += 1;
        if matches!(event, Event::InputAccepted(_))
            && let Some(intro) = introduction
        {
            worker.introduction = Some(intro.clone());
        }
        if let Event::Approval(answer) = event {
            roster
                .approvals
                .push_back((format!("{} · task {id}", self.name), answer.clone()));
        }
        owner.changed.notify_one();
    }

    async fn ensure_session(
        &self,
        session: &mut Option<Session>,
        cancel: &CancellationToken,
    ) -> Result<(), String> {
        if session.is_some() {
            return Ok(());
        }
        let mut child = SessionPlan::worker(
            self.opener.clone(),
            self.settings.clone(),
            self.preferences.clone(),
            self.dir.clone(),
            cancel,
        )
        .await?;
        child.interactive_approvals = self.forward_approvals;
        let Some(owner) = self.owner.upgrade() else {
            let _ = child.finish_runtime().await;
            return Err("session is closing".into());
        };
        child.reviewer.authority = Some(owner.authority.subscribe());
        child.context.jobs.observe(owner.changed.clone());
        let _ = child.context.peer.set(super::swarm::Peer::new(
            self.owner.clone(),
            self.name.clone(),
            self.generation.clone(),
        ));
        let attached = owner
            .roster()
            .worker(&self.name, &self.generation)
            .map(|worker| worker.context = Some(Arc::downgrade(&child.context)));
        if let Err(error) = attached {
            let _ = child.finish_runtime().await;
            return Err(error);
        }
        *session = Some(child);
        Ok(())
    }

    async fn turn(
        &self,
        session: &mut Option<Session>,
        id: u64,
        prompt: Arc<String>,
        route: Route,
        usage: &mut Option<Usage>,
    ) -> Result<String, String> {
        let introduction = if route.board() {
            if let Some(child) = session.as_mut()
                && child.context.jobs.any()
            {
                child.context.jobs.wait_all().await;
                child.report_jobs(&mut |_: Event<'_>| {}).await;
            }
            let owner = self.owner.upgrade().ok_or("session is closing")?;
            owner.task_started(id, &self.name).await?
        } else {
            None
        };
        let input = match &introduction {
            Some(team) => format!("{team}\n{prompt}"),
            None => Arc::unwrap_or_clone(prompt),
        };
        let child = session.as_mut().ok_or("subagent unavailable")?;
        let mut collect = |event: Event<'_>| {
            if let Event::Responded(Some(next)) = event {
                if let Some(total) = usage {
                    total.accumulate(next);
                } else {
                    *usage = Some(next);
                }
            }
            self.report(id, event, introduction.as_ref());
        };
        child
            .turn(Input::from(input), &mut collect)
            .await
            .map_err(|e| e.to_string())?;
        let Some(Message::Assistant(reply)) = child.journal().history().last() else {
            return Err("missing subagent reply".into());
        };
        let result = reply
            .parts
            .iter()
            .filter_map(|part| match &part.content {
                Content::Text(text) => Some(text.as_ref()),
                _ => None,
            })
            .collect();
        if route.board() {
            child.context.jobs.wait_all().await;
            child.report_jobs(&mut collect).await;
        }
        Ok(result)
    }
}
