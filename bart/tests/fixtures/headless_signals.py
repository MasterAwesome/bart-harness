import json
import os
import pathlib
import select
import signal
import subprocess
import sys
import tempfile


def expect(child, event):
    ready, _, _ = select.select([child.stdout], [], [], 5)
    assert ready, f"waiting for {event}"
    line = child.stdout.readline()
    assert line and json.loads(line)["type"] == event, line


def check(termination, ignore_hangup=False):
    with tempfile.TemporaryDirectory(prefix="bart-signals-") as root:
        root = pathlib.Path(root)
        config = root / "config/bart"
        config.mkdir(parents=True)
        (config / "providers.json").write_text(
            '{"local":{"protocol":"chat","url":"http://127.0.0.1:1/v1","key":false}}'
        )
        (config / "settings.json").write_text('{"models":{"local":{"fixture":{"context_window":100000}}}}')
        env = dict(
            os.environ, HOME=str(root), XDG_CONFIG_HOME=str(config.parent), XDG_STATE_HOME=str(root / "state")
        )
        signal.signal(termination, signal.SIG_DFL)
        if ignore_hangup:
            signal.signal(signal.SIGHUP, signal.SIG_IGN)
        child = subprocess.Popen(
            [sys.argv[1], "--provider", "local", "--model", "fixture", "--json"],
            cwd=root,
            env=env,
            stdin=subprocess.PIPE,
            stdout=subprocess.PIPE,
        )
        try:
            expect(child, "session")
            if ignore_hangup:
                child.send_signal(signal.SIGHUP)
                child.stdin.write(b'{"type":"user"}\n')
                child.stdin.flush()
                expect(child, "request_rejected")
            child.stdin.write(b"partial next line")
            child.stdin.flush()
            child.send_signal(termination)
            status = child.wait(timeout=3)
            assert status == 128 + termination, (termination, status)
        finally:
            if child.poll() is None:
                child.kill()
                child.wait()


if sys.argv[2] == "ignored":
    check(signal.SIGTERM, ignore_hangup=True)
else:
    for sig in (signal.SIGINT, signal.SIGTERM, signal.SIGHUP):
        check(sig)
