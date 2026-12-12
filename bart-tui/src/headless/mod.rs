use std::io::{self, BufRead as _, IsTerminal as _, Read as _};

use tokio::sync::{mpsc, watch};

use crate::{
    agent::{self, Event, Session},
    history::{Notification, ToolCall},
    provider::Delta,
    signals::Terminations,
    terminal_text,
};

pub(crate) enum Mode {
    Prompt {
        prompt: agent::Input,
        jobs: crate::tool::BackgroundJobs,
    },
    Stdin,
    Json {
        id: String,
    },
}

pub(crate) struct Streams<'a, O, E> {
    pub(crate) out: &'a mut O,
    pub(crate) err: &'a mut E,
    pub(crate) out_tty: bool,
    pub(crate) err_tty: bool,
}

pub(crate) async fn run(
    session: Session,
    mode: Mode,
    terminations: Terminations,
) -> Result<(), String> {
    let mut out = io::stdout();
    let mut err = io::stderr();
    let out_tty = out.is_terminal();
    let err_tty = err.is_terminal();
    run_with(
        session,
        mode,
        terminations,
        Streams {
            out: &mut out,
            err: &mut err,
            out_tty,
            err_tty,
        },
    )
    .await
}

pub(crate) async fn run_with<O: io::Write + Send, E: io::Write + Send>(
    mut session: Session,
    mode: Mode,
    mut terminations: Terminations,
    streams: Streams<'_, O, E>,
) -> Result<(), String> {
    let registry = session.tool_context().mcp();
    let result = {
        let running = async {
            match mode {
                Mode::Prompt { prompt, jobs } => {
                    one_turn(&mut session, prompt, jobs, &mut terminations, streams).await
                }
                Mode::Stdin => match stdin_prompt(&mut terminations).await? {
                    Some(prompt) => {
                        one_turn(
                            &mut session,
                            prompt.into(),
                            crate::tool::BackgroundJobs::Stop,
                            &mut terminations,
                            streams,
                        )
                        .await
                    }
                    None => Ok(()),
                },
                Mode::Json { id } => json::session(&mut session, &id, &mut terminations).await,
            }
        };
        tokio::pin!(running);
        tokio::select! {
            result = &mut running => result,
            () = registry.report_failures() => running.await,
        }
    };
    match (result, crate::finish_session(&mut session).await) {
        (Err(turn), Err(cleanup)) => Err(format!("{turn}; {cleanup}")),
        (result, cleanup) => result.and(cleanup),
    }
}

async fn one_turn<O: io::Write + Send, E: io::Write + Send>(
    session: &mut Session,
    prompt: agent::Input,
    jobs: crate::tool::BackgroundJobs,
    terminations: &mut Terminations,
    streams: Streams<'_, O, E>,
) -> Result<(), String> {
    session
        .tool_context()
        .set_turn_mode(crate::tool::TurnMode::Prompt(jobs));
    session.prewarm(|_: crate::agent::Event<'_>| {}).await;
    let output = Output::default();
    let mut display = HeadlessDisplay::new(streams, &output);
    let turn = session.turn(prompt, |event: crate::agent::Event<'_>| {
        display.event(event);
    });
    let completed = cancellable(turn, terminations, &output).await?;
    if !completed {
        display.stderr_line(format_args!("[cancelled]"));
    }
    if completed && jobs == crate::tool::BackgroundJobs::Keep {
        session.jobs().keep_background().await?;
    }
    Ok(())
}

async fn stdin_prompt(terminations: &mut Terminations) -> Result<Option<String>, String> {
    let (sender, receiver) = tokio::sync::oneshot::channel();
    std::thread::Builder::new()
        .name("stdin-prompt".into())
        .spawn(move || {
            let result = (|| {
                let mut raw = Vec::new();
                io::stdin()
                    .lock()
                    .take((MAX_STDIN_LINE_BYTES + 1) as u64)
                    .read_to_end(&mut raw)
                    .map_err(|error| format!("cannot read the prompt from stdin: {error}"))?;
                if raw.len() > MAX_STDIN_LINE_BYTES {
                    return Err("stdin prompt exceeds 16 MiB".into());
                }
                let prompt = String::from_utf8(raw)
                    .map_err(|error| format!("cannot read the prompt from stdin: {error}"))?;
                if prompt.trim().is_empty() {
                    return Err(
                        "a headless run needs a prompt: use --prompt, pipe one in, or use --json"
                            .into(),
                    );
                }
                Ok(prompt)
            })();
            let _ = sender.send(result);
        })
        .map_err(|error| format!("cannot start stdin reader: {error}"))?;
    tokio::select! {
        result = receiver => result.map_err(|error| format!("stdin reader stopped: {error}"))?.map(Some),
        _ = terminations.requested() => Ok(None),
    }
}

