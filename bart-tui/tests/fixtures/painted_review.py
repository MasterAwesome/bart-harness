import hashlib
import http.server
import json
import os
import pathlib
import pty
import re
import select
import fcntl
import termios
import struct
import signal
import subprocess
import sys
import tempfile
import threading
import time

binary = pathlib.Path(sys.argv[1]).resolve()
with tempfile.TemporaryDirectory(prefix="bart-painted-review-") as temporary:
    root = pathlib.Path(temporary).resolve()
    cwd = root / "project"
    config = root / "config/bart"
    cwd.mkdir()
    config.mkdir(parents=True)
    marker = cwd / "approved"
    request_cell = threading.Event()
    naming = threading.Event()
    release_name = threading.Event()
    requests = []
    cells = [
        'n = 40; write("approved", str(n))',
        'n += 1; write("step", str(n))',
        'write("final", str(n + 1))',
    ]

    def approval():
        settings = json.loads((config / 'settings.json').read_text())
        return settings.get('permissions', {}).get('approval', {}).get('mode')

    class Server(http.server.BaseHTTPRequestHandler):
        def log_message(self, *args):
            pass

        def do_POST(self):
            request = json.loads(self.rfile.read(int(self.headers["Content-Length"])))
            messages = request['messages']
            prompts = [m['content'] for m in messages if m.get('role') == 'user']
            if request.get('tools'):
                requests.append(prompts)
            step = sum(m.get('role') == 'tool' for m in messages)
            if not request.get('tools'):
                assert prompts[0] == 'run the tool' and not step
                naming.set()
                assert release_name.wait(15)
                delta, reason = {'content': '{"name":"tool-run"}'}, 'stop'
            elif prompts[-1] == 'continue':
                delta, reason = {'content': 'FOLLOW_UP_FINISHED'}, 'stop'
            elif step >= len(cells):
                delta, reason = {'content': 'APPROVAL_FINISHED'}, 'stop'
            else:
                assert request_cell.wait(15)
                delta = {'tool_calls': [{'index': 0, 'id': f'cell-{step}', 'type': 'function',
                         'function': {'name': 'python', 'arguments': json.dumps({'code': cells[step]})}}]}
                reason = 'tool_calls'
            body = ''.join('data: ' + json.dumps({'choices': [{'index': 0, 'delta': d, **extra}]}) + '\n\n'
                           for d, extra in [(delta, {}), ({}, {'finish_reason': reason})]) + 'data: [DONE]\n\n'
            self.send_response(200)
            self.send_header('Content-Type', 'text/event-stream')
            self.end_headers()
            self.wfile.write(body.encode())

    server = http.server.ThreadingHTTPServer(('127.0.0.1', 0), Server)
    (config / 'providers.json').write_text(json.dumps({'fixture': {'protocol': 'chat',
        'url': f'http://127.0.0.1:{server.server_port}/v1', 'key': False}}))
    (config / 'settings.json').write_text(json.dumps({'models': {'fixture': {'fixture': {'context_window': 100000}}}}))
    project = cwd.name + '-' + hashlib.sha256(str(cwd).encode()).hexdigest()[:8]
    victim = root / 'state/bart/sessions' / project / '1-victim'
    victim.mkdir(parents=True)
    entries = [
        {'event': 'session', 'data': {'version': 1, 'cwd': str(cwd), 'provider': 'fixture',
         'model': 'fixture', 'effort': None, 'project': ''}, 'time_ms': 1},
        {'event': 'messages', 'data': [{'role': 'user', 'content': 'DELETE_TARGET'}], 'time_ms': 2},
    ]
    (victim / 'session.jsonl').write_text(''.join(json.dumps(e) + '\n' for e in entries))
    old = victim.parent / '2-active'
    old.mkdir()
    entries[1]['data'][0]['content'] = 'CURRENT_DELETE_TARGET'
    (old / 'session.jsonl').write_text(''.join(json.dumps(e) + '\n' for e in entries))
    pid, master = pty.fork()
    if pid == 0:
        os.chdir(cwd)
        os.environ.pop('NO_COLOR', None)
        os.environ.update(HOME=str(root), XDG_CONFIG_HOME=str(root / 'config'),
                          XDG_STATE_HOME=str(root / 'state'), TERM='xterm-256color', COLORTERM='truecolor')
        os.execv(binary, [str(binary), '--provider', 'fixture', '--model', 'fixture', '--approval', 'none', '--session', old.name])
    threading.Thread(target=server.serve_forever, daemon=True).start()
    output = b''

    def pump():
        global output
        if select.select([master], [], [], .02)[0]:
            try:
                part = os.read(master, 65536)
            except OSError as error:
                raise AssertionError(output.decode(errors='replace')) from error
            output += part

    def until(predicate, label):
        deadline = time.monotonic() + 15
        while time.monotonic() < deadline:
            pump()
            if predicate():
                return
        raise AssertionError(label + '\n' + output.decode(errors='replace'))

    def shown(text):
        until(lambda: re.sub(rb'\s', b'', text.encode()) in re.sub(rb'\s|\x1b\[[0-?]*[ -/]*[@-~]', b'', output), text)

    def key(text):
        data = memoryview(text.encode())
        while data:
            data = data[os.write(master, data):]

    def command(text):
        key(text + '\r')

    def resize(width, height):
        fcntl.ioctl(master, termios.TIOCSWINSZ, struct.pack('HHHH', height, width, 0, 0))

    def resize_with_queued_action(width, height, action='\r'):
        global output
        os.kill(pid, signal.SIGSTOP)
        stopped, status = os.waitpid(pid, os.WUNTRACED)
        assert stopped == pid and os.WIFSTOPPED(status)
        output = b''
        resize(width, height)
        key(action)
        os.kill(pid, signal.SIGCONT)

    try:
        resize(100, 30)
        shown('ready')
        shown('CURRENT_DELETE_TARGET')
        output = b''
        command('/delete')
        shown('[current session]')
        key(old.name + '\r')
        shown('fresh session')
        key('\x1b')
        output = b''
        shown('[current session]')
        assert set(victim.parent.iterdir()) == {old, victim}

        invalid = config / 'mcp.json'
        invalid.write_text('{')
        key('\r')
        shown('fresh session')
        key('\r')
        shown('invalid JSON')
        assert set(victim.parent.iterdir()) == {old, victim}, 'failed replacement changed sessions'
        invalid.unlink()
        output = b''
        key('\r')
        shown('fresh session')
        key('\r')
        until(lambda: not old.exists(), 'confirmed current session deletion')
        fresh, = set(victim.parent.iterdir()) - {victim}
        assert (fresh / 'session.jsonl').is_file() and victim.exists()
        shown('ready')
        output = b''
        command('/delete')
        shown('DELETE_TARGET')
        key('DELETE_TARGET\r')
        shown('permanently deleted')
        output = b''
        key('\x1b[I')
        shown('Enter delete')
        resize_with_queued_action(80, 29)
        shown('Enter delete')
        assert victim.exists(), 'stale delete acted'
        key('\r')
        until(lambda: not victim.exists(), 'delete after repaint')
        key('\x1b[D')
        shown('ready')
        output = b''
        key('run ')
        key('\x1b[200~' + 'x' * (2 * 1024 * 1024 + 1) + '\x1b[201~')
        shown('paste refused')
        key('\x1b]11;rgb:11/')
        key('11/11\x1b\\')
        key('\x1b]10;rgb:ab/c')
        command('the tool')
        command('/settings')
        shown('Diffs')
        until(lambda: b'38;2;' in output, 'truecolor reply')
        key('\x1b[C')
        until(lambda: approval() == 'manual', 'enable approvals during a request')
        output = b''
        key('\x1b')
        shown('❯')
        key('/sett')
        shown('/sett')
        request_cell.set()
        shown('approval required')
        key('ings\r')
        shown('Diffs')
        assert not marker.exists()
        output = b''
        key('\x1b')
        shown('approval required')
        output = b''
        key('\x1b[I')
        shown('a approve')
        resize_with_queued_action(90, 28, 'a')
        shown('a approve')
        assert not marker.exists(), 'stale approval acted'
        output = b''
        key('a')
        until(marker.exists, 'approval after repaint')
        shown('step')
        assert not (cwd / 'step').exists()
        output = b''
        command('\x1b[200~/settings\x1b[201~')
        shown('Diffs')
        key('\x1b[D')
        until(lambda: (cwd / 'final').exists(), 'release pending and subsequent cells')
        assert approval() == 'none'
        assert (cwd / 'step').read_text() == '41\n'
        assert (cwd / 'final').read_text() == '42\n'
        output = b''
        key('\x1b')
        shown('APPROVAL_FINISHED')
        shown('ready')
        until(naming.is_set, 'title request')
        output = b''
        command('continue')
        shown('FOLLOW_UP_FINISHED')
        release_name.set()
        until(lambda: 'tool-run' in (fresh / 'session.jsonl').read_text(), 'automatic title')
        command('/rename fixture title')
        until(lambda: 'fixture title' in (fresh / 'session.jsonl').read_text(), 'saved title')
        assert requests == [['run the tool']] * (len(cells) + 1) + [['run the tool', 'continue']], requests
        output = b''
        command('/settings')
        for tool in ('Web search', 'Image generation', 'Audio generation', 'Video generation'):
            shown(f'{tool} [off] configure')
        shown('Capabilities [▸ Expand]')
        shown('Assumed: images, functions')
        command('capabilities')
        shown('Capabilities [▾ Collapse]')
        shown('Image input [auto (on)]')
        shown('Audio input [auto (off)]')
        key('\x1b')
        shown('ready')
        output = b''
        key('界\x1b[200~unfinished paste')
        shown('界')
    finally:
        release_name.set()
        request_cell.set()
        os.kill(pid, signal.SIGCONT)
        os.kill(pid, signal.SIGTERM)
        deadline = time.monotonic() + 15
        while not (status := os.waitpid(pid, os.WNOHANG))[0]:
            if time.monotonic() > deadline:
                os.kill(pid, signal.SIGKILL)
                status = os.waitpid(pid, 0)
                break
            if select.select([master], [], [], .02)[0]:
                try:
                    os.read(master, 65536)
                except OSError:
                    time.sleep(.02)
        os.close(master)
        server.shutdown()
        server.server_close()

    assert os.waitstatus_to_exitcode(status[1]) == 143, 'partial paste blocked shutdown'
