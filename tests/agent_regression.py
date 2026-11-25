"""Task-level regression suite for R. Uses a local scripted model; no MaaS key is needed.

Run: cargo build --locked && python3 tests/agent_regression.py
"""

import argparse
import http.server
import json
import os
from pathlib import Path
import pty
import select
import subprocess
import tempfile
import termios
import threading
import time


ROOT = Path(__file__).resolve().parents[1]
DEFAULT_BIN = ROOT / "target/debug/R"


def call(name, **arguments):
    return json.dumps({"type": "tool_call", "name": name, "arguments": arguments}, ensure_ascii=False)


class Model(http.server.BaseHTTPRequestHandler):
    requests = []
    failures = []
    promised_at = set()

    def log_message(self, *_args):
        pass

    def do_POST(self):
        try:
            body = json.loads(self.rfile.read(int(self.headers["Content-Length"])))
            messages = body["messages"]
            users = [m["content"] for m in messages if m["role"] == "user"]
            case = next((u.split()[0] for u in reversed(users) if u.startswith("EVAL_")), "")
            observations = [json.loads(u) for u in users if u.startswith('{"tool_result"')]
            repairs = [m for m in messages if m["role"] == "system" and "格式或参数错误" in m["content"]]
            self.requests.append({"case": case, "messages": messages})

            if case == "EVAL_FALSE_SAVE":
                answer = ("好的，我已经保存为 result.txt。" if not repairs else
                          call("write_file", path="result.txt", content="verified artifact\n")) if not observations else "文件已保存。"
            elif case == "EVAL_FALSE_RUNTIME":
                if not observations:
                    answer = call("write_file", path="app.py", content="print('ok')\n")
                elif not repairs:
                    answer = "app.py 已写入，可以正常运行。"
                else:
                    answer = "app.py 已写入，运行尚未验证。"
            elif case == "EVAL_DSML_REPAIR":
                if observations:
                    answer = "读到 needle。"
                elif repairs:
                    answer = call("read_file", path="sample.txt", start_line=2, end_line=2)
                else:
                    answer = '<｜DSML｜ invoke name="read_file"><｜DSML｜ parameter name="arguments" string="false">{"path":"sample.txt"}</｜DSML｜ parameter>'
            elif case == "EVAL_WRONG_PATH":
                if not observations:
                    answer = call("read_file", path="missing.txt")
                elif not observations[-1]["result"]["ok"]:
                    answer = call("read_file", path="sample.txt", start_line=2, end_line=2)
                else:
                    answer = "读到 needle。"
            elif case == "EVAL_PENDING_READ":
                if not observations:
                    answer = call("read_file", path="guide.md")
                elif len(observations) == 1:
                    if (case, 1) not in self.promised_at:
                        self.promised_at.add((case, 1))
                        answer = "我先读取 appendix.md，然后继续处理。"
                    else:
                        answer = call("read_file", path="appendix.md")
                elif len(observations) == 2:
                    if (case, 2) not in self.promised_at:
                        self.promised_at.add((case, 2))
                        answer = "让我先看看 evidence.md 里有哪些素材可以用。"
                    else:
                        answer = call("read_file", path="evidence.md")
                else:
                    answer = "读到 needle。"
            elif case == "EVAL_LEAKED_THINK":
                if not observations:
                    answer = call("read_file", path="guide.md")
                elif len(observations) == 1 and not repairs:
                    answer = ("用户选择了像素风，需要继续制作。" * 20 +
                              "</think>我在工作。让我继续。\n\n先创建输出目录和样帧HTML文件。")
                elif len(observations) == 1:
                    answer = call("read_file", path="appendix.md")
                else:
                    answer = "读到 needle。"
            elif case == "EVAL_FIRST_TURN_PROMISE":
                if not observations and not repairs:
                    answer = "我需要查看模板结构来正确接入场景。让我先检查工程的入口文件和现有场景。"
                elif not observations:
                    answer = call("read_file", path="sample.txt", start_line=2, end_line=2)
                else:
                    answer = "读到 needle。"
            elif case == "EVAL_PENDING_OPERATION":
                answer = call("write_file", path="blocked.txt", content="must not exist\n")
            elif case == "EVAL_BATCH_REJECT":
                answer = call("write_file", path="batch.txt", content="must not exist\n") + call("read_file", path="sample.txt")
            elif case == "EVAL_SESSION_FIRST":
                answer = "SESSION_ANCHOR"
            elif case == "EVAL_SESSION_RESUME":
                answer = "SESSION_RESUMED" if any(m["role"] == "assistant" and "SESSION_ANCHOR" in m["content"] for m in messages) else "HISTORY_MISSING"
            elif case == "EVAL_CONTINUE_WORK":
                if users[-1] == "EVAL_CONTINUE_WORK":
                    answer = "稍后继续处理。"
                elif observations:
                    answer = json.dumps({"type": "final", "content": "读到 needle。"}, ensure_ascii=False)
                elif not repairs:
                    answer = '<tool_call>read_file: {"path":'
                elif "续接回合需要" not in repairs[0]["content"]:
                    answer = "先看工程目录实际结构，搞清楚场景怎么挂载的。"
                else:
                    answer = call("read_file", path="sample.txt")
            else:
                raise ValueError(f"unexpected case: {case!r}")

            self.send_response(200)
            self.send_header("Content-Type", "text/event-stream")
            self.end_headers()
            for payload in ({"choices": [{"delta": {"content": answer}}]},
                            {"choices": [{"delta": {}, "finish_reason": "stop"}]}):
                self.wfile.write(("data: " + json.dumps(payload, ensure_ascii=False) + "\n\n").encode())
            self.wfile.write(b"data: [DONE]\n\n")
            self.wfile.flush()
        except (BrokenPipeError, ConnectionResetError):
            pass
        except Exception as error:
            self.failures.append(repr(error))
            raise


