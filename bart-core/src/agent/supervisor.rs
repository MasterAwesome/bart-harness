mod directory;
mod driver;
mod notice;
pub(crate) use notice::Notice;
pub(crate) mod swarm;

pub use crate::record::{Inspection, InspectionScope};
use directory::Directory;
pub use directory::{AgentRow, BoardCursor, BoardPage, BoardPost, BoardTask, BoardTaskState};
use driver::{Assignment, Driver, Route};

use std::{
    collections::{BTreeMap, VecDeque},
    ops::Bound::{Excluded, Unbounded},
    path::{Path, PathBuf},
    sync::{Arc, Mutex, MutexGuard, Weak},
};

use futures_util::{StreamExt, stream::FuturesUnordered};
use tokio::sync::{Notify, OwnedRwLockWriteGuard, RwLock};
use tokio_util::sync::CancellationToken;

use super::{Opener, Settings};
use crate::{
    approval::Answer,
    conversation::Conversation,
    history::{AgentOutcome, Message, Notification, NotificationKind},
    preferences::State,
    provider::{self, Provider, Visibility},
    record::Sessions,
    tool::{Jobs, Live},
};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AgentStatus {
    Idle,
    Working,
    Stopping,
    Delivering,
    Closing,
    CloseFailed,
}

impl AgentStatus {
    #[must_use]
    pub const fn label(self) -> &'static str {
        match self {
            Self::Idle => "idle",
            Self::Working => "working",
            Self::Stopping => "stopping",
            Self::Delivering => "delivering",
            Self::Closing => "closing",
            Self::CloseFailed => "close failed",
        }
    }
}

impl serde::Serialize for AgentStatus {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.serialize_str(self.label())
    }
}

#[derive(Clone, Debug, serde::Serialize)]
pub struct AgentInfo {
    pub name: String,
    pub role: Option<Arc<str>>,
    pub generation: String,
    pub provider: String,
    pub model: String,
    pub effort: Option<String>,
    pub task: Option<u64>,
    pub status: AgentStatus,
    pub jobs_running: usize,
    pub queued: usize,
    #[serde(skip)]
    pub revision: u64,
    #[serde(skip)]
    pub member: bool,
}

impl AgentInfo {
    #[must_use]
    pub fn can_stop(&self) -> bool {
        self.status == AgentStatus::Working
            || (self.status == AgentStatus::Idle && self.jobs_running > 0)
    }
}

#[derive(Default, serde::Deserialize)]
pub(crate) struct AgentRoute {
    provider: Option<String>,
    model: Option<String>,
    effort: Option<String>,
}

impl AgentRoute {
    fn resolve(self, parent: Settings, config: &Path) -> Result<Settings, String> {
        let switched_provider = self
            .provider
            .as_deref()
            .is_some_and(|name| name != parent.provider.name());
        let provider = match self.provider {
            Some(name) if name != parent.provider.name() => Provider::named(&name, config)?,
            _ => parent.provider,
        };
        let model = match self.model {
            Some(model) => model,
            None if switched_provider => {
                return Err("subagent provider override requires an explicit model".into());
            }
            None => parent.model,
        };
        if model.trim().is_empty() {
            return Err("empty subagent model".into());
        }
        if self
            .effort
            .as_deref()
            .is_some_and(|effort| effort.trim().is_empty())
        {
            return Err("empty subagent effort".into());
        }
        Ok(Settings {
            provider,
            model,
            reasoning_effort: self.effort,
        })
    }
}

enum Phase {
    Idle(Option<u64>),
    Running(u64, CancellationToken),
    Delivering(u64),
    Closing,
    CloseFailed,
}

#[derive(Clone, Copy)]
struct Completion {
    id: u64,
    route: Route,
    state: AgentOutcome,
    parked: bool,
}

struct Worker {
    generation: String,
    role: Option<Arc<str>>,
    briefed_on: Option<Arc<str>>,
    settings: Settings,
    ephemeral: bool,
    member: bool,
    driver: Option<Driver>,
    phase: Phase,
    queued: VecDeque<Assignment>,
    revision: u64,
    context: Option<Weak<crate::tool::Context>>,
}

