use std::fmt::Write as _;

use reqwest::Client;

use crate::{
    diagnostics::Attempts,
    history::Message,
    provider::{self, Provider, Request},
    runtime::Services,
};

const SEARCH_CONCURRENCY: usize = 8;
const INSTRUCTIONS: &str = "Search the web and give resources related to this query.";

pub(crate) struct Route {
    pub client: Client,
    pub services: Services,
    pub provider: Provider,
    pub model: String,
    pub effort: Option<String>,
    pub summaries: bool,
    pub(crate) diagnostics: Option<std::sync::Arc<crate::diagnostics::Log>>,
}

const MAX_CONTINUATIONS: u32 = 8;

pub(super) async fn search(
    route: &Route,
    queries: &[String],
    live: &super::live::Progress,
) -> Vec<String> {
    let resolved = resolve_search(route).await;
    let mut output = Vec::with_capacity(queries.len());
    for batch in queries.chunks(SEARCH_CONCURRENCY) {
        let start = output.len();
        output.extend(
            futures_util::future::join_all(batch.iter().enumerate().map(|(index, query)| {
                let activity = live.scoped_activity(&format!("web_search({query:?})"));
                let resolved = &resolved;
                async move {
                    let result = match resolved {
                        Ok(max_output_tokens) => {
                            search_with(route, *max_output_tokens, query).await
                        }
                        Err(error) => Err(error.clone()),
                    };
                    activity.finish(result.is_ok());
                    let number = start + index + 1;
                    match result {
                        Ok(text) if queries.len() == 1 => text,
                        Ok(text) if text.is_empty() => format!(r#"<search n="{number}"/>"#),
                        Ok(text) => format!("<search n=\"{number}\">\n{text}\n</search>"),
                        Err(error) => {
                            let error = crate::xml::text(error);
                            if queries.len() == 1 {
                                format!(r#"<search failed="true">{error}</search>"#)
                            } else {
                                format!(r#"<search n="{number}" failed="true">{error}</search>"#)
                            }
                        }
                    }
                }
            }))
            .await,
        );
    }
    output
}

async fn resolve_search(route: &Route) -> Result<Option<u64>, String> {
    match provider::models(&route.client, &route.services, &route.provider).await {
        Ok(models) => Ok(models
            .into_iter()
            .find(|model| model.id == route.model)
            .and_then(|model| model.max_output_tokens)),
        Err(provider::Error::Credential(problem)) => Err(problem),
        Err(_) => Ok(None),
    }
}

#[cfg(test)]
async fn search_one(route: &Route, query: &str) -> Result<String, String> {
    let max_output_tokens = resolve_search(route).await?;
    search_with(route, max_output_tokens, query).await
}

async fn search_with(
    route: &Route,
    max_output_tokens: Option<u64>,
    query: &str,
) -> Result<String, String> {
    let mut history = vec![Message::User(query.into())];
    let mut attempt = 1u32;
    loop {
        let request = Request {
            provider: &route.provider,
            model: &route.model,
            instructions: INSTRUCTIONS,
            history: crate::provider::History::Slice(&history),
            tools: provider::Tools::WebSearch,
            modalities: Default::default(),
            tool_input: crate::preferences::InputMode::default(),
            service_tier: Default::default(),
            reasoning_effort: route.effort.as_deref(),
            summaries: route.summaries,
            verbosity: None,
            image_detail: provider::ImageDetail::High,
            max_output_tokens,
            cache: None,
        };
        let mut attempts = route
            .diagnostics
            .as_ref()
            .map(|log| Attempts::new(log, attempt));
        let assistant = provider::stream(
            &route.client,
            &route.services,
            &request,
            |_: crate::provider::Delta<'_>| {},
            attempts.as_mut(),
        )
        .await
        .map_err(|error| match error {
            provider::Error::Credential(problem) => problem,
            _ => format!("web search failed: {error}"),
        })?;
        let continues = assistant.continues;
        history.push(Message::Assistant(assistant));
        if !continues {
            return Ok(render(&provider::search::collect(
                route.provider.protocol(),
                &history,
            )));
        }
        if attempt >= MAX_CONTINUATIONS {
            return Err(format!(
                "web search did not complete after {MAX_CONTINUATIONS} continuations"
            ));
        }
        attempt = attempt.saturating_add(1);
    }
}

fn render(found: &provider::search::SearchResult) -> String {
    let mut text = found.answer.trim().to_owned();
    if text.is_empty() {
        text.push_str("(no answer)");
    }
    if !found.sources.is_empty() {
        text.push_str("\n\nSources:");
        for (number, source) in found.sources.iter().enumerate() {
            let _ = write!(text, "\n{}. ", number + 1);
            if !source.title.is_empty() {
                let _ = write!(text, "{} — ", source.title);
            }
            text.push_str(&source.url);
            for claim in &source.claims {
                let _ = write!(text, "\n   supports: \"{claim}\"");
            }
        }
    }
    if !found.errors.is_empty() {
        let _ = write!(
            text,
            "\n\n{}",
            crate::xml::line(
                "search",
                format!(
                    "some searches failed ({}); the answer may be incomplete",
                    found.errors.join(", ")
                )
            )
        );
    }
    text
}

#[cfg(test)]
mod tests;
