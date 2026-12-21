"""Run with run.sh steering. Only the test fixture sees Gemini requests."""

import asyncio
import json
import subprocess
import sys
import tempfile
from pathlib import Path

from probe import ROOT, Client, setup
from server import Fixture, call, packet

CHAIN = ("print", "acp", "repeat")
CRASH = ("before", "during", "after")
CASES = (*CHAIN, "batch", "media", *CRASH)
STEERS = ["[fleet:2] Adjust course", "[fleet:4] Adjust course"]
PNG = (
    "iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAQAAAC1HAwCAAAAC0lEQVR42mNk"
    "YAAAAAYAAjCB0C8AAAAASUVORK5CYII="
)
IMAGE = {
    "type": "image",
    "source": {"type": "base64", "media_type": "image/png", "data": PNG},
}


def transcript(path):
    return [json.loads(line) for line in path.read_text().splitlines()]


def user_text(content):
    assert content.startswith("<USER_REQUEST>\n") and "\n</USER_REQUEST>" in content
    return content.split("\n</USER_REQUEST>")[0].removeprefix("<USER_REQUEST>\n")


def injected(rows):
    return [
        (r["step_index"], user_text(r["content"]))
        for r in rows
        if (r["type"], r["source"], r["status"]) == ("USER_INPUT", "SYSTEM_SDK", "DONE")
    ]


def tagged(inputs):
    return [f"[fleet:{mid}] {text}" for mid, text in inputs]


class UI:
    def __init__(self, home, trace, case):
        self.home = home
        self.trace = trace
        self.case = case
        self.session = None
        self.hooks = []
        self.pulls = []
        self.held = asyncio.Event()
        self.release = asyncio.Event()
        self.socket = home.parent / "hook.sock"
        handler = {
            "type": "command",
            "command": f"python3 {ROOT}/hook.py {self.socket}",
        }
        hooks = {k: [handler] for k in ("PreInvocation", "PostInvocation", "Stop")}
        (home / ".gemini/config/hooks.json").write_text(json.dumps({"fleet": hooks}))

    def inbox(self, op):
        result = json.loads(
            subprocess.check_output([ROOT / "inbox", self.home.parent / "fleet.db", op])
        )
        self.trace("fleet." + op, result)
        return result

    def reconcile(self):
        state = self.inbox("inspect")
        assert state["pending"]
        task, *steers = state["history"]
        assert task == [1, "START_MARK"] and tagged(steers) == STEERS
        seen = injected(transcript(self.path))
        matches = {
            text: [i for i, value in seen if value == text] for text in tagged(steers)
        }
        self.trace("fleet.ack", matches)
        return matches

    def pull(self):
        new = self.inbox("pull")["new"]
        self.pulls.append(tagged(new))
        steps = [{"userMessage": text} for text in self.pulls[-1]]
        if self.case == "repeat" and not steps:
            steps = [{"userMessage": text} for text in self.pulls[0]]
        if self.case == "media":
            steps.append({"userMessage": [IMAGE]})
        return {"injectSteps": steps} if steps else {}

    async def hook(self, reader, writer):
        try:
            event = json.loads(await reader.readline())
            reply = await self.handle(event)
            if reply is not None:
                self.trace("hook.out", reply)
                writer.write(packet(reply))
        finally:
            writer.close()

    async def handle(self, event):
        name = event["hookEventName"]
        sid = event["conversationId"]
        if self.session is None:
            self.session = sid
        assert sid == self.session == event["rootConversationId"]
        self.path = Path(event["transcriptPath"])
        assert self.path.resolve().is_relative_to(self.home)
        rows = transcript(self.path)
        n = event.get("invocationNum")
        self.hooks.append((name, n, injected(rows)))
        self.trace(
            name,
            [n, event.get("initialNumSteps"), event["lastUserInput"], injected(rows)],
        )
        if name == "PreInvocation" and n == 0:
            latest = next(r for r in reversed(rows) if r["type"] == "USER_INPUT")
            assert latest["source"] == "USER_EXPLICIT"
            assert user_text(latest["content"]) == event["lastUserInput"]
        if name == "PostInvocation" and n == 1 and self.case != "media":
            assert event["lastUserInput"] == STEERS[-1]
        if name == "PreInvocation" and n > 0:
            if n == 1:
                assert event["initialNumSteps"] == (4 if self.case == "batch" else 3)
            assert rows[-1]["status"] == "DONE"
            assert rows[-1]["content"].endswith(
                f"RESULT_{2 if self.case == 'batch' else n}"
            )
            reply = self.pull()
        else:
            reply = {}
        if n == 1 and (self.case, name) in (
            ("before", "PreInvocation"),
            ("after", "PostInvocation"),
        ):
            self.held.set()
            await self.release.wait()
            return None
        return reply


