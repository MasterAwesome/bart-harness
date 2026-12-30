mod store;
mod team;
pub(super) use team::Team;

use super::{
    AgentSupervisor, Assignment, Completion, Directory, Notice, Phase, Roster, Route, Worker,
};
use crate::{
    agent::prompt::SWARM_REVIEW,
    history::{AgentOutcome, Notification, NotificationKind, Usage},
    tool::{Context, Jobs},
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

struct Author<'a> {
    name: &'a str,
    task: Option<u64>,
}

#[derive(Default)]
pub(crate) struct Batch {
    running: usize,
    first_task: Option<u64>,
    pub(crate) reports: Option<String>,
    pub(super) usage: Option<Usage>,
}

impl Batch {
    pub(super) fn after(&self) -> u64 {
        self.first_task.unwrap_or_default().saturating_sub(1)
    }

    pub(super) fn start(&mut self, jobs: &Jobs) {
        if self.running == 0 {
            *self = jobs.take_swarm_batch().unwrap_or_else(|| Self {
                reports: Some(String::new()),
                ..Self::default()
            });
        }
        self.running += 1;
    }

    pub(super) fn clear(&mut self, jobs: &Jobs) {
        *self = Self::default();
        jobs.take_swarm_batch();
    }

    fn finish(
        &mut self,
        done: Completion,
        report: Option<(&str, &str)>,
        usage: Option<Usage>,
        drained: bool,
    ) -> Option<Self> {
        let Completion { id, state, .. } = done;
        self.reports = self.reports.take().and_then(|mut reports| {
            use std::fmt::Write as _;
            const MAX_BYTES: usize = 2048;
            let (name, text) = report?;
            if state != AgentOutcome::Completed
                || reports.len() + name.len() + text.len() > MAX_BYTES
            {
                return None;
            }
            let _ = write!(
                reports,
                "\n<result task=\"{id}\" agent=\"{}\">{}</result>",
                crate::xml::attr(name),
                crate::xml::text(text)
            );
            (reports.len() <= MAX_BYTES).then_some(reports)
        });
        if state != AgentOutcome::Stopped {
            self.first_task = Some(self.first_task.map_or(id, |first| first.min(id)));
        }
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
        batch.first_task?;
        Some(batch)
    }
}

pub(super) struct Briefing {
    pub(super) objective: Arc<str>,
    pub(super) text: String,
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

    pub(crate) async fn preview(&self) -> Option<Notification> {
        let owner = self.owner.upgrade()?;
        let task = owner.roster().author(Some(&self.address)).ok()?.task?;
        let admission = owner.admit().ok()?;
        let name = self.address.0.clone();
        let text = owner
            .boards
            .run(move |db| {
                let _guard = admission;
                store::preview(db, &name, task)
            })
            .await
            .ok()??;
        Some(Notification {
            text: text.into(),
            kind: NotificationKind::Swarm {
                sender: None,
                woke: false,
                usage: None,
            },
        })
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
        text: String,
    },
    Finish {
        reason: String,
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
        thread: Option<i64>,
        #[serde(default)]
        pinned: bool,
    },
    Pin {
        message: i64,
        pinned: bool,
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

#[derive(Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Post {
    text: String,
    to: Vec<String>,
    topic: Option<String>,
    queue: bool,
    urgent: bool,
    reply_to: Option<i64>,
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
        Request::Identity => return Ok(json!(owner.roster().author(sender.as_ref())?.name)),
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
        done: Completion,
        report: Option<(&str, &str)>,
        usage: Option<Usage>,
        drained: bool,
    ) {
        if let Some(completion) = roster.swarm_batch.finish(done, report, usage, drained)
            && roster.swarm_active()
        {
            roster.review_due = true;
            self.jobs.post(Notice::SwarmFinished(completion));
        }
    }

    pub(in crate::agent) async fn take_swarm_review(
        &self,
    ) -> std::result::Result<Option<Notification>, String> {
        {
            let mut roster = self.roster();
            if !roster.review_due || roster.active != 0 || self.jobs.any() {
                return Ok(None);
            }
            roster.review_due = false;
        }
        let Some(goal) = self.boards.run(|db| store::objective(db)).await? else {
            return Ok(None);
        };
        Ok(Some(Notification {
            text: format!("The team is idle with an open objective: {goal}\n\n{SWARM_REVIEW}")
                .into(),
            kind: NotificationKind::Swarm {
                sender: None,
                woke: false,
                usage: None,
            },
        }))
    }

    pub(in crate::agent) fn swarm_busy(&self) -> bool {
        self.roster().swarm_batch.running != 0
    }

    pub fn has_swarm_members(&self) -> bool {
        !self.roster().directory.team.is_empty()
    }

