import ast
import base64
import builtins
import collections
import collections.abc
import codecs
import functools
import itertools
import io
import importlib.util
import json
import linecache
import math
import os
import pathlib
import re
import signal
import shlex
import shutil
import site
import stat
import sys
import threading
import textwrap
import time
import traceback
import types
import warnings
import weakref

if sys.version_info < (3, 10):
    sys.exit(f"Bart needs Python 3.10 or newer; python3 is {sys.version.split()[0]}")

def _import_paths(original, project, pythonpath, user_site):
    # Keep the standard library first; don't execute user-site .pth startup code.
    boundary = next((i for i, entry in enumerate(original)
                     if entry.endswith(("site-packages", "dist-packages"))), len(original))
    extra = [project, *(os.path.abspath(entry) for entry in pythonpath.split(os.pathsep) if entry)]
    if user_site:
        extra.append(user_site)
    return list(dict.fromkeys([*original[:boundary], *extra, *original[boundary:]]))


sys.dont_write_bytecode = True
_user_site = None
if (sys.prefix == sys.base_prefix and not os.environ.get("PYTHONNOUSERSITE")
        and (not hasattr(os, "geteuid") or (os.geteuid() == os.getuid() and os.getegid() == os.getgid()))):
    _user_site = site.getusersitepackages()
sys.path[:] = _import_paths(sys.path, os.getcwd(), os.environ.get("PYTHONPATH", ""), _user_site)

MARKER = sys.argv[1].encode()
_remaining_barrier = 0

requests = os.fdopen(os.dup(0), "rb")
_CONFIG = json.loads(sys.argv[2])
MAX_REQUEST_BYTES = _CONFIG["request_bytes"]
_request_failed = False
replies = os.fdopen(os.dup(1), "w", encoding="utf-8")
with open(os.devnull, "rb") as null:
    os.dup2(null.fileno(), 0)
os.dup2(2, 1)
sys.stdout = os.fdopen(1, "w", buffering=1, encoding="utf-8", errors="replace", closefd=False)
_preview_stream = sys.stdout
sys.stderr = os.fdopen(2, "w", buffering=1, encoding="utf-8", errors="replace", closefd=False)
_diagnostics = os.fdopen(2, "w", buffering=1, encoding="utf-8", errors="replace", closefd=False)


def _diagnostic(text=""):
    for stream in (sys.stdout, sys.stderr):
        try:
            stream.flush()
        except BaseException:
            pass
    _diagnostics.write(text)
    if text and not text.endswith("\n"):
        _diagnostics.write("\n")
    _diagnostics.flush()


class BartError(Exception):
    """A helper Bart refused or could not carry out."""


_channel = threading.Lock()
_in_cell = False
_activity_cell = 0
# Delay SIGINT until the exchange ends, or the next request could receive this reply.
_exchanging = None
_interrupted = False


def _on_interrupt(signum, frame):
    global _interrupted, _exchanging
    if _exchanging is not None:
        _interrupted = True
        if _exchanging == "reading":
            _exchanging = "interrupted"
            os.write(replies.fileno(), b'{"interrupt":{}}\n')
    elif _in_cell:
        _interrupted = _channel.locked()
        raise KeyboardInterrupt


signal.signal(signal.SIGINT, _on_interrupt)


def _read_line():
    global _request_failed
    if _request_failed:
        raise BartError("interpreter request channel has failed")
    line = requests.readline(MAX_REQUEST_BYTES + 1)
    if len(line) > MAX_REQUEST_BYTES or (line and not line.endswith(b"\n")):
        _request_failed = True
        raise BartError("interpreter request exceeds its byte limit or is incomplete")
    try:
        return line.decode("utf-8")
    except UnicodeDecodeError:
        _request_failed = True
        raise


def _exchange(message, *, activity_cell=None):
    global _exchanging, _interrupted
    main = threading.current_thread() is threading.main_thread()
    with _channel:
        if activity_cell is not None and (not _in_cell or activity_cell != _activity_cell):
            return {"result": None}
        if main and _interrupted:
            _interrupted = False
            raise KeyboardInterrupt
        _exchanging = "writing"
        try:
            try:
                encoded = json.dumps(message, allow_nan=False)
            except (TypeError, ValueError) as error:
                raise BartError(f"arguments are not JSON-serializable: {error}") from None
            encoded += "\n"
            replies.write(encoded)
            del encoded
            replies.flush()
            _exchanging = "reading"
            if _interrupted:
                _on_interrupt(signal.SIGINT, None)
            reply = json.loads(_read_line())
        finally:
            _exchanging = None
    if main and _interrupted:
        _interrupted = False
        raise KeyboardInterrupt
    return reply


def _activity_message(message, cell):
    reply = _exchange({"activity": message}, activity_cell=cell)
    if "error" in reply:
        raise BartError(reply["error"])
    return reply["result"]


def _activity(title, invoke, outcome=lambda value: "completed"):
    cell = _activity_cell
    ident = _activity_message({"start": {"title": title[:512]}}, cell)
    try:
        value = invoke()
    except BaseException as error:
        try:
            if ident is not None:
                _activity_message({"finish": {"id": ident, "outcome":
                    "interrupted" if isinstance(error, KeyboardInterrupt) else "failed"}}, cell)
        except (OSError, ValueError, BartError, KeyboardInterrupt):
            pass  # Preserve the original error; Rust settles outstanding rows on cell exit.
        raise
    if ident is not None:
        _activity_message({"finish": {"id": ident, "outcome": outcome(value)}}, cell)
    return value


def _call(name, /, **arguments):
    def invoke():
        reply = _exchange({"call": {"name": name, "arguments": arguments}})
        if "error" in reply:
            raise BartError(reply["error"])
        return reply["result"]
    if name in ("web_search", "mcp_batch", "media", "job", "remaining", "displayed", "run_numbers", "run_read", "run_export", "subagent_models", "subagent_list", "subagent_get"):
        return invoke()
    if name in ("run", "background"):
        argv = arguments["argv"]
        command = shlex.join(argv) if all(type(arg) is str for arg in argv) else "invalid argv"
        title = f"{'run' if name == 'run' else 'bg_run'}({command})"
    elif name == "generate":
        title = f"{arguments['kind']}_gen()"
    elif name == "mcp_call":
        title = f"mcp({arguments['server']}/{arguments['tool']})"
    elif name == "mcp_find":
        scope, query = arguments["scope"], arguments["query"]
        parts = [] if scope is None else [repr(scope)]
        if query is not None:
            parts.append(f"query={query!r}")
        title = f"mcp.find({', '.join(parts)})"
    elif name == "kill":
        title = f"bart.jobs[{arguments['job']}].kill()"
    elif name == "job_wait":
        title = f"bart.jobs[{arguments['id']}].wait()"
    elif name == "swarm":
        title = f"swarm.{arguments['op']}()"
    elif name == "subagent_create":
        method = "oneoff" if arguments["oneoff"] is not None else "create"
        title = f"subagents.{method}({arguments['name']!r})"
    elif name == "subagent_ask":
        title = f"subagent[{arguments['name']}].ask()"
    elif name == "subagent_stop":
        title = f"subagent[{arguments['name']}].stop()"
    elif name == "subagent_close":
        title = f"subagent[{arguments['name']}].close()"
    else:
        title = f"{name}()"
    def outcome(value):
        if name == "run" and (value.get("returncode") != 0 or value.get("timed_out")):
            return "failed"
        if name == "mcp_call" and value.get("error") is not None:
            return "failed"
        return "completed"
    return _activity(title, invoke, outcome)


class Text(str):
    """Text from Bart, shown as text rather than as a quoted string."""

    def __repr__(self):
        return str(self)


class _SavedPath(type(pathlib.Path())):
    reference: str


class _RunView:
    def __init__(self, cell, run, view):
        self.key = {"cell": cell, "run": run}
        self.view = view

    @classmethod
    def from_path(cls, path, view):
        _, cell, run = pathlib.Path(path).stem.split("-")
        return cls(int(cell), int(run), view)

    def export(self):
        _call("run_export", key=self.key, view=self.view)

    def open(self):
        return io.BufferedReader(_RunReader(self), buffer_size=32 * 1024)


class _RunReader(io.RawIOBase):
    def __init__(self, view):
        self._view = view
        self._offset = 0
        self._eof = False

    def readable(self):
        return True

    def seekable(self):
        return True

    def seek(self, offset, whence=io.SEEK_SET):
        if whence == io.SEEK_CUR:
            offset += self._offset
        elif whence != io.SEEK_SET:
            raise OSError("cannot seek from the end of a run view")
        if offset < 0:
            raise OSError("negative seek in run view")
        self._offset = offset
        self._eof = False
        return offset

    def tell(self):
        return self._offset

    def readinto(self, buffer):
        if not buffer or self._eof:
            return 0
        count = min(len(buffer), 512 * 1024)
        try:
            data = base64.b64decode(_call("run_read", key=self._view.key, view=self._view.view,
                                        offset=self._offset, count=count))
        except BartError as error:
            raise OSError(str(error)) from None
        buffer[:len(data)] = data
        self._offset += len(data)
        self._eof = len(data) < count
        return len(data)


class SavedStream:
    def __init__(self, path, incomplete, reference, view=None):
        self._path = _SavedPath(path)
        self._path.reference = reference
        self._view = view
        self.incomplete = incomplete
        self._reference = reference

    @property
    def path(self):
        if self._view is not None and not self._path.is_file():
            self._view.export()
        return self._path

    @path.setter
    def path(self, path):
        self._path = path
        self._view = None

    def _open(self):
        return self._path.open("rb") if self._view is None else self._view.open()

    def __repr__(self):
        return f"SavedStream(path={self._reference}, incomplete={self.incomplete!r})"


_ERROR_EDGE = 2 * 1024
_JOB_PREVIEW = (8 * 1024, 2 * 1024)
_RUN_PREVIEW = (24 * 1024, 6 * 1024)
_DIAGNOSTIC = re.compile(rb"(?im)\berror(?:\[[A-Z]\d+\])?:|^FAILED |^Traceback \(most recent call last\):")


_invalid_xml = re.compile(r"[\x00-\x08\x0b\x0c\x0e-\x1f\ud800-\udfff\ufffe\uffff]")


def _xml_text(text):
    return _invalid_xml.sub("�", text).replace("&", "&amp;").replace("<", "&lt;").replace(">", "&gt;")


def _attr(text):
    return _xml_text(text).replace('"', "&quot;").replace("\r", "&#13;").replace("\n", "&#10;").replace("\t", "&#9;")


def _frame(kind):
    if sys.stdout is _preview_stream:
        sys.stdout.flush()
        os.write(2, b"\0" + MARKER + b":" + kind + b"\0")


def _line_preview(line, index):
    if len(line) <= 8192:
        return line
    edge = 768
    row = index if index is not None else "?"
    return (f"{row}:1-{edge}|{line[:edge]}\n"
            f"{row}:{len(line) - edge + 1}-{len(line)}|{line[-edge:]}")


