"""Stock agy 1.6.1 per-turn forks. Run only via fork.sh."""

import asyncio
import json
import os
import signal
import socket
import sys
import tempfile
import traceback
from pathlib import Path

from probe import Client, ROOT, proposals, setup
from server import Fixture, call

CASES = (
    "stale",
    "silent",
    "live",
    "before",
    "after",
    "retry",
    "print",
    "lost",
    "hook",
    "overlap",
)
PRINT = ("print", "lost", "hook")
CRASH = ("before", "after", "retry", "lost")
STEER = ("hook", "overlap")
START = ["user:START", "BASE"]
CANCEL = {"error": "Tool execution was canceled"}
RESULT = {"output": "RECEIPT"}


def project(contents):
    history = []
    for item in contents:
        role = item["role"]
        for part in item["parts"]:
            if "functionCall" in part:
                assert role == "model"
                assert part["functionCall"] == call("write", 1)["functionCall"]
                history.append("call:gem-1")
            elif "functionResponse" in part:
                result = part["functionResponse"]
                assert role == "model" and result["id"] == "gem-1"
                assert result["name"] == "call_mcp_tool"
                history.append(result["response"])
            elif role == "user":
                text = part["text"]
                if "<SYSTEM_MESSAGE>" in text:
                    assert "stopped due to server restart" in text
                    history.append("restart")
                else:
                    assert text.startswith("<USER_REQUEST>\n")
                    value, _, _ = text.partition("\n</USER_REQUEST>")
                    history.append("user:" + value.removeprefix("<USER_REQUEST>\n"))
            else:
                assert role == "model"
                history.append(part["text"])
    return history


class Lab(Fixture):
    def __init__(self, case):
        super().__init__(case)
        self.announced = asyncio.Event()
        self.script = []
        self.children = set()

    def trace(self, source, value):
        super().trace(source, value)
        if source == "acp.update" and value.get("sessionUpdate") == "tool_call":
            self.announced.set()
        if source == "print" and value.get("step_update", {}).get("state") == "ACTIVE":
            if value["step_update"]["step_type"] == "tool":
                self.announced.set()

    async def model(self, reader, writer):
        path, request = await self.read_request(reader)
        self.trace("gemini.in", [path, request["contents"]])
        if not request.get("tools"):
            await self.respond(writer, [[{"text": "TITLE"}]])
            return
        history = project(request["contents"])
        self.trace("history", history)
        self.requests.append((path, history))
        parts = self.script.pop(0) if self.script else [{"text": "UNEXPECTED"}]
        await self.respond(writer, [parts])

    def check(self, expected, model="gemini-3.1-pro-preview"):
        [(path, actual)] = self.requests
        assert f"/models/{model}:" in path
        assert actual == expected, (actual, expected)
        assert not self.script
        self.requests.clear()


def ids(client):
    if client.acp:
        return {
            u["content"]["text"].strip(): u["messageId"]
            for u in client.updates
            if u.get("sessionUpdate") in ("agent_message_chunk", "agent_thought_chunk")
        }
    return {
        step["text_delta"].strip(): f"step-{step['step_index']}"
        for event in client.updates
        if (step := event.get("step_update", {})).get("text_delta", "").strip()
    }


async def finish(client, turn, expected, model="gemini-3.1-pro-preview"):
    reply = await turn
    if client.acp:
        assert reply["result"]["stopReason"] == "end_turn"
    else:
        assert reply["status"] == "SUCCESS"
        assert reply["conversation_id"] == client.session
    client.fixture.check(expected, model)


async def prompt(client, prefix, text, answer, *, restart=False, switch=False):
    model = "gemini-3.1-pro-preview"
    if switch:
        params = {"sessionId": client.session, "modelId": "gemini-3.6-flash-low"}
        reply = await client.rpc("session/set_model", params)
        assert "error" not in reply
        model = "gemini-3.6-flash"
    client.fixture.script.append([{"text": answer}])
    expected = prefix + ["user:" + text] + (["restart"] if restart else [])
    await finish(client, client.prompt(text), expected, model)


async def fork(client, source, mid=None, *, invalid=False, **fields):
    params = dict(
        fields, sessionId=source, cwd=str(client.home / "work"), mcpServers=[]
    )
    if mid is not None:
        params["_meta"] = {"jetbrains": {"air": {"fork": {"messageId": mid}}}}
    offset = len(client.updates)
    reply = await client.rpc("session/fork", params)
    if invalid:
        assert reply["error"]["code"] == -32602
        return
    child = reply["result"]["sessionId"]
    assert child != source and child not in client.fixture.children
    client.fixture.children.add(child)
    assert not any("content" in u or "toolCallId" in u for u in client.updates[offset:])
    client.session = child
    return child


