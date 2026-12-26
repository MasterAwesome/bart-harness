use std::{
    collections::HashMap,
    sync::{Arc, RwLock},
};

use reqwest::{
    Url,
    cookie::{CookieStore as _, Jar},
    header::{HeaderMap, HeaderValue, SET_COOKIE},
};

#[derive(Default)]
pub(crate) struct Cookies(RwLock<HashMap<String, Arc<Jar>>>);

impl Cookies {
    pub(crate) fn header(&self, account_id: &str, url: &Url) -> Option<HeaderValue> {
        if !is_chatgpt_cookie_url(url) {
            return None;
        }
        let jar = self
            .0
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .get(account_id)
            .cloned()?;
        let mut cookies = jar.cookies(url)?;
        cookies.set_sensitive(true);
        Some(cookies)
    }

    pub(crate) fn store(&self, account_id: &str, url: &Url, headers: &HeaderMap) {
        if !is_chatgpt_cookie_url(url) {
            return;
        }
        let allowed: Vec<&HeaderValue> = headers
            .get_all(SET_COOKIE)
            .iter()
            .filter(|header| is_allowed_set_cookie(header))
            .collect();
        if allowed.is_empty() {
            return;
        }
        let jar = {
            let mut jars = self
                .0
                .write()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            Arc::clone(jars.entry(account_id.to_owned()).or_default())
        };
        jar.set_cookies(&mut allowed.into_iter(), url);
    }

    pub(crate) fn remove(&self, account_id: &str) {
        self.0
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .remove(account_id);
    }
}

fn is_chatgpt_cookie_url(url: &Url) -> bool {
    url.scheme() == "https" && url.host_str().is_some_and(is_allowed_chatgpt_host)
}

fn is_allowed_chatgpt_host(host: &str) -> bool {
    const EXACT: &[&str] = &["chatgpt.com", "chat.openai.com", "chatgpt-staging.com"];
    const SUFFIXES: &[&str] = &[".chatgpt.com", ".chatgpt-staging.com"];
    EXACT.contains(&host) || SUFFIXES.iter().any(|suffix| host.ends_with(suffix))
}

fn is_allowed_set_cookie(header: &HeaderValue) -> bool {
    header
        .to_str()
        .ok()
        .and_then(|value| value.split_once('='))
        .map(|(name, _)| name.trim())
        .is_some_and(is_allowed_cookie_name)
}

fn is_allowed_cookie_name(name: &str) -> bool {
    matches!(
        name,
        "__cf_bm"
            | "__cflb"
            | "__cfruid"
            | "__cfseq"
            | "__cfwaitingroom"
            | "__oailb"
            | "_cfuvid"
            | "cf_clearance"
            | "cf_ob_info"
            | "cf_use_ob"
    ) || name.starts_with("cf_chl_")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn allowlists_and_isolates_infrastructure_cookies_per_account() {
        let cookies = Cookies::default();
        let provider =
            crate::provider::Provider::named("chatgpt", std::path::Path::new("")).unwrap();
        let url = provider.endpoint().unwrap();
        let mut headers = HeaderMap::new();
        headers.append(
            SET_COOKIE,
            HeaderValue::from_static("__oailb=route1; Path=/backend-api; Max-Age=3600; Secure"),
        );
        headers.append(
            SET_COOKIE,
            HeaderValue::from_static("__cflb=edge1; Path=/; Secure"),
        );
        headers.append(
            SET_COOKIE,
            HeaderValue::from_static("__Secure-next-auth.session-token=secret; Path=/; Secure"),
        );
        cookies.store("acct-cookie-a", url, &headers);

        let value = cookies.header("acct-cookie-a", url).unwrap();
        assert!(value.is_sensitive());
        assert!(Cookies::default().header("acct-cookie-a", url).is_none());
        let mut pairs: Vec<_> = value.to_str().unwrap().split("; ").collect();
        pairs.sort_unstable();
        assert_eq!(pairs, ["__cflb=edge1", "__oailb=route1"]);

        assert_eq!(cookies.header("acct-cookie-b", url), None);

        let mut insecure = url.clone();
        insecure.set_scheme("http").unwrap();
        assert_eq!(cookies.header("acct-cookie-a", &insecure), None);
        let mut unrelated = url.clone();
        for host in [
            "fixture.invalid".into(),
            format!("unrelated{}", url.host_str().unwrap()),
        ] {
            unrelated.set_host(Some(&host)).unwrap();
            assert_eq!(cookies.header("acct-cookie-a", &unrelated), None);
        }

        let mut clear = HeaderMap::new();
        clear.append(
            SET_COOKIE,
            HeaderValue::from_static("__oailb=; Path=/backend-api; Max-Age=0; Secure"),
        );
        cookies.store("acct-cookie-a", url, &clear);
        assert_eq!(
            cookies.header("acct-cookie-a", url),
            Some(HeaderValue::from_static("__cflb=edge1"))
        );

        cookies.remove("acct-cookie-a");
        assert_eq!(cookies.header("acct-cookie-a", url), None);
    }
}
