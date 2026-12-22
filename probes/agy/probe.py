import asyncio
import json
import sys
import tempfile
from pathlib import Path

from server import Fixture, packet

ROOT = Path(__file__).resolve().parent


TESTS = (
    "acp/batch",
    "print/batch",
    "acp/no-ids",
    "acp/cancel",
    "acp/inject",
    "print/inject",
    "acp/async",
    "print/async",
    "print/finish",
    "print/no-finish",
)

SCHEMA = {
    "type": "object",
    "required": ["calls", "text"],
    "additionalProperties": False,
    "properties": {
        "text": {"type": "string"},
        "calls": {
            "type": "array",
            "items": {
                "type": "object",
                "required": ["name", "label"],
                "additionalProperties": False,
                "properties": {"name": {"enum": ["test"]}, "label": {"type": "string"}},
            },
        },
    },
}


def setup(home, structured, prompt=None):
    if prompt is None:
        prompt = (
            "Return text and proposed calls via finish. Do not execute them."
            if structured
            else "Answer using probe test."
        )
    config = home / ".gemini/config"
    (config / "agents").mkdir(parents=True)
    (config / "agents/limited.md").write_text(f"""---
name: limited
description: Restricted agent
excludeDefaultComponents: true
tools: {"[finish]" if structured else "[]"}
---
{prompt}
""")
    if not structured:
        probe = {
            "command": "python3",
            "args": ["-u", str(ROOT / "mcp.py")],
            "enabledTools": ["test"],
        }
        (config / "mcp_config.json").write_text(
            json.dumps({"mcpServers": {"probe": probe}})
        )
    cli = home / ".gemini/antigravity-cli"
    cli.mkdir()
    (cli / "settings.json").write_text(
        json.dumps(
            {
                "modelProvider": "gemini",
                "permissions": {
                    "deny": ["command(*)", "write_file(*)"],
                    "allow": ["mcp(probe/test)"],
                },
            }
        )
    )
    (home / "work").mkdir()


class Client:
    def __init__(self, fixture, home, acp):
        self.fixture = fixture
        self.home = home
        self.acp = acp
        self.responses = {}
        self.results = asyncio.Queue()
        self.updates = []

    async def start(
        self, resume=None, structured=False, *, replay=False, initialize_only=False
    ):
        if self.acp:
            args = ["acp", "--disable-telemetry"]
        else:
            args = [
                "--no-server",
                "--input-format",
                "stream-json",
                "--output-format",
                "stream-json",
                "--disable-slash-commands",
                "-p",
                "",
            ]
            if resume:
                args.extend(["--resume", resume])
            if structured:
                args.extend(["--json-schema", json.dumps(SCHEMA)])
        self.proc = await asyncio.create_subprocess_exec(
            ROOT / "antigravity",
            *args,
            "--agent",
            "limited",
            cwd=self.home / "work",
            env={
                "PATH": "/usr/bin:/bin",
                "HOME": str(self.home),
                "AGY_CLI_DISABLE_AUTO_UPDATE": "true",
                "GEMINI_API_KEY": "offline_dummy",
                "GOOGLE_GEMINI_BASE_URL": "http://127.0.0.1:39192",
            },
            stdin=asyncio.subprocess.PIPE,
            stdout=asyncio.subprocess.PIPE,
        )
        self.reader = asyncio.create_task(self.read())
        if self.acp:
            await self.rpc(
                "initialize", {"protocolVersion": 1, "clientCapabilities": {}}
            )
            if initialize_only:
                return
            params = {"cwd": str(self.home / "work"), "mcpServers": []}
            if resume:
                method = "session/load" if replay else "session/resume"
                response = await self.rpc(method, dict(params, sessionId=resume))
                self.session = response["result"]["sessionId"]
                assert self.session == resume
            else:
                self.session = (await self.rpc("session/new", params))["result"][
                    "sessionId"
                ]
            await self.fixture.listed.wait()
            await asyncio.sleep(0.2)

    async def read(self):
        async for line in self.proc.stdout:
            event = json.loads(line)
            if "method" in event:
                update = event["params"].get("update", event)
                self.updates.append(update)
                if update.get("sessionUpdate") != "available_commands_update":
                    self.fixture.trace("acp.update", update)
            elif self.acp:
                if "models" in event.get("result", {}):
                    self.fixture.trace("acp.session", event["result"].get("sessionId"))
                else:
                    self.fixture.trace("acp.reply", event)
                future = self.responses[event["id"]]
                if not future.cancelled():
                    future.set_result(event)
            elif event["event"] == "init":
                self.session = event["conversation_id"]
                self.fixture.trace("init", self.session)
            else:
                self.fixture.trace("print", event)
                self.updates.append(event)
                if event["event"] == "result":
                    self.results.put_nowait(event["result"])

    def send(self, message):
        self.fixture.trace("client", message)
        self.proc.stdin.write(packet(message))

    def rpc(self, method, params):
        key = len(self.responses) + 1
        self.responses[key] = asyncio.get_running_loop().create_future()
        self.send({"jsonrpc": "2.0", "id": key, "method": method, "params": params})
        return self.responses[key]

    def prompt(self, text):
        if self.acp:
            return self.rpc(
                "session/prompt",
                {
                    "sessionId": self.session,
                    "prompt": [{"type": "text", "text": text}],
                },
            )
        self.send({"event": "user", "message": {"role": "user", "content": text}})
        return asyncio.create_task(self.results.get())

    async def close(self):
        self.proc.stdin.close()
        try:
            await asyncio.wait_for(self.proc.wait(), 2)
        except TimeoutError:
            self.proc.kill()
            await self.proc.wait()
        await self.reader