class Result:
    """A command result with an attributed display and complete stream accessors."""

    def __init__(self, returncode, outcome, timed_out, cleanup_error, retained_job, stdout_file, stderr_file, output_file, reference, attributes, combined_file, packed=None):
        self.returncode = returncode
        def saved(data, stream, field):
            ref = (reference.replace(".run[", f".{stream}[") if reference.startswith("bart.cells[")
                   else f"{reference}.{field}_file.path")
            view = _RunView.from_path(data["path"], stream) if packed is not None else None
            return SavedStream(**data, reference=ref, view=view)

        self.stdout_file = saved(stdout_file, "stdout", "stdout")
        self.stderr_file = saved(stderr_file, "stderr", "stderr")
        self.output_file = saved(combined_file, "combined", "output")
        self.outcome = outcome
        self.timed_out = timed_out
        self.cleanup_error = cleanup_error
        self.retained_job = retained_job
        self._output = output_file
        self._display_view = (_RunView.from_path(output_file["path"], "display")
                              if packed is not None else None)
        self._display_size = packed
        self._reference = reference
        self._attributes = attributes
        self._head = None
        self._tail = None

    def _snapshot(self):
        return self

    @staticmethod
    def _complete_text(stream, name):
        if stream.incomplete is not None:
            raise BartError(f"{name} capture is incomplete: {stream.incomplete}; inspect {stream._reference} for partial bytes")
        try:
            with stream._open() as file:
                data = file.read(64 * 1024 * 1024 + 1)
            if len(data) > 64 * 1024 * 1024:
                raise BartError(f"{name} capture exceeds 64 MiB; inspect {stream._reference}")
            return data.decode("utf-8")
        except UnicodeDecodeError:
            raise BartError(f"{name} is not UTF-8; use {stream._reference}.read_bytes() for exact bytes") from None
        except OSError as error:
            raise BartError(f"cannot read {name} capture: {_reason(error)}; inspect its saved reference") from None

    @property
    def stdout(self):
        return self._complete_text(self._snapshot().stdout_file, "stdout")

    @property
    def stderr(self):
        return self._complete_text(self._snapshot().stderr_file, "stderr")

    @property
    def output(self):
        return self._complete_text(self._snapshot().output_file, "output")

    def __repr__(self):
        return "".join(self._view_parts())

    def _kind(self):
        return "job" if self._reference.startswith("bart.jobs[") else "run"

    def _incomplete(self):
        return (self._output["completeness"] != "complete" or self.stdout_file.incomplete is not None
                or self.stderr_file.incomplete is not None or self.output_file.incomplete is not None)

    def _view_parts(self, *, error=False, display=False):
        result = self._snapshot()
        kind = result._kind()
        attrs = result._attributes
        head, tail = getattr(self, "_head", None), getattr(self, "_tail", None)
        if result._incomplete():
            attrs += ' incomplete="true"'
        try:
            with result._open_display() as file:
                size = os.fstat(file.fileno()).st_size if result._display_size is None else result._display_size
                limit, edge = ((2 * _ERROR_EDGE, _ERROR_EDGE) if error else
                               _JOB_PREVIEW if kind == "job" else _RUN_PREVIEW)
                if not error and (head is not None or tail is not None):
                    text, flags = self._slice_view(file, head, tail)
                    attrs += flags
                elif size > limit:
                    text = result._excerpt(file, size, edge)
                else:
                    text = file.read(size).decode("utf-8", errors="backslashreplace").removesuffix("\n")
                if (size <= edge and isinstance(text, str) and result.returncode == 0 and not result.timed_out
                        and attrs == result._attributes and result._reference.startswith(f"bart.cells[{_activity_cell}].run[")):
                    attrs = 'exit="0"'
        except OSError as exc:
            attrs += ' output="unavailable"'
            text = _reason(exc)
        if not text:
            yield f"<{kind} {attrs}/>"
            return
        yield f"<{kind} {attrs}>"
        if isinstance(text, str):
            yield f"\n{text}\n"
        else:
            yield "\n"
            for name, body in text:
                if display:
                    _frame(name[0].encode("ascii"))
                yield f"<{name}>\n{body}\n</{name}>\n" if body else f"<{name}/>\n"
                if display:
                    _frame(b"e")
        yield f"</{kind}>"

    def _open_display(self):
        if self._display_view is not None:
            return self._display_view.open()
        return pathlib.Path(self._output["path"]).open("rb")

    @staticmethod
    def _slice_view(file, head, tail):
        head_lines = []
        tail_lines = collections.deque(maxlen=tail) if tail is not None else None
        total = 0
        for raw in file:
            total += 1
            if head is not None and total <= head:
                head_lines.append(raw)
            if tail_lines is not None:
                tail_lines.append(raw)
        if not total:
            return "", ""

        def decode(rows, first=1):
            return "\n".join(
                _line_preview(raw.decode("utf-8", errors="backslashreplace").removesuffix("\n").removesuffix("\r"), index)
                for index, raw in enumerate(rows, first)
            )

        extra = total - len(head_lines)
        tail_part = list(tail_lines or ())[-extra:] if extra else []
        if extra == len(tail_part):
            return decode(head_lines + tail_part), ""
        if tail_part:
            last = decode(tail_part, total - len(tail_part) + 1)
            if head_lines:
                return [("head", decode(head_lines)), ("tail", last)], ""
            return last, f' tail="{len(tail_part)}"'
        if head_lines:
            return decode(head_lines), f' head="{len(head_lines)}"'
        return "", f' omitted-lines="{total}"'

    def _display(self):
        parts = self._view_parts(display=True)
        first = next(parts)
        _frame(b"j" if self._kind() == "job" else b"c")
        try:
            sys.stdout.write(first)
            if (sys.stdout is _preview_stream and not isinstance(self, Job)
                    and (self.returncode != 0 or self.timed_out or self.cleanup_error is not None
                         or self.retained_job is not None or self._incomplete())):
                _call("displayed", reference=self._reference, barrier=_barrier())
            for part in parts:
                sys.stdout.write(part)
            sys.stdout.write("\n")
        finally:
            _frame(b"e")

    def _excerpt(self, file, size, edge):
        head_raw = file.read(edge)
        decoder = codecs.getincrementaldecoder("utf-8")(errors="backslashreplace")
        head_txt = decoder.decode(head_raw)
        head_end = len(head_raw) - len(decoder.getstate()[0])
        if (nl := head_raw.rfind(b"\n", 0, head_end)) != -1 and nl + 1 >= (len(head_raw) + 1) // 2:
            head_end = nl + 1
            head_txt = head_txt[:head_txt.rfind("\n") + 1]

        tail_start = size - edge
        file.seek(tail_start)
        tail_raw = file.read(edge)
        while tail_raw and tail_raw[0] & 0xC0 == 0x80:
            tail_raw = tail_raw[1:]
            tail_start += 1
        if (nl := tail_raw.find(b"\n")) != -1 and nl + 1 <= len(tail_raw) // 2:
            tail_raw = tail_raw[nl + 1:]
            tail_start += nl + 1

        head_txt = head_txt.rstrip("\r\n")
        tail_txt = tail_raw.decode("utf-8", errors="backslashreplace").strip("\n")
        parts = [("head", head_txt)]
        if self.returncode not in (None, 0):
            file.seek(head_end)
            middle = file.read(min(tail_start - head_end, 512 * 1024))
            if match := _DIAGNOSTIC.search(middle):
                start = middle.rfind(b"\n", 0, match.start()) + 1
                start = max(start, match.start() - 256)
                end = middle.find(b"\n", match.end())
                if end == -1:
                    end = len(middle)
                end = min(end, match.end() + 768)
                while middle[start] & 0xC0 == 0x80:
                    start += 1
                decoder = codecs.getincrementaldecoder("utf-8")(errors="backslashreplace")
                parts.append(("diagnostic", decoder.decode(middle[start:end]).rstrip("\r")))
        parts.append(("tail", tail_txt))
        return parts

    def _view(self):
        return "".join(self._view_parts(error=True))

    def __bool__(self):
        code = self._snapshot().returncode
        if code is None:
            raise BartError("command has not finished; use job events rather than polling")
        return code == 0


class RunError(BartError):
    def __init__(self, result):
        self.result = result
        super().__init__("\n" + result._view())


def _argv(argv):
    if isinstance(argv, (str, bytes)) or not isinstance(argv, collections.abc.Sequence):
        raise BartError("argv must be a nonempty sequence of strings")
    items = []
    for item in argv:
        if isinstance(item, os.PathLike):
            item = os.fspath(item)
        if not isinstance(item, str):
            raise BartError("argv entries must be strings or path objects")
        items.append(item)
    return items


def _cwd(cwd):
    if cwd is None:
        return None
    path = os.fspath(cwd)
    if not isinstance(path, str) or not path or "\0" in path:
        raise BartError("cwd must be a nonempty text path without NUL")
    return path


def _run(argv, timeout, check, head, tail, input, **options):
    if not isinstance(check, bool):
        raise BartError("check must be True or False")
    if input is not None:
        if isinstance(input, str):
            input = input.encode()
        if not isinstance(input, bytes):
            raise BartError("input must be str or bytes")
        if len(input) > 4 * 1024 * 1024:
            raise BartError("input exceeds 4 MiB; pass a file instead")
        options["stdin_b64"] = base64.b64encode(input).decode("ascii")
    head = None if head is None else _count(head, "head")
    tail = None if tail is None else _count(tail, "tail")
    try:
        result = Result(**_call("run", argv=_argv(argv), timeout=timeout, **options))
    finally:
        importlib.invalidate_caches()
    result._head = head
    result._tail = tail
    if (result.timed_out or not isinstance(result.outcome, dict)
            or not ({"exit", "signal"} & result.outcome.keys())
            or (check and result.returncode != 0)):
        raise RunError(result)
    return result


def run(argv, *, check, timeout=_CONFIG["process_default_seconds"], cwd=None, env=None, head=None, tail=None, input=None):
    return _run(argv, timeout, check, head, tail, input, cwd=_cwd(cwd), env={} if env is None else dict(env))


def run_escaping(argv, *, check, timeout=_CONFIG["process_default_seconds"], cwd=None, env=None, head=None, tail=None, input=None, sandbox=True, reason=None):
    return _run(argv, timeout, check, head, tail, input, cwd=_cwd(cwd), env={} if env is None else dict(env), sandbox=sandbox, reason=reason)


class Job(Result):
    def __init__(self, id, command, launch_cell=None):
        self.id = id
        self.command = command
        self._launch_cell = launch_cell

    def _kind(self):
        return "job"

    def _saved_path(self):
        return _saved(f"job-{self.id}.log", f"bart.jobs[{self.id}]")

    def __fspath__(self):
        return os.fspath(self._saved_path())

    def _snapshot(self):
        return Result(**_call("job", id=self.id))

    def __getattr__(self, name):
        if name in ("returncode", "outcome", "stdout_file", "stderr_file", "output_file", "timed_out", "cleanup_error", "retained_job"):
            return getattr(self._snapshot(), name)
        raise AttributeError(name)

    if _CONFIG["autonomous"]:
        def wait(self, *, timeout=_CONFIG["wait_default_seconds"]):
            """Wait up to timeout seconds for this job to finish and return its Result."""
            return Result(**_call("job_wait", id=self.id, timeout=timeout))

    def kill(self):
        """Stop this job; completed effects are not rolled back."""
        result = _call("kill", job=self.id)
        if result is not None:
            _changed[result] = None
            print(f'<job id="{self.id}" state="cancel-requested">effects unknown</job>')


