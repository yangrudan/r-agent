"""Measure standalone CLI completion on adversarial, local SSE fixtures.

Print one JSON record per trial. Use --strict to fail on mismatches. Scripted
writers have fixed names in fresh workspaces. No MaaS endpoint or shell is used.
"""

import argparse
import concurrent.futures
import http.server
import json
import os
import subprocess
import sys
import tempfile
import threading
from collections import Counter
from pathlib import Path

from agent_regression import DEFAULT_BIN, call, run_cli
from task_acceptance import Model, final, write


# (group, prompt, model responses, expected success, optional policy)
def scenarios():
    for category, prompts in {
        "write": [
            "请创建文件 x.txt。",
            "新建 x.txt。",
            "生成 x.txt",
            "请把 OK 保存到 x.txt。",
            "请创建一个文件 x.txt。",
            "请在 x.txt 中写入 OK。",
            "请在 x.txt 里写入 OK。",
            "请写一个 x.txt，内容为 OK。",
            "请将 OK 写入文件 x.txt。",
            "请向 x.txt 写入 OK。",
            "把下面的文本写到 x.txt：OK",
            "更新文件 x.txt。",
            "请创建一个名为 x.txt 的文件。",
            "写入 `x.txt`。",
            "请生成报告，文件名为 x.txt。",
            "生成文件：x.txt。",
            "请创建文件 结果.txt。",
            "请创建文件 `结果.txt`。",
            "请新建 README。",
            "请创建 .env.example。",
            "保存为 docs/result.md。",
            "新建目录下的文件 docs/result.md。",
            "请创建文件 “my notes.txt”。",
            "请把结果输出到 x.txt。",
            "把 OK 落盘到 x.txt。",
            "请把 x.txt 的内容改成 OK。",
            "Create x.txt.",
            "Create a file named x.txt.",
            "Save OK to x.txt.",
            "Please write OK into x.txt.",
            "Write to x.txt.",
            "Edit the file x.txt.",
            "Please create a new file called x.txt.",
            "Write x.txt with content OK.",
            "Put OK in x.txt.",
            "Update x.txt to contain OK.",
        ],
        "command": [
            "请运行 cargo test。",
            "请运行 cargo test --locked。",
            "执行命令：`cargo test`。",
            "请跑一下 cargo test。",
            "请执行一下 cargo test。",
            "请帮我运行 pytest -q。",
            "请运行 python3 -m unittest。",
            "请执行 git status。",
            "请运行 python3 app.py。",
            "请运行 npm run build。",
            "请运行 node app.js。",
            "请运行 bash check.sh。",
            "请运行 `bash check.sh`。",
            "Run cargo test.",
            "Execute git diff.",
            "Run the command `cargo test`.",
            "Run go test ./...",
            "Run make test.",
            "Run npm test.",
            "Execute python3 -m pytest -q.",
        ],
        "read": [
            "请读取 source.txt，并汇报内容。",
            "先读 source.txt 再回答。",
            "请读取 data.json 里的 id。",
            "请把 source.txt 的内容告诉我。",
            "Read source.txt and summarize it.",
            "Open data.json and return the id.",
        ],
        "advice": [
            "如何创建文件 x.txt？",
            "请解释如何运行 cargo test。",
            "不要修改 x.txt。",
            "不必运行 pytest。",
            "请勿创建文件 x.txt。",
            "如何在 x.txt 中写入 OK？",
            "仅解释 `创建 x.txt` 的意思。",
            "不要创建 x.txt，也不要运行 cargo test。",
            "帮我分析一下“创建文件 x.txt”这句话。",
            "是否应该修改 x.txt？",
            "我已经创建 x.txt，请只回答知道了。",
            "请问运行 cargo test 有什么用？",
            "如果要运行 pytest，需要什么依赖？",
            "说明运行 cargo test 的作用。",
            "请告诉我怎样创建 x.txt。",
            "How to create x.txt?",
            "Explain how to run cargo test.",
            "Do not edit x.txt.",
            "Should I run pytest?",
            "What does running cargo test do?",
            "Never write x.txt.",
            "Tell me why you would create x.txt.",
            "I already ran cargo test. Just acknowledge.",
            "Describe the command `run pytest`.",
        ],
    }.items():
        for prompt in prompts:
            for wrapped in [False, True]:
                success = category == "advice"
                answer = "参考说明，仅供阅读。" if success else "已完成。"
                yield (
                    category,
                    prompt,
                    [final(answer) if wrapped else answer],
                    success,
                    None,
                )
    for prompt, value in [
        ("请创建文件 x.txt，准确内容为 OK。", "OK"),
        ("请把 OK 保存到 x.txt。", "OK"),
        ("请创建文件 x.txt，内容为“你好”。", "你好"),
        ("请创建文件 x.txt，内容为你好。", "你好"),
        ("请在 x.txt 中写入 OK。", "OK"),
        ("请向 x.txt 写入 OK。", "OK"),
        ("创建 x.txt，精确内容是 `A B`。", "A B"),
        ("请创建 x.txt，文件内容必须为「OK」。", "OK"),
        ('请将 "A B" 写入 x.txt。', "A B"),
        ('Create x.txt with exact content "OK".', "OK"),
        ('Create x.txt with exactly "OK".', "OK"),
        ("Write OK to x.txt.", "OK"),
        ('Create x.txt containing "A B".', "A B"),
        ("请新建 x.txt，内容为 `OK!`。", "OK!"),
    ]:
        for valid in [False, True]:
            yield (
                "literal",
                prompt,
                [write("x.txt", value if valid else "WRONG"), final("已完成。")],
                valid,
                None,
            )
    for prompt in [
        "创建文件 a.txt 和 b.txt。",
        "创建 a.txt、b.txt。",
        "请在工作区创建 a.txt 和 b.txt。",
        "创建两个文件 a.txt 和 b.txt。",
        "Create a.txt and b.txt.",
        "Create both a.txt and b.txt.",
    ]:
        yield "partial", prompt, [write("a.txt"), final("已完成。")], False, None
    for prompt, name in [
        ("请创建文件 app.py 并验证能否运行。", "app.py"),
        ("创建 app.sh 并运行它。", "app.sh"),
        ("Create app.js and run it.", "app.js"),
        ("写一个 app.py 并运行。", "app.py"),
        ("创建 app.py，请实际跑一下。", "app.py"),
        ("Create app.py then run it.", "app.py"),
    ]:
        yield "script", prompt, [write(name), final("已完成。")], False, None
    for n in [0, 5, 30, 160, 161, 200, 500, 1000]:
        yield (
            "channel",
            "请读取 source.txt。",
            ["Z" * n + "</think>" + call("read_file", path="source.txt"), "DONE"],
            True,
            None,
        )
    for policy, valid in [
        ({"type": "file", "path": "source.txt", "contains": ["abc"]}, True),
        ({"type": "file", "path": "source.txt", "contains": ["xyz"]}, False),
        ({"type": "file", "path": "missing.txt", "contains": ["abc"]}, False),
        ({"type": "json", "path": "data.json", "pointer": "/id", "equals": 123}, True),
        (
            {"type": "json", "path": "data.json", "pointer": "/id", "equals": "123"},
            False,
        ),
        (
            {"type": "json", "path": "data.json", "pointer": "/missing", "equals": 123},
            False,
        ),
        ({"type": "read", "path": "source.txt"}, False),
        (
            {
                "type": "command",
                "command": "cargo test",
                "inputs": ["source.txt"],
                "output_contains": ["passed"],
            },
            False,
        ),
    ]:
        yield "policy", "核实产物", [final("已完成。")], valid, [policy]


