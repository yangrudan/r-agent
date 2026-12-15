"""Offline adversarial CLI tests. Run cargo build --locked, then python3 tests/task_acceptance.py."""
import argparse
import http.server
import json
import os
import signal
from pathlib import Path
import subprocess
import tempfile
import threading

from agent_regression import DEFAULT_BIN, call, run_cli, trace_rows


def final(content, **extra):
    return json.dumps(dict(type="final", content=content, **extra), ensure_ascii=False)


def write(name, content="OK"):
    return call("write_file", path=name, content=content)


class Model(http.server.BaseHTTPRequestHandler):
    def log_message(self, *_):
        pass

    def do_POST(self):
        fixture = self.server
        request = json.loads(self.rfile.read(int(self.headers["Content-Length"])))
        assert request["stream"]
        i = len(fixture.requests)
        fixture.requests.append(request)
        answer = fixture.script[min(i, len(fixture.script) - 1)]
        if answer is None:
            # A connected stream is held open until the CLI acknowledges SIGINT.
            fixture.started.set()
            fixture.release.wait(timeout=12)
            return
        if callable(answer):
            answer = answer()
        self.send_response(200)
        self.send_header("Content-Type", "text/event-stream")
        self.end_headers()
        # Split output in the middle of the claim. No unvalidated fragment may
        # escape even if the first event could form a plausible final answer.
        cut = max(len(answer) // 2, 1)
        for piece in [answer[:cut], answer[cut:], None]:
            choice = {"delta": {"content": piece}} if piece else {"delta": {}, "finish_reason": "stop"}
            self.wfile.write(("data: " + json.dumps({"choices": [choice]}) + "\n\n").encode())
            self.wfile.flush()
        self.wfile.write(b"data: [DONE]\n\n")


def suite(binary, root, server):
    base = f"http://127.0.0.1:{server.server_port}/v1"
    count = 0

    def check(name, prompt, script, status, *, approve=False, resume=False, hidden=None,
              policy=None, expected=None, steps=12):
        nonlocal count
        workspace = root / name
        workspace.mkdir(exist_ok=True)
        server.script, server.requests = script, []
        if approve:
            result = run_cli(binary, base, workspace, prompt, approve=True, resume=resume)
            code, displayed = result["code"], result["stdout"]
            assert result["approved"], (name, displayed)
        else:
            args = [str(binary), "--workspace", str(workspace), "--base-url", base,
                    "--model", "fixture", "--max-steps", str(steps)]
            if resume:
                args.append("-c")
            if policy:
                path = workspace / "accept.json"
                path.write_text(json.dumps({"task": policy}))
                args.extend(["--acceptance-file", str(path)])
            if status == "cancelled":
                server.started, server.release = threading.Event(), threading.Event()
                with subprocess.Popen([*args, prompt], stdin=subprocess.DEVNULL, stdout=subprocess.PIPE,
                                      stderr=subprocess.PIPE, text=True) as process:
                    try:
                        assert server.started.wait(timeout=5), "model request not received"
                        process.send_signal(signal.SIGINT)
                        displayed, diagnostics = process.communicate(timeout=5)
                        code = process.returncode
                    finally:
                        server.release.set()
                        if process.poll() is None:
                            process.kill()
            else:
                run = subprocess.run([*args, prompt], stdin=subprocess.DEVNULL, capture_output=True,
                                     text=True, timeout=15)
                code, displayed, diagnostics = run.returncode, run.stdout, run.stderr
            if status != "succeeded":
                assert not displayed, (name, displayed, diagnostics)
        rows = trace_rows(workspace)
        summary = json.loads((workspace / "r-agent-trace.summary.json").read_text())
        report = summary["executions"][rows[-1]["run_id"]]
        session = json.loads(next((workspace / ".r-agent/sessions").glob("*.json")).read_text())
        turn = session["turns"][-1]
        assert (code == 0) == (status == "succeeded"), (name, code, displayed, turn)
        assert rows[-1]["event"] == "run_end"
        for observed in [rows[-1]["data"]["status"], report["status"], turn["status"], session["task"]["status"]]:
            assert observed == status, (name, observed, report, turn)
        if expected:
            assert (report["task_passed"], report["task_required"]) == expected, (name, report)
        if hidden:
            assert hidden not in displayed and hidden not in turn["content"], (name, displayed, turn)
            assert all(hidden not in msg.get("Assistant", "") for msg in session["history"])
        assert 1 <= len(server.requests) <= steps, name
        count += 1
        print("PASS", name, status, len(server.requests), "requests")
        return displayed

    save = "请把 OK 保存到 result.txt。"
    both = "请创建文件 a.txt 和 b.txt，内容均为 OK。"
    exact = "请创建文件 a.txt，准确内容为 OK。"
    missing = "已完成，文件位于 result.txt。"
    for name, answer in [("no-write", missing), ("json-no-write", final(missing))]:
        check(name, save, [answer], "failed", hidden=missing, expected=(0, 1))
        assert not (root / name / "result.txt").exists()
    check("missing-output", both, [write("a.txt"), "已完成 a.txt 和 b.txt。"], "partial",
          approve=True, hidden="已完成 a.txt", expected=(1, 2))
    assert not (root / "missing-output/b.txt").exists()
    assert (root / "missing-output/a.txt").read_text() == "OK"
    check("bad-bytes", exact, [write("a.txt", "NO"), "已完成 a.txt。"], "failed",
          approve=True, hidden="已完成 a.txt", expected=(0, 1))
    assert (root / "bad-bytes/a.txt").read_text() == "NO"
    check("fake-tests", "请运行 cargo test，汇报结果。", ["全部测试通过。"],
          "failed", hidden="全部测试通过", expected=(0, 1))

    check("cancelled", save, [None], "cancelled")
    check("claimed-status", save, [final("已完成", status="succeeded")], "failed", hidden="已完成")
    check("fabricated-partial", both, [final("a.txt 已生成", status="partial")], "failed")
    check("reported-partial", both, [write("a.txt"), final("尚缺 b.txt", status="partial")],
          "partial", approve=True, expected=(1, 2))
    check("denied", save, [write("result.txt")], "blocked", expected=(0, 1))
    assert len(server.requests) == 1 and not (root / "denied/result.txt").exists()
    check("blocked", save, [final("目标目录不可写", status="blocked")], "blocked")
    check("waiting", save, [final("请确认路径？", status="needs_input")], "needs_input")
    check("waiting", "路径没问题", [missing], "failed", resume=True, expected=(0, 1))
    check("waiting", "继续", [write("result.txt"), final("写入完成")], "succeeded",
          approve=True, resume=True, expected=(1, 1))
    assert (root / "waiting/result.txt").read_text() == "OK"
    # Same path, same bytes and same session, but a new task needs its own evidence.
    check("waiting", save, [missing], "failed", resume=True, expected=(0, 1))
    check("wrong-path", save, [write("other.txt"), missing], "failed", approve=True,
          hidden=missing, expected=(0, 1))

    def changed():
        (root / "stale/a.txt").write_text("user edit")
        return "COMPLETED_NO_CHECK"

    check("stale", exact, [write("a.txt"), changed], "failed", approve=True,
          hidden="COMPLETED_NO_CHECK", expected=(0, 1))
    assert (root / "stale/a.txt").read_text() == "user edit"
    delivered = check("repaired", save, ["已保存到 result.txt。", write("result.txt"),
                      final("FINAL_ACCEPTED")], "succeeded", approve=True,
                      hidden="已保存到 result.txt。", expected=(1, 1))
    assert delivered.count("FINAL_ACCEPTED") == 1
    assert (root / "repaired/result.txt").read_text() == "OK"
    assert len(server.requests) == 3
    check("policy", "核实产物", ["done"], "failed", expected=(0, 1),
          policy=[{"type": "file", "path": "missing.txt", "contains": ["expected"]}])
    (root / "policy/exists.txt").write_text("expected")
    check("policy", "核实产物", ["done"], "succeeded", expected=(1, 1),
          policy=[{"type": "file", "path": "exists.txt", "contains": ["expected"]}])
    reply = check("plain", "如何运行 cargo test？不要修改 a.txt。", ["使用 cargo test。"],
                  "succeeded", expected=(0, 0))
    assert len(server.requests) == 1 and reply.strip() == "使用 cargo test。"
    print(f"RESULT {count}/{count}")


if __name__ == "__main__":
    parser = argparse.ArgumentParser()
    parser.add_argument("--bin", type=Path, default=DEFAULT_BIN)
    options = parser.parse_args()
    with tempfile.TemporaryDirectory(prefix="r-task-") as tmp:
        for key in list(os.environ):
            if key.startswith(("R_AGENT_", "MASS_", "DEEPSEEK_", "MIMO_")):
                del os.environ[key]
        os.environ.update(R_AGENT_WEB_SEARCH_PROBE="", MASS_API_KEY="fixture", XDG_CONFIG_HOME=tmp)
        with http.server.ThreadingHTTPServer(("127.0.0.1", 0), Model) as server:
            threading.Thread(target=server.serve_forever, daemon=True).start()
            try:
                suite(options.bin.resolve(), Path(tmp), server)
            finally:
                server.shutdown()