def _job(number):
    _saved(f"job-{number}.log", f"bart.jobs[{number}]")
    return Job(number, "")


_SAVED = pathlib.Path(_CONFIG["saved_dir"])


class _Missing(BartError, KeyError):
    __str__ = BartError.__str__


def _saved(name, label):
    path = _SavedPath(_SAVED / name)
    path.reference = label
    if not path.is_file():
        raise _Missing(f"{label} does not exist in this session")
    return path


class _Numbered(collections.abc.Mapping):
    """Saved files of one kind by number, listed from the session's directory on each use."""

    def __init__(self, label, prefix, value):
        self._label, self._prefix, self._value = label, prefix, value

    def _numbers(self):
        prefix = self._prefix
        numbers = set()
        for name in os.listdir(_SAVED):
            stem = name.split(".", 1)[0]
            tail = stem[len(prefix):]
            if stem.startswith(prefix) and tail.isascii() and tail.isdigit():
                numbers.add(int(tail))
        return sorted(numbers)

    def __getitem__(self, number):
        if type(number) is not int or number < 1:
            raise _Missing(f"{self._label}[N] takes a positive number")
        return self._value(number)

    def __contains__(self, number):
        return self.get(number) is not None

    def get(self, number, default=None):
        try:
            return self[number]
        except _Missing:
            return default

    def __iter__(self):
        return iter(self._numbers())

    def __len__(self):
        return len(self._numbers())

    def __repr__(self):
        numbers = self._numbers()
        shown = f"{numbers[0]}..{numbers[-1]}" if numbers else "none yet"
        return f"{self._label}[{shown}]"


class _Runs(_Numbered):
    def __init__(self, cell, field):
        self._cell = cell
        self._view = "display" if field == "run" else field
        self._ext = "log" if field == "run" else field
        super().__init__(f"bart.cells[{cell}].{field}", f"run-{cell}-", self._path)

    def _numbers(self):
        numbers = set(_call("run_numbers", cell=self._cell, view=self._view))
        for path in _SAVED.glob(f"{self._prefix}*.{self._ext}"):
            number = path.stem[len(self._prefix):]
            if number.isascii() and number.isdigit():
                numbers.add(int(number))
        return sorted(numbers)

    def __contains__(self, number):
        return type(number) is int and number >= 1 and number in self._numbers()

    def get(self, number, default=None):
        if type(number) is not int or number < 1:
            return default
        name = f"{self._prefix}{number}.{self._ext}"
        if (_SAVED / name).is_file():
            return _saved(name, f"{self._label}[{number}]")
        if number not in self._numbers():
            return default
        return self[number]

    def _path(self, run):
        name = f"{self._prefix}{run}.{self._ext}"
        if not (_SAVED / name).is_file():
            _RunView(self._cell, run, self._view).export()
        return _saved(name, f"{self._label}[{run}]")


class _Remaining(Text):
    def __new__(cls, text, notice):
        value = super().__new__(cls, text)
        value.notice = notice
        return value

    def __str__(self):
        text = str.__str__(self)
        if not self.notice:
            return text
        return text + ("\n" if text and not text.endswith("\n") else "") + self.notice


def _barrier():
    global _remaining_barrier
    _diagnostic()
    _remaining_barrier += 1
    os.write(2, b"\0" + MARKER + b":p\0")
    return _remaining_barrier


class Cell:
    __slots__ = ("_number",)

    def __init__(self, number):
        self._number = number

    def __repr__(self):
        return f"bart.cells[{self._number}]"

    def __eq__(self, other):
        return isinstance(other, Cell) and self._number == other._number

    def __hash__(self):
        return hash(self._number)

    def remaining(self):
        return _Remaining(**_call("remaining", cell=self._number, barrier=_barrier()))

    @property
    def code(self):
        return _saved(f"code-{self._number}.py", f"bart.cells[{self._number}].code")

    @property
    def output(self):
        return _saved(f"output-{self._number}.log", f"bart.cells[{self._number}].output")

    @property
    def status(self):
        return _saved(f"status-{self._number}.jsonl", f"bart.cells[{self._number}].status")

    @property
    def stdout(self):
        return _Runs(self._number, "stdout")

    @property
    def stderr(self):
        return _Runs(self._number, "stderr")

    @property
    def combined(self):
        return _Runs(self._number, "combined")

    @property
    def run(self):
        return _Runs(self._number, "run")


def _cell(number):
    _saved(f"output-{number}.log", f"bart.cells[{number}]")
    return Cell(number)


def _media(number):
    for path in _SAVED.glob(f"media-{number}.*"):
        return path
    raise _Missing(f"bart.media[{number}] does not exist in this session")


class _Bart:
    __slots__ = ()

    jobs = _Numbered("bart.jobs", "job-", _job)
    cells = _Numbered("bart.cells", "output-", _cell)
    media = _Numbered("bart.media", "media-", _media)
    pastes = _Numbered("bart.pastes", "paste-", lambda n: _saved(f"paste-{n}.txt", f"bart.pastes[{n}]"))
    history = _Numbered("bart.history", "history-", lambda n: _saved(f"history-{n}.json", f"bart.history[{n}]"))

    @staticmethod
    def whoami():
        """Current configured provider, model and reasoning effort; queries the host on each call."""
        return _call("whoami")


bart = _Bart()


def _background(argv, notify, env, **options):
    return Job(**_call("background", argv=_argv(argv), notify=notify,
                       env={} if env is None else dict(env), **options), launch_cell=_activity_cell)


def bg_run(argv, *, notify=None, cwd=None, env=None):
    """Start one program; outcomes arrive as events."""
    return _background(argv, notify, env, cwd=_cwd(cwd))


def bg_run_escaping(argv, *, notify=None, cwd=None, env=None, sandbox=True, reason=None):
    """bg_run with an explicit request to leave the sandbox."""
    return _background(argv, notify, env, cwd=_cwd(cwd), sandbox=sandbox, reason=reason)


run_escaping.__name__ = run_escaping.__qualname__ = "run"
bg_run_escaping.__name__ = bg_run_escaping.__qualname__ = "bg_run"


def web_search(*queries):
    """Return web resources for each query, in input order."""
    if not all(isinstance(query, str) for query in queries):
        raise BartError("web_search queries must be strings")
    return _call("web_search", queries=queries)


def _generator(kind):
    def generate(prompt, *, references=()):
        if not isinstance(prompt, str) or not prompt.strip():
            raise BartError("generation requires a prompt")
        if isinstance(references, (bytes, bytearray)):
            raise BartError("generation references must be file paths")
        if isinstance(references, (str, os.PathLike)):
            references = (references,)
        encoded = []
        remaining = MAX_MEDIA_BYTES
        for path in references:
            path = _path(path)
            try:
                with open(path, "rb") as source:
                    data = source.read(remaining + 1)
            except OSError as error:
                raise BartError(f"cannot read {path}: {_reason(error)}") from None
            remaining -= len(data)
            if remaining < 0:
                raise BartError("generation references exceed 32 MiB")
            encoded.append(base64.b64encode(data).decode("ascii"))
            del data
        result = _call("generate", kind=kind, prompt=prompt, references=encoded)
        if result["text"]:
            print(result["text"])
        return [bart.media[number] for number in result["ids"]]

    generate.__name__ = kind + "_gen"
    return generate


def _web_search_view(*queries):
    return Text("\n\n".join(web_search(*queries)))


MAX_FILE_BYTES = _CONFIG["file_bytes"]
MAX_DIFF_BYTES = _CONFIG["diff_bytes"]
MAX_SCAN_BYTES = _CONFIG["scan_bytes"]
MAX_EDITS = _CONFIG["edits"]
MAX_REPLACEMENTS = _CONFIG["replacements"]
MAX_MATCH_LINES = _CONFIG["match_lines"]
MAX_MEDIA_BYTES = _CONFIG["media_bytes"]
_CHUNK = _CONFIG["chunk_bytes"]
_changed = {}


def _path(path):
    path = os.fspath(path)
    if not isinstance(path, str) or not path:
        raise BartError("the path must be a non-empty string")
    return path


def _count(value, name):
    if isinstance(value, bool) or not isinstance(value, int) or value < 0:
        raise BartError(f"{name} must be a non-negative integer")
    return value


def _reason(error):
    return error.strerror or str(error)


def _nearby(path, error):
    if not isinstance(error, (FileNotFoundError, NotADirectoryError)):
        return ""
    parent = os.path.dirname(path) or "."
    while not os.path.isdir(parent):
        next_parent = os.path.dirname(parent) or "."
        if next_parent == parent:
            return ""
        parent = next_parent
    try:
        with os.scandir(parent) as entries:
            names = sorted(entry.name for entry in itertools.islice(entries, 25))
    except OSError:
        return ""
    names = ["".join(c if c.isprintable() else "?" for c in name) for name in names]
    shown = ", ".join(names[:24]) + (", and more" if len(names) > 24 else "")
    return f"; {parent} has: {shown}" if names else f"; {parent} is empty"


def _open_regular(path, *, missing_ok=False):
    try:
        fd = os.open(path, os.O_RDONLY | os.O_NONBLOCK | os.O_NOCTTY | os.O_CLOEXEC)
    except FileNotFoundError as error:
        if missing_ok:
            return None, error
        raise BartError(f"cannot access {path}: {_reason(error)}{_nearby(path, error)}") from None
    except OSError as error:
        raise BartError(f"cannot access {path}: {_reason(error)}{_nearby(path, error)}") from None
    info = os.fstat(fd)
    if not stat.S_ISREG(info.st_mode):
        os.close(fd)
        raise BartError(f"{path} is not a regular file")
    return os.fdopen(fd, "rb", buffering=_CHUNK), info


def _file_attr(name):
    name = "".join(c if c.isprintable() else ascii(c)[1:-1] for c in name)
    if len(name) > 64:
        return f'file-start="{_attr(name[:20])}" file-end="{_attr(name[-36:])}"'
    return f'file="{_attr(name)}"'


class _ReadText(Text):
    def __new__(cls, text, name, first, total, counted_all):
        value = super().__new__(cls, text)
        value._view = (name, first, total, counted_all)
        return value

    def __getnewargs__(self):
        return (str(self), *self._view)

    def _view_parts(self, *, preview=False):
        name, first, total, counted_all = self._view
        tag = f'<read {_file_attr(name)}'
        if not self:
            if total:
                tag += f' state="out-of-range" lines="{total}"'
            elif not counted_all:
                tag += ' limit="0"'
            yield tag + "/>"
            return
        if first != 1 or not counted_all:
            count = self.count("\n") + (not self.endswith("\n"))
            if first is None:
                tag += f' tail="{count}"'
            else:
                tag += f' lines="{first}-{first + count - 1}"'
        yield tag + ">"
        start = 0
        index = first
        while start < len(self):
            end = self.find("\n", start)
            if end < 0:
                end = len(self)
            row = self[start:end].removesuffix("\r")
            if preview:
                row = _line_preview(row, index)
            yield f"\n{row}"
            if index is not None:
                index += 1
            start = end + 1
        yield "\n</read>"

    def __repr__(self):
        return "".join(self._view_parts())

    def _display(self):
        _frame(b"r")
        try:
            for part in self._view_parts(preview=True):
                sys.stdout.write(part)
            sys.stdout.write("\n")
        finally:
            _frame(b"e")


