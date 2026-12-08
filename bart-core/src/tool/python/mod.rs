use std::{sync::Arc, time::Duration};

use serde::Deserialize;
use serde_json::{Value, json};
use tokio::{sync::OwnedMutexGuard, time};

use super::{
    Context, Definition, Output, Run,
    output::{Collector, Name},
    parse_arguments,
};
use capture::{Capture, Earlier, EarlierNotes, Effects, Participation, denied_prior};
pub(in crate::tool) use host::Interpreter;
use host::{End, Lease, Slot, start_cell};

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
    pub(super) display: bool,
    pub(super) mode: super::TurnMode,
}

fn description(surface: &Surface) -> String {
    let mut text = header(surface);
    text.push_str(&files());
    text.push_str(&commands(surface.escape, surface.mode));
    text.push_str(&types(surface.mode.one_turn(), surface.display));
    if surface.web_search {
        text.push_str(WEB_SEARCH);
    }
    if surface.mcp {
        text.push_str(&mcp(surface.display));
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
    let mut builtin_names = vec!["read", "edit", "write", "run", "bg_run"];
    if surface.web_search {
        builtin_names.push("web_search");
    }
    if surface.mcp {
        builtin_names.push("mcp");
    }
    if surface.display {
        builtin_names.push("display");
    }
    let builtin_list = builtin_names.join(", ");
    let web_example = if surface.web_search {
        "\n    web_search(\"RFC 7636 PKCE requirements\")"
    } else {
        ""
    };
    let mcp_example = if surface.mcp {
        "\n    mcp.batch([(\"weather/get\", {\"city\": \"Oslo\"}), (\"weather/get\", {\"city\": \"Lyon\"})])"
    } else {
        ""
    };
    format!(
        "python is your only tool; call {builtin_list} directly inside Python code (already in \
         scope). Plain synchronous Python 3 (not Jupyter or IPython: no !cmd, %magic, ? \
         syntax, or top-level await). Variables, imports, and functions last until restart=True \
         (importlib.reload(m) after editing an imported module). Already imported: collections, \
         json, os, pathlib, re, sys, time.\n\n\
         Idiomatic Bart cell (batch independent calls in one cell). To see an @auto_display \
         result, write the call as a standalone statement: Bart shows its view automatically, \
         even for multiple calls per cell or calls inside loops. Don't assign or wrap it in print() \
         just to show the result. Use print() for values your Python code computes.\n\n\
         \x20   read(\"SPEC.md\")\n\
         \x20   read(\"src/ledger.py\", offset=40, limit=30)\n\
         \x20   run([\"git\", \"status\", \"--short\"], check=True)\n\
         \x20   edit(\"cfg.py\", [(\"RETRIES = 2\", \"RETRIES = 3\"), (\"TIMEOUT = 10\", \"TIMEOUT = 20\")]){web_example}{mcp_example}\n\n\
         Split cells only when an observation decides the next step. Use read() for files (prefer \
         over open().read() or cat), write()/edit() for changes, and Python directly for \
         parsing/computation (not python -c); reserve run() for CLI tools, builds, and tests.\n\n\
         A cell is not transactional: writes, edits, commands and MCP calls that finished before \
         an exception stay in effect. Do not call os.chdir(): read, write, edit and open follow \
         it, but run and bg_run keep resolving from the session directory; pass paths or cwd=. \
         Do not rebind cell, image, paste or history; they stay hidden until you del the name.\n\n\
         Size: a cell shows up to {output_kib} KiB. A longer one ends with how much was \
         shown and the call that shows the next part, cell[N].remaining().\n\n\
         Timeout: {cell_secs}s of Python execution per cell; waiting inside run(){wait_note} \
         pauses this timer up to that call's timeout (use bg_run for unbounded work). The result \
         says whether a timed-out cell stopped; a cell that is still running makes the next call \
         wait for it unless restart is true.\n\n\
         cell[N].output and cell[N].run[M] are the saved files, usable without printing: \
         for line in open(cell[N].output) reads large JSONL; read(path, offset, limit) shows a slice.\n\n\
         The stub below documents the built-in helpers. Call them; do not redeclare them.\n\n\
         ```python\n# builtins.pyi: Bart additions. @auto_display marks helpers that print a view when called bare.\n",
        output_kib = super::OUTPUT_BUDGET_BYTES / 1024,
        cell_secs = CELL_TIMEOUT.as_secs(),
    )
}

fn files() -> String {
    format!(
        r#"@auto_display
def read(path: str | PathLike[str], offset: int = 1, limit: int | None = None) -> Text | None:
    """View a UTF-8 text file as numbered lines; returns the text itself, without numbers.

        read("src/main.rs")                        # whole file
        read("src/main.rs", offset=59, limit=59)   # lines 59-117: limit is a count, not an end line
        read("server.log", offset=-40)             # last 40 lines (negative offset counts from end)
        config = json.loads(read("config.json"))   # silent, for processing

    If the file does not exist, prints [Bart read: <path>: file or symlink target not found]
    (with nearby entries) and returns None without stopping the cell. Raises BartError for NUL bytes, invalid UTF-8,
    non-regular files, or more than {data_mib} MiB requested; it never returns partial text."""

@overload
def edit(path: str | PathLike[str], old: str, new: str, replace_all: bool = False,
         within: tuple[int, int] | None = None) -> None: ...
@overload
def edit(path: str | PathLike[str],
         edits: list[tuple[str, str] | tuple[str, str, tuple[int, int]] | Edit]) -> None:
    """Replace exact text in an existing UTF-8 file. Silent on success.

        edit("settings.py", "RETRIES = 2", "RETRIES = 3")
        edit("settings.py", [("RETRIES = 2", "RETRIES = 3"), ("TIMEOUT = 10", "TIMEOUT = 20")])

    old is matched literally, whitespace included and without read()'s line-number prefixes.
    It must occur exactly once: narrow it with within=(first_line, last_line), or pass
    replace_all=True to change every occurrence. Batch entries all match the original file.
    A missing, ambiguous or overlapping match raises BartError and leaves the file unchanged;
    re-read the text and correct the match."""

def write(path: str | PathLike[str], content: str) -> None:
    """Create a file, or replace all of an existing one; makes missing directories. Silent.
    Use edit to change part of an existing file. Line endings and the final newline follow
    the existing file; a new file always ends with a newline."""

"#,
        data_mib = FILE_BYTES / (1024 * 1024),
    )
}

fn commands(escape: bool, mode: super::TurnMode) -> String {
    use super::{BackgroundJobs, TurnMode};
    let ending = match mode {
        TurnMode::Prompt(BackgroundJobs::Stop) => {
            "This session ends with your turn and stops its jobs: when you need a job's result, call\n    build.wait() instead of ending the turn."
        }
        TurnMode::Prompt(BackgroundJobs::Keep) => {
            "This session ends with your turn. Background jobs survive successful completion; the caller owns cleanup.\n    When you need a job's result, call build.wait() instead of ending the turn."
        }
        TurnMode::Session => {
            "When only the job remains, end the turn with a one-line status; the message resumes you."
        }
    };
    let default = super::execution::DEFAULT_SECONDS;
    let (run_escape, run_doc, bg_escape, bg_doc) = if escape {
        (
            ", sandbox: bool = True,\n       reason: str | None = None",
            "\n    Commands run in a sandbox. When an authorized command needs access outside it, pass\n    sandbox=False and reason=\"why\"; this asks for approval and runs once approved. A refusal\n    is not permission to get around the sandbox another way.",
            ", sandbox: bool = True,\n          reason: str | None = None",
            " sandbox and reason as in run.",
        )
    } else {
        ("", "", "", "")
    };
    format!(
        r#"@auto_display
def run(argv: Sequence[str | PathLike[str]], *, check: bool, timeout: float = {default},
        head: int | None = None, tail: int | None = None,
        cwd: str | PathLike[str] | None = None, env: Mapping[str, str] | None = None{run_escape}) -> Result:
    """Run one program and wait for it. argv is passed literally: no shell, no globbing.

        run(["rg", "-n", r"TODO|FIXME", "src"], check=False)     # raw strings; check=False for probes (rg, grep, diff)
        run(["make"], check=True, tail=20)                       # labeled exit code + last 20 lines of combined output
        data = json.loads(run(["cargo", "metadata", "--format-version=1"], check=True).stdout)   # assigned: silent

    The view is [Bart run: cell[N].run[M] exit E], then combined stdout and stderr (sliced by
    head=/tail= when set; full output stays on .output/.stdout/.stderr and cell[N].run[M]).
    check is required on every call: pass check=True to raise RunError and stop the cell on a
    nonzero exit or signal (its .result holds the outcome and captured output; the error message
    is its view; long failures show head + [Bart run: cell[N].run[M] N bytes omitted] + tail;
    read(cell[N].run[M]) inspects the rest), or check=False for probes to inspect an expected
    nonzero result. Like a shell, a
    program that cannot start exits 127 (not found) or 126 (cannot execute). Timeouts and
    unknown outcomes always raise.
    bool(r) is true for exit 0.
    A failing run whose view is not shown is reported after the cell's output.
    The program starts in the session's working directory with the session's environment;
    os.chdir and os.environ do not change that. cwd= selects a directory (relative paths
    resolve from the session directory); env= overrides variables. Neither changes the
    defaults for later commands or expands sandbox access.
    Anything that may take over ~60s goes in bg_run; timeout ({min}-{max}s) is a safety limit,
    not a way to wait. Processes the program leaves running become a background job, named by
    r.retained_job.{run_doc}"""

def bg_run(argv: Sequence[str | PathLike[str]], *, notify: str | None = None,
           cwd: str | PathLike[str] | None = None, env: Mapping[str, str] | None = None{bg_escape}) -> Job:
    """Start a long-running program without waiting; prints [Bart job: job[ID] started].
    build or print(build) shows [Bart job: job[ID] running] (or exit E), then its output so far.
    Completion shows [Bart job: job[ID] exit 0 after 0.3s; make test].
    Use it, not subprocess or run(timeout=...), for servers, watchers, delegated processes, and
    builds or tests over ~60s. Do not redirect bg_run output to files.

        build = bg_run(["cargo", "test", "--locked"])
        server = bg_run(["npm", "run", "dev"], notify=r"listening on")

    A message arrives when the job ends, and once when a line of its output first matches
    notify (a Rust regex: no look-around or backreferences). Meanwhile do independent work.
    {ending}
    Do not poll with sleep, wait scripts, or repeated read() / status checks.
    build.output/stdout/stderr raise until it ends.
    build.kill() stops it. job[ID] is the same Job, also after an interpreter restart.
    No shell and no time limit; cwd and env as in run.{bg_doc}"""

"#,
        min = super::execution::MIN_SECONDS,
        max = super::execution::MAX_SECONDS,
    )
}

fn types(one_turn: bool, display: bool) -> String {
    let display = if display {
        format!(
            r#"def display(*images: str | PathLike[str] | Image) -> None:
    """Show image files (PNG, JPEG, GIF, WebP, or plain-header 8-bit P6 PPM) or PIL images: display("plot.png"); display(image[1])
    A PIL image as the final expression is shown too; print(path) shows only text.
    At most {image_mib} MiB each."""

"#,
            image_mib = crate::history::MAX_IMAGE_BYTES / (1024 * 1024),
        )
    } else {
        String::new()
    };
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
    return_code: int | None      # negative for a signal; None while a Job is running
    output: str                  # combined stdout and stderr; raises BartError if incomplete or not UTF-8
    stdout: str                  # complete text; raises BartError if capture is incomplete or not UTF-8
    stderr: str
    stdout_file: SavedStream     # exact bytes at .path; .incomplete is None or the reason
    output_file: SavedStream     # raw bytes in capture order
    stderr_file: SavedStream
    outcome: dict | str | None   # {{"exit": n}}, {{"signal": n}}, "killed" or "unknown"; None while running
    timed_out: bool
    retained_job: int | None
    cleanup_error: str | None
    def __bool__(self) -> bool: ...  # exit 0; raises while a Job is running

class Job(Result):
    id: int
    command: str
{wait}    def kill(self) -> None: ...

class Cell:
    @auto_display
    def remaining(self) -> Text:
        """Call with no arguments when this cell's notice names it and you need the rest.
        Each call shows the next part. To re-read, use read(cell[N].output); do not compute offsets."""

class BartError(Exception): ...  # a helper refused or failed; the message says why
class RunError(BartError):
    result: Result
class Text(str): ...             # a str with a display view
class Edit(TypedDict, total=False):
    old: str
    new: str
    replace_all: bool
    within: tuple[int, int]

# Saved artifacts by the number shown for them; the paths work with read() and run().
job: Mapping[int, Job]
cell: Mapping[int, Cell]     # Path objects: .code, .output, .status (JSONL process outcomes) and, per run number M,
                             # .run[M] (display log), .combined[M], .stdout[M], .stderr[M] (raw bytes)
image: Mapping[int, Path]    # images by the N in "image[N]"
paste: Mapping[int, Path]    # text the user attached, by the N in "paste[N]"
history: Mapping[int, Path]  # earlier context saved as JSON messages: json.loads(read(history[N]))

{display}def whoami() -> dict: ...    # the current provider, model and reasoning_effort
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
    let bare_images = if display { " and returned images" } else { "" };
    let capture_reason = if display {
        " or to keep returned images out of view"
    } else {
        ""
    };
    let captured_images = if display {
        " (use display(image[N]) only if you want to view one)"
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
        Use mcp.find("github/search_issues") for an exact tool or mcp.find() for servers.
        All forms print results and return None. In contracts, ? marks optional keys,
        = shows a default, format is a hint, extra keys are allowed unless restricted,
        and omitted -> means Any (inspect result before indexing).
        & means all branches; OneOf means exactly one. A tuple shape is a fixed-length JSON array.
        list(prefix=[...], rest=...) constrains positions, not length. rules is exact JSON Schema."""
    @auto_display
    def batch(self, entries: list[tuple[str, dict[str, Any]] | list[Any]], /) -> list[dict[str, Any]]:
        """Run 2+ independent MCP calls concurrently. To inspect the results, call it bare:
            mcp.batch([("weather/get", {{"city": "Oslo"}}), ("weather/get", {{"city": "Lyon"}})])

        Bart shows a compact JSON array{bare_images}: one row per input, in input order,
        including failures. Each row has target, status, and either value (ok) or
        error (not_sent, tool_error, unknown). No print, loop, or custom headings needed.
        Capture the result only for Python processing (e.g. filtering or passing values
        to a later call){capture_reason}. Capturing skips the JSON view;
        notes still appear, and images are saved as image[N]{captured_images}.

        Use {{}} for empty arguments. Invalid entry shapes reject the batch before dispatch.
        Invalid targets or arguments can be not_sent while siblings run. Don’t replay a whole
        batch; check remote state before retrying a call that may have taken effect."""
    @auto_display
    def __call__(self, target: str, arguments: dict[str, Any], /) -> Any:
        """Call bare — mcp("github/search_issues", {{"query": "login"}}) — to see the result as compact JSON{bare_images}.
        Capture the result only for Python processing{capture_reason}. Capturing skips the JSON view;
        notes still appear, and images are saved as image[N]{captured_images}.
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
        "escape": context.confinement().escape() == super::Escape::Offered,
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
        "image_bytes": crate::history::MAX_IMAGE_BYTES,
        "chunk_bytes": 64 * 1024,
    })
}