impl Worker {
    fn new(generation: String, settings: Settings, role: Option<String>, ephemeral: bool) -> Self {
        Self {
            generation,
            role: role.map(Arc::from),
            briefed_on: None,
            settings,
            ephemeral,
            member: false,
            driver: None,
            phase: Phase::Idle(None),
            queued: VecDeque::new(),
            revision: 0,
            context: None,
        }
    }

    fn jobs_running(&self) -> usize {
        self.context
            .as_ref()
            .and_then(Weak::upgrade)
            .map_or(0, |ctx| ctx.jobs.running_count())
    }

    fn info(&self, name: &str) -> AgentInfo {
        let jobs_running = self.jobs_running();
        let (status, task) = match &self.phase {
            Phase::Running(id, cancel) if cancel.is_cancelled() => {
                (AgentStatus::Stopping, Some(*id))
            }
            Phase::Running(id, _) => (AgentStatus::Working, Some(*id)),
            Phase::Idle(_) => (AgentStatus::Idle, None),
            Phase::Delivering(_) => (AgentStatus::Delivering, None),
            Phase::Closing => (AgentStatus::Closing, None),
            Phase::CloseFailed => (AgentStatus::CloseFailed, None),
        };
        AgentInfo {
            name: name.into(),
            role: self.role.clone(),
            generation: self.generation.clone(),
            provider: self.settings.provider.name().to_owned(),
            model: self.settings.model.clone(),
            effort: self.settings.reasoning_effort.clone(),
            task,
            status,
            jobs_running,
            queued: self.queued.len(),
            revision: self.revision,
            member: self.member,
        }
    }

    fn working_task(&self) -> Option<u64> {
        match &self.phase {
            Phase::Running(id, cancel) if !cancel.is_cancelled() => Some(*id),
            _ => None,
        }
    }

    fn available(&self) -> bool {
        matches!(self.phase, Phase::Idle(_)) || self.working_task().is_some()
    }

    fn enqueue(&mut self, task: Assignment) {
        if task.route == Route::Urgent {
            let at = self
                .queued
                .partition_point(|queued| queued.route == Route::Urgent);
            self.queued.insert(at, task);
        } else {
            self.queued.push_back(task);
        }
    }

    fn detach(&mut self) {
        self.context = None;
        self.driver = None;
    }

    fn stop(&self) {
        if let Phase::Running(_, cancel) = &self.phase {
            cancel.cancel();
        }
        if let Some(ctx) = self.context.as_ref().and_then(Weak::upgrade) {
            ctx.jobs.stop_all();
        }
    }
}

impl Drop for Worker {
    fn drop(&mut self) {
        self.stop();
    }
}

#[derive(Clone, Copy, Default, PartialEq, Eq)]
enum SwarmAccess {
    #[default]
    Inactive,
    Active {
        session_subagents: bool,
    },
}

struct Roster {
    settings: Settings,
    workers: BTreeMap<String, Worker>,
    directory: Directory,
    swarm: SwarmAccess,
    next_task: u64,
    active: usize,
    pending_replies: usize,
    swarm_batch: swarm::Batch,
    review_due: bool,
    forward_approvals: bool,
    approvals: VecDeque<(String, Answer)>,
    closed: bool,
}

impl Roster {
    fn worker(&mut self, name: &str, generation: &str) -> Result<&mut Worker, String> {
        self.workers
            .get_mut(name)
            .filter(|w| w.generation == generation)
            .ok_or_else(|| format!("subagent '{name}' is closed"))
    }

    fn reserve_tasks(&mut self, count: u64) -> Result<u64, String> {
        let start = self.next_task;
        self.next_task = start
            .checked_add(count)
            .ok_or("subagent task IDs exhausted")?;
        Ok(start)
    }