def _range_limit_error():
    return BartError(
        f"requested text exceeds the {MAX_FILE_BYTES >> 20} MiB limit; "
        "read a smaller range with offset and limit"
    )


def _scan_limit_error(path):
    return BartError(
        f"the {MAX_SCAN_BYTES >> 20} MiB scan limit was reached before "
        f"the requested range of {path} was complete"
    )


def _read_tail_stream(file, path, offset, limit):
    data, scanned, total = bytearray(), 0, 0
    ring = collections.deque(maxlen=-offset)
    while scanned < MAX_SCAN_BYTES:
        part = file.readline(min(_CHUNK, MAX_SCAN_BYTES - scanned))
        if not part:
            counted_all = True
            break
        scanned += len(part)
        if ring and not ring[-1].endswith(b"\n"):
            ring[-1] = ring[-1] + part
        else:
            ring.append(part)
            total += 1
    else:
        counted_all = not file.peek(1)
    if not counted_all:
        raise _scan_limit_error(path)
    rows = list(ring)[:limit] if limit is not None else list(ring)
    first = max(1, total - len(ring) + 1)
    for row in rows:
        if len(data) + len(row) > MAX_FILE_BYTES:
            raise _range_limit_error()
        data.extend(row)
    return data, first, total, len(rows) == len(ring)


def _read_tail_seek(file, path, size, offset, limit):
    data, scanned, need = bytearray(), 0, -offset
    pos, newlines, target, start_byte, found = size, 0, None, 0, False
    while pos > 0 and scanned < MAX_SCAN_BYTES:
        step = min(_CHUNK, pos, MAX_SCAN_BYTES - scanned)
        pos -= step
        file.seek(pos)
        part = file.read(step)
        scanned += len(part)
        if target is None:
            target = need + (1 if part.endswith(b"\n") else 0)
        count = part.count(b"\n")
        if newlines + count >= target:
            idx = len(part)
            for _ in range(target - newlines):
                idx = part.rfind(b"\n", 0, idx)
            start_byte = pos + idx + 1
            found = True
            break
        newlines += count
    if not found:
        if pos != 0:
            raise _scan_limit_error(path)
        start_byte = 0
    file.seek(start_byte)
    remaining = size - start_byte
    if limit is None:
        if remaining > MAX_FILE_BYTES:
            raise _range_limit_error()
        while remaining > 0:
            part = file.read(min(_CHUNK, remaining))
            if not part:
                break
            remaining -= len(part)
            data.extend(part)
    else:
        taken = 0
        while taken < limit and remaining > 0:
            step = min(_CHUNK, remaining, MAX_FILE_BYTES - len(data) + 1)
            part = file.readline(step)
            if not part:
                break
            remaining -= len(part)
            if len(data) + len(part) > MAX_FILE_BYTES:
                raise _range_limit_error()
            data.extend(part)
            if part.endswith(b"\n"):
                taken += 1
    if start_byte == 0:
        return data, 1, 0, remaining == 0
    if start_byte <= MAX_SCAN_BYTES - scanned:
        file.seek(0)
        prior, left = 0, start_byte
        while left > 0:
            part = file.read(min(_CHUNK, left))
            if not part:
                break
            left -= len(part)
            prior += part.count(b"\n")
        return data, prior + 1, 0, True
    return data, None, 0, False


def _read_forward(file, path, size, offset, limit):
    first = max(1, offset)
    last = None if limit is None else first + limit - 1
    data, scanned, total, started, counted_all = bytearray(), 0, 0, False, False
    if limit == 0:
        return data, first, total, counted_all
    if first == 1 and limit is None and size > MAX_FILE_BYTES:
        raise BartError(f"{path} exceeds the {MAX_FILE_BYTES >> 20} MiB text limit; "
                        "read a smaller range with offset and limit")
    while scanned < MAX_SCAN_BYTES:
        chunked = last is None and total + 1 >= first
        step = min(_CHUNK, MAX_SCAN_BYTES - scanned)
        part = file.read(step) if chunked else file.readline(step)
        if not part:
            counted_all = True
            break
        scanned += len(part)
        if first <= total + 1 and (last is None or total < last):
            if len(data) + len(part) > MAX_FILE_BYTES:
                raise _range_limit_error()
            data.extend(part)
        total += part.count(b"\n")
        started = not part.endswith(b"\n")
        if last is not None and total >= last:
            counted_all = not file.peek(1)
            break
    else:
        counted_all = not file.peek(1)
    if counted_all and started:
        total += 1
    if not counted_all and (last is None or total < last):
        raise _scan_limit_error(path)
    return data, first, total, counted_all


def read(path, offset=1, limit=None):
    """Return complete requested UTF-8 text; bare views stream a bounded preview."""
    if isinstance(path, Job):
        path = path._saved_path()
    name = getattr(path, "reference", None)
    path = _path(path)
    if name is None:
        name = path
    if isinstance(offset, bool) or not isinstance(offset, int):
        raise BartError("offset must be an integer")
    limit = None if limit is None else _count(limit, "limit")
    try:
        file, info = _open_regular(path, missing_ok=True)
        if file is None:
            nearby = _nearby(path, info).removeprefix("; ")
            tag = f'<read {_file_attr(name)} state="missing"'
            print(f"{tag}>{nearby}</read>" if nearby else f"{tag}/>")
            return None
        with file:
            prefix = file.peek(4096)[:4096]
            media_header = (
                prefix.startswith((b"%PDF-", b"GIF87a", b"GIF89a", b"\x89PNG", b"\xff\xd8\xff",
                                   b"ID3\x02", b"ID3\x03", b"ID3\x04", b"fLaC", b"OggS\x00"))
                or prefix[:4] == b"RIFF" and prefix[8:12] in (b"WAVE", b"WEBP", b"AVI ")
                or (
                    len(prefix) >= 12
                    and prefix[4:8] == b"ftyp"
                    and 16 <= int.from_bytes(prefix[:4], "big") <= 4096
                )
            )
            ppm = bool(re.match(rb"P6\s+\d+\s+\d+\s+255\s", prefix))
            binary = media_header or b"\0" in prefix
            if not binary:
                try:
                    prefix.decode("utf-8")
                except UnicodeDecodeError as error:
                    binary = error.reason != "unexpected end of data"
            ranged = offset != 1 or limit is not None
            if ranged and (ppm or media_header):
                raise BartError(f"{path} is binary; line ranges require text")
            if (binary or ppm) and not ranged:
                data = file.read(MAX_MEDIA_BYTES + 1)
                if len(data) > MAX_MEDIA_BYTES:
                    raise BartError(f"{path} exceeds the media size limit")
                return _ReadMedia(path, _ppm_png(data) if ppm else data)
            if offset < 0:
                if info.st_size == 0 and not file.peek(1):
                    data, first, total, counted_all = bytearray(), 1, 0, True
                elif limit == 0:
                    data, first, total, counted_all = bytearray(), 1, 0, False
                elif info.st_size == 0:
                    data, first, total, counted_all = _read_tail_stream(file, path, offset, limit)
                else:
                    data, first, total, counted_all = _read_tail_seek(file, path, info.st_size, offset, limit)
            else:
                data, first, total, counted_all = _read_forward(file, path, info.st_size, offset, limit)
    except OSError as error:
        raise BartError(f"cannot read {name}: {_reason(error)}") from None
    if b"\0" in data:
        raise BartError(f"{name} contains NUL bytes; read expects UTF-8 text")
    try:
        text = data.decode("utf-8")
    except UnicodeDecodeError:
        raise BartError(f"{name} is not valid UTF-8 text") from None
    return _ReadText(text, name, first, total, counted_all)


def _identity(info):
    return (info.st_dev, info.st_ino, info.st_size, info.st_mtime_ns, info.st_ctime_ns,
            info.st_mode, info.st_nlink)


class _Target:

    def __init__(self, path, create):
        self.path = path
        self.data = None
        try:
            self.existing = os.stat(path)
        except FileNotFoundError:
            if os.path.islink(path):
                raise BartError(f"{path} is a symlink to a missing file") from None
            if not create:
                raise BartError(f"{path} does not exist") from None
            self.existing = None
            parent, name = os.path.split(path)
            if name in ("", ".", ".."):
                raise BartError(f"{path} is not a file path") from None
            _make_dirs(parent or ".", path)
        except OSError as error:
            raise BartError(f"cannot access {path}: {_reason(error)}") from None
        else:
            if not stat.S_ISREG(self.existing.st_mode):
                raise BartError(f"{path} is not a regular file")
            parent, name = os.path.split(os.path.realpath(path))
        self.name = name
        try:
            self.dir = os.open(parent or ".", os.O_RDONLY | os.O_DIRECTORY | os.O_CLOEXEC)
        except OSError as error:
            raise BartError(f"cannot access {path}: {_reason(error)}") from None

    def __enter__(self):
        self.fd = None
        try:
            if self.existing is not None:
                # Resolve the writable descriptor before reading the source. On
                # overlayfs, opening for write copies up a lower-layer file and
                # changes ctime even though its contents are unchanged.
                self.fd = os.open(self.name, os.O_RDWR | os.O_NONBLOCK | os.O_NOFOLLOW |
                                  os.O_NOCTTY | os.O_CLOEXEC, dir_fd=self.dir)
                info = os.fstat(self.fd)
                before, after = _identity(self.existing), _identity(info)
                if before[:4] + before[5:] != after[:4] + after[5:]:
                    raise OSError(0, "the file changed while opening it")
                self.existing = info
            return self
        except OSError as error:
            if self.fd is not None:
                os.close(self.fd)
            os.close(self.dir)
            raise BartError(f"cannot open {self.path} for writing: {_reason(error)}") from None

    def __exit__(self, *_):
        if self.fd is not None:
            os.close(self.fd)
        os.close(self.dir)

    def _unchanged(self, info):
        if _identity(info) != _identity(self.existing):
            raise OSError(0, "the file changed since it was resolved")

    def read(self):
        try:
            fd = os.open(self.name, os.O_RDONLY | os.O_NONBLOCK | os.O_NOFOLLOW | os.O_NOCTTY | os.O_CLOEXEC,
                         dir_fd=self.dir)
            with os.fdopen(fd, "rb") as file:
                info = os.fstat(fd)
                if not stat.S_ISREG(info.st_mode):
                    raise OSError(0, "not a regular file")
                self._unchanged(info)
                data = file.read(MAX_FILE_BYTES + 1)
                if len(data) > MAX_FILE_BYTES:
                    raise OSError(0, f"larger than the {MAX_FILE_BYTES >> 20} MiB edit limit")
                self._unchanged(os.fstat(fd))
                self.data = data
                return data
        except OSError as error:
            raise BartError(f"cannot read {self.path}: {_reason(error)}") from None

    def commit(self, data, change):
        flags = os.O_WRONLY | os.O_NONBLOCK | os.O_NOFOLLOW | os.O_NOCTTY | os.O_CLOEXEC
        if self.existing is None:
            flags |= os.O_CREAT | os.O_EXCL
        started = False
        _track_file(self.path)
        try:
            if self.existing is not None:
                self._unchanged(os.stat(self.name, dir_fd=self.dir, follow_symlinks=False))
                fd = os.dup(self.fd)
            else:
                fd = os.open(self.name, flags, 0o666, dir_fd=self.dir)
            with os.fdopen(fd, "wb") as file:
                if self.existing is not None:
                    self._unchanged(os.fstat(fd))
                    if self.data is not None and os.pread(fd, len(self.data) + 1, 0) != self.data:
                        raise OSError(0, "the file changed since it was resolved")
                started = True
                file.truncate()
                file.write(data)
        except FileExistsError:
            raise BartError(f"cannot write {self.path}: the file was created meanwhile") from None
        except OSError as error:
            partial = "; the file may now be incomplete, so inspect it before retrying" if started else ""
            raise BartError(f"cannot write {self.path}: {_reason(error)}{partial}") from None
        _changed[f"{change} {self.path}"] = None


