use std::{fmt::Write as _, sync::Arc, time::Duration};

use serde::Deserialize;
use serde_json::{Value, json};
use tokio::sync::OwnedMutexGuard;

use super::{Context, Definition, Output, Run, output::CellFiles, parse_arguments};
use capture::{Capture, Earlier, EarlierNotes, Participation, denied_prior};
pub(in crate::tool) use host::Interpreter;
use host::{End, Outcome, Slot};

mod capture;
mod escape;
mod helpers;
mod host;
mod jsonl;
mod protocol;
mod runtime;
pub(super) use runtime::validate_interpreter;
mod transport;

pub(super) const NAME: &str = "python";
pub(super) const FREEFORM: super::Freeform = super::Freeform {
    instructions: "Send Python source directly. To restart the interpreter, put %restart alone on the first line.",
    arguments: |input| {
        let (first, rest) = input.split_once('\n').unwrap_or((input, ""));
        if first.strip_suffix('\r').unwrap_or(first) == "%restart" {
            json!({ "code": rest, "restart": true })
        } else {
            json!({ "code": input })
        }
    },
};

struct CellReview<'a, 'b> {
    id: &'a str,
    context: &'a Arc<Context>,
    gate: Option<&'a mut crate::approval::Gate<'b>>,
}

pub(super) const CELL_TIMEOUT: Duration = Duration::from_secs(120);
const PROGRAM_OUTPUT_BYTES: usize = 8 * 1024 * 1024;
const MAX_FRAME_BYTES: usize = 64 * 1024 * 1024;
const FILE_BYTES: usize = 16 * 1024 * 1024;
const READ_SCAN_BYTES: usize = 64 * 1024 * 1024;
const CANCELLED: &str = "the call was cancelled; whether this helper took effect is unknown";
const INTERRUPTED: &str =
    "this helper call was cut off by a timeout; whether it took effect is unknown";

#[derive(Deserialize)]
struct Arguments {
    code: String,
    #[serde(default)]
    restart: bool,
}

impl Arguments {
    fn parse(arguments: &Value) -> Result<Self, String> {
        if let Some(map) = arguments.as_object()
            && let Some(key) = map
                .keys()
                .find(|key| !matches!(key.as_str(), "code" | "restart" | "timeout"))
        {
            return Err(format!(
                "invalid arguments: unknown field `{key}`, expected `code` or `restart`"
            ));
        }
        let arguments: Self = parse_arguments(arguments)?;
        if arguments.code.trim().is_empty() && !arguments.restart {
            return Err(super::EMPTY_CELL_REFUSAL.into());
        }
        Ok(arguments)
    }
}

pub(super) struct Surface {
    pub(super) escape: bool,
    pub(super) mcp: bool,
    pub(super) web_search: bool,
    pub(super) generators: Vec<(
        crate::provider::Generation,
        crate::provider::GenerationMethod,
    )>,
    pub(super) modalities: crate::provider::Modalities,
    pub(super) mode: super::TurnMode,
}

fn description(surface: &Surface) -> String {
    let mut text = header(surface);
    text.push_str(&files(surface.modalities));
    text.push_str(&commands(surface.escape, surface.mode));
    text.push_str(&types(surface.mode.one_turn()));
    if surface.web_search {
        text.push_str(WEB_SEARCH);
    }
    for &(kind, method) in &surface.generators {
        let references = if method.accepts_references() {
            ", *, references: Sequence[str | PathLike[str]] = ()"
        } else {
            ""
        };
        let _ = write!(
            text,
            r#"
def {}(prompt: str{references}) -> list[Path]:
    """Generate {} from a self-contained prompt. Only the arguments go to the generator.
    Results appear in the conversation and are saved as media[N]."""
"#,
            kind.helper(),
            kind.name()
        );
    }
    if surface.mcp {
        text.push_str(&mcp(surface.modalities.any_input()));
    }
    text.push_str("```\n");
    text
}