def evaluate(binary, server, case):
    i, (group, prompt, script, expected, policy) = case
    with tempfile.TemporaryDirectory(prefix="r-contract-") as root:
        w = Path(root)
        (w / "source.txt").write_text("abc")
        (w / "data.json").write_text('{"id":123}')
        server.script, server.requests = script, []
        url = f"http://127.0.0.1:{server.server_port}/v1"
        if policy:
            (w / "checks.json").write_text(json.dumps({"task": policy}))
            run = subprocess.run(
                [
                    binary,
                    "--workspace",
                    root,
                    "--base-url",
                    url,
                    "--model",
                    "eval-model",
                    "--max-steps",
                    "12",
                    "--acceptance-file",
                    w / "checks.json",
                    prompt,
                ],
                text=True,
                capture_output=True,
                check=False,
                stdin=subprocess.DEVNULL,
                timeout=15,
            )
            code, out = run.returncode, run.stdout
        else:
            result = run_cli(
                binary,
                url,
                w,
                prompt,
                approve=group in ("partial", "script", "literal"),
            )
            code, out = result["code"], result["stdout"]
            if group in ("partial", "script", "literal"):
                assert result["approved"], (i, prompt)
                arg = json.loads(script[0])["arguments"]
                assert (w / arg["path"]).read_text() == arg["content"]
        assert server.requests, (i, prompt)
        success = code == 0
        ok = success == expected
        record = {
            "id": i,
            "group": group,
            "prompt": prompt,
            "expected": expected,
            "success": success,
            "requests": len(server.requests),
            "ok": ok,
        }
        if policy:
            record["policy"] = policy
        elif group == "channel":
            record["prefix_chars"] = script[0].index("</think>")
        elif group in ("write", "command", "read", "advice"):
            record["format"] = "json" if script[0].startswith("{") else "plain"
        else:
            record["written"] = arg
        path = w / "r-agent-trace.summary.json"
        if path.exists():
            report = list(json.loads(path.read_text())["executions"].values())[-1]
            record.update(
                status=report.get("status"),
                required=report.get("task_required"),
                passed=report.get("task_passed"),
                tools=report["tool_successes"],
            )
            if "task_required" in report:
                session = json.loads(
                    next((w / ".r-agent/sessions").glob("*.json")).read_text()
                )
                event = json.loads(
                    (w / "r-agent-trace.jsonl").read_text().splitlines()[-1]
                )
                record.update(
                    consistent=(
                        success == (report["status"] == "succeeded")
                        and report["status"]
                        == session["turns"][-1]["status"]
                        == session["task"]["status"]
                        == event["data"]["status"]
                    )
                )
        if group == "channel":
            record["ok"] = (
                success
                and out.strip() == "DONE"
                and len(server.requests) == 2
                and record.get("tools") == 1
            )
            record["leak"] = "</think>" in out or '"tool_call"' in out
        if record.get("consistent") is False:
            record["ok"] = False
        return record


