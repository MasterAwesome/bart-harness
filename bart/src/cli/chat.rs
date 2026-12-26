use super::{Chat, Resume};
#[cfg(feature = "tui")]
use crate::tui;
use crate::{
    approval::Mode, auth, headless, preferences::Current, relaunch, signals, terminal_text, tool,
};
use bart_core::{
    Runtime,
    runtime::{Selection, Services},
};
use std::{
    env,
    io::{self, IsTerminal as _},
    path::{Path, PathBuf},
};

pub(super) async fn run(
    services: &Services,
    options: Chat,
    temporary_root: Option<&Path>,
) -> Result<(), String> {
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
        temporary: _,
    } = options;
    let mut preferences = Current::load(services.config_dir())
        .map_err(|error| format!("cannot read settings: {error}"))?;
    let carried = if let Resume::Session(id) = &resume {
        relaunch::settings(id)?
    } else {
        None
    };
    if let Some(carried) = &carried {
        preferences.effective.clone_from(&carried.preferences);
    }
    preferences.override_permissions(approval, jail)?;
    let terminations = signals::Terminations::listen(crate::restore_terminal)
        .await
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
    let runtime = Runtime::from_services(cwd, state_dir()?, services.clone())
        .with_temporary_state(temporary_root);
    runtime.check(confinement)?;
    let launch = runtime
        .select(
            resume,
            Selection {
                provider,
                model,
                reasoning_effort,
            },
            carried.map(|c| c.choice),
        )
        .await
        .map_err(relaunch::start_error)?;
    if interactive {
        #[cfg(feature = "tui")]
        return tui::run(runtime, launch, preferences, terminations).await;
        #[cfg(not(feature = "tui"))]
        return Err(
            "this build has no terminal interface; use --prompt, pipe a prompt, or use --json"
                .into(),
        );
    }
    let launch = launch.ok_or_else(|| {
        "a headless run needs --provider and --model the first time; see bart --help".to_owned()
    })?;
    terminal_text::stderr_line(format_args!("{}", launch.settings.describe(confinement)));
    let session = runtime
        .open(launch.settings, preferences, launch.source)
        .await
        .map_err(relaunch::start_error)?;
    let jobs = if keep_background_jobs {
        tool::BackgroundJobs::Keep
    } else {
        tool::BackgroundJobs::Stop
    };
    let mode = if json {
        headless::Mode::Json
    } else {
        headless::Mode::Prompt {
            prompt,
            attach,
            jobs,
        }
    };
    Box::pin(headless::run(session, mode, terminations)).await
}

fn state_dir() -> Result<PathBuf, String> {
    auth::xdg_base("XDG_STATE_HOME", ".local/state")
        .map(|base| base.join("bart"))
        .map_err(|error| error.to_string())
}