    fn dispatch(
        &mut self,
        owner: &Arc<AgentSupervisor>,
        name: &str,
        task: Assignment,
    ) -> Result<(), String> {
        if self.closed {
            return Err("session is closing".into());
        }
        let worker = self
            .workers
            .get_mut(name)
            .ok_or_else(|| format!("subagent '{name}' is closed"))?;
        if worker.member != task.route.board() {
            return Err("swarm membership changed".into());
        }
        if matches!(worker.phase, Phase::Idle(_)) {
            worker.start(owner, name, self.forward_approvals, task)?;
            if worker.member {
                self.review_due = false;
                self.swarm_batch.start(&owner.jobs);
            } else {
                self.pending_replies += 1;
            }
            self.active += 1;
        } else if !worker.ephemeral && worker.working_task().is_some() {
            worker.enqueue(task);
            worker.revision += 1;
        } else {
            return Err(format!("subagent '{name}' is busy"));
        }
        owner.changed.notify_one();
        Ok(())
    }

    fn advance(
        &mut self,
        name: &str,
        generation: &str,
        done: Completion,
        cancelled: bool,
    ) -> Option<Assignment> {
        if let Ok(worker) = self.worker(name, generation) {
            if cancelled {
                worker.queued.clear();
            }
            if !matches!(worker.phase, Phase::Closing) {
                worker.revision += 1;
                if let Some(next) = worker.queued.pop_front() {
                    worker.phase = next.running_phase();
                    return Some(next);
                }
                if done.parked {
                    worker.detach();
                }
                worker.phase = if worker.ephemeral && done.state == AgentOutcome::Completed {
                    Phase::Delivering(done.id)
                } else {
                    Phase::Idle(Some(done.id))
                };
                self.active -= 1;
            }
        }
        if !done.route.board() {
            self.pending_replies -= 1;
        }
        None
    }

    fn check_create(&self, name: &str) -> Result<(), String> {
        if self.closed {
            return Err("session is closing".into());
        }
        if self.workers.contains_key(name) {
            return Err(format!("subagent '{name}' already exists"));
        }
        Ok(())
    }
}

pub struct AgentSupervisor {
    opener: Opener,
    dir: PathBuf,
    preferences: State,
    jobs: Arc<Jobs>,
    roster: Mutex<Roster>,
    boards: swarm::Store,
    authority: tokio::sync::watch::Sender<Vec<Arc<str>>>,
    admission: Arc<RwLock<()>>,
    changed: Arc<Notify>,
}

fn valid_name(name: &str) -> bool {
    name != "main" && !name.is_empty() && !name.chars().any(crate::terminal_text::unsafe_character)
}

impl AgentSupervisor {
    pub(super) fn open(
        opener: Opener,
        root: &std::path::Path,
        settings: Settings,
        preferences: State,
        jobs: Arc<Jobs>,
        history: &Conversation,
    ) -> Result<Arc<Self>, String> {
        let dir = root.join("agents");
        let mut workers = BTreeMap::<String, Worker>::new();
        let mut duplicates = Vec::new();
        let mut providers = BTreeMap::new();
        if let Ok(entries) = std::fs::read_dir(&dir) {
            for item in entries.flatten() {
                let Ok(generation) = item.file_name().into_string() else {
                    continue;
                };
                if generation.starts_with('.') || !item.file_type().is_ok_and(|kind| kind.is_dir())
                {
                    continue;
                }
                let Ok((header, meta)) = Sessions::nested_header(&item.path()) else {
                    continue;
                };
                let Some(name) = header.agent_name.filter(|name| valid_name(name)) else {
                    continue;
                };
                if !header.delegated || header.generation_id.as_ref() != Some(&generation) {
                    continue;
                }
                let Ok(provider) = providers.entry(meta.provider.clone()).or_insert_with(|| {
                    Provider::named(&meta.provider, opener.services.config_dir())
                }) else {
                    continue;
                };
                let route = Settings {
                    provider: provider.clone(),
                    model: meta.model,
                    reasoning_effort: meta.effort,
                };
                let mut candidate = Worker::new(generation, route, header.role, header.ephemeral);
                match workers.entry(name) {
                    std::collections::btree_map::Entry::Vacant(slot) => {
                        slot.insert(candidate);
                    }
                    std::collections::btree_map::Entry::Occupied(mut slot) => {
                        let current = slot.get_mut();
                        if (!candidate.ephemeral, &candidate.generation)
                            > (!current.ephemeral, &current.generation)
                        {
                            std::mem::swap(current, &mut candidate);
                        }
                        duplicates.push((slot.key().clone(), candidate));
                    }
                }
            }
        }
        let last = history
            .history()
            .iter()
            .filter_map(|m| match m {
                Message::Notification(Notification {
                    kind: NotificationKind::AgentEvent { task_id, .. },
                    ..
                }) => Some(*task_id),
                _ => None,
            })
            .max()
            .unwrap_or(0);
        let mut directory = Directory::default();
        let board_root = opener
            .sessions
            .resolve_root(root)
            .map_err(|e| e.to_string())?;
        let (boards, last_board_task) =
            swarm::Store::open(&board_root, &mut workers, duplicates, &mut directory)
                .map_err(|e| format!("cannot open swarms: {e}"))?;
        for (name, worker) in &workers {
            directory.add(worker.member, name, worker.role.clone());
        }
        Ok(Arc::new(Self {
            boards,
            opener,
            dir,
            preferences,
            jobs,
            roster: Mutex::new(Roster {
                workers,
                directory,
                swarm: SwarmAccess::Inactive,
                settings,
                next_task: last.max(last_board_task).saturating_add(1),
                active: 0,
                pending_replies: 0,
                swarm_batch: swarm::Batch::default(),
                review_due: false,
                forward_approvals: false,
                approvals: VecDeque::new(),
                closed: false,
            }),
            authority: tokio::sync::watch::Sender::new(Vec::new()),
            admission: Arc::default(),
            changed: Arc::default(),
        }))
    }

