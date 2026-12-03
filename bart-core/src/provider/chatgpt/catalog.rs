use crate::provider::{
    Error, HttpEndpoint, ImageInput, Model, Resolved, Visibility, authorize,
    catalog::{model_page, service_tiers},
};
use serde::Deserialize;
use serde_json::Value;

#[cfg(not(test))]
const CODEX_RELEASES: &str = "https://github.com/openai/codex/releases/latest";
const CODEX_FALLBACK_VERSION: &str = "0.200.0";
#[cfg(not(test))]
static CODEX_VERSION: tokio::sync::OnceCell<String> = tokio::sync::OnceCell::const_new();
#[cfg(test)]
pub(in crate::provider) async fn version() -> &'static str {
    CODEX_FALLBACK_VERSION
}

#[cfg(not(test))]
pub(in crate::provider) async fn version() -> &'static str {
    CODEX_VERSION
        .get_or_init(|| async {
            let latest = async {
                let response = reqwest::Client::builder()
                    .redirect(reqwest::redirect::Policy::none())
                    .timeout(std::time::Duration::from_secs(5))
                    .build()
                    .ok()?
                    .get(CODEX_RELEASES)
                    .send()
                    .await
                    .ok()?;
                let location = response
                    .headers()
                    .get(reqwest::header::LOCATION)?
                    .to_str()
                    .ok()?;
                let version = location
                    .rsplit_once("/tag/")?
                    .1
                    .trim_start_matches(|c: char| !c.is_ascii_digit());
                (!version.is_empty() && version.split('.').all(|part| part.parse::<u64>().is_ok()))
                    .then(|| version.to_owned())
            };
            latest
                .await
                .unwrap_or_else(|| CODEX_FALLBACK_VERSION.to_owned())
        })
        .await
}

pub(in crate::provider) async fn list(
    client: &reqwest::Client,
    endpoint: HttpEndpoint<'_>,
    credential: Option<&Resolved>,
) -> Result<Vec<Model>, Error> {
    let version = version().await;
    let mut url = endpoint.url("/models");
    url.query_pairs_mut().append_pair("client_version", version);
    let builder =
        authorize(client.get(url.clone()), &url, endpoint, credential)?.header("version", version);
    models(&model_page(builder, credential).await?)
}

#[derive(Deserialize)]
struct CodexList {
    models: Vec<Value>,
}

#[derive(Deserialize)]
struct CodexModel {
    slug: String,
    display_name: Option<String>,
    priority: Option<i64>,
    #[serde(default)]
    visibility: Value,
    context_window: Option<u64>,
    max_context_window: Option<u64>,
    #[serde(default)]
    supported_reasoning_levels: Vec<Level>,
    default_reasoning_level: Option<String>,
    supports_reasoning_summary_parameter: Option<bool>,
    #[serde(default)]
    support_verbosity: bool,
    default_verbosity: Option<String>,
    service_tiers: Option<Value>,
    input_modalities: Option<Value>,
}

#[derive(Deserialize)]
struct Level {
    effort: String,
}

pub(in crate::provider) fn models(list: &Value) -> Result<Vec<Model>, Error> {
    let list = CodexList::deserialize(list)
        .map_err(|error| Error::Invalid(format!("invalid model list: {error}")))?;
    let mut listed: Vec<(i64, Model)> = list
        .models
        .iter()
        .filter_map(|model| CodexModel::deserialize(model).ok())
        .map(|model| {
            (
                model.priority.unwrap_or(i64::MAX),
                Model {
                    id: model.slug,
                    visibility: Visibility::parse(&model.visibility),
                    name: model.display_name,
                    service_tiers: model
                        .service_tiers
                        .as_ref()
                        .map_or_else(Vec::new, service_tiers),
                    efforts: model
                        .supported_reasoning_levels
                        .into_iter()
                        .map(|level| level.effort)
                        .collect(),
                    default_effort: model.default_reasoning_level,
                    summaries: model.supports_reasoning_summary_parameter,
                    verbosity: model.default_verbosity.filter(|_| model.support_verbosity),
                    images: model
                        .input_modalities
                        .as_ref()
                        .and_then(ImageInput::from_modalities)
                        .unwrap_or(ImageInput::Supported),
                    context_window: model.context_window,
                    max_context_window: model.max_context_window,
                    max_output_tokens: None,
                },
            )
        })
        .collect();
    listed.sort_by_key(|(priority, _)| *priority);
    Ok(listed.into_iter().map(|(_, model)| model).collect())
}