pub(super) async fn call(
    arguments: &Value,
    id: &str,
    context: &Arc<Context>,
    live: &Run,
    gate: Option<&mut crate::approval::Gate<'_>>,
) -> Output {
    run(arguments, id, context, live, gate)
        .await
        .unwrap_or_else(Output::error)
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
    let (mut slot, prior) =
        match prepared_slot(&arguments, id, context, live, review.gate.as_deref_mut()).await {
            Ok(prepared) => prepared,
            Err(refusal) => return Ok(denied_prior(refusal)),
        };
    let collector =
        Collector::open_cell(context.output_budget, &context.artifacts, &arguments.code)
            .await
            .map_err(|error| format!("cannot create the output file: {error}"))?;
    let path = collector.path().to_path_buf();
    live.progress().file(&path);
    let effects = Effects::new(&collector);
    let mut capture = Capture::new(collector, effects, live);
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
        capture.effects.images = output.images;
        capture.effects.diffs = output.diffs;
        EarlierNotes {
            cell: earlier.cell,
            notes: output.notes,
        }
    });
    let (running, note) = match start_cell(
        &mut slot,
        arguments.restart,
        context,
        live.progress(),
        review.gate.as_deref_mut(),
    )
    .await
    {
        Ok(started) => started,
        Err(error) => {
            capture.collector.discard();
            return Err(bart!(Cell, "cell[{}] not started; {error}", capture.cell));
        }
    };
    let mut lease = Lease {
        stopped: Arc::clone(&context.interpreter.stopped),
        slot: Some(slot),
        running: Some(running),
        capture: Some(capture),
    };
    let started = time::Instant::now();
    let deadline = started + cell_timeout;
    let end = lease
        .running
        .as_mut()
        .expect("leased until finished")
        .cell(
            Some(&arguments.code),
            deadline,
            lease.capture.as_mut().expect("leased capture"),
            &mut review,
        )
        .await;
    let capture = lease.finish(&end);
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
    id: &str,
    context: &Arc<Context>,
    live: &Run,
    mut gate: Option<&mut crate::approval::Gate<'_>>,
) -> Result<(OwnedMutexGuard<Slot>, Option<Earlier>), Refusal> {
    let mut prior = None;
    let mut slot = Arc::clone(&context.interpreter.slot).lock_owned().await;
    context.interpreter.apply_reset(&mut slot);
    let reviewed = gate
        .as_ref()
        .is_some_and(|gate| gate.approval.mode() != crate::approval::Mode::None);
    if !reviewed
        && arguments.restart
        && let Some((capture, end)) = slot.cancelled.take()
    {
        let end = if matches!(end, End::TimedOut) {
            End::Discarded
        } else {
            end
        };
        prior = Some(Earlier {
            cell: capture.cell,
            continued: capture.continued,
            output: Box::new(
                capture
                    .finish(end, context.cell_timeout, Participation::Waited, None, None)
                    .await,
            ),
        });
    }
    if (reviewed || !arguments.restart)
        && (slot.cancelled.is_some() || slot.running.as_ref().is_some_and(|r| r.busy.is_some()))
    {
        let (collected_slot, earlier, settled) =
            collect_earlier(slot, id, context, live, gate.as_deref_mut())
                .await
                .map_err(|reason| Refusal::Denied {
                    earlier: None,
                    reason,
                })?;
        slot = collected_slot;
        if !settled && !arguments.restart {
            if let Some(gate) = gate.as_mut() {
                gate.stopped = true;
            }
            return Err(Refusal::Unsettled(earlier));
        }
        prior = Some(earlier);
    }
    if context
        .interpreter
        .stopped
        .load(std::sync::atomic::Ordering::Acquire)
    {
        return Err(Refusal::Denied {
            earlier: prior,
            reason: bart!(const NotRun, "session stopped").into(),
        });
    }
    if let Some(gate) = gate.filter(|g| g.approval.mode() != crate::approval::Mode::None) {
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
        if let Err(reason) = gate.check(id, json!({
            "code": arguments.code, "restart": arguments.restart,
            "cwd": context.cwd, "confinement": format!("{:?}", context.confinement()),
            "active_jobs": context.live.jobs().iter().filter(|job| job.state == super::LiveState::Running).map(|job| json!({"id": job.job, "command": job.title})).collect::<Vec<_>>(),
            "untrusted_earlier_cell_result": prior.as_ref().map_or("", |earlier| earlier.output.text.as_str()),
        }), &prompt).await {
            return Err(Refusal::Denied { earlier: prior, reason });
        }
        slot = Arc::clone(&context.interpreter.slot).lock_owned().await;
    }
    if context
        .interpreter
        .stopped
        .load(std::sync::atomic::Ordering::Acquire)
    {
        return Err(Refusal::Denied {
            earlier: prior,
            reason: bart!(const NotRun, "session stopped").into(),
        });
    }
    Ok((slot, prior))
}