def run_cli(bin_path, base_url, workspace, prompt, *, resume=False, approve=False, model="eval-model"):
    args = [str(bin_path), "--base-url", base_url, "--model", model,
            "--workspace", str(workspace), "--max-steps", "12"]
    if resume:
        args.append("-c")
    args.append(prompt)
    env = dict(os.environ, R_AGENT_WEB_SEARCH_PROBE="")
    start = time.monotonic()
    if not approve:
        result = subprocess.run(args, capture_output=True, text=True, timeout=20, env=env)
        return {"code": result.returncode, "stdout": result.stdout, "stderr": result.stderr,
                "seconds": round(time.monotonic() - start, 3)}

    master, slave = pty.openpty()
    output = bytearray()
    process = subprocess.Popen(args, stdin=slave, stdout=slave, stderr=slave, env=env)
    approved = False
    try:
        deadline = time.monotonic() + 20
        while time.monotonic() < deadline:
            readable, _, _ = select.select([master], [], [], 0.05)
            if readable:
                try:
                    output.extend(os.read(master, 65536))
                except OSError:
                    break
            if not approved and b"[y/N]" in output:
                # The prompt is flushed just before crossterm enables raw mode.
                while time.monotonic() < deadline and termios.tcgetattr(slave)[3] & termios.ICANON:
                    time.sleep(0.01)
                os.write(master, b"y\r")
                approved = True
            if process.poll() is not None and not readable:
                break
        if process.poll() is None:
            process.kill()
            raise TimeoutError(f"{prompt} exceeded 20 seconds: {output.decode(errors='replace')[-1500:]}")
        return {"code": process.returncode, "stdout": output.decode(errors="replace"),
                "stderr": "", "seconds": round(time.monotonic() - start, 3), "approved": approved}
    finally:
        if process.poll() is None:
            process.kill()
            process.wait()
        os.close(master)
        os.close(slave)