    fn roster(&self) -> MutexGuard<'_, Roster> {
        self.roster
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    pub(crate) fn swarm_active(&self) -> bool {
        self.roster().swarm_active()
    }

    pub(crate) fn swarm_delegation(&self) -> bool {
        self.roster().swarm_delegation()
    }

    pub(super) fn activate_swarm(&self) {
        self.roster().swarm = SwarmAccess::Active {
            session_subagents: true,
        };
    }

    pub(super) fn suspend_swarm_delegation(&self) {
        let mut roster = self.roster();
        roster.review_due = false;
        if let SwarmAccess::Active { session_subagents } = &mut roster.swarm {
            *session_subagents = false;
        }
    }

    pub(super) fn sync_history(&self, history: &[Message]) {
        let active = history
            .iter()
            .any(|message| matches!(message, Message::Swarm(_)));
        {
            let mut roster = self.roster();
            if !active {
                roster.review_due = false;
                roster.swarm = SwarmAccess::Inactive;
            } else if !roster.swarm_active() {
                roster.swarm = SwarmAccess::Active {
                    session_subagents: true,
                };
            }
        }
        self.authority.send_replace(
            history
                .iter()
                .filter_map(|message| match message {
                    Message::User(text) => Some(text.clone()),
                    Message::UserSource(source) => Some(source.text.clone()),
                    _ => None,
                })
                .collect(),
        );
    }

    pub(super) fn user_input(&self, text: &Arc<str>) {
        self.roster().review_due = false;
        self.authority.send_modify(|users| users.push(text.clone()));
    }

    pub(super) fn forward_approvals(&self) {
        self.roster().forward_approvals = true;
    }

    pub(super) fn select(&self, settings: &Settings) {
        self.roster().settings = settings.clone();
    }

    pub(crate) async fn models(&self, query: &str) -> Result<impl serde::Serialize, String> {
        let query = query.trim().to_lowercase();
        let services = &self.opener.services;
        let current = self.roster().settings.provider.clone();
        let mut providers = provider::all(services.config_dir())?;
        providers.retain(|p| p.name() != current.name());
        providers.push(current);
        let mut catalogs = BTreeMap::new();
        for provider in providers {
            let Ok(models) = provider::models(&self.opener.client, services, &provider).await
            else {
                continue;
            };
            let matches = |text: &str| text.to_lowercase().contains(&query);
            let all = query.is_empty() || matches(provider.name());
            let efforts = models
                .into_iter()
                .filter(|m| m.visibility == Visibility::Listed && !m.id.trim().is_empty())
                .filter(|m| all || matches(&m.id) || m.name.as_deref().is_some_and(matches))
                .map(|m| (m.id, m.efforts.filter(|levels| !levels.is_empty())))
                .collect::<BTreeMap<_, _>>();
            if !efforts.is_empty() {
                catalogs.insert(provider.name().to_owned(), efforts);
            }
        }
        Ok(catalogs)
    }

