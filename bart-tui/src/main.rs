mod cli;
mod headless;
mod relaunch;
mod tui;
mod update;

use bart_core::{
    NOT_POISONED, agent, approval, auth, choice, confinement, detail_excerpt, history, http_client,
    mcp, persist, preferences, provider, record, shell_quote, signals, supervise, terminal_text,
    tool,
};

#[cfg(test)]
pub(crate) fn bart_exe() -> PathBuf {
    match option_env!("CARGO_BIN_EXE_bart") {
        Some(path) => path.into(),
        None => panic!("the internal suite runs as a Cargo integration test"),
    }
}

use std::{
    env,
    io::{self, IsTerminal as _, Read as _},
    path::{Path, PathBuf},
    process::ExitCode,
};

use crate::{
    agent::{SessionSource, Settings},
    approval::Mode,
    auth::{Credential, Store, chatgpt},
    cli::{Chat, Invocation, Login, LoginMethod, Resume},
    preferences::Current,
    provider::{Auth, Provider},
    record::{Resumed, Sessions},
};
use reqwest::Client;

fn main() -> ExitCode {
    if env::args_os()
        .nth(1)
        .is_some_and(|arg| arg == supervise::DETACHED_MODE)
    {
        return supervise::detached_main();
    }
    if env::args_os()
        .nth(1)
        .is_some_and(|arg| arg == supervise::MODE)
    {
        return supervise::main();
    }
    // A core would hold credentials and conversation text.
    if let Err(error) = rustix::process::setrlimit(
        rustix::process::Resource::Core,
        rustix::process::Rlimit {
            current: Some(0),
            ..rustix::process::getrlimit(rustix::process::Resource::Core)
        },
    ) {
        crate::terminal_text::stderr_line(format_args!("bart: cannot disable core dumps: {error}"));
        return ExitCode::FAILURE;
    }
    let invocation = match cli::parse(env::args_os()) {
        Ok(invocation) => invocation,
        Err(error) => error.exit(),
    };
    let temporary_root = match matches!(&invocation, Invocation::Chat(chat) if chat.temporary)
        .then(|| tempfile::Builder::new().prefix("bart-").tempdir())
        .transpose()
    {
        Ok(root) => root,
        Err(error) => {
            crate::terminal_text::stderr_line(format_args!(
                "bart: cannot create temporary session storage: {error}"
            ));
            return ExitCode::FAILURE;
        }
    };
    let report = std::panic::take_hook();
    std::panic::set_hook(Box::new(move |info| {
        tui::restore_after_panic();
        report(info);
    }));
    let mut result = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .map_err(|error| format!("cannot start the runtime: {error}"))
        .and_then(|runtime| {
            runtime.block_on(Box::pin(async {
                let result = run(invocation, temporary_root.as_ref().map(|root| root.path())).await;
                auth::refresh::drain().await;
                result
            }))
        });
    if let Some(root) = temporary_root {
        let path = root.path().to_owned();
        if let Err(error) = root.close() {
            let cleanup = format!(
                "cannot remove temporary session storage {}: {error}",
                path.display()
            );
            result = Err(match result {
                Ok(()) => cleanup,
                Err(error) => format!("{error}; {cleanup}"),
            });
        }
    }
    let status = match result {
        Ok(()) => ExitCode::SUCCESS,
        Err(error) => {
            crate::terminal_text::stderr_line(format_args!("bart: {error}"));
            ExitCode::FAILURE
        }
    };
    signals::requested().map_or(status, |termination| {
        ExitCode::from(termination.exit_status())
    })
}

async fn finish_session(session: &mut agent::Session) -> Result<(), String> {
    let finish = session.finish().await;
    if let Some(reason) = finish.recording_notice {
        terminal_text::stderr_line(format_args!("bart: {reason}"));
    }
    finish.cleanup_error.map_or(Ok(()), Err)
}

