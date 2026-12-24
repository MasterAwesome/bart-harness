mod store;
mod team;
pub(super) use team::Team;

use super::{AgentSupervisor, Assignment, Directory, Phase, Roster, Route, Worker};
use crate::{
    history::{AgentOutcome, Usage},
    tool::{Context, Jobs, SwarmCompletion},
};
use rusqlite::Connection;
use serde::Deserialize;
use serde_json::{Value, json};
use std::{
    collections::HashSet,
    sync::{Arc, Weak},
};

pub(crate) use store::snapshot;
pub(super) use store::{Store, finish, stop_queued};
type Result<T> = std::result::Result<T, Box<dyn std::error::Error + Send + Sync>>;
type Address = (String, String);

#[derive(Default)]
pub(super) struct Batch {
    running: usize,
    has_results: bool,
    usage: Option<Usage>,
}

impl Batch {
    pub(super) fn start(&mut self, jobs: &Jobs) {
        if self.running == 0
            && let Some(SwarmCompletion(usage)) = jobs.take_swarm_finished()
        {
            self.has_results = true;
            self.usage = usage;
        }
        self.running += 1;
    }

    pub(super) fn clear(&mut self, jobs: &Jobs) {
        *self = Self::default();
        jobs.take_swarm_finished();
    }

    fn finish(
        &mut self,
        state: AgentOutcome,
        usage: Option<Usage>,
        drained: bool,
    ) -> Option<SwarmCompletion> {
        self.has_results |= state != AgentOutcome::Stopped;
        if let Some(next) = usage {
            if let Some(total) = &mut self.usage {
                total.accumulate(next);
            } else {
                self.usage = Some(next);
            }
        }
        if drained {
            self.running -= 1;
        }
        if self.running != 0 {
            return None;
        }
        let batch = std::mem::take(self);
        batch.has_results.then_some(SwarmCompletion(batch.usage))
    }
}

pub(crate) struct Peer {
    owner: Weak<AgentSupervisor>,
    address: Address,
}

impl Peer {
    pub(super) fn new(owner: Weak<AgentSupervisor>, name: String, generation: String) -> Self {
        Self {
            owner,
            address: (name, generation),
        }
    }

    pub(crate) fn enabled(&self) -> bool {
        self.owner.upgrade().is_some_and(|owner| {
            let mut roster = owner.roster();
            roster.swarm_active()
                && roster
                    .worker(&self.address.0, &self.address.1)
                    .is_ok_and(|w| w.member)
        })
    }
}

#[derive(Deserialize)]
#[serde(tag = "op", rename_all = "snake_case", deny_unknown_fields)]
pub(crate) enum Request {
    Add {
        members: Vec<Address>,
        topic: Option<String>,
    },
    Remove {
        members: Vec<Address>,
        topic: Option<String>,
    },
    Identity,
    Objective,
    SetObjective {
        text: Option<String>,
    },
    Find {
        query: String,
        after: String,
        limit: u8,
    },
    Topics {
        after: String,
        limit: u8,
    },
    Owners {
        topic: String,
        after: String,
        limit: u8,
    },
    Read {
        after: i64,
        limit: u8,
        topic: Option<String>,
    },
    Tasks {
        after: i64,
        limit: u8,
        pending: bool,
        message: Option<i64>,
    },
    Post(Post),
}

