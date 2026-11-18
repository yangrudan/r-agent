"""Local MiMo wire-contract smoke check; never contacts the real service."""
import http.server
import json
import os
from pathlib import Path
import subprocess
import tempfile
import threading

ROOT = Path(__file__).resolve().parents[1]
seen = []

class Handler(http.server.BaseHTTPRequestHandler):
    def log_message(self, *args):
        pass

    def do_POST(self):
        body = json.loads(self.rfile.read(int(self.headers['Content-Length'])))
        assert self.headers.get('api-key') == 'mimo-test-key'
        assert not self.headers.get('Authorization')
        assert body['model'] == 'mimo-v2.6-pro'
        assert 'max_completion_tokens' in body and 'max_tokens' not in body
        seen.append(body)
        observed = any(m.get('role') == 'user' and m.get('content', '').startswith('{"tool_result"') for m in body['messages'])
        answer = 'MIMO_READ_OK' if observed else json.dumps({
            'type': 'tool_call', 'name': 'read_file',
            'arguments': {'path': 'sample.txt'}
        })
        self.send_response(200)
        self.send_header('Content-Type', 'text/event-stream')
        self.end_headers()
        for frame in [
            {'choices': [{'delta': {'reasoning_content': 'inspect file'}}]},
            {'choices': [{'delta': {'content': answer}, 'finish_reason': 'stop'}],
             'usage': {'prompt_tokens': 20, 'completion_tokens': 10, 'total_tokens': 30}}
        ]:
            self.wfile.write(('data: ' + json.dumps(frame) + '\n\n').replace('\\n', '\n').encode())
        self.wfile.write(b'data: [DONE]\n\n'.replace(b'\\n', b'\n'))

server = http.server.ThreadingHTTPServer(('127.0.0.1', 0), Handler)
threading.Thread(target=server.serve_forever, daemon=True).start()
try:
    with tempfile.TemporaryDirectory() as directory:
        Path(directory, 'sample.txt').write_text('local evidence')
        env = dict(os.environ, MIMO_API_KEY='mimo-test-key',
                   MASS_API_KEY='must-not-leak', MASS_MODEL='wrong-model',
                   MASS_FALLBACK_MODELS='wrong-fallback')
        result = subprocess.run([
            str(ROOT / 'target/debug/r-agent'), '--provider', 'mimo',
            '--base-url', f'http://127.0.0.1:{server.server_port}/v1',
            '--workspace', directory, 'Read sample.txt'
        ], env=env, text=True, capture_output=True, timeout=15)
        assert result.returncode == 0 and 'MIMO_READ_OK' in result.stdout, result
        assert len(seen) == 2 and '入 20' in result.stderr, result
        print('PASS: MiMo api-key, token budget, MaaS environment isolation, SSE, usage, read-tool loop')
finally:
    server.shutdown()
