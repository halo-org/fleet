"""Stock agy control experiments. Run only via run.sh with --controls."""

import asyncio
import json
import socket
import sys
import tempfile
import time
from pathlib import Path

sys.path.insert(0, "/probe")
from fixture import WARNING, Gemini, setup
from probe import PNG, Client, environment, text

IMAGE = {"type": "image", "mimeType": "image/png", "data": PNG}
SETTINGS = {"title": {"enabled": False}, "disableSlashCommands": True}
INPUT = "HELLO /plan world"
MCP = ("lazy", "eager", "all", "eager-400")
GLOBAL = ("global", "tool-400")
MIXED = ("baseline", "title", "both", "global", "default", "blocked", "title-400", *MCP)
CASES = [
    "flags",
    "worker",
    *MIXED,
    "image",
    "slash",
    "leading",
    "bad-image",
    "400",
    "429",
    "503",
    "later",
    "tool-400",
    "no-usage",
    "echo",
    "eof",
    "short",
    "limit",
    "cancel",
    "print-baseline",
    "print",
    "print-flag",
    "print-400",
]


def observe():
    data = json.load(sys.stdin)
    home = Path.home()
    with (home / "hooks").open("a") as log:
        print(json.dumps([time.monotonic(), data]), file=log)
    if data["hookEventName"] == "Stop":
        print('{"decision":"stop"}')
    elif data["hookEventName"] == "PreInvocation" and (home / "block").exists():
        print(
            json.dumps(
                {
                    "terminationBehavior": "terminate",
                    "injectSteps": [{"errorMessage": {"userMessage": "BLOCK_MARK"}}],
                }
            )
        )
    else:
        print("{}")


def configure(home, case, trace):
    setup(home)
    config = home / ".gemini/config"
    if case not in GLOBAL:
        (config / "mcp_config.json").unlink()
    profile = config / "agents/limited.md"
    profile.write_text(profile.read_text().replace("tools: []", "tools: []\nhooks: [watch.json]"))
    command = {"type": "command", "command": "/usr/bin/python3 -IB /probe/controls.py observe"}
    events = {name: [command] for name in ["PreInvocation", "PostInvocation", "Stop"]}
    profile.with_name("watch.json").write_text(json.dumps({"limited": events}))
    if case == "blocked":
        (home / "block").touch()
    path = home / ".gemini/antigravity-cli/settings.json"
    settings = json.loads(path.read_text())
    if case not in ("baseline", "print-baseline", "print-flag", "flags"):
        settings.update(SETTINGS)
        if case == "slash":
            del settings["title"]
        if case == "title":
            del settings["disableSlashCommands"]
        if case == "default":
            settings.update(agentMode="", historySize=0)
    trace("settings", settings)
    path.write_text(json.dumps(settings))


async def flags(home, trace):
    for args in [["--disable-slash-commands"], ["--settings", json.dumps(SETTINGS)]]:
        proc = await asyncio.create_subprocess_exec(
            "/probe/antigravity",
            "acp",
            "--disable-telemetry",
            *args,
            env=environment(home),
            cwd=home / "work",
            stdin=asyncio.subprocess.DEVNULL,
            stdout=asyncio.subprocess.PIPE,
            stderr=asyncio.subprocess.STDOUT,
        )
        output, _ = await proc.communicate()
        trace("flag", [args, proc.returncode, output.decode()])
        assert proc.returncode == 1 and b"flags provided but not defined" in output


