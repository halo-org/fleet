"""Offline upstream, wire assertions and process supervisor. Run only via run.sh."""

import json
import os
import re
import signal
import socket
import subprocess
import sys
import tempfile
import threading
import traceback
from http.server import BaseHTTPRequestHandler, HTTPServer
from pathlib import Path

COLD = ("cold", "post", "repeat")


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
                assert part["functionCall"]["name"] == "call_mcp_tool"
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
    resumed = case in COLD and n > 2
    assert raw.count("STEER_MARK") == int(steered or resumed), request["contents"]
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
    if resumed:
        entries = journal()
        assert len(entries) == n - 1
        call_id, query, receipt = entries[1]
        assert query == sku
        expected.extend([
            "gem-2", ["gem-2", {"error": "Tool execution was canceled"}],
            f"Fleet: task interrupted. Stock call {call_id} completed: {receipt}\n"
            "Do not repeat this call, even if marked canceled. Continue from this result.\n"
            "User update: STEER_MARK",
        ])
        assert raw.count(receipt) == 1
        if n == 3:
            assert history == expected, request["contents"]
            if case == "repeat":
                return call(3, sku)
            return {"text": "Answer: " + history[-1].split("completed: ")[1].splitlines()[0]}
        assert case == "repeat" and n == 4
        expected.extend(["gem-3", ["gem-3", {"output": entries[2][2]}]])
        assert history == expected
        return {"text": "Answer: " + history[-1][1]["output"]}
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


def journal():
    return [json.loads(line) for line in (root / "journal").read_text().splitlines()]


def crash(command):
    signal.alarm(20)
    path = root / "crash.sock"
    with socket.socket(socket.AF_UNIX) as gate:
        gate.bind(str(path))
        gate.listen()
        with subprocess.Popen(command, cwd=root, start_new_session=True) as process:
            with gate.accept()[0] as fleet:
                agy, token = json.loads(fleet.makefile().readline())
                conversation, call_id = token.split("/", 1)
                entries = journal()
                assert len(entries) == 2 and entries[1][0] == call_id
                if case == "cold":
                    os.killpg(process.pid, signal.SIGKILL)
                else:
                    fleet.sendall(b"+")
                    with gate.accept()[0] as hook:
                        event = json.loads(hook.makefile().readline())
                        assert event["conversationId"] == conversation
                        assert event["result"] == entries[1][2] and not event["error"]
                        print("PostToolUse blocked with result:", event["result"])
                        os.killpg(process.pid, signal.SIGKILL)
                assert process.wait(timeout=5) == -signal.SIGKILL
                assert os.waitstatus_to_exitcode(os.waitpid(agy, 0)[1]) == -signal.SIGKILL
                print(f"SIGKILL Fleet pid={process.pid} and agy pid={agy}")
    path.unlink()
    while True:
        try:
            os.wait()
        except ChildProcessError:
            break
    signal.alarm(0)
    assert len(requests) == 2
    assert (root / "home/steer.json").exists() == (case != "cold")
    return call_id


assert os.getpid() == 1 and os.getcwd() == "/"
signal.signal(signal.SIGALRM, lambda *_: os._exit(124))
cases = ["queue", "steer", "restart", "lost", "error", *COLD]
for case in sys.argv[1:] or cases:
    assert case in cases, case
    print("===", case)
    requests = []
    with tempfile.TemporaryDirectory() as directory, HTTPServer(("127.0.0.1", 39192), Gemini) as server:
        root = Path(directory)
        threading.Thread(target=server.serve_forever, daemon=True).start()
        command = ["/probe/agy-yield", case]
        if case in COLD:
            approved = crash(command)
            if case == "cold":
                attempt = subprocess.run(
                    [*command, "--restart"], cwd=root, timeout=20, check=True,
                    stdout=subprocess.PIPE, text=True,
                )
                print(attempt.stdout, end="")
                assert "agy pid=" not in attempt.stdout
                assert len(requests) == len(journal()) == 2
            print("UI approves resume for", approved)
            command.extend(["--resume", approved])
        subprocess.run(command, cwd=root, timeout=20, check=True)
        server.shutdown()
        assert len(requests) == {"error": 2, "repeat": 4}.get(case, 3)
    print("PASS", case)