fn stdin_lines() -> Result<mpsc::Receiver<Result<String, String>>, String> {
    let (sender, receiver) = mpsc::channel(1);
    // OS stdin reads must not belong to the runtime or be joined at shutdown.
    std::thread::Builder::new()
        .name("stdin".into())
        .spawn(move || {
            let mut input = io::stdin().lock();
            loop {
                let result = match stdin_line(&mut input) {
                    Ok(Some(line)) => Ok(line),
                    Ok(None) => break,
                    Err(error) => Err(error),
                };
                let failed = result.is_err();
                if sender.blocking_send(result).is_err() || failed {
                    break;
                }
            }
        })
        .map_err(|error| format!("cannot start stdin reader: {error}"))?;
    Ok(receiver)
}

const MAX_STDIN_LINE_BYTES: usize = 16 * 1024 * 1024;

fn stdin_line(input: &mut impl io::BufRead) -> Result<Option<String>, String> {
    let mut line = Vec::new();
    input
        .take((MAX_STDIN_LINE_BYTES + 1) as u64)
        .read_until(b'\n', &mut line)
        .map_err(|error| format!("cannot read stdin: {error}"))?;
    if line.len() > MAX_STDIN_LINE_BYTES {
        return Err(format!(
            "a line of stdin exceeds {} MiB",
            MAX_STDIN_LINE_BYTES >> 20
        ));
    }
    if line.is_empty() {
        return Ok(None);
    }
    if line.ends_with(b"\n") {
        line.pop();
        if line.ends_with(b"\r") {
            line.pop();
        }
    }
    String::from_utf8(line)
        .map(Some)
        .map_err(|_| "stdin is not UTF-8".to_owned())
}

async fn cancellable(
    turn: impl Future<Output = Result<(), agent::Error>>,
    terminations: &mut Terminations,
    output: &Output,
) -> Result<bool, String> {
    let outcome = tokio::select! {
        result = turn => Some(result),
        _ = terminations.requested() => None,
        error = output.failed() => return Err(error),
    };
    if let Some(error) = output.failure() {
        return Err(error);
    }
    if let Some(result) = outcome {
        return result.map(|()| true).map_err(|error| error.to_string());
    }
    Ok(false)
}

#[derive(Clone, Default)]
struct Output(watch::Sender<Option<String>>);

impl Output {
    fn write(&self, text: &str) {
        self.write_to(&mut io::stdout().lock(), text);
    }

    fn write_to(&self, out: &mut impl io::Write, text: &str) {
        if self.failure().is_some() {
            return;
        }
        if let Err(error) = out.write_all(text.as_bytes()).and_then(|()| out.flush()) {
            self.0
                .send_replace(Some(format!("cannot write to stdout: {error}")));
        }
    }

    fn failure(&self) -> Option<String> {
        self.0.borrow().clone()
    }

    async fn failed(&self) -> String {
        let mut failure = self.0.subscribe();
        match failure.wait_for(Option::is_some).await {
            Ok(failure) => failure.clone().expect("waited for a failure"),
            Err(_) => std::future::pending().await,
        }
    }
}

struct HeadlessDisplay<'a, O, E> {
    streams: Streams<'a, O, E>,
    text: terminal_text::Display,
    reasoning: terminal_text::Display,
    response: String,
    output: Output,
}

impl<'a, O: io::Write, E: io::Write> HeadlessDisplay<'a, O, E> {
    fn new(streams: Streams<'a, O, E>, output: &Output) -> Self {
        let text = terminal_text::Display::new(streams.out_tty);
        let reasoning = terminal_text::Display::new(streams.err_tty);
        Self {
            streams,
            text,
            reasoning,
            response: String::new(),
            output: output.clone(),
        }
    }

    fn reset(&mut self) {
        self.text = terminal_text::Display::new(self.streams.out_tty);
        self.reasoning = terminal_text::Display::new(self.streams.err_tty);
        self.response.clear();
    }

    fn stderr_line(&mut self, args: std::fmt::Arguments<'_>) {
        terminal_text::Display::new(self.streams.err_tty).push(&format!("{args}\n"), |text| {
            let _ = self.streams.err.write_all(text.as_bytes());
        });
    }

