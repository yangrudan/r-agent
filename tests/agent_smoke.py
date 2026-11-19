"""Agent protocol/control integration tests. Run cargo build, then python3 tests/agent_smoke.py."""
import http.server
import json
import os
from pathlib import Path
import pty
import fcntl
import select
import struct
import subprocess
import tempfile
import termios
import threading
import time
import urllib.parse

ROOT = Path(__file__).resolve().parents[1]
BIN = str(ROOT / 'target/debug/r-agent')
seen = []
errors = []
get_hits = []
search_hits = []
probe_hits = []
lock = threading.Lock()


def tool(name, **arguments):
    return json.dumps({'type': 'tool_call', 'name': name, 'arguments': arguments}, ensure_ascii=False)


class Handler(http.server.BaseHTTPRequestHandler):
    def log_message(self, *args):
        pass

    def do_GET(self):
        if urllib.parse.urlsplit(self.path).path == '/search':
            query = urllib.parse.parse_qs(urllib.parse.urlsplit(self.path).query)
            assert query.get('format') == ['json'], query
            if query.get('q') == ['r-agent test']:
                search_hits.append(self.path)
            else:
                probe_hits.append(self.path)
            payload = {
                'query': 'r-agent test',
                'number_of_results': 7,
                'results': [
                    {'title': f'Result {i}', 'url': f'http://127.0.0.1:{self.server.server_port}/page?i={i}',
                     'content': f'snippet {i}', 'engine': 'mock'} for i in range(7)
                ],
                'answers': ['answer one', 'answer two', 'answer three'],
                'unresponsive_engines': [],
            }
            self.send_response(200)
            self.send_header('Content-Type', 'application/json')
            self.end_headers()
            self.wfile.write(json.dumps(payload).encode())
            return
        if self.path in ('/page','/redirect'):
            get_hits.append(self.path)
            self.send_response(302 if self.path == '/redirect' else 200)
            if self.path == '/redirect': self.send_header('Location', 'http://example.invalid/never-follow')
            self.send_header('Content-Type','text/html')
            self.end_headers()
            self.wfile.write(b'LOCAL_PAGE_OK')
            return
        self.send_response(200)
        self.send_header('Content-Type', 'application/json')
        self.end_headers()
        self.wfile.write(b'{"data":[{"id":"test"}]}')

    def do_POST(self):
        try:
            body = json.loads(self.rfile.read(int(self.headers['Content-Length'])))
            messages = body['messages']
            first = next(m['content'] for m in messages if m['role'] == 'user')
            with lock:
                seen.append(body)
            case = first.split()[0]
            if case == 'USAGE_UNSUPPORTED' and 'stream_options' in body:
                self.send_response(400)
                self.send_header('Content-Type','application/json')
                self.end_headers()
                self.wfile.write(b'{"error":"unsupported stream_options"}')
                return
            last = messages[-1]['content']
            results = [json.loads(m['content']) for m in messages if m['role'] == 'user' and m['content'].startswith('{"tool_result"')]
            repairs = [m for m in messages if m['role'] == 'system' and '格式或参数错误' in m['content']]
            answer = 'DONE'
            slow = False
            reasoning = ''
            finish_reason = 'stop'
            native_chunks = None
            if case in ('READ', 'REPAIR', 'CHAIN', 'CANCEL_AFTER_READ'):
                if case == 'REPAIR' and not repairs:
                    answer = tool('read_file', start_line=1)  # Missing required path.
                elif case == 'CHAIN' and not results:
                    answer = tool('list_dir', path='.')
                elif case == 'CHAIN' and len(results) == 1:
                    answer = tool('grep_search', path='.', pattern='needle')
                elif not results or case == 'CHAIN' and len(results) == 2:
                    answer = '先读文件\n```json\n' + tool('read_file', path='sample.txt', start_line=2, end_line=2) + '\n```\n继续分析'
                else:
                    assert results[-1]['result']['data']['content'] == '2: needle\n', results
                    answer = 'READ_OK'
                    slow = case == 'CANCEL_AFTER_READ'
            elif case in ('EMPTY_READ', 'EMPTY_FOREVER'):
                if case == 'EMPTY_READ' and not results:
                    answer = tool('read_file', path='sample.txt', start_line=2, end_line=2)
                else:
                    assert not any(m['role'] == 'assistant' and not m['content'].strip() for m in messages)
                    recovering = '上一轮没有可用的完整正文' in last
                    if case == 'EMPTY_READ' and recovering:
                        assert results[-1]['result']['data']['content'] == '2: needle\n'
                        assert body['max_tokens'] == 16384
                        assert len([m for m in messages if m['role'] == 'system']) == 1
                        answer = 'RECOVERED_READ'
                    else:
                        answer = ''
                        reasoning = '模型只有思考没有正文'
            elif case == 'TRUNCATED_TOOL':
                if '上一轮没有可用的完整正文' in last:
                    answer = 'TRUNCATION_RECOVERED'
                else:
                    answer = tool('write_file', path='bad.txt', content='must not execute')
                    finish_reason = 'length'
            elif case in ('KIMI_RAW','KIMI_EXPLICIT','THINK_TAG','KIMI_PARTIAL'):
                if case == 'KIMI_RAW':
                    answer = 'INTERNAL_THINK<|close|>think<|sep|><|open|>response<|sep|>KIMI_FINAL<|close|>response<|sep|><|close|>message<|sep|><|end_of_msg|>'
                elif case == 'KIMI_EXPLICIT':
                    reasoning = 'INTERNAL_THINK'
                    answer = 'NORMAL_BODY'
                elif case == 'THINK_TAG': answer = '<think>INTERNAL_THINK</think>VISIBLE'
                else: answer = '<|open|>response'
            elif case in ('KIMI_TOOL','NATIVE_READ','NATIVE_BATCH'):
                if results: answer = 'MODEL_TOOL_OK'
                elif case == 'KIMI_TOOL':
                    answer = 'INTERNAL_THINK<|close|>think<|sep|><|open|>tools<|sep|><|open|>call tool="read_file" index="1"<|sep|><|open|>json type="object"<|sep|>{"path":"sample.txt","start_line":2,"end_line":2}<|close|>json<|sep|><|close|>call<|sep|><|close|>tools<|sep|>'
                elif case == 'NATIVE_BATCH':
                    answer = ''
                    native_chunks = [[{'index':0,'id':'a','function':{'name':'write_file','arguments':'{"path":"bad.txt","content":"bad"}'}},{'index':1,'id':'b','function':{'name':'read_file','arguments':'{"path":"sample.txt"}'}}]]
                else:
                    answer = ''
                    native_chunks = [[{'index':0,'id':'read-id','type':'function','function':{'name':'read_','arguments':'{"path":'}}],[{'index':0,'function':{'name':'file','arguments':'"sample.txt","start_line":2,"end_line":2}'}}]]
                    finish_reason = 'tool_calls'
            elif case == 'SFM_PENDING':
                if results: answer='PENDING_READ_OK'
                elif not repairs: answer=tool('read_file',path='sample.txt',start_line=2,end_line=2)+' '+json.dumps({'type':'final','content':'fabricated'})
                elif len([m for m in messages if m['role']=='assistant']) == 1: answer=json.dumps({'type':'final','content':'fabricated'})
                else: answer=tool('read_file',path='sample.txt',start_line=2,end_line=2)
            elif case == 'SFM_TOOL':
                if results: assert not any('<tool_call>' in m['content'] for m in messages if m['role']=='assistant')
                answer='MODEL_TOOL_OK' if results else '我会先读取文件。<tool_call>read_file>{"path":"sample.txt","start_line":2,"end_line":2}'
            elif case == 'DOC_OVERVIEW':
                answer = '以下是 src 的逐一介绍：\n## parser.rs\n它识别 \"tool_call\" 和 \"type\":\"final\" 字段，处理 `{`、`[` 等符号。\n## tools.rs\n负责工具执行。'
            elif case in ('DSML_READ', 'DSML_SHELL', 'DSML_BATCH'):
                if results:
                    if case == 'DSML_READ': assert results[-1]['result']['data']['content'] == '2: needle\n'
                    else: assert results[-1]['result']['ok'] is False
                    answer = 'DSML_RESULT'
                else:
                    name = 'read_file' if case == 'DSML_READ' else 'execute_shell'
                    args = {'path':'sample.txt','start_line':2,'end_line':2} if case == 'DSML_READ' else {'command':"curl -sS -m 5 http://127.0.0.1:4188/"}
                    invoke = '<｜DSML｜ invoke name="' + name + '"><｜DSML｜ parameter name="arguments" string="false">' + json.dumps(args) + '</｜DSML｜ parameter></｜DSML｜ invoke>'
                    answer = '<｜DSML｜ calls>' + invoke * (2 if case == 'DSML_BATCH' else 1) + '</｜DSML｜ calls>'
            elif case in ('HTTP_GET', 'HTTP_DENY', 'HTTP_REDIRECT'):
                if not results:
                    path = '/redirect' if case == 'HTTP_REDIRECT' else '/page'
                    answer = tool('http_get', url=f'http://localhost:{self.server.server_port}{path}')
                else:
                    result = results[-1]['result']
                    if case == 'HTTP_DENY': assert result['ok'] is False
                    else:
                        assert result['data']['status'] == (302 if case == 'HTTP_REDIRECT' else 200), result
                        assert result['data']['body'] == 'LOCAL_PAGE_OK'
                    answer = 'HTTP_RESULT'
            elif case == 'WEB_SEARCH':
                system_text = next(m['content'] for m in messages if m['role'] == 'system')
                enabled = 'web_search:' in system_text
                if not results:
                    answer = tool('web_search', query='r-agent test')
                else:
                    result = results[-1]['result']
                    if enabled:
                        assert result['ok'] is True, result
                        data = result['data']
                        assert data['query'] == 'r-agent test', data
                        assert len(data['results']) == 5 and len(data['answers']) == 2, data
                        assert data['number_of_results'] == 7, data
                        answer = 'WEB_SEARCH_OK'
                    else:
                        assert result['ok'] is False, result
                        assert '未配置' in result['error'], result
                        answer = 'WEB_SEARCH_DISABLED'
            elif case == 'BATCH':
                answer = tool('write_file', path='bad.txt', content='bad') + tool('read_file', path='sample.txt')
            elif case == 'INCOMPLETE':
                answer = tool('write_file', path='bad.txt', content='bad')
            elif case == 'LOOP':
                answer = tool('read_file', path='sample.txt')
            elif case in ('WRITE', 'DENY', 'STALE', 'STEER_APPROVAL'):
                if len(messages) > 2 and last == '改成只解释，不写入':
                    answer = 'STEER_NO_WRITE'
                elif not results:
                    answer = tool('write_file', path='out.txt', content='approved\n')
                else:
                    if case == 'WRITE':
                        assert results[-1]['result']['ok'] is True, results
                    else:
                        assert results[-1]['result']['ok'] is False, results
                    answer = 'WRITE_RESULT'
            elif case == 'STEER':
                if last == '现在只回答新的要求':
                    assert not any(m['role'] == 'assistant' for m in messages), messages
                    answer = 'STEER_OK'
                else:
                    answer = tool('write_file', path='obsolete.txt', content='must not execute')
                    slow = True
            elif case == 'TIMEOUT':
                slow = True
            elif case == 'SHELL':
                if not results:
                    answer = tool('execute_shell', command='printf sandbox-test')
                else:
                    answer = 'SHELL_RESULT'
            elif case == 'QUEUE':
                if last == 'NEXT_TASK':
                    assert any(m['content'] == 'QUEUE_DONE' for m in messages), messages
                    answer = 'NEXT_DONE'
                else:
                    answer = 'QUEUE_DONE'
                    slow = True
            elif case == 'CHECK_HISTORY':
                answer = 'HISTORY_OK'
            self.send_response(200)
            self.send_header('Content-Type', 'text/event-stream')
            self.end_headers()
            if reasoning:
                self.wfile.write(('data: ' + json.dumps({'choices': [{'delta': {'reasoning_content': reasoning}}]}, ensure_ascii=False) + '\n\n').encode())
            if native_chunks:
                for chunk in native_chunks:
                    self.wfile.write(('data: '+json.dumps({'choices':[{'delta':{'tool_calls':chunk}}]})+'\n\n').encode())
            wire = 'data: ' + json.dumps({'choices': [{'delta': {'content': answer}}]}, ensure_ascii=False) + '\n\n'
            self.wfile.write(wire.encode())
            self.wfile.flush()
            if slow:
                time.sleep(2)
            if case == 'INCOMPLETE':
                return  # Never execute a complete-looking call from an incomplete network stream.
            terminal={'choices': [{'delta': {}, 'finish_reason': finish_reason}]}
            if case != 'NO_USAGE':
                terminal['usage']={'prompt_tokens':20,'completion_tokens':100,'total_tokens':120,'completion_tokens_details':{'reasoning_tokens':100 if reasoning else 0},'prompt_tokens_details':{'cached_tokens':10}}
            self.wfile.write(('data: '+json.dumps(terminal)+'\n\n').encode())
            self.wfile.write(b'data: [DONE]\n\n')
            self.wfile.flush()
        except (BrokenPipeError, ConnectionResetError):
            pass
        except Exception as error:
            errors.append(repr(error))
            raise


