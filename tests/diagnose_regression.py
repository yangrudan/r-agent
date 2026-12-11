"""Offline CLI + scripted model regression. No cluster, model key or network beyond localhost.

Run cargo build --locked, then python3 tests/diagnose_regression.py.
"""
import http.server
import json
import os
from pathlib import Path
import subprocess
import tempfile
import threading
import unittest

BIN = Path(__file__).resolve().parents[1] / "target/debug/R"


def tool(name, **arguments):
    return json.dumps(dict(type="tool_call", name=name, arguments=arguments))


class Handler(http.server.BaseHTTPRequestHandler):
    def log_message(self, *args):
        pass

    def do_POST(self):
        body = json.loads(self.rfile.read(int(self.headers["Content-Length"])))
        self.server.json_modes.append(body.get("response_format"))
        messages = body["messages"]
        state = json.loads(messages[1]["content"])
        if self.server.mode == "invalid":
            answer = tool("finish", hypotheses=[dict(cause="network", supports=["invented"], counters=[], missing=["peer stacks"], next_check="collect")], next_checks=["collect"])
        elif self.server.mode == "overrun" and not self.server.requests:
            answer = tool("execute_shell", command="touch MUST_NOT_EXIST") + tool("finish", hypotheses=[], next_checks=["collect"])
        elif self.server.mode == "shell":
            answer = tool("execute_shell", command="touch MUST_NOT_EXIST")
        else:
            results = [json.loads(m["content"]) for m in messages if m["role"] == "user" and '"tool_result"' in m["content"]]
            if not results:
                answer = tool("materials", offset=0, limit=20)
            elif len(results) == 1:
                material = results[0]["result"]["data"]["items"][0]["id"]
                answer = tool("read_evidence", material=material, start=1, lines=10)
            else:
                evidence = results[-1]["result"]["data"]["lines"][0]["id"]
                answer = tool("finish", hypotheses=[dict(cause="process failure needs peer confirmation", supports=[evidence], counters=[], missing=["peer progress"], next_check="compare rank 1 logs at step 42")], next_checks=["collect rank 1 stack and logs"])
        self.server.requests.append(state)
        self.send_response(200)
        self.send_header("Content-Type", "text/event-stream")
        self.end_headers()
        payload = {"choices": [{"delta": {"content": answer}, "finish_reason": "stop"}], "usage": {"prompt_tokens": 10, "completion_tokens": 10, "total_tokens": 20}}
        self.wfile.write(("data: " + json.dumps(payload) + "\n\ndata: [DONE]\n\n").encode())


