import os
import pathlib
import shlex
import signal
import subprocess
import sys
import tempfile
import threading
import time

from chat import provider, python_call

binary = sys.argv[1]
owned = tempfile.TemporaryDirectory(prefix='bart-terminal-signals-')
ROOT = pathlib.Path(owned.name)
base = ROOT / 'fixture'
cwd = base / 'project'
cwd.mkdir(parents=True)
marker = f'bart-fixture-job-{os.getpid()}-'


def reply(request):
    if any(m.get('role') == 'tool' for m in request['messages']):
        yield {'content': 'JOB_STARTED'}
    else:
        yield python_call('job', f'bg_run(["bash","-c","exec -a {marker} sleep 300"])')


server = provider(base, reply)
threading.Thread(target=server.serve_forever, daemon=True).start()
sock = str(ROOT / 'tmux.sock')
pidfile = ROOT / 'pid'
status = ROOT / 'status'
bart = shlex.join(['env', f'HOME={base}', f'XDG_CONFIG_HOME={base}/config', f'XDG_STATE_HOME={base}/state',
                   'TERM=xterm-256color', binary, '--provider', 'fixture', '--model', 'fixture'])


def tm(*args):
    return subprocess.check_output(['tmux', '-f', '/dev/null', '-S', sock, *map(str, args)], text=True)


def pane():
    return tm('capture-pane', '-p', '-t', 'p:0.0')


def key(*keys):
    tm('send-keys', '-t', 'p:0.0', *keys)


def modes():
    return tm('display-message', '-p', '-t', 'p:0.0', '#{alternate_on}#{mouse_any_flag}#{mouse_sgr_flag}').strip()


def until(pred, what, limit=10):
    end = time.monotonic() + limit
    while time.monotonic() < end:
        if pred():
            return
        time.sleep(.05)
    raise AssertionError(what + '\n' + pane())


def shell(cmd):
    tm('new-session', '-d', '-s', 'p', '-x', 100, '-y', 30, '-c', cwd,
       'bash --noprofile --norc -c ' + shlex.quote(cmd))


def start(prefix=''):
    for path in (pidfile, status):
        path.unlink(missing_ok=True)
    inner = f'echo $$ > {shlex.quote(str(pidfile))}; exec {bart}'
    shell(f'{prefix}bash --noprofile --norc -c {shlex.quote(inner)}; echo $? > {shlex.quote(str(status))}; read unused')
    until(lambda: 'ready' in pane(), 'start')
    return int(pidfile.read_text())


def alive(pid):
    try:
        os.kill(pid, 0)
    except ProcessLookupError:
        return False
    return True


def kill_server():
    pid = int(tm('display-message', '-p', '#{pid}'))
    tm('kill-server')
    end = time.monotonic() + 5
    while alive(pid) and time.monotonic() < end:
        time.sleep(.02)


def jobs():
    return subprocess.run(['pgrep', '-f', marker], capture_output=True).returncode == 0


try:
    pid = start()
    key('-l', 'go')
    key('Enter')
    until(lambda: 'JOB_STARTED' in pane() and jobs(), 'job started')
    os.kill(pid, signal.SIGTERM)
    until(lambda: status.exists() and status.read_text().endswith('\n'), 'exit after SIGTERM')
    assert status.read_text().strip() == '143', status.read_text()
    assert modes() == '000', modes()
    until(lambda: not jobs(), 'job reaped', 5)
    kill_server()

    pid = start('trap "" HUP; ')
    kill_server()
    until(lambda: not alive(pid), 'exit after terminal loss', 5)

    shell('HISTFILE=/dev/null PS1="PROMPT$ " exec bash --noprofile --norc -i')
    until(lambda: 'PROMPT$' in pane(), 'shell')
    key('-l', bart)
    key('Enter')
    until(lambda: 'ready' in pane(), 'start in shell')
    key('-l', 'DRAFT')
    until(lambda: 'DRAFT' in pane(), 'draft')
    key('C-z')
    until(lambda: 'Stopped' in pane(), 'stopped')
    assert modes() == '000', modes()
    key('-l', 'fg')
    key('Enter')
    until(lambda: 'DRAFT' in pane() and 'ready' in pane() and modes() == '111', 'redrawn after fg')
    key('-l', 'MORE')
    until(lambda: 'DRAFTMORE' in pane(), 'raw input after fg')
    key('C-c', 'C-c')
    until(lambda: 'PROMPT$' in pane() and modes() == '000', 'quit after fg')
finally:
    subprocess.run(['tmux', '-S', sock, 'kill-server'], capture_output=True)
    subprocess.run(['pkill', '-f', marker], capture_output=True)
    server.shutdown()
    server.server_close()
