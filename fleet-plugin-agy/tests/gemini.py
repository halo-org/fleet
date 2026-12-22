"""Offline test only. Run with isolated.sh, not directly."""

import asyncio
import base64
import hashlib
import json
import os
import re
import signal
import socket
import struct
import tempfile
import traceback
import zlib
from pathlib import Path

LAB = Path("/run/lab")
assert Path.cwd() == LAB and os.getpid() > 0
assert socket.if_nameindex() == [(1, "lo")]


def png():
    def chunk(name, data):
        return struct.pack(">I", len(data)) + name + data + struct.pack(">I", zlib.crc32(name + data))

    header = struct.pack(">IIBBBBB", 384, 256, 8, 2, 0, 0, 0)
    rows = b"".join(b"\0" + hashlib.shake_256(bytes([i])).digest(384 * 3) for i in range(256))
    return (b"\x89PNG\r\n\x1a\n" + chunk(b"IHDR", header)
            + chunk(b"IDAT", zlib.compress(rows)) + chunk(b"IEND", b""))


IMAGE = (LAB / "image.png").read_bytes()
TOOL = base64.b64decode("iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAQAAAC1HAwCAAAAC0lEQVR42mNkYAAAAAYAAjCB0C8AAAAASUVORK5CYII=")
RESTART = png()


def packet(value):
    return (json.dumps(value) + "\n").encode()


async def drained():
    for _ in range(200):
        running = []
        for proc in Path("/proc").glob("[0-9]*"):
            try:
                if proc.samefile("/proc/self") or not (proc / "ns/pid").samefile("/proc/self/ns/pid"):
                    continue
                name = (proc / "cmdline").read_bytes().split(b"\0")[0]
                if name and name not in (b"timeout", b"/run/lab/test"):
                    running.append(name)
            except (FileNotFoundError, ProcessLookupError, PermissionError):
                continue
        if not running:
            return
        await asyncio.sleep(0.01)
    raise AssertionError(f"left running: {running}")


async def check(test, home, cold):
    root = home / "private"
    for action in (["connect", "tamper", "restore", "crash", "restart"] if cold else ["deny"]):
        marker = home / action
        while test.returncode is None and not marker.exists():
            await asyncio.sleep(0.01)
        assert test.returncode is None
        bundle, = root.glob("fleet-agy-*")
        script = bundle / "native.mjs"
        if action == "deny":
            invalid = await asyncio.create_subprocess_exec(bundle / "sh", "-c", "exit 0")
            assert await invalid.wait() == 1
            job, = root.glob("?" * 16 + ".sock")
            reader, writer = await asyncio.open_unix_connection(job)
            writer.write(packet({"hookEventName": "PreToolUse", "conversationId": "wrong",
                                 "rootConversationId": "wrong", "toolCall": {"name": "run_command"}}))
            assert json.loads(await reader.readline())["decision"] == "deny"
            writer.close()
            async with asyncio.timeout(2):
                while job.exists():
                    await asyncio.sleep(0.01)
        elif action == "connect":
            owner, = root.glob("?" * 32 + ".sock")
            _, abandoned = await asyncio.open_unix_connection(owner)
            abandoned.write(b"{")
            await abandoned.drain()
        elif action == "tamper":
            await drained()
            assert not list(root.glob("*.sock")), "owner was killed instead of shutting down"
            abandoned.close()
            script.rename(home / "saved")
            script.symlink_to(home / "saved")
        elif action == "restore":
            (home / "saved").replace(script)
        elif action == "crash":
            owner = int((home / "owner").read_text())
            assert os.getpgid(int((home / "child").read_text())) == owner
            os.kill(owner, signal.SIGKILL)
            await drained()
            assert (root / "agy.lock").is_dir()
        else:
            await drained()
            (root / "agy.lock").rmdir()
        marker.unlink()


def check_images(request, expected, restart=False):
    parts = [part for item in request["contents"] for part in item["parts"]]
    found = []
    for part in parts:
        for block in [part, *part.get("functionResponse", {}).get("parts", [])]:
            if "inlineData" in block:
                image = block["inlineData"]
                data = base64.b64decode(image["data"], validate=True)
                found.append((image["mimeType"], data))
    print("Inline:", [(mime, len(data), hashlib.sha256(data).hexdigest()[:12]) for mime, data in found])
    body = json.dumps(request)
    assert body.count('"inlineData"') == len(found)
    for _, data in found:
        assert body.count(base64.b64encode(data).decode()) == 1
    if restart:
        mime, data = found.pop()
        assert mime == "image/jpeg"
        assert hashlib.sha256(data).hexdigest() == "bd7ddfa655fac49b8e6786e2c7db9b167fa8568608ccd15a737c9d263beef7ef"
        assert base64.b64encode(RESTART).decode() not in body
    assert found == [("image/png", data) for data in expected]


