use super::*;

#[tokio::test]
async fn cancelling_a_switch_during_catalog_lookup_keeps_the_previous_model() {
    use crate::provider::mock;

    let dir = TempDir::new("cancel-switch");
    let mut session = session(dir.path());
    let previous = session.settings().clone();
    let budget = session.accounting().context_budget;
    let lookup = std::sync::Arc::new(tokio::sync::Notify::new());
    let started = lookup.clone();
    let (provider, _) =
        mock::serve_with(dir.path(), vec![mock::Reply::text("unused")], move |_| {
            started.notify_one();
            std::future::pending()
        })
        .await;
    let settings = Settings {
        provider,
        model: "fixture".into(),
        reasoning_effort: None,
    };
    tokio::select! {
        () = lookup.notified() => {}
        result = session.switch(settings, |_: Event<'_>| {}) => panic!("unexpected switch: {result:?}"),
    }
    assert_eq!(session.settings(), &previous);
    assert_eq!(session.accounting().context_budget, budget);
}

#[tokio::test]
async fn accounting_tracks_catalog_budgets_before_the_next_turn() {
    let dir = TempDir::new("accounting-context-budget");
    let (provider, requests, _, _) = crate::provider::mock::serve_catalog(
        dir.path(),
        vec![crate::provider::mock::Reply::text("unused")],
        json!({"data": [
            {"id": "small", "context_window": 64_000},
            {"id": "compact", "context_window": 32_000},
            {"id": "large", "context_window": 200_000}
        ]}),
    )
    .await;
    let settings = |model: &str| Settings {
        provider: provider.clone(),
        model: model.into(),
        reasoning_effort: None,
    };
    let mut session = Session::new_ephemeral(
        Client::new(),
        Services::new(dir.path().join("auth.json")),
        settings("small"),
        Current::default(),
        crate::tool::test_support::context(dir.path(), Confinement::Unrestricted, 400_000),
        "fixture".into(),
    );
    assert_eq!(session.accounting().context_budget, None);

    let mut snapshots = Vec::new();
    let mut report = |event: Event<'_>| {
        if let Event::Accounting(accounting) = event {
            snapshots.push(
                accounting
                    .context_budget
                    .map(|budget| (budget.window(), budget.compaction_threshold())),
            );
        }
    };
    session.prewarm(&mut report).await;
    session
        .switch(settings("compact"), &mut report)
        .await
        .unwrap();
    session
        .switch(settings("large"), &mut report)
        .await
        .unwrap();
    session
        .switch(settings("unlisted"), &mut report)
        .await
        .unwrap();

    assert_eq!(
        snapshots,
        [
            Some((64_000, 48_000)),
            Some((32_000, 24_000)),
            Some((200_000, 170_000)),
            None
        ]
    );
    assert!(requests.lock().unwrap().is_empty());
}

#[tokio::test]
async fn catalog_retry_reports_accounting_before_compaction_noop() {
    use crate::{
        auth::Credential,
        provider::{Custom, HttpProtocol, mock},
    };

    let dir = TempDir::new("catalog-retry-accounting");
    let (local, requests, _, headers) = mock::serve_catalog(
        dir.path(),
        vec![mock::Reply::text("unused")],
        json!({"data": [{"id": "m", "context_window": 200_000}]}),
    )
    .await;
    let provider = Provider::custom(
        "fixture",
        &Custom {
            protocol: HttpProtocol::Chat,
            url: local.endpoint().unwrap().to_string(),
            key: true,
        },
    )
    .unwrap();
    let services = Services::new(dir.path().join("auth.json"));
    let mut session = Session::new_ephemeral(
        Client::new(),
        services.clone(),
        Settings {
            provider,
            model: "m".into(),
            reasoning_effort: None,
        },
        Current::default(),
        crate::tool::test_support::context(dir.path(), Confinement::Unrestricted, 400_000),
        "fixture".into(),
    );
    let mut prewarm = None;
    session
        .prewarm(|event: Event<'_>| {
            if let Event::Accounting(accounting) = event {
                prewarm = Some(accounting);
            }
        })
        .await;
    assert!(prewarm.unwrap().context_budget.is_none());

    services
        .store()
        .update(async |credentials| {
            credentials.providers.insert(
                "fixture".into(),
                Credential::ApiKey {
                    key: crate::auth::api_key("fixture-key").unwrap(),
                },
            );
            Ok(())
        })
        .await
        .unwrap();
    tokio::time::pause();
    tokio::time::advance(Duration::from_secs(30)).await;
    tokio::time::resume();

    let mut observed = Vec::new();
    let mut report = |event: Event<'_>| match event {
        Event::Accounting(accounting) => observed.push(Some(accounting)),
        Event::CompactionNoop => observed.push(None),
        _ => {}
    };
    session.compact(&mut report).await.unwrap();
    session.compact(&mut report).await.unwrap();

    let accounting = session.accounting();
    assert_eq!(
        accounting.context_budget.map(ContextBudget::window),
        Some(200_000)
    );
    assert_eq!(observed, [Some(accounting), None, None]);
    assert_eq!(headers.lock().unwrap().len(), 1);
    assert!(requests.lock().unwrap().is_empty());
}