async def inspect(client, source, mid, prefix, *, switch=False):
    await fork(client, source, mid)
    await prompt(client, prefix, "BRANCH", "CHILD", switch=switch)


async def headless(lab, home, session, prefix):
    client = Client(lab, home, False)
    await client.start(session)
    await prompt(client, prefix, "RESUME", "PRINT", restart=True)
    assert client.session == session
    await client.close()


async def kill(client):
    client.proc.kill()
    assert await client.proc.wait() == -signal.SIGKILL
    await client.reader
    lab = client.fixture
    lab.trace("SIGKILL", client.session)
    lab.pending.clear()
    lab.blocked.clear()


def effect(client):
    lab = client.fixture
    params = lab.calls[-1]["params"]
    assert params["_meta"]["antigravity.google/conversation_id"] == client.session
    journal = client.home.parent / "effects"
    with journal.open("a") as f:
        print(params["arguments"]["label"], file=f, flush=True)
        os.fsync(f.fileno())
    lab.trace("effects", journal.read_text().splitlines())


async def retry(client, source, base):
    lab = client.fixture
    await fork(client, source, base)
    lab.script.append([call("write", 1)])
    turn = client.prompt("WORK")
    await lab.blocked.wait()
    lab.check(START + ["user:WORK"])
    effect(client)
    lab.script.append([{"text": "RETRIED"}])
    lab.release("SECOND")
    expected = START + ["user:WORK", "call:gem-1", {"output": "SECOND"}]
    await finish(client, turn, expected)


async def controls(client, source, base, full):
    await inspect(client, source, "step-0", START)
    for mid in ("gem-1", "step-99", "bad"):
        await fork(client, source, mid, invalid=True)
    for fields in (
        {},
        {"messageId": base},
        {"_meta": {"jetbrains.air.fork": {"messageId": base}}},
    ):
        await fork(client, source, **fields)
        await prompt(client, full, "BRANCH", "CHILD")


async def hold(client, source, base):
    lab = client.fixture
    case = lab.case
    prefix = START + ["user:WORK"]
    if not client.acp:
        prefix.append("restart")
    parts = []
    if case not in ("silent", "lost"):
        parts = [{"thought": True, "text": "PLAN"}, {"text": "PRE"}]
    lab.script.append([*parts, call("write", 1)])
    turn = client.prompt("WORK")
    await lab.blocked.wait()
    await lab.announced.wait()
    lab.check(prefix)
    assert not turn.done() and client.session == source
    meta = lab.calls[0]["params"]["_meta"]
    assert meta["antigravity.google/conversation_id"] == source
    assert "gem-1" not in str(lab.calls[0]) and "messageId" not in meta
    (tool,) = proposals(client)
    assert "messageId" not in tool
    held = ids(client).get("PRE")
    if client.acp:
        assert tool["toolCallId"] == "gem-1"
        if case == "silent":
            assert ids(client) == {"BASE": base}
        else:
            assert held == ids(client)["PLAN"] == "step-3"
    else:
        assert tool["step_index"] == 5
        if case == "lost":
            assert not held
            held = f"step-{tool['step_index']}"
        else:
            assert held == "step-4"
    lab.trace("checkpoint", [source, base, held, tool])
    pending = prefix + (["PRE"] if parts else []) + ["call:gem-1"]
    return turn, held, pending


def check_replay(client, saved):
    replay = ids(client)
    client.fixture.trace("ids", [saved, replay])
    assert all(replay[k] == v for k, v in saved.items())
    users = [
        u for u in client.updates if u.get("sessionUpdate") == "user_message_chunk"
    ]
    assert users and all("messageId" not in u for u in users)
    (loaded,) = proposals(client)
    assert "messageId" not in loaded and loaded["toolCallId"] == "gem-1"
    if client.fixture.case in CRASH:
        assert loaded["status"] == "failed" and "rawOutput" not in loaded
    else:
        assert loaded["status"] == "completed" and loaded["rawOutput"] == "RECEIPT"
    return [u["content"]["text"] for u in users]


async def reload_child(client, source, saved, complete):
    lab = client.fixture
    child = await fork(client, source, saved["FINAL"])
    await kill(client)
    lab.listed.clear()
    reopened = Client(lab, client.home, True)
    await reopened.start(child, replay=True)
    expected = {k: saved[k] for k in ("BASE", "PLAN", "PRE", "FINAL")}
    assert check_replay(reopened, expected) == ["START", "WORK"]
    assert ids(reopened) == expected
    await prompt(reopened, complete, "REOPEN", "CHECKED", restart=True)
    await reopened.close()


