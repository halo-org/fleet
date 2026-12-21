"""Two CLI invocations against a scripted Messages endpoint."""

import argparse
import hashlib
import json
import socket
import subprocess
import sys
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
from pathlib import Path
from threading import Thread


class Messages(BaseHTTPRequestHandler):
    def parse_request(self):
        if not super().parse_request():
            return False
        self.server.requests.append((self.command, self.path.split("?")[0]))
        return True

    def do_POST(self):
        body = json.loads(self.rfile.read(int(self.headers["Content-Length"])))
        if not body.get("stream") or self.headers.get("x-api-key") != "dummy":
            self.send_error(400)
            return
        self.server.bodies.append(body)
        n = len(self.server.bodies)
        self.send_response(200)
        self.send_header("Content-Type", "text/event-stream")
        self.end_headers()

        def send(event, **fields):
            data = json.dumps({"type": event, **fields})
            self.wfile.write(f"event: {event}\ndata: {data}\n\n".encode())

        send(
            "message_start",
            message={
                "id": f"msg_{n}",
                "type": "message",
                "role": "assistant",
                "model": body["model"],
                "content": [],
                "stop_reason": None,
                "usage": {"input_tokens": 40, "output_tokens": 1},
            },
        )
        for index, call in enumerate(PROPOSALS if n == 1 else [None]):
            if call:
                block = {**call, "input": {}}
                delta = {
                    "type": "input_json_delta",
                    "partial_json": json.dumps(call["input"]),
                }
            else:
                block = {"type": "text", "text": ""}
                delta = {"type": "text_delta", "text": "DONE"}
            send("content_block_start", index=index, content_block=block)
            send("content_block_delta", index=index, delta=delta)
            send("content_block_stop", index=index)
        send(
            "message_delta",
            delta={
                "stop_reason": "tool_use" if n == 1 else "end_turn",
                "stop_sequence": None,
            },
            usage={"output_tokens": 35},
        )
        send("message_stop")


PROPOSALS = [
    {
        "type": "tool_use",
        "id": "toolu_a",
        "name": "mcp__fleet__digest",
        "input": {"text": "Fleet"},
    },
    {
        "type": "tool_use",
        "id": "toolu_b",
        "name": "mcp__fleet__sum",
        "input": {"numbers": [20, 22]},
    },
]


def tool(name, description, **properties):
    return {
        "name": name,
        "description": description,
        "input_schema": {
            "type": "object",
            "properties": properties,
            "required": list(properties),
        },
    }


def step(server, cli, tools, content, *resume):
    manifest = [
        {
            "name": t["name"],
            "description": t["description"],
            "inputSchema": t["input_schema"],
        }
        for t in tools
    ]
    Path("tools.json").write_text(json.dumps(manifest))
    expected = [{**t, "name": "mcp__fleet__" + t["name"]} for t in tools]
    mcp = {
        "command": sys.executable,
        "args": ["-I", str(Path(__file__).with_name("mcp.py")), "tools.json"],
    }
    command = [
        cli,
        "-p",
        "--verbose",
        "--bare",
        "--disable-slash-commands",
        "--input-format",
        "stream-json",
        "--output-format",
        "stream-json",
        "--include-partial-messages",
        "--model",
        "claude-sonnet-4-6",
        "--max-turns",
        "1",
        "--tools",
        "",
        "--setting-sources",
        "",
        "--strict-mcp-config",
        "--mcp-config",
        json.dumps({"mcpServers": {"fleet": mcp}}),
        "--allowedTools",
        *[t["name"] for t in expected],
        "--system-prompt",
        "Fleet CLI probe",
        *resume,
    ]
    message = {"type": "user", "message": {"role": "user", "content": content}}
    before = len(server.requests)
    process = subprocess.run(
        command,
        env={
            "HOME": str(Path.cwd()),
            "PATH": "/usr/bin:/bin",
            "ANTHROPIC_BASE_URL": f"http://127.0.0.1:{server.server_port}",
            "ANTHROPIC_API_KEY": "dummy",
            "CLAUDE_CODE_DISABLE_NONESSENTIAL_TRAFFIC": "1",
        },
        input=json.dumps(message) + "\n",
        check=False,
        text=True,
        capture_output=True,
        timeout=25,
    )
    requests = server.requests[before:]
    assert requests == [("POST", "/v1/messages")], (requests, process.stderr)
    assert process.stdout, process.stderr
    events = [json.loads(line) for line in process.stdout.splitlines()]
    result = events[-1]
    assert result["type"] == "result", result
    assert len(server.bodies) == before + 1, (result, process.stderr)
    request = server.bodies[-1]
    assert request["tools"] == expected, request["tools"]
    if not resume:
        init = next(e for e in events if e.get("subtype") == "init")
        entrypoint = json.loads(request["metadata"]["user_id"])["cc_entrypoint"]
        print(
            f"Claude Code {init['claude_code_version']}, native entrypoint: {entrypoint}"
        )
    stream = [e["event"]["type"] for e in events if e["type"] == "stream_event"]
    assert stream.count("message_stop") == 1 and stream[-1] == "message_stop"
    assert not result["permission_denials"]
    status = (process.returncode, result["subtype"], result["stop_reason"])
    print(
        f"request {before + 1}: {status}, num_turns={result['num_turns']}, tools={len(tools)}"
    )
    if not resume:
        assert status == (1, "error_max_turns", "tool_use") and result["is_error"], (
            result
        )
        assert result["num_turns"] == 2
    else:
        assert status == (0, "success", "end_turn") and result["result"] == "DONE", (
            result
        )
    return events


