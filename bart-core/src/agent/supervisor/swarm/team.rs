use serde_json::{Value, json};
use std::{
    collections::{BTreeMap, BTreeSet, HashMap},
    fmt::Write as _,
    ops::Bound::{Excluded, Unbounded},
    sync::Arc,
};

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

    pub(super) fn introduction(&self, name: &str) -> String {
        const PROFILE_BYTES: usize = 1536;
        let mut text = String::from("Swarm\nYou: ");
        let role = self.profiles.get(name).and_then(Option::as_deref);
        append_profile(
            &mut text,
            if name.len() <= PROFILE_BYTES {
                name
            } else {
                "swarm.me"
            },
            role,
        );
        if self.profiles.len() > 1 {
            let start = text.len();
            text.push_str("\nTeammates:");
            for (peer, role) in &self.profiles {
                if peer.as_ref() == name {
                    continue;
                }
                if text.len() - start + peer.len() + role.as_ref().map_or(0, |r| r.len())
                    > PROFILE_BYTES
                {
                    text.truncate(start);
                    let _ = write!(
                        text,
                        "\nTeam: {} workers (swarm.find())",
                        self.profiles.len()
                    );
                    break;
                }
                text.push_str("\n  ");
                append_profile(&mut text, peer, role.as_deref());
            }
        }
        text
    }
}