async def run(lab, home):
    case = lab.case
    setup(home, structured=False)
    if case == "hook":
        hook = {"type": "command", "command": f"python3 {ROOT}/fork.py hook-reply"}
        config = {"fleet": {"PreInvocation": [hook]}}
        (home / ".gemini/config/hooks.json").write_text(json.dumps(config))
    client = Client(lab, home, case not in PRINT)
    await client.start()
    await prompt(client, [], "START", "BASE")
    source = client.session
    base = ids(client)["BASE"]
    assert base == "step-1"
    if case in PRINT:
        await client.close()
        client = Client(lab, home, False)
        await client.start(source)

    turn, held, pending = await hold(client, source, base)
    if case != "before":
        effect(client)

    if case == "live":
        await inspect(client, source, held, pending + [{"output": ""}])
        first_child = client.session
        assert not turn.done() and len(lab.pending) == 1
        client.session = source
    if case == "overlap":
        second = client.prompt("STEER")
        assert (await turn)["result"]["stopReason"] == "end_turn"
        turn = second
    saved = {"BASE": base}
    if case in CRASH:
        complete = full = pending + [CANCEL]
        final = held
        await kill(client)
        assert not turn.done()
    else:
        followup = pending + [RESULT]
        if case in STEER:
            followup.append("user:STEER")
        lab.script.append([{"text": "FINAL"}])
        lab.release("RECEIPT")
        await finish(client, turn, followup)
        final = ids(client)["FINAL"]
        complete = followup + ["FINAL"]
        if case == "print":
            saved.update(ids(client))
            await client.close()
            client = Client(lab, home, False)
            await client.start(source)
        await prompt(client, complete, "STALE", "TAIL", restart=case == "print")
        assert client.session == source
        stale = ["user:STALE", "restart"] if case == "print" else ["user:STALE"]
        full = complete + stale + ["TAIL"]
        if case == "live":
            client.session = first_child
            previous = pending + [{"output": ""}, "user:BRANCH", "CHILD"]
            await prompt(client, previous, "AGAIN", "RECHECK")
            await inspect(client, source, held, complete)
            await client.close()
            return
        await kill(client)

    saved.update(ids(client))
    lab.listed.clear()
    client = Client(lab, home, True)
    direct = case == "after"
    await client.start(source, replay=True, initialize_only=direct)
    if not direct:
        check_replay(client, saved)
    assert not lab.requests and len(lab.calls) == 1
    await inspect(client, source, final, complete, switch=case == "stale")
    await inspect(client, source, base, START)
    if held and held != final:
        cut = pending + [RESULT] if case in STEER else complete
        await inspect(client, source, held, cut)
    if case == "print":
        await inspect(client, source, "step-5", complete)
    if case == "silent":
        for mid in ("step-2", "step-3", "step-4"):
            await inspect(client, source, mid, complete)
    if case == "stale":
        await controls(client, source, base, full)
    if case == "retry":
        await retry(client, source, base)
    if case in ("print", "lost"):
        child = await fork(client, source, final)
        await client.close()
        await headless(lab, home, child, complete)
        await headless(lab, home, source, full)
    else:
        if not direct:
            client.session = source
            await prompt(client, full, "ORIGINAL", "PARENT", restart=True)
        if case == "stale":
            await reload_child(client, source, saved, complete)
        else:
            await client.close()


async def main():
    for case in sys.argv[1:] or CASES:
        if case not in CASES:
            sys.exit(f"Unknown case: {case}. Choose from {CASES}")
        print("===", case)
        with tempfile.TemporaryDirectory() as tmp:
            lab = Lab(case)
            model = await asyncio.start_server(lab.model, "127.0.0.1", 39192)
            mcp = await asyncio.start_server(lab.mcp, "127.0.0.1", 39193)
            async with model, mcp:
                try:
                    async with asyncio.timeout(20):
                        await run(lab, Path(tmp) / "home")
                    journal = Path(tmp) / "effects"
                    effects = []
                    if journal.exists():
                        effects = journal.read_text().splitlines()
                    lab.trace("journal", effects)
                    assert len(lab.calls) == (2 if case == "retry" else 1)
                    count = 0 if case == "before" else len(lab.calls)
                    assert effects == ["write"] * count
                    assert not lab.requests and not lab.pending
                except Exception:
                    traceback.print_exc()
                    os._exit(1)
            print("PASS", case, len(lab.children), "forks")


if __name__ == "__main__":
    assert socket.if_nameindex() == [(1, "lo")]
    if sys.argv[1:] == ["hook-reply"]:
        event = json.load(sys.stdin)
        inject = {"injectSteps": [{"userMessage": "STEER"}]}
        print(json.dumps(inject if event["invocationNum"] == 1 else {}))
    else:
        assert os.getpid() == 1
        asyncio.run(main())
