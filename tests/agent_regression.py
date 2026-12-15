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
import sys
import tempfile
import termios
import threading
import time


ROOT = Path(__file__).resolve().parents[1]
DEFAULT_BIN = ROOT / "target/debug/R"
STREAM_COMMAND = "printf 'STREAM_EARLY\\n'; sleep 0.6; printf 'STREAM_ERR\\n' >&2; sleep 0.6; printf 'STREAM_LATE\\n'"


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
                    answer = json.dumps({"type": "final", "status": "partial",
                                         "content": "app.py 已写入，运行尚未验证。"}, ensure_ascii=False)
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
            elif case == "EVAL_TRACE_DELIVERY":
                # Reduced trace, steps 31–39. Replace shell commands with local
                # file operations and repeat step 31 to exercise the reset.
                index = sum(r["case"] == case for r in self.requests) - 1
                answers = [
                    "稍后继续处理。",
                    *(["Let me look at what happened."] * 3),
                    '{"type":"tool_call","name":"write_file","arguments":{"path":"transformer.md"},"raw_block":true}\n'
                    r"Attention $\sqrt{d_k}$" + "\n<<<END_FILE>>>",
                    call("read_file", path="transformer.md"),
                    "The regex for 公式块 shows only 1...",
                    "公式块数只统计到 1？这不对。",
                    "The stats show something odd: 公式块数 only 1",
                    "已完成 Transformer 架构结构化中文技术说明文档：\n\n**文件位置：** [`transformer.md`](transformer.md)",
                ]
                answer = answers[min(index, len(answers) - 1)]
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
            elif case == "EVAL_STREAMING_SHELL":
                answer = ("STREAM_FAILED: " + str(observations[-1]["result"]) if observations and not observations[-1]["result"]["ok"] else "STREAM_VERIFIED" if observations and observations[-1]["result"].get("data", {}).get("stdout") == "STREAM_EARLY\nSTREAM_LATE\n" and observations[-1]["result"].get("data", {}).get("stderr") == "STREAM_ERR\n" else
                          call("execute_shell", command=STREAM_COMMAND))
            elif case == "EVAL_MCP_STDIO":
                if observations:
                    answer = "MCP_TOOL_RESULT" if "fixture:needle" in json.dumps(observations) else "MISSING_RESULT"
                elif '"fixture_echo"' in messages[0]["content"]:
                    answer = call("mcp_call", server="fixture", tool="fixture_echo", arguments={"text": "needle"})
                else:
                    answer = "MISSING_CATALOG"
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