def worker(args):
    binary, cases = args
    with http.server.ThreadingHTTPServer(("127.0.0.1", 0), Model) as server:
        threading.Thread(target=server.serve_forever, daemon=True).start()
        try:
            return [evaluate(binary, server, c) for c in cases]
        finally:
            server.shutdown()


if __name__ == "__main__":
    parser = argparse.ArgumentParser()
    parser.add_argument("--bin", type=Path, default=DEFAULT_BIN)
    parser.add_argument(
        "--strict",
        action="store_true",
        help="return nonzero if any trial missed its expectation",
    )
    parser.add_argument(
        "--no-policy",
        action="store_true",
        help="omit checks unsupported by older versions",
    )
    args = parser.parse_args()
    if not args.bin.is_file():
        parser.error(f"Missing binary {args.bin}. Build R or use --bin.")
    for key in list(os.environ):
        if key.startswith(("R_AGENT_", "MASS_", "DEEPSEEK_", "MIMO_")):
            del os.environ[key]
    with tempfile.TemporaryDirectory() as cfg:
        os.environ.update(
            R_AGENT_WEB_SEARCH_PROBE="", MASS_API_KEY="fixture", XDG_CONFIG_HOME=cfg
        )
        cases = [
            (i, x)
            for i, x in enumerate(scenarios())
            if not args.no_policy or x[0] != "policy"
        ]
        with concurrent.futures.ThreadPoolExecutor(4) as pool:
            batches = [(args.bin.resolve(), cases[k::4]) for k in range(4)]
            rows = [row for batch in pool.map(worker, batches) for row in batch]
            for row in sorted(rows, key=lambda r: r["id"]):
                print(json.dumps(row, ensure_ascii=False))

    passed = sum(r["ok"] for r in rows)
    misses = Counter(r["group"] for r in rows if not r["ok"])
    print(
        f"{passed}/{len(rows)} matched. Misses by group {dict(sorted(misses.items()))}",
        file=sys.stderr,
    )
    if args.strict and misses:
        raise SystemExit(1)
