use std::time::{Duration, SystemTime, UNIX_EPOCH};

use base64::{Engine, engine::general_purpose::URL_SAFE_NO_PAD};
use reqwest::{Client, Url};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use sha2::{Digest, Sha256};
use tokio::{net::TcpListener, time};

use super::{Error, Secret, callback};

const MAX_TOKEN_RESPONSE_BYTES: usize = 1024 * 1024;
const DEVICE_LOGIN_TIMEOUT: Duration = Duration::from_mins(15);
use crate::http_client::TOKEN_REQUEST_TIMEOUT;
const AUTH_CLAIMS: &str = "https://api.openai.com/auth";
const ISSUER: &str = "https://auth.openai.com";
const CLIENT_ID: &str = "app_EMoamEEZ73f0CkXaXp7hrann";
const CALLBACK_PORT: u16 = 1455;
const REDIRECT_URI: &str = "http://127.0.0.1:1455/auth/callback";
const SCOPES: &str =
    "openid profile email offline_access api.connectors.read api.connectors.invoke";
pub const ORIGINATOR: &str = "codex_cli_rs";
pub const USER_AGENT: &str = "bart";

const REFRESH_MARGIN_SECS: i64 = 300;

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Tokens {
    pub access: Secret,
    refresh: Secret,
    expires_at: i64,
    pub account_id: String,
    pub residency: Option<String>,
    pub installation_id: String,
}

impl Tokens {
    #[must_use]
    pub fn needs_refresh(&self) -> bool {
        self.expires_at.saturating_sub(now()) < REFRESH_MARGIN_SECS
    }
}

struct Pkce {
    verifier: String,
    challenge: String,
}

impl Pkce {
    fn new() -> Result<Self, Error> {
        let verifier = random_token::<64>()?;
        let challenge = challenge(&verifier);
        Ok(Self {
            verifier,
            challenge,
        })
    }
}

fn challenge(verifier: &str) -> String {
    URL_SAFE_NO_PAD.encode(Sha256::digest(verifier.as_bytes()))
}

fn random_token<const N: usize>() -> Result<String, Error> {
    Ok(URL_SAFE_NO_PAD.encode(crate::random::bytes::<N>()?))
}

fn authorize_url(pkce: &Pkce, state: &str) -> Url {
    Url::parse_with_params(
        &format!("{ISSUER}/oauth/authorize"),
        [
            ("response_type", "code"),
            ("client_id", CLIENT_ID),
            ("redirect_uri", REDIRECT_URI),
            ("code_challenge", &pkce.challenge),
            ("code_challenge_method", "S256"),
            ("state", state),
            ("scope", SCOPES),
            ("id_token_add_organizations", "true"),
            ("codex_cli_simplified_flow", "true"),
            ("originator", ORIGINATOR),
        ],
    )
    .expect("the issuer URL is valid")
}

pub async fn login(client: &Client, show_url: impl FnOnce(&str)) -> Result<Tokens, Error> {
    let login = BrowserLogin::start().await?;
    show_url(login.url.as_str());
    login.finish(client).await
}

pub struct BrowserLogin {
    listener: TcpListener,
    pkce: Pkce,
    state: String,
    url: Url,
}

impl BrowserLogin {
    pub async fn start() -> Result<Self, Error> {
        let listener = TcpListener::bind(("127.0.0.1", CALLBACK_PORT))
            .await
            .map_err(|error| {
                Error::Login(format!("cannot listen on port {CALLBACK_PORT}: {error}"))
            })?;
        let pkce = Pkce::new()?;
        let state = random_token::<32>()?;
        let url = authorize_url(&pkce, &state);
        Ok(Self {
            listener,
            pkce,
            state,
            url,
        })
    }

    #[must_use]
    pub fn url(&self) -> &Url {
        &self.url
    }

    pub async fn finish(self, client: &Client) -> Result<Tokens, Error> {
        let code = callback::receive(&self.listener, "/auth/callback", &self.state)
            .await?
            .code;
        exchange_code(client, &code, REDIRECT_URI, &self.pkce.verifier).await
    }
}

