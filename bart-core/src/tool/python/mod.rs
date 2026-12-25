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
    pub(super) subagents: bool,
    pub(super) swarm: bool,
}

fn description(surface: &Surface) -> String {
    let mut text = header(surface);
    text.push_str(&files(surface.modalities));
    text.push_str(&commands(surface.escape, surface.mode.autonomous()));
    text.push_str(&types(surface.mode.autonomous()));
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
    Bart delivers the media to the user. Returns bart.media[N] paths; use read(path) for your own preview if supported."""
"#,
            kind.helper(),
            kind.name()
        );
    }
    if surface.mcp {
        text.push_str(&mcp(surface.modalities.any_input()));
    }
    if surface.subagents {
        text.push_str(SUBAGENTS);
    }
    if surface.swarm {
        text.push_str(BOARD);
    }
    text.push_str("```\n");
    text
}

fn header(surface: &Surface) -> String {
    let wait_note = if surface.mode.autonomous() {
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
        r#"{intro} a persistent Python 3 interpreter. Cells run sequentially and share a namespace until restart. Errors don't roll back changes.

Group independent checks. End the cell when results determine the next step. Call helpers directly for previews, even in loops:

    read("src/main.rs")
    read("tests/main.rs")
    run(["cargo", "test"], check=True, tail=20)

Bart shows numbered source, command output and exit status without print(). Assign only when Python parses, filters, or branches on the result (skips the preview); print computed values. head and tail limit the preview, not the saved result.

Check callers and tests before editing. Verify repairs through the public API on the failing case and a nearby unaffected case. Reload edited modules or test in a fresh process. Sample unfamiliar data and cross-check independently.

Synchronous, no IPython or top-level await. The {cell_secs}s cell timer pauses during run(){wait_note} until timeout.
Preloaded: Path, collections, importlib, json, math, os, pathlib, re, shutil, sys, time. Check dependencies with shutil.which or importlib.util.find_spec.
bart is a built-in, not an import. Its read-only registries are bart.jobs, bart.cells, bart.media, bart.pastes and bart.history.
bart.pastes[N] and bart.history[N] are paths to user text and prior JSON messages. bart.whoami() returns the current provider, model and reasoning_effort.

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
    let media = if supported.is_empty() {
        String::new()
    } else {
        format!(
            "\n    Bare read(\"path\") or read(bart.media[1]) previews {supported}. Assign for .data bytes (≤{} MiB). Ranges require text.",
            crate::history::MAX_MEDIA_BYTES / (1024 * 1024)
        )
    };
    format!(
        r#"def read(path, offset=1, limit=None):
    """Preview: line|text or line:first-last|text for wide lines (1-based columns); returns original UTF-8 (≤{data_mib} MiB). Negative offset from end. Missing: nearby names and None.{media}"""

def edit(path, old=None, new=None, replace_all=None, within=None, *, edits=None):
    """Unique literal including whitespace, no line numbers. within=(first,last) inclusive; replace_all=True for all.
    edit(path, [(old,new), (a,b,(4,8))]) or dicts: old,new, optional within,replace_all. Match original; missing, ambiguous or overlapping: BartError, no edits."""

def write(path, content: str):
    """Create/replace UTF-8 file and make parents. Preserve line endings and final newline status (new: LF). edit/write succeed silently."""

"#,
        data_mib = FILE_BYTES / (1024 * 1024),
    )
}

fn commands(escape: bool, autonomous: bool) -> String {
    let default = super::execution::DEFAULT_SECONDS;
    let (options, approval) = if escape {
        (
            ", sandbox: bool = True, reason: str | None = None",
            "\n    run/bg_run are sandboxed. Outside access requires approval: sandbox=False, reason=\"why\". Never bypass refusal.",
        )
    } else {
        ("", "")
    };
    let wait_guidance = if autonomous {
        "build.wait() returns a Result even on nonzero exit. A wait timeout raises BartError and leaves the job running."
    } else {
        "read(build) and build.outcome are snapshots, not waits."
    };
    format!(
        r#"def run(argv, *, check: bool, timeout={default}, cwd=None, env=None, head=None, tail=None, input=None{options}) -> Result:
    """head/tail limit preview lines, not saved output. Long logs default to both ends.
    Literal argv, no shell/glob. Use cwd/env, not os.chdir/os.environ. input: UTF-8 str or bytes ≤4 MiB then EOF, no added newline.
    Required check: False allows nonzero (127 missing, 126 not executable); True raises RunError (a BartError with .result) on failure.
    Timeout ({min}–{max}s) or unknown outcome always raises. Failures noted even if assigned. Survivors: bart.jobs[r.retained_job].{approval}"""

def bg_run(argv, *, notify=None, cwd=None, env=None{options}) -> Job:
    """build = bg_run(["make"]) returns immediately; same argv/cwd/env rules as run, no timeout. bart.jobs[id] recovers the handle even after restart.
    notify: first matching line (Rust regex, no look-around/backreferences). Notifies on completion and match. Work independently; don't poll or sleep. stdout/stderr/output require completion.
    {wait_guidance}"""

"#,
        min = super::execution::MIN_SECONDS,
        max = super::execution::MAX_SECONDS,
    )
}

fn types(autonomous: bool) -> String {
    let wait = if autonomous {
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
r.returncode is negative for signals. r.outcome is {{"exit": n}}, {{"signal": n}}, "killed" or "unknown". Both are None while running. bool(r) tests exit 0 and raises while running.
Also: r.timed_out (bool), r.retained_job (id or None), r.cleanup_error (str or None)."""

class Job(Result):
    id: int
    command: str
{wait}    def kill(self): ...

"""bart.cells[N] paths: .code, .output, .status (JSONL), .run[M] (display), .stdout[M], .stderr[M], .combined[M] (raw).
Use read(bart.cells[N].run[M]) for an excerpted command or bart.cells[N].stderr[M].read_bytes() for exact bytes.
For clipped cells, filter bart.cells[N].output.read_text() or call the offered bart.cells[N].remaining() for the next page."""
"#,
    )
}

