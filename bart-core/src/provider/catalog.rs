use std::{
    collections::VecDeque,
    sync::{Arc, Mutex},
    time::Duration,
};

use reqwest::Client;
use serde_json::Value;
use sha2::{Digest as _, Sha256};
use tokio::time;

use super::{
    ERROR_BODY_TIMEOUT, Error, Protocol, Provider, Resolved, authorize, chatgpt, credential,
    gemini, http_error, messages, refresh_credential,
};
use crate::runtime::Services;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Visibility {
    Listed,
    Unlisted,
}

impl Visibility {
    pub(super) fn parse(value: &Value) -> Self {
        if value.is_null() || value == "list" {
            Self::Listed
        } else {
            Self::Unlisted
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ServiceTier {
    pub id: String,
    pub description: Option<String>,
}

pub const DEFAULT_EFFORTS: [&str; 7] = ["none", "minimal", "low", "medium", "high", "xhigh", "max"];

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, PartialOrd, Ord)]
pub enum ImageDetail {
    Omit,
    #[default]
    High,
    Original,
}

impl ImageDetail {
    pub(crate) const fn wire(self) -> Option<&'static str> {
        match self {
            Self::Omit => None,
            Self::High => Some("high"),
            Self::Original => Some("original"),
        }
    }

    pub(super) const fn downgrade(self) -> Option<Self> {
        match self {
            Self::Original => Some(Self::High),
            Self::High => Some(Self::Omit),
            Self::Omit => None,
        }
    }
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub enum Verbosity {
    #[default]
    Unknown,
    Unsupported,
    Default(String),
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Model {
    pub id: String,
    pub visibility: Visibility,
    pub name: Option<String>,
    pub efforts: Option<Vec<String>>,
    pub default_effort: Option<String>,
    pub summaries: Option<bool>,
    pub verbosity: Verbosity,
    pub image_detail: Option<ImageDetail>,
    pub media: super::Modalities,
    pub voices: Vec<String>,
    pub context_window: Option<u64>,
    pub service_tiers: Vec<ServiceTier>,
    pub max_context_window: Option<u64>,
    pub max_output_tokens: Option<u64>,
}

impl Model {
    pub(super) fn from_catalog(id: &str, row: &Value) -> Self {
        Self {
            id: id.to_owned(),
            visibility: Visibility::parse(&row["visibility"]),
            name: row["display_name"].as_str().map(str::to_owned),
            efforts: None,
            default_effort: None,
            summaries: None,
            verbosity: Verbosity::Unknown,
            image_detail: None,
            media: super::Modalities::from_catalog(row),
            voices: row["supported_voices"]
                .as_array()
                .into_iter()
                .flatten()
                .filter_map(|value| value.as_str().or_else(|| value["id"].as_str()))
                .filter(|id| !id.trim().is_empty())
                .map(str::to_owned)
                .collect(),
            context_window: row["context_window"].as_u64(),
            service_tiers: service_tiers(&row["service_tiers"]),
            max_context_window: row["max_context_window"].as_u64(),
            max_output_tokens: None,
        }
    }
    #[must_use]
    pub fn unknown(id: impl Into<String>) -> Self {
        Self {
            id: id.into(),
            visibility: Visibility::Listed,
            name: None,
            efforts: None,
            default_effort: None,
            summaries: None,
            verbosity: Verbosity::Unknown,
            image_detail: None,
            media: super::Modalities::default(),
            voices: Vec::new(),
            context_window: None,
            service_tiers: Vec::new(),
            max_context_window: None,
            max_output_tokens: None,
        }
    }

    #[must_use]
    pub fn efforts(&self) -> &[String] {
        self.efforts.as_deref().unwrap_or_default()
    }

    #[must_use]
    pub fn effort_choices(&self) -> Vec<&str> {
        match &self.efforts {
            Some(levels) => levels.iter().map(String::as_str).collect(),
            None => DEFAULT_EFFORTS.to_vec(),
        }
    }

    #[must_use]
    pub fn supports_effort(&self, effort: &str) -> Option<bool> {
        self.efforts
            .as_ref()
            .map(|levels| levels.iter().any(|level| level == effort))
    }
}

const MAX_MODELS_BYTES: usize = 8 * 1024 * 1024;
const MAX_MODEL_PAGES: usize = 16;

const CATALOG_TTL: Duration = Duration::from_secs(300);
const MAX_CATALOGS: usize = 16;

#[derive(Default)]
pub(super) struct Catalogs(Mutex<VecDeque<Arc<Entry>>>);

struct Entry {
    provider: Provider,
    owner: Owner,
    created: time::Instant,
    models: tokio::sync::Mutex<Option<Vec<Model>>>,
}

#[derive(PartialEq, Eq)]
enum Owner {
    None,
    Account(String),
    Key([u8; 32]),
}

impl Owner {
    fn of(credential: Option<&Resolved>) -> Self {
        match credential {
            None => Self::None,
            Some(Resolved::Chatgpt(tokens)) => Self::Account(tokens.account_id.clone()),
            Some(resolved) => match resolved.material() {
                super::MaterialRef::Key(key) => Self::Key(Sha256::digest(key.expose()).into()),
                super::MaterialRef::Headers(headers) => {
                    let mut hash = Sha256::new();
                    for (name, value) in headers {
                        hash.update(name);
                        hash.update([0]);
                        hash.update(value.expose());
                        hash.update([0]);
                    }
                    Self::Key(hash.finalize().into())
                }
            },
        }
    }
}

impl Catalogs {
    fn entry(&self, provider: &Provider, credential: Option<&Resolved>) -> Arc<Entry> {
        let owner = Owner::of(credential);
        let mut catalogs = self
            .0
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if let Some(index) = catalogs
            .iter()
            .position(|entry| entry.provider.name() == provider.name())
            && let Some(entry) = catalogs.remove(index)
            && entry.provider == *provider
            && entry.owner == owner
            && entry.created.elapsed() < CATALOG_TTL
        {
            catalogs.push_back(entry.clone());
            return entry;
        }
        if catalogs.len() >= MAX_CATALOGS {
            catalogs.pop_front();
        }
        let entry = Arc::new(Entry {
            created: time::Instant::now(),
            provider: provider.clone(),
            owner,
            models: tokio::sync::Mutex::default(),
        });
        catalogs.push_back(entry.clone());
        entry
    }
}

/// # Errors
/// Returns an error if credentials or the provider catalog cannot be loaded.
pub async fn models(
    client: &Client,
    services: &Services,
    provider: &Provider,
) -> Result<Vec<Model>, Error> {
    lookup(client, services, provider, None, async |models| {
        Ok(models.to_vec())
    })
    .await
}

/// # Errors
/// Returns an error if credentials or the catalog cannot be loaded, or if Claude
/// Code cannot report the selected model’s context window.
pub async fn model(
    client: &Client,
    services: &Services,
    provider: &Provider,
    id: &str,
) -> Result<Option<Model>, Error> {
    lookup(client, services, provider, Some(id), async |models| {
        let Some(model) = models.iter_mut().find(|model| model.id == id) else {
            return Ok(None);
        };
        if provider.protocol() == Protocol::Claude && model.context_window.is_none() {
            let window = super::claude_code::context_window(services, id).await?;
            model.context_window = Some(window);
            model.max_context_window = Some(window);
        }
        Ok(Some(model.clone()))
    })
    .await
}

pub(super) async fn hosted_controller(
    client: &Client,
    services: &Services,
    provider: &Provider,
    kind: super::Generation,
) -> Result<String, Error> {
    lookup(client, services, provider, None, async |models| {
        models
            .iter()
            .find(|model| {
                model.visibility == Visibility::Listed
                    && !model.id.trim().is_empty()
                    && provider
                        .generation_options(model, kind)
                        .any(|method| method == super::GenerationMethod::Hosted)
            })
            .map(|model| model.id.clone())
            .ok_or_else(|| {
                Error::Invalid(format!(
                    "no listed model can host {} generation",
                    kind.name()
                ))
            })
    })
    .await
}

async fn lookup<T>(
    client: &Client,
    services: &Services,
    provider: &Provider,
    selected: Option<&str>,
    project: impl AsyncFnOnce(&mut [Model]) -> Result<T, Error>,
) -> Result<T, Error> {
    let mut resolved = credential(client, services, provider).await?;
    let mut replay = true;
    loop {
        let credential = resolved.as_ref();
        let entry = services.providers.catalogs.entry(provider, credential);
        let mut models = entry.models.lock().await;
        if let Some(listed) = models.as_mut() {
            return project(listed).await;
        }
        let result = match provider.http() {
            None => super::claude_code::models(services, selected).await,
            Some(endpoint) if endpoint.codex() => {
                chatgpt::catalog::list(
                    client,
                    endpoint,
                    credential,
                    &services.providers.cookies,
                    services.providers.version.get(),
                )
                .await
            }
            Some(endpoint) => {
                catalog(client, endpoint, credential, &services.providers.cookies).await
            }
        };
        match result {
            Ok(mut listed) => {
                for model in &mut listed {
                    if let Some(efforts) = &mut model.efforts {
                        if !provider.capabilities().persistent_reasoning {
                            efforts.retain(|effort| effort != super::PERSISTENT);
                        }
                        sort_efforts(efforts);
                        efforts.dedup();
                    }
                    if model.default_effort.as_deref() == Some(super::PERSISTENT) {
                        model.default_effort = None;
                    }
                }
                return project(models.insert(listed)).await;
            }
            Err(error) => {
                if let Some(issued) = error.reject_credential(credential)
                    && std::mem::take(&mut replay)
                {
                    drop(models);
                    if let Some(fresh) = refresh_credential(services, provider, issued).await? {
                        resolved = Some(fresh);
                        continue;
                    }
                }
                return Err(error.sanitized(credential));
            }
        }
    }
}

fn sort_efforts(efforts: &mut [String]) {
    efforts.sort_by_key(|effort| {
        let lower = effort.to_ascii_lowercase();
        if lower == super::PERSISTENT {
            DEFAULT_EFFORTS.len() + 1
        } else {
            DEFAULT_EFFORTS
                .iter()
                .position(|known| *known == lower)
                .unwrap_or(DEFAULT_EFFORTS.len())
        }
    });
}

fn service_tiers(values: &Value) -> Vec<ServiceTier> {
    let mut tiers: Vec<ServiceTier> = Vec::new();
    for value in values.as_array().into_iter().flatten() {
        let Some(id) = value.get("id").unwrap_or(value).as_str() else {
            continue;
        };
        let id = id.trim();
        if id.is_empty() || tiers.iter().any(|seen| seen.id == id) {
            continue;
        }
        let description = value
            .get("description")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|text| !text.is_empty())
            .map(str::to_owned);
        tiers.push(ServiceTier {
            id: id.to_owned(),
            description,
        });
    }
    tiers
}

async fn catalog(
    client: &Client,
    endpoint: super::HttpEndpoint<'_>,
    credential: Option<&Resolved>,
    cookies: &crate::http_client::Cookies,
) -> Result<Vec<Model>, Error> {
    let mut url = endpoint.url("/models");
    let paging = match endpoint.protocol() {
        super::HttpProtocol::Messages => messages::PAGING,
        super::HttpProtocol::Gemini => gemini::PAGING,
        super::HttpProtocol::Responses | super::HttpProtocol::Chat => {
            let fetch = |url: reqwest::Url| async move {
                let request =
                    authorize(client.get(url.clone()), &url, endpoint, credential, cookies)?;
                model_page(request, credential, cookies).await
            };
            let mut expanded = url.clone();
            expanded
                .query_pairs_mut()
                .append_pair("output_modalities", "text,image,audio,video,speech");
            let list = match fetch(expanded).await {
                Err(Error::Http {
                    status:
                        reqwest::StatusCode::BAD_REQUEST
                        | reqwest::StatusCode::NOT_FOUND
                        | reqwest::StatusCode::UNPROCESSABLE_ENTITY,
                    ..
                }) => fetch(url).await?,
                result => result?,
            };
            return Ok(data_models(&list)?.map(|(_, model)| model).collect());
        }
    };
    url.query_pairs_mut().append_pair(paging.size, "1000");
    let mut models = Vec::new();
    let mut cursor: Option<String> = None;
    for _ in 0..MAX_MODEL_PAGES {
        let mut page = url.clone();
        if let Some(cursor) = &cursor {
            page.query_pairs_mut().append_pair(paging.cursor, cursor);
        }
        let list = model_page(
            authorize(
                client.get(page.clone()),
                &page,
                endpoint,
                credential,
                cookies,
            )?,
            credential,
            cookies,
        )
        .await?;
        let Page {
            models: listed,
            next,
        } = (paging.parse)(&list)?;
        models.extend(listed);
        match next.filter(|next| !next.is_empty()) {
            Some(next) if cursor.as_deref() == Some(&next) => {
                return Err(Error::Invalid("the model list repeated its page".into()));
            }
            Some(next) => cursor = Some(next),
            None => return Ok(models),
        }
    }
    Err(Error::Limit(format!(
        "the model list has more than {MAX_MODEL_PAGES} pages"
    )))
}

#[derive(Clone, Copy)]
pub(super) struct Paging {
    pub(super) size: &'static str,
    pub(super) cursor: &'static str,
    pub(super) parse: fn(&Value) -> Result<Page, Error>,
}

pub(super) struct Page {
    pub(super) models: Vec<Model>,
    pub(super) next: Option<String>,
}

pub(super) fn data_models(list: &Value) -> Result<impl Iterator<Item = (&Value, Model)>, Error> {
    let rows = list["data"]
        .as_array()
        .ok_or_else(|| Error::Invalid("invalid model list: expected a data array".into()))?;
    Ok(rows.iter().filter_map(|row| {
        let reasoning = &row["reasoning"];
        let mut model = Model::from_catalog(row["id"].as_str()?, row);
        if let Some(name) = row["name"].as_str() {
            model.name = Some(name.to_owned());
        }
        model.efforts = reasoning["supported_efforts"]
            .as_array()
            .and_then(|levels| {
                levels
                    .iter()
                    .map(|level| level.as_str().map(str::to_owned))
                    .collect()
            });
        model.default_effort = reasoning["default_effort"].as_str().map(str::to_owned);
        if let Some(params) = row["supported_parameters"].as_array()
            && params.iter().all(Value::is_string)
        {
            model.verbosity = if params.iter().any(|param| param == "verbosity") {
                Verbosity::Default("low".into())
            } else {
                Verbosity::Unsupported
            };
        }
        model.context_window = row["context_length"]
            .as_u64()
            .or(model.context_window)
            .or_else(|| row["max_input_tokens"].as_u64())
            .or_else(|| row["max_model_len"].as_u64())
            .or_else(|| row["meta"]["n_ctx"].as_u64());
        Some((row, model))
    }))
}

pub(super) async fn model_page(
    builder: reqwest::RequestBuilder,
    credential: Option<&Resolved>,
    cookies: &crate::http_client::Cookies,
) -> Result<Value, Error> {
    let deadline = time::Instant::now() + ERROR_BODY_TIMEOUT;
    let response = time::timeout_at(deadline, builder.send())
        .await
        .map_err(|_| Error::Interrupted("no response for the model list".into()))?
        .map_err(Error::Transport)?;
    super::http::store_cookies(response.url(), credential, response.headers(), cookies);
    if !response.status().is_success() {
        return Err(http_error(response).await);
    }
    let body = crate::http_body::read(response, MAX_MODELS_BYTES, deadline)
        .await
        .map_err(|error| match error {
            crate::http_body::Error::Transport(error) => Error::Transport(error),
            crate::http_body::Error::Overflow => Error::Limit("the model list is too large".into()),
            crate::http_body::Error::Deadline => {
                Error::Interrupted("the model list stalled".into())
            }
        })?;
    serde_json::from_slice(&body)
        .map_err(|error| Error::Invalid(format!("invalid model list: {error}")))
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::{AtomicUsize, Ordering};

    use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};

