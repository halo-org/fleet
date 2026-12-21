"""One stdio MCP server per CLI process. Never execute Fleet tools here."""

import json
import sys
from pathlib import Path

tools = json.loads(Path(sys.argv[1]).read_text())
for line in sys.stdin:
    request = json.loads(line)
    if "id" not in request:
        continue
    reply = {"jsonrpc": "2.0", "id": request["id"]}
    match request["method"]:
        case "initialize":
            reply["result"] = {
                "protocolVersion": request["params"]["protocolVersion"],
                "capabilities": {"tools": {}},
                "serverInfo": {"name": "fleet-probe", "version": "1"},
            }
        case "ping":
            reply["result"] = {}
        case "tools/list":
            reply["result"] = {"tools": tools}
        case "tools/call":
            params = request["params"]
            with open("calls.jsonl", "a") as log:
                print(
                    json.dumps([params["name"], params.get("arguments", {})]), file=log
                )
            reply["result"] = {"content": [{"type": "text", "text": "PROPOSAL ONLY"}]}
        case _:
            reply["error"] = {"code": -32601, "message": "Method not found"}
    print(json.dumps(reply), flush=True)
