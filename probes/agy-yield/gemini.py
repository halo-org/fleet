"""Offline upstream and wire assertions. Never imported or contacted by the adapter."""

import json
import os
import re
import subprocess
import sys
import threading
import traceback
from http.server import BaseHTTPRequestHandler, HTTPServer


def call(number, query):
    return {"functionCall": {
        "name": "call_mcp_tool",
        "id": f"gem-{number}",
        "args": {"ServerName": "fleet", "ToolName": "stock", "Arguments": {"query": query}},
    }}


def infer(request):
    names = {f["name"] for t in request["tools"] for f in t["functionDeclarations"]}
    assert "call_mcp_tool" in names, names
    assert names <= {"call_mcp_tool", "list_resources", "read_resource", "manage_task"}, names
    assert "SYSTEM_MARK" in str(request["systemInstruction"])
    history = []
    for item in request["contents"]:
        for part in item["parts"]:
            if "functionCall" in part:
                history.append(part["functionCall"]["id"])
            elif "functionResponse" in part:
                reply = part["functionResponse"]
                assert reply["name"] == "call_mcp_tool"
                history.append([reply["id"], reply["response"]])
            elif "<USER_REQUEST>" in part["text"]:
                assert item["role"] == "user"
                text = part["text"].split("<USER_REQUEST>")[1].split("</USER_REQUEST>")[0]
                history.append(text.strip())
    n = len(requests)
    print(f"Gemini #{n} history: {history}")
    raw = json.dumps(request)
    assert "QUEUE_MARK" not in raw and raw.count("START_MARK") == 1
    steered = case in ("steer", "restart", "lost") and n > 1
    assert raw.count("STEER_MARK") == int(steered), request["contents"]
    if n == 1:
        assert history == ["START_MARK"]
        return call(1, "gasket")
    if case == "error":
        error = "Encountered error in tool execution: No such part"
        assert history == ["START_MARK", "gem-1", ["gem-1", {"error": error}]]
        return {"text": "Lookup failed: " + history[2][1]["error"].split(": ", 1)[1]}
    sku = history[2][1]["output"]
    assert re.fullmatch("SKU-[0-9a-f]{8}", sku)
    expected = ["START_MARK", "gem-1", ["gem-1", {"output": sku}]]
    if steered:
        expected.append("STEER_MARK")
    if n == 2:
        assert history == expected, request["contents"]
        return call(2, sku)
    expected.extend(["gem-2", ["gem-2", {"output": "17 available for " + sku}]])
    assert n == 3 and history == expected
    return {"text": "Answer: " + history[-1][1]["output"]}


class Gemini(BaseHTTPRequestHandler):
    def do_POST(self):
        try:
            assert self.path.endswith(":streamGenerateContent?alt=sse")
            assert self.headers.get("x-goog-api-key") == "offline_dummy"
            request = json.loads(self.rfile.read(int(self.headers["Content-Length"])))
            requests.append(request)
            part = infer(request)
            packet = {"candidates": [{
                "content": {"role": "model", "parts": [part]}, "finishReason": "STOP",
            }]}
            self.send_response(200)
            self.send_header("Content-Type", "text/event-stream")
            self.end_headers()
            self.wfile.write(f"data: {json.dumps(packet)}\n\n".encode())
        except Exception:
            traceback.print_exc()
            os._exit(1)

    def log_message(self, *args):
        pass


assert os.getpid() == 1 and os.getcwd() == "/"
cases = ["queue", "steer", "restart", "lost", "error"]
for case in sys.argv[1:] or cases:
    assert case in cases, case
    print("===", case)
    requests = []
    with HTTPServer(("127.0.0.1", 39192), Gemini) as server:
        threading.Thread(target=server.serve_forever, daemon=True).start()
        subprocess.run(["/probe/agy-yield", case], timeout=20, check=True)
        server.shutdown()
        assert len(requests) == (2 if case == "error" else 3)
    print("PASS", case)
