use crate::history::Message;

use super::{Protocol, chat, gemini, messages, responses};

pub(crate) struct Source {
    pub(crate) url: String,
    pub(crate) title: String,
    pub(crate) claims: Vec<String>,
}

#[derive(Default)]
pub(crate) struct SearchResult {
    pub(crate) answer: String,
    pub(crate) sources: Vec<Source>,
    pub(crate) errors: Vec<String>,
}

impl SearchResult {
    pub(super) fn source(&mut self, url: Option<&str>, title: Option<&str>) -> Option<&mut Source> {
        let url = url.filter(|url| !url.is_empty())?;
        if let Some(at) = self.sources.iter().position(|source| source.url == url) {
            return Some(&mut self.sources[at]);
        }
        self.sources.push(Source {
            url: url.to_owned(),
            title: title.unwrap_or_default().trim().to_owned(),
            claims: Vec::new(),
        });
        self.sources.last_mut()
    }

    pub(super) fn cite(&mut self, url: Option<&str>, title: Option<&str>, claim: &str) {
        let claim = claim.trim();
        if let Some(source) = self.source(url, title)
            && !claim.is_empty()
            && !source.claims.iter().any(|stored| stored == claim)
        {
            source.claims.push(claim.to_owned());
        }
    }
}

pub(super) fn span(text: &str, start: Option<usize>, end: Option<usize>) -> String {
    match (start, end) {
        (Some(start), Some(end)) if start <= end => {
            text.chars().skip(start).take(end - start).collect()
        }
        _ => String::new(),
    }
}

pub(crate) fn collect(protocol: Protocol, history: &[Message]) -> SearchResult {
    let mut result = SearchResult::default();
    for assistant in history.iter().filter_map(|message| match message {
        Message::Assistant(assistant) => Some(assistant),
        _ => None,
    }) {
        let parts = &assistant.parts;
        for part in parts {
            if let crate::history::Content::Text(text) = &part.content {
                result.answer.push_str(text);
            }
        }
        match protocol {
            Protocol::Responses => responses::collect_search(parts, &mut result),
            Protocol::Chat => chat::collect_search(parts, &mut result),
            Protocol::Messages => messages::collect_search(parts, &mut result),
            Protocol::Gemini => gemini::collect_search(parts, &mut result),
            Protocol::Claude => {}
        }
    }
    result
}