    use super::*;
    use crate::auth::Credential;
    use crate::provider::{Custom, HttpProtocol};

    #[tokio::test]
    async fn catalogs_load_once_per_owner_and_survive_cancelled_loads() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}/v1", listener.local_addr().unwrap());
        let gets = Arc::new(AtomicUsize::new(0));
        let counted = Arc::clone(&gets);
        tokio::spawn(async move {
            loop {
                let (mut socket, _) = listener.accept().await.unwrap();
                let counted = Arc::clone(&counted);
                tokio::spawn(async move {
                    let mut head = Vec::new();
                    while !head.windows(4).any(|window| window == b"\r\n\r\n") {
                        let mut bytes = [0; 4096];
                        let read = socket.read(&mut bytes).await.unwrap();
                        head.extend_from_slice(&bytes[..read]);
                    }
                    counted.fetch_add(1, Ordering::SeqCst);
                    tokio::time::sleep(std::time::Duration::from_millis(100)).await;
                    let head = String::from_utf8_lossy(&head).to_lowercase();
                    let model = if head.contains("bearer key-a") {
                        "a"
                    } else {
                        "b"
                    };
                    let body = format!(r#"{{"data":[{{"id":"{model}"}}]}}"#);
                    let response = format!(
                        "HTTP/1.1 200 OK\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}",
                        body.len()
                    );
                    let _ = socket.write_all(response.as_bytes()).await;
                });
            }
        });
        let custom = Custom {
            protocol: HttpProtocol::Chat,
            url,
            key: true,
        };
        let provider = Provider::custom("catalog-owner", &custom).unwrap();
        let client = crate::http_client::new().unwrap();
        let key = |key: &str| Credential::ApiKey {
            key: crate::auth::api_key(key).unwrap(),
        };
        let dir = tempfile::tempdir().unwrap();
        let services = Services::new(dir.path().join("auth.json"));
        let save = async |value| {
            services
                .store()
                .update(async |credentials| {
                    credentials
                        .providers
                        .insert(provider.name().to_owned(), key(value));
                    Ok(())
                })
                .await
                .unwrap();
        };
        save("key-a").await;
        let ids = |models: Result<Vec<Model>, Error>| {
            models
                .unwrap()
                .into_iter()
                .map(|model| model.id)
                .collect::<Vec<_>>()
        };

        let cancelled = time::timeout(
            std::time::Duration::from_millis(20),
            models(&client, &services, &provider),
        )
        .await;
        assert!(cancelled.is_err());
        let loads = (0..8).map(|_| models(&client, &services, &provider));
        for listed in futures_util::future::join_all(loads).await {
            assert_eq!(ids(listed), ["a"]);
        }
        assert_eq!(gets.load(Ordering::SeqCst), 2);
        save("key-b").await;
        assert_eq!(ids(models(&client, &services, &provider).await), ["b"]);
        assert_eq!(gets.load(Ordering::SeqCst), 3);
        let alternate = Provider::custom(
            "catalog-owner",
            &Custom {
                url: format!("{}/alternate", custom.url),
                ..custom
            },
        )
        .unwrap();
        assert_eq!(ids(models(&client, &services, &alternate).await), ["b"]);
        assert_eq!(gets.load(Ordering::SeqCst), 4);
        assert_eq!(ids(models(&client, &services, &provider).await), ["b"]);
        assert_eq!(gets.load(Ordering::SeqCst), 5);
        let other = Services::new(dir.path().join("auth.json"));
        assert_eq!(ids(models(&client, &other, &provider).await), ["b"]);
        assert_eq!(
            ids(models(&client, &services.clone(), &provider).await),
            ["b"]
        );
        assert_eq!(gets.load(Ordering::SeqCst), 6);
        tokio::time::pause();
        tokio::time::advance(Duration::from_secs(600)).await;
        tokio::time::resume();
        assert_eq!(ids(models(&client, &services, &provider).await), ["b"]);
        assert_eq!(gets.load(Ordering::SeqCst), 7);
    }

    #[tokio::test]
    async fn a_401_on_a_later_page_restarts_the_catalog_under_the_new_key() {
        use serde_json::json;

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}/v1", listener.local_addr().unwrap());
        let server = tokio::spawn(async move {
            for (key, cursor, status, body) in [
                (
                    "key-1",
                    None,
                    200,
                    json!({"data":[{"id":"old"}], "has_more":true, "last_id":"old"}),
                ),
                (
                    "key-1",
                    Some("old"),
                    401,
                    json!({"error":{"message":"expired"}}),
                ),
                (
                    "key-2",
                    None,
                    200,
                    json!({"data":[{"id":"fresh"}], "has_more":true, "last_id":"fresh"}),
                ),
                (
                    "key-2",
                    Some("fresh"),
                    200,
                    json!({"data":[{"id":"selected"}], "has_more":false}),
                ),
            ] {
                let (mut socket, _) = listener.accept().await.unwrap();
                let mut head = Vec::new();
                while !head.windows(4).any(|window| window == b"\r\n\r\n") {
                    let mut bytes = [0; 1024];
                    let read = socket.read(&mut bytes).await.unwrap();
                    assert_ne!(read, 0);
                    head.extend_from_slice(&bytes[..read]);
                }
                let head = String::from_utf8(head).unwrap();
                assert!(
                    head.lines()
                        .filter_map(|line| line.split_once(':'))
                        .any(|(name, value)| {
                            name.eq_ignore_ascii_case("x-api-key") && value.trim_ascii() == key
                        }),
                    "{head}"
                );
                let path = head
                    .lines()
                    .next()
                    .unwrap()
                    .split_ascii_whitespace()
                    .nth(1)
                    .unwrap();
                assert_eq!(
                    reqwest::Url::parse(&format!("http://localhost{path}"))
                        .unwrap()
                        .query_pairs()
                        .find_map(|(name, value)| (name == "after_id").then_some(value))
                        .as_deref(),
                    cursor
                );
                let body = body.to_string();
                let response = format!(
                    "HTTP/1.1 {status} Reply\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}",
                    body.len()
                );
                socket.write_all(response.as_bytes()).await.unwrap();
            }
        });
        let dir = tempfile::tempdir().unwrap();
        let services = Services::new(dir.path().join("auth.json"));
        let name = "catalog-rotation";
        super::super::CustomUpdate::prepare(
            dir.path(),
            name,
            Some(Custom {
                protocol: HttpProtocol::Messages,
                url,
                key: true,
            }),
        )
        .await
        .unwrap()
        .save()
        .unwrap();
        let provider = Provider::named(name, dir.path()).unwrap();
        let argv = [
            "sh",
            "-c",
            r#"if [ -e "$1/first" ]; then echo key-2; else touch "$1/first"; echo key-1; fi"#,
            "sh",
            dir.path().to_str().unwrap(),
        ]
        .map(str::to_owned)
        .to_vec();
        services
            .store()
            .update(async |credentials| {
                credentials.providers.insert(
                    provider.name().into(),
                    Credential::Bound(crate::auth::Binding {
                        endpoint: provider.endpoint().unwrap().to_string(),
                        source: crate::auth::CredentialSource::Command {
                            argv: argv.try_into().unwrap(),
                        },
                    }),
                );
                Ok(())
            })
            .await
            .unwrap();

        let client = crate::http_client::new().unwrap();
        let selected = model(&client, &services, &provider, "selected")
            .await
            .unwrap()
            .unwrap();
        assert_eq!(selected.id, "selected");
        server.await.unwrap();
        let listed = models(&client, &services, &provider).await.unwrap();
        assert_eq!(
            listed.into_iter().map(|model| model.id).collect::<Vec<_>>(),
            ["fresh", "selected"]
        );
    }

    #[test]
    fn catalogs_preserve_advertised_inputs_outputs_and_unknown_modes() {
        use super::super::Capability::*;
        let data = serde_json::json!({
            "data": [
                { "id": "plain" },
                { "id": "or-text", "architecture": { "input_modalities": ["text"] } },
                { "id": "or-vision", "architecture": { "input_modalities": ["text", "image"] } },
                { "id": "gw-text", "input_modalities": ["text"] },
                { "id": "str-arch", "architecture": "transformer", "context_length": 16_000 }
            ]
        });
        let parsed: Vec<_> = data_models(&data)
            .unwrap()
            .map(|(_, model)| model)
            .collect();
        let images = |models: &[Model], id: &str| {
            models
                .iter()
                .find(|m| m.id == id)
                .unwrap()
                .media
                .get(super::super::Capability::Image)
        };
        assert_eq!(images(&parsed, "plain"), None);
        assert_eq!(images(&parsed, "or-text"), Some(false));
        assert_eq!(images(&parsed, "or-vision"), Some(true));
        assert_eq!(images(&parsed, "gw-text"), Some(false));
        assert_eq!(images(&parsed, "str-arch"), None);

        let blocks = messages::models(&serde_json::json!({
            "has_more": false,
            "data": [
                { "id": "a-vision", "capabilities": { "image_input": { "supported": true } } },
                { "id": "a-text", "capabilities": { "image_input": { "supported": false } } },
                { "id": "a-unknown", "capabilities": {} }
            ]
        }))
        .unwrap()
        .models;
        assert_eq!(images(&blocks, "a-vision"), Some(true));
        assert_eq!(images(&blocks, "a-text"), Some(false));
        assert_eq!(images(&blocks, "a-unknown"), None);

        let codex = chatgpt::catalog::models(&serde_json::json!({
            "models": [
                { "slug": "c-text", "input_modalities": ["text"], "supports_image_detail_original": false },
                { "slug": "c-vision", "input_modalities": ["text", "image", "audio"], "supports_image_detail_original": true },
                { "slug": "c-lite", "input_modalities": ["text", "image"], "supports_image_detail_original": true, "use_responses_lite": true },
                { "slug": "c-mixed", "input_modalities": ["text", "video", {"type":"audio"}],
                  "output_modalities": ["image", "video"], "priority": "absent" },
                { "slug": "c-unknown" }
            ]
        }))
        .unwrap();
        let detail = |slug: &str| codex.iter().find(|m| m.id == slug).unwrap().image_detail;
        assert_eq!(detail("c-unknown"), None);
        assert_eq!(detail("c-text"), Some(ImageDetail::High));
        assert_eq!(detail("c-vision"), Some(ImageDetail::Original));
        assert_eq!(detail("c-lite"), Some(ImageDetail::Omit));

        let openai = Provider::custom(
            "openai",
            &Custom {
                protocol: HttpProtocol::Responses,
                url: "https://api.openai.com/v1".into(),
                key: true,
            },
        )
        .unwrap();
        let openrouter = data_models(&serde_json::json!({
            "data": [
                { "id": "verb", "supported_parameters": ["reasoning", "verbosity"] },
                { "id": "plain", "supported_parameters": ["reasoning"] },
                { "id": "empty", "supported_parameters": [] },
                { "id": "unlisted" }
            ]
        }))
        .unwrap()
        .map(|(_, model)| model)
        .collect::<Vec<_>>();
        assert_eq!(openrouter[0].verbosity, Verbosity::Default("low".into()));
        assert_eq!(openrouter[1].verbosity, Verbosity::Unsupported);
        assert_eq!(openrouter[2].verbosity, Verbosity::Unsupported);
        assert_eq!(openrouter[3].verbosity, Verbosity::Unknown);
        assert_eq!(openai.default_verbosity(Some(&openrouter[0])), Some("low"));
        assert_eq!(openai.default_verbosity(Some(&openrouter[1])), None);
        assert_eq!(openai.default_verbosity(Some(&openrouter[2])), None);
        assert_eq!(openai.default_verbosity(Some(&openrouter[3])), Some("low"));
        assert_eq!(openai.default_verbosity(None), Some("low"));
        assert_eq!(openai.default_image_detail(None), ImageDetail::Original);
        assert_eq!(
            openai.default_image_detail(codex.iter().find(|m| m.id == "c-lite")),
            ImageDetail::Omit
        );
        assert_eq!(images(&codex, "c-text"), Some(false));
        assert_eq!(images(&codex, "c-vision"), Some(true));
        assert_eq!(images(&codex, "c-unknown"), None);

        let provider = Provider::builtin().unwrap();
        let capabilities = |slug: &str| {
            let model = codex.iter().find(|row| row.id == slug).unwrap();
            crate::preferences::Preferences::default()
                .capabilities(&provider, slug, Some(model))
                .modalities(crate::confinement::Network::On)
        };
        assert_eq!(capabilities("c-unknown").get(Image), Some(true));
        assert_eq!(capabilities("c-text").get(Image), Some(false));
        let voice = capabilities("c-vision");
        assert_eq!(voice.get(Audio), Some(true));
        assert_eq!(voice.get(Video), Some(false));
        assert_eq!(voice.get(AudioOutput), None);
        let mixed = capabilities("c-mixed");
        assert_eq!(mixed.get(Video), Some(true));
        assert_eq!(mixed.get(Audio), Some(true));
        assert_eq!(mixed.get(ImageOutput), Some(true));
        assert_eq!(mixed.get(VideoOutput), Some(true));
        assert_eq!(mixed.get(AudioOutput), Some(false));
    }
}
