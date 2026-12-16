"""Offline scripted document pipeline. --export also needs working Bubblewrap and LibreOffice."""

import argparse
import http.server
import os
import tempfile
import threading
from pathlib import Path

from agent_regression import DEFAULT_BIN, call, run_cli, trace_rows
from task_acceptance import Model, final


def test(binary, root, server, export):
    def run(name, prompt, script, expected, resume=False, approve=False):
        w = root / name
        w.mkdir(exist_ok=True)
        server.requests, server.script = [], script
        r = run_cli(
            binary,
            f"http://127.0.0.1:{server.server_port}/v1",
            w,
            prompt,
            resume=resume,
            approve=approve,
        )
        trace = trace_rows(w)
        status = trace[-1]["data"]["status"]
        errors = [
            e["data"].get("result", {}).get("error", "")[:1500]
            for e in trace
            if e["event"] == "tool_result" and not e["data"]["ok"]
        ]
        assert status == expected and (r["code"] == 0) == (expected == "succeeded"), (
            name,
            status,
            errors[:2],
            r["stderr"][-300:],
        )
        print("PASS", name, status, flush=True)
        return w

    ppt = "制作一个Transformer的PPT"

    def outline(ext):
        return call(
            "document_outline",
            path="result." + ext,
            title="Transformer",
            sections=["核心原理", "训练方法"],
        )

    first = call("document_section", start=1, pages=[["注意力机制", "位置编码"]])
    second = call("document_section", start=2, pages=[["目标|说明", "预测|下一个词元"]])
    save = call("document_export")
    run("no_file", ppt, [final("PPT 已制作完成。")], "failed")
    run("advice", "如何制作 PPT？", [final("先整理结构。")], "succeeded")
    run("wrong_format", ppt, [outline("xlsx"), final("已完成")], "failed")
    run(
        "count",
        "请制作 3 页 PPT",
        [outline("pptx"), first, second, save, final("完成")],
        "failed",
    )
    run("incomplete", ppt, [outline("pptx"), second, save, final("已完成")], "failed")
    run(
        "resume",
        ppt,
        [outline("pptx"), first, final("请确认", status="needs_input")],
        "needs_input",
    )
    w = run("resume", "继续", [second, save], "blocked", resume=True)
    assert not (w / "result.pptx").exists()
    assert len(server.requests) == 1, "export must not need a completion request"
    if export:
        for ext, prompt in [
            ("pptx", "继续"),
            ("docx", "制作一份 Word 文档"),
            ("xlsx", "生成 Excel 表格"),
            ("pdf", "制作 PDF"),
        ]:
            resume = ext == "pptx"
            w = run(
                "resume" if resume else ext,
                prompt,
                [save, final("完成")]
                if resume
                else [outline(ext), first, second, save, final("完成")],
                "succeeded",
                resume=resume,
                approve=True,
            )
            assert len(server.requests) == (0 if resume else 3), (
                "unexpected generation at export"
            )
            file = w / ("result." + ext)
            assert file.read_bytes().startswith(b"%PDF" if ext == "pdf" else b"PK")
            file.write_bytes(b"changed")
            run(w.name, "继续", [final("已完成")], "failed", resume=True)


if __name__ == "__main__":
    p = argparse.ArgumentParser()
    p.add_argument("--bin", type=Path, default=DEFAULT_BIN)
    p.add_argument("--export", action="store_true")
    args = p.parse_args()
    with (
        tempfile.TemporaryDirectory() as tmp,
        http.server.ThreadingHTTPServer(("127.0.0.1", 0), Model) as server,
    ):
        for key in list(os.environ):
            if key.startswith(("R_AGENT_", "MASS_", "MIMO_", "DEEPSEEK_")):
                del os.environ[key]
        os.environ.update(
            MASS_API_KEY="fixture", R_AGENT_WEB_SEARCH_PROBE="", XDG_CONFIG_HOME=tmp
        )
        threading.Thread(target=server.serve_forever, daemon=True).start()
        try:
            test(args.bin.resolve(), Path(tmp), server, args.export)
        finally:
            server.shutdown()