fn header(surface: &Surface) -> String {
    let wait_note = if surface.mode.one_turn() {
        " or build.wait()"
    } else {
        ""
    };
    let intro = match surface.modalities.turn_output {
        Some(crate::provider::Generation::Image) => {
            "Use the image generation capability for requested images. Your Python tool is"
        }
        Some(crate::provider::Generation::Audio) => {
            "Use the audio generation capability for requested audio. Your Python tool is"
        }
        Some(crate::provider::Generation::Video) => {
            "Use the video generation capability for requested video. Your Python tool is"
        }
        None => "Your only tool is",
    };
    format!(
        r#"{intro} a persistent Python 3 interpreter. Cells run one at a time. Variables survive until restart; errors don't undo earlier work.

If you know which files or commands to check, inspect them together. End the cell when you need the results to choose the next step.

Call built-ins directly for a preview, even in loops:

    read("src/main.rs")
    read("tests/main.rs")
    run(["cargo", "test"], check=True, tail=20)

Bart shows numbered source, command output and exit status without print(). Assign a result to skip the preview and reuse it in later cells. For large results, let Python filter or compare them and print only what matters. head and tail limit the preview, not the saved result.

Check callers and tests before editing. Verify repairs through the public API on the failing case and a nearby unaffected case. Reload edited modules or test in a fresh process. Sample unfamiliar data and cross-check independently.

Synchronous, no IPython or top-level await. The {cell_secs}s cell timer pauses during run(){wait_note} until timeout.
Preloaded: Path, collections, importlib, json, math, os, pathlib, re, shutil, sys, time. Check dependencies with shutil.which or importlib.util.find_spec.
Reserve job, cell, media, paste and history for lookups. For background work, build = bg_run(...) gives you a handle; job[build.id] retrieves it. paste[N] and history[N] are paths to user text and prior JSON messages.

```python
"#,
        cell_secs = CELL_TIMEOUT.as_secs(),
    )
}

fn files(modes: crate::provider::Modalities) -> String {
    let supported = crate::provider::Capability::INPUTS
        .into_iter()
        .filter(|&key| modes.get(key) == Some(true))
        .map(|key| key.label().trim_end_matches(" input"))
        .collect::<Vec<_>>()
        .join(", ");
    let (inputs, preview) = if supported.is_empty() {
        ("none", "")
    } else {
        (
            supported.as_str(),
            "Bare read(media[1]) previews supported media. ",
        )
    };
    format!(
        r#"def read(path, offset=1, limit=None):
    """Numbered preview clips long lines; returns original UTF-8 (≤{data_mib} MiB). Negative offset from end. Missing: nearby names and None.
    Available media inputs: {inputs}. {preview}Assign for .data bytes (≤{media_mib} MiB). Ranges require text."""

def edit(path, old=None, new=None, replace_all=None, within=None, *, edits=None):
    """Unique literal including whitespace, no line numbers. within=(first,last) inclusive; replace_all=True for all.
    edit(path, [(old,new), (a,b,(4,8))]) or dicts: old,new, optional within,replace_all. Match original; missing, ambiguous or overlapping: BartError, no edits."""

def write(path, content: str):
    """Create/replace UTF-8 file and make parents. Preserve line endings and final newline status (new: LF). edit/write succeed silently."""

"#,
        data_mib = FILE_BYTES / (1024 * 1024),
        media_mib = crate::history::MAX_MEDIA_BYTES / (1024 * 1024),
    )
}

fn commands(escape: bool, mode: super::TurnMode) -> String {
    use super::{BackgroundJobs, TurnMode};
    let ending = match mode {
        TurnMode::Prompt(BackgroundJobs::Stop) => {
            "Ending the turn stops its jobs; build.wait() first for results."
        }
        TurnMode::Prompt(BackgroundJobs::Keep) => {
            "Jobs survive successful completion; caller handles cleanup. Use build.wait() before answering for results."
        }
        TurnMode::Session => {
            "If only waiting, end with a one-line status; notification resumes you."
        }
    };
    let default = super::execution::DEFAULT_SECONDS;
    let (options, approval) = if escape {
        (
            ", sandbox: bool = True, reason: str | None = None",
            "\n    run/bg_run are sandboxed. Outside access requires approval: sandbox=False, reason=\"why\". Never bypass refusal.",
        )
    } else {
        ("", "")
    };
    format!(
        r#"def run(argv, *, check: bool, timeout={default}, cwd=None, env=None, head=None, tail=None, input=None{options}) -> Result:
    """Use head or tail to preview that many lines. By default long logs show both ends.
    Literal argv, no shell/glob. Use cwd/env, not os.chdir/os.environ. input: UTF-8 str or bytes ≤4 MiB then EOF, no added newline.
    Required check: False allows nonzero (127 missing, 126 not executable); True raises RunError with .result on failure.
    Timeout ({min}–{max}s) or unknown outcome always raises. Failures noted even if assigned. Survivors: job[r.retained_job].{approval}"""

def bg_run(argv, *, notify=None, cwd=None, env=None{options}) -> Job:
    """build = bg_run(["make"]): same rules, no timeout. job[build.id] survives restart. Progress: read(build, offset=-50); streams require completion.
    Notifies on completion and first notify match (Rust regex, no look-around/backreferences). Work independently; don't poll or sleep. {ending}"""

"#,
        min = super::execution::MIN_SECONDS,
        max = super::execution::MAX_SECONDS,
    )
}

fn types(one_turn: bool) -> String {
    let wait = if one_turn {
        format!(
            "    def wait(self, *, timeout: float = {}) -> Result: ...\n",
            super::execution::MAX_SECONDS
        )
    } else {
        String::new()
    };
    format!(
        r#""""For r = run(...), r.stdout and r.stderr are text; r.output combines both. Incomplete or invalid UTF-8 raises BartError.
For raw bytes use r.output_file.path.read_bytes(). stdout_file, stderr_file and output_file each have .path and .incomplete (reason or None).
r.return_code is negative for signals. r.outcome is {{"exit": n}}, {{"signal": n}}, "killed" or "unknown". Both are None while running. bool(r) tests exit 0 and raises while running.
Also: r.timed_out (bool), r.retained_job (id or None), r.cleanup_error (str or None). RunError is a BartError with .result."""

class Job(Result):
    id: int
    command: str
{wait}    def kill(self): ...

"""cell[N] paths: .code, .output, .status (JSONL), .run[M] (display), .stdout[M], .stderr[M], .combined[M] (raw).
Example: cell[2].stderr[1].read_bytes(). If clipped, filter cell[N].output.read_text() or call cell[N].remaining() directly for the next page of text when offered."""

def whoami() -> dict:
    """Current provider, model and reasoning_effort."""
"#,
    )
}

const WEB_SEARCH: &str = r#"
@auto_display
def web_search(*queries: str) -> list[str]:
    """Batch queries: web_search("SSE framing", "RFC 7636"). Bare results follow query order.
    Returns one string per query in order; failures independent. Assign only for Python processing."""
"#;

fn mcp(display: bool) -> String {
    let media = if display { " and returned media" } else { "" };
    format!(
        r#"
"""Python only. Call bare to read Bart's compact JSON{media}. Bart handles truncation. Assign only to feed other code, never for display.
mcp.find(query="list issues") prints signatures.
mcp("server/tool", {{}}) returns data or raises BartError.
mcp.batch([("server/a", {{}}), ("server/b", {{}})]) runs independent calls in parallel. Check each status before value; don't replay successes."""
"#
    )
}

#[must_use]
pub(super) fn definition(surface: &Surface) -> Definition {
    Definition {
        name: NAME.into(),
        description: description(surface),
        parameters: json!({
            "type": "object",
            "properties": {
                "code": { "type": "string", "description": "Python source for one cell. May be empty only when restart is true." },
                "restart": { "type": "boolean", "description": "Start a fresh interpreter before running the cell. Defaults to false." }
            },
            "required": ["code"],
            "additionalProperties": false
        }),
    }
}

fn helper_configuration(context: &Context) -> Value {
    json!({
        "one_turn": context.turn_mode().one_turn(),
        "saved_dir": context.spill_dir,
        "request_bytes": MAX_FRAME_BYTES,
        "process_default_seconds": super::execution::DEFAULT_SECONDS,
        "wait_default_seconds": super::execution::MAX_SECONDS,
        "file_bytes": FILE_BYTES,
        "diff_bytes": 4 * 1024 * 1024,
        "scan_bytes": READ_SCAN_BYTES,
        "edits": 1024,
        "replacements": 100_000,
        "match_lines": 20,
        "media_bytes": crate::history::MAX_MEDIA_BYTES,
        "chunk_bytes": 64 * 1024,
    })
}

pub(super) fn call(
    arguments: &Value,
    id: &str,
    context: &Arc<Context>,
    live: &Run,
    gate: Option<&mut crate::approval::Gate<'_>>,
) -> impl Future<Output = Output> + Send {
    use futures_util::TryFutureExt as _;

    run(arguments, id, context, live, gate).unwrap_or_else(Output::error)
}

enum Refusal {
    Unsettled(Earlier),
    Denied {
        earlier: Option<Earlier>,
        reason: String,
    },
}

async fn run(
    arguments: &Value,
    id: &str,
    context: &Arc<Context>,
    live: &Run,
    gate: Option<&mut crate::approval::Gate<'_>>,
) -> Result<Output, String> {
    let arguments =
        Arguments::parse(arguments).map_err(|error| crate::xml::line("not-run", error))?;
    let cell_timeout = context.cell_timeout;
    let mut review = CellReview { id, context, gate };
    let (slot, prior) = match prepared_slot(&arguments, live, &mut review).await {
        Ok(prepared) => prepared,
        Err(refusal) => return Ok(denied_prior(refusal)),
    };
    let files = CellFiles::open(context.output_budget, &context.artifacts, &arguments.code)
        .await
        .map_err(|error| {
            crate::xml::line("not-run", format!("cannot create the output file: {error}"))
        })?;
    let mut capture = Capture::new(files, live);
    live.progress().file(capture.collector.path());
    if let Some(earlier) = &prior {
        capture
            .collector
            .line(earlier.prefix().trim_end_matches('\n'));
        capture
            .collector
            .line(&format!(r#"<cell id="{}" part="result"/>"#, capture.cell));
    }
    let prior = prior.map(|earlier| {
        let output = *earlier.output;
        capture.effects.jobs = output.jobs;
        capture.effects.waited_jobs = output.waited_jobs;
        capture.effects.media = output.media;
        capture.effects.generated = output.generated;
        capture.effects.diffs = output.diffs;
        EarlierNotes {
            cell: earlier.cell,
            notes: output.notes,
        }
    });
    let cell = capture.cell;
    let (Outcome { capture, end }, note) =
        host::start_cell(slot, capture, &arguments, live, &mut review)
            .await
            .map_err(|error| {
                format!(
                    r#"<not-run cell="{cell}">{}</not-run>"#,
                    crate::xml::text(error)
                )
            })?;
    Ok(capture
        .finish(
            end,
            cell_timeout,
            Participation::Started,
            note.map(str::to_owned),
            prior,
        )
        .await)
}

async fn prepared_slot(
    arguments: &Arguments,
    live: &Run,
    review: &mut CellReview<'_, '_>,
) -> Result<(OwnedMutexGuard<Slot>, Option<Earlier>), Refusal> {
    let context = review.context;
    let mut prior = None;
    let slot = context.interpreter.acquire().await;
    let reviewed = review
        .gate
        .as_ref()
        .is_some_and(|gate| gate.mode() != crate::approval::Mode::None);
    let (mut slot, earlier) = host::collect(slot, arguments.restart && !reviewed, live, review)
        .await
        .map_err(|reason| Refusal::Denied {
            earlier: None,
            reason: crate::xml::line("not-run", reason),
        })?;
    if let Some(Outcome { capture, end }) = earlier {
        let settled = matches!(end, End::Done { .. } | End::Cancelled);
        let earlier = Earlier {
            cell: capture.cell,
            continued: capture.continued,
            output: Box::new(
                capture
                    .finish(end, context.cell_timeout, Participation::Waited, None, None)
                    .await,
            ),
        };
        if !settled && !arguments.restart {
            if let Some(gate) = review.gate.as_mut() {
                gate.stopped = true;
            }
            return Err(Refusal::Unsettled(earlier));
        }
        prior = Some(earlier);
    }
    if context.interpreter.is_stopped() {
        return Err(Refusal::Denied {
            earlier: prior,
            reason: "<not-run>session stopped</not-run>".into(),
        });
    }
    if let Some(gate) = review
        .gate
        .as_deref_mut()
        .filter(|g| g.mode() != crate::approval::Mode::None)
    {
        drop(slot);
        let prompt = format!(
            "Python cell{}:\n{}\n",
            if arguments.restart {
                ", after restarting the interpreter"
            } else {
                ""
            },
            arguments.code
        );
        if let Err(reason) = gate.check(review.id, json!({
            "code": arguments.code, "restart": arguments.restart,
            "cwd": context.cwd, "confinement": format!("{:?}", context.confinement()),
            "active_jobs": context.live.jobs().iter().filter(|job| job.state == super::LiveState::Running).map(|job| json!({"id": job.job, "command": job.title})).collect::<Vec<_>>(),
            "untrusted_earlier_cell_result": prior.as_ref().map_or("", |earlier| earlier.output.text.as_str()),
        }), &prompt).await {
            return Err(Refusal::Denied { earlier: prior, reason });
        }
        slot = context.interpreter.acquire().await;
        if context.interpreter.is_stopped() {
            return Err(Refusal::Denied {
                earlier: prior,
                reason: "<not-run>session stopped</not-run>".into(),
            });
        }
    }
    Ok((slot, prior))
}

#[cfg(test)]
mod tests;