class Gemini(Fixture):
    def __init__(self, case):
        super().__init__(case)
        self.inflight = asyncio.Event()

    async def model(self, reader, writer):
        path, req = await self.read_request(reader)
        self.trace("model.in", [path, req["contents"]])
        if not req.get("tools"):
            await self.respond(writer, [[{"text": "TITLE_MARK"}]])
            return
        self.requests.append(req)
        i = len(self.requests)
        if i == 2 and self.case == "during":
            self.inflight.set()
            await reader.read()
            writer.close()
            return
        if i == 1 and self.case == "batch":
            parts = [call("lookup1", 1), call("lookup2", 2)]
        elif i == 1 or (i == 2 and self.case in CHAIN):
            parts = [call(f"lookup{i}", i)]
        else:
            parts = [{"text": f"ANSWER_{i}"}]
        await self.respond(writer, [parts])


def part_label(part):
    if "functionCall" in part:
        fn = part["functionCall"]
        assert fn["name"] == "call_mcp_tool"
        return fn["id"]
    if "functionResponse" in part:
        fn = part["functionResponse"]
        assert fn["name"] == "call_mcp_tool"
        return f"{fn['id']}={fn['response']['output']}"
    if "inlineData" in part:
        assert part["inlineData"] == {"mimeType": "image/png", "data": PNG}
        return "PNG"
    text = part["text"]
    if "stopped due to server restart" in text:
        return "restart"
    return user_text(text) if text.startswith("<USER_REQUEST>") else text


def order(request):
    return [
        (item["role"], *(part_label(p) for p in item["parts"]))
        for item in request["contents"]
    ]


def check_order(g):
    case = g.case
    start = [("user", "START_MARK")]
    steers = [("user", text) for text in STEERS]
    if case == "batch":
        tools = [
            ("model", "gem-1", "gem-2"),
            ("model", "gem-1=RESULT_1", "gem-2=RESULT_2"),
        ]
    else:
        tools = [("model", "gem-1"), ("model", "gem-1=RESULT_1")]
    history = start + tools
    if case not in ("before", "media"):
        history += steers
    expected = [start]
    if case != "before":
        expected.append(history)
    if case in CHAIN:
        history = history + [("model", "gem-2"), ("model", "gem-2=RESULT_2")]
        if case == "repeat":
            history += steers
        expected.append(history)
    if case != "media":
        if case not in ("before", "during"):
            history = history + [("model", f"ANSWER_{len(expected)}")]
        prompt = ("user", "RECOVER_MARK" if case in CRASH else "QUEUE_MARK")
        if case == "acp":
            prompt += ("PNG",)
        expected.append(history + [prompt, ("user", "restart")])
    actual = [order(r) for r in g.requests]
    g.trace("order", actual)
    assert actual == expected, (actual, expected)
    for request, contents in zip(g.requests, expected, strict=True):
        for marker in [*STEERS, "QUEUE_MARK"]:
            assert json.dumps(request).count(marker) == sum(
                marker in item for item in contents
            )
    assert [c["params"]["arguments"]["label"] for c in g.calls] == (
        ["lookup1", "lookup2"] if case in CHAIN or case == "batch" else ["lookup1"]
    )


def success(client, reply, session, answer):
    if client.acp:
        assert reply["result"]["stopReason"] == "end_turn"
        assert client.session == session
        chunks = [
            u["content"]["text"]
            for u in client.updates
            if u.get("sessionUpdate") == "agent_message_chunk"
        ]
        assert "".join(chunks) == answer
    else:
        assert reply["status"] == "SUCCESS" and reply["conversation_id"] == session
        assert reply["response"].strip() == answer


