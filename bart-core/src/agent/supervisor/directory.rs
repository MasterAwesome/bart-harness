use std::{
    collections::BTreeMap,
    ops::Bound::{Excluded, Unbounded},
    sync::Arc,
};

use super::{AgentInfo, AgentSupervisor, Roster};
use crate::history::AgentOutcome;

#[derive(Clone, Debug)]
pub enum AgentRow {
    Board {
        topic: Option<Arc<str>>,
        posts: usize,
        revision: u64,
    },
    Agent(AgentInfo),
}

#[derive(Clone, PartialEq, Eq, PartialOrd, Ord)]
enum Entry {
    Board(Option<Arc<str>>),
    Member(String),
    Independent(String),
}

impl Entry {
    fn agent(name: &str, member: bool) -> Self {
        if member {
            Self::Member(name.into())
        } else {
            Self::Independent(name.into())
        }
    }
}

#[derive(Default)]
pub(super) struct Directory {
    pub(super) team: super::swarm::Team,
    rows: BTreeMap<Entry, RowState>,
    pub(super) unrecorded: Vec<u64>,
    error: Option<String>,
}

#[derive(Default)]
struct RowState {
    posts: usize,
    revision: u64,
}

impl Directory {
    pub(super) fn add(&mut self, member: bool, name: &str, role: Option<Arc<str>>) {
        if member {
            self.team.add(name, role);
        }
        self.rows
            .insert(Entry::agent(name, member), RowState::default());
    }

    pub(super) fn remove(&mut self, member: bool, name: &str) {
        if member {
            self.team.remove(name);
        }
        self.rows.remove(&Entry::agent(name, member));
    }

    pub(super) fn topic(&mut self, topic: Option<&str>, posts: usize) {
        self.rows
            .entry(Entry::Board(topic.map(Arc::from)))
            .or_insert(RowState { posts, revision: 0 });
    }

    pub(super) fn posted(&mut self, topic: Option<&str>) {
        self.update(topic, 1);
    }

    pub(super) fn update(&mut self, topic: Option<&str>, new_posts: usize) {
        for key in std::iter::once(None).chain(topic.map(|name| Some(Arc::from(name)))) {
            let row = self.rows.entry(Entry::Board(key)).or_default();
            row.posts += new_posts;
            row.revision = row.revision.wrapping_add(1);
        }
    }

    pub(super) fn invalidate(&mut self, error: Option<String>) {
        self.error = error;
        for (_, row) in self
            .rows
            .iter_mut()
            .take_while(|(key, _)| matches!(key, Entry::Board(_)))
        {
            row.revision = row.revision.wrapping_add(1);
        }
    }
}

impl Roster {
    fn rows(&self, focus: Option<&AgentRow>, radius: usize) -> (Vec<AgentRow>, usize, usize) {
        let key = match focus {
            Some(AgentRow::Agent(info)) => Entry::agent(
                &info.name,
                self.workers
                    .get(&info.name)
                    .map_or(info.member, |w| w.member),
            ),
            Some(AgentRow::Board { topic, .. }) => Entry::Board(topic.clone()),
            None => Entry::Board(None),
        };
        let render = |(key, state): (&Entry, &RowState)| match key {
            Entry::Board(topic) => Some(AgentRow::Board {
                topic: topic.clone(),
                posts: state.posts,
                revision: state.revision,
            }),
            Entry::Independent(name) | Entry::Member(name) => self
                .workers
                .get(name)
                .map(|w| AgentRow::Agent(w.info(name))),
        };
        let entries = &self.directory.rows;
        let mut rows: Vec<_> = entries
            .range((Unbounded, Excluded(&key)))
            .rev()
            .take(radius)
            .filter_map(render)
            .collect();
        rows.reverse();
        let index = rows.len();
        rows.extend(
            entries
                .range(key..)
                .take(radius.saturating_add(1))
                .filter_map(render),
        );
        (rows, index, self.workers.len())
    }
}

impl AgentSupervisor {
    pub fn agent_rows(
        &self,
        focus: Option<&AgentRow>,
        radius: usize,
    ) -> (Vec<AgentRow>, usize, usize) {
        self.roster().rows(focus, radius)
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum BoardTaskState {
    Queued,
    Running,
    Completed,
    Failed,
    Stopped,
}

impl BoardTaskState {
    #[must_use]
    pub const fn label(self) -> &'static str {
        match self {
            Self::Queued => "queued",
            Self::Running => "running",
            Self::Completed => AgentOutcome::Completed.label(),
            Self::Failed => AgentOutcome::Failed.label(),
            Self::Stopped => AgentOutcome::Stopped.label(),
        }
    }
}

impl serde::Serialize for BoardTaskState {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.serialize_str(self.label())
    }
}

#[derive(serde::Serialize)]
pub struct BoardTask {
    pub id: i64,
    pub agent: Option<String>,
    pub state: BoardTaskState,
    pub urgent: bool,
}

#[derive(serde::Serialize)]
pub struct BoardPost {
    pub id: i64,
    pub sender: String,
    pub text: String,
    pub topic: Option<String>,
    pub reply_to: Option<i64>,
    pub pinned: bool,
    pub to: Vec<String>,
    pub tasks: Vec<BoardTask>,
}

#[derive(Clone, Copy, Default, PartialEq, Eq)]
pub enum BoardCursor {
    #[default]
    Latest,
    Before(i64),
    After(i64),
}

#[derive(Default)]
pub struct BoardPage {
    pub posts: Vec<BoardPost>,
    pub older: bool,
    pub newer: bool,
}

impl AgentSupervisor {
    pub fn board_page(
        &self,
        topic: Option<&str>,
        cursor: BoardCursor,
        query: &str,
    ) -> Result<BoardPage, String> {
        if let Some(error) = self.roster().directory.error.take() {
            return Err(error);
        }
        self.boards
            .page(topic, cursor, query)
            .map_err(|e| e.to_string())
    }
}
