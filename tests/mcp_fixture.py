"""Minimal stdio MCP server for the local end-to-end regression."""
import json
import sys

initialized = False
for line in sys.stdin:
    request = json.loads(line)
    method = request["method"]
    if method == "initialize":
        result = {
            "protocolVersion": "2025-06-18",
            "capabilities": {"tools": {}},
            "serverInfo": {"name": "fixture", "version": "1"},
        }
    elif method == "notifications/initialized":
        initialized = True
        continue
    elif method == "tools/list" and initialized:
        if request["params"] == {}:
            result = {"tools": [], "nextCursor": "second"}
        else:
            assert request["params"] == {"cursor": "second"}
            result = {"tools": [{
                "name": "fixture_echo",
                "description": "Echo test text",
                "inputSchema": {
                    "type": "object", "required": ["text"],
                    "properties": {"text": {"type": "string"}},
                },
            }]}
    elif method == "tools/call" and initialized:
        params = request["params"]
        assert params["name"] == "fixture_echo"
        result = {"content": [{"type": "text", "text": "fixture:" + params["arguments"]["text"]}]}
    else:
        raise ValueError(method)
    print(json.dumps({"jsonrpc": "2.0", "id": request["id"], "result": result}), flush=True)
