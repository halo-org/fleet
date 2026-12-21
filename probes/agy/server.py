"""The model is the observer, not an interface available to the plugin."""

import asyncio
import json
import time


def packet(value):
    return (json.dumps(value) + "\n").encode()


def call(label, number):
    args = {"ServerName": "probe", "ToolName": "test", "Arguments": {"label": label}}
    fn = {"name": "call_mcp_tool", "args": args}
    if number:
        fn["id"] = f"gem-{number}"
    return {"functionCall": fn}


class Fixture:
    def __init__(self, case):
        self.start = time.monotonic()
        self.case = case
        self.listed = asyncio.Event()
        self.calls = []
        self.cancelled = asyncio.Event()
        self.cancel_id = None
        self.requests = []
        self.pending = []
        self.blocked = asyncio.Event()

    def trace(self, source, value):
        print(
            f"{time.monotonic() - self.start:6.3f} {source:12} {json.dumps(value)}",
            flush=True,
        )

    def frames(self, tools):
        if not tools:
            return [[{"text": "TITLE_MARK"}]]
        if self.case == "no-finish":
            return [[{"text": '{"text":"untrusted","calls":[]}'}]]
        if self.case == "finish":
            proposal = {"text": "DONE_MARK", "calls": []}
            if len(self.requests) == 1:
                proposal = {
                    "text": "",
                    "calls": [{"name": "test", "label": "same"}] * 2,
                }
            return [[{"functionCall": {"name": "finish", "args": proposal}}]]
        if len(self.requests) > 1:
            return [[{"text": "DONE_MARK"}]]
        labels = (
            ["one"] if self.case in ("async", "inject") else ["same", "same", "other"]
        )
        if self.case == "no-ids":
            return [[call(label, None) for label in labels]]
        return [[call(label, i)] for i, label in enumerate(labels, 1)]

    async def model(self, reader, writer):
        path, request = await self.read_request(reader)
        tools = [
            f["name"]
            for t in request.get("tools", [])
            for f in t["functionDeclarations"]
        ]
        self.trace("model.in", [path, tools, request.get("contents")])
        if tools:
            self.requests.append(request)
        await self.respond(writer, self.frames(tools))

    async def read_request(self, reader):
        head = (await reader.readuntil(b"\r\n\r\n")).decode().split("\r\n")
        headers = dict(line.lower().split(": ", 1) for line in head[1:] if line)
        assert headers.get("x-goog-api-key") == "offline_dummy"
        request = json.loads(await reader.readexactly(int(headers["content-length"])))
        return head[0], request

    async def respond(self, writer, frames, tokens=10):
        writer.write(b"HTTP/1.0 200 OK\r\nContent-Type: text/event-stream\r\n\r\n")
        for i, parts in enumerate(frames):
            candidate = {"content": {"role": "model", "parts": parts}}
            body = {"candidates": [candidate]}
            if i == len(frames) - 1:
                candidate["finishReason"] = "STOP"
                body["usageMetadata"] = {
                    "promptTokenCount": tokens,
                    "candidatesTokenCount": 3,
                    "totalTokenCount": tokens + 3,
                }
            self.trace("model.out", candidate)
            writer.write(b"data: " + packet(body) + b"\n")
            await writer.drain()
            if "finishReason" not in candidate:
                await asyncio.sleep(0.35)
        writer.close()

    async def mcp(self, reader, writer):
        async for line in reader:
            message = json.loads(line)
            method = message.get("method")
            if "id" not in message:
                self.trace("mcp.notify", message)
                if method == "notifications/cancelled":
                    self.cancel_id = message["params"]["requestId"]
                    self.cancelled.set()
                continue
            reply = {"jsonrpc": "2.0", "id": message["id"]}
            if method == "initialize":
                reply["result"] = {
                    "protocolVersion": message["params"]["protocolVersion"],
                    "capabilities": {"tools": {}},
                    "serverInfo": {"name": "probe", "version": "1.0"},
                }
            elif method == "tools/list":
                self.listed.set()
                reply["result"] = {
                    "tools": [
                        {
                            "name": "test",
                            "description": "Test",
                            "inputSchema": {
                                "type": "object",
                                "properties": {"label": {"type": "string"}},
                            },
                        }
                    ]
                }
            elif method == "tools/call":
                self.trace("mcp.in", message)
                self.calls.append(message)
                self.pending.append((writer, reply))
                self.blocked.set()
                continue
            else:
                reply["result"] = {}
            writer.write(packet(reply))
        writer.close()
        self.trace("mcp", "closed")

    def release(self, text):
        writer, reply = self.pending.pop()
        reply["result"] = {"content": [{"type": "text", "text": text}]}
        self.trace("mcp.out", reply)
        writer.write(packet(reply))
        if not self.pending:
            self.blocked.clear()
