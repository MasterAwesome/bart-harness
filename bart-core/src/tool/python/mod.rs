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
        " or job.wait()"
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
        r"{intro} persistent Python 3. Synchronous; no IPython or top-level await. Preloaded: Path, collections, importlib, json, math, os, pathlib, re, shutil, sys, time.
Call built-ins directly. Bare read(...), run(...) and @auto_display calls show results even in loops. Assign only to process results (skips the view and inline media); print computed values.
Batch independent reads including tests and callers. Inspect before dependent steps. For repairs check the failing case via the public interface and a nearby unaffected case. Reload edited modules or test in a fresh process. Sample unfamiliar data; verify against an independent example or constraint. Check dependencies with shutil.which or importlib.util.find_spec.
Bindings persist until restart. Earlier effects survive runtime errors. The {cell_secs}s cell timer pauses during run(){wait_note} up to its timeout. The next call waits for a running cell unless restarted.
Keep job, cell, media, paste and history unshadowed. paste[N] and history[N] are paths to user text and prior JSON messages.

```python
",
        cell_secs = CELL_TIMEOUT.as_secs(),
    )
}

fn files(modes: crate::provider::Modalities) -> String {
    use crate::provider::Capability::{Audio, Document, Image, Pdf, Video};
    let supported = [Image, Audio, Video, Pdf, Document]
        .into_iter()
        .filter(|&key| modes.get(key) == Some(true))
        .map(|key| key.label().trim_end_matches(" input"))
        .collect::<Vec<_>>()
        .join(", ");
    let supported = if supported.is_empty() {
        "none"
    } else {
        &supported
    };
    format!(
        r#"def read(path, offset=1, limit=None):
    """Numbered view, long lines shortened. Returns original UTF-8 (≤{data_mib} MiB). Negative offset from end. Missing: nearby names and None.
    Bare read(media[1]) shows media ≤32 MiB; assign for .data bytes. Line ranges require text. Available media inputs: {supported}."""

def edit(path, old=None, new=None, replace_all=None, within=None, *, edits=None):
    """edit(path, old, new): unique literal including whitespace, no line numbers. within=(first,last) inclusive; replace_all=True for all.
    Batch: edit(path, [(old,new), (a,b,(4,8))]) or dicts with old,new and optional within,replace_all. All match original. Missing, ambiguous or overlapping: BartError, no edit; inspect and retry."""

def write(path, content: str):
    """Create or replace a whole UTF-8 file, making parents. Preserves line endings and final newline status; new files end in LF. write and edit succeed silently."""

"#,
        data_mib = FILE_BYTES / (1024 * 1024),
    )
}

fn commands(escape: bool, mode: super::TurnMode) -> String {
    use super::{BackgroundJobs, TurnMode};
    let ending = match mode {
        TurnMode::Prompt(BackgroundJobs::Stop) => {
            "Ending the turn stops its jobs. Call build.wait() first if you need the result."
        }
        TurnMode::Prompt(BackgroundJobs::Keep) => {
            "Jobs survive successful completion; caller owns cleanup. Call build.wait() before ending the turn if you need the result."
        }
        TurnMode::Session => {
            "When only the job remains, end with a one-line status; the notification resumes you."
        }
    };
    let default = super::execution::DEFAULT_SECONDS;
    let (options, approval) = if escape {
        (
            ", sandbox: bool = True, reason: str | None = None",
            "\n    run and bg_run are sandboxed. If a command needs outside access, pass sandbox=False and reason=\"why\" to request approval. It runs only if approved. Never bypass a refusal.",
        )
    } else {
        ("", "")
    };
    format!(
        r#"def run(argv, *, check: bool, timeout={default}, cwd=None, env=None, head=None, tail=None, input=None{options}) -> Result:
    """run(["make", "test"], check=True, tail=20) shows exit and last 20 lines. Default: both ends of long logs.
    Literal argv, no shell/glob. Per-call cwd/env, not os.chdir/os.environ. Pass input= for stdin: UTF-8 str or bytes ≤4 MiB then EOF, no added newline.
    check required: True raises RunError with .result on failure; False allows nonzero (127 missing, 126 not executable). Timeout ({min}–{max}s) or unknown outcome always raises. Failures noted even if assigned. Surviving processes: job[r.retained_job].{approval}"""

def bg_run(argv, *, notify=None, cwd=None, env=None{options}) -> Job:
    """build = bg_run(["make"]). Same command rules, no timeout. job[build.id] survives restart. read(build, offset=-50) for progress. Streams require completion.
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
        r#"class Result:
    """Negative return_code for signals. outcome: {{"exit": n}}, {{"signal": n}}, "killed" or "unknown". Both None while running. bool(result) tests exit 0, raises while running.
    Text streams raise BartError if incomplete or not UTF-8. output combines both. Raw streams: .path for bytes, .incomplete is None or a reason."""
    return_code: int | None
    stdout: str
    stderr: str
    output: str
    stdout_file: SavedStream
    stderr_file: SavedStream
    output_file: SavedStream
    outcome: dict | str | None
    timed_out: bool
    retained_job: int | None
    cleanup_error: str | None

class Job(Result):
    id: int
    command: str
{wait}    def kill(self): ...

class BartError(Exception): ...
class RunError(BartError):
    result: Result

class Text(str): ...
class Cell:
    """Paths: cell[N].code, .output, .status (JSONL), .run[M] (display log), .stdout[M], .stderr[M], .combined[M] (raw). E.g. cell[2].stderr[1].read_bytes()."""
    def remaining(self) -> Text:
        """Clipped? Filter cell[N].output.read_text() or call cell[N].remaining() bare for the next page when offered."""

def whoami() -> dict:
    """Current provider, model and reasoning_effort."""
"#,
    )
}

const WEB_SEARCH: &str = r#"
@auto_display
def web_search(*queries: str) -> list[str]:
    """Prints when called bare or returns web resources for each query as a separate string, in
    input order.

    web_search("WHATWG SSE event framing", "RFC 7636 PKCE requirements")

    In auto_display mode, each query is automatically shown to you with delimiters `[Bart
    web_search: query]`. One failed query does not fail the others, batch multiple. Only assign
    `web_search` calls into a variable if you need to parse it in the python interpreter, you will
    almost never need this since it's freeform text and just need the output, use bare unless good
    reason not to"""
"#;

fn mcp(display: bool) -> String {
    let bare_media = if display { " and returned media" } else { "" };
    let capture_reason = if display {
        " or to keep returned media out of view"
    } else {
        ""
    };
    let captured_media = if display {
        " (use read(media[N]) only if you want to view one)"
    } else {
        ""
    };
    format!(
        r#"
class _Mcp:
    def find(self, scope: str | None = None, *, query: str | None = None) -> None:
        """Search by action first: mcp.find(query="search issues") displays call-ready
        matches. Scope to a server you know with mcp.find("github", query="search issues").
        Browse with mcp.find("github") only if you don't know what to search for.
        Check unfamiliar tools with mcp.find("github", query=...) instead of guessing arguments;
        mcp.find("github/search_issues") requires a known exact tool name (raises BartError if absent), and mcp.find() lists servers.
        All forms print results and return None. In contracts, ? marks optional keys,
        = shows a default, format is a hint, extra keys are allowed unless restricted,
        and omitted -> means Any (inspect result before indexing).
        & means all branches; OneOf means exactly one. A tuple shape is a fixed-length JSON array.
        list(prefix=[...], rest=...) constrains positions, not length. rules is exact JSON Schema."""
    @auto_display
    def batch(self, entries: list[tuple[str, dict[str, Any]] | list[Any]], /) -> list[dict[str, Any]]:
        """Run 2+ independent MCP calls concurrently (prefer over a loop of mcp() calls; one error will not abort siblings). Call bare:
            mcp.batch([("weather/get", {{"city": "Oslo"}}), ("weather/get", {{"city": "Lyon"}})])

        Bart shows a compact JSON array{bare_media}: one row per input, in input order,
        including failures. Each row has target, status, and either value (ok) or
        error (not_sent, tool_error, unknown). No print, loop, or custom headings needed.
        Assign only when Python filters or passes values to a later call{capture_reason}.
        Assigning skips the JSON view{bare_media};
        notes still appear, and media are saved as media[N]{captured_media}.

        Use {{}} for empty arguments. Invalid entry shapes reject the batch before dispatch.
        Invalid targets or arguments can be not_sent while siblings run. Don’t replay a whole
        batch; check remote state before retrying a call that may have taken effect."""
    @auto_display
    def __call__(self, target: str, arguments: dict[str, Any], /) -> Any:
        """Call bare — mcp("github/search_issues", {{"query": "login"}}) — to see the result as compact JSON{bare_media}.
        Returns structured data when the tool provides it, otherwise a str (parse with json.loads if the text is JSON).
        Assign only when Python parses or branches on it{capture_reason}; assigning skips the JSON view{bare_media},
        while notes still appear and media are saved as media[N]{captured_media}.
        Use mcp("server/tool", {{}}) for empty arguments, and mcp.batch([...]) for 2+ independent calls.
        A tool error raises BartError. If a call that changes something fails midway, check the remote state before repeating it."""

mcp: _Mcp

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
    let arguments = Arguments::parse(arguments)?;
    let cell_timeout = context.cell_timeout;
    let mut review = CellReview { id, context, gate };
    let (slot, prior) = match prepared_slot(&arguments, live, &mut review).await {
        Ok(prepared) => prepared,
        Err(refusal) => return Ok(denied_prior(refusal)),
    };
    let files = CellFiles::open(context.output_budget, &context.artifacts, &arguments.code)
        .await
        .map_err(|error| format!("cannot create the output file: {error}"))?;
    let mut capture = Capture::new(files, live);
    live.progress().file(capture.collector.path());
    if let Some(earlier) = &prior {
        capture
            .collector
            .line(earlier.prefix().trim_end_matches('\n'));
        capture
            .collector
            .line(&bart!(Cell, "cell[{}] result", capture.cell));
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
            .map_err(|error| bart!(Cell, "cell[{cell}] not started; {error}"))?;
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
            reason,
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
            reason: bart!(const NotRun, "session stopped").into(),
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
                reason: bart!(const NotRun, "session stopped").into(),
            });
        }
    }
    Ok((slot, prior))
}

#[cfg(test)]
mod tests;
