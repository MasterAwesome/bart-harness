import http.server
import json
import os
import subprocess


def python_call(call_id, code):
    function = {'name': 'python', 'arguments': json.dumps({'code': code})}
    return {'tool_calls': [{'index': 0, 'id': call_id, 'type': 'function', 'function': function}]}


def provider(root, reply):
    class Handler(http.server.BaseHTTPRequestHandler):
        def log_message(self, *args):
            pass

        def do_GET(self):
            self.send_response(200)
            self.end_headers()
            self.wfile.write(b'{"data":[]}')

        def do_POST(self):
            request = json.loads(self.rfile.read(int(self.headers['Content-Length'])))
            try:
                deltas = reply(request)
                first = next(deltas)
                self.send_response(200)
                self.send_header('Content-Type', 'text/event-stream')
                self.end_headers()
                self.emit(first)
                for delta in deltas:
                    self.emit(delta)
                self.emit({}, finish_reason='tool_calls' if 'tool_calls' in first else 'stop')
                self.wfile.write(b'data: [DONE]\n\n')
            except (BrokenPipeError, ConnectionResetError):
                pass

        def emit(self, delta, **extra):
            body = json.dumps({'choices': [{'index': 0, 'delta': delta, **extra}]})
            self.wfile.write(f'data: {body}\n\n'.encode())

    server = http.server.ThreadingHTTPServer(('127.0.0.1', 0), Handler)
    config = root / 'config/bart'
    config.mkdir(parents=True, exist_ok=True)
    url = f'http://127.0.0.1:{server.server_port}/v1'
    (config / 'providers.json').write_text(json.dumps({'fixture': {'protocol': 'chat', 'url': url, 'key': False}}))
    (config / 'settings.json').write_text('{"models":{"fixture":{"fixture":{"context_window":100000}}}}')
    return server


def seed(binary, root, prompt):
    state = root / 'state'
    before = set(state.rglob('session.jsonl'))
    subprocess.run([binary, '--provider', 'fixture', '--model', 'fixture', '-p', prompt],
                   cwd=root / 'project', stdout=subprocess.DEVNULL, timeout=15, check=True,
                   env=dict(os.environ, HOME=str(root), XDG_CONFIG_HOME=str(root / 'config'), XDG_STATE_HOME=str(state)))
    new, = set(state.rglob('session.jsonl')) - before
    return new.parent