async def task(ui, g):
    case = g.case
    client = Client(g, ui.home, case == "acp")
    try:
        await client.start()
        first = client.prompt(ui.inbox("start")["new"][0][1])
        await g.blocked.wait()
        assert len(g.requests) == len(g.calls) == 1 and not first.done()
        ui.inbox("send")
        g.release("RESULT_1")
        if case in CRASH:
            await (g.inflight if case == "during" else ui.held).wait()
            assert not first.done()
            client.proc.kill()
            assert await client.proc.wait() == -9
            ui.release.set()
            first.cancel()
            g.trace("killed", transcript(ui.path))
            return
        if case in CHAIN or case == "batch":
            await g.blocked.wait()
            assert len(g.requests) == (1 if case == "batch" else 2)
            assert not first.done()
            g.release("RESULT_2")
        success(
            client, await first, ui.session, "ANSWER_3" if case in CHAIN else "ANSWER_2"
        )
    finally:
        await client.close()
    assert client.proc.returncode == 0
    if client.acp:
        chunks = [
            u["content"]["text"]
            for u in client.updates
            if u.get("sessionUpdate") == "user_message_chunk"
        ]
        assert chunks == STEERS
    elif case == "print":
        updates = [u["step_update"] for u in client.updates if "step_update" in u]
        users = [s for s in updates if s["step_type"] == "user_input"]
        assert [s["step_index"] for s in users] == [0, 3, 4]
        assert all(s["state"] == "DONE" and "text_delta" not in s for s in users)


async def resume(ui, g):
    g.listed.clear()
    client = Client(g, ui.home, g.case == "acp")
    try:
        await client.start(ui.session)
        if g.case == "media":
            reply = await client.prompt([{"type": "text", "text": "IMAGE_MARK"}, IMAGE])
            assert reply["status"] == "ERROR" and 'only "text"' in reply["error"]
            return
        if g.case in CRASH:
            text = "RECOVER_MARK"
        else:
            state = ui.inbox("next")
            assert state["new"] == [[3, "QUEUE_MARK"]] and not state["pending"]
            text = state["new"][0][1]
        if client.acp:
            prompt = [
                {"type": "text", "text": text},
                {"type": "image", "mimeType": "image/png", "data": PNG},
            ]
            reply = await client.rpc(
                "session/prompt", {"sessionId": ui.session, "prompt": prompt}
            )
        else:
            reply = await client.prompt(text)
        success(client, reply, ui.session, f"ANSWER_{len(g.requests)}")
    finally:
        await client.close()
    assert client.proc.returncode == 0


async def run(root, case):
    home = root / "home"
    home.mkdir()
    setup(home, structured=False)
    g = Gemini(case)
    ui = UI(home, g.trace, case)
    model = await asyncio.start_server(g.model, "127.0.0.1", 39192)
    mcp = await asyncio.start_server(g.mcp, "127.0.0.1", 39193)
    async with model, mcp, asyncio.TaskGroup() as tasks:
        hooks = await asyncio.start_unix_server(
            lambda r, w: tasks.create_task(ui.hook(r, w)), ui.socket
        )
        async with hooks:
            await task(ui, g)
            assert ui.pulls == ([STEERS, []] if case in CHAIN else [STEERS])
            ack = ui.reconcile()
            steps = [] if case in ("before", "media") else [4 if case == "batch" else 3]
            if case == "repeat":
                steps.append(7)
            assert ack == {
                text: [s + i for s in steps] for i, text in enumerate(STEERS)
            }
            observed = injected(transcript(ui.path))
            assert ui.hooks[:3] == [
                ("PreInvocation", 0, []),
                ("PostInvocation", 0, []),
                ("PreInvocation", 1, []),
            ]
            if case not in ("before", "during"):
                assert ui.hooks[3] == ("PostInvocation", 1, observed[:2])
            if case not in CRASH:
                assert ui.hooks[-1] == ("Stop", None, observed)
            else:
                assert len(ui.hooks) == (4 if case == "after" else 3)
            cut = len(ui.hooks)
            await resume(ui, g)
            if case != "media":
                assert ui.hooks[cut] == ("PreInvocation", 0, observed)
                assert ui.hooks[-1] == ("Stop", None, observed)
            g.trace("final", transcript(ui.path))
            check_order(g)


async def main():
    for case in sys.argv[1:] or CASES:
        assert case in CASES, case
        print("===", case, flush=True)
        with tempfile.TemporaryDirectory() as root:
            async with asyncio.timeout(18):
                await run(Path(root), case)
        print("PASS", case, flush=True)


if __name__ == "__main__":
    asyncio.run(main())
