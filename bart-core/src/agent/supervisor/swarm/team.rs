use serde_json::{Value, json};
use std::{
    collections::{BTreeMap, BTreeSet, HashMap},
    ops::Bound::{Excluded, Unbounded},
    sync::Arc,
};

const INTRO_BYTES: usize = 8 * 1024;

pub(super) struct Brief {
    objective: Option<String>,
    topics: Option<String>,
    count: usize,
}

impl Brief {
    pub(super) fn new(objective: Option<String>) -> Self {
        Self {
            objective,
            topics: Some(String::new()),
            count: 0,
        }
    }

    pub(super) fn add_topic(&mut self, topic: &str) {
        self.count += 1;
        if let Some(names) = &mut self.topics {
            if !names.is_empty() {
                names.push_str(", ");
            }
            if names.len() + topic.len() > INTRO_BYTES {
                self.topics = None;
            } else {
                names.push_str(topic);
            }
        }
    }
}

fn append_profile(text: &mut String, name: &str, role: Option<&str>) {
    text.push_str(name);
    if let Some(role) = role {
        text.push_str(": ");
        text.push_str(role);
    }
}

#[derive(Default)]
pub(in crate::agent::supervisor) struct Team {
    profiles: BTreeMap<Arc<str>, Option<Arc<str>>>,
    terms: HashMap<String, BTreeSet<Arc<str>>>,
}

fn words(text: &str) -> impl Iterator<Item = String> + '_ {
    text.split(|c: char| !c.is_alphanumeric())
        .filter(|s| !s.is_empty())
        .map(str::to_lowercase)
}

impl Team {
    pub(super) fn is_empty(&self) -> bool {
        self.profiles.is_empty()
    }

    pub(in crate::agent::supervisor) fn add(&mut self, name: &str, role: Option<Arc<str>>) {
        let name = Arc::<str>::from(name);
        for word in words(&name).chain(words(role.as_deref().unwrap_or_default())) {
            self.terms.entry(word).or_default().insert(name.clone());
        }
        self.profiles.insert(name, role);
    }

    pub(in crate::agent::supervisor) fn remove(&mut self, name: &str) {
        if let Some(role) = self.profiles.remove(name) {
            for word in words(name).chain(words(role.as_deref().unwrap_or_default())) {
                if let Some(set) = self.terms.get_mut(&word) {
                    set.remove(name);
                    if set.is_empty() {
                        self.terms.remove(&word);
                    }
                }
            }
        }
    }

    pub(super) fn find(&self, query: &str, after: &str, limit: usize) -> Value {
        let range = (Excluded(after), Unbounded);
        let mut sets = Vec::new();
        for word in words(query) {
            let Some(set) = self.terms.get(&word) else {
                return json!({});
            };
            sets.push(set);
        }
        sets.sort_unstable_by_key(|set| set.len());
        let profile =
            |(name, role): (&Arc<str>, &Option<Arc<str>>)| (name.to_string(), json!(role));
        if let Some((first, rest)) = sets.split_first() {
            Value::Object(
                first
                    .range::<str, _>(range)
                    .filter(|name| rest.iter().all(|set| set.contains(*name)))
                    .take(limit)
                    .filter_map(|name| self.profiles.get_key_value(name))
                    .map(profile)
                    .collect(),
            )
        } else if query.trim().is_empty() {
            Value::Object(
                self.profiles
                    .range::<str, _>(range)
                    .take(limit)
                    .map(profile)
                    .collect(),
            )
        } else {
            json!({})
        }
    }

    pub(super) fn introduction(&self, name: &str, brief: &Brief) -> String {
        let mut intro = String::from("Swarm");
        if let Some(goal) = &brief.objective {
            intro.push_str("\nObjective: ");
            intro.push_str(goal);
        }
        let role = self.profiles.get(name).and_then(Option::as_deref);
        let team_hint = format!("\nTeam: {} workers (swarm.find())", self.profiles.len());
        let topic_hint = format!("\nTopics: {} owned (swarm.topics())", brief.count);
        intro.push_str("\nYou: ");
        let reserved = role.map_or(0, |r| r.len() + 2) + team_hint.len() + topic_hint.len();
        let identity = if intro.len() + name.len() + reserved <= INTRO_BYTES {
            name
        } else {
            "swarm.me"
        };
        append_profile(&mut intro, identity, role);
        if brief.count > 0 {
            if let Some(topics) = &brief.topics
                && intro.len() + "\nTopics: ".len() + topics.len() + team_hint.len() <= INTRO_BYTES
            {
                intro.push_str("\nTopics: ");
                intro.push_str(topics);
            } else {
                intro.push_str(&topic_hint);
            }
        }
        if self.profiles.len() <= 1 {
            return intro;
        }
        let start = intro.len();
        intro.push_str("\nTeam:");
        for (peer, role) in &self.profiles {
            if peer.as_ref() == name {
                continue;
            }
            intro.push_str("\n  ");
            append_profile(&mut intro, peer, role.as_deref());
            if intro.len() > INTRO_BYTES {
                intro.truncate(start);
                intro.push_str(&team_hint);
                break;
            }
        }
        intro
    }
}