async fn run(invocation: Invocation, temporary_root: Option<&Path>) -> Result<(), String> {
    let config = auth::config_dir().map_err(|error| error.to_string())?;
    let store = Store::new(auth::store_path(&config));
    match invocation {
        Invocation::Login(target) => login(&config, &store, target, &mut io::stdin()).await,
        Invocation::Logout(name) => provider::logout(&config, &store, &name).await,
        Invocation::Models(name) => {
            let client = http_client::new()?;
            if let Some(name) = name {
                return list_models(&client, &store, &Provider::named(&name, &config)?, true).await;
            }
            let mut failures = Vec::new();
            for provider in provider::all(&config)? {
                if provider.auth() == Auth::External && !provider::claude_code_available().await {
                    continue;
                }
                if let Err(error) = list_models(&client, &store, &provider, false).await {
                    failures.push(format!("{}: {error}", provider.name()));
                }
            }
            if failures.is_empty() {
                Ok(())
            } else {
                Err(failures.join("; "))
            }
        }
        Invocation::Mcp(command) => mcp::command(command, &config, &store).await,
        Invocation::Update => update::run().await,
        Invocation::Chat(options) => Box::pin(chat(store, options, temporary_root)).await,
    }
}

async fn list_models(
    client: &Client,
    store: &Store,
    provider: &Provider,
    detailed: bool,
) -> Result<(), String> {
    let models = provider::models(client, store, provider)
        .await
        .map_err(|error| error.to_string())?;
    let prefs = preferences::Preferences::load(store.config_dir()).map_err(|e| e.to_string())?;
    for model in models
        .into_iter()
        .filter(|model| model.visibility == crate::provider::Visibility::Listed)
    {
        if !detailed {
            terminal_text::stdout_line(format_args!("{}/{}", provider.name(), model.id));
            continue;
        }
        let efforts = if model.efforts().is_empty() {
            String::new()
        } else {
            format!("  (effort: {})", model.efforts().join(", "))
        };
        crate::terminal_text::stdout_line(format_args!(
            "{}{}{efforts}{}",
            model.id,
            model
                .name
                .as_ref()
                .map_or_else(String::new, |name| format!("  {name}")),
            {
                let modes = prefs.modalities(provider, &model.id, Some(&model));
                let list = provider::Capability::MEDIA
                    .into_iter()
                    .filter(|key| modes.get(*key) == Some(true))
                    .map(|key| {
                        if model.media.get(key).is_none()
                            && prefs.media_override(provider, &model.id, key).is_none()
                        {
                            format!("{} (assumed)", key.label())
                        } else {
                            key.label().to_owned()
                        }
                    })
                    .collect::<Vec<_>>();
                if list.is_empty() {
                    String::new()
                } else {
                    format!("  [{}]", list.join(", "))
                }
            }
        ));
    }
    Ok(())
}

async fn login(
    config: &Path,
    store: &Store,
    target: Login,
    input: &mut dyn io::Read,
) -> Result<(), String> {
    let (provider, custom, method, source) = match target {
        Login::Chatgpt(method) => (Provider::named("chatgpt", config)?, None, method, None),
        Login::Key { name, source } => (
            Provider::named(&name, config)?,
            None,
            LoginMethod::Browser,
            source,
        ),
        Login::Custom {
            name,
            config: custom,
            source,
        } => (
            Provider::custom(&name, &custom)?,
            Some(custom),
            LoginMethod::Browser,
            source,
        ),
    };
    if !matches!(provider.auth(), Auth::ApiKey(_)) {
        cli::require_stdin(source.as_ref())?;
    }
    let credential = match provider.auth() {
        Auth::None => None,
        Auth::External => {
            return Err(
                "Configure authentication in Claude Code; Bart does not manage Claude credentials."
                    .into(),
            );
        }
        Auth::ApiKey(endpoint) => Some(match source {
            Some(source) => {
                let binding = auth::Binding {
                    endpoint: endpoint.to_string(),
                    source,
                };
                binding.verify().await?;
                Credential::Bound(binding)
            }
            None => {
                let mut text = String::new();
                input
                    .take(64 * 1024)
                    .read_to_string(&mut text)
                    .map_err(|error| format!("cannot read the key from stdin: {error}"))?;
                Credential::ApiKey {
                    key: auth::api_key(&text).map_err(|error| error.to_string())?,
                }
            }
        }),
        Auth::Chatgpt => {
            let client = http_client::new()?;
            let tokens = match method {
                LoginMethod::Device => chatgpt::login_device(&client, |url, code| {
                    crate::terminal_text::stderr_line(format_args!(
                        "On any device, open {url}\nsign in to ChatGPT and enter this code (it expires in 15 minutes):\n\n    {code}\n\nEnter it only if you started this login."
                    ));
                }).await,
                LoginMethod::Browser => chatgpt::login(&client, |url| auth::open_browser("ChatGPT", url)).await,
            }.map_err(|error| error.to_string())?;
            Some(Credential::Chatgpt(tokens))
        }
    };
    let update = match custom {
        Some(custom) => Some(
            provider::CustomUpdate::prepare(config, provider.name(), Some(custom))
                .await
                .map_err(|error| format!("cannot prepare the provider: {error}"))?,
        ),
        None => None,
    };
    let saved = match (&credential, provider.auth()) {
        (
            Some(Credential::Bound(auth::Binding {
                source: auth::CredentialSource::Command { .. },
                ..
            })),
            _,
        ) => "key command",
        (_, Auth::None) => "keyless provider",
        _ => "credentials",
    };
    provider::commit_identity(store, provider.name(), credential, update.as_ref()).await?;
    crate::terminal_text::stderr_line(format_args!("Saved {saved} for {}.", provider.name()));
    Ok(())
}

