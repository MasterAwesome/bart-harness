use crate::provider::{
    Error, HttpEndpoint, Modalities, Model, Resolved, Visibility, authorize,
    catalog::{model_page, service_tiers},
};
use serde::Deserialize;
use serde_json::Value;
use std::{
    path::PathBuf,
    sync::{LazyLock, Once, OnceLock},
    time::Duration,
};

const BUNDLED: &str = "0.200.0";
static LATEST: OnceLock<String> = OnceLock::new();
static CACHED: LazyLock<Option<String>> = LazyLock::new(|| {
    let bytes = crate::persist::read(&cache_path()?, 64).ok()??;
    String::from_utf8(bytes)
        .ok()
        .filter(|v| is_newer(v, BUNDLED))
});

fn cache_path() -> Option<PathBuf> {
    Some(
        crate::auth::xdg_base("XDG_CACHE_HOME", ".cache")
            .ok()?
            .join("bart/codex-version"),
    )
}

fn parse_version(version: &str) -> Option<(u64, u64, u64)> {
    let mut fields = version.split('.');
    let mut part = || {
        let s = fields.next()?;
        (!s.is_empty() && s.bytes().all(|b| b.is_ascii_digit()))
            .then(|| s.parse().ok())
            .flatten()
    };
    let parsed = (part()?, part()?, part()?);
    fields.next().is_none().then_some(parsed)
}

fn is_newer(candidate: &str, current: &str) -> bool {
    matches!(
        (parse_version(candidate), parse_version(current)),
        (Some(next), Some(known)) if next > known
    )
}

pub(in crate::provider) fn version() -> &'static str {
    if cfg!(test) {
        return BUNDLED;
    }
    LATEST
        .get()
        .or_else(|| CACHED.as_ref())
        .map_or(BUNDLED, String::as_str)
}

pub(in crate::provider) fn discover(client: &reqwest::Client) {
    static START: Once = Once::new();
    if cfg!(test) {
        return;
    }
    START.call_once(|| {
        let head = client
            .head("https://github.com/openai/codex/releases/latest")
            .timeout(Duration::from_secs(5));
        tokio::spawn(async move {
            let Ok(response) = head.send().await else {
                return;
            };
            if response.status().is_success()
                && let Some((_, tag)) = response.url().path().rsplit_once("/tag/")
                && let Some(release) = tag.strip_prefix("rust-v")
                && is_newer(release, version())
                && LATEST.set(release.to_owned()).is_ok()
                && let Some(path) = cache_path()
            {
                tokio::task::spawn_blocking(move || {
                    let _ = crate::persist::replace(&path, version().as_bytes());
                });
            }
        });
    });
}

pub(in crate::provider) async fn list(
    client: &reqwest::Client,
    endpoint: HttpEndpoint<'_>,
    credential: Option<&Resolved>,
) -> Result<Vec<Model>, Error> {
    let version = version();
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
    supported_reasoning_levels: Option<Vec<Level>>,
    default_reasoning_level: Option<String>,
    supports_reasoning_summary_parameter: Option<bool>,
    #[serde(default)]
    support_verbosity: bool,
    default_verbosity: Option<String>,
    service_tiers: Option<Value>,
    input_modalities: Option<Value>,
    output_modalities: Option<Value>,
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
                        .map(|levels| levels.into_iter().map(|level| level.effort).collect()),
                    default_effort: model.default_reasoning_level,
                    summaries: model.supports_reasoning_summary_parameter,
                    verbosity: model.default_verbosity.filter(|_| model.support_verbosity),
                    media: Modalities::parse(
                        model.input_modalities.as_ref(),
                        model.output_modalities.as_ref(),
                    ),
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
