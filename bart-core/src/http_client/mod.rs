use std::{error::Error, sync::LazyLock, time::Duration};

use hyper_util::client::proxy::matcher::Matcher;
use reqwest::{Client, ClientBuilder, Url, redirect::Policy};

mod chatgpt_cookies;
pub(crate) use chatgpt_cookies::{
    header as chatgpt_cookie_header, remove as remove_chatgpt_cookies,
    store as store_chatgpt_cookies,
};

pub const TOKEN_REQUEST_TIMEOUT: Duration = Duration::from_secs(60);

pub fn new() -> Result<Client, String> {
    build(Client::builder)
}

pub(crate) fn oauth() -> Result<Client, String> {
    build(|| Client::builder().timeout(TOKEN_REQUEST_TIMEOUT))
}

// Read once, like reqwest, so both see the same proxy settings.
static PROXY: LazyLock<Matcher> = LazyLock::new(Matcher::from_system);

pub fn proxied(url: &Url) -> bool {
    url.as_str()
        .parse::<http::Uri>()
        .is_ok_and(|uri| PROXY.intercept(&uri).is_some())
}

fn build(builder: impl Fn() -> ClientBuilder) -> Result<Client, String> {
    LazyLock::force(&PROXY);
    let client = || builder().redirect(redirects());
    client()
        .build()
        .or_else(|error| {
            if error.source().is_some_and(<dyn Error>::is::<rustls::Error>) {
                client().tls_certs_only([]).build()
            } else {
                Err(error)
            }
        })
        .map_err(|error| match error.source() {
            Some(cause) => format!("cannot create HTTP client: {error}: {cause}"),
            None => format!("cannot create HTTP client: {error}"),
        })
}

fn redirects() -> Policy {
    Policy::custom(|attempt| {
        let target = attempt.url();
        let same_origin = attempt.previous().first().is_some_and(|origin| {
            target.scheme() == origin.scheme()
                && target.host_str() == origin.host_str()
                && target.port_or_known_default() == origin.port_or_known_default()
        });
        if !same_origin {
            attempt.error("cross-origin redirect refused")
        } else if attempt.previous().len() >= 10 {
            attempt.error("redirect limit exceeded")
        } else {
            attempt.follow()
        }
    })
}

#[cfg(test)]
mod tests;