async fn chat(store: Store, options: Chat, temporary_root: Option<&Path>) -> Result<(), String> {
    let config = store.config_dir();
    let Chat {
        provider,
        model,
        reasoning_effort,
        prompt,
        attach,
        keep_background_jobs,
        json,
        jail,
        approval,
        resume,
        temporary,
    } = options;
    let mut preferences =
        Current::load(config).map_err(|error| format!("cannot read settings: {error}"))?;
    let carried = if let Resume::Session(id) = &resume {
        relaunch::settings(id)?
    } else {
        None
    };
    if let Some(carried) = &carried {
        preferences.effective.clone_from(&carried.preferences);
    }
    preferences.override_permissions(approval, jail)?;
    let terminations = signals::Terminations::listen(tui::restore_after_panic)
        .map_err(|error| format!("cannot listen for signals: {error}"))?;
    let confinement = preferences.effective.permissions.confinement()?;
    if keep_background_jobs && !matches!(confinement, tool::Confinement::Unrestricted) {
        return Err("--keep-background-jobs cannot be used in a jail".into());
    }
    let interactive =
        prompt.is_none() && !json && io::stdin().is_terminal() && io::stdout().is_terminal();
    if interactive && keep_background_jobs {
        return Err("--keep-background-jobs requires -p or a prompt on stdin".into());
    }
    if !interactive && preferences.effective.permissions.approval.mode() == Mode::Manual {
        return Err(
            "manual approval needs the terminal interface to ask you; use --approval auto or none"
                .into(),
        );
    }
    let cwd = env::current_dir()
        .map_err(|error| format!("cannot read the working directory: {error}"))?;
    tool::check_confinement(&cwd, config, confinement)?;
    let state = state_dir()?;
    let last = choice::load(&state).map_err(|error| format!("cannot load last choice: {error}"))?;
    let state = temporary_root.map_or(state, Path::to_owned);
    let sessions = Sessions::new(&state.join("sessions"), &cwd);
    let resumed = resumed(&sessions, resume).await?.map(Box::new);
    let previous = resumed.as_ref().map(|resumed| &resumed.previous);
    let explicit = provider.is_some() || carried.is_some();
    let provider = provider
        .or_else(|| carried.as_ref().map(|c| c.choice.provider.clone()))
        .or_else(|| previous.map(|meta| meta.provider.clone()))
        .or_else(|| last.as_ref().map(|last| last.provider.clone()));
    let model = model
        .or_else(|| carried.as_ref().map(|c| c.choice.model.clone()))
        .or_else(|| previous.map(|meta| meta.model.clone()))
        .or_else(|| last.as_ref().map(|last| last.model.clone()));
    let reasoning_effort = reasoning_effort.or_else(|| {
        let (source, selected, effort) = if let Some(carried) = &carried {
            (
                &carried.choice.provider,
                &carried.choice.model,
                &carried.choice.effort,
            )
        } else if let Some(meta) = previous {
            (&meta.provider, &meta.model, &meta.effort)
        } else {
            let last = last.as_ref()?;
            (&last.provider, &last.model, &last.effort)
        };
        effort
            .as_ref()
            .filter(|value| {
                value.as_str() != provider::PERSISTENT
                    || (provider.as_ref() == Some(source) && model.as_ref() == Some(selected))
            })
            .cloned()
    });
    let settings = chosen(provider, explicit, model, reasoning_effort, config)?;
    let executable = env::current_exe().map_err(|error| error.to_string())?;
    if interactive {
        return tui::run(
            tui::Launch {
                settings,
                preferences,
                resumed,
                shared: tui::Shared::new(sessions, cwd, executable, store, state),
                temporary,
            },
            terminations,
        )
        .await;
    }
    let settings = settings.ok_or_else(|| {
        "a headless run needs --provider and --model the first time; see bart --help".to_owned()
    })?;
    crate::terminal_text::stderr_line(format_args!("{}", settings.describe(confinement)));
    let opener = agent::Opener {
        executable,
        sessions,
        cwd,
        client: http_client::new()?,
        store,
    };
    let source = resumed.map_or(SessionSource::New, SessionSource::Resume);
    let (session, id) = opener.open(settings, preferences, source).await?;
    let jobs = if keep_background_jobs {
        tool::BackgroundJobs::Keep
    } else {
        tool::BackgroundJobs::Stop
    };
    let mode = match prompt {
        Some(prompt) => headless::Mode::Prompt {
            prompt: agent::Input::with_files(prompt, attach)?,
            jobs,
        },
        None if json => headless::Mode::Json { id },
        None => headless::Mode::Stdin { jobs },
    };
    Box::pin(headless::run(session, mode, terminations)).await
}