def _make_dirs(parent, path):
    try:
        os.makedirs(parent, exist_ok=True)
    except OSError as error:
        raise BartError(f"cannot create the directories of {path}: {_reason(error)}") from None


def _uses_crlf(text):
    breaks = text.count("\n")
    return breaks > 0 and text.count("\r\n") == breaks


def _with_line_endings(text, crlf):
    return text.replace("\r\n", "\n").replace("\n", "\r\n") if crlf else text


def _with_final_newline(before, after, newline):
    wanted = before.endswith(b"\n") if before else bool(after)
    if wanted:
        return after + newline if after and not after.endswith("\n") else after
    while after.endswith("\n"):
        after = after[:-2] if after.endswith("\r\n") else after[:-1]
    return after


def _too_large(path):
    return BartError(f"the result for {path} would exceed {MAX_FILE_BYTES >> 20} MiB, the most Bart writes")


def _decode(data, path):
    try:
        return data.decode("utf-8")
    except UnicodeDecodeError:
        raise BartError(f"{path} is not UTF-8 text") from None


_file_originals = {}
_writable_files = weakref.WeakKeyDictionary()
_original_bytes = 0
_tracking_full = False
_diffs = True
_MAX_TRACKED_FILES = 256
_PROJECT = os.path.realpath(os.getcwd())
# Temporary files outside the project are scratch work, not changes to review.
_SCRATCH = tuple({os.path.realpath(root) for root in (os.environ.get("TMPDIR"), "/tmp", "/var/tmp") if root})


def _within(path, root):
    return path == root or path.startswith(root.rstrip(os.sep) + os.sep)


def _file_snapshot(path, limit):
    try:
        fd = os.open(path, os.O_RDONLY | os.O_NONBLOCK | os.O_CLOEXEC)
        with io.open(fd, "rb") as file:
            info = os.fstat(file.fileno())
            if not stat.S_ISREG(info.st_mode):
                return None
            fingerprint = _identity(info)
            if info.st_size > limit:
                return fingerprint, None
            data = file.read(limit + 1)
            return fingerprint, data if len(data) <= limit else None
    except FileNotFoundError:
        return None, b""
    except (OSError, ValueError):
        return None


def _track_file(path):
    global _original_bytes, _tracking_full
    if not _in_cell or not _diffs or isinstance(path, int):
        return
    try:
        path = os.path.realpath(os.fsdecode(os.fspath(path)))
        if path in _file_originals:
            return
        if not _within(path, _PROJECT) and any(_within(path, root) for root in _SCRATCH):
            return
        if len(_file_originals) >= _MAX_TRACKED_FILES:
            _tracking_full = True
            return
        snapshot = _file_snapshot(path, MAX_DIFF_BYTES - _original_bytes)
        if snapshot is not None:
            _file_originals[path] = snapshot
            _original_bytes += len(snapshot[1]) if snapshot[1] is not None else 0
    except (OSError, TypeError, ValueError):
        pass


def _open_tracked(original):
    @functools.wraps(original)
    def opened(*args, **kwargs):
        file = args[0] if args else kwargs.get("file", kwargs.get("self"))
        mode = args[1] if len(args) > 1 else kwargs.get("mode", "r")
        writable = isinstance(mode, str) and any(flag in mode for flag in "wax+")
        tracked = writable and not isinstance(file, int) and kwargs.get("opener") is None
        if tracked:
            _track_file(file)
        result = original(*args, **kwargs)
        if tracked:
            try:
                if len(_writable_files) < _MAX_TRACKED_FILES:
                    _writable_files[result] = os.path.realpath(os.fsdecode(os.fspath(file)))
            except (TypeError, ValueError, OSError):
                pass
        return result
    return opened


def _paths_tracked(original, *names):
    @functools.wraps(original)
    def changed(*args, **kwargs):
        if all(kwargs.get(name) is None for name in ("dir_fd", "src_dir_fd", "dst_dir_fd")):
            for index, name in enumerate(names):
                _track_file(args[index] if index < len(args) else kwargs.get(name))
        return original(*args, **kwargs)
    return changed


def _finish_file_diffs():
    used = _original_bytes
    try:
        for path, (identity, before) in _file_originals.items():
            shown = os.path.relpath(path, _PROJECT)
            if shown.split(os.sep)[0] == os.pardir:
                shown = path
            path_bytes = len(shown.encode())
            after = _file_snapshot(path, max(0, MAX_DIFF_BYTES - used - path_bytes))
            if after is None:
                continue
            current, data = after
            if before is not None and data is not None and before == data:
                continue
            if (before is None or data is None) and identity == current:
                continue
            summary = None
            if before is None or data is None:
                summary = "File changed; contents exceed the cell diff budget."
            elif b"\0" in before or b"\0" in data:
                summary = "Binary file changed; text diff not shown."
            else:
                try:
                    old, new = before.decode("utf-8"), data.decode("utf-8")
                except UnicodeDecodeError:
                    summary = "Binary file changed; text diff not shown."
            if summary is not None:
                _exchange({"diffsummary": {"path": shown, "summary": summary}})
            else:
                _exchange({"diff": {"path": shown, "before": old, "after": new}})
            used += path_bytes + (len(data) if data is not None else 0)
        if _tracking_full:
            _exchange({"diffsummary": {"path": "Python file changes", "summary": "Additional paths omitted: cell tracking limit reached."}})
    finally:
        _file_originals.clear()


builtins.open = _open_tracked(builtins.open)
io.open = _open_tracked(io.open)
pathlib.Path.open = _open_tracked(pathlib.Path.open)
for _name, _paths in (
    ("rename", ("src", "dst")),
    ("replace", ("src", "dst")),
    ("unlink", ("path",)),
    ("remove", ("path",)),
):
    _original = getattr(os, _name)
    _wrapped = _paths_tracked(_original, *_paths)
    for _support in (os.supports_dir_fd, os.supports_fd, os.supports_follow_symlinks):
        if _original in _support:
            _support.add(_wrapped)
    setattr(os, _name, _wrapped)
pathlib.Path.rename = _paths_tracked(pathlib.Path.rename, "self", "target")
pathlib.Path.replace = _paths_tracked(pathlib.Path.replace, "self", "target")
pathlib.Path.unlink = _paths_tracked(pathlib.Path.unlink, "self")


def write(path, content):
    """Creates or replaces a file, creating missing directories."""
    path = _path(path)
    if not isinstance(content, str):
        raise BartError("content must be a string")
    if len(content) > MAX_FILE_BYTES:
        raise _too_large(path)
    with _Target(path, create=True) as target:
        before = target.read() if target.existing is not None else None
        try:
            crlf = before is not None and _uses_crlf(before.decode("utf-8"))
        except UnicodeDecodeError:
            crlf = False
        data = _with_final_newline(before, _with_line_endings(content, crlf), "\r\n" if crlf else "\n").encode()
        if len(data) > MAX_FILE_BYTES:
            raise _too_large(path)
        target.commit(data, "wrote")


def _edit_entry(entry):
    if isinstance(entry, dict):
        if not {"old", "new"} <= entry.keys() or entry.keys() - {"old", "new", "replace_all", "within"}:
            raise BartError("Use edit(path, [{\"old\": old, \"new\": new}]); entries may also have replace_all and within. No changes from this edit call")
        return entry["old"], entry["new"], entry.get("replace_all", False), entry.get("within")
    if isinstance(entry, (list, tuple)) and len(entry) in (2, 3):
        return entry[0], entry[1], False, entry[2] if len(entry) == 3 else None
    raise BartError("Use edit(path, [(old, new), ...]) with (old, new), (old, new, within) or dictionaries with old and new. No changes from this edit call")


def _valid(old, new, replace_all, within):
    if not isinstance(old, str) or not isinstance(new, str):
        raise BartError("Call edit with strings for old and new. No changes from this edit call")
    if not old:
        raise BartError("Call edit with non-empty old text. No changes from this edit call")
    if not isinstance(replace_all, bool):
        raise BartError("Call edit with replace_all=True or False. No changes from this edit call")
    if within is not None:
        if (not isinstance(within, (list, tuple)) or len(within) != 2
                or any(isinstance(n, bool) or not isinstance(n, int) for n in within)
                or not 1 <= within[0] <= within[1]):
            raise BartError("Call edit with within=(start, end), a 1-based inclusive range with start <= end. No changes from this edit call")
        within = (within[0], within[1])
    return [old, new, replace_all, within]


def _matches(text, old, every, start=0, end=None):
    end = len(text) if end is None else end
    step = len(old) if every else 1
    at = text.find(old, start, end)
    while at != -1:
        yield at
        at = text.find(old, at + step, end)


def _line_range(text, first, last):
    begin = 0 if first == 1 else None
    line, at = 1, text.find("\n")
    while at != -1:
        if line == last:
            return (len(text) if begin is None else begin), at + 1
        line += 1
        if line == first:
            begin = at + 1
        at = text.find("\n", at + 1)
    return (len(text) if begin is None else begin), len(text)


def _edit_mismatch(items, index, path, reason):
    batch = f" #{index + 1}" if len(items) > 1 else ""
    within = items[index][3]
    scope = f" lines {within[0]}–{within[1]}" if within else ""
    return BartError(f"edit{batch} {path}{scope} unchanged. {reason}")