    pub fn list(&self) -> Vec<AgentInfo> {
        self.page(None, usize::MAX)
    }

    pub(crate) fn page(&self, after: Option<&str>, limit: usize) -> Vec<AgentInfo> {
        self.roster()
            .workers
            .range::<str, _>((after.map_or(Unbounded, Excluded), Unbounded))
            .take(limit)
            .map(|(name, w)| w.info(name))
            .collect()
    }

    pub fn pending_replies(&self) -> usize {
        self.roster().pending_replies
    }

    pub fn counts(&self) -> (usize, usize) {
        let roster = self.roster();
        (roster.workers.len(), roster.active)
    }

    pub fn active(&self) -> usize {
        self.roster().active
    }

    pub fn get(&self, name: &str) -> Option<AgentInfo> {
        self.roster().workers.get(name).map(|w| w.info(name))
    }

    pub async fn changed(&self) {
        self.changed.notified().await;
    }

    pub fn approval(&self) -> Option<(String, Answer)> {
        let mut roster = self.roster();
        while roster
            .approvals
            .front()
            .is_some_and(|(_, answer)| !answer.pending())
        {
            roster.approvals.pop_front();
        }
        roster.approvals.front().cloned()
    }

    pub fn inspect(
        &self,
        info: &AgentInfo,
        previous: Option<Inspection>,
        scope: InspectionScope,
    ) -> Result<(Inspection, Arc<Live>), String> {
        let live = self
            .roster()
            .worker(&info.name, &info.generation)?
            .context
            .as_ref()
            .and_then(Weak::upgrade)
            .map_or_else(Arc::default, |ctx| ctx.live.clone());
        Inspection::read(&self.dir.join(&info.generation), previous, scope)
            .map(|log| (log, live))
            .map_err(|e| e.to_string())
    }

    pub(crate) async fn create(
        self: &Arc<Self>,
        name: String,
        role: Option<String>,
        route: AgentRoute,
        oneoff: Option<String>,
    ) -> Result<AgentInfo, String> {
        let admission = self.admit()?;
        let name = name.trim().to_owned();
        if !valid_name(&name) {
            return Err("expected a nonempty terminal-safe subagent name other than 'main'".into());
        }
        let role = role.map(|s| s.trim().to_owned());
        if role.as_ref().is_some_and(|s| {
            s.is_empty()
                || s.chars().any(crate::terminal_text::unsafe_character)
                || s.chars().count() > 160
        }) {
            return Err("expected a one-line role of 1–160 characters".into());
        }
        let ephemeral = oneoff.is_some();
        if let Some(prompt) = &oneoff {
            validate_prompt(prompt)?;
        }
        let parent = {
            let roster = self.roster();
            roster.check_create(&name)?;
            roster.settings.clone()
        };
        let dir = self.dir.clone();
        let agent_name = name.clone();
        let agent_role = role.clone();
        let cwd = self.opener.cwd.clone();
        let config = self.opener.services.config_dir().to_owned();
        let (settings, pending, _admission) = tokio::task::spawn_blocking(move || {
            let settings = route.resolve(parent, &config)?;
            let meta = settings.meta(&cwd);
            let project = super::prompt::project(&cwd);
            let pending =
                Sessions::create_nested(&dir, &meta, &project, agent_name, agent_role, ephemeral)
                    .map_err(|error| format!("cannot persist subagent: {error}"))?;
            Ok::<_, String>((settings, pending, admission))
        })
        .await
        .map_err(|e| e.to_string())??;
        let mut roster = self.roster();
        roster.check_create(&name)?;
        let generation = pending.commit();
        let worker = Worker::new(generation.clone(), settings, role, ephemeral);
        roster.directory.add(false, &name, None);
        roster.workers.insert(name.clone(), worker);
        if let Some(prompt) = oneoff {
            self.ask_worker(&mut roster, &name, &generation, prompt)?;
        } else {
            self.changed.notify_one();
        }
        Ok(roster.worker(&name, &generation)?.info(&name))
    }