def responses(request):
    return [
        p["functionResponse"]
        for item in request["contents"]
        for p in item["parts"]
        if "functionResponse" in p
    ]


def proposals(client):
    if client.acp:
        return [u for u in client.updates if u.get("sessionUpdate") == "tool_call"]
    steps = [u["step_update"] for u in client.updates if "step_update" in u]
    return [s for s in steps if s["step_type"] == "tool" and s["state"] == "ACTIVE"]


async def native(client):
    f = client.fixture
    await client.start()
    first = client.prompt("START_MARK")
    await f.blocked.wait()
    await asyncio.sleep(0.7)
    f.trace("blocked", {"pending": len(f.pending), "visible": proposals(client)})
    assert len(f.requests) == len(f.pending) == len(proposals(client)) == 1
    assert not first.done()
    if f.case in ("batch", "no-ids"):
        for i in range(3):
            await f.blocked.wait()
            assert len(f.pending) == 1
            f.release(f"REPLY_{i}")
            await asyncio.sleep(0.25)
        await first
        assert len(f.requests) == 2
        replies = responses(f.requests[1])
        ids = [r["id"] for r in replies]
        assert len(set(ids)) == 3
        if f.case == "batch":
            assert ids == ["gem-1", "gem-2", "gem-3"]
        assert [r["response"]["output"] for r in replies] == [
            "REPLY_0",
            "REPLY_1",
            "REPLY_2",
        ]
        assert [c["params"]["arguments"]["label"] for c in f.calls] == [
            "same",
            "same",
            "other",
        ]
        assert len({c["id"] for c in f.calls}) == 3
        if client.acp:
            assert [u["toolCallId"] for u in proposals(client)] == ids
        else:
            assert len({u["step_index"] for u in proposals(client)}) == 3
        assert all(key not in json.dumps(f.calls) for key in ids)
    elif f.case == "inject":
        second = client.prompt("STEER_MARK")
        await asyncio.sleep(1)
        assert len(f.requests) == 1 and not second.done()
        assert first.done() == client.acp
        f.release("REAL_MARK")
        initial, followup = await first, await second
        for reply in (initial, followup):
            if client.acp:
                assert reply["result"]["stopReason"] == "end_turn"
            else:
                assert reply["status"] == "SUCCESS"
        assert responses(f.requests[1])[0]["response"]["output"] == "REAL_MARK"
        assert ("STEER_MARK" in str(f.requests[1]["contents"])) == client.acp
        assert len(f.requests) == (2 if client.acp else 3)
        assert "STEER_MARK" in str(f.requests[-1]["contents"][-1])
    elif f.case == "cancel":
        client.send(
            {
                "jsonrpc": "2.0",
                "method": "session/cancel",
                "params": {"sessionId": client.session},
            }
        )
        assert (await first)["result"]["stopReason"] == "cancelled"
        failed = [
            u["toolCallId"] for u in client.updates if u.get("status") == "failed"
        ]
        f.trace("at cancel", failed)
        assert failed == ["gem-1", "gem-2", "gem-3"]
        await f.cancelled.wait()
        assert f.cancel_id == f.calls[0]["id"]
        await client.close()
        f.listed.clear()
        resumed = Client(f, client.home, True)
        try:
            await resumed.start(client.session)
            await resumed.prompt("RESUME_MARK")
            assert len(f.calls) == 1 and len(f.requests) == 2
            replies = responses(f.requests[1])
            assert [r["id"] for r in replies] == ["gem-1", "gem-2", "gem-3"]
            assert all("canceled" in r["response"]["error"] for r in replies)
            assert "RESUME_MARK" in str(f.requests[1]["contents"])
        finally:
            await resumed.close()
    elif f.case == "async":
        f.release("ACK_MARK accepted fleet-1")
        await first
        assert len(f.requests) == 2
        ack = responses(f.requests[1])
        assert len(ack) == 1 and "ACK_MARK" in ack[0]["response"]["output"]
        await client.prompt("LATE_MARK result fleet-1")
        assert len(f.requests) == 3 and responses(f.requests[2]) == ack
        last = f.requests[2]["contents"][-1]
        assert last["role"] == "user" and "LATE_MARK" in str(last)