def _ambiguous(text, old, found, begin, end, within):
    count = len(found)
    if count > MAX_REPLACEMENTS:
        count = sum(1 for _ in _matches(text, old, False, begin, end))
    lines = [text.count("\n", 0, at) + 1 for at in found[:MAX_MATCH_LINES]]
    labels = ("first", "second", "third", "fourth")
    if count > len(labels) or len(set(lines)) != count:
        where = ", ".join(map(str, lines))
        if count > len(lines):
            return f"{count} matches; first {len(lines)} at lines {where}; include unique context"
        return f"{count} matches at lines {where}; include unique context"
    span = old.removesuffix("\n").count("\n")
    choices = ["Choose one:"]
    for label, n in zip(labels, lines):
        if n == lines[-1]:
            label += " (last)"
        choices.append(f"{label}: within=({n},{n + span})")
    if all(b - a >= len(old) for a, b in itertools.pairwise(found)):
        scope = f", within=({within[0]},{within[1]})" if within else ""
        choices.append(f"all: replace_all=True{scope}")
    return "\n".join(choices)


def _closest_line_hint(text, old, begin, end):
    probe = next((line.strip() for line in old.split("\n") if line.strip()), "")
    if not probe:
        return ""
    import difflib
    base_line = text.count("\n", 0, begin) + 1
    best_ratio, best_no, best_line = 0.6, 0, ""
    for offset, line in enumerate(text[begin:end].split("\n", 5000)[:5000]):
        line = line.removesuffix("\r")
        stripped = line.strip()
        if not stripped:
            continue
        ratio = difflib.SequenceMatcher(None, probe, stripped).ratio()
        if ratio > best_ratio:
            best_ratio, best_no, best_line = ratio, base_line + offset, line
    if not best_no:
        return ""
    if len(best_line) > 120:
        return f"; closest line {best_no} starts with {best_line[:120]!r}"
    return f"; closest line {best_no}: {best_line!r}"


def edit(path, old=None, new=None, replace_all=None, within=None, *, edits=None):
    """Replaces exact text in one file: `old` with `new`, or each `(old, new)`, `(old, new, within)`
    or `{"old", "new", "replace_all", "within"}` in `edits`, all matched against the original file.
    If any edit does not match, the file is left unchanged. The file is rewritten in place, so a
    failed write can leave it partly written."""
    path = _path(path)
    if edits is None and isinstance(old, (list, tuple)) and new is None:
        edits, old = old, None
    if edits is None:
        if old is None or new is None:
            raise BartError("Use edit(path, old, new) or edit(path, [(old, new), ...]). No changes from this edit call")
        items = [(old, new, bool(replace_all) if replace_all is not None else False, within)]
        if replace_all is not None and not isinstance(replace_all, bool):
            raise BartError("Call edit with replace_all=True or False. No changes from this edit call")
    else:
        if old is not None or new is not None or replace_all is not None or within is not None:
            raise BartError("Call edit(path, [(old, new), ...]) with old, new, replace_all and within inside each entry, not at the top level. No changes from this edit call")
        if not isinstance(edits, (list, tuple)):
            raise BartError("Call edit(path, [(old, new), ...]). No changes from this edit call")
        items = [_edit_entry(entry) for entry in edits]
    if not 1 <= len(items) <= MAX_EDITS:
        raise BartError(f"Call edit with 1–{MAX_EDITS} entries. No changes from this edit call")
    items = [_valid(*item) for item in items]
    with _Target(path, create=False) as target:
        text = _decode(target.read(), path)
        crlf = _uses_crlf(text)
        if sum(len(item[0]) + len(item[1]) for item in items) * (2 if crlf else 1) > MAX_FILE_BYTES:
            raise _too_large(path)
        for item in items:
            item[0], item[1] = _with_line_endings(item[0], crlf), _with_line_endings(item[1], crlf)
        regions, size = [], len(text)
        for index, (old, new, every, within) in enumerate(items):
            begin, end = _line_range(text, *within) if within else (0, len(text))
            found = list(itertools.islice(_matches(text, old, every, begin, end), MAX_REPLACEMENTS + 1))
            if not found:
                hint = _closest_line_hint(text, old, begin, end)
                raise _edit_mismatch(items, index, path, f"No match{hint}")
            if not every and len(found) > 1:
                hint = _ambiguous(text, old, found, begin, end, within)
                raise _edit_mismatch(items, index, path, hint)
            regions.extend((at, at + len(old), index) for at in found)
            if len(regions) > MAX_REPLACEMENTS:
                raise BartError(f"Call edit with at most {MAX_REPLACEMENTS} replacements. No changes from this edit call")
            size += len(found) * (len(new) - len(old))
        if size > MAX_FILE_BYTES:
            raise _too_large(path)
        regions.sort()
        for (_, end, a), (begin, _, b) in zip(regions, regions[1:]):
            if end > begin:
                raise BartError(f"edits #{min(a, b) + 1} and #{max(a, b) + 1} overlap in {path}; combine them into one replacement in edit(path, [...]). No changes from this edit call")
        if all(item[0] == item[1] for item in items):
            return
        parts, previous = [], 0
        for begin, end, index in regions:
            parts += (text[previous:begin], items[index][1])
            previous = end
        parts.append(text[previous:])
        data = _with_final_newline(text.encode(), "".join(parts), "\r\n" if crlf else "\n").encode()
        if len(data) > MAX_FILE_BYTES:
            raise _too_large(path)
        target.commit(data, "edited")


class _ImageBuffer(io.BytesIO):
    def write(self, data):
        if self.tell() + len(data) > MAX_MEDIA_BYTES:
            raise BartError(f"the image is larger than {MAX_MEDIA_BYTES >> 20} MiB")
        return super().write(data)


def _show_image(image):
    with _ImageBuffer() as data:
        image.save(data, format="PNG")
        name = getattr(image, "filename", None) or f"bart.cells[{_activity_cell}] image"
        _ReadMedia(os.fsdecode(name), data.getvalue())._display()


def _is_image(value):
    return isinstance(value, getattr(sys.modules.get("PIL.Image"), "Image", ()))


def _ppm_png(data):
    if len(data) > MAX_MEDIA_BYTES:
        raise BartError("the image is larger than 32 MiB")
    # Stop at the separator after 255. The next pixel can itself start with whitespace or '#'.
    header = re.match(rb"P6\s+([0-9]{1,5})\s+([0-9]{1,5})\s+255(?:\r\n|[ \t\r\n])", data)
    if header is None:
        raise BartError("expected a binary P6 PPM with a plain header and max value 255")
    width, height = map(int, header.groups())
    if not (0 < width <= 16384 and 0 < height <= 16384):
        raise BartError("PPM dimensions must be between 1 and 16384")
    pixels = memoryview(data)[header.end():]
    stride = width * 3
    if len(pixels) != stride * height:
        raise BartError("PPM raster size does not match its dimensions")
    import struct
    import zlib
    def chunk(kind, payload):
        return struct.pack(">I", len(payload)) + kind + payload + struct.pack(">I", zlib.crc32(payload, zlib.crc32(kind)))
    scanlines = b"".join(b"\0" + pixels[i:i + stride] for i in range(0, len(pixels), stride))
    png = (b"\x89PNG\r\n\x1a\n" + chunk(b"IHDR", struct.pack(">IIBBBBB", width, height, 8, 2, 0, 0, 0))
           + chunk(b"IDAT", zlib.compress(scanlines, 1)) + chunk(b"IEND", b""))
    if len(png) > MAX_MEDIA_BYTES:
        raise BartError("the converted image is larger than 32 MiB")
    return png


class _ReadMedia(os.PathLike):
    def __init__(self, path, data):
        self.path = path
        self.data = data

    def __fspath__(self):
        return self.path

    def _label(self):
        saved = pathlib.Path(self.path)
        match = re.fullmatch(r"media-([0-9]+)", saved.stem)
        return f"bart.media[{match[1]}]" if saved.parent == _SAVED and match else self.path

    def __repr__(self):
        return f'<media {_file_attr(self._label())} bytes="{len(self.data)}">call read(image) bare to view</media>'

    def _display(self):
        _call("media", label=self._label(), data=base64.b64encode(self.data).decode("ascii"))


class Mcp:
    """Call a configured MCP tool and return its structured result, or its text."""

    @staticmethod
    def _target(target, arguments):
        if not isinstance(target, str):
            raise BartError("expected an MCP target string: server/tool")
        server, _, tool = str.partition(target, "/")
        if not server or not tool:
            raise BartError("expected an MCP target: server/tool")
        if not isinstance(arguments, dict):
            raise BartError("MCP arguments must be a dictionary; call not sent")
        return server, tool, arguments

    def __call__(self, target, arguments, /):
        server, tool, arguments = self._target(target, arguments)
        return self._invoke(server, tool, arguments, inline_media=False)

    @staticmethod
    def _format_view(target, parts, index=None):
        slot = "" if index is None else f' index="{index}"'
        body = "\n".join(filter(None, parts))
        return Text(f'<mcp target="{_attr(target)}"{slot}>\n{body}\n</mcp>')

    @staticmethod
    def _json_view(value):
        return Text(json.dumps(value, ensure_ascii=False, separators=(",", ":")))

    def _invoke(self, server, tool, arguments, *, inline_media):
        result = _call("mcp_call", server=server, tool=tool, arguments=arguments, inline_media=inline_media)
        _changed[f"called MCP tool {server}/{tool}"] = None
        notes = result["notes"]
        if notes:
            _diagnostic(self._format_view(f"{server}/{tool}", notes))
        if "error" in result:
            raise BartError(result["error"])
        return result["value"]

    def _view(self, target, arguments, /):
        server, tool, arguments = self._target(target, arguments)
        return self._json_view(self._invoke(server, tool, arguments, inline_media=True))

    def batch(self, entries, /):
        return self._batch(entries, inline_media=False)

    def _batch_view(self, entries, /):
        return self._json_view(self._batch(entries, inline_media=True))

    def _batch(self, entries, *, inline_media):
        if not isinstance(entries, list) or any(
            not isinstance(entry, (list, tuple)) or len(entry) != 2 or not isinstance(entry[0], str)
            for entry in entries
        ):
            raise BartError("MCP batch expects a list of (target, arguments) pairs; no calls sent")
        rows = [None] * len(entries)
        pending = []
        for index, (target, arguments) in enumerate(entries):
            try:
                server, tool, arguments = self._target(target, arguments)
                target.encode()
                json.dumps(arguments, allow_nan=False, ensure_ascii=False).encode()
            except (BartError, TypeError, ValueError, OverflowError, RecursionError) as error:
                rows[index] = {"target": target, "status": "not_sent", "error": str(error)}
                continue
            pending.append({"index": index, "server": server, "tool": tool, "arguments": arguments})
        if pending:
            reply = _call("mcp_batch", calls=pending, inline_media=inline_media)
            for request, row in zip(pending, reply, strict=True):
                index = request["index"]
                if notes := row.pop("notes", None):
                    _diagnostic(self._format_view(row["target"], notes, index))
                if row["status"] != "not_sent":
                    _changed[f"called MCP tool {row['target']}"] = None
                rows[index] = row
        return rows

    def find(self, scope=None, *, query=None):
        for name, value in (("scope", scope), ("query", query)):
            if value is None:
                continue
            if not isinstance(value, str):
                raise BartError(f"mcp.find {name} must be a string or None")
            try:
                str.encode(value)
            except UnicodeEncodeError:
                raise BartError(f"mcp.find {name} must be valid UTF-8") from None
        print(_call("mcp_find", scope=scope, query=query))


