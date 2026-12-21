"""One synthetic Messages exchange. Only the Rust fixture launches the adapter."""

import json
import os
import secrets
import subprocess
import sys
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
from threading import Thread

traffic = []
requests = []
number = secrets.randbelow(900) + 100
call = "toolu_" + secrets.token_hex(8)
name = "mcp__fleet__square"


class Model(BaseHTTPRequestHandler):
    def parse_request(self):
        if not super().parse_request():
            return False
        traffic.append((self.command, self.path.partition("?")[0]))
        return True

    def do_POST(self):
        request = json.loads(self.rfile.read(int(self.headers["Content-Length"])))
        assert self.path.startswith("/v1/messages")
        assert self.headers["x-api-key"] == "dummy" and request["stream"]
        first = not requests
        requests.append(request)
        self.send_response(200)
        self.send_header("Content-Type", "text/event-stream")
        self.end_headers()

        def send(t, **kw):
            self.wfile.write(
                f"event: {t}\ndata: {json.dumps(dict(type=t, **kw))}\n\n".encode()
            )

        send(
            "message_start",
            message={
                "type": "message",
                "role": "assistant",
                "model": request["model"],
                "id": f"msg_{len(requests)}",
                "content": [],
                "stop_reason": None,
                "usage": {"input_tokens": 40, "output_tokens": 1},
            },
        )
        if first:
            block = {"type": "tool_use", "name": name, "input": {}, "id": call}
            delta = {"type": "input_json_delta", "partial_json": json.dumps({"n": number})}
        else:
            block = {"type": "text", "text": ""}
            delta = {"type": "text_delta", "text": "DONE"}
        send("content_block_start", index=0, content_block=block)
        send("content_block_delta", index=0, delta=delta)
        send("content_block_stop", index=0)
        send(
            "message_delta",
            delta={"stop_reason": "tool_use" if first else "end_turn", "stop_sequence": None},
            usage={"output_tokens": 35},
        )
        send("message_stop")


with ThreadingHTTPServer(("127.0.0.1", 0), Model) as server:
    Thread(target=server.serve_forever, daemon=True).start()
    os.environ["PROBE_ORIGIN"] = f"http://127.0.0.1:{server.server_port}"
    subprocess.run(
        [sys.argv[1], "--ignored", "--exact", "claude_probe::committed_result", "--nocapture"],
        check=True,
        timeout=90,
    )
    server.shutdown()

assert traffic == [("POST", "/v1/messages")] * 2, traffic
first, resumed = requests
for request in requests:
    assert [tool["name"] for tool in request["tools"]] == [name]
    wire = json.dumps(request["messages"])
    assert wire.count("Square the chosen number") == 1 and "PROPOSAL ONLY" not in wire
blocks = [
    (msg["role"], block)
    for msg in resumed["messages"]
    for block in msg["content"]
    if isinstance(block, dict) and block["type"] in ("tool_use", "tool_result")
]
(role, proposal), (sender, result) = blocks
assert role == "assistant" and sender == "user"
assert proposal["id"] == result["tool_use_id"] == call
assert proposal["name"] == name and proposal["input"] == {"n": number}
assert not result.get("is_error") and json.loads(result["content"]) == {"square": number**2}
print("Two Messages POSTs. Resumed wire:", json.dumps(blocks))
