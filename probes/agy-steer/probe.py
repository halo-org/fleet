"""Black-box comparison of ACP and stream-json. Run only via run.sh."""

import asyncio
import json
import os
import socket
import sys
import tempfile
from contextlib import asynccontextmanager
from pathlib import Path

from client import Client
from fixture import Fixture, setup

CASES = (
    "acp/tool/steer",
    "acp/tool/queue",
    "acp/tool/mixed",
    "acp/tool/burst",
    "acp/tool/paced",
    "acp/silent/steer",
    "acp/text/steer",
    "acp/propose/steer",
    "acp/propose/queue",
    "acp/tool/cancel",
    "acp/text/cancel",
    "acp/tool/steer-cancel",
    "acp/text/steer-cancel",
    "acp/tool/steer-reload",
    "acp/text/steer-reload",
    "print/tool/stream",
    "print/text/stream",
    "print/propose/stream",
)

START = ["START_MARK"]
TOOL = ["call", {"output": "REAL_MARK"}]
FOLLOWUP = {
    "silent": START + ["ANSWER_1"],
    "text": START + ["PARTIAL ANSWER_1"],
    "tool": START + TOOL,
    "propose": START + ["PARTIAL"] + TOOL,
}


async def finish(*prompts):
    for reply in await asyncio.gather(*prompts):
        assert reply["stopReason"] == "end_turn", reply


async def acp_turn(f, ui, first, action):
    queued = None
    if action in ("queue", "mixed"):
        queued = "QUEUE_MARK"
        f.trace("ui.queue", queued)

    prompts = [first]
    if action != "queue":
        prompts.append(ui.prompt("STEER_MARK"))
        if action == "paced":
            await finish(first)
        if action in ("burst", "paced"):
            prompts.append(ui.prompt("THIRD_MARK"))
        await finish(first)
        if len(prompts) == 3:
            await asyncio.wait(prompts[1:], return_when=asyncio.FIRST_COMPLETED)

    pending = [k for k, v in ui.replies.items() if not v.done()]
    f.trace("still held", pending)
    assert len(pending) == 1 and f.requests == [START]
    assert not f.cancelled.is_set()
    assert not f.calls or f.phase == "tool"
    assert "STEER_MARK" not in json.dumps(ui.updates)
    held = len(ui.updates)
    f.release()
    await finish(*prompts)
    assert not f.cancelled.is_set()
    assert len(f.calls) == (1 if f.phase in ("tool", "propose") else 0)
    assert len(f.requests) == 2
    assert "STEER_MARK" not in json.dumps(ui.updates)
    if f.calls:
        assert any(
            u.get("toolCallId") == "gem-1" and u.get("status") == "completed"
            for u in ui.updates[held:]
        )
    prefix = FOLLOWUP[f.phase]
    if action == "queue":
        assert f.requests[1] == prefix
    elif action in ("burst", "paced"):
        order = f.requests[1][-2:]
        f.trace("steer.order", order)
        assert f.requests[1][:-2] == prefix
        expected = ["STEER_MARK", "THIRD_MARK"]
        assert order == expected or (action == "burst" and order == expected[::-1])
    else:
        assert f.requests[1] == prefix + ["STEER_MARK"]
    assert any(
        u["sessionUpdate"] == "agent_message_chunk" and "ANSWER_2" in u["content"]["text"]
        for u in ui.updates[held:]
    )

    if queued:
        await finish(ui.prompt(queued))
        assert f.requests[2:] == [f.requests[1] + ["ANSWER_2", queued]]


async def stream(f, ui, first):
    second = ui.prompt("STEER_MARK")
    await ui.proc.stdin.drain()
    await asyncio.sleep(0.4)
    assert not first.done() and not second.done() and f.requests == [START]
    f.release()
    a, b = await asyncio.gather(first, second)
    assert a["status"] == b["status"] == "SUCCESS"
    assert a["conversation_id"] == b["conversation_id"]
    if f.phase == "text":
        assert f.requests == [START, FOLLOWUP["text"] + ["STEER_MARK"]]
        assert a["response"].strip() == "PARTIAL ANSWER_1"
        assert b["response"].strip() == "ANSWER_2"
    else:
        prefix = FOLLOWUP[f.phase]
        assert f.requests == [START, prefix, prefix + ["ANSWER_2", "STEER_MARK"]]
        assert a["response"].strip().endswith("ANSWER_2")
        assert b["response"].strip() == "ANSWER_3"


async def cancel(f, ui, first, action):
    current = first
    if action != "cancel":
        current = ui.prompt("STEER_MARK")
        await finish(first)
    assert not current.done() and not f.cancelled.is_set()
    ui.cancel()
    assert (await current)["stopReason"] == "cancelled"
    await f.cancelled.wait()
    assert f.requests == [START]
    if f.phase == "tool":
        assert any(
            u.get("toolCallId") == "gem-1" and u.get("status") == "failed"
            for u in ui.updates
        )


async def after_cancel(f, ui, action):
    assert f.requests == [START]
    await finish(ui.prompt("AFTER_MARK"))
    expected = START.copy()
    if f.phase == "tool":
        expected.extend(["call", {"error": "Tool execution was canceled"}])
    if action != "cancel":
        expected.append("STEER_MARK")
    assert f.requests == [START, expected + ["AFTER_MARK"]]


async def run(case, home, tasks):
    mode, phase, action = case.split("/")
    f = Fixture(phase)
    setup(home)

    @asynccontextmanager
    async def client(load=None):
        ui = Client(mode, home, f.trace)
        await ui.start(tasks, load)
        try:
            yield ui
        finally:
            await ui.close()

    model = await asyncio.start_server(
        lambda r, w: tasks.create_task(f.model(r, w)), "127.0.0.1", 39192
    )
    mcp = await asyncio.start_unix_server(
        lambda r, w: tasks.create_task(f.mcp(r, w)), home / "mcp.sock"
    )
    async with model, mcp:
        async with client() as ui:
            if ui.acp:
                await f.listed.wait()
                await asyncio.sleep(0.2)
            first = ui.prompt("START_MARK")
            await f.blocked.wait()
            if phase in ("text", "propose"):
                await ui.partial.wait()
            assert not first.done() and f.requests == [START]
            if action == "stream":
                await stream(f, ui, first)
            elif action in ("cancel", "steer-cancel", "steer-reload"):
                await cancel(f, ui, first, action)
                if action != "steer-reload":
                    await after_cancel(f, ui, action)
            else:
                await acp_turn(f, ui, first, action)

        if action == "steer-reload":
            async with client(ui.session) as loaded:
                replay = [
                    u["content"]["text"]
                    for u in loaded.updates
                    if u["sessionUpdate"] == "user_message_chunk"
                ]
                f.trace("load.users", replay)
                assert replay == START
                if phase == "text":
                    assert any(
                        u["sessionUpdate"] == "agent_message_chunk"
                        and u["content"]["text"].strip() == "PARTIAL"
                        for u in loaded.updates
                    )
                await after_cancel(f, loaded, action)
                assert "STEER_MARK" not in json.dumps(loaded.updates)


async def main():
    assert os.getpid() == 1 and socket.if_nameindex() == [(1, "lo")]
    cases = sys.argv[1:] or CASES
    for case in cases:
        if case not in CASES:
            sys.exit(f"Unknown case: {case}. Choose from {CASES}")
    for case in cases:
        print("===", case)
        with tempfile.TemporaryDirectory() as home:
            async with asyncio.timeout(20), asyncio.TaskGroup() as tasks:
                await run(case, Path(home), tasks)
        print("PASS", case)


asyncio.run(main())
