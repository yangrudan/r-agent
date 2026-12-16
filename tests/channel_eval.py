"""Replay synthetic SSE to measure how chunk boundaries affect final text and tool calls.

Writes CSV to stdout. No HTTP requests or tool execution. Use --strict to
fail if any reassembled answer, preview, or literal explanation is incorrect.
"""

import argparse
import concurrent.futures
import csv
import itertools
import json
import os
import subprocess
import sys
import tempfile
from pathlib import Path

from agent_regression import DEFAULT_BIN


def cases():
    call = '{"type":"tool_call","name":"read_file","arguments":{"path":"source.txt"}}'
    models = ("GLM-5.3", "DeepSeek-V4.1-Flash", "Kimi-K3.1-Pro", "021SFM-236B-Instruct")
    for model, length, mode, target in itertools.product(
        models, (16, 160, 200, 512), ("orphan", "paired", "literal"), ("tool", "answer")
    ):
        prefix = "Z" * length
        if mode == "literal":
            # Documentation must preserve the tag and sample call verbatim.
            example = f"示例：`{call}`" if target == "tool" else "DONE"
            content = f"说明：{prefix}用 `</think>` 标记思考结束。{example}"
        else:
            opening = "<think>" if mode == "paired" else ""
            suffix = call if target == "tool" else "DONE"
            content = f"{opening}{prefix}</think>{suffix}"
        for size in (1, 4, 15, 32, 64, 128, 2048):
            yield model, length, mode, target, content, size


def replay(binary, case):
    model, length, mode, target, content, size = case
    chunks = [content[i : i + size] for i in range(0, len(content), size)]
    raw = (
        "".join(
            "data: "
            + json.dumps({"choices": [{"delta": {"content": c}}]}, ensure_ascii=False)
            + "\n\n"
            for c in chunks
        )
        + 'data: {"choices":[{"delta":{},"finish_reason":"stop"}]}\n\ndata: [DONE]\n\n'
    )
    rows = [
        {"event": "model_request", "request_id": "q", "data": {"model": model}},
        {
            "event": "sse_capture",
            "request_id": "q",
            "data": {"hex": raw.encode().hex(), "complete": True, "truncated": False},
        },
    ]
    with tempfile.TemporaryDirectory() as w:
        p = Path(w) / "input.jsonl"
        p.write_text("".join(json.dumps(r) + "\n" for r in rows))
        reply = json.loads(
            subprocess.check_output(
                [
                    binary,
                    "--workspace",
                    w,
                    "--replay",
                    p,
                    "--base-url",
                    "invalid-and-offline",
                ],
                cwd=w,
                timeout=5,
                env=dict(
                    os.environ,
                    R_AGENT_WEB_SEARCH_PROBE="",
                    XDG_CONFIG_HOME=w,
                    MASS_API_KEY="fixture",
                ),
            )
        )
        assert (
            reply["tools_executed"] is False and not (Path(w) / "source.txt").exists()
        )
        action = reply.get("action", {})
        kind = action.get("kind", "error")
        if mode == "literal":
            ok = kind == "final" and action["content"] == content
        elif target == "tool":
            ok = (
                kind == "tool_preview_only"
                and action["call"]["name"] == "read_file"
                and action["call"]["arguments"] == {"path": "source.txt"}
            )
        else:
            ok = kind == "final" and action["content"] == "DONE"
        leak = mode != "literal" and kind == "final" and "</think>" in action["content"]
        return [model, length, mode, target, size, kind, ok, leak]


if __name__ == "__main__":
    parser = argparse.ArgumentParser()
    parser.add_argument("--bin", type=Path, default=DEFAULT_BIN)
    parser.add_argument(
        "--strict",
        action="store_true",
        help="return nonzero if any trial missed its expectation",
    )
    args = parser.parse_args()
    if not args.bin.is_file():
        parser.error(f"Missing binary {args.bin}. Build R or use --bin.")
    binary = args.bin.resolve()
    with concurrent.futures.ThreadPoolExecutor(5) as pool:
        writer = csv.writer(sys.stdout, lineterminator="\n")
        writer.writerow(
            [
                "model",
                "length",
                "mode",
                "type",
                "chars_per_chunk",
                "action",
                "ok",
                "leak",
            ]
        )
        rows = list(pool.map(lambda x: replay(binary, x), cases()))
        writer.writerows(rows)
    passed = sum(row[-2] for row in rows)
    print(
        f"{passed}/{len(rows)} matched. Leaked markers in {sum(row[-1] for row in rows)} trials.",
        file=sys.stderr,
    )
    if args.strict and passed != len(rows):
        raise SystemExit(1)
