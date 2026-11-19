"""Local DeepSeek wire-contract smoke check; never contacts the real service."""
import http.server
import json
import os
from pathlib import Path
import subprocess
import tempfile
import threading

ROOT = Path(__file__).resolve().parents[1]
seen = []

USAGE = {
    'prompt_tokens': 20, 'completion_tokens': 10, 'total_tokens': 30,
    'prompt_cache_hit_tokens': 8,
    'completion_tokens_details': {'reasoning_tokens': 5},
}

class Handler(http.server.BaseHTTPRequestHandler):
    def log_message(self, *args):
        pass

    def do_POST(self):
        body = json.loads(self.rfile.read(int(self.headers['Content-Length'])))
        assert self.path == '/chat/completions', self.path
        assert self.headers.get('Authorization') == 'Bearer deepseek-test-key'
        assert not self.headers.get('api-key')
        assert 'max_tokens' in body and 'max_completion_tokens' not in body
        assert set(body) == {'model', 'messages', 'stream', 'max_tokens', 'stream_options'}
        assert body['stream_options'] == {'include_usage': True}
        seen.append(body)
        if body['model'] == 'deepseek-reasoner':
            frames = [
                {'choices': [{'delta': {'reasoning_content': 'rs-one '}}]},
                {'choices': [{'delta': {'reasoning_content': 'rs-two'}}]},
                {'choices': [{'delta': {'content': 'REASONER_OK'}, 'finish_reason': 'stop'}],
                 'usage': USAGE},
            ]
        else:
            assert body['model'] == 'deepseek-chat'
            observed = any(m.get('role') == 'user' and m.get('content', '').startswith('{"tool_result"') for m in body['messages'])
            answer = 'DEEPSEEK_READ_OK' if observed else json.dumps({
                'type': 'tool_call', 'name': 'read_file',
                'arguments': {'path': 'sample.txt'}
            })
            frames = [
                {'choices': [{'delta': {'reasoning_content': 'inspect file'}}]},
                {'choices': [{'delta': {'content': answer}, 'finish_reason': 'stop'}],
                 'usage': USAGE},
            ]
        self.send_response(200)
        self.send_header('Content-Type', 'text/event-stream')
        self.end_headers()
        for frame in frames:
            self.wfile.write(('data: ' + json.dumps(frame) + '\n\n').replace('\\n', '\n').encode())
        self.wfile.write(b'data: [DONE]\n\n')

server = http.server.ThreadingHTTPServer(('127.0.0.1', 0), Handler)
threading.Thread(target=server.serve_forever, daemon=True).start()
try:
    with tempfile.TemporaryDirectory() as directory:
        Path(directory, 'sample.txt').write_text('local evidence')
        env = dict(os.environ, DEEPSEEK_API_KEY='deepseek-test-key',
                   MASS_API_KEY='must-not-leak', MIMO_API_KEY='must-not-leak',
                   MASS_MODEL='wrong-model', MASS_FALLBACK_MODELS='wrong-fallback',
                   MIMO_MODEL='wrong-mimo-model', MIMO_BASE_URL='http://must-not-leak.invalid')
        base = [str(ROOT / 'target/debug/r-agent'), '--provider', 'deepseek',
                '--base-url', f'http://127.0.0.1:{server.server_port}',
                '--workspace', directory]
        result = subprocess.run(base + ['Read sample.txt'], env=env, text=True, capture_output=True, timeout=15)
        assert result.returncode == 0 and 'DEEPSEEK_READ_OK' in result.stdout, result
        assert len(seen) == 2 and seen[0]['model'] == 'deepseek-chat', seen
        assert any(m.get('role') == 'user' and m.get('content', '').startswith('{"tool_result"') for m in seen[1]['messages']), seen[1]
        assert '入 20' in result.stderr and '思考 5' in result.stderr and '缓存 8' in result.stderr, result

        reasoner = subprocess.run(base + ['--model', 'deepseek-reasoner', '--show-reasoning', 'Think'],
                                  env=env, text=True, capture_output=True, timeout=15)
        assert reasoner.returncode == 0 and 'REASONER_OK' in reasoner.stdout, reasoner
        assert seen[-1]['model'] == 'deepseek-reasoner', seen[-1]
        assert reasoner.stderr.index('rs-one') < reasoner.stderr.index('rs-two'), reasoner
        print('PASS: DeepSeek Bearer auth, max_tokens budget, MaaS/MiMo environment isolation, SSE reasoning, usage, read-tool loop')
finally:
    server.shutdown()
