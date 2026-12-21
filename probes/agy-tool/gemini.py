"""Script the upstream only. Observe real requests, including the native follow-up."""

import json
import os
import subprocess
import sys
import threading
from http.server import BaseHTTPRequestHandler, HTTPServer


def call(name, query, number=1, **extra):
    return {
        "functionCall": {
            "name": "call_mcp_tool",
            "id": f"gem-{number}",
            "args": {
                "ServerName": "fleet",
                "ToolName": name,
                "Arguments": {"query": query, **extra},
            },
        }
    }


def infer(request):
    names = {f["name"] for t in request["tools"] for f in t["functionDeclarations"]}
    assert "call_mcp_tool" in names, names
    assert names <= {
        "call_mcp_tool",
        "list_resources",
        "read_resource",
        "manage_task",
    }, names
    assert "NOT_FOR_DELEGATION" not in str(request)
    if case == "no-guide":
        assert "find_part" not in str(request)
        print("  generic call_mcp_tool, no find_part")
        return [{"text": "Could not confirm availability."}]
    guide = str(request["systemInstruction"])
    assert "find_part" in guide and "query" in guide
    assert ("- stock:" in guide) == (case != "deny")
    assert "Check gasket availability" in str(request["contents"])
    if case == "lookup":
        assert "- Check gasket availability" in str(request["contents"])
    replies = [
        p["functionResponse"]
        for item in request["contents"]
        for p in item["parts"]
        if "functionResponse" in p
    ]
    print(f"  Gemini #{len(requests)}: {replies or sorted(names)}")
    assert [r["id"] for r in replies] == [f"gem-{i + 1}" for i in range(len(replies))]
    if not replies:
        if case == "limit":
            return [call("stock", "SKU-842", i) for i in (1, 2, 3)]
        if case == "corrected" and len(requests) == 1:
            return [
                call("stock", "SKU-842", key="override"),
                call("stock", "SKU-842", 2),
            ]
        if case == "invalid":
            return [call("stock", "SKU-842", key="override")]
        if case == "tool-error":
            return [call("stock", "missing")]
        if case in ("chain", "retry", "conflict"):
            assert "SKU-842" not in str(request)
            return [call("find_part", "gasket")]
        return [call("stock", "SKU-842")]
    if case in ("deny", "tool-error", "invalid"):
        message = {
            "deny": "denied",
            "tool-error": "Unknown SKU",
            "invalid": "Expected query only",
        }[case]
        assert message in replies[0]["response"]["error"]
        return [{"text": "Could not confirm availability."}]
    if case in ("chain", "retry", "conflict"):
        sku = replies[0]["response"]["output"]
        assert sku == "SKU-842"
        if len(replies) == 1:
            if case == "conflict" and len(requests) == 4:
                sku = "SKU-843"
            return [call("stock", sku, 2)]
    assert replies[-1]["response"] == {"output": "17 available"}
    count = replies[-1]["response"]["output"].split()[0]
    return [{"text": f"East depot has {count} gaskets."}]


class Gemini(BaseHTTPRequestHandler):
    def do_POST(self):
        try:
            assert self.path.endswith(":streamGenerateContent?alt=sse")
            assert self.headers.get("x-goog-api-key") == "offline_dummy"
            request = json.loads(self.rfile.read(int(self.headers["Content-Length"])))
            requests.append(request)
            parts = infer(request)
            packet = {
                "candidates": [
                    {
                        "content": {"role": "model", "parts": parts},
                        "finishReason": "STOP",
                    }
                ],
                "usageMetadata": {
                    "promptTokenCount": 10,
                    "candidatesTokenCount": 3,
                    "totalTokenCount": 13,
                },
            }
            self.send_response(200)
            self.send_header("Content-Type", "text/event-stream")
            self.end_headers()
            self.wfile.write(f"data: {json.dumps(packet)}\n\n".encode())
        except (AssertionError, LookupError, TypeError, ValueError, OSError):
            import traceback

            traceback.print_exc()
            os._exit(1)

    def log_message(self, *args):
        pass


assert os.getpid() == 1 and os.getcwd() == "/run/probe"
case = sys.argv[1]
expected = {
    "no-guide": 1,
    "chain": 3,
    "lookup": 2,
    "retry": 5,
    "corrected": 3,
    "conflict": 4,
    "interrupt": 1,
    "deny": 2,
    "invalid": 2,
    "limit": 1,
    "tool-error": 2,
}[case]
requests = []
print("===", case)
with HTTPServer(("127.0.0.1", 39192), Gemini) as server:
    threading.Thread(target=server.serve_forever, daemon=True).start()
    subprocess.run(["./agy-tool-probe", case], timeout=30, check=True)
    server.shutdown()
    assert len(requests) == expected, len(requests)
print("PASS", case)