    pub(crate) fn ask(
        self: &Arc<Self>,
        name: &str,
        generation: &str,
        prompt: String,
    ) -> Result<u64, String> {
        let _admission = self.admit()?;
        validate_prompt(&prompt)?;
        self.ask_worker(&mut self.roster(), name, generation, prompt)
    }

    fn ask_worker(
        self: &Arc<Self>,
        roster: &mut Roster,
        name: &str,
        generation: &str,
        prompt: String,
    ) -> Result<u64, String> {
        if roster.worker(name, generation)?.member {
            return Err("use the message board to assign work to a swarm member".into());
        }
        let id = roster.reserve_tasks(1)?;
        roster.dispatch(
            self,
            name,
            Assignment::new(id, Arc::new(prompt), Route::Parent),
        )?;
        Ok(id)
    }

    pub fn stop_observed(&self, observed: &AgentInfo) -> Result<(), String> {
        let mut roster = self.roster();
        let worker = roster.worker(&observed.name, &observed.generation)?;
        let active = match observed.task {
            Some(id) => worker.working_task() == Some(id),
            None => matches!(worker.phase, Phase::Idle(_)) && observed.jobs_running > 0,
        };
        if !active
            || worker.revision != observed.revision
            || worker.jobs_running() != observed.jobs_running
        {
            return Err("assignment or jobs changed".into());
        }
        worker.stop();
        self.changed.notify_one();
        Ok(())
    }

    pub fn stop(&self, name: &str, generation: &str, task: Option<u64>) -> Result<(), String> {
        let mut roster = self.roster();
        let worker = roster.worker(name, generation)?;
        match worker.phase {
            Phase::Running(current, _)
                if task.is_none()
                    || Some(current) == task
                    || worker.queued.iter().any(|t| Some(t.id) == task) =>
            {
                worker.stop();
            }
            Phase::Idle(last) if task.is_none() || task == last => worker.stop(),
            _ => return Err("assignment is no longer active".into()),
        }
        self.changed.notify_one();
        Ok(())
    }

    fn admit(&self) -> Result<tokio::sync::OwnedRwLockReadGuard<()>, String> {
        self.admission
            .clone()
            .try_read_owned()
            .map_err(|_| "subagent environment is changing".into())
    }

    pub(crate) async fn close(
        self: &Arc<Self>,
        name: &str,
        generation: &str,
    ) -> Result<(), String> {
        let admission = self.admit()?;
        let (driver, ephemeral) = {
            let mut roster = self.roster();
            let worker = roster.worker(name, generation)?;
            if matches!(worker.phase, Phase::Closing) {
                return Err(format!("subagent '{name}' is closing"));
            }
            let running = matches!(worker.phase, Phase::Running(..));
            worker.stop();
            worker.phase = Phase::Closing;
            let closing = (worker.driver.take(), worker.ephemeral);
            if !running {
                roster.active += 1;
            }
            closing
        };
        self.changed.notify_one();
        let owner = self.clone();
        let name = name.to_owned();
        let generation = generation.to_owned();
        tokio::spawn(async move {
            let _guard = admission;
            let result = owner.delete(&generation, driver, ephemeral).await;
            let mut roster = owner.roster();
            roster.active -= 1;
            if let Ok(worker) = roster.worker(&name, &generation) {
                if result.is_ok() {
                    let member = worker.member;
                    roster.directory.remove(member, &name);
                    roster.workers.remove(&name);
                } else {
                    worker.phase = Phase::CloseFailed;
                }
            }
            owner.changed.notify_one();
            result
        })
        .await
        .map_err(|e| e.to_string())?
    }

    async fn delete(
        &self,
        generation: &str,
        driver: Option<Driver>,
        ephemeral: bool,
    ) -> Result<(), String> {
        if let Some(driver) = driver {
            driver.finish().await?;
        }
        if !ephemeral {
            self.boards.forget(generation).await?;
        }
        let dir = self.dir.clone();
        let generation = generation.to_owned();
        match tokio::task::spawn_blocking(move || Sessions::delete_nested(&dir, &generation))
            .await
            .map_err(|error| error.to_string())?
        {
            Ok(()) => Ok(()),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
            Err(error) => Err(format!("cannot delete subagent: {error}")),
        }
    }