async fn resumed(sessions: &Sessions, resume: Resume) -> Result<Option<Resumed>, String> {
    let requested = match resume {
        Resume::No => return Ok(None),
        Resume::Latest => None,
        Resume::Session(id) => Some(id),
    };
    let sessions = sessions.clone();
    tokio::task::spawn_blocking(move || {
        if let Some(id) = requested {
            let located = sessions.locate(&id).map_err(|error| error.to_string())?;
            let current = std::env::current_dir().map_err(|error| error.to_string())?;
            let check_directory = |cwd: &Path| {
                if cwd == current {
                    Ok(())
                } else {
                    Err(format!(
                        "session is in another directory; run: {}",
                        relaunch::command(cwd, &id)
                    ))
                }
            };
            if located.dir(&id) != sessions.dir(&id) {
                let cwd = located.directory(&id).map_err(|error| error.to_string())?;
                check_directory(&cwd)?;
            }
            let resumed = located.resume(&id).map_err(|error| error.to_string())?;
            check_directory(&resumed.previous.cwd)?;
            return Ok(Some(resumed));
        }
        let id = sessions
            .latest()
            .map_err(|error| format!("cannot list sessions: {error}"))?
            .ok_or("no earlier session ran in this directory")?;
        sessions
            .resume(&id)
            .map(Some)
            .map_err(|error| format!("cannot resume session {id}: {error}"))
    })
    .await
    .map_err(|error| error.to_string())?
}

fn state_dir() -> Result<PathBuf, String> {
    auth::xdg_base("XDG_STATE_HOME", ".local/state")
        .map(|base| base.join("bart"))
        .map_err(|error| error.to_string())
}

fn chosen(
    provider: Option<String>,
    explicit: bool,
    model: Option<String>,
    reasoning_effort: Option<String>,
    config: &Path,
) -> Result<Option<Settings>, String> {
    let (Some(provider), Some(model)) = (provider, model) else {
        return Ok(None);
    };
    match Provider::named(&provider, config) {
        Ok(provider) => Ok(Some(Settings {
            provider,
            model,
            reasoning_effort,
        })),
        Err(error) if explicit => Err(error),
        Err(_) => Ok(None),
    }
}

#[cfg(test)]
mod tests;
