mod cli;
mod headless;
mod relaunch;
mod signals;
mod terminal_text;
#[cfg(feature = "tui")]
mod tui;
mod update;

use bart_core::{
    agent, approval, auth, choice, confinement, history, mcp, preferences, provider, tool,
};
#[cfg(feature = "tui")]
use bart_core::{host::excerpt as detail_excerpt, record};

use cli::Invocation;
use std::{env, process::ExitCode};

#[cfg(test)]
pub(crate) fn bart_exe() -> std::path::PathBuf {
    match option_env!("CARGO_BIN_EXE_bart") {
        Some(path) => path.into(),
        None => panic!("the internal suite runs as a Cargo integration test"),
    }
}

fn restore_terminal() {
    #[cfg(feature = "tui")]
    tui::restore_after_panic();
}

fn main() -> ExitCode {
    if let Some(status) = bart_core::host::dispatch() {
        return status;
    }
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
    #[cfg(feature = "tui")]
    {
        let report = std::panic::take_hook();
        std::panic::set_hook(Box::new(move |info| {
            restore_terminal();
            report(info);
        }));
    }
    let mut result = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .map_err(|error| format!("cannot start the runtime: {error}"))
        .and_then(|runtime| {
            runtime.block_on(Box::pin(cli::run(
                invocation,
                temporary_root.as_ref().map(tempfile::TempDir::path),
            )))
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
    report_finish(session.finish().await)
}

pub(crate) fn report_finish(finish: agent::Finish) -> Result<(), String> {
    if let Some(reason) = finish.recording_notice {
        terminal_text::stderr_line(format_args!("bart: {reason}"));
    }
    finish.cleanup_error.map_or(Ok(()), Err)
}