def execute(call):
    args = call["input"]
    match call["name"]:
        case "mcp__fleet__digest":
            output = hashlib.sha256(args["text"].encode()).hexdigest()
        case "mcp__fleet__sum":
            output = str(sum(args["numbers"]))
        case _:
            raise ValueError(call)
    return {"type": "tool_result", "tool_use_id": call["id"], "content": output}


def run(server, cli, controls):
    first = [{"type": "text", "text": "FIRST"}]
    tools = [
        tool("digest", "SHA-256 of text", text={"type": "string"}),
        tool(
            "sum",
            "Sum integers",
            numbers={"type": "array", "items": {"type": "integer"}},
        ),
    ]
    events = step(server, cli, tools, first)
    assistants = [e for e in events if e["type"] == "assistant"]
    calls = [block for e in assistants for block in e["message"]["content"]]
    assert calls == PROPOSALS
    assert len({e["uuid"] for e in assistants}) == len(calls)
    receipts = [
        block
        for e in events
        if e["type"] == "user"
        for block in e["message"]["content"]
    ]
    assert [r["tool_use_id"] for r in receipts] == [call["id"] for call in calls]
    assert all(
        r["content"] == [{"type": "text", "text": "PROPOSAL ONLY"}] for r in receipts
    )
    session = events[-1]["session_id"]
    cursor = ["--resume-session-at", assistants[-1]["uuid"]]
    results = [execute(call) for call in calls]

    def fork(content, *at):
        tools = [tool("upper", "Uppercase text", text={"type": "string"})]
        reply = step(
            server, cli, tools, content, "--resume", session, "--fork-session", *at
        )
        assert reply[-1]["session_id"] != session
        messages = server.bodies[-1]["messages"]
        assert [m["role"] for m in messages] == ["user", "assistant", "user"]
        for message in messages:
            for block in message["content"]:
                block.pop("cache_control", None)
        assert messages[0]["content"] == first
        return messages[1]["content"], messages[2]["content"]

    uses, outputs = fork(results, *cursor)
    assert (uses, outputs) == (calls, results), (uses, outputs)
    print(
        "Last proposal: exact batch and computed results on wire", json.dumps(outputs)
    )
    if controls:
        uses, outputs = fork(results)
        assert (uses, outputs) == (calls, receipts)
        print("Session tip: receipts instead of real results")
        uses, outputs = fork(results, "--resume-session-at", assistants[0]["uuid"])
        assert (uses, outputs) == (calls[:1], results[:1])
        print("First proposal: lost second call and result")
        uses, outputs = fork(results[:1], *cursor)
        missing = next(r for r in outputs if r["tool_use_id"] == calls[1]["id"])
        assert uses == calls and missing["is_error"] and results[0] in outputs
        print("Partial input: invented error", missing["content"])

    log = Path("calls.jsonl").read_text().splitlines()
    assert [json.loads(line) for line in log] == [
        [call["name"].removeprefix("mcp__fleet__"), call["input"]] for call in calls
    ]


if __name__ == "__main__":
    if socket.if_nameindex() != [(1, "lo")]:
        sys.exit("Run with run.sh in a fresh network namespace")
    parser = argparse.ArgumentParser()
    parser.add_argument("cli")
    parser.add_argument("--controls", action="store_true")
    args = parser.parse_args()
    with ThreadingHTTPServer(("127.0.0.1", 0), Messages) as server:
        server.requests = []
        server.bodies = []
        Thread(target=server.serve_forever, daemon=True).start()
        run(server, args.cli, args.controls)