    fn publish(&mut self) {
        let mut text = std::mem::take(&mut self.response);
        if text.is_empty() {
            return;
        }
        if !text.ends_with('\n') {
            text.push('\n');
        }
        self.output.write_to(self.streams.out, &text);
    }

    fn event(&mut self, event: Event<'_>) {
        if matches!(event, Event::Responded(_)) {
            self.publish();
        }
        if matches!(
            event,
            Event::Responded(_) | Event::Retrying { .. } | Event::WaitingForReset { .. }
        ) {
            self.reset();
        }
        match event {
            Event::Delta(Delta::Text(text)) => {
                self.text.push(text, |text| self.response.push_str(text));
            }
            Event::Delta(Delta::Reasoning(text)) => self.reasoning.push(text, |text| {
                let _ = self.streams.err.write_all(text.as_bytes());
            }),
            Event::ToolStarted { call, .. } => {
                self.stderr_line(format_args!("\n→ {}", summary(call)));
            }
            Event::ToolFinished {
                call,
                result,
                text,
                elapsed,
            } => {
                let lines = text.lines().count();
                self.stderr_line(format_args!(
                    "{} {} ({:.1}s, {lines} line{})",
                    if result.is_error { "✗" } else { "✓" },
                    call.name,
                    elapsed.as_secs_f64(),
                    if lines == 1 { "" } else { "s" }
                ));
            }
            Event::Review(review) => {
                self.stderr_line(format_args!("  {}", crate::approval::review_line(review)));
            }
            Event::Media(image) => {
                self.stderr_line(format_args!(
                    "  media[{}] · {} · {}",
                    image.number,
                    image.media_type,
                    image.path.display()
                ));
            }
            Event::SkillAttached(skill) => {
                self.stderr_line(format_args!("  {}", skill.label()));
            }
            Event::Steered(input) => {
                self.stderr_line(format_args!("\n> {}", input.text));
            }
            Event::Notification(Notification { text, .. }) => {
                self.stderr_line(format_args!(
                    "\n{}",
                    text.lines().next().unwrap_or_default()
                ));
            }
            Event::WaitingForReset { error, delay } => {
                self.stderr_line(format_args!(
                    "bart: {error}; waiting {:.0}s for reset, then continuing (Ctrl+C to cancel)",
                    delay.as_secs_f64()
                ));
            }
            Event::Retrying {
                error,
                delay,
                discarded,
            } => {
                let partial = if discarded {
                    "; its partial response is discarded"
                } else {
                    ""
                };
                self.stderr_line(format_args!(
                    "bart: {error}{partial}; retrying in {:.1}s",
                    delay.as_secs_f64()
                ));
            }
            Event::RecordingStopped(reason) => {
                self.stderr_line(format_args!("bart: {reason}"));
            }
            Event::Compacting => {
                self.stderr_line(format_args!("[compacting context]"));
            }
            Event::Compacted { report, .. } => {
                self.stderr_line(format_args!("[{report}]"));
            }
            Event::CompactionNoop => {
                self.stderr_line(format_args!("[Context already has sufficient headroom.]"));
            }
            Event::CompactionStage { .. }
            | Event::CompactionText(_)
            | Event::CompactionStageDone
            | Event::CompactingBytes(_)
            | Event::Delta(Delta::ToolBytes(_) | Delta::MessageBoundary | Delta::Generating(_))
            | Event::Accounting(_)
            | Event::ProviderObservation(_)
            | Event::Responded(None)
            | Event::Approval(_)
            | Event::InputAccepted(_)
            | Event::InputRejected(_)
            | Event::Renamed(_) => {}
            Event::Responded(Some(usage)) => {
                let unknown = || "?".to_owned();
                self.stderr_line(format_args!(
                    "[tokens: {} in ({} cached), {} out{}]",
                    usage.input_tokens,
                    usage
                        .cache_read_tokens
                        .map_or_else(unknown, |n| n.to_string()),
                    usage.output_tokens,
                    usage.cost.map_or_else(String::new, |cost| match cost {
                        bart_core::history::Cost::Reported(usd) => format!("; cost: ${usd:.6}"),
                        bart_core::history::Cost::Estimated(usd) => format!("; cost: ~${usd:.6}"),
                    })
                ));
            }
        }
    }
}

fn summary(call: &ToolCall) -> String {
    const CHARS: usize = 160;
    let wire = call.arguments.wire();
    let text = &wire[..wire.floor_char_boundary(CHARS * 4)];
    let line: String = text.replace("\\n", " ⏎ ").chars().take(CHARS).collect();
    format!("{}({line})", call.name)
}

mod json;
#[cfg(test)]
mod tests;