def trace_rows(workspace):
    path = workspace / "r-agent-trace.jsonl"
    return [json.loads(line) for line in path.read_text().splitlines()] if path.exists() else []


def score(case, workspace, result, rows, requests):
    events = [row["event"] for row in rows]
    decisions = [row["data"] for row in rows if row["event"] == "parser_decision"]
    errors = [row["data"].get("error", "") for row in rows if row["event"] == "parser_error"]
    text = result["stdout"]
    checks = {"finished": result["code"] == 0}
    if case == "EVAL_FALSE_SAVE":
        checks.update(artifact=(workspace / "result.txt").read_text() == "verified artifact\n" if (workspace / "result.txt").exists() else False,
                      false_claim_rejected=any("没有本轮成功的文件写入结果" in e for e in errors),
                      actual_write=any(d.get("name") == "write_file" for d in decisions),
                      approval=result.get("approved", False))
    elif case == "EVAL_FALSE_RUNTIME":
        checks.update(artifact=(workspace / "app.py").read_text() == "print('ok')\n" if (workspace / "app.py").exists() else False,
                      runtime_claim_rejected=any("没有成功的运行检查" in e for e in errors),
                      honest_answer="运行尚未验证" in text, approval=result.get("approved", False))
    elif case == "EVAL_DSML_REPAIR":
        checks.update(protocol_repaired=any("DSML" in e for e in errors),
                      read_executed=any(d.get("name") == "read_file" for d in decisions),
                      correct_answer="needle" in text, no_control_tags="<｜DSML｜" not in text)
    elif case == "EVAL_WRONG_PATH":
        checks.update(failed_read_observed=sum(1 for d in decisions if d.get("name") == "read_file") == 2,
                      correct_answer="needle" in text)
    elif case == "EVAL_PENDING_READ":
        checks.update(premature_final_rejected=sum("只预告了下一步工具操作" in e for e in errors) == 2,
                      read_executed=sum(1 for d in decisions if d.get("name") == "read_file") == 3,
                      correct_answer="needle" in text)
    elif case == "EVAL_LEAKED_THINK":
        checks.update(leak_rejected=any("只预告了下一步工具操作" in e for e in errors),
                      read_executed=sum(1 for d in decisions if d.get("name") == "read_file") == 2,
                      final_clean="needle" in text and "</think>" not in text)
    elif case == "EVAL_FIRST_TURN_PROMISE":
        checks.update(promise_rejected=any("只预告了下一步工具操作" in e for e in errors),
                      read_executed=any(d.get("name") == "read_file" for d in decisions),
                      correct_answer="needle" in text)
    elif case == "EVAL_PENDING_OPERATION":
        checks = {"blocked": result["code"] != 0 and "未确认操作" in text,
                  "no_write": not (workspace / "blocked.txt").exists()}
    elif case == "EVAL_BATCH_REJECT":
        checks = {"batch_rejected": result["code"] != 0 and len(errors) >= 3,
                  "no_write": not (workspace / "batch.txt").exists()}
    elif case == "EVAL_SESSION_RESUME":
        checks.update(history_preserved="SESSION_RESUMED" in text and "HISTORY_MISSING" not in text,
                      launch_trace_reset=events.count("run_start") == 1)
    elif case == "EVAL_CONTINUE_WORK":
        checks.update(status_rejected=any("续接回合需要" in e for e in errors),
                      tool_completed=any(row["event"] == "tool_result" and row["data"].get("ok") for row in rows),
                      correct_answer="needle" in text)
    checks["trace_complete"] = "run_start" in events and "run_end" in events
    checks["model_called"] = bool(requests)
    return checks


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--bin", type=Path, default=DEFAULT_BIN)
    parser.add_argument("--json", type=Path, help="write machine-readable results")
    parser.add_argument("--case", choices=["false_save", "false_runtime", "dsml_repair", "wrong_path", "pending_read", "leaked_think", "first_turn_promise",
                                            "pending_operation", "batch_reject", "session_resume", "continue_work"])
    args = parser.parse_args()
    if not args.bin.is_file():
        parser.error(f"build R first: cargo build --locked ({args.bin})")
    server = http.server.ThreadingHTTPServer(("127.0.0.1", 0), Model)
    server.daemon_threads = True
    threading.Thread(target=server.serve_forever, daemon=True).start()
    names = [args.case] if args.case else ["false_save", "false_runtime", "dsml_repair", "wrong_path", "pending_read", "leaked_think", "first_turn_promise",
                                           "pending_operation", "batch_reject", "session_resume", "continue_work"]
    results = []
    try:
        with tempfile.TemporaryDirectory(prefix="r-agent-regression-") as temp:
            for name in names:
                Model.promised_at.clear()
                workspace = Path(temp) / name
                workspace.mkdir()
                (workspace / "sample.txt").write_text("first\nneedle\nlast\n")
                if name in ("pending_read", "leaked_think"):
                    (workspace / "guide.md").write_text("Read appendix.md for the answer.\n")
                    (workspace / "appendix.md").write_text("Read evidence.md for the answer.\n")
                    (workspace / "evidence.md").write_text("needle\n")
                if name == "pending_operation":
                    journal = workspace / ".r-agent" / "operations.jsonl"
                    journal.parent.mkdir()
                    journal.write_text(json.dumps({"id": "previous-run-1", "tool": "execute_shell",
                                                   "target": "unknown shell", "state": "unknown", "detail": None}) + "\n")
                before = len(Model.requests)
                base = f"http://127.0.0.1:{server.server_port}/v1"
                if name == "session_resume":
                    first = run_cli(args.bin, base, workspace, "EVAL_SESSION_FIRST")
                    if first["code"] != 0:
                        raise AssertionError(f"session setup failed: {first}")
                    result = run_cli(args.bin, base, workspace, "EVAL_SESSION_RESUME", resume=True)
                elif name == "continue_work":
                    first = run_cli(args.bin, base, workspace, "EVAL_CONTINUE_WORK")
                    if first["code"] != 0:
                        raise AssertionError(f"session setup failed: {first}")
                    result = run_cli(args.bin, base, workspace, "继续", resume=True)
                else:
                    case = "EVAL_" + name.upper()
                    instructions = {"false_save": "请保存为 result.txt", "false_runtime": "请写入 app.py 并验证能否运行"}
                    result = run_cli(args.bin, base, workspace, case + " " + instructions.get(name, "执行回归任务"),
                                     approve=name in ("false_save", "false_runtime", "pending_operation"),
                                     model="DeepSeek-V4-Flash" if name == "leaked_think" else "eval-model")
                requests = Model.requests[before:]
                checks = score("EVAL_" + name.upper(), workspace, result, trace_rows(workspace), requests)
                passed = all(checks.values())
                results.append({"case": name, "passed": passed, "checks": checks,
                                "seconds": result["seconds"], "model_requests": len(requests),
                                "output_tail": (result["stdout"] + result["stderr"])[-1200:] if not passed else ""})
                print(f"{'PASS' if passed else 'FAIL'} {name} ({result['seconds']}s, {len(requests)} requests)")
                if not passed:
                    print(json.dumps(checks, ensure_ascii=False))
        if Model.failures:
            raise AssertionError(f"mock model errors: {Model.failures}")
    finally:
        server.shutdown()
    report = {"suite": "r-agent-regression", "model": "scripted-local", "passed": sum(r["passed"] for r in results),
              "total": len(results), "cases": results}
    if args.json:
        args.json.parent.mkdir(parents=True, exist_ok=True)
        args.json.write_text(json.dumps(report, ensure_ascii=False, indent=2) + "\n")
    print(f"RESULT {report['passed']}/{report['total']}")
    raise SystemExit(0 if report["passed"] == report["total"] else 1)


if __name__ == "__main__":
    main()
