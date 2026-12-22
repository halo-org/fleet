"""Offline only. Run via isolated.sh with case names or 'images'."""

import asyncio
import base64
import hashlib
import json
import os
import socket
import struct
import sys
import tempfile
import time
import traceback
import zlib
from pathlib import Path

LAB = Path("/run/lab")
assert Path.cwd() == LAB and socket.if_nameindex() == [(1, "lo")]


def chunk(name, data):
    return struct.pack(">I", len(data)) + name + data + struct.pack(">I", zlib.crc32(name + data))


def dashboard(accent, gradient=False):
    # Synthetic screen, no desktop capture or external fonts.
    w, h = 960, 540
    rows = [bytearray(b"\0" + bytes((19, 25, 45)) * w) for _ in range(h)]

    def rect(x, y, width, height, color):
        for row in rows[y : y + height]:
            row[1 + 3 * x : 1 + 3 * (x + width)] = bytes(color) * width

    panel = (35, 45, 68)
    rect(0, 0, w, 48, panel)
    for x, color in enumerate([(255, 106, 90), (238, 189, 100), (90, 201, 140)]):
        rect(20 + x * 24, 18, 12, 12, color)
    rect(0, 52, 186, 488, panel)
    for y in range(86, 410, 44):
        rect(24, y, 118, 12, accent if y == 130 else (90, 103, 133))
    rect(218, 84, 710, 420, panel)
    if gradient:
        start = 1 + 3 * 218
        for y in range(420):
            line = b"".join(bytes((35 + x // 4, 45 + y // 3, 68 + (x + y) // 8)) for x in range(710))
            rows[84 + y][start : start + len(line)] = line
    for y in range(134, 480, 48):
        rect(240, y, 666, 1, (68, 81, 111))
    for i, height in enumerate([81, 175, 126, 98, 151, 292, 177, 233, 283, 338, 316, 362]):
        rect(248 + i * 55, 470 - height, 38, height, accent)
    header = struct.pack(">IIBBBBB", w, h, 8, 2, 0, 0, 0)
    return (
        b"\x89PNG\r\n\x1a\n"
        + chunk(b"IHDR", header)
        + chunk(b"IDAT", zlib.compress(b"".join(rows)))
        + chunk(b"IEND", b"")
    )


PNG = dashboard((68, 207, 179))
OTHER = dashboard((178, 114, 235))
LARGE = dashboard((68, 207, 179), gradient=True)


def padded(size):
    padding = chunk(b"tEXt", b"Comment\0" + b"x" * (size - len(PNG) - 20))
    image = PNG[:-12] + padding + PNG[-12:]
    assert len(image) == size
    return image


DESCRIPTION = "screen.png: image/png image, 960x540 pixels."
CALL = {
    "functionCall": {
        "name": "call_mcp_tool",
        "id": "gem-1",
        "args": {
            "ServerName": "fleet",
            "ToolName": "read",
            "Arguments": {"path": "screen.png"},
        },
    }
}
# Image supplied in (initial user message, MCP result, overlapping prompt).
# False is text only, None means no overlap.
CASES = {
    "user": (PNG, False, None),
    "tool": (False, PNG, None),
    "print": (False, PNG, None),
    "steer": (False, False, PNG),
    "image-only": (False, False, PNG),
    "user-steer": (OTHER, False, PNG),
    "tool-text": (False, PNG, False),
    "user-text": (PNG, False, False),
    "same": (False, PNG, PNG),
    "distinct": (False, PNG, OTHER),
    "history": (False, PNG, OTHER),
    "fleet": (False, PNG, None),
    "fleet-no-grant": (False, False, None),
    "fleet-large": (False, LARGE, None),
    "tool-large": (False, LARGE, None),
    "print-large": (False, LARGE, None),
    "user-large": (LARGE, False, None),
    "steer-large": (False, False, LARGE),
    "same-large": (False, LARGE, LARGE),
    "baseline": (False, False, None),
}
for interface in ("tool", "print", "fleet"):
    for size in (10240, 10241):
        CASES[f"{interface}-{size}"] = (False, padded(size), None)


def packet(msg):
    return (json.dumps(msg) + "\n").encode()


def blocks(text, image):
    content = [{"type": "text", "text": text}]
    if image:
        content.append({"type": "image", "mimeType": "image/png", "data": base64.b64encode(image).decode()})
    return content


def compact(obj):
    if isinstance(obj, dict):
        if "data" in obj and "mimeType" in obj:
            raw = base64.b64decode(obj["data"], validate=True)
            obj = {**obj, "data": {"bytes": len(raw), "sha256": hashlib.sha256(raw).hexdigest()}}
        return {k: compact(v) for k, v in obj.items()}
    if isinstance(obj, list):
        return [compact(v) for v in obj]
    return obj


class Case:
    def __init__(self, name):
        self.start = time.monotonic()
        self.home = Path(tempfile.mkdtemp())
        self.name = name
        self.user, self.tool, self.steer = CASES[name]
        self.requests = []
        self.titles = []
        self.listed = asyncio.Event()
        self.held = asyncio.Event()
        self.release = asyncio.Event()
        self.calls = 0
        self.displayed = []

    def trace(self, channel, value):
        ms = round(1000 * (time.monotonic() - self.start))
        print(json.dumps([self.name, ms, channel, compact(value)]))
        if channel == "update" and value.get("status") == "completed" and value["toolCallId"] == "gem-1":
            text = value["rawOutput"]
            assert value["content"] == [{"type": "content", "content": {"type": "text", "text": text}}]
            self.displayed.append(text)
        if channel == "print":
            info = value.get("step_update", {}).get("tool_info", {})
            if "output" in info:
                self.displayed.append(info["output"])

    async def gemini(self, reader, writer):
        try:
            lines = (await reader.readuntil(b"\r\n\r\n")).decode().lower().split("\r\n")
            headers = dict(line.split(": ", 1) for line in lines[1:] if line)
            assert ":streamgeneratecontent?alt=sse" in lines[0]
            assert headers["x-goog-api-key"] == "offline_dummy"
            req = json.loads(await reader.readexactly(int(headers["content-length"])))
            self.trace("endpoint", lines[0])
            if req.get("tools"):
                self.requests.append(req)
                n = len(self.requests)
                self.trace(f"main:{n}", req["contents"])
                assert n <= 4
                part = CALL if n == 1 else {"text": f"ANSWER_{n}"}
                if self.name == "history" and n == 2:
                    part = {
                        "functionCall": {
                            "name": "call_mcp_tool",
                            "id": "gem-2",
                            "args": {
                                "ServerName": "fleet",
                                "ToolName": "ping",
                                "Arguments": {},
                            },
                        }
                    }
                self.trace("out", part)
            else:
                assert "conversation title generator" in str(req["systemInstruction"])
                self.titles.append(req)
                self.trace("title", req["contents"])
                part = {"text": "Offline title"}
            body = {
                "candidates": [{"content": {"role": "model", "parts": [part]}, "finishReason": "STOP"}],
                "usageMetadata": {"promptTokenCount": 10, "candidatesTokenCount": 3, "totalTokenCount": 13},
            }
            writer.write(b"HTTP/1.0 200 OK\r\nContent-Type: text/event-stream\r\n\r\n")
            writer.write(b"data: " + packet(body) + b"\n")
            await writer.drain()
        except Exception:  # noqa: BLE001 - fail the test on any server error
            traceback.print_exc()
            os._exit(1)
        finally:
            writer.close()

    async def mcp(self, reader, writer):
        try:
            async for line in reader:
                msg = json.loads(line)
                if "id" not in msg:
                    self.trace("notify", msg["method"])
                    continue
                method = msg["method"]
                if method == "initialize":
                    result = {
                        "protocolVersion": msg["params"]["protocolVersion"],
                        "capabilities": {"tools": {}},
                        "serverInfo": {"name": "fleet", "version": "1"},
                    }
                elif method == "tools/list":
                    result = {
                        "tools": [
                            {
                                "name": "read",
                                "description": "Return fixture",
                                "inputSchema": {
                                    "type": "object",
                                    "properties": {"path": {"type": "string"}},
                                    "required": ["path"],
                                },
                            }
                        ]
                    }
                    if self.name == "history":
                        result["tools"].append(
                            {"name": "ping", "description": "No-op", "inputSchema": {"type": "object"}}
                        )
                    self.listed.set()
                elif method == "tools/call":
                    self.calls += 1
                    params = msg["params"]
                    if self.calls == 1:
                        assert params["name"] == "read" and params["arguments"] == {"path": "screen.png"}
                        self.trace("held", params)
                        self.held.set()
                        await self.release.wait()
                        result = {
                            "content": blocks(DESCRIPTION if self.tool else "TEXT_RESULT", self.tool),
                            "isError": False,
                        }
                    else:
                        assert self.name == "history" and self.calls == 2 and params["name"] == "ping"
                        result = {"content": blocks("PONG", False), "isError": False}
                    self.trace("release", result)
                else:
                    writer.write(
                        packet(
                            {
                                "jsonrpc": "2.0",
                                "id": msg["id"],
                                "error": {"code": -32601, "message": "Unknown"},
                            }
                        )
                    )
                    continue
                writer.write(packet({"jsonrpc": "2.0", "id": msg["id"], "result": result}))
                await writer.drain()
        except Exception:  # noqa: BLE001 - fail the test on any server error
            traceback.print_exc()
            os._exit(1)
        finally:
            writer.close()

    async def raw(self, peer):
        config = self.home / ".gemini/config"
        (config / "agents").mkdir(parents=True)
        (config / "agents/fleet.md").write_text("""---
name: fleet
description: Image probe
mainAgent: true
subagent: false
excludeDefaultComponents: true
inheritCustomizations: false
inheritMcp: true
commandExecutionPolicy: "off"
tools: []
---
Use call_mcp_tool with ServerName fleet and ToolName read.
""")
        tools = ["read", "ping"] if self.name == "history" else ["read"]
        server = {
            "command": sys.executable,
            "args": ["-IB", str(LAB / "relay.py"), str(peer)],
            "enabledTools": tools,
        }
        (config / "mcp_config.json").write_bytes(packet({"mcpServers": {"fleet": server}}))
        cli = self.home / ".gemini/antigravity-cli"
        cli.mkdir()
        (cli / "settings.json").write_bytes(
            packet(
                {
                    "modelProvider": "gemini",
                    "permissions": {
                        "allow": [f"mcp(fleet/{name})" for name in tools],
                        "deny": [
                            "command(*)",
                            "read_file(*)",
                            "write_file(*)",
                            "read_url(*)",
                            "execute_url(*)",
                        ],
                    },
                }
            )
        )
        cwd = self.home / "work"
        cwd.mkdir()
        headless = self.name.startswith("print")
        args = (
            ["--no-server", "-p", "START_MARK", "--output-format", "stream-json", "--disable-slash-commands"]
            if headless
            else ["acp", "--disable-telemetry", "--include-default-customizations=false"]
        )
        proc = await asyncio.create_subprocess_exec(
            LAB / "bin/agy",
            *args,
            "--agent",
            "fleet",
            cwd=cwd,
            env={
                "HOME": str(self.home),
                "PATH": "/usr/bin:/bin",
                "AGY_CLI_DISABLE_AUTO_UPDATE": "true",
                "AGY_CLI_MODEL_API_MAX_RETRIES": "0",
                "GEMINI_API_KEY": "offline_dummy",
                "GOOGLE_GEMINI_BASE_URL": "http://127.0.0.1:39192",
            },
            stdin=asyncio.subprocess.PIPE,
            stdout=asyncio.subprocess.PIPE,
            limit=16 << 20,
        )

        async def send(i, method, **params):
            self.trace("send", [i, method, params])
            proc.stdin.write(packet({"jsonrpc": "2.0", "id": i, "method": method, "params": params}))
            await proc.stdin.drain()

        async def reply(i):
            while line := await proc.stdout.readline():
                msg = json.loads(line)
                if "id" in msg:
                    assert msg["id"] == i and "result" in msg, msg
                    if i >= 3:
                        self.trace("reply", msg)
                        assert msg["result"]["stopReason"] == "end_turn"
                    return msg["result"]
                assert msg["method"] == "session/update"
                update = msg["params"]["update"]
                if update["sessionUpdate"] in (
                    "tool_call",
                    "tool_call_update",
                    "user_message_chunk",
                    "agent_message_chunk",
                ):
                    self.trace("update", update)
            raise EOFError(i)

        if headless:
            self.release.set()
            proc.stdin.close()
            async for line in proc.stdout:
                event = json.loads(line)
                if event["event"] != "init":
                    self.trace("print", event)
            assert event["event"] == "result" and event["result"]["status"] == "SUCCESS"
        else:
            await send(1, "initialize", protocolVersion=1, clientCapabilities={})
            assert (await reply(1))["agentInfo"]["version"] == "1.6.1"
            await send(2, "session/new", cwd=str(cwd), mcpServers=[])
            sid = (await reply(2))["sessionId"]
            await self.listed.wait()
            await asyncio.sleep(0.1)
            await send(3, "session/prompt", sessionId=sid, prompt=blocks("START_MARK", self.user))
            first = asyncio.create_task(reply(3))
            await self.held.wait()
            assert not first.done()
            if self.steer is not None:
                prompt = blocks("STEER_MARK", self.steer)
                if self.name == "image-only":
                    prompt = prompt[1:]
                await send(4, "session/prompt", sessionId=sid, prompt=prompt)
                await first
                assert len(self.requests) == 1
            self.release.set()
            await (first if self.steer is None else reply(4))
            proc.stdin.close()
            async for line in proc.stdout:
                self.trace("late", json.loads(line))
        assert await proc.wait() == 0 and self.calls == len(tools)

    async def fleet(self):
        for name in ["workspace", "tool-state", "private", "state"]:
            (self.home / name).mkdir()
        (self.home / "workspace/screen.png").write_bytes(self.tool or PNG)
        (self.home / "private/sent.jsonl").touch()
        env = {"HOME": str(self.home), "PATH": "/run/lab/bin:/usr/bin:/bin", "FLEET_TEST_WASM": str(LAB)}
        if self.name == "fleet-no-grant":
            env["NO_MODEL_BLOBS"] = "1"
        test = await asyncio.create_subprocess_exec(
            LAB / "test",
            "--ignored",
            "--nocapture",
            "--exact",
            "wasm_models::agy::image",
            cwd=self.home,
            stdout=asyncio.subprocess.PIPE,
            env=env,
        )
        output, _ = await test.communicate()
        self.trace("events", output.decode())
        assert test.returncode == 0 and b"Committed" in output
        root = self.home / "private"
        prompt, reply = map(json.loads, (root / "sent.jsonl").read_bytes().splitlines())
        self.trace("prompt", prompt)
        self.trace("mcp", reply)
        assert prompt["method"] == "session/prompt" and prompt["params"]["prompt"] == blocks(
            "START_MARK", False
        )
        if self.tool:
            assert reply["result"] == {"content": blocks(DESCRIPTION, self.tool), "isError": False}
        else:
            (text,) = reply["result"]["content"]
            assert text["type"] == "text" and "fleet://blob/" in text["text"]
        (trace,) = root.glob("*/*.acp")
        for msg in map(json.loads, trace.read_bytes().splitlines()):
            update = msg.get("params", {}).get("update", {})
            if update.get("sessionUpdate") in ("tool_call", "tool_call_update", "agent_message_chunk"):
                self.trace("update", update)

    def check(self):
        def images(node):
            if isinstance(node, dict):
                assert "fileData" not in node
                if "inlineData" in node:
                    data = node["inlineData"]
                    assert data["mimeType"] == "image/png"
                    yield base64.b64decode(data["data"], validate=True)
                for child in node.values():
                    yield from images(child)
            elif isinstance(node, list):
                for child in node:
                    yield from images(child)

        def expect(node, *expected):
            assert list(images(node)) == [raw for raw in expected if raw]

        assert len(self.titles) == (0 if self.name.startswith("print") else 1)
        expect(self.titles, self.user)
        first, follow, *later = self.requests
        if self.name == "history":
            (last,) = later
            expect(last, self.tool, self.steer)
            assert last["contents"][:4] == follow["contents"]
            assert last["contents"][-1]["parts"][0]["functionResponse"]["response"] == {"output": "PONG"}
        else:
            assert not later
        expect(first, self.user)
        forwarded = self.tool if self.tool and len(self.tool) <= 10240 else None
        expect(follow, self.user, forwarded, self.steer)
        (start,) = first["contents"]
        assert start["role"] == "user" and "START_MARK" in start["parts"][0]["text"]
        expect(start, self.user)
        prior, call, response, *tail = follow["contents"]
        expect(prior, self.user)
        assert prior["role"] == "user" and "START_MARK" in prior["parts"][0]["text"]
        assert call["parts"][0]["functionCall"] == CALL["functionCall"]
        assert response["role"] == "model"
        (part,) = response["parts"]
        assert set(part) == {"functionResponse"}
        result = part["functionResponse"]
        assert result["id"] == "gem-1" and result["name"] == "call_mcp_tool"
        keys = {"id", "name", "response"}
        if forwarded:
            keys.add("parts")
            (media,) = result["parts"]
            assert set(media) == {"inlineData"}
        assert set(result) == keys
        expect(result.get("parts"), forwarded)
        assert set(result["response"]) == {"output"}
        text = result["response"]["output"]
        assert self.displayed == [text]
        if self.tool:
            assert text.startswith(DESCRIPTION + "\n[Resource offloaded to file://")
        elif self.name in ("baseline", "fleet-no-grant"):
            assert "fleet://blob/" in text
        else:
            assert text == "TEXT_RESULT"
        if self.steer is None:
            assert not tail
        else:
            (steer,) = tail
            assert steer["role"] == "user"
            if self.name != "image-only":
                assert "STEER_MARK" in steer["parts"][0]["text"]
            expect(steer, self.steer)
        self.trace(
            "pass",
            {
                "main": len(self.requests),
                "titles": len(self.titles),
                "mcp_bytes": len(self.tool or b""),
                "function_response_bytes": sum(map(len, images(result))),
            },
        )

    async def run(self):
        async with await asyncio.start_server(self.gemini, "127.0.0.1", 39192):
            if self.name.startswith("fleet") or self.name == "baseline":
                await self.fleet()
            else:
                peer = self.home / "peer"
                async with await asyncio.start_unix_server(self.mcp, peer):
                    await self.raw(peer)
        self.check()


async def main():
    suite = [case for case in CASES if case != "baseline"]
    for name in suite if sys.argv[1:] == ["images"] else sys.argv[1:]:
        async with asyncio.timeout(25):
            await Case(name).run()


asyncio.run(main())