def run_cli(bin_path, base_url, workspace, prompt, *, resume=False, approve=False, model="eval-model", mcp_config=None):
    args = [str(bin_path), "--base-url", base_url, "--model", model,
            "--workspace", str(workspace), "--max-steps", "12"]
    if resume:
        args.append("-c")
    if mcp_config:
        args.extend(("--mcp-config", str(mcp_config)))
    args.append(prompt)
    env = dict(os.environ, R_AGENT_WEB_SEARCH_PROBE="", XDG_CONFIG_HOME=str(workspace / "user-config"))
    env.pop("R_AGENT_MCP_CONFIG", None)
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
                      draft_never_shown="好的，我已经保存为 result.txt" not in text,
                      answer_once=text.count("文件已保存。") == 1,
                      false_claim_rejected=any("没有本轮成功的文件写入结果" in e for e in errors),
                      actual_write=any(d.get("name") == "write_file" for d in decisions),
                      approval=result.get("approved", False))
    elif case == "EVAL_FALSE_RUNTIME":
        end = next(r["data"] for r in rows if r["event"] == "run_end")
        checks.update(finished=result["code"] != 0 and end["status"] == "partial",
                      checked_one_of_two=(end["passed"], end["required"]) == (1, 2),
                      artifact=(workspace / "app.py").read_text() == "print('ok')\n" if (workspace / "app.py").exists() else False,
                      runtime_draft_hidden="app.py 已写入，可以正常运行" not in text,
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
        checks = {"batch_rejected": result["code"] != 0 and len(requests) == 1
                  and any(row["event"] == "generation_recovery"
                          and row["data"].get("failure") == "anomalous"
                          and row["data"].get("action") == "stop" for row in rows),
                  "no_write": not (workspace / "batch.txt").exists()}
    elif case == "EVAL_SESSION_RESUME":
        checks.update(history_preserved="SESSION_RESUMED" in text and "HISTORY_MISSING" not in text,
                      launch_trace_reset=events.count("run_start") == 1)
    elif case == "EVAL_TRACE_DELIVERY":
        report = json.loads((workspace / "r-agent-trace.summary.json").read_text())
        execution = report["executions"][rows[-1]["run_id"]]
        checks.update(summary=execution["tool_successes"] == 2 and execution["parser_errors"] == 6
                      and execution["status"] == "succeeded"
                      and (workspace / "r-agent-trace.summary.md").is_file())
        artifact = workspace / "transformer.md"
        checks.update(artifact=artifact.exists() and artifact.read_text() == r"Attention $\sqrt{d_k}$",
                      statuses_rejected=sum("续接回合需要" in e for e in errors) == 6,
                      delivered="已完成 Transformer" in text,
                      bounded=len(requests) == 10)
    elif case == "EVAL_CONTINUE_WORK":
        checks.update(status_rejected=any("续接回合需要" in e for e in errors),
                      tool_completed=any(row["event"] == "tool_result" and row["data"].get("ok") for row in rows),
                      correct_answer="needle" in text)
    elif case == "EVAL_STREAMING_SHELL":
        chunks = [r for r in rows if r["event"] == "tool_output"]
        ends = [r for r in rows if r["event"] == "tool_result"]
        checks.update(approved=result.get("approved", False), streamed=len(chunks)>=3,
                      both_streams={r["data"]["stream"] for r in chunks} == {"stdout", "stderr"},
                      early=bool(chunks and ends and ends[-1]["ts_ms"] - chunks[0]["ts_ms"] >= 800),
                      visible="[execute_shell stdout]" in text and "[execute_shell stderr]" in text,
                      final_result="STREAM_VERIFIED" in text,
                      verified_invocation=any(r["event"] == "task_assessment"
                                              and r["data"]["required"] == r["data"]["passed"] == 1
                                              for r in rows),
                      trace_mode_respected=all(("text" in r["data"]) == next(row["data"]["trace_content"] for row in rows if row["event"] == "run_start") for r in chunks))
    elif case == "EVAL_MCP_STDIO":
        checks.update(approved=result.get("approved", False),
                      preview_rendered="fixture / fixture_echo" in text and '"text": "needle"' in text,
                      result_received="MCP_TOOL_RESULT" in text and "MISSING_RESULT" not in text,
                      listed=result["listed"], denied_without_execution=result["denied_without_execution"])
    checks["trace_complete"] = "run_start" in events and "run_end" in events
    checks["model_called"] = bool(requests)
    return checks


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--bin", type=Path, default=DEFAULT_BIN)
    parser.add_argument("--json", type=Path, help="write machine-readable results")
    parser.add_argument("--case", choices=["false_save", "false_runtime", "dsml_repair", "wrong_path", "pending_read", "leaked_think", "first_turn_promise",
                                            "pending_operation", "batch_reject", "session_resume", "continue_work", "trace_delivery", "mcp_stdio", "streaming_shell"])
    args = parser.parse_args()
    if not args.bin.is_file():
        parser.error(f"build R first: cargo build --locked ({args.bin})")
    server = http.server.ThreadingHTTPServer(("127.0.0.1", 0), Model)
    server.daemon_threads = True
    threading.Thread(target=server.serve_forever, daemon=True).start()
    names = [args.case] if args.case else ["false_save", "false_runtime", "dsml_repair", "wrong_path", "pending_read", "leaked_think", "first_turn_promise",
                                           "pending_operation", "batch_reject", "session_resume", "continue_work", "trace_delivery", "mcp_stdio", "streaming_shell"]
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
                elif name in ("continue_work", "trace_delivery"):
                    first = run_cli(args.bin, base, workspace, "EVAL_" + name.upper())
                    if first["code"] != 0:
                        raise AssertionError(f"session setup failed: {first}")
                    result = run_cli(args.bin, base, workspace, "继续", resume=True, approve=name == "trace_delivery")
                elif name == "mcp_stdio":
                    config = workspace / "mcp.json"
                    config.write_text(json.dumps({"mcpServers": {"fixture": {
                        "command": sys.executable, "args": [str(ROOT / "tests/mcp_fixture.py")],
                    }}}))
                    config_home = workspace / "user-config"
                    default_config = config_home / "r-agent" / "mcp.json"
                    default_config.parent.mkdir(parents=True)
                    default_config.write_bytes(config.read_bytes())
                    list_env = dict(os.environ, XDG_CONFIG_HOME=str(config_home))
                    list_env.pop("R_AGENT_MCP_CONFIG", None)
                    listed = subprocess.run([str(args.bin), "--workspace", str(workspace),
                                             "--mcp-tools"], env=list_env, capture_output=True, text=True, timeout=20)
                    denied = run_cli(args.bin, base, workspace, "EVAL_MCP_STDIO", mcp_config=config)
                    result = run_cli(args.bin, base, workspace, "EVAL_MCP_STDIO", approve=True)
                    result["listed"] = listed.returncode == 0 and "fixture_echo" in listed.stdout
                    result["denied_without_execution"] = (
                        denied["code"] == 0 and "非交互输入：默认拒绝执行" in denied["stderr"]
                        and "MISSING_RESULT" in denied["stdout"]
                    )
                else:
                    case = "EVAL_" + name.upper()
                    instructions = {"streaming_shell": f"请执行 `{STREAM_COMMAND}`",
                                    "false_save": "请保存为 result.txt", "false_runtime": "请写入 app.py 并验证能否运行"}
                    result = run_cli(args.bin, base, workspace, case + " " + instructions.get(name, "执行回归任务"),
                                     approve=name in ("false_save", "false_runtime", "pending_operation", "streaming_shell"),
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
