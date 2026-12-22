"""Inert MCP and a scripted Gemini SSE peer, only for run.sh."""

import asyncio
import json
import sys
from pathlib import Path


def setup(home):
    config = home / ".gemini/config"
    (config / "agents").mkdir(parents=True)
    (config / "agents/limited.md").write_text("""---
name: limited
description: Restricted agent
mainAgent: true
subagent: false
excludeDefaultComponents: true
inheritCustomizations: false
inheritMcp: true
commandExecutionPolicy: "off"
tools: []
---
PROBE_MARK. Use call_mcp_tool with ServerName probe and ToolName test.
""")
    server = {"command": sys.executable, "args": ["-IB", __file__], "enabledTools": ["test"]}
    (config / "mcp_config.json").write_text(json.dumps({"mcpServers": {"probe": server}}))
    cli = home / ".gemini/antigravity-cli"
    cli.mkdir()
    settings = {
        "modelProvider": "gemini",
        "permissions": {
            "deny": [
                "command(*)",
                "read_file(*)",
                "write_file(*)",
                "read_url(*)",
                "execute_url(*)",
            ],
            "allow": ["mcp(probe/test)"],
        },
    }
    (cli / "settings.json").write_text(json.dumps(settings))
    (home / "work").mkdir()


def mcp():
    for line in sys.stdin:
        msg = json.loads(line)
        if "id" not in msg:
            continue
        if msg["method"] == "initialize":
            result = {
                "protocolVersion": msg["params"]["protocolVersion"],
                "capabilities": {"tools": {}},
                "serverInfo": {"name": "probe", "version": "1"},
            }
        elif msg["method"] == "tools/list":
            result = {
                "tools": [
                    {"name": "test", "description": "Test", "inputSchema": {"type": "object"}}
                ]
            }
        elif msg["method"] == "tools/call":
            assert msg["params"]["name"] == "test"
            result = {"content": [{"type": "text", "text": "TOOL_ERROR_MARK"}], "isError": True}
        else:
            result = {}
        print(json.dumps({"jsonrpc": "2.0", "id": msg["id"], "result": result}), flush=True)
        if msg["method"] == "tools/list":
            (Path.home() / "listed").touch()


WARNING = (
    "\n⚠ agent executor error: generating and executing: Error 400, "
    "Message: UPSTREAM_MARK, Status: INVALID_ARGUMENT, Details: []\n"
)

CALL = {
    "functionCall": {
        "name": "call_mcp_tool",
        "id": "gem-1",
        "args": {"ServerName": "probe", "ToolName": "test", "Arguments": {}},
    }
}


def usage(prompt):
    return {
        "promptTokenCount": prompt,
        "cachedContentTokenCount": 7,
        "candidatesTokenCount": 3,
        "thoughtsTokenCount": 5,
        "totalTokenCount": prompt + 8,
    }


class Gemini:
    def __init__(self, case, trace):
        self.case = case
        self.trace = trace
        self.requests = []

    async def handle(self, reader, writer):
        try:
            lines = (await reader.readuntil(b"\r\n\r\n")).decode().split("\r\n")
            headers = dict(line.split(": ", 1) for line in lines[1:] if line)
            assert ":streamGenerateContent?alt=sse" in lines[0]
            assert headers["X-Goog-Api-Key"] == "offline_dummy"
            req = json.loads(await reader.readexactly(int(headers["Content-Length"])))
            await self.respond(writer, lines[0], req)
        except (ConnectionResetError, BrokenPipeError):
            self.trace("disconnected", None)
        finally:
            writer.close()

    async def respond(self, writer, path, req):
        contents = req["contents"]
        title = "/gemini-3.1-flash-lite:" in path and not req.get("tools")
        assert title or "PROBE_MARK" in str(req["systemInstruction"])
        if not title:
            self.requests.append((path, req))
        n = len(self.requests)
        key = "title" if title else str(n)
        self.trace("in:" + key, [path, req.get("generationConfig"), contents])
        assert n <= 12
        if (
            (title and self.case == "title-400")
            or (not title and self.case in ("400", "429", "503") and n == 1)
            or (not title and self.case in ("later", "tool-400") and n == 2)
        ):
            code = int(self.case) if self.case.isdecimal() else 400
            status = {400: "INVALID_ARGUMENT", 429: "RESOURCE_EXHAUSTED", 503: "UNAVAILABLE"}[code]
            error = {"error": {"code": code, "message": "UPSTREAM_MARK", "status": status}}
            self.trace("error:" + key, error)
            writer.write(
                f"HTTP/1.0 {code} Error\r\nContent-Type: application/json\r\n\r\n".encode()
            )
            writer.write(json.dumps(error).encode())
            return
        writer.write(b"HTTP/1.0 200 OK\r\nContent-Type: text/event-stream\r\n")
        if self.case == "short" and not title:
            writer.write(b"Content-Length: 10000\r\n")
        writer.write(b"\r\n")

        def frame(part, finish=None, tokens=None):
            candidate = {"content": {"role": "model", "parts": [part]}}
            if finish:
                candidate["finishReason"] = finish
            data = {"candidates": [candidate]}
            if tokens:
                data["usageMetadata"] = usage(tokens)
            self.trace("out:" + key, data)
            writer.write(b"data: " + json.dumps(data).encode() + b"\n\n")

        if title:
            frame({"text": "TITLE_MARK"}, "STOP", 99)
            return
        if self.case == "echo":
            frame({"text": WARNING}, "STOP")
            return
        if (
            self.case
            in (
                "stream",
                "unsigned",
                "cross",
                "limit",
                "eof",
                "short",
                "config",
                "mid",
                "cancel",
                "overlap",
            )
            and n == 1
        ):
            partial = {"text": "PARTIAL_"}
            if self.case != "unsigned":
                partial["thoughtSignature"] = "U0lHX01BUks="
            for part in [
                {"thought": True, "text": "THOUGHT_"},
                {"thought": True, "text": "MARK"},
                partial,
            ]:
                frame(part)
                await writer.drain()
                await asyncio.sleep(0.25)
            if self.case in ("eof", "short", "cancel"):
                self.trace("eof", n)
                return
        tokens = 850000 if self.case == "auto" and n == 1 else 10 * n
        part = (
            CALL if self.case in ("tool", "mid", "tool-400") and n == 1 else {"text": f"ANSWER_{n}"}
        )
        if self.case == "no-usage":
            tokens = None
        if self.case == "safety" and n == 1:
            frame({"text": ""}, "SAFETY", tokens)
        else:
            frame(part, "MAX_TOKENS" if self.case == "limit" and n == 1 else "STOP", tokens)
        await writer.drain()


if __name__ == "__main__":
    mcp()