    pub(super) async fn task_started(
        &self,
        id: u64,
        name: &str,
    ) -> std::result::Result<Option<Briefing>, String> {
        let (topic, objective) = self.boards.run(move |db| store::start(db, id)).await?;
        let mut roster = self.roster();
        roster.directory.update(topic.as_deref(), 0);
        self.changed.notify_one();
        let previous = roster
            .workers
            .get(name)
            .and_then(|worker| worker.briefed_on.as_deref());
        let objective = objective.unwrap_or_default();
        if previous == Some(&objective) {
            return Ok(None);
        }
        let mut text = if previous.is_none() {
            roster.directory.team.introduction(name)
        } else {
            String::from("Swarm update")
        };
        if !objective.is_empty() {
            text.push_str("\nObjective: ");
            text.push_str(&objective);
        } else if previous.is_some() {
            text.push_str(": shared objective cleared");
        }
        Ok(Some(Briefing {
            objective: objective.into(),
            text,
        }))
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
                store::set_objective(db, &text)?;
                Ok(Value::Null)
            }
            Request::Finish { reason } if sender.is_none() => {
                let id = store::conclude(db, &reason)?;
                let mut roster = self.roster();
                roster.review_due = false;
                roster.directory.posted(None);
                self.changed.notify_one();
                Ok(json!(id))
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
                thread,
                pinned,
            } => store::read(db, after, limit, topic.as_deref(), thread, pinned),
            Request::Pin { message, pinned } => {
                let topic = store::pin(
                    db,
                    message,
                    sender.map(|(_, generation)| generation.as_str()),
                    pinned,
                )?;
                self.roster().directory.update(topic.as_deref(), 0);
                self.changed.notify_one();
                Ok(Value::Null)
            }
            Request::Tasks {
                after,
                limit,
                pending,
                message,
            } if sender.is_none() => store::tasks(db, after, limit, pending, message),
            Request::Post(post) if !post.urgent || sender.is_none() => self.post(db, &author, post),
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
        }
        let leaving = remove && topic.is_none();
        {
            let mut roster = self.roster();
            for (name, generation) in members {
                let worker = roster.worker(name, generation)?;
                if worker.ephemeral
                    || (!matches!(worker.phase, Phase::Idle(_)) && (leaving || !worker.member))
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
        store::membership(db, members, topic, remove)?;
        let mut roster = self.roster();
        roster.directory.topic(None, 0);
        for (name, generation) in members {
            let worker = roster.worker(name, generation)?;
            if worker.member == leaving {
                worker.member = !leaving;
                worker.briefed_on = None;
                let role = worker.role.clone();
                roster.directory.remove(leaving, name);
                roster.directory.add(!leaving, name, role);
            }
        }
        if let Some(topic) = topic {
            roster.directory.update(Some(topic), 0);
            if remove {
                self.reconcile_waiting(db, &mut roster, Some(topic))?;
            } else if store::has_waiting(db, topic)? {
                for (name, _) in members {
                    self.take_waiting(db, &mut roster, name)?;
                }
            }
        }
        self.changed.notify_one();
        Ok(Value::Null)
    }

    fn post(
        self: &Arc<Self>,
        db: &mut Connection,
        sender: &Author<'_>,
        mut post: Post,
    ) -> Result<Value> {
        let author = sender.name;
        super::validate_prompt(&post.text)?;
        if post.text.len() > 64 * 1024 {
            return Err("swarm post exceeds 64 KiB".into());
        }
        if let Some(parent) = post.reply_to {
            let topic = store::message_topic(db, parent)?;
            if post.queue || !post.to.is_empty() || (post.topic.is_some() && post.topic != topic) {
                return Err("a reply inherits the parent topic and cannot assign work".into());
            }
            post.topic = topic;
        } else if post.topic.is_none()
            && !post.queue
            && let Some(task) = sender.task
        {
            post.topic = store::task_topic(db, task)?;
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
        let tx = db.transaction()?;
        let id = store::append(&tx, author, &post, first, notify_main)?;
        tx.commit()?;
        self.roster().directory.posted(topic);
        self.changed.notify_one();
        if notify_main || !post.to.is_empty() {
            let prompt = board_prompt(id, author, topic, &post.text, post.urgent);
            if notify_main {
                self.jobs.post(Notice::Tagged {
                    sender: author.into(),
                    post: id,
                    body: prompt.clone(),
                });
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

    fn author<'a>(
        &mut self,
        sender: Option<&'a Address>,
    ) -> std::result::Result<Author<'a>, String> {
        if !self.swarm_active() {
            return Err("swarm access is disabled".into());
        }
        let Some((name, generation)) = sender else {
            return Ok(Author {
                name: "main",
                task: None,
            });
        };
        let worker = self.worker(name, generation)?;
        if !worker.member {
            return Err("not a swarm member".into());
        }
        let task = worker.working_task().ok_or("not an active swarm member")?;
        Ok(Author {
            name,
            task: Some(task),
        })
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
