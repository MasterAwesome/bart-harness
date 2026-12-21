use serde_json::{Value, json};
use std::{
    collections::{BTreeMap, BTreeSet, HashMap},
    ops::Bound::{Excluded, Unbounded},
    sync::Arc,
};

pub(super) const PREVIEW: usize = 12;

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

    pub(super) fn introduction(&self, name: &str, related: &[String]) -> String {
        let mut intro = json!({"you": name, "role": self.profiles.get(name)});
        let small = self.profiles.len() <= PREVIEW;
        let mut peers = serde_json::Map::new();
        let mut room = 1536;
        let mut full = small;
        let mut add = |peer: &str, role: &Option<Arc<str>>| {
            if name == peer || peers.contains_key(peer) {
                return;
            }
            let size = peer.len() + role.as_ref().map_or(0, |s| s.len());
            if size > room {
                full = false;
                return;
            }
            room -= size;
            peers.insert(peer.to_owned(), json!(role));
        };
        if small {
            for (peer, role) in &self.profiles {
                add(peer, role);
            }
        } else {
            for peer in related {
                if let Some(role) = self.profiles.get(peer.as_str()) {
                    add(peer, role);
                }
            }
        }
        intro[if full { "teammates" } else { "related" }] = Value::Object(peers);
        format!("Swarm team: {intro}")
    }
}
