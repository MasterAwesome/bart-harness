import errno
import json
import os
import pathlib
import socket
import subprocess
import sys
import tempfile
import time

for request in [b'{"Unknown":{}}\n', b"x" * 4097]:
    with tempfile.TemporaryDirectory(prefix="bart-protocol-") as directory:
        root = pathlib.Path(directory)
        listener = socket.socket(socket.AF_UNIX)
        listener.bind(str(root / "control"))
        listener.listen(1)
        listener.settimeout(5)
        child = subprocess.Popen(
            [sys.argv[1], "--bart-process-supervisor", "bash", "-c", "sleep 30 & echo $! > pid; wait"],
            cwd=root,
            env=dict(os.environ, BART_SUPERVISOR_SOCKET=str(root / "control"), BART_SUPERVISOR_ADOPT="1"),
            stdin=subprocess.DEVNULL,
            stdout=subprocess.DEVNULL,
            stderr=subprocess.DEVNULL,
        )
        stream, _ = listener.accept()
        stream.settimeout(7)
        reader = stream.makefile("rb")
        try:
            stream.sendall(b'{"Start":{"exit_on_exec":false}}\n')
            assert json.loads(reader.readline()) == {"Started": {}}
            deadline = time.monotonic() + 5
            while not (root / "pid").exists() or not (root / "pid").read_text().strip():
                assert time.monotonic() < deadline, "target did not start"
                time.sleep(0.01)
            pid = int((root / "pid").read_text())
            stream.sendall(request)
            event = json.loads(reader.readline())
            assert "Failed" in event, event
            assert child.wait(timeout=7) == 1
            state = subprocess.run(
                ["ps", "-o", "stat=", "-p", str(pid)], check=False, capture_output=True, text=True
            ).stdout.strip()[:1]
            assert state in ["", "Z"], f"protocol error left descendant {pid} alive"
        finally:
            try:
                stream.shutdown(socket.SHUT_WR)
            except OSError as error:
                if error.errno != errno.ENOTCONN:
                    raise
            reader.close()
            stream.close()
            listener.close()
            child.wait(timeout=7)
