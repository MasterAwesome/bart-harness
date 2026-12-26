use super::{Login, LoginMethod};
use crate::{
    auth::{self, chatgpt},
    mcp, preferences,
    provider::{self, Provider},
    terminal_text,
};
use bart_core::runtime::Services;
use std::io::{self, Read as _};

pub(super) async fn models(services: &Services, name: Option<String>) -> Result<(), String> {
    let config = services.config_dir();
    if let Some(name) = name {
        return list_models(services, &Provider::named(&name, config)?, true).await;
    }
    let mut failures = Vec::new();
    for provider in services.available_providers().await? {
        if let Err(error) = list_models(services, &provider, false).await {
            failures.push(format!("{}: {error}", provider.name()));
        }
    }
    if failures.is_empty() {
        Ok(())
    } else {
        Err(failures.join("; "))
    }
}

async fn list_models(
    services: &Services,
    provider: &Provider,
    detailed: bool,
) -> Result<(), String> {
    let models = services
        .models(provider)
        .await
        .map_err(|error| error.to_string())?;
    let prefs = preferences::Preferences::load(services.config_dir()).map_err(|e| e.to_string())?;
    for model in models
        .into_iter()
        .filter(|model| model.visibility == provider::Visibility::Listed)
    {
        if !detailed {
            terminal_text::stdout_line(format_args!("{}/{}", provider.name(), model.id));
            continue;
        }
        let capabilities = prefs.capabilities(provider, &model.id, Some(&model));
        let mut line = model.id.clone();
        if let Some(name) = &model.name {
            line.push_str("  ");
            line.push_str(name);
        }
        if !model.efforts().is_empty() {
            line.push_str("  (effort: ");
            line.push_str(&model.efforts().join(", "));
            line.push(')');
        }
        let mut media = String::new();
        for key in provider::Capability::MEDIA {
            let support = capabilities.get(key);
            if support.effective() == Some(true) {
                media.push_str(if media.is_empty() { "  [" } else { ", " });
                media.push_str(key.label());
                if support.assumed() {
                    media.push_str(" (assumed)");
                }
            }
        }
        if !media.is_empty() {
            media.push(']');
        }
        terminal_text::stdout_line(format_args!("{line}{media}"));
    }
    Ok(())
}

pub(super) async fn login(
    services: &Services,
    target: Login,
    input: &mut dyn io::Read,
) -> Result<(), String> {
    let (name, custom, source) = match target {
        Login::Key { name, source } => (name, None, source),
        Login::Custom {
            name,
            config,
            source,
        } => (name, Some(config), source),
        Login::Chatgpt(method) => {
            let client = services.client().await?;
            let tokens = match method {
                LoginMethod::Device => chatgpt::login_device(client, device_code).await,
                LoginMethod::Browser => {
                    chatgpt::login(client, |url| open_browser(services, "ChatGPT", url)).await
                }
            }
            .map_err(|error| error.to_string())?;
            provider::save_chatgpt(services, tokens).await?;
            terminal_text::stderr_line(format_args!("Saved credentials for chatgpt."));
            return Ok(());
        }
    };
    let saved = provider::configure(services, &name, custom, source, || {
        let mut text = String::new();
        input
            .take(64 * 1024)
            .read_to_string(&mut text)
            .map_err(|error| format!("cannot read the key from stdin: {error}"))?;
        Ok(text)
    })
    .await?;
    terminal_text::stderr_line(format_args!("Saved {saved} for {name}."));
    Ok(())
}

pub(super) async fn mcp(services: &Services, command: mcp::Command) -> Result<(), String> {
    mcp::command(
        command,
        services,
        std::env::current_dir,
        |event| match event {
            mcp::Report::Notice(text) => terminal_text::stderr_line(format_args!("{text}")),
            mcp::Report::Output(text) => terminal_text::stdout_line(format_args!("{text}")),
            mcp::Report::Login { name, url } => open_browser(services, name, url),
        },
    )
    .await
}

fn open_browser(services: &Services, what: &str, url: &str) {
    terminal_text::stderr_line(format_args!("Sign in to {what} in your browser:\n{url}\n"));
    auth::launch_browser(services, url);
}

fn device_code(url: &str, code: &str) {
    terminal_text::stderr_line(format_args!(
        "On any device, open {url}\nsign in to ChatGPT and enter this code (it expires in 15 minutes):\n\n    {code}\n\nEnter it only if you started this login."
    ));
}
