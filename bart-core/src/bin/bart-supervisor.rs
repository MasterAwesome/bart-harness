use std::process::ExitCode;

fn main() -> ExitCode {
    bart_core::host::dispatch().unwrap_or(ExitCode::FAILURE)
}