class Diagnosis(unittest.TestCase):
    def setUp(self):
        self.temp = tempfile.TemporaryDirectory()
        self.root = Path(self.temp.name)
        self.server = http.server.ThreadingHTTPServer(("127.0.0.1", 0), Handler)
        self.server.mode = "valid"
        self.server.requests = []
        self.server.json_modes = []
        threading.Thread(target=self.server.serve_forever, daemon=True).start()
        self.case = self.run_cli("new", "--job", "j", "--run", "r1", "--symptom", "hang", "--expected-ranks", "10000").stdout.strip()
        self.log = self.root / "rank.log"
        self.log.write_text("2026-12-09T10:00:00+08:00 fatal process exit at step 42\nNCCL timeout\n")
        self.run_cli("import", self.case, str(self.log), "--run", "r1", "--batch", "initial", "--rank", "0")

    def tearDown(self):
        self.server.shutdown()
        self.server.server_close()
        self.temp.cleanup()

    def run_cli(self, *args, ok=True):
        env = dict(os.environ, MASS_API_KEY="", MASS_FALLBACK_MODELS="scripted-fallback", R_AGENT_WEB_SEARCH_PROBE="")
        result = subprocess.run([str(BIN), "--workspace", str(self.root), "--base-url", f"http://127.0.0.1:{self.server.server_port}/v1", "--model", "scripted", "--max-steps", "8", "diagnose", *args], env=env, text=True, capture_output=True, timeout=20)
        if ok:
            self.assertEqual(result.returncode, 0, result.stderr)
        else:
            self.assertNotEqual(result.returncode, 0, result.stdout)
        return result

    def state(self):
        return json.loads(self.run_cli("show", self.case, "--json").stdout)

    def test_evidence_loop_and_resume_with_new_material(self):
        self.run_cli("run", self.case)
        state = self.state()
        self.assertEqual(state["status"], "diagnosed_unconfirmed")
        self.assertEqual(len(self.server.requests), 3)
        ids = {e["id"] for e in state["evidence"]}
        self.assertIn(state["hypotheses"][0]["supports"][0], ids)
        self.assertIn("rank 1", self.run_cli("show", self.case).stdout)
        self.log.write_text("recovery step=43\n")
        self.run_cli("import", self.case, str(self.log), "--run", "r1", "--batch", "later", "--rank", "1")
        state = self.state()
        self.assertEqual(state["hypotheses"], [])
        self.assertEqual(len(state["superseded_hypotheses"]), 1)
        self.run_cli("run", self.case)
        self.assertEqual(self.state()["status"], "diagnosed_unconfirmed")
        self.assertTrue(self.server.requests[-1]["superseded_hypotheses_need_revalidation"])
        self.assertFalse((self.root / "r-agent-trace.jsonl").exists())

    def test_invalid_citations_are_rejected_and_state_is_recoverable(self):
        self.server.mode = "invalid"
        result = self.run_cli("run", self.case, ok=False)
        self.assertIn("连续三次", result.stderr)
        self.assertEqual(self.state()["status"], "incomplete")
        self.assertEqual(self.state()["hypotheses"], [])
        self.server.mode = "valid"
        self.run_cli("run", self.case)
        self.assertIsNone(self.state()["last_error"])

    def test_stream_overrun_recovers_and_never_executes_partial_tool(self):
        self.server.mode = "overrun"
        self.run_cli("run", self.case)
        state = self.state()
        self.assertEqual(state["status"], "diagnosed_unconfirmed")
        self.assertFalse((self.root / "MUST_NOT_EXIST").exists())
        self.assertTrue(any(run["name"] == "model_generation" and run["status"] == "rejected" for run in state["tool_runs"]))
        self.assertTrue(all(mode == {"type": "json_object"} for mode in self.server.json_modes))
        self.assertIsNone(state["last_error"])

    def test_model_cannot_execute_shell(self):
        self.server.mode = "shell"
        self.run_cli("run", self.case, ok=False)
        self.assertFalse((self.root / "MUST_NOT_EXIST").exists())
        self.assertIn("不允许工具", self.state()["last_error"])

    def test_manifest_and_adapter_fail_closed(self):
        manifest = self.root / "materials.json"
        manifest.write_text(json.dumps([dict(path="rank.log", kind="stack", rank=1)]))
        self.run_cli("import", self.case, "--run", "r1", "--batch", "manifest", "--manifest", str(manifest))
        before = len(self.state()["materials"])
        config = self.root / "adapter.json"
        config.write_text(json.dumps(dict(name="bad", program="/bin/false", args=[], timeout_secs=5)))
        self.run_cli("adapter", self.case, "--config", str(config), ok=False)
        state = self.state()
        self.assertEqual(state["tool_runs"][-1]["status"], "failed")
        self.assertEqual(len(state["materials"]), before)

    def test_successful_adapter_when_namespaces_available(self):
        probe = subprocess.run(["/usr/bin/bwrap", "--unshare-all", "--ro-bind", "/", "/", "--", "/bin/true"], capture_output=True)
        if probe.returncode:
            self.skipTest("kernel disallows Bubblewrap namespaces; fail-closed path tested separately")
        # /tmp is private in the sandbox, so place the wrapper content directly in
        # fixed python arguments, exactly as selected by the user configuration.
        script = "import json,pathlib; p=pathlib.Path('/tmp/output'); (p/'analysis.txt').write_text('fatal rank exit'); (p/'manifest.json').write_text(json.dumps([{'path':'analysis.txt','kind':'report','rank':0}]))"
        config = self.root / "adapter.json"
        config.write_text(json.dumps(dict(name="fixture", program="/usr/bin/python3", args=["-c", script], timeout_secs=5)))
        self.run_cli("adapter", self.case, "--config", str(config))
        state = self.state()
        self.assertEqual(state["tool_runs"][-1]["status"], "succeeded")
        self.assertEqual(len(state["materials"]), 2)


if __name__ == "__main__":
    unittest.main(verbosity=2)
