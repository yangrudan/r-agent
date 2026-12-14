"""Replay generation failures and source completion gates against a local SSE model."""
import argparse
import http.server
import json
import os
from pathlib import Path
import subprocess
import tempfile
import threading

ROOT = Path(__file__).resolve().parents[1]

class Model(http.server.BaseHTTPRequestHandler):
    case = ''
    requests = []
    def log_message(self, *_args):
        pass
    def do_POST(self):
        body = json.loads(self.rfile.read(int(self.headers['Content-Length'])))
        self.requests.append(body)
        n = len(self.requests)
        content, reasoning, finish = '', '', 'stop'
        if self.case in ('empty_then_denied', 'empty_then_all_denied'):
            if body['model'] != 'primary':
                if body['model'] == 'backup' or self.case == 'empty_then_all_denied':
                    self.send_response(401)
                    self.send_header('Content-Length', '0')
                    self.end_headers()
                    return
                content = 'RECOVERED_AFTER_EMPTY_AND_401'
        elif self.case == 'thinking':
            if n == 1:
                reasoning, finish = 'thinking only', 'length'
            else:
                content = 'RECOVERED'
        elif self.case == 'degenerate':
            content = '<｜end▁of▁repo▁name｜>invalid'
        elif self.case == 'stream_eof_then_complete':
            content = 'RECOVERED_AFTER_STREAM_EOF'
        elif self.case == 'protocol_then_thinking':
            if n <= 2:
                content = '<｜DSML｜tool_calls><｜DSML｜invoke name="read_file">'
            else:
                reasoning, finish = 'thinking only', 'length'
        elif self.case == 'protocol_exhausts_each_model':
            content = '<｜DSML｜tool_calls><｜DSML｜invoke name="read_file">'
        elif self.case == 'protocol_then_two_truncations':
            if n <= 2:
                content = '<｜DSML｜tool_calls><｜DSML｜invoke name="read_file">'
            elif n <= 4:
                content, finish = 'partial valid prose', 'length'
            else:
                content = 'RECOVERED_AFTER_PROTOCOL_AND_TRUNCATION'
        elif self.case == 'truncated':
            content, finish = 'partial valid prose', 'length'
        elif self.case == 'truncated_then_complete':
            if body['max_tokens'] == 8192:
                content, finish = 'partial valid prose', 'length'
            else:
                content = 'RECOVERED_LONG_ANSWER'
        elif self.case == 'model_reentry_after_progress':
            if n <= 2 or n in (4, 5):
                content = '<｜DSML｜tool_calls><｜DSML｜invoke name="read_file">'
            elif n == 3:
                content = json.dumps({'type':'tool_call','name':'read_file','arguments':{'path':'a.py'}})
            else:
                content = 'RECOVERED_PRIMARY_REENTRY'
        elif self.case == 'recovery_epoch_after_tool_progress':
            if n == 1 or n in (3, 4):
                content, finish = 'partial valid prose', 'length'
            elif n == 2:
                content = json.dumps({'type':'tool_call','name':'read_file','arguments':{'path':'a.py'}})
            else:
                content = 'RECOVERED_FRESH_EPOCH'
        elif self.case == 'source':
            observations = [m['content'] for m in body['messages'] if m['content'].startswith('{"tool_result"')]
            if not observations:
                content = json.dumps({'type':'tool_call','name':'read_file','arguments':{'path':'guide.md'}})
            elif len(observations) == 1:
                feedback = body['messages'][0]['content']
                content = (json.dumps({'type':'tool_call','name':'read_file','arguments':{'path':'a.py'}})
                           if '源码证据不足' in feedback else 'DONE WITHOUT SOURCE')
            else:
                content = 'a.py:1 defines run; a.py:2 returns 42.'
        self.send_response(200)
        self.send_header('Content-Type','text/event-stream')
        self.end_headers()
        try:
            if self.case == 'stream_eof_then_complete' and n == 1:
                payload = {'choices':[{'delta':{'content':'partial before eof'}}]}
                self.wfile.write(('data: '+json.dumps(payload)+'\n\n').encode())
                self.wfile.flush()
                return
            for delta in ({'reasoning_content':reasoning,'content':content}, {}):
                payload = {'choices':[{'delta':delta}]}
                if not delta:
                    payload['choices'][0]['finish_reason'] = finish
                    payload['usage'] = {'prompt_tokens':100, 'completion_tokens':8192 if finish == 'length' else 10}
                self.wfile.write(('data: '+json.dumps(payload, ensure_ascii=False)+'\n\n').encode())
                self.wfile.flush()
            self.wfile.write(b'data: [DONE]\n\n')
        except (BrokenPipeError, ConnectionResetError):
            pass

