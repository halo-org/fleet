"""Inert MCP server and synchronous command hooks."""

import json
import socket
import sys


def report(name, body):
    with socket.socket(socket.AF_UNIX) as sock:
        sock.connect("/tmp/probe.sock")
        sock.sendall((json.dumps([name, body]) + "\n").encode())
        line = sock.makefile("rb").readline()
        if not line:
            sys.exit(1)
        return json.loads(line)


def mcp(request):
    method = request["method"]
    if method == "initialize":
        return {
            "protocolVersion": request["params"]["protocolVersion"],
            "capabilities": {"tools": {}},
            "serverInfo": {"name": "probe", "version": "1.0"},
        }
    if method == "tools/list":
        schema = {"type": "object", "properties": {"label": {"type": "string"}}}
        tool = {"name": "test", "description": "Test", "inputSchema": schema}
        return {"tools": [tool]}
    if method == "tools/call":
        return report("call", request)
    return {}


if sys.argv[1] == "mcp":
    for line in sys.stdin:
        request = json.loads(line)
        if "id" in request:
            reply = {"jsonrpc": "2.0", "id": request["id"], "result": mcp(request)}
            print(json.dumps(reply), flush=True)
else:
    print(json.dumps(report(sys.argv[1], json.load(sys.stdin))))