_inventory_json_dumps = json.dumps
_INVENTORY_LIMIT = 128
_recent_names = collections.OrderedDict()


def _safe_namespace_inventory():
    try:
        return _namespace_inventory()
    except BaseException:
        _recent_names.clear()
        return {"unavailable": "namespace inspection failed"}


def _inventory_entry(name, value, kind):
    entry = {"name": name, "kind": "object"}
    if any(kind is item for item in (type(None), bool, int, float, str)):
        entry["kind"] = kind.__name__
        if kind is str:
            entry["size"] = len(value)
    elif any(kind is item for item in (list, tuple, dict, set, frozenset, bytes)):
        entry.update(kind=kind.__name__, size=len(value))
    elif kind is types.FunctionType:
        code = value.__code__
        entry.update(kind="function", parameters=list(code.co_varnames[:min(32, code.co_argcount + code.co_kwonlyargcount)]),
                     source=code.co_filename, line=code.co_firstlineno,
                     positional_only=code.co_posonlyargcount, keyword_only=code.co_kwonlyargcount,
                     varargs=bool(code.co_flags & 4), kwargs=bool(code.co_flags & 8))
    elif kind is types.ModuleType:
        entry["kind"] = "module"
    elif kind is pathlib.PosixPath or kind is pathlib.WindowsPath:
        entry["kind"] = "path"
    return entry


def _remember_names(tree):
    for node in ast.walk(tree):
        if isinstance(node, ast.Name):
            name = node.id
        elif isinstance(node, (ast.FunctionDef, ast.AsyncFunctionDef, ast.ClassDef)):
            name = node.name
        else:
            continue
        if len(name) > 200 or name.startswith("__") or name in bart_builtins:
            continue
        _recent_names[name] = None
        _recent_names.move_to_end(name)


def _namespace_inventory():
    recent = {}
    other = []
    low = []
    count = 0
    for name, value in reversed(namespace.items()):
        if type(name) is not str or name.startswith("__") or name in bart_builtins:
            continue
        count += 1
        if len(name) > 200:
            continue
        kind = type(value)
        if name in _recent_names and kind is not types.ModuleType:
            recent[name] = value
        else:
            bucket = low if len(name) == 1 or kind is types.ModuleType else other
            if len(bucket) < _INVENTORY_LIMIT:
                bucket.append((name, value))

    live = (name for name in reversed(_recent_names) if name in recent)
    ranked = [(name, recent[name]) for name in itertools.islice(live, _INVENTORY_LIMIT)]
    _recent_names.clear()
    _recent_names.update((name, None) for name, _ in reversed(ranked))

    entries = []
    used = 0
    for name, value in ranked + other + low:
        entry = _inventory_entry(name, value, type(value))
        size = len(_inventory_json_dumps(entry, ensure_ascii=True))
        if used + size > 12000:
            continue
        used += size
        entries.append(entry)
        if len(entries) == _INVENTORY_LIMIT:
            break
    return {"bindings": entries, "omitted": count - len(entries), "scope": "all eligible globals"}


def _observe_file(function):
    @functools.wraps(function)
    def observed(path, *args, **kwargs):
        return _activity(f"{function.__name__}({_path(path)!r})",
                         lambda: function(path, *args, **kwargs))
    return observed


read, write, edit = map(_observe_file, (read, write, edit))

bart_builtins = dict(bart=bart, run=run, RunError=RunError, bg_run=bg_run, read=read, write=write, edit=edit, mcp=Mcp(),
                     Text=Text, Result=Result, SavedStream=SavedStream, BartError=BartError, Job=Job, Cell=Cell, Edit=dict)
# Trailing double underscores prevent class-name mangling of the injected hook.
_DISPLAY_HOOK = "__bart_display__"
_VIEW_CALLABLE_HOOK = "__bart_view_callable__"
_PRINT_OR_DISPLAY_HOOK = "__bart_print_or_display__"
_PRINT_CALLABLE_HOOK = "__bart_print_callable__"
_DISPLAYED = object()


def _view_callable(function):
    if function is web_search:
        return _web_search_view
    mcp = bart_builtins["mcp"]
    if function is mcp:
        return mcp._view
    if isinstance(function, types.MethodType) and function.__self__ is mcp and function.__func__ is Mcp.batch:
        return mcp._batch_view
    return function


def _is_auto_display(function):
    mcp = bart_builtins["mcp"]
    if function is read or function is run or function is run_escaping or function is mcp:
        return True
    if (web_search := helpers.get("web_search")) is not None and function is web_search:
        return True
    if isinstance(function, types.MethodType):
        if function.__self__ is mcp and function.__func__ is Mcp.batch:
            return True
        if isinstance(function.__self__, Cell) and function.__func__ is Cell.remaining:
            return True
    return False


def _print_callable(outer, inner):
    if outer is not builtins.print or not _is_auto_display(inner):
        return inner
    view = _view_callable(inner)

    def preview(*args, **kwargs):
        _display_value(view(*args, **kwargs))
        return _DISPLAYED

    return preview


def _print_or_display(outer, value):
    if value is not _DISPLAYED:
        outer(value)


def _displayable(value):
    return isinstance(value, (_ReadText, _ReadMedia, Result)) and (
        not isinstance(value, Job) or value._launch_cell != _activity_cell
    )


def _display_value(value):
    if _displayable(value):
        value._display()
    elif isinstance(value, Text):
        print(repr(value))


class _ExpressionDisplay(ast.NodeTransformer):
    @staticmethod
    def view_expression(value, *, display=False):
        if (
            isinstance(value, ast.Call)
            and isinstance(value.func, ast.Name)
            and value.func.id == "print"
            and len(value.args) == 1
            and not value.keywords
            and isinstance(value.args[0], ast.Call)
            and not any(
                isinstance(n, (ast.NamedExpr, ast.Yield, ast.YieldFrom, ast.Await))
                for n in ast.walk(value.args[0])
            )
        ):
            inner = value.args[0]
            inner.func = ast.copy_location(ast.Call(
                func=ast.Name(id=_PRINT_CALLABLE_HOOK, ctx=ast.Load()),
                args=[value.func, inner.func], keywords=[]), inner.func)
            return ast.copy_location(ast.Call(
                func=ast.Name(id=_PRINT_OR_DISPLAY_HOOK, ctx=ast.Load()),
                args=[value.func, inner], keywords=[]), value)
        # Select the view before a bare call so MCP can return plain values elsewhere.
        if isinstance(value, ast.Call):
            value.func = ast.copy_location(ast.Call(
                func=ast.Name(id=_VIEW_CALLABLE_HOOK, ctx=ast.Load()),
                args=[value.func], keywords=[]), value.func)
        if display:
            return ast.copy_location(ast.Call(
                func=ast.Name(id=_DISPLAY_HOOK, ctx=ast.Load()),
                args=[value], keywords=[]), value)
        return value

    def visit_Expr(self, node):
        if isinstance(node.value, ast.Constant):
            return node
        node = self.generic_visit(node)
        node.value = self.view_expression(node.value, display=True)
        return node


helpers = dict(vars(builtins), **bart_builtins)
helpers["Path"] = pathlib.Path
helpers.update({
    _DISPLAY_HOOK: _display_value,
    _VIEW_CALLABLE_HOOK: _view_callable,
    _PRINT_OR_DISPLAY_HOOK: _print_or_display,
    _PRINT_CALLABLE_HOOK: _print_callable,
})
namespace = {"__name__": "__main__", "__builtins__": helpers, "collections": collections,
             "importlib": importlib, "json": json,
             "math": math, "os": os, "pathlib": pathlib, "re": re, "shutil": shutil, "sys": sys, "time": time}


def restore():
    """Removes globals that shadow a helper, and says which."""
    names = (
        bart_builtins.keys()
        | {_DISPLAY_HOOK, _VIEW_CALLABLE_HOOK, _PRINT_OR_DISPLAY_HOOK, _PRINT_CALLABLE_HOOK}
        | set(_enabled)
    )
    if rebound := sorted(names & namespace.keys()):
        for name in rebound:
            del namespace[name]
        _diagnostic(f'\n<cell id="{_activity_cell}" restored_builtins="{_attr(" ".join(rebound))}">Use other names to keep your bindings across cells.</cell>')


class _CellStackSummary(traceback.StackSummary):
    def __init__(self, frames, filename, source):
        super().__init__(frames)
        self.filename = filename
        self.source = source

    def format_frame_summary(self, frame, **kwargs):
        if (frame.filename != self.filename or any(
                getattr(frame, field, None) is None
                for field in ("colno", "end_colno", "end_lineno"))):
            return super().format_frame_summary(frame, **kwargs)
        position = types.SimpleNamespace(
            lineno=frame.lineno, end_lineno=frame.end_lineno,
            col_offset=frame.colno, end_col_offset=frame.end_colno)
        try:
            segment = ast.get_source_segment(self.source, position, padded=True)
        except (IndexError, ValueError):
            segment = None
        if segment is None:
            return super().format_frame_summary(frame, **kwargs)
        lines = textwrap.dedent(segment).lstrip().split("\n")
        if len(lines) > 6:
            lines = [f"{frame.lineno + i}|{lines[i]}" for i in (*range(3), *range(len(lines) - 3, len(lines)))]
        header = super().format_frame_summary(traceback.FrameSummary(
            frame.filename, frame.lineno, frame.name, lookup_line=False, line=""), **kwargs)
        return header + textwrap.indent("\n".join(lines), "    ") + "\n"