def main():
    parser = argparse.ArgumentParser()
    parser.add_argument('--bin', type=Path, default=ROOT/'target/debug/R')
    parser.add_argument('--json', type=Path)
    args = parser.parse_args()
    server = http.server.ThreadingHTTPServer(('127.0.0.1',0), Model)
    threading.Thread(target=server.serve_forever, daemon=True).start()
    results = []
    try:
        with tempfile.TemporaryDirectory(prefix='r-agent-recovery-') as tmp:
            for case, count, success in [('empty_then_denied',3,True), ('empty_then_all_denied',3,False), ('thinking',2,True), ('degenerate',2,False), ('stream_eof_then_complete',2,True), ('protocol_then_thinking',3,False), ('protocol_exhausts_each_model',5,False), ('protocol_then_two_truncations',5,True), ('truncated',3,False), ('truncated_then_complete',2,True), ('model_reentry_after_progress',6,True), ('recovery_epoch_after_tool_progress',5,True), ('source',4,True)]:
                Model.case, Model.requests = case, []
                workspace = Path(tmp)/case
                workspace.mkdir()
                (workspace/'guide.md').write_text('Only documentation\n')
                (workspace/'a.py').write_text('def run():\n    return 42\n')
                prompt = '请阅读代码，分析 a.py' if case == 'source' else 'answer briefly'
                env = dict(os.environ, R_AGENT_WEB_SEARCH_PROBE='', XDG_CONFIG_HOME=str(workspace/'config'))
                env.pop('R_AGENT_MCP_CONFIG', None)
                result = subprocess.run([str(args.bin.resolve()), '--provider','maas', '--base-url',f'http://127.0.0.1:{server.server_port}/v1','--model','primary','--fallback-models',('backup,third' if case.startswith('empty_then_') else 'backup'), '--workspace', str(workspace),'--max-steps','12',prompt],env=env,capture_output=True,text=True,timeout=15)
                requests = Model.requests
                expected_budgets = ({'truncated':[8192, 16384, 32768],
                                     'truncated_then_complete':[8192, 16384],
                                     'recovery_epoch_after_tool_progress':[8192, 16384, 8192, 16384, 32768],
                                     'protocol_then_two_truncations':[8192, 8192, 8192, 16384, 32768]}.get(case))
                checks = {'count':len(requests)==count, 'outcome':(result.returncode==0)==success,
                          'budget':([r['max_tokens'] for r in requests] == expected_budgets
                                    if expected_budgets else requests[0]['max_tokens']==8192)}
                if case.startswith('empty_then_'):
                    checks['models'] = [r['model'] for r in requests] == ['primary','backup','third']
                    checks['no_rejected_primary_retry'] = sum(r['model']=='primary' for r in requests) == 1
                    if case == 'empty_then_denied':
                        checks['recovered_answer'] = 'RECOVERED_AFTER_EMPTY_AND_401' in result.stdout
                    else:
                        checks['http_cause_preserved'] = '401' in result.stderr
                if case == 'truncated_then_complete':
                    checks['recovered_answer'] = 'RECOVERED_LONG_ANSWER' in result.stdout
                if case == 'stream_eof_then_complete':
                    checks['models'] = [r['model'] for r in requests] == ['primary','backup']
                if case == 'protocol_then_two_truncations':
                    checks['independent_recovery'] = 'RECOVERED_AFTER_PROTOCOL_AND_TRUNCATION' in result.stdout
                if case == 'model_reentry_after_progress':
                    checks['reentered_primary'] = 'RECOVERED_PRIMARY_REENTRY' in result.stdout
                    checks['models'] = [r['model'] for r in requests] == ['primary','primary','backup','backup','backup','primary']
                if case == 'recovery_epoch_after_tool_progress':
                    checks['fresh_epoch'] = 'RECOVERED_FRESH_EPOCH' in result.stdout
                if case in ('thinking','degenerate','protocol_then_thinking','protocol_exhausts_each_model','protocol_then_two_truncations'):
                    expected_models = (['primary','primary','backup','backup','backup'] if case=='protocol_then_two_truncations'
                                       else ['primary','primary','backup','backup','backup'] if case=='protocol_exhausts_each_model'
                                       else ['primary','primary','backup'] if case=='protocol_then_thinking'
                                       else ['primary','backup'])
                    checks['models'] = [r['model'] for r in requests] == expected_models
                if case == 'source':
                    checks['gate'] = 'a.py:1' in result.stdout and 'DONE WITHOUT SOURCE' not in result.stdout
                    checks['no_model_switch'] = all(r['model']=='primary' for r in requests)
                if case == 'degenerate':
                    checks['not_in_history'] = not any('end▁of▁repo' in m['content'] for r in requests[1:] for m in r['messages'])
                ok = all(checks.values())
                results.append({'case':case,'pass':ok,'checks':checks,'requests':len(requests),'stderr':result.stderr[-1500:]})
                print(f"{'PASS' if ok else 'FAIL'} {case} ({len(requests)} requests)",flush=True)
                if not ok:
                    print(result.stdout[-1500:], result.stderr[-1500:], checks)
    finally:
        server.shutdown()
    if args.json:
        args.json.write_text(json.dumps(results,ensure_ascii=False,indent=2))
    print(f"RESULT {sum(r['pass'] for r in results)}/{len(results)}",flush=True)
    raise SystemExit(0 if all(r['pass'] for r in results) else 1)
if __name__ == '__main__':
    main()