const WEB_SEARCH: &str = r#"
def web_search(*queries: str) -> list[str]:
    """Call bare — web_search("SSE framing", "RFC 7636") — no print needed; bare results follow query order.
    Assign only if Python parses or filters the returned strings (skips the preview). Failures independent."""
"#;

const SUBAGENTS: &str = r#"
class Subagent:
    """Worker in this workspace. status: 'idle', 'working', 'stopping', 'delivering', 'closing', 'close failed' or 'killed'."""
    name: str
    role: str | None
    task: int | None
    status: str
    queued: int
    jobs_running: int
    provider: str
    model: str
    effort: str | None
    def ask(self, prompt: str) -> int:
        """Assign work to a reusable agent. Requests run in order; returns a task ID. Results arrive automatically."""
    def stop(self) -> Subagent:
        """Cancel active and queued work and stop this agent's background jobs."""
    def close(self) -> Subagent:
        """Stop jobs and delete history and private files. Workspace edits remain."""

class subagents:
    """Provider/model default to yours; omitted effort uses that model's default."""
    @staticmethod
    def oneoff(name: str, prompt: str, *, provider: str | None = None, model: str | None = None, effort: str | None = None) -> Subagent:
        """Run one independent request and close automatically on reply (stops its remaining jobs)."""
    @staticmethod
    def create(name: str, *, role: str | None = None, provider: str | None = None, model: str | None = None, effort: str | None = None) -> Subagent:
        """Create an idle reusable agent. Start work with a.ask(prompt); close it when done."""
    @staticmethod
    def models(query: str = "") -> dict:
        """Return {provider: {model_id: [effort, ...] or None}}.
        List all models or use query to match part of a provider name, model ID or display name (case-insensitive)."""
    @staticmethod
    def list(*, after: str | None = None, limit: int = 50) -> list[Subagent]: ...
    @staticmethod
    def get(name: str) -> Subagent | None: ...
"#;

const BOARD: &str = r#"
class Swarm:
    """Shared message board (preloaded built-in, not an import). Use after/limit for pagination."""
    me: str
    objective: str | None
    def post(self, text: str, *, topic: str | None = None) -> int:
        """Share a silent note and return its ID. First post creates the topic."""
    def submit(self, text: str, *, to: str | list[str] | None = None, topic: str | None = None) -> int:
        """Assign each named recipient (including 'main' for the coordinator), or omit to= to queue for the next free topic owner other than yourself. Returns the message ID."""
    def read(self, *, after: int = 0, limit: int = 50, topic: str | None = None) -> list[dict]:
        """Posts after id (optional topic filter): [{'id', 'sender', 'text', 'topic', 'to', 'tasks'}]."""
    def find(self, query: str = "", *, after: str = "", limit: int = 50) -> dict[str, str | None]:
        """Search members by name or role; returns {name: role}."""
    def topics(self, *, after: str = "", limit: int = 50) -> list[str]: ...
    def owners(self, topic: str, *, after: str = "", limit: int = 50) -> list[str]: ...

swarm: Swarm
"#;

fn mcp(display: bool) -> String {
    let (media, skip_media) = if display {
        (
            " and returned media",
            " and returned media (saved as bart.media[N])",
        )
    } else {
        ("", "")
    };
    format!(
        r#"
"""Call bare — mcp("server/tool", {{}}) — for compact JSON{media}; no print needed, Bart handles truncation.
Assign only when Python parses or branches on it (skips the JSON view{skip_media}). Raises BartError on tool error.
mcp.find(scope=None, *, query=None) prints signatures: mcp.find(query="list issues"), mcp.find("server"), or mcp.find().
mcp.batch([("server/a", {{}}), ("server/b", {{}})]) runs independent calls concurrently (prefer over loops); call bare for compact JSON{media}, and don't replay calls that already succeeded."""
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
        "autonomous": context.turn_mode().autonomous(),
        "delegating_session": context.supports_delegation(),
        "subagent": context.turn_mode() == super::TurnMode::Subagent,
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