class Fleet(Client):
    def __init__(self, case, home, trace):
        super().__init__(not case.startswith("print"), home, trace)
        self.case = case

    async def rpc(self, method, **params):
        if method == "initialize":
            params["clientInfo"] = {"name": "fleet", "title": "Fleet", "version": "0.0.0"}
            params["clientCapabilities"] = {"session": {"notices": {}}}
        if method == "session/new" and self.case in MCP:
            params["mcpServers"] = [
                {
                    "name": "fleet",
                    "command": sys.executable,
                    "args": ["-IB", "/probe/fixture.py"],
                    "env": [],
                }
            ]
            assert self.extensions["systemPrompt"]["append"]
            meta = {"systemPrompt": {"append": "FLEET_APPEND_MARK"}}
            if self.case in ("eager", "eager-400"):
                meta["eagerMcpServers"] = ["fleet"]
            if self.case == "all":
                meta["forceAllToolsEager"] = True
            params["_meta"] = {"antigravity": meta}
        msg = await super().rpc(method, **params)
        if method == "initialize":
            caps = msg["result"]["agentCapabilities"]
            assert "title" not in caps["sessionCapabilities"]
            self.extensions = caps["_meta"]["antigravity"]
        return msg


class Peer(Gemini):
    def __init__(self, case, trace):
        super().__init__(case.removeprefix("print-").removeprefix("eager-"), trace)
        self.scenario = case
        self.titles = []

    async def respond(self, writer, path, req):
        tools = [f["name"] for t in req.get("tools", []) for f in t.get("functionDeclarations", [])]
        system = str(req.get("systemInstruction"))
        self.trace("peer", {"path": path, "tools": tools, "append": "FLEET_APPEND_MARK" in system})
        if "/gemini-3.1-flash-lite:" in path:
            assert "conversation title generator" in system and not tools
            self.titles.append(req["contents"])
        elif self.scenario in MCP:
            assert "FLEET_APPEND_MARK" in system
            if self.scenario in ("eager", "eager-400"):
                assert "mcp_fleet_test" in tools and "call_mcp_tool" not in tools
            else:
                assert "call_mcp_tool" in tools and "mcp_fleet_test" not in tools
        await super().respond(writer, path, req)


async def exercise(ui):
    case = ui.case
    args = ["--include-default-customizations=false"] if ui.acp else []
    if case == "worker":
        assert not await ui.start(*args, "--process-per-session")
        error = ui.events[-1]["error"]
        assert error["code"] == -32603 and "/proc/self/exe" in error["message"]
        await ui.close()
        return
    assert await ui.start(*args, slash=case in ("print-baseline", "print"))
    if case in (*MCP, *GLOBAL):
        while not (ui.home / "listed").exists():
            await asyncio.sleep(0.01)
        await asyncio.sleep(0.1)
    if case == "default":
        assert "result" in await ui.rpc("session/set_mode", modeId="default")
    if case == "later":
        await ui.prompt("FIRST_MARK")
    if case in MIXED:
        await ui.prompt([text(INPUT), IMAGE])
    elif case == "image":
        await ui.prompt([IMAGE])
    elif case == "bad-image":
        await ui.prompt([dict(IMAGE, data="!")])
    elif case == "leading":
        await ui.prompt([IMAGE, text("/plan START_MARK")])
    elif case == "slash":
        await ui.prompt(INPUT)
    elif case in ("print-baseline", "print", "print-flag"):
        await ui.prompt("/plan START_MARK")
    elif case == "cancel":
        await ui.during_stream("cancel")
    else:
        await ui.prompt("START_MARK")
    await asyncio.sleep(0.25)
    await ui.close()


def check_inputs(case, peer, hooks):
    main = [req["contents"] for _, req in peer.requests]
    if case in ("flags", "worker", "bad-image"):
        assert not main and not peer.titles and not hooks
        return
    if case.startswith("print"):
        assert not peer.titles and len(main) == 1
        if case != "print-400":
            request = main[0][0]["parts"][0]["text"]
            assert "/plan START_MARK\n</USER_REQUEST>" in request
            assert ("<PLAN>" in request) == (case == "print-baseline")
        return
    assert peer.titles
    if case != "title-400":
        assert len(peer.titles) == 1
    assert len(main) == (
        0 if case == "blocked" else 2 if case in ("later", "limit", "tool-400") else 1
    )
    if case in (*MIXED, "image", "leading"):
        image = {"inlineData": {"data": PNG, "mimeType": "image/png"}}
        for contents in peer.titles + main:
            assert image in contents[0]["parts"]
    if case in (*MIXED, "slash", "leading"):
        expanded = "/plan START_MARK" if case == "leading" else INPUT + "/plan"
        assert peer.titles[0][0]["parts"][0]["text"] == expanded
        assert (
            hooks[0]["hookEventName"] == "PreInvocation" and hooks[0]["lastUserInput"] == expanded
        )
        if main:
            request = main[0][0]["parts"][0]["text"]
            assert expanded + "\n</USER_REQUEST>" in request and "<PLAN>" in request