pub async fn login_device(client: &Client, show: impl FnOnce(&str, &str)) -> Result<Tokens, Error> {
    #[derive(Deserialize)]
    struct Issued {
        device_auth_id: String,
        #[serde(alias = "usercode")]
        user_code: String,
        #[serde(default)]
        interval: Value,
    }
    #[derive(Deserialize)]
    struct Approved {
        authorization_code: String,
        code_verifier: String,
    }
    let accounts = format!("{ISSUER}/api/accounts/deviceauth");
    let (status, body) = post_json(
        client,
        &format!("{accounts}/usercode"),
        &serde_json::json!({ "client_id": CLIENT_ID }),
    )
    .await?;
    if status == reqwest::StatusCode::NOT_FOUND {
        return Err(Error::Login(
            "this server offers no device-code login; use the browser login".into(),
        ));
    }
    if !status.is_success() {
        return Err(Error::Login(format!(
            "the device-code request failed ({status})"
        )));
    }
    let code: Issued = serde_json::from_slice(&body).map_err(|_| {
        Error::Login("the device-code response was not in the expected form".into())
    })?;
    let interval = code
        .interval
        .as_u64()
        .or_else(|| {
            code.interval
                .as_str()
                .and_then(|text| text.trim().parse().ok())
        })
        .unwrap_or(5)
        .clamp(1, 60);
    show(&format!("{ISSUER}/codex/device"), &code.user_code);
    let poll =
        serde_json::json!({ "device_auth_id": code.device_auth_id, "user_code": code.user_code });
    let started = std::time::Instant::now();
    let approved: Approved = loop {
        let (status, body) = post_json(client, &format!("{accounts}/token"), &poll).await?;
        if status.is_success() {
            break serde_json::from_slice(&body).map_err(|_| {
                Error::Login("the device-code approval was not in the expected form".into())
            })?;
        }
        if !matches!(
            status,
            reqwest::StatusCode::FORBIDDEN | reqwest::StatusCode::NOT_FOUND
        ) {
            return Err(Error::Login(format!(
                "the device-code login failed ({status})"
            )));
        }
        if started.elapsed() >= DEVICE_LOGIN_TIMEOUT {
            return Err(Error::Login(
                "the code was not entered within fifteen minutes".into(),
            ));
        }
        time::sleep(Duration::from_secs(interval)).await;
    };
    exchange_code(
        client,
        &approved.authorization_code,
        &format!("{ISSUER}/deviceauth/callback"),
        &approved.code_verifier,
    )
    .await
}

async fn post_json(
    client: &Client,
    url: &str,
    body: &Value,
) -> Result<(reqwest::StatusCode, Vec<u8>), Error> {
    let response = client
        .post(url)
        .header(reqwest::header::USER_AGENT, USER_AGENT)
        .header(reqwest::header::CONTENT_TYPE, "application/json")
        .body(body.to_string())
        .timeout(TOKEN_REQUEST_TIMEOUT)
        .send()
        .await
        .map_err(Error::Transport)?;
    let status = response.status();
    Ok((status, bounded_body(response).await?))
}

async fn bounded_body(response: reqwest::Response) -> Result<Vec<u8>, Error> {
    use crate::http_body;
    http_body::read(
        response,
        MAX_TOKEN_RESPONSE_BYTES,
        time::Instant::now() + TOKEN_REQUEST_TIMEOUT,
    )
    .await
    .map_err(|error| match error {
        http_body::Error::Transport(error) => Error::Transport(error),
        http_body::Error::Overflow => Error::Login("the response is too large".into()),
        http_body::Error::Deadline => Error::Login("the response body timed out".into()),
    })
}

pub(crate) async fn credential(
    services: &crate::runtime::Services,
    client: &Client,
    key: &str,
    missing: String,
) -> Result<Tokens, Error> {
    credential_at(
        services,
        client,
        key,
        missing,
        &format!("{ISSUER}/oauth/token"),
    )
    .await
}

async fn credential_at(
    services: &crate::runtime::Services,
    client: &Client,
    key: &str,
    missing: String,
    endpoint: &str,
) -> Result<Tokens, Error> {
    let locked = services.store().lock().await?;
    let client = client.clone();
    let key = key.to_owned();
    let endpoint = endpoint.to_owned();
    services
        .refresh(
            || Error::Login("credential refresh interrupted".into()),
            async move {
                locked
                    .update(async |credentials| {
                        let Some(super::Credential::Chatgpt(tokens)) =
                            credentials.providers.get_mut(&key)
                        else {
                            return Err(Error::Login(missing));
                        };
                        if tokens.needs_refresh() {
                            *tokens = refresh(&client, tokens, &endpoint).await?;
                        }
                        Ok(tokens.clone())
                    })
                    .await
            },
        )
        .await
}

async fn refresh(client: &Client, tokens: &Tokens, endpoint: &str) -> Result<Tokens, Error> {
    let request = client
        .post(endpoint)
        .header("originator", ORIGINATOR)
        .json(&serde_json::json!({
            "client_id": CLIENT_ID,
            "grant_type": "refresh_token",
            "refresh_reason": "proactive_expiry",
            "refresh_token": tokens.refresh.expose(),
        }));
    finish_exchange(request, &[tokens.refresh.expose()], Some(tokens)).await
}

