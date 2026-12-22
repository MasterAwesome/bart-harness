use crate::provider::{Error, HttpEndpoint, Model, Resolved, authorize, catalog::model_page};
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

pub(in crate::provider) fn models(list: &Value) -> Result<Vec<Model>, Error> {
    let rows = list["models"]
        .as_array()
        .ok_or_else(|| Error::Invalid("invalid model list: expected a models array".into()))?;
    let mut listed: Vec<_> = rows
        .iter()
        .filter_map(|row| {
            let mut model = Model::from_catalog(row["slug"].as_str()?, row);
            model.efforts = row["supported_reasoning_levels"]
                .as_array()
                .and_then(|levels| {
                    levels
                        .iter()
                        .map(|level| level["effort"].as_str().map(str::to_owned))
                        .collect()
                });
            model.default_effort = row["default_reasoning_level"].as_str().map(str::to_owned);
            model.summaries = row["supports_reasoning_summary_parameter"].as_bool();
            model.verbosity = if row["support_verbosity"] == true {
                row["default_verbosity"]
                    .as_str()
                    .map_or(super::super::Verbosity::Unsupported, |value| {
                        super::super::Verbosity::Default(value.to_owned())
                    })
            } else {
                super::super::Verbosity::Unsupported
            };
            model.image_detail = if row["use_responses_lite"] == true {
                Some(super::super::ImageDetail::Omit)
            } else {
                row["supports_image_detail_original"]
                    .as_bool()
                    .map(|supported| {
                        if supported {
                            super::super::ImageDetail::Original
                        } else {
                            super::super::ImageDetail::High
                        }
                    })
            };
            Some((row["priority"].as_i64().unwrap_or(i64::MAX), model))
        })
        .collect();
    listed.sort_by_key(|(priority, _)| *priority);
    Ok(listed.into_iter().map(|(_, model)| model).collect())
}