class Tui:
    def __init__(self, args):
        self.master, self.slave = pty.openpty()
        fcntl.ioctl(self.slave, termios.TIOCSWINSZ, struct.pack('HHHH', 30, 110, 0, 0))
        self.before = termios.tcgetattr(self.slave)
        self.output = bytearray()
        self.proc = subprocess.Popen([BIN, *args], stdin=self.slave, stdout=self.slave, stderr=self.slave, env=dict(os.environ, TERM='xterm-256color'))
        self.pump(0.2)

    def pump(self, duration=0.15):
        end = time.monotonic() + duration
        while time.monotonic() < end:
            ready, _, _ = select.select([self.master], [], [], 0.01)
            if ready:
                self.output.extend(os.read(self.master, 65536))

    def send(self, text):
        os.write(self.master, text.encode())
        self.pump()

    def wait(self, predicate, seconds=5):
        deadline = time.monotonic() + seconds
        while not predicate() and time.monotonic() < deadline:
            self.pump(0.05)
        assert predicate(), self.output.decode(errors='replace')[-2000:]

    def close(self):
        try:
            if self.proc.poll() is None:
                self.send('/quit\r')
            self.proc.wait(timeout=3)
            assert self.proc.returncode == 0
            assert termios.tcgetattr(self.slave) == self.before
        finally:
            if self.proc.poll() is None:
                self.proc.kill()
                self.proc.wait()
            os.close(self.master)
            os.close(self.slave)