#[tokio::test]
async fn rejected_window_preference_reports_catalog_budget() {
    use crate::provider::mock::{Reply, serve_catalog};

    let dir = TempDir::new("rejected-window-accounting");
    let (provider, _, _, _) = serve_catalog(
        dir.path(),
        vec![Reply::text("unused")],
        json!({"data": [{"id": "m", "context_window": 64_000, "max_context_window": 100_000}]}),
    )
    .await;
    let change = Change::ContextWindow {
        provider: provider.name().to_owned(),
        model: "m".into(),
        tokens: Some(200_000.try_into().unwrap()),
    };
    let preferences = Current::default();
    let mut session = Session::new_ephemeral(
        Client::new(),
        Services::new(dir.path().join("auth.json")),
        Settings {
            provider,
            model: "m".into(),
            reasoning_effort: None,
        },
        preferences.clone(),
        crate::tool::test_support::context(dir.path(), Confinement::Unrestricted, 400_000),
        "fixture".into(),
    );
    assert_eq!(session.accounting().context_budget, None);

    let mut snapshots = Vec::new();
    let mut report = |event: Event<'_>| {
        if let Event::Accounting(accounting) = event {
            snapshots.push(accounting);
        }
    };
    for _ in 0..2 {
        let error = session.prefer(&change, &mut report).await.unwrap_err();
        assert_eq!(error, "context window exceeds the maximum of 100000 tokens");
    }
    assert_eq!(*session.preferences(), preferences);
    let accounting = session.accounting();
    assert_eq!(
        accounting.context_budget.map(ContextBudget::window),
        Some(64_000)
    );
    assert_eq!(snapshots, [accounting]);
}

#[tokio::test]
async fn live_settings_publish_only_saved_changes() {
    let dir = TempDir::new("live-settings");
    let session = session(dir.path());
    let live = session.live_settings();
    live.prefer(&Change::Approval(Mode::Manual)).await.unwrap();
    assert!(live.prefer(&Change::Sandbox(true)).await.is_err());
    let (approval, diffs) = tokio::join!(
        live.prefer(&Change::Approval(Mode::None)),
        live.prefer(&Change::Diffs(false)),
    );
    approval.unwrap();
    diffs.unwrap();
    let current = session.preferences();
    assert_eq!(current.saved, Current::load(dir.path()).unwrap().saved);
    assert_eq!(current.effective.permissions.approval.mode(), Mode::None);
    assert!(!current.effective.diffs);
    std::fs::write(dir.path().join("settings.json"), b"{").unwrap();
    assert!(live.prefer(&Change::Approval(Mode::Manual)).await.is_err());
    assert_eq!(session.preferences(), current);
}