    pub(super) async fn delivered(self: &Arc<Self>, messages: &[Message], recorded: bool) {
        let mut closing = FuturesUnordered::new();
        let parallelism = if messages.len() > 1 {
            std::thread::available_parallelism().map_or(1, usize::from)
        } else {
            1
        };
        for message in messages {
            let Message::Notification(Notification {
                kind:
                    NotificationKind::AgentEvent {
                        generation,
                        name,
                        state: AgentOutcome::Completed,
                        task_id,
                        ..
                    },
                ..
            }) = message
            else {
                continue;
            };
            {
                let mut roster = self.roster();
                let Ok(worker) = roster.worker(name, generation) else {
                    continue;
                };
                if !matches!(worker.phase, Phase::Delivering(id) if id == *task_id) {
                    continue;
                }
                if !recorded {
                    worker.phase = Phase::Idle(None);
                    self.changed.notify_one();
                    continue;
                }
            }
            closing.push(async move {
                if let Err(error) = self.close(name, generation).await {
                    self.jobs.post(Notice::reply(
                        (name, generation),
                        *task_id,
                        AgentOutcome::Failed,
                        None,
                        &format!("Automatic close failed: {error}. Call close() again."),
                        true,
                    ));
                }
            });
            if closing.len() >= parallelism {
                closing.next().await;
            }
        }
        while closing.next().await.is_some() {}
    }

    pub(super) fn guard_fork(&self) -> Result<OwnedRwLockWriteGuard<()>, String> {
        self.guard_idle("forking", |worker| {
            !matches!(worker.phase, Phase::Idle(_)) || !worker.queued.is_empty()
        })
    }

    pub(super) fn ensure_idle(&self) -> Result<OwnedRwLockWriteGuard<()>, String> {
        self.guard_idle("changing its environment", |worker| {
            matches!(worker.phase, Phase::Running(..) | Phase::Closing)
        })
    }

    fn guard_idle(
        &self,
        action: &str,
        busy: impl Fn(&Worker) -> bool,
    ) -> Result<OwnedRwLockWriteGuard<()>, String> {
        let guard = self
            .admission
            .clone()
            .try_write_owned()
            .map_err(|_| "subagent is opening or closing")?;
        for (name, worker) in &self.roster().workers {
            if busy(worker) || worker.jobs_running() > 0 {
                return Err(format!(
                    "subagent '{name}' is busy; stop it or wait before {action}"
                ));
            }
        }
        Ok(guard)
    }

    pub(super) async fn reset(&self) -> Result<(), String> {
        let _guard = self.admission.write().await;
        let result = self.stop_drivers().await;
        let mut roster = self.roster();
        roster.review_due = false;
        roster.swarm_batch.clear(&self.jobs);
        result
    }

    pub(super) async fn stop_drivers(&self) -> Result<(), String> {
        let drivers: Vec<_> = self
            .roster()
            .workers
            .values_mut()
            .filter_map(|worker| {
                worker.stop();
                worker.driver.take().map(Driver::finish)
            })
            .collect();
        let mut result = Ok(());
        for driver in drivers {
            result = result.and(driver.await);
        }
        result
    }

    pub(super) async fn shutdown(&self) -> Result<(), String> {
        self.roster().closed = true;
        let _guard = self.admission.write().await;
        self.stop_drivers().await
    }
}

fn validate_prompt(prompt: &str) -> Result<(), String> {
    if prompt.trim().is_empty() {
        return Err("expected a nonempty subagent prompt".into());
    }
    Ok(())
}

#[test]
fn agent_statuses_keep_their_wire_names() {
    for (status, name) in [
        (AgentStatus::Idle, "idle"),
        (AgentStatus::Working, "working"),
        (AgentStatus::Stopping, "stopping"),
        (AgentStatus::Delivering, "delivering"),
        (AgentStatus::Closing, "closing"),
        (AgentStatus::CloseFailed, "close failed"),
    ] {
        assert_eq!(serde_json::json!(status), name);
    }
}