server = http.server.ThreadingHTTPServer(('127.0.0.1', 0), Handler)
server.daemon_threads = True
threading.Thread(target=server.serve_forever, daemon=True).start()
# 全部用例的启动探测都指向 mock，不触达本机真实 SearXNG。
os.environ['R_AGENT_WEB_SEARCH_PROBE'] = f'http://127.0.0.1:{server.server_port}'
try:
    with tempfile.TemporaryDirectory(prefix='r-agent-integration-') as directory:
        root = Path(directory)
        (root / 'sample.txt').write_text('first\nneedle\nlast\n')
        args = ['--base-url', f'http://127.0.0.1:{server.server_port}/v1', '--model', 'test', '--workspace', directory]

        def cli(case, *extra, model=None):
            invocation = args.copy()
            if model: invocation[invocation.index('--model')+1] = model
            return subprocess.run([BIN, *invocation, *extra, case], capture_output=True, text=True, timeout=10)

        for case in ('READ', 'REPAIR', 'CHAIN'):
            result = cli(case)
            assert result.returncode == 0 and 'READ_OK' in result.stdout, (case, result)
        assert len([b for b in seen if b['messages'][1]['content'] == 'REPAIR']) == 3
        for case, count in [('BATCH', 3), ('LOOP', 4)]:
            result = cli(case)
            assert result.returncode != 0, result
            assert len([b for b in seen if b['messages'][1]['content'] == case]) == count
        for case, model, expected in [('KIMI_RAW','Kimi-K3','KIMI_FINAL'),('KIMI_EXPLICIT','Kimi-K3','NORMAL_BODY'),('THINK_TAG','GLM-5.3','VISIBLE'),('KIMI_TOOL','Kimi-K3','MODEL_TOOL_OK'),('NATIVE_READ','test','MODEL_TOOL_OK'),('SFM_TOOL','021SFM-236B-Thinking','MODEL_TOOL_OK'),('SFM_PENDING','021SFM-236B-Instruct','PENDING_READ_OK')]:
            adapted = cli(case, model=model)
            assert adapted.returncode == 0 and expected in adapted.stdout, (case,adapted)
            assert 'INTERNAL_THINK' not in adapted.stdout and '<|' not in adapted.stdout and '<think>' not in adapted.stdout, (case,adapted.stdout)
        malformed = cli('KIMI_PARTIAL', model='Kimi-K3')
        assert malformed.returncode != 0 and '协议' in malformed.stderr and '<|' not in malformed.stdout, malformed
        batch = cli('NATIVE_BATCH')
        assert batch.returncode != 0 and not (root/'bad.txt').exists(), batch
        print('PASS: Kimi raw/structured channels, think tags, XTML tool calls, native fragmented calls, malformed/batch calls rejected without thought/control leakage')
        unsupported = cli('USAGE_UNSUPPORTED')
        assert unsupported.returncode == 0 and '实际usage' in unsupported.stderr, unsupported
        assert len([b for b in seen if b['messages'][1]['content']=='USAGE_UNSUPPORTED'])==2
        missing = cli('NO_USAGE')
        assert missing.returncode == 0 and '入 未知' in missing.stderr and '出 未知' in missing.stderr, missing
        reported = cli('USAGE_REPORTED')
        assert reported.returncode == 0 and '入 20' in reported.stderr and '出 100' in reported.stderr and '缓存 10' in reported.stderr, reported
        print('PASS: actual prompt/output/cache usage, unknown usage stays unknown, unsupported usage-option retry is bounded')
        metadata_path = root / 'metadata.trace.jsonl'
        metadata = cli('READ CLIENT_SENSITIVE_PROMPT', '--trace-file', str(metadata_path))
        assert metadata.returncode == 0, metadata
        lines = [json.loads(line) for line in metadata_path.read_text().splitlines()]
        assert {'run_start','model_request','model_response','parser_decision','tool_result','run_end'} <= {line['event'] for line in lines}
        assert 'CLIENT_SENSITIVE_PROMPT' not in metadata_path.read_text() and 'needle' not in metadata_path.read_text()
        assert all('run_id' in line and 'step' in line for line in lines)
        details_path = root / 'details.trace.jsonl'
        details = cli('DSML_READ CLIENT_SENSITIVE_PROMPT', '--trace-file', str(details_path), '--trace-content')
        assert details.returncode == 0 and 'DSML_RESULT' in details.stdout and '<｜DSML｜' not in details.stdout, details
        records = [json.loads(line) for line in details_path.read_text().splitlines()]
        assert any(r['event'] == 'model_response' and r['data']['protocol_hint'] == 'dsml' for r in records)
        assert 'CLIENT_SENSITIVE_PROMPT' in details_path.read_text() and 'needle' in details_path.read_text()
        assert cli('DSML_BATCH').returncode != 0
        denied = cli('DSML_SHELL')
        assert denied.returncode == 0 and 'DSML_RESULT' in denied.stdout and '<｜DSML｜' not in denied.stdout, denied
        before = len(get_hits)
        assert cli('HTTP_DENY').returncode == 0
        assert len(get_hits) == before
        searches_before = len(search_hits)
        searched = cli('WEB_SEARCH', '--web-search', f'http://127.0.0.1:{server.server_port}')
        assert searched.returncode == 0 and 'WEB_SEARCH_OK' in searched.stdout, searched
        assert '[y/N]' not in searched.stderr and '默认拒绝' not in searched.stderr, searched
        assert len(search_hits) == searches_before + 1
        detected = cli('WEB_SEARCH')
        assert detected.returncode == 0 and 'WEB_SEARCH_OK' in detected.stdout, detected
        assert '已自动启用' in detected.stderr, detected
        assert len(search_hits) == searches_before + 2 and len(probe_hits) >= 1
        disabled_before = len(search_hits)
        os.environ['R_AGENT_WEB_SEARCH_PROBE'] = 'http://127.0.0.1:1'
        try:
            disabled = cli('WEB_SEARCH')
        finally:
            os.environ['R_AGENT_WEB_SEARCH_PROBE'] = f'http://127.0.0.1:{server.server_port}'
        assert disabled.returncode == 0 and 'WEB_SEARCH_DISABLED' in disabled.stdout, disabled
        assert '已自动启用' not in disabled.stderr, disabled
        assert len(search_hits) == disabled_before
        search_requests = [b for b in seen if b['messages'][1]['content'].startswith('WEB_SEARCH')]
        assert any('web_search:' in b['messages'][0]['content'] for b in search_requests)
        assert any('web_search:' not in b['messages'][0]['content'] for b in search_requests)
        print('PASS: web_search auto-detects SearXNG at startup, explicit flag wins, disabled when unreachable, no approval prompt')
        # Correlation and spans remain valid across requests, tools and completion.
        assert all('step_id' in row and 'elapsed_ms' in row for row in lines)
        requests = [row for row in lines if row['event']=='model_request']
        assert len({row['request_id'] for row in requests}) == len(requests) == 2
        assert all(row['request_id'] and row['tool_call_id'] for row in lines if row['event']=='tool_result')
        assert any(row['event']=='phase_end' and row['data']['duration_ms']>=0 for row in lines)
        assert not any(row['event']=='sse_capture' for row in lines)
        for row in lines:
            if row['event']=='model_response':
                assert row['data']['first_event_ms'] is not None
                assert row['data']['first_content_ms'] is not None
        detailed_rows = [json.loads(line) for line in details_path.read_text().splitlines()]
        first_request = next(row['request_id'] for row in detailed_rows if row['event']=='model_request')
        before_requests = len(seen)
        replay = subprocess.run([BIN,'--replay',str(details_path),'--replay-request',first_request,
                                 '--base-url','invalid-and-offline'],capture_output=True,text=True,timeout=5)
        assert replay.returncode==0, replay
        replayed = json.loads(replay.stdout)
        assert replayed['action']['call']['name']=='read_file' and replayed['tools_executed'] is False, replayed
        final_replay = subprocess.run([BIN,'--replay',str(details_path)],capture_output=True,text=True,timeout=5)
        assert json.loads(final_replay.stdout)['action']['kind']=='final', final_replay
        assert len(seen)==before_requests, 'Replay must not make model requests'
        # Capture a failed stream and reproduce its error without contacting the mock.
        broken_path = root/'broken.trace.jsonl'
        broken = cli('INCOMPLETE','--trace-file',str(broken_path),'--trace-content')
        assert broken.returncode!=0, broken
        broken_replay = subprocess.run([BIN,'--replay',str(broken_path)],capture_output=True,text=True,timeout=5)
        assert broken_replay.returncode==0 and 'stream_error' in json.loads(broken_replay.stdout), broken_replay
        # A tool preview during replay must never write a file.
        synthetic_path = root/'offline.trace.jsonl'
        wire = 'data: '+json.dumps({'choices':[{'delta':{'content':tool('write_file',path='never.txt',content='NO')}}]})+'\n\ndata: [DONE]\n\n'
        synthetic_path.write_text('\n'.join(json.dumps(row) for row in [
            {'event':'model_request','request_id':'offline','data':{'model':'test'}},
            {'event':'sse_capture','request_id':'offline','data':{'hex':wire.encode().hex(),'complete':True,'truncated':False}}
        ])+'\n')
        preview = subprocess.run([BIN,'--replay',str(synthetic_path),'--workspace',str(root)],capture_output=True,text=True,timeout=5)
        assert json.loads(preview.stdout)['action']['kind']=='tool_preview_only' and not (root/'never.txt').exists(), preview
        print('PASS: correlated requests/tools, monotonic phase spans, offline DSML/final/error replay without network or tool execution')
        print('PASS: metadata/content trace modes, DSML normalization, reject DSML batches, Shell/HTTP still require approval')
        documentation = cli('DOC_OVERVIEW')
        assert documentation.returncode == 0 and 'parser.rs' in documentation.stdout, documentation
        assert len([b for b in seen if b['messages'][1]['content'] == 'DOC_OVERVIEW']) == 1
        assert '自我修正' not in documentation.stderr
        print('PASS: source overview mentioning protocol fields is final text, never misclassified as a tool call')
        recovered = cli('EMPTY_READ')
        assert recovered.returncode == 0 and 'RECOVERED_READ' in recovered.stdout, recovered
        empty_calls = [b for b in seen if b['messages'][1]['content'] == 'EMPTY_READ']
        assert len(empty_calls) == 3
        assert '生成恢复 1/2' in recovered.stderr
        failed = cli('EMPTY_FOREVER')
        assert failed.returncode != 0 and '模型生成失败' in failed.stderr and 'reasoning_tokens=100' in failed.stderr, failed
        assert len([b for b in seen if b['messages'][1]['content'] == 'EMPTY_FOREVER']) == 3
        assert '工具协议连续修正' not in failed.stderr
        truncated = cli('TRUNCATED_TOOL')
        assert truncated.returncode == 0 and 'TRUNCATION_RECOVERED' in truncated.stdout, truncated
        print('PASS: reasoning-only response recovery preserves read results, empty response diagnostics, bounded retries, truncated tool never executes')
        assert not (root / 'bad.txt').exists()
        assert cli('INCOMPLETE').returncode != 0
        assert not (root / 'bad.txt').exists()
        result = cli('DENY')
        assert result.returncode == 0 and not (root / 'out.txt').exists(), result
        assert cli('TIMEOUT', '--run-timeout', '1').returncode != 0
        print('PASS: chained read-only tools, JSON framing, schema repair, reject batches, bounded loops, truncated SSE, noninteractive denial, timeout')

        (root / 'out.txt').unlink(missing_ok=True)
        single = Tui(args + ['WRITE'])
        try:
            single.wait(lambda: '[y/N]'.encode() in single.output)
            assert not (root / 'out.txt').exists()
            single.send('y\r')
            single.wait(lambda: single.proc.poll() is not None)
            assert single.proc.returncode == 0
            assert (root / 'out.txt').read_text() == 'approved\n'
            assert termios.tcgetattr(single.slave) == single.before
        finally:
            single.close()
        print('PASS: single-shot CLI interactive approval and terminal restoration')

        tui = Tui(args)
        try:
            tui.send('STEER\r')
            tui.wait(lambda: any(b['messages'][1]['content'] == 'STEER' for b in seen))
            tui.send('现在只回答新的要求\r')
            tui.wait(lambda: b'STEER_OK' in tui.output)
            assert not (root / 'obsolete.txt').exists()
            # New run after steer must contain the latest user direction and final answer.
            tui.send('CHECK_HISTORY\r')
            tui.wait(lambda: any(b['messages'][-1]['content'] == 'CHECK_HISTORY' for b in seen))
            latest = next(b for b in reversed(seen) if b['messages'][-1]['content'] == 'CHECK_HISTORY')
            assert any(m['content'] == 'STEER_OK' for m in latest['messages'])
        finally:
            tui.close()
        print('PASS: steer during generation cancels obsolete request and persists directed history')

        for case, response in [('WRITE', 'y\r'), ('DENY', '\r'), ('STALE', 'y\r'), ('STEER_APPROVAL', '改成只解释，不写入\r')]:
            (root / 'out.txt').unlink(missing_ok=True)
            tui = Tui(args)
            try:
                tui.send(case + '\r')
                tui.wait(lambda: '[y/N]'.encode() in tui.output)
                assert not (root / 'out.txt').exists(), 'write happened before approval'
                if case == 'STALE':
                    (root / 'out.txt').write_text('changed externally')
                tui.send(response)
                marker = b'STEER_NO_WRITE' if case == 'STEER_APPROVAL' else b'WRITE_RESULT'
                tui.wait(lambda: marker in tui.output)
                if case == 'WRITE':
                    assert (root / 'out.txt').read_text() == 'approved\n'
                elif case == 'STALE':
                    assert (root / 'out.txt').read_text() == 'changed externally'
                else:
                    assert not (root / 'out.txt').exists()
            finally:
                tui.close()
        print('PASS: writes wait for approval, default N, stale snapshots rejected, steer invalidates old approval')

        for case in ('HTTP_GET','HTTP_REDIRECT'):
            tui = Tui(args)
            try:
                before = len(get_hits)
                tui.send(case + '\r')
                tui.wait(lambda: '[y/N]'.encode() in tui.output)
                assert len(get_hits) == before, 'host HTTP must not run before approval'
                tui.send('y\r')
                tui.wait(lambda: b'HTTP_RESULT' in tui.output)
                assert len(get_hits) == before + 1, 'redirects must not be followed'
            finally:
                tui.close()
        print('PASS: approved host-loopback HTTP works without proxies, never before approval, never follows redirects')

        tui = Tui(args)
        try:
            tui.send('QUEUE\r')
            tui.send('/next NEXT_TASK\r')
            tui.wait(lambda: b'NEXT_DONE' in tui.output)
            assert any(b['messages'][-1]['content'] == 'NEXT_TASK' for b in seen)
        finally:
            tui.close()
        print('PASS: explicit follow-up queue starts after current task completes')

        tui = Tui(args)
        try:
            tui.send('SHELL\r')
            tui.wait(lambda: '[y/N]'.encode() in tui.output)
            tui.send('y\r')
            tui.wait(lambda: b'SHELL_RESULT' in tui.output)
            observation = next(json.loads(m['content']) for b in reversed(seen) if b['messages'][1]['content'] == 'SHELL' for m in b['messages'] if m['content'].startswith('{"tool_result"'))
            actual = observation['result']['data']
            if actual['exit_code'] == 0:
                assert actual['stdout'] == 'sandbox-test'
            else:
                assert 'bwrap:' in actual['stderr'], actual
        finally:
            tui.close()
        print('PASS: approved Shell either runs inside bubblewrap or reports sandbox startup failure without host fallback')

        tui = Tui(args)
        try:
            tui.send('CANCEL_AFTER_READ\r')
            tui.wait(lambda: any(b['messages'][1]['content'] == 'CANCEL_AFTER_READ' and len(b['messages']) >= 4 for b in seen))
            tui.send('\x1b')
            tui.pump(0.3)
            tui.send('CHECK_HISTORY\r')
            tui.wait(lambda: any(b['messages'][-1]['content'] == 'CHECK_HISTORY' and b['messages'][1]['content'] == 'CANCEL_AFTER_READ' for b in seen))
            latest = next(b for b in reversed(seen) if b['messages'][-1]['content'] == 'CHECK_HISTORY' and b['messages'][1]['content'] == 'CANCEL_AFTER_READ')
            assert any(m['content'].startswith('{"tool_result"') for m in latest['messages'])
        finally:
            tui.close()
        print('PASS: cancellation preserves completed tool observations and restores terminal')
        assert not errors, errors
finally:
    server.shutdown()
