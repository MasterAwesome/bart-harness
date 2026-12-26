import fcntl
import pathlib
import re
import shlex
import struct
import subprocess
import sys
import tempfile
import termios
import threading
import time

from chat import provider, seed

temporary = tempfile.TemporaryDirectory(prefix='bart-owned-terminal-')
base = pathlib.Path(temporary.name).resolve()
cwd = base / 'project'
cwd.mkdir()
release = threading.Event()
started = threading.Event()


def reply(request):
    if request['messages'][-1]['content'] == 'OWNED_USER':
        yield {'content': '\n\n'.join(f'COMMIT_{i:03} ' + 'word ' * 14 for i in range(50))}
        return
    body = '\n\n'.join(f'LIVE_{i:03} ' + 'word ' * 14 for i in range(30))
    body = body.replace('LIVE_028', '| ' + 'header' * 100 + ' | value |\n| --- | --- |\n| item | done |\n\n---\n\nLIVE_028')
    yield {'content': body + '\n\nUnicode: 界 é 🙂\n\n'}
    started.set()
    assert release.wait(60)
    yield {'content': 'LIVE_DONE'}


server = provider(base, reply)
threading.Thread(target=server.serve_forever, daemon=True).start()
sock = str(base / 'tmux.sock')
binary = pathlib.Path(sys.argv[1]).resolve()
sid = seed(binary, base, 'OWNED_USER').name


def tm(*args):
    return subprocess.check_output(['tmux', '-f', '/dev/null', '-S', sock, *map(str, args)], text=True)


def key(*keys):
    tm('send-keys', '-t', 'probe:0.0', *keys)


def capture(*flags):
    return tm('capture-pane', '-p', '-t', 'probe:0.0', *flags)


def until(pred):
    end = time.monotonic() + 10
    while time.monotonic() < end:
        text = capture()
        if pred(text):
            return text
        time.sleep(.03)
    raise AssertionError(text)


def safe_main():
    text = capture('-a', '-S', '-10000')
    assert 'SHELL_OK' in text and not any(x in text for x in ['DRAFT_SENTINEL', 'COMMIT_', 'LIVE_']), text


def resize(width, height):
    tm('resize-window', '-t', 'probe:0', '-x', width, '-y', height)
    time.sleep(.35)
    tty = tm('display-message', '-p', '-t', 'probe:0.0', '#{pane_tty}').strip()
    deadline = time.monotonic() + 3
    with open(tty, 'rb', buffering=0) as f:
        while True:
            size = struct.unpack('HHHH', fcntl.ioctl(f, termios.TIOCGWINSZ, b'\0' * 8))
            if size[:2] == (height, width):
                break
            assert time.monotonic() < deadline, size
            time.sleep(.03)
    text = capture('-S', '-10000')
    safe_main()
    assert 'DRAFT' in text or width == 12, text
    return text


bart = shlex.join(['env', f'HOME={base}', f'XDG_CONFIG_HOME={base}/config', f'XDG_STATE_HOME={base}/state',
                   'COLORTERM=', 'TERM=xterm-256color', str(binary), '--session', sid])
cmd = f'echo SHELL_OK; {bart}; echo EXIT_SENTINEL; read unused'
try:
    tm('new-session', '-d', '-s', 'probe', '-x', 100, '-y', 30, '-c', cwd,
       'bash --noprofile --norc -c ' + shlex.quote(cmd))
    until(lambda s: 'ready' in s and 'COMMIT_049' in s)
    safe_main()
    key('-l', 'go')
    key('Enter')
    assert started.wait(8)
    live = until(lambda s: 'LIVE_028' in s)
    rules = [line.strip() for line in live.splitlines() if set(line.strip()) == {'─'}]
    assert len(rules) == 4 and rules.count('─' * 100) == 3, live
    key('-l', 'DRAFT_SENTINEL')
    until(lambda s: 'DRAFT_SENTINEL' in s)
    key('PPage')
    until(lambda s: 'history' in s)
    safe_main()
    for size in [(160, 40), (70, 30), (80, 24), (44, 20), (24, 14), (100, 30), (100, 18), (100, 30), (12, 12), (100, 30)]:
        resize(*size)
    key('C-End')
    until(lambda s: 'LIVE_028' in s and 'DRAFT_SENTINEL' in s)
    key('C-o')
    until(lambda s: 'No details yet' in s)
    safe_main()
    key('Escape')
    until(lambda s: 'DRAFT_SENTINEL' in s)
    release.set()
    until(lambda s: 'LIVE_DONE' in s and 'ready' in s)
    for size in [(160, 40), (100, 30), (80, 24), (44, 20), (24, 14), (12, 12), (100, 30)]:
        idle = resize(*size)
        assert 'ready' in idle, idle
    seen = set()
    for _ in range(25):
        seen.update(re.findall(r'COMMIT_\d{3}', capture('-S', '-10000')))
        key('PPage')
        time.sleep(.03)
    expected = {f'COMMIT_{i:03}' for i in range(50)}
    assert seen == expected, sorted(expected - seen)
    key('C-End')
    until(lambda s: 'LIVE_DONE' in s)
    key('C-u')
    key('-l', '/settings')
    key('Enter')
    until(lambda s: 'Reasoning text' in s)
    safe_main()
    key('Escape')
    until(lambda s: 'ready' in s)
    key('C-c', 'C-c')
    final = until(lambda s: 'EXIT_SENTINEL' in s)
    assert 'SHELL_OK' in final and 'DRAFT_SENTINEL' not in final and 'COMMIT_' not in final, final
    assert 'bart --resume' not in final and 'To resume' not in final, final
    assert f'$ bart --session {sid}' in final, final
finally:
    release.set()
    server.shutdown()
    server.server_close()
    subprocess.run(['tmux', '-S', sock, 'kill-server'], capture_output=True)