enum List {
    Topics,
    Owners(String),
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Post {
    text: String,
    to: Vec<String>,
    topic: Option<String>,
    queue: bool,
    urgent: bool,
}

pub(crate) async fn call(
    context: &Context,
    request: Request,
) -> std::result::Result<Value, String> {
    let (owner, sender) = if context.swarm_active() {
        (context.agents().cloned(), None)
    } else if let Some(peer) = context
        .peer
        .get()
        .filter(|_| context.turn_mode() == crate::tool::TurnMode::Subagent)
    {
        (peer.owner.upgrade(), Some(peer.address.clone()))
    } else {
        (None, None)
    };
    let owner = owner.ok_or("swarm access is disabled")?;
    let admission = owner.admit()?;
    match &request {
        Request::Identity => return Ok(json!(owner.roster().author(sender.as_ref())?)),
        Request::Find {
            query,
            after,
            limit,
        } => {
            let mut roster = owner.roster();
            roster.author(sender.as_ref())?;
            return Ok(roster
                .directory
                .team
                .find(query, after, usize::from(*limit)));
        }
        _ => (),
    }
    let supervisor = owner.clone();
    owner
        .boards
        .run(move |db| {
            let _guard = admission;
            supervisor.handle(db, sender.as_ref(), request)
        })
        .await
}

impl AgentSupervisor {
    pub(super) fn swarm_finished(
        &self,
        roster: &mut Roster,
        state: AgentOutcome,
        usage: Option<Usage>,
        drained: bool,
    ) {
        if let Some(completion) = roster.swarm_batch.finish(state, usage, drained)
            && roster.swarm_active()
        {
            self.jobs.swarm_finished(completion);
        }
    }

    pub fn has_swarm_members(&self) -> bool {
        !self.roster().directory.team.is_empty()
    }

    pub(super) async fn task_started(
        &self,
        id: u64,
        name: &str,
    ) -> std::result::Result<Option<Arc<str>>, String> {
        let (topic, brief) = self.boards.run(move |db| store::start(db, id)).await?;
        let mut roster = self.roster();
        roster.directory.update(topic.as_deref(), 0);
        self.changed.notify_one();
        let intro = roster.directory.team.introduction(name, &brief);
        let previous = roster
            .workers
            .get(name)
            .and_then(|worker| worker.introduction.as_deref());
        Ok((previous != Some(&intro)).then(|| Arc::from(intro)))
    }

    fn handle(
        self: &Arc<Self>,
        db: &mut Connection,
        sender: Option<&Address>,
        request: Request,
    ) -> Result<Value> {
        let (author, unrecorded) = {
            let mut roster = self.roster();
            (roster.author(sender)?, roster.directory.unrecorded.clone())
        };
        if !unrecorded.is_empty() {
            db.execute(
                "UPDATE tasks SET state='failed',result='could not save task result'
                 WHERE id IN (SELECT value FROM json_each(?)) AND state IN ('queued','running')",
                [serde_json::to_string(&unrecorded)?],
            )?;
            let mut roster = self.roster();
            self.reconcile_waiting(db, &mut roster, None)?;
            roster.directory.unrecorded.drain(..unrecorded.len());
            if roster.directory.unrecorded.is_empty() {
                roster.directory.invalidate(None);
            }
            self.changed.notify_one();
        }
        match request {
            Request::Add { members, topic } if sender.is_none() => {
                self.membership(db, &members, topic.as_deref(), false)
            }
            Request::Remove { members, topic } if sender.is_none() => {
                self.membership(db, &members, topic.as_deref(), true)
            }
            Request::Objective => Ok(json!(store::objective(db)?)),
            Request::SetObjective { text } if sender.is_none() => {
                store::set_objective(db, text.as_deref())?;
                Ok(Value::Null)
            }
            Request::Topics { after, limit } => store::names(db, List::Topics, &after, limit),
            Request::Owners {
                topic,
                after,
                limit,
            } => store::names(db, List::Owners(topic), &after, limit),
            Request::Read {
                after,
                limit,
                topic,
            } => store::read(db, after, limit, topic.as_deref()),
            Request::Tasks {
                after,
                limit,
                pending,
                message,
            } if sender.is_none() => store::tasks(db, after, limit, pending, message),
            Request::Post(post) if !post.urgent || sender.is_none() => self.post(db, author, post),
            _ => Err("only main can manage the swarm, inspect results or prioritize work".into()),
        }
    }

