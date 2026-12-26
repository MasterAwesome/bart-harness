use super::*;
use crate::tool::test_support::TempDir;

#[test]
fn invalid_settings_are_reported_not_silently_replaced() {
    let dir = TempDir::new("preferences-input");
    for bytes in [
        b"{broken".as_slice(),
        b"{\"wait_for_reset\":\"no\"}",
        b"{\"diffs\":\"off\"}",
        b"{\"compaction_threshold\":39}",
        b"{\"compaction_threshold\":86}",
        b"{\"models\":{\"p\":{\"m\":{\"context_window\":9999}}}}",
        br#"{"permissions":{"approval":{"mode":"auto"}}}"#,
        br#"{"permissions":{"sandbox":{"enabld":true}}}"#,
        &vec![b' '; 4097],
    ] {
        std::fs::write(dir.path().join("settings.json"), bytes).unwrap();
        assert!(Preferences::load(dir.path()).is_err());
    }
}

#[test]
fn settings_ignore_unknown_top_level_keys_and_save_as_readable_json() {
    let dir = TempDir::new("preferences-format");
    let path = dir.path().join("settings.json");
    std::fs::write(&path, br#"{"future_setting":true,"diffs":false}"#).unwrap();

    let settings = Preferences::load(dir.path()).unwrap();
    assert!(!settings.diffs);
    settings.save(dir.path()).unwrap();

    let saved = std::fs::read_to_string(path).unwrap();
    assert!(saved.contains("\n  \"diffs\": false"));
    assert!(saved.ends_with("\n}\n"));
    assert_eq!(Preferences::load(dir.path()).unwrap(), settings);
}

#[test]
fn service_tier_is_ephemeral_and_not_saved() {
    let dir = TempDir::new("tier-settings");
    std::fs::write(
        dir.path().join("settings.json"),
        br#"{"service_tier":"flex"}"#,
    )
    .unwrap();
    let mut current = Current::load(dir.path()).unwrap();
    assert_eq!(current.effective.service_tier, None);
    current
        .apply(&Change::ServiceTier(Some("flex".into())))
        .unwrap();
    assert_eq!(current.effective.service_tier.as_deref(), Some("flex"));
    assert_eq!(current.saved.service_tier, None);
    current.saved.save(dir.path()).unwrap();
    let saved = std::fs::read_to_string(dir.path().join("settings.json")).unwrap();
    assert!(!saved.contains("service_tier"));
    assert_eq!(
        Current::load(dir.path()).unwrap().effective.service_tier,
        None
    );
}

#[test]
fn media_settings_are_scoped_to_the_route_and_respect_adapter_limits() {
    use crate::provider::{Capability, Custom, HttpProtocol, Provider};
    let endpoint = |path: &str, protocol| {
        Provider::custom(
            "local",
            &Custom {
                url: format!("https://example.org/{path}"),
                key: false,
                protocol,
            },
        )
        .unwrap()
    };
    let chat = endpoint("one", HttpProtocol::Chat);
    let other = endpoint("two", HttpProtocol::Chat);
    let messages = endpoint("one", HttpProtocol::Messages);
    let mut prefs = Preferences::default();
    let set = |provider: &Provider, enabled: Option<bool>| {
        Preferences::default()
            .capabilities(provider, "m", None)
            .change(Capability::Audio, enabled)
    };
    let audio = |p: &Preferences, route: &Provider| {
        p.capabilities(route, "m", None)
            .get(Capability::Audio)
            .effective()
    };
    assert_eq!(audio(&prefs, &chat), None);
    set(&chat, Some(true)).apply(&mut prefs).unwrap();
    set(&messages, Some(true)).apply(&mut prefs).unwrap();
    let dir = TempDir::new("media-settings");
    prefs.save(dir.path()).unwrap();
    let mut loaded = Preferences::load(dir.path()).unwrap();
    assert_eq!(audio(&loaded, &chat), Some(true));
    assert_eq!(audio(&loaded, &messages), Some(false));
    let stale = loaded
        .capabilities(&messages, "m", None)
        .get(Capability::Audio);
    assert_eq!(stale.setting, Some(true));
    assert!(!stale.editable());
    set(&messages, None).apply(&mut loaded).unwrap();
    assert_eq!(audio(&loaded, &messages), Some(false));
    assert_eq!(audio(&loaded, &other), None);
    set(&chat, Some(false)).apply(&mut loaded).unwrap();
    assert_eq!(audio(&loaded, &chat), Some(false));
    set(&chat, None).apply(&mut loaded).unwrap();
    assert_eq!(audio(&loaded, &chat), None);
}
