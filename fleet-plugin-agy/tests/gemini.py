"""Offline test only. Run with isolated.sh, not directly."""

import asyncio
import json
import os
import signal
import socket
import tempfile
import traceback
from pathlib import Path

LAB = Path("/run/lab")
assert Path.cwd() == LAB and os.getpid() > 0
assert socket.if_nameindex() == [(1, "lo")]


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


def infer(number, request):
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
                results.append(result["response"])
    print(f"Gemini #{number}: {users}, {results}")
    assert users == ["START_MARK", "FIRST_MARK", "SECOND_MARK", "QUEUE_MARK"][:[0, 1, 3, 3, 4][number]]
    if number < 4:
        assert "QUEUE_MARK" not in str(request)
    if number <= 2:
        n = 7 if number == 1 else json.loads(results[0]["output"].splitlines()[-1])["square"]
        return {"functionCall": {
            "name": "call_mcp_tool", "id": f"gem-{number}",
            "args": {"ServerName": "fleet", "ToolName": "square", "Arguments": {"n": n}},
        }}
    assert results[1]["error"].endswith("Too large") and len(results) == 2
    return {"text": "ANSWER" if number == 3 else "NEXT"}


async def run(cold):
    count = 0

    async def gemini(reader, writer):
        nonlocal count
        try:
            lines = (await reader.readuntil(b"\r\n\r\n")).decode().lower().split("\r\n")
            headers = dict(line.split(": ", 1) for line in lines[1:] if line)
            assert ":streamgeneratecontent?alt=sse" in lines[0]
            assert headers["x-goog-api-key"] == "offline_dummy"
            request = json.loads(await reader.readexactly(int(headers["content-length"])))
            count += 1
            body = {
                "candidates": [{
                    "content": {"role": "model", "parts": [infer(count, request)]},
                    "finishReason": "STOP",
                }],
                "usageMetadata": {
                    "promptTokenCount": 10, "cachedContentTokenCount": 2,
                    "candidatesTokenCount": 3, "thoughtsTokenCount": 4, "totalTokenCount": 17,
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
        assert count == (1 if cold else 4)
        await drained()


asyncio.run(run(False))
asyncio.run(run(True))
