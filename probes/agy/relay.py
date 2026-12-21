"""CLI-side command hook and inert MCP server. Neither runs a Fleet tool."""

import json
import socket
import sys
from pathlib import Path

HOME = Path.home()
INPUT = {
    "type": "object",
    "properties": {"value": {"type": "string"}},
    "required": ["value"],
    "additionalProperties": False,
}


def exchange(event):
    with socket.socket(socket.AF_UNIX) as sock:
        sock.settimeout(12)
        sock.connect(str(HOME / "probe.sock"))
        sock.sendall((json.dumps(event) + "\n").encode())
        return json.loads(sock.makefile().readline())


def hook():
    event = json.load(sys.stdin)
    name = event["hookEventName"]
    stop = name == "PostInvocation" or (
        name == "PreInvocation" and event["invocationNum"] != 0
    )
    if name == "PreToolUse":
        tool = event.get("toolCall", {})
        args = tool.get("args") or {}
        if not (
            tool.get("name") == "call_mcp_tool"
            and args.get("ServerName") == "probe"
            and args.get("ToolName") == "count"
        ):
            print(
                json.dumps(
                    {"decision": "deny", "reason": "Only probe/count is allowed"}
                )
            )
            return
    if (HOME / ("fail-" + name)).exists() and (name != "PreInvocation" or stop):
        sys.exit(1)
    if name == "PostInvocation" or (name == "PreToolUse" and (HOME / "early").exists()):
        with open(event["transcriptPath"]) as transcript:
            plans = [
                s
                for line in transcript
                if (s := json.loads(line))["type"] == "PLANNER_RESPONSE"
            ]
        event["plan"] = plans[-1]
    exchange(event)
    print(json.dumps({"terminationBehavior": "terminate"} if stop else {}))


def mcp():
    for line in sys.stdin:
        request = json.loads(line)
        if "id" not in request:
            continue
        method = request["method"]
        result = {}
        if method == "initialize":
            result = {
                "protocolVersion": request["params"]["protocolVersion"],
                "capabilities": {"tools": {}},
                "serverInfo": {"name": "probe", "version": "1"},
            }
        elif method == "tools/list":
            result = {
                "tools": [
                    {
                        "name": "count",
                        "description": "Count UTF-8 bytes",
                        "inputSchema": INPUT,
                    }
                ]
            }
        elif method == "tools/call":
            content = exchange({"hookEventName": "MCP", **request["params"]})
            result = {"content": [{"type": "text", "text": content}]}
        print(
            json.dumps({"jsonrpc": "2.0", "id": request["id"], "result": result}),
            flush=True,
        )


if __name__ == "__main__":
    if sys.argv[1] == "hook":
        hook()
    else:
        mcp()