async fn collect_earlier(
    mut slot: OwnedMutexGuard<Slot>,
    id: &str,
    context: &Arc<Context>,
    live: &Run,
    gate: Option<&mut crate::approval::Gate<'_>>,
) -> Result<(OwnedMutexGuard<Slot>, Earlier, bool), String> {
    let cancelled = slot.cancelled.take();
    let (capture, settled) = if let Some((mut capture, end)) = cancelled {
        capture.stream.redirect(live.progress());
        (capture, Some(end))
    } else {
        let busy = slot
            .running
            .as_ref()
            .and_then(|running| running.busy.clone())
            .ok_or_else(|| "cannot collect earlier cell: it is not running".to_owned())?;
        let collector = Collector::reopen(
            context.output_budget,
            &context.artifacts,
            Name::Output(busy.cell),
            busy.saved,
        )
        .await
        .map_err(|e| format!("cannot collect cell[{}]: {e}", busy.cell))?;
        let effects = Effects {
            processes: busy.processes,
            ..Effects::new(&collector)
        };
        (Capture::continuation(collector, effects, live), None)
    };
    let cell = capture.cell;
    let continued = capture.continued;
    let running = slot.running.take();
    let mut lease = Lease {
        stopped: Arc::clone(&context.interpreter.stopped),
        slot: Some(slot),
        running,
        capture: Some(capture),
    };
    let cell_timeout = context.cell_timeout;
    let end = match settled {
        Some(end) if !matches!(end, End::TimedOut) => end,
        _ => {
            lease
                .running
                .as_mut()
                .expect("busy interpreter")
                .cell(
                    None,
                    time::Instant::now() + cell_timeout,
                    lease.capture.as_mut().expect("leased capture"),
                    &mut CellReview { id, context, gate },
                )
                .await
        }
    };
    let settled = matches!(end, End::Done { .. } | End::Cancelled);
    let earlier = Earlier {
        cell,
        continued,
        output: Box::new(
            lease
                .finish(&end)
                .finish(end, cell_timeout, Participation::Waited, None, None)
                .await,
        ),
    };
    Ok((
        Arc::clone(&context.interpreter.slot).lock_owned().await,
        earlier,
        settled,
    ))
}

#[cfg(test)]
mod tests;