    fn membership(
        self: &Arc<Self>,
        db: &mut Connection,
        members: &[Address],
        topic: Option<&str>,
        remove: bool,
    ) -> Result<Value> {
        if members.is_empty() {
            return Err("expected at least one subagent".into());
        }
        if let Some(topic) = topic {
            validate_topic(topic)?;
            let mut roster = self.roster();
            for (name, generation) in members {
                if !roster.worker(name, generation)?.member {
                    return Err(format!("'{name}' is not a swarm member").into());
                }
            }
            store::ownership(db, topic, members, remove)?;
            roster.directory.update(Some(topic), 0);
            if remove {
                self.reconcile_waiting(db, &mut roster, Some(topic))?;
            } else if store::has_waiting(db, topic)? {
                for (name, _) in members {
                    self.take_waiting(db, &mut roster, name)?;
                }
            }
            self.changed.notify_one();
            return Ok(Value::Null);
        }
        {
            let mut roster = self.roster();
            for (name, generation) in members {
                let worker = roster.worker(name, generation)?;
                if worker.ephemeral
                    || (!matches!(worker.phase, Phase::Idle(_)) && (remove || !worker.member))
                {
                    return Err(format!("expected an idle reusable agent: '{name}'").into());
                }
                if !remove
                    && !worker.member
                    && worker
                        .context
                        .as_ref()
                        .and_then(Weak::upgrade)
                        .is_some_and(|ctx| ctx.jobs.any())
                {
                    return Err(format!(
                        "resolve background jobs and notifications before adding '{name}'"
                    )
                    .into());
                }
                if remove && !worker.member {
                    return Err(format!("'{name}' is not a swarm member").into());
                }
            }
        }
        store::membership(db, members, remove)?;
        let mut roster = self.roster();
        roster.directory.topic(None, 0);
        for (name, generation) in members {
            let worker = roster.worker(name, generation)?;
            if worker.member == remove {
                worker.member = !remove;
                worker.introduction = None;
                let role = worker.role.clone();
                roster.directory.remove(remove, name);
                roster.directory.add(!remove, name, role);
            }
        }
        self.changed.notify_one();
        Ok(Value::Null)
    }

    fn post(self: &Arc<Self>, db: &mut Connection, author: &str, mut post: Post) -> Result<Value> {
        super::validate_prompt(&post.text)?;
        if post.text.len() > 64 * 1024 {
            return Err("swarm post exceeds 64 KiB".into());
        }
        let topic = post.topic.as_deref();
        if let Some(topic) = topic {
            validate_topic(topic)?;
        }
        if post.queue {
            let topic = topic.ok_or("a work queue requires a topic")?;
            if !post.to.is_empty() {
                return Err("cannot specify recipients for a work queue".into());
            }
            if let Some(name) = store::recipient(db, topic, author, &self.roster())? {
                post.to.push(name);
            }
        } else {
            let mut seen = HashSet::new();
            post.to.retain(|name| seen.insert(name.clone()));
        }
        if post.urgent && post.to.is_empty() {
            return Err("an urgent message requires a recipient".into());
        }
        let notify_main = author != "main" && post.to.iter().any(|name| name == "main");
        if notify_main {
            post.to.retain(|name| name != "main");
        }
        let assignments = if post.queue { 1 } else { post.to.len() };
        let first = {
            let mut roster = self.roster();
            roster.validate_recipients(author, &post.to)?;
            roster.reserve_tasks(u64::try_from(assignments)?)?
        };
        let id = store::append(db, author, &post, first, notify_main)?;
        self.roster().directory.posted(topic);
        self.changed.notify_one();
        if notify_main || !post.to.is_empty() {
            let prompt = board_prompt(id, author, topic, &post.text, post.urgent);
            if notify_main {
                self.jobs.swarm_tag(author, id, prompt.clone());
            }
            let route = if post.urgent {
                Route::Urgent
            } else {
                Route::Board
            };
            let mut roster = self.roster();
            let mut accepted = 0;
            let result = roster.validate_recipients(author, &post.to).and_then(|()| {
                for (task, name) in (first..).zip(&post.to) {
                    let assignment = Assignment::new(task, prompt.clone(), route);
                    roster.dispatch(self, name, assignment)?;
                    accepted += 1;
                }
                Ok(())
            });
            if let Err(error) = result {
                drop(roster);
                db.execute(
                    "UPDATE tasks SET state='failed',result=? WHERE message=? AND id>=?",
                    (&error, id, i64::try_from(first + accepted)?),
                )?;
                self.roster().directory.update(topic, 0);
                self.changed.notify_one();
                return Err(format!(
                    "post {id} saved; {accepted}/{} assignments accepted: {error}",
                    post.to.len()
                )
                .into());
            }
        }
        Ok(json!(id))
    }