#[tokio::test]
async fn an_explicit_tier_follows_the_selected_model_and_never_falls_back_silently() {
    use crate::provider::{Custom, HttpProtocol, mock::serve_catalog};

    let dir = TempDir::new("routing-service-tier");
    let text = json!({"type":"message", "id":"msg", "role":"assistant", "status":"completed", "content":[{"type":"output_text", "text":"done"}]});
    let (mock, requests, _, _) = serve_catalog(
        dir.path(),
        vec![responses_reply("a", &text), responses_reply("b", &text)],
        json!({"data": [
            {"id":"a","context_window":64000,"service_tiers":["flex"]},
            {"id":"b","context_window":64000,"service_tiers":["flex"]}
        ]}),
    )
    .await;
    let provider = Provider::custom(
        "mock",
        &Custom {
            protocol: HttpProtocol::Responses,
            url: mock.endpoint().unwrap().to_string(),
            key: false,
        },
    )
    .unwrap();
    let mut session = session_on(provider.clone(), dir.path());
    let mut settings = Settings {
        provider,
        model: "a".into(),
        reasoning_effort: None,
    };
    session
        .switch(settings.clone(), |_: Event<'_>| {})
        .await
        .unwrap();
    session
        .prefer(&Change::ServiceTier(Some("flex".into())), |_: Event<'_>| {})
        .await
        .unwrap();
    assert!(
        session
            .prefer(
                &Change::ServiceTier(Some("unknown".into())),
                |_: Event<'_>| {}
            )
            .await
            .is_err()
    );
    assert!(!dir.path().join("settings.json").exists());
    session
        .live_settings()
        .prefer(&Change::Diffs(false))
        .await
        .unwrap();
    let saved = Current::load(dir.path()).unwrap().saved;
    assert!(!saved.diffs);
    assert_eq!(saved.service_tier, None);
    settings.reasoning_effort = Some("high".into());
    session
        .switch(settings.clone(), |_: Event<'_>| {})
        .await
        .unwrap();
    turn(&mut session, "first").await;
    settings.model = "b".into();
    session.switch(settings, |_: Event<'_>| {}).await.unwrap();
    turn(&mut session, "second").await;
    let sent = requests.lock().unwrap();
    assert_eq!(sent.len(), 2);
    assert_eq!(sent[0]["service_tier"], "flex");
    assert!(sent[1].get("service_tier").is_none());
}

#[tokio::test]
async fn hosted_images_follow_the_active_model_and_delegate_to_the_first_listed_controller() {
    use crate::history::test_support::{PNG, PNG_BASE64};
    use crate::provider::{
        Generation, GenerationRequest, Generator, GeneratorRoute, mock::serve_chatgpt_catalog,
    };

    let dir = TempDir::new("hosted-images");
    let image =
        json!({"type":"image_generation_call","id":"ig","status":"completed","result":PNG_BASE64});
    let (provider, requests, _, _) = serve_chatgpt_catalog(
        dir.path(),
        ["m", "other", "default"]
            .map(|model| responses_reply(model, &image))
            .into(),
        json!({"models":[
            {"slug":"other","priority":5,"context_window":64000},
            {"slug":"hidden","priority":1,"visibility":"hide"},
            {"slug":"renderer","priority":2,"output_modalities":["image"]},
            {"slug":"default","priority":3,"output_modalities":["text"]},
            {"slug":"m","priority":4,"context_window":64000}
        ]}),
    )
    .await;
    let mut session = session_on(provider.clone(), dir.path());
    authenticate_codex(&session).await;
    let target: Generator = serde_json::from_value(json!({"provider":"chatgpt"})).unwrap();
    session
        .prefer(
            &Change::Generator(Generation::Image, Some(target.clone())),
            |_: Event<'_>| {},
        )
        .await
        .unwrap();
    turn(&mut session, "first").await;
    session
        .switch(
            Settings {
                provider: provider.clone(),
                model: "other".into(),
                reasoning_effort: None,
            },
            |_: Event<'_>| {},
        )
        .await
        .unwrap();
    turn(&mut session, "second").await;

    let delegated = GeneratorRoute {
        provider,
        target,
        client: session.routing.client.clone(),
        services: session.routing.services.clone(),
        text_output: None,
    };
    let output = delegated
        .generate(
            GenerationRequest {
                kind: Generation::Image,
                prompt: "third".into(),
                references: Vec::new(),
            },
            |_| {},
        )
        .await
        .unwrap();
    assert_eq!(output.files[0].bytes(), PNG);
    let sent = requests.lock().unwrap();
    assert_eq!(sent.len(), 3);
    for (body, model) in sent.iter().zip(["m", "other", "default"]) {
        assert_eq!(body["model"], model);
        assert!(
            body["tools"]
                .as_array()
                .unwrap()
                .iter()
                .any(|tool| tool["type"] == "image_generation")
        );
        assert!(!body["tools"].to_string().contains("image_gen("));
    }
    assert_eq!(sent[2]["tool_choice"]["type"], "image_generation");
}

#[tokio::test]
async fn persistent_selection_respects_the_codex_catalog_without_changing_barts_prompt() {
    use crate::provider::mock::serve_chatgpt_catalog;
    let dir = TempDir::new("codex-persistent");
    let text = json!({"type":"message", "id":"msg", "role":"assistant", "status":"completed", "content":[{"type":"output_text", "text":"done"}]});
    let (provider, requests, _, _) = serve_chatgpt_catalog(
        dir.path(),
        ["available", "available", "unknown"]
            .map(|model| responses_reply(model, &text))
            .into(),
        json!({"models":[
            {"slug":"available", "context_window":64000,
             "supported_reasoning_levels":[{"effort":"persistent"},{"effort":"high"}],
             "model_messages":{
                 "persistent_instructions":"Replace the system prompt.",
                 "persistent_turn_budget":{"instructions":"Check the time","deadline_template":"Until {{ deadline }}","budget_seconds":100}
             }},
            {"slug":"fixed","supported_reasoning_levels":[{"effort":"high"}]},
            {"slug":"empty","supported_reasoning_levels":[]},
            {"slug":"unknown","context_window":64000}
        ]}),
    )
    .await;
    let mut session = session_on(provider.clone(), dir.path());
    authenticate_codex(&session).await;
    let settings = |model: &str, effort: &str| Settings {
        provider: provider.clone(),
        model: model.into(),
        reasoning_effort: Some(effort.into()),
    };
    let selected = settings("available", "persistent");
    session
        .switch(selected.clone(), |_: Event<'_>| {})
        .await
        .unwrap();
    for model in ["fixed", "empty"] {
        let error = session
            .switch(settings(model, "persistent"), |_: Event<'_>| {})
            .await
            .unwrap_err();
        assert!(error.contains("does not support persistent"));
        assert_eq!(session.settings(), &selected);
    }
    let original = session.instructions.as_str().to_owned();
    turn(&mut session, "first").await;
    session
        .switch(settings("available", "high"), |_: Event<'_>| {})
        .await
        .unwrap();
    turn(&mut session, "second").await;
    session
        .switch(settings("unknown", "persistent"), |_: Event<'_>| {})
        .await
        .unwrap();
    turn(&mut session, "third").await;
    let sent = requests.lock().unwrap();
    assert_eq!(sent.len(), 3);
    assert_eq!(sent[0]["reasoning"]["effort"], "disabled");
    assert_eq!(sent[1]["reasoning"]["effort"], "high");
    assert_eq!(sent[2]["reasoning"]["effort"], "disabled");
    for request in sent.iter() {
        assert_eq!(request["instructions"], original);
        assert!(request["reasoning"].get("experimental").is_none());
        assert_eq!(request["store"], false);
        assert!(
            request["tools"]
                .as_array()
                .unwrap()
                .iter()
                .all(|tool| tool["type"] != "clock")
        );
    }
}

#[tokio::test]
async fn model_switch_keeps_the_prefix_and_python_state_but_identity_is_live() {
    let dir = TempDir::new("identity-switch");
    let (provider, _) = crate::provider::mock::serve(
        dir.path(),
        vec![crate::provider::mock::Reply::text("unused")],
    )
    .await;
    let mut session = session_on(provider, dir.path());
    let prefix = session.instructions.as_str().to_owned();
    let first = python(&session, "retained = 73; old = bart.whoami(); assert old['model'] == 'm' and old['reasoning_effort'] is None").await;
    assert!(!first.is_error(), "{}", first.text);
    let mut settings = session.settings().clone();
    settings.model = "another-model".into();
    settings.provider = crate::provider::Provider::custom(
        "another-route",
        &crate::provider::Custom {
            protocol: crate::provider::HttpProtocol::Chat,
            url: settings.provider.endpoint().unwrap().to_string(),
            key: false,
        },
    )
    .unwrap();
    settings.reasoning_effort = Some("medium".into());
    session.switch(settings, |_: Event<'_>| {}).await.unwrap();
    assert_eq!(session.instructions.as_str(), prefix);
    let next = python(&session, "current = bart.whoami(); assert retained == 73; assert old['model'] == 'm'; assert current['model'] == 'another-model'; assert current['provider'] == 'another-route'; assert current['reasoning_effort'] == 'medium'; assert set(current) == {'provider','model','reasoning_effort'}").await;
    assert!(!next.is_error(), "{}", next.text);
}

#[tokio::test]
async fn interpreter_selection_validates_before_save_and_preserves_venv_identity() {
    use crate::preferences::{Preferences, Python};
    let dir = TempDir::new("python-choice");
    let venv = dir.path().join("env with spaces");
    assert!(
        std::process::Command::new("python3")
            .args(["-m", "venv", "--without-pip"])
            .arg(&venv)
            .status()
            .unwrap()
            .success()
    );
    let mut session = session(dir.path());
    let pick = |path| Change::Python(Python::Custom(path));
    let interpreter = venv.join("bin/python3");
    session
        .prefer(&pick(interpreter.clone()), |_: Event<'_>| {})
        .await
        .unwrap();
    for invalid in [
        venv.clone(),
        "env with spaces/bin/python3".into(),
        "~/bin/python3".into(),
    ] {
        let error = session
            .prefer(&pick(invalid), |_: Event<'_>| {})
            .await
            .unwrap_err();
        assert!(error.contains("full path"), "{error}");
    }
    assert_eq!(
        Preferences::load(dir.path()).unwrap().python,
        Python::Custom(interpreter.clone())
    );
    let output = python(&session, "import sys; print(sys.executable); retained = 7").await;
    let executable = std::path::Path::new(&output.text);
    let resolve_parent = |path: &std::path::Path| {
        path.parent()
            .unwrap()
            .canonicalize()
            .unwrap()
            .join(path.file_name().unwrap())
    };
    assert_eq!(resolve_parent(executable), resolve_parent(&interpreter));
    let error = session
        .prefer(&pick(dir.path().join("does-not-exist")), |_: Event<'_>| {})
        .await
        .unwrap_err();
    assert!(error.contains("not found"), "{error}");
    assert_eq!(
        Preferences::load(dir.path()).unwrap().python,
        Python::Custom(interpreter)
    );
    assert_eq!(python(&session, "retained").await.text, "7");
}

#[tokio::test]
async fn diff_setting_skips_snapshots_and_preserves_state_effects_and_persistence() {
    let dir = TempDir::new("diff-preference");
    let mut session = session(dir.path());
    let first = python(&session, r#"
retained=73
write('tracked', 'before')
reads=[]
target=os.path.abspath('tracked')
def observe(event, args):
    if event=='open' and isinstance(args[0], str) and os.path.abspath(args[0])==target and args[2] & os.O_ACCMODE == os.O_RDONLY:
        reads.append(args[0])
sys.addaudithook(observe)
"#).await;
    assert!(!first.is_error(), "{}", first.text);
    assert_eq!(first.diffs.len(), 1);
    session
        .prefer(&Change::Diffs(false), |_: Event<'_>| {})
        .await
        .unwrap();
    let off = python(&session, "reads.clear(); pathlib.Path('tracked').write_text('off'); assert not reads; held=open('held', 'w+'); assert retained==73").await;
    assert!(!off.is_error(), "{}", off.text);
    assert!(off.diffs.is_empty());
    let failed = python(&session, "write('tracked', 'helper'); edit('tracked', 'helper', 'edited'); raise RuntimeError('after writes')").await;
    assert!(failed.is_error());
    assert!(failed.diffs.is_empty());
    assert!(failed.notes.contains("tracked"), "{}", failed.notes);
    assert_eq!(
        std::fs::read_to_string(dir.path().join("tracked")).unwrap(),
        "edited"
    );
    session
        .prefer(&Change::Diffs(true), |_: Event<'_>| {})
        .await
        .unwrap();
    let on = python(
        &session,
        "assert retained==73; write('tracked', 'on'); held.write('retained handle'); held.flush()",
    )
    .await;
    assert!(!on.is_error(), "{}", on.text);
    assert_eq!(on.diffs.len(), 2);
    assert!(
        on.diffs
            .iter()
            .any(|d| d.hunks.contains("-edited") && d.hunks.contains("+on"))
    );
    assert!(
        on.diffs
            .iter()
            .any(|d| d.hunks.contains("+retained handle"))
    );
    session
        .prefer(&Change::Diffs(false), |_: Event<'_>| {})
        .await
        .unwrap();
    let settings = session.settings().clone();
    session.finish().await;
    drop(session);
    let loaded = Current::load(dir.path()).unwrap();
    let mut reopened = Session::new_ephemeral(
        Client::new(),
        Services::new(dir.path().join("auth.json")),
        settings,
        loaded,
        crate::tool::test_support::context(dir.path(), Confinement::Unrestricted, 10000),
        "reopened".into(),
    );
    let output = python(&reopened, "write('tracked', 'new session')").await;
    assert!(!output.is_error(), "{}", output.text);
    assert!(output.diffs.is_empty());
    reopened.finish().await;
}

#[tokio::test]
async fn python_media_tracks_input_and_generation_across_model_switches() {
    use crate::provider::{
        Generation, GenerationMethod, Generator,
        mock::{Reply, serve_catalog},
    };

    let dir = TempDir::new("agent-display-gating");
    std::fs::write(
        dir.path().join("pixel.png"),
        crate::history::test_support::PNG,
    )
    .unwrap();
    let catalog = json!({
        "data": [
            { "id": "text-only", "context_window": 100_000, "input_modalities": ["text"] },
            { "id": "vision", "context_window": 100_000, "input_modalities": ["text", "image"] }
        ]
    });
    let call = |id| {
        Reply::python(
            id,
            &json!({"code": "try:\n    print('generator:', callable(image_gen))\nexcept NameError:\n    print('generator: False')\nread('pixel.png')"}),
        )
    };
    let (provider, requests, _, _) = serve_catalog(
        dir.path(),
        vec![
            call("c1"),
            Reply::text("no vision"),
            call("c2"),
            Reply::text("saw vision"),
            call("c3"),
            Reply::text("saw unknown"),
        ],
        catalog,
    )
    .await;

    let mut preferences = Current::default();
    preferences.effective.generation.insert(
        Generation::Image,
        Generator::Model {
            provider: provider.name().into(),
            model: "text-only".into(),
            method: GenerationMethod::Chat,
            voice: None,
        },
    );
    crate::preferences::Change::ContextWindow {
        provider: provider.name().into(),
        model: "unlisted".into(),
        tokens: Some(100_000.try_into().unwrap()),
    }
    .apply(&mut preferences.effective)
    .unwrap();

    let route = |model: &str| Settings {
        provider: provider.clone(),
        model: model.into(),
        reasoning_effort: None,
    };
    let context =
        crate::tool::test_support::context(dir.path(), Confinement::Unrestricted, 400_000);
    let mut session = Session::new_ephemeral(
        Client::new(),
        Services::new(dir.path().join("auth.json")),
        route("text-only"),
        preferences,
        context,
        "k".into(),
    );

    turn(&mut session, "try on text-only").await;
    session
        .switch(route("vision"), |_: Event<'_>| {})
        .await
        .unwrap();
    assert!(session.context.modalities().any_input());
    turn(&mut session, "try on vision").await;
    std::fs::remove_file(dir.path().join("providers.json")).unwrap();
    session
        .switch(route("unlisted"), |_: Event<'_>| {})
        .await
        .unwrap();
    turn(&mut session, "try on unknown").await;

    let requests = requests.lock().unwrap();
    assert_eq!(requests.len(), 6);
    assert_eq!(requests[0]["modalities"], json!(["text", "image"]));
    assert!(requests[2]["modalities"].is_null());
    for (index, id, delegated) in [(0, "c1", false), (2, "c2", true), (4, "c3", false)] {
        let tools = requests[index]["tools"].to_string();
        assert_eq!(tools.contains("image_gen"), delegated);
        let messages = requests[index + 1]["messages"].as_array().unwrap();
        let at = messages.iter().rposition(|m| m["role"] == "tool").unwrap();
        assert_eq!(messages[at]["tool_call_id"], id);
        let output = messages[at]["content"].as_str().unwrap();
        assert!(
            output.contains(if delegated {
                "generator: True"
            } else {
                "generator: False"
            }),
            "{output}"
        );
        if id == "c1" {
            assert!(output.contains("Image input is disabled"), "{output}");
        } else {
            let parts = messages[at + 1]["content"].as_array().unwrap();
            assert!(parts.iter().any(|part| part["type"] == "image_url"));
        }
    }
}
