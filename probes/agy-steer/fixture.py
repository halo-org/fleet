"""Local upstream and inert MCP tool. No model traffic goes through the UI."""

import asyncio
import json
import time


def packet(value):
    return (json.dumps(value) + "\n").encode()


def setup(home):
    config = home / ".gemini/config"
    (config / "agents").mkdir(parents=True)
    (config / "agents/limited.md").write_text("""---
name: limited
description: Restricted agent
excludeDefaultComponents: true
tools: []
---
Answer using call_mcp_tool with ServerName probe and ToolName test.
""")
    probe = {
        "command": "/usr/bin/python3",
        "args": ["-I", "/probe/relay.py", str(home / "mcp.sock")],
        "enabledTools": ["test"],
    }
    (config / "mcp_config.json").write_text(json.dumps({"mcpServers": {"probe": probe}}))
    cli = home / ".gemini/antigravity-cli"
    cli.mkdir()
    settings = {
        "modelProvider": "gemini",
        "permissions": {
            "deny": ["command(*)", "write_file(*)"],
            "allow": ["mcp(probe/test)"],
        },
    }
    (cli / "settings.json").write_text(json.dumps(settings))
    (home / "work").mkdir()


CALL = {
    "functionCall": {
        "name": "call_mcp_tool",
        "id": "gem-1",
        "args": {"ServerName": "probe", "ToolName": "test", "Arguments": {}},
    }
}


def history(contents):
    """Project only test markers and the native call/result, in wire order."""
    items = []
    for entry in contents:
        for part in entry["parts"]:
            if "functionCall" in part:
                assert part["functionCall"] == CALL["functionCall"]
                items.append("call")
            elif "functionResponse" in part:
                reply = part["functionResponse"]
                assert reply["id"] == "gem-1" and reply["name"] == "call_mcp_tool"
                items.append(reply["response"])
            elif entry["role"] == "model":
                items.append(part["text"].strip())
            elif "<USER_REQUEST>" in part["text"]:
                assert entry["role"] == "user"
                text = part["text"].split("<USER_REQUEST>")[1].split("</USER_REQUEST>")[0]
                items.append(text.strip())
    raw, projected = json.dumps(contents), json.dumps(items)
    for marker in ("_MARK", "PARTIAL", "ANSWER_"):
        assert raw.count(marker) == projected.count(marker), contents
    return items


class Fixture:
    def __init__(self, phase):
        self.start = time.monotonic()
        self.phase = phase
        self.listed = asyncio.Event()
        self.blocked = asyncio.Event()
        self.released = asyncio.Event()
        self.cancelled = asyncio.Event()
        self.requests = []
        self.calls = []

    def trace(self, source, value):
        print(f"{time.monotonic() - self.start:6.3f} {source:12} {json.dumps(value)}")

    def release(self):
        self.trace("release", self.phase)
        self.released.set()
        if self.phase == "tool":
            self.reply()

    def frame(self, writer, part, stop=True):
        candidate = {"content": {"role": "model", "parts": [part]}}
        if stop:
            candidate["finishReason"] = "STOP"
        self.trace("gemini.out", candidate)
        writer.write(b"data: " + packet({"candidates": [candidate]}) + b"\n")

    async def model(self, reader, writer):
        head = (await reader.readuntil(b"\r\n\r\n")).decode().split("\r\n")
        headers = dict(line.split(": ", 1) for line in head[1:] if line)
        assert ":streamGenerateContent?alt=sse " in head[0], head[0]
        assert headers.get("X-Goog-Api-Key") == "offline_dummy", headers.keys()
        request = json.loads(await reader.readexactly(int(headers["Content-Length"])))
        writer.write(b"HTTP/1.0 200 OK\r\nContent-Type: text/event-stream\r\n\r\n")
        if not request.get("tools"):
            self.trace("aux", request["contents"])
            assert request["contents"] == [{"parts": [{"text": "START_MARK"}], "role": "user"}]
            self.frame(writer, {"text": "TITLE"})
            writer.close()
            return
        contents = request["contents"]
        self.requests.append(history(contents))
        n = len(self.requests)
        self.trace(f"gemini.in#{n}", contents)
        self.trace("history", self.requests[-1])
        if n == 1 and self.phase != "tool":
            if self.phase != "silent":
                self.frame(writer, {"text": "PARTIAL "}, stop=False)
            self.blocked.set()
            closed = asyncio.create_task(reader.read())
            released = asyncio.create_task(self.released.wait())
            await asyncio.wait([closed, released], return_when=asyncio.FIRST_COMPLETED)
            if closed.done():
                assert closed.result() == b""
                self.trace("gemini.eof", n)
                self.cancelled.set()
                released.cancel()
                writer.close()
                return
            closed.cancel()
        if n == 1 and self.phase in ("tool", "propose"):
            self.frame(writer, CALL)
        else:
            self.frame(writer, {"text": f"ANSWER_{n}"})
        writer.close()

    def reply(self):
        writer, key = self.pending
        result = {"content": [{"type": "text", "text": "REAL_MARK"}]}
        self.trace("mcp.out", result)
        writer.write(packet({"jsonrpc": "2.0", "id": key, "result": result}))

    async def mcp(self, reader, writer):
        async for line in reader:
            msg = json.loads(line)
            method = msg["method"]
            if method == "notifications/cancelled":
                self.trace("mcp.cancel", msg)
                assert msg["params"]["requestId"] == self.calls[-1]["id"]
                self.cancelled.set()
            if "id" not in msg:
                continue
            if method == "initialize":
                result = {
                    "protocolVersion": msg["params"]["protocolVersion"],
                    "capabilities": {"tools": {}},
                    "serverInfo": {"name": "probe", "version": "1.0"},
                }
            elif method == "tools/list":
                self.listed.set()
                tool = {
                    "name": "test",
                    "description": "Test",
                    "inputSchema": {"type": "object"},
                }
                result = {"tools": [tool]}
            elif method == "tools/call":
                self.trace("mcp.in", msg)
                assert msg["params"]["name"] == "test" and not self.calls
                self.calls.append(msg)
                self.blocked.set()
                self.pending = (writer, msg["id"])
                if self.released.is_set():
                    self.reply()
                continue
            else:
                result = {}
            writer.write(packet({"jsonrpc": "2.0", "id": msg["id"], "result": result}))
        writer.close()