async def generate(fixture, home, history):
    home.mkdir()
    setup(home, structured=True)
    client = Client(fixture, home, False)
    try:
        await client.start(structured=True)
        result = await client.prompt(json.dumps(history))
        assert result["status"] == "SUCCESS"
        declarations = fixture.requests[-1]["tools"][0]["functionDeclarations"]
        tools = {tool["name"]: tool for tool in declarations}
        assert (
            "call_mcp_tool" not in tools
            and tools["finish"]["parametersJsonSchema"] == SCHEMA
        )
        return result.get("structured_output")
    finally:
        await client.close()


async def structured(fixture, home):
    history = [{"user": "START_MARK"}]
    proposal = await generate(fixture, home / "first", history)
    if fixture.case == "no-finish":
        assert proposal is None
        return
    assert proposal == {"text": "", "calls": [{"name": "test", "label": "same"}] * 2}
    assert len(fixture.requests) == 1 and not fixture.calls
    calls = [dict(call, id=f"fleet-{i}") for i, call in enumerate(proposal["calls"])]
    history.extend(
        [
            {"assistant": calls},
            {"result": "SECOND", "id": "fleet-1"},
            {"result": "FIRST", "id": "fleet-0"},
        ]
    )
    answer = await generate(fixture, home / "second", history)
    assert answer == {"text": "DONE_MARK", "calls": []}
    assert len(fixture.requests) == 2 and not fixture.calls
    assert json.dumps(history) in fixture.requests[1]["contents"][0]["parts"][0]["text"]


async def run(mode, case, home):
    fixture = Fixture(case)
    model = await asyncio.start_server(fixture.model, "127.0.0.1", 39192)
    mcp = await asyncio.start_server(fixture.mcp, "127.0.0.1", 39193)
    async with model, mcp:
        if case in ("finish", "no-finish"):
            await structured(fixture, home)
        else:
            setup(home, structured=False)
            client = Client(fixture, home, mode == "acp")
            try:
                await native(client)
            finally:
                await client.close()


async def main():
    for test in sys.argv[1:] or TESTS:
        if test not in TESTS:
            sys.exit(f"Unknown probe: {test}. Choose from {TESTS}")
        print("===", test, flush=True)
        with tempfile.TemporaryDirectory() as home:
            async with asyncio.timeout(20):
                await run(*test.split("/"), Path(home))
        print("PASS", test, flush=True)


if __name__ == "__main__":
    asyncio.run(main())