def infer(number, request):
    check_images(request, [IMAGE] if number == 1 else [IMAGE, TOOL], restart=number >= 5)
    names = {f["name"] for t in request["tools"] for f in t["functionDeclarations"]}
    assert "call_mcp_tool" in names
    assert names <= {"call_mcp_tool", "list_resources", "read_resource", "manage_task"}, names
    assert "SYSTEM_MARK" in str(request["systemInstruction"])
    assert "Square an integer" in str(request), request["systemInstruction"]
    users, results = [], []
    for item in request["contents"]:
        for part in item["parts"]:
            if "<USER_REQUEST>" in part.get("text", ""):
                assert item["role"] == "user"
                users.append(part["text"].split("<USER_REQUEST>")[1].split("</USER_REQUEST>")[0].strip())
            if "functionResponse" in part:
                result = part["functionResponse"]
                assert result["name"] == "call_mcp_tool"
                assert result["id"] == f"gem-{len(results) + 1}"
                assert len(result.get("parts", [])) == (1 if not results else 0)
                results.append(result["response"])
    print(f"Gemini #{number}: {users}, {len(results)} results")
    assert re.fullmatch(r"START_MARK\nImage: fleet://blob/\d+\nEND_MARK", users[0])
    if number == 6:
        assert users.pop() == "FAIL_MARK"
    if number >= 5:
        assert re.fullmatch(r"Image: fleet://blob/\d+", users.pop())
    assert users[1:] == ["FIRST_MARK", "SECOND_MARK", "QUEUE_MARK"][:[0, 0, 2, 2, 3, 3, 3][number]]
    if number < 4:
        assert "QUEUE_MARK" not in str(request)
    if number <= 2:
        n = 7 if number == 1 else json.loads(results[0]["output"].splitlines()[1])["square"]
        return {"functionCall": {
            "name": "call_mcp_tool", "id": f"gem-{number}",
            "args": {"ServerName": "fleet", "ToolName": "square", "Arguments": {"n": n}},
        }}
    assert results[1]["error"].endswith("Too large") and len(results) == 2
    if number == 6:
        return None
    return {"text": {3: "ANSWER", 4: "NEXT", 5: "RESTARTED"}[number]}


async def run(cold):
    count = titles = 0

    async def gemini(reader, writer):
        nonlocal count, titles
        try:
            lines = (await reader.readuntil(b"\r\n\r\n")).decode().lower().split("\r\n")
            headers = dict(line.split(": ", 1) for line in lines[1:] if line)
            assert ":streamgeneratecontent?alt=sse" in lines[0]
            assert headers["x-goog-api-key"] == "offline_dummy"
            request = json.loads(await reader.readexactly(int(headers["content-length"])))
            print("Native destination:", lines[0])
            if request.get("tools"):
                assert "gemini-3.1-pro-preview:" in lines[0]
                count += 1
                part = infer(count, request)
                if part is None:
                    error = {"code": 429, "message": "UPSTREAM_MARK", "status": "RESOURCE_EXHAUSTED"}
                    writer.write(b"HTTP/1.0 429 Too Many Requests\r\nContent-Type: application/json\r\n\r\n")
                    writer.write(packet({"error": error}))
                    await writer.drain()
                    writer.close()
                    return
                n = count + 1
            else:
                assert "gemini-3.1-flash-lite:" in lines[0]
                assert "conversation title generator" in str(request["systemInstruction"])
                check_images(request, [IMAGE])
                titles += 1
                part = {"text": "Offline title"}
                n = 11
            body = {
                "candidates": [{
                    "content": {"role": "model", "parts": [part]},
                    "finishReason": "STOP",
                }],
                "usageMetadata": {
                    "promptTokenCount": 5 * n, "cachedContentTokenCount": n,
                    "candidatesTokenCount": n + 1, "thoughtsTokenCount": 4, "totalTokenCount": 6 * n + 5,
                },
            }
            writer.write(b"HTTP/1.0 200 OK\r\nContent-Type: text/event-stream\r\n\r\n")
            writer.write(b"data: " + packet(body) + b"\n")
            await writer.drain()
            writer.close()
        except Exception:
            traceback.print_exc()
            os._exit(1)

    home = Path(tempfile.mkdtemp())
    root = home / "private"
    (home / "tool.png").write_bytes(TOOL)
    (home / "restart.png").write_bytes(RESTART)
    root.mkdir()
    (home / "state").mkdir()
    assert set(os.listdir(LAB / "bin")) == {"node", "agy"}
    env = {"HOME": str(home), "PATH": "/run/lab/bin", "FLEET_TEST_WASM": str(LAB)}
    if cold:
        env["COLD"] = "1"
    async with await asyncio.start_server(gemini, "127.0.0.1", 39192):
        test = await asyncio.create_subprocess_exec(
            str(LAB / "test"), "--ignored", "--nocapture", "--exact", "wasm_process::agy::held_callback",
            cwd=home, env=env,
        )
        await check(test, home, cold)
        assert await test.wait() == 0
        prompts = [json.loads(line) for line in (home / "prompts").read_text().splitlines()]
        assert len({session for session, _ in prompts}) == 1
        expected = [[hashlib.sha256(IMAGE).hexdigest()]]
        if not cold:
            expected.extend([[], [hashlib.sha256(RESTART).hexdigest()], []])
        assert [images for _, images in prompts] == expected
        print("ACP prompt image hashes:", expected)
        print("Titles:", titles)
        assert titles == 1
        assert count == (1 if cold else 6)
        settings, = root.glob("*/.gemini/antigravity-cli/settings.json")
        print("Native settings keys after shutdown:", sorted(json.loads(settings.read_text())))
        await drained()


asyncio.run(run(False))
asyncio.run(run(True))