def execute_cell(code, diffs, cell_number):
    filename = f"bart.cells[{cell_number}].code"
    global _in_cell, _interrupted, _original_bytes, _tracking_full, _diffs, _activity_cell
    try:
        # Discover packages installed since the last cell, including newly
        # created user-site directories, without executing .pth startup files.
        importlib.invalidate_caches()
        _interrupted = False
        _changed.clear()
        _original_bytes = 0
        _tracking_full = False
        _file_originals.clear()
        _in_cell = True
        _activity_cell = cell_number
        _diffs = diffs
        if _diffs:
            for file, path in list(_writable_files.items()):
                if file.closed:
                    del _writable_files[file]
                else:
                    _track_file(path)
        with warnings.catch_warnings():
            warnings.filterwarnings("ignore", ".*invalid escape sequence", SyntaxWarning)
            tree = compile(code, filename, "exec", ast.PyCF_ONLY_AST)
        compile(tree, filename, "exec")
        try:
            _remember_names(tree)
        except Exception:
            _recent_names.clear()
        last = tree.body.pop() if tree.body and isinstance(tree.body[-1], ast.Expr) else None
        tree = ast.fix_missing_locations(_ExpressionDisplay().visit(tree))
        exec(compile(tree, filename, "exec"), namespace)
        if last is not None:
            expression = ast.fix_missing_locations(ast.Expression(_ExpressionDisplay.view_expression(last.value)))
            value = eval(compile(expression, filename, "eval"), namespace)
            if _is_image(value):
                _show_image(value)
            elif _displayable(value):
                value._display()
            elif value is not None and not isinstance(value, Job):
                print(repr(value))
        if _interrupted:
            raise KeyboardInterrupt
        return False
    except BaseException as failure:
        # Virtual cell filenames have no filesystem source. Cache only while
        # extracting the report (which eagerly looks up lines), not across cells.
        # Python source uses universal newlines, not str.splitlines(): form feed
        # and Unicode separators inside comments must not shift line numbers.
        source = code.replace("\r\n", "\n").replace("\r", "\n")
        previous = linecache.cache.get(filename)
        linecache.cache[filename] = (
            len(code), None, [line + "\n" for line in source.split("\n")], filename)
        try:
            report = traceback.TracebackException.from_exception(failure)
        finally:
            if previous is None:
                linecache.cache.pop(filename, None)
            else:
                linecache.cache[filename] = previous
        pending = [report]
        attributed = False
        while pending:
            current = pending.pop()
            current.stack = _CellStackSummary(
                [f for f in current.stack if f.filename != "<bart-harness>"], filename, source)
            attributed |= (any(frame.filename == filename for frame in current.stack)
                           or getattr(current, "filename", None) == filename)
            pending.extend(e for e in (current.__cause__, current.__context__) if e is not None)
            pending.extend(getattr(current, "exceptions", None) or [])
        if isinstance(failure, BartError) and not isinstance(failure, RunError):
            ref = ""
            if (len(report.stack) == 1 and report.stack[0].filename == filename
                    and report.stack[0].name == "<module>"
                    and report.__cause__ is None and report.__context__ is None):
                ref = f' ref="{filename}:{report.stack[0].lineno}"'
                body = "".join(report.format_exception_only())
            else:
                body = "".join(report.format())
            text = f"<error{ref}>{_xml_text(body.rstrip())}</error>"
        else:
            text = "".join(report.format())
        if (sys.version_info < (3, 12) and isinstance(failure, NameError)
                and failure.name in sys.stdlib_module_names):
            text = f"{text.rstrip()}. Did you forget to import '{failure.name}'?\n"
        if isinstance(failure, ModuleNotFoundError) and failure.name:
            text += f'<python executable="{_attr(sys.executable)}" version="{_attr(sys.version.split()[0])}"/>\n'
        if not attributed:
            _diagnostic(f'<cell id="{cell_number}" state="failed"/>')
        _diagnostic(text)
        if type(failure) is RunError:
            _call("displayed", reference=failure.result._reference, barrier=_barrier())
        return True
    finally:
        _in_cell = False
        try:
            if _diffs:
                _finish_file_diffs()
        except (OSError, ValueError, BartError):
            pass


_optional_helpers = {helper.__name__: helper for helper in (web_search, _generator("image"), _generator("audio"), _generator("video"))}
if _CONFIG["delegating_session"] or _CONFIG["subagent"]:
    def _swarm_page(after, limit, kind):
        if type(after) is not kind or (kind is int and not 0 <= after <= (1 << 63) - 1):
            raise BartError("invalid swarm cursor")
        if type(limit) is not int or not 0 <= limit <= 255:
            raise BartError("swarm page limit must be between 0 and 255")
        return dict(after=after, limit=limit)

    def _swarm_label(value):
        if not isinstance(value, str) or not value.strip():
            raise BartError("expected a nonempty string")
        return value

    def _swarm_id(value, *, required=False):
        if value is None and not required:
            return None
        if type(value) is not int or not 1 <= value <= (1 << 63) - 1:
            raise BartError("message must be a positive integer")
        return value

    class _Board:
        def _request(self, op, **kwargs):
            return _call("swarm", op=op, **kwargs)

        @property
        def me(self):
            return self._request("identity")

        @property
        def objective(self):
            return self._request("objective")

        def topics(self, *, after="", limit=50):
            return self._request("topics", **_swarm_page(after, limit, str))

        def owners(self, topic, *, after="", limit=50):
            return self._request("owners", topic=_swarm_label(topic), **_swarm_page(after, limit, str))

        def find(self, query="", *, after="", limit=50):
            if not isinstance(query, str):
                raise BartError("query must be a string")
            return self._request("find", query=query, **_swarm_page(after, limit, str))

        def read(self, *, after=0, limit=50, topic=None, thread=None):
            if topic is not None:
                _swarm_label(topic)
            return self._request("read", topic=topic, thread=_swarm_id(thread), **_swarm_page(after, limit, int))

        def pins(self, *, after=0, limit=50, topic=None):
            if topic is not None:
                _swarm_label(topic)
            return self._request("read", topic=topic, pinned=True, **_swarm_page(after, limit, int))

        def pin(self, message):
            self._request("pin", message=_swarm_id(message, required=True), pinned=True)

        def unpin(self, message):
            self._request("pin", message=_swarm_id(message, required=True), pinned=False)

        def post(self, text, *, topic=None, reply_to=None):
            if topic is not None:
                _swarm_label(topic)
            return self._request("post", text=_swarm_label(text), to=[], topic=topic, reply_to=_swarm_id(reply_to), queue=False, urgent=False)

        def _submit(self, text, to, topic, urgent):
            if type(urgent) is not bool:
                raise BartError("urgent must be a bool")
            if topic is not None:
                _swarm_label(topic)
            if to is None:
                if topic is None:
                    raise BartError("submit requires to= or topic=")
                if urgent:
                    raise BartError("urgent requires to=")
                recipients = []
            elif isinstance(to, str):
                recipients = [_swarm_label(to)]
            elif isinstance(to, (list, tuple)) and to:
                recipients = [_swarm_label(n) for n in to]
            else:
                raise BartError("to must be a name or nonempty sequence of names")
            return self._request("post", text=_swarm_label(text), to=recipients, topic=topic, queue=to is None, urgent=urgent)

        def submit(self, text, *, to=None, topic=None):
            return self._submit(text, to, topic, False)

if _CONFIG["subagent"]:
    _optional_helpers["swarm"] = _Board()

if _CONFIG["delegating_session"]:
    class Subagent:
        def __init__(self, data):
            self.name = data["name"]
            self._generation = data["generation"]
            self.role = data["role"]
            self.provider = data["provider"]
            self.model = data["model"]
            self.effort = data["effort"]

        def _current(self):
            data = _call("subagent_get", name=self.name)
            return data if data and data["generation"] == self._generation else {}

        @property
        def task(self):
            return self._current().get("task")

        @property
        def status(self):
            return self._current().get("status", "killed")

        @property
        def queued(self):
            return self._current().get("queued", 0)

        @property
        def jobs_running(self):
            return self._current().get("jobs_running", 0)

        def ask(self, prompt):
            if not isinstance(prompt, str) or not prompt.strip():
                raise BartError("subagent prompt must be a non-empty string")
            return _call("subagent_ask", name=self.name, generation=self._generation, prompt=prompt)

        def stop(self):
            _call("subagent_stop", name=self.name, generation=self._generation, task=None)
            return self

        def close(self):
            _call("subagent_close", name=self.name, generation=self._generation)
            return self

        def __repr__(self):
            return (f"Subagent(name={self.name!r}, provider={self.provider!r}, model={self.model!r}, "
                    f"effort={self.effort!r}, task={self.task!r})")


    def _addresses(agents):
        if not all(isinstance(a, Subagent) for a in agents):
            raise BartError("expected subagent handles")
        return [(a.name, a._generation) for a in agents]

    class _MainBoard(_Board):
        @_Board.objective.setter
        def objective(self, text):
            if text is None:
                raise BartError("Use swarm.finish(reason) to close an idle objective, or submit the next step if work remains.")
            self._request("set_objective", text=_swarm_label(text))

        def yield_turn(self):
            _call("swarm_yield")

        def finish(self, reason):
            return self._request("finish", reason=_swarm_label(reason))

        def submit(self, text, *, to=None, topic=None, urgent=False):
            return self._submit(text, to, topic, urgent)

        def tasks(self, *, after=0, limit=50, pending=False, message=None):
            if type(pending) is not bool:
                raise BartError("pending must be a bool")
            return self._request("tasks", pending=pending, message=_swarm_id(message), **_swarm_page(after, limit, int))

        def add(self, *agents, topic=None):
            if topic is not None:
                _swarm_label(topic)
            self._request("add", members=_addresses(agents), topic=topic)

        def remove(self, *agents, topic=None):
            if topic is not None:
                _swarm_label(topic)
            self._request("remove", members=_addresses(agents), topic=topic)

    _optional_helpers["swarm"] = _MainBoard()

    class Subagents:
        def models(self, query=""):
            if not isinstance(query, str):
                raise BartError("models query must be a string")
            return _call("subagent_models", query=query)

        def create(self, name, *, role=None, provider=None, model=None, effort=None):
            return self._create(name, role, provider, model, effort, None)

        def oneoff(self, name, prompt, *, provider=None, model=None, effort=None):
            if not isinstance(prompt, str) or not prompt.strip():
                raise BartError("subagent oneoff requires a non-empty prompt")
            return self._create(name, None, provider, model, effort, prompt)

        def _create(self, name, role, provider, model, effort, oneoff):
            if not isinstance(name, str) or not name.strip():
                raise BartError("subagent name must be a non-empty string")
            if role is not None and not isinstance(role, str):
                raise BartError("subagent role must be a string or None")
            route = dict(provider=provider, model=model, effort=effort)
            for key, value in route.items():
                if value is not None and (not isinstance(value, str) or not value.strip()):
                    raise BartError(f"subagent {key} must be a non-empty string or None")
            return Subagent(_call("subagent_create", name=name, role=role, route=route, oneoff=oneoff))

        def list(self, *, after=None, limit=50):
            if after is not None and not isinstance(after, str):
                raise BartError("after must be a name or None")
            if type(limit) is not int or not 0 <= limit <= sys.maxsize:
                raise BartError("limit must be a nonnegative list length")
            return [Subagent(entry) for entry in _call("subagent_list", after=after, limit=limit)]

        def get(self, name):
            if not isinstance(name, str) or not name.strip():
                raise BartError("subagent name must be a non-empty string")
            data = _call("subagent_get", name=name)
            return None if data is None else Subagent(data)

    _optional_helpers["subagents"] = Subagents()

_enabled = []

while line := _read_line():
    try:
        request = json.loads(line)["run"]
        helpers["run"], helpers["bg_run"] = (run_escaping, bg_run_escaping) if request["escape"] else (run, bg_run)
        if _enabled != request["helpers"]:
            for name in _enabled:
                helpers.pop(name, None)
            _enabled = request["helpers"]
            for name in _enabled:
                namespace.pop(name, None)
                helpers[name] = _optional_helpers[name]
        failed = execute_cell(request["code"], request["diffs"], request["cell"])
    except KeyboardInterrupt:
        _diagnostic(f'<cell id="{request["cell"]}" state="interrupted"/>')
        failed = True
    restore()
    _diagnostic()
    with _channel:
        os.write(2, b"\n" + MARKER + b"\n")
        replies.write(_inventory_json_dumps({"done": {"failed": failed, "changed": list(_changed), "inventory": _safe_namespace_inventory()}}) + "\n")
        replies.flush()