def check_outcome(ui, hooks):
    case = ui.case
    if case == "flags":
        return
    assert ui.exits == [3 if case == "print-400" else 0]
    if case == "worker":
        return
    assert all(h["rootConversationId"] == h["conversationId"] == ui.sid for h in hooks)
    stops = [h for h in hooks if h["hookEventName"] == "Stop"]
    if case == "bad-image":
        assert any(m.get("error", {}).get("code") == -32602 for m in ui.events)
        return
    failed = case in ("400", "429", "503", "eager-400", "later", "tool-400", "print-400", "short")
    if ui.acp:
        updates = [m["params"]["update"] for m in ui.events if m.get("method") == "session/update"]
        assert not any(u["sessionUpdate"] == "notice" for u in updates)
        result = next(m["result"] for m in ui.events if m.get("id") == ui.seq)
        if case == "cancel":
            assert result["stopReason"] == "cancelled"
            assert not stops
            return
        assert result["stopReason"] == "end_turn"
        if case in ("400", "echo"):
            messages = [u for u in updates if u["sessionUpdate"] == "agent_message_chunk"]
            assert messages == [
                {
                    "sessionUpdate": "agent_message_chunk",
                    "content": text(WARNING),
                    "messageId": "step-1",
                }
            ]
        if case == "tool-400":
            assert "TOOL_ERROR_MARK" in str(updates)
        if case == "tool-400" or not (failed or case in ("eof", "no-usage", "echo", "blocked")):
            assert result["usage"]["totalTokens"] == (46 if case == "limit" else 18)
        else:
            assert "usage" not in result
    else:
        result = next(m["result"] for m in ui.events if m["event"] == "result")
        assert result["status"] == ("ERROR" if failed else "SUCCESS")
    reasons = [s["terminationReason"] for s in stops]
    if failed:
        assert reasons == (["NO_TOOL_CALL", "ERROR"] if case == "later" else ["ERROR"])
        assert ("unexpected EOF" if case == "short" else "UPSTREAM_MARK") in stops[-1]["error"]
    else:
        assert reasons == ["TERMINAL_CUSTOM_HOOK" if case == "blocked" else "NO_TOOL_CALL"]


async def run(case):
    start = time.monotonic()

    def trace(channel, body):
        print(json.dumps([case, round((time.monotonic() - start) * 1000), channel, body]))

    with tempfile.TemporaryDirectory() as tmp:
        home = Path(tmp)
        configure(home, case, trace)
        peer = Peer(case, trace)
        ui = Fleet(case, home, trace)
        async with asyncio.timeout(15), asyncio.TaskGroup() as tasks:

            def handle(reader, writer):
                tasks.create_task(peer.handle(reader, writer))

            async with await asyncio.start_server(handle, "127.0.0.1", 39192):
                if case == "flags":
                    await flags(home, trace)
                else:
                    await exercise(ui)
        hooks = []
        if (home / "hooks").exists():
            for line in (home / "hooks").read_text().splitlines():
                timestamp, data = json.loads(line)
                hooks.append(data)
                trace("hook", [round((timestamp - start) * 1000), data])
        check_inputs(case, peer, hooks)
        check_outcome(ui, hooks)
        trace("pass", {"main": len(peer.requests), "title": len(peer.titles)})


async def main():
    assert socket.if_nameindex() == [(1, "lo")]
    for case in sys.argv[1:] or CASES:
        assert case in CASES
        await run(case)


if sys.argv[1:] == ["observe"]:
    observe()
else:
    asyncio.run(main())