    fn reconcile_waiting(
        self: &Arc<Self>,
        db: &mut Connection,
        roster: &mut Roster,
        topic: Option<&str>,
    ) -> Result<()> {
        for name in store::stranded_owners(db, topic)? {
            self.take_waiting(db, roster, &name)?;
        }
        Ok(())
    }

    pub(super) fn take_waiting(
        self: &Arc<Self>,
        db: &mut Connection,
        roster: &mut Roster,
        name: &str,
    ) -> Result<()> {
        if roster.closed
            || !roster
                .workers
                .get(name)
                .is_some_and(|w| w.member && matches!(w.phase, Phase::Idle(_)))
        {
            return Ok(());
        }
        let Some(work) = store::next(db, name)? else {
            return Ok(());
        };
        let prompt = board_prompt(
            work.message,
            &work.sender,
            Some(&work.topic),
            &work.text,
            false,
        );
        let task = u64::try_from(work.task)?;
        roster.directory.update(Some(&work.topic), 0);
        let dispatch = store::claim(db, &work, name).and_then(|()| {
            roster
                .dispatch(self, name, Assignment::new(task, prompt, Route::Board))
                .map_err(Into::into)
        });
        if let Err(error) = dispatch {
            store::finish(
                db,
                task,
                name,
                crate::history::AgentOutcome::Failed,
                &error.to_string(),
                true,
            )?;
            return Err(error);
        }
        Ok(())
    }
}

fn validate_topic(topic: &str) -> Result<()> {
    if !super::valid_name(topic) || topic.trim() != topic || topic.starts_with('#') {
        return Err("expected a topic name without #".into());
    }
    Ok(())
}

fn board_prompt(
    id: i64,
    sender: &str,
    topic: Option<&str>,
    text: &str,
    urgent: bool,
) -> Arc<String> {
    let priority = if urgent { "Urgent · " } else { "" };
    let separator = if topic.is_some() { " · " } else { "" };
    let topic = topic.unwrap_or_default();
    Arc::new(format!(
        "{priority}Swarm #{id} from {sender}{separator}{topic}\n\n{text}"
    ))
}

impl Roster {
    pub(super) fn swarm_active(&self) -> bool {
        matches!(self.swarm, super::SwarmAccess::Active { .. })
    }

    pub(super) fn swarm_delegation(&self) -> bool {
        matches!(
            self.swarm,
            super::SwarmAccess::Active {
                session_subagents: true
            }
        )
    }

    fn author<'a>(&mut self, sender: Option<&'a Address>) -> std::result::Result<&'a str, String> {
        if !self.swarm_active() {
            return Err("swarm access is disabled".into());
        }
        let Some((name, generation)) = sender else {
            return Ok("main");
        };
        let worker = self.worker(name, generation)?;
        if !worker.member {
            return Err("not a swarm member".into());
        }
        if worker.working_task().is_none() {
            return Err("not an active swarm member".into());
        }
        Ok(name)
    }

    fn validate_recipients(
        &self,
        author: &str,
        names: &[String],
    ) -> std::result::Result<(), String> {
        if self.closed {
            return Err("session is closing".into());
        }
        for name in names {
            if name == author {
                return Err("cannot notify yourself".into());
            }
            let worker = self
                .workers
                .get(name)
                .filter(|w| w.member)
                .ok_or_else(|| format!("'{name}' is not in this swarm"))?;
            if !worker.available() {
                return Err(format!("'{name}' is unavailable"));
            }
        }
        Ok(())
    }
}
