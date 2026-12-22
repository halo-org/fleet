"""Offline test only. Run with isolated.sh, not directly."""

import asyncio
import json
import os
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
    for action in (["connect", "tamper", "restore", "restart"] if cold else ["deny"]):
        marker = home / action
        while test.returncode is None and not marker.exists():
            await asyncio.sleep(0.01)
        assert test.returncode is None
        bundle, = root.glob("fleet-agy-*")
        script = bundle / "native.py"
        if action == "deny":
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
        else:
            await drained()
        marker.unlink()


def infer(number, request, deny):
    names = {f["name"] for t in request["tools"] for f in t["functionDeclarations"]}
    assert "call_mcp_tool" in names
    assert names <= {"call_mcp_tool", "list_resources", "read_resource", "manage_task"}, names
    assert "SYSTEM_MARK" in str(request["systemInstruction"])
    assert "Square an integer" in str(request), request["systemInstruction"]
    if number == 1:
        print("Declared:", sorted(names))
    order, results = [], []
    for item in request["contents"]:
        for part in item["parts"]:
            text = part.get("text", "")
            if "<USER_REQUEST>" in text:
                assert item["role"] == "user"
                order.append(text.split("<USER_REQUEST>")[1].split("</USER_REQUEST>")[0].strip())
            elif item["role"] == "model" and text:
                order.append(text)
            elif "functionCall" in part:
                call = part["functionCall"]
                assert item["role"] == "model" and call["name"] == "call_mcp_tool"
                assert call["args"] == {
                    "ServerName": "fleet", "ToolName": "square", "Arguments": {"n": [7, 49][len(results)]},
                }
                order.append(call["id"])
            elif "functionResponse" in part:
                result = part["functionResponse"]
                assert result["name"] == "call_mcp_tool"
                assert result["id"] == f"gem-{len(results) + 1}"
                results.append(result["response"])
                order.append(result["response"])
    print(f"Gemini #{number}: {order}")
    expected = [
        "START_MARK", "gem-1", {"output": '{"square":49}'}, "FIRST_MARK", "SECOND_MARK",
        "gem-2", {"error": "Encountered error in tool execution: Too large"}, "ANSWER", "QUEUE_MARK",
    ]
    assert order == expected[:[0, 1, 5, 7, 9][number]]
    if deny:
        assert number == 1 and "list_resources" in names
        return {"functionCall": {"name": "list_resources", "id": "denied", "args": {}}}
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


async def run(cold=False, deny=False):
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
            part = infer(count, request, deny)
            n = count + 1
            body = {
                "candidates": [{
                    "content": {"role": "model", "parts": [part]},
                    "finishReason": "STOP",
                }],
                "usageMetadata": {
                    "promptTokenCount": 5 * n, "cachedContentTokenCount": n,
                    "candidatesTokenCount": 1 + n, "thoughtsTokenCount": 4, "totalTokenCount": 6 * n + 5,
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
    env = {"HOME": str(home), "PATH": "/run/lab/bin:/usr/bin:/bin", "FLEET_TEST_WASM": str(LAB)}
    if cold:
        env["COLD"] = "1"
    async with await asyncio.start_server(gemini, "127.0.0.1", 39192):
        case = "native_tool" if deny else "held_callback"
        test = await asyncio.create_subprocess_exec(
            str(LAB / "test"), "--ignored", "--nocapture", "--exact", "wasm_models::agy::" + case,
            cwd=home, env=env,
        )
        if not deny:
            await check(test, home, cold)
        assert await test.wait() == 0
        assert count == (1 if cold or deny else 4)
        await drained()


asyncio.run(run())
asyncio.run(run(cold=True))
asyncio.run(run(deny=True))