#[derive(Deserialize)]
struct TokenResponse {
    access_token: String,
    refresh_token: Option<String>,
    id_token: Option<String>,
    expires_in: Option<i64>,
}

async fn exchange_code(
    client: &Client,
    code: &str,
    redirect_uri: &str,
    verifier: &str,
) -> Result<Tokens, Error> {
    let request = client.post(format!("{ISSUER}/oauth/token")).form(&[
        ("grant_type", "authorization_code"),
        ("client_id", CLIENT_ID),
        ("code", code),
        ("redirect_uri", redirect_uri),
        ("code_verifier", verifier),
    ]);
    finish_exchange(request, &[code, verifier], None).await
}

async fn finish_exchange(
    request: reqwest::RequestBuilder,
    secrets: &[&str],
    previous: Option<&Tokens>,
) -> Result<Tokens, Error> {
    let response = request
        .header(reqwest::header::USER_AGENT, USER_AGENT)
        .timeout(TOKEN_REQUEST_TIMEOUT)
        .send()
        .await
        .map_err(Error::Transport)?;
    let status = response.status();
    let body = bounded_body(response).await?;
    if !status.is_success() {
        let message = serde_json::from_slice::<Value>(&body)
            .ok()
            .and_then(|error| {
                error["error_description"]
                    .as_str()
                    .or_else(|| error["error"].as_str())
                    .map(str::to_owned)
            })
            .unwrap_or_else(|| "no details".into());
        // A server that echoes what it was sent would print a credential.
        let message = crate::terminal_text::printable(&message, secrets);
        return Err(Error::Http { status, message });
    }
    let tokens: TokenResponse = serde_json::from_slice(&body)
        .map_err(|_| Error::Login("the token response was not in the expected form".into()))?;
    tokens_from(tokens, previous, now())
}

fn tokens_from(
    tokens: TokenResponse,
    previous: Option<&Tokens>,
    now: i64,
) -> Result<Tokens, Error> {
    let access_claims = claims(&tokens.access_token);
    let id_claims = tokens.id_token.as_deref().and_then(claims);
    let account_id = id_claims
        .as_ref()
        .and_then(account_id)
        .or_else(|| access_claims.as_ref().and_then(account_id))
        .or_else(|| previous.map(|tokens| tokens.account_id.clone()))
        .ok_or_else(|| Error::Login("the tokens name no ChatGPT account".into()))?;
    let expires_at = access_claims
        .as_ref()
        .and_then(|claims| claims["exp"].as_i64())
        .or_else(|| tokens.expires_in.map(|seconds| now.saturating_add(seconds)))
        .ok_or_else(|| Error::Login("the access token has no expiry".into()))?;
    let refresh = match (tokens.refresh_token, previous) {
        (Some(refresh), _) => Secret(refresh),
        (None, Some(previous)) => previous.refresh.clone(),
        (None, None) => return Err(Error::Login("no refresh token was issued".into())),
    };
    let residency = match access_claims
        .as_ref()
        .map_or(Residency::Unstated, residency)
    {
        Residency::In(region) => Some(region),
        Residency::Unconstrained => None,
        Residency::Unstated => previous.and_then(|previous| previous.residency.clone()),
    };
    let installation_id = match previous {
        Some(previous) => previous.installation_id.clone(),
        None => crate::random::uuid_v4()?,
    };
    Ok(Tokens {
        installation_id,
        residency,
        access: Secret(tokens.access_token),
        refresh,
        expires_at,
        account_id,
    })
}

fn claims(jwt: &str) -> Option<Value> {
    let payload = jwt.split('.').nth(1)?;
    serde_json::from_slice(&URL_SAFE_NO_PAD.decode(payload.trim_end_matches('=')).ok()?).ok()
}

fn account_id(claims: &Value) -> Option<String> {
    claims["chatgpt_account_id"]
        .as_str()
        .or_else(|| claims[AUTH_CLAIMS]["chatgpt_account_id"].as_str())
        .or_else(|| claims["organizations"][0]["id"].as_str())
        .map(str::to_owned)
}

#[derive(Debug, PartialEq, Eq)]
enum Residency {
    Unstated,
    Unconstrained,
    In(String),
}

fn residency(claims: &Value) -> Residency {
    match claims[AUTH_CLAIMS]["chatgpt_compute_residency"]
        .as_str()
        .or_else(|| claims["chatgpt_compute_residency"].as_str())
    {
        None => Residency::Unstated,
        Some("no_constraint") => Residency::Unconstrained,
        Some(region) => Residency::In(region.to_owned()),
    }
}

fn now() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |elapsed| elapsed.as_secs().cast_signed())
}

#[cfg(test)]
mod tests;
