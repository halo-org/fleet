"""One case per namespace. Only run via run.sh."""

import asyncio
import json
import os
import re
import signal
import sys
import traceback
from pathlib import Path

ROOT = Path("/run/probe")
AGY = ROOT / "antigravity"
PEER = str(ROOT / "peer.py")
HOME = Path("/tmp/home")
WORK = Path("/tmp/work")
ENV = {
    "PATH": "/usr/bin:/bin",
    "HOME": str(HOME),
    "TMPDIR": "/tmp",
    "AGY_CLI_DISABLE_AUTO_UPDATE": "true",
    "GEMINI_API_KEY": "offline_dummy",
    "GOOGLE_GEMINI_BASE_URL": "http://127.0.0.1:39192",
}
HOOKS = "SessionStart PreInvocation PostInvocation PreToolUse PostToolUse Stop"
FIXED = "deadbeef-1234-4678-9988-123456789abc"

# Barrier and expected history BEFORE the new resume prompt, in Gemini order.
CANCELED = "TASK CALL CANCELED"
TOOL = "TASK CALL RESULT"
FINAL = TOOL + " FINAL"
CASES = {
    "seed": (None, ""),
    "init": ("init", ""),
    "infer": ("request-1", "TASK"),
    "partial": ("delta", "TASK"),
    "pre": ("PreToolUse", CANCELED),
    "blocked": ("call", CANCELED),
    "post": ("PostToolUse", CANCELED),
    "repeat": ("PostToolUse", CANCELED),
    "done": ("tool-done", TOOL),
    "post-invocation": ("PostInvocation", TOOL),
    "followup": ("request-2", TOOL),
    "stop": ("Stop", FINAL),
    "final": ("result", FINAL),
    "plain-blocked": ("call", CANCELED),
    "plain-done": ("tool-done", TOOL),
    "queue-kill": ("call", CANCELED),
    "queue": (None, FINAL + " STEER NEXT"),
    "steer-kill": ("request-2", TOOL + " STEER"),
    "steer": (None, TOOL + " STEER FINAL"),
    "continue": (None, FINAL + " LATE NEXT"),
    "pause": (None, TOOL),
    "deny": (None, "TASK CALL DENIED FINAL"),
    "broken": (None, FINAL),
}


def setup(case):
    WORK.mkdir()
    config = HOME / ".gemini/config"
    agents = config / "agents"
    agents.mkdir(parents=True)
    (agents / "limited.md").write_text("""---
name: limited
description: Test agent
excludeDefaultComponents: true
tools: []
---
Use probe test.
""")
    cli = HOME / ".gemini/antigravity-cli"
    cli.mkdir()
    settings = {
        "modelProvider": "gemini",
        "permissions": {
            "allow": ["mcp(probe/test)"],
            "deny": ["command(*)", "write_file(*)"],
        },
    }
    (cli / "settings.json").write_text(json.dumps(settings, indent=2))
    mcp = {
        "command": "/usr/bin/python3",
        "args": ["-I", PEER, "mcp"],
        "enabledTools": ["test"],
    }
    servers = {"mcpServers": {"probe": mcp}}
    (config / "mcp_config.json").write_text(json.dumps(servers, indent=2))
    if case.startswith("plain-"):
        return
    hooks = {}
    for name in HOOKS.split():
        command = f"/usr/bin/python3 -I {PEER} {name}"
        if name == "PreToolUse" and case == "broken":
            command += "; exit 1"
        entry = {"type": "command", "command": command}
        if name.endswith("ToolUse"):
            entry = {"matcher": "*", "hooks": [entry]}
        hooks[name] = [entry]
    (config / "hooks.json").write_text(json.dumps({"probe": hooks}, indent=2))


def packet(value):
    return (json.dumps(value) + "\n").encode()


def trace(name, value):
    print(name, json.dumps(value))


def markers(data):
    return " ".join(re.findall(r"([A-Z]+)_MARK", str(data)))


def history(contents):
    tokens = []
    calls = []
    replies = []
    for item in contents:
        for part in item["parts"]:
            if "functionCall" in part:
                assert item["role"] == "model"
                assert part["functionCall"]["name"] == "call_mcp_tool"
                calls.append(part["functionCall"]["id"])
            if "functionResponse" in part:
                reply = part["functionResponse"]
                assert reply["name"] == "call_mcp_tool"
                replies.append(reply["id"])
                if reply["response"] == {"error": "Tool execution was canceled"}:
                    tokens.append("CANCELED")
                    continue
                if "BLOCK" in reply["response"].get("error", ""):
                    tokens.append("DENIED")
                    continue
                assert reply["response"] == {"output": "RESULT_MARK"}
            if "STEER_MARK" in str(part):
                assert item["role"] == "user" and "<USER_REQUEST>" in part["text"]
            if marks := markers(part):
                tokens.append(marks)
    assert calls == replies == [f"gem-{i + 1}" for i in range(tokens.count("CALL"))]
    return " ".join(tokens)


class Lab:
    def __init__(self, case):
        self.case = case
        self.barrier, self.expected = CASES[case]
        self.sid = None
        self.killed = False
        self.resuming = False
        self.calls = []
        self.requests = []
        self.hooks = []

    def kill(self, point):
        if point != self.barrier or self.killed or self.resuming:
            return False
        os.killpg(self.proc.pid, signal.SIGKILL)
        trace("SIGKILL", point)
        self.killed = True
        return True

    def send(self, text):
        trace("send", text)
        message = {"role": "user", "content": text}
        self.proc.stdin.write(packet({"event": "user", "message": message}))

    def hook(self, name, data):
        assert data["conversationId"] == data["rootConversationId"] == self.sid
        assert data["hookEventName"] == name
        self.hooks.append(data)
        if name.endswith("ToolUse"):
            number = 2 if self.resuming and self.case == "repeat" else 1
            assert data["toolCall"]["id"] == f"gem-{number}"
        if name == "PostToolUse":
            assert data["result"] == "RESULT_MARK" and not data["error"]
        if self.resuming:
            return {}
        if name == "PreInvocation" and data["invocationNum"] == 1:
            if self.case in ("steer", "steer-kill"):
                return {"injectSteps": [{"userMessage": "STEER_MARK"}]}
        if name == "Stop" and self.case == "continue":
            if not data["continuationActive"]:
                return {"decision": "continue", "reason": "LATE_MARK"}
        if name == "PostInvocation" and self.case == "pause":
            return {"terminationBehavior": "terminate"}
        if name == "PreToolUse" and self.case in ("deny", "broken"):
            return {"decision": "deny", "reason": "BLOCK"}
        return {}

    async def peer(self, reader, writer):
        name, data = json.loads(await reader.readline())
        trace(name, data)
        if name == "call":
            self.calls.append(data)
            assert data["params"]["arguments"] == {"label": "CALL_MARK"}
            if self.case in ("queue", "queue-kill"):
                self.send("STEER_MARK")
                await self.proc.stdin.drain()
                await asyncio.sleep(0.3)
            reply = {"content": [{"type": "text", "text": "RESULT_MARK"}]}
        else:
            reply = self.hook(name, data)
        if not self.kill(name):
            if reply:
                trace(name + ".reply", reply)
            writer.write(packet(reply))
        writer.close()

    async def model(self, reader, writer):
        try:
            await self.gemini(reader, writer)
        except (asyncio.IncompleteReadError, ConnectionResetError) as err:
            if not self.killed or self.resuming:
                raise
            trace("model.interrupted", str(err))
        finally:
            writer.close()

    async def gemini(self, reader, writer):
        head = (await reader.readuntil(b"\r\n\r\n")).decode().split("\r\n")
        headers = dict(line.lower().split(": ", 1) for line in head[1:] if line)
        assert ":streamGenerateContent?alt=sse" in head[0]
        assert headers["x-goog-api-key"] == "offline_dummy"
        request = json.loads(await reader.readexactly(int(headers["content-length"])))
        trace("model.in", request["contents"])
        self.requests.append(request["contents"])
        number = len(self.requests)
        if self.kill(f"request-{number}"):
            return
        if self.barrier == "tool-done" and not self.resuming and number == 2:
            await reader.read()
            return
        partial = self.case == "partial" and not self.resuming
        if partial:
            part = {"text": "PARTIAL_MARK"}
        elif (not self.resuming and number == 1) or (
            self.case == "repeat" and number == 2
        ):
            args = {
                "ServerName": "probe",
                "ToolName": "test",
                "Arguments": {"label": "CALL_MARK"},
            }
            call = {"name": "call_mcp_tool", "id": f"gem-{number}", "args": args}
            part = {"functionCall": call}
        elif self.resuming:
            part = {"text": "RECOVERED_MARK"}
        else:
            part = {"text": "FINAL_MARK" if number == 2 else "NEXT_MARK"}
        candidate = {"content": {"role": "model", "parts": [part]}}
        body = {"candidates": [candidate]}
        if not partial:
            candidate["finishReason"] = "STOP"
            body["usageMetadata"] = {
                "promptTokenCount": 10,
                "candidatesTokenCount": 3,
                "totalTokenCount": 13,
            }
        trace("model.out", candidate)
        writer.write(b"HTTP/1.0 200 OK\r\nContent-Type: text/event-stream\r\n\r\n")
        writer.write(b"data: " + packet(body) + b"\n")
        if partial:
            await reader.read()

    async def cli(self, text, resume=None):
        args = [
            "--no-server",
            "--agent",
            "limited",
            "--disable-slash-commands",
            "--output-format",
            "stream-json",
        ]
        plain = self.case.startswith("plain-")
        if plain:
            args += ["-p", text]
        else:
            args += ["--input-format", "stream-json", "-p", ""]
        if resume:
            args += ["--resume", resume]
        trace("launch", args)
        self.proc = p = await asyncio.create_subprocess_exec(
            AGY,
            *args,
            cwd=WORK,
            env=ENV,
            start_new_session=True,
            stdin=asyncio.subprocess.PIPE,
            stdout=asyncio.subprocess.PIPE,
        )
        if plain:
            p.stdin.close()
        results = []
        events = []
        async for line in p.stdout:
            event = json.loads(line)
            name = event["event"]
            events.append(name)
            if name == "init":
                sid = event["conversation_id"]
                trace("init", sid)
                assert events == ["init"] and sid and (not resume or sid == resume)
                self.sid = sid
                if not plain and not self.kill("init"):
                    if text:
                        self.send(text)
                    else:
                        p.stdin.close()
            elif name == "step_update":
                step = event[name]
                trace("step", step)
                assert step["conversation_id"] == self.sid
                if step["state"] == "DONE" and step["step_type"] == "tool":
                    assert step["tool_info"]["output"] == "RESULT_MARK"
                    self.kill("tool-done")
                if "PARTIAL_MARK" in step.get("text_delta", ""):
                    assert step["state"] == "ACTIVE"
                    self.kill("delta")
            elif name == "result":
                result = event[name]
                trace("result", result)
                results.append(result)
                if resume == FIXED:
                    break
                assert result["conversation_id"] == self.sid
                assert result["status"] == "SUCCESS"
                if self.kill("result"):
                    continue
                if self.case != "queue" or self.resuming or len(results) == 2:
                    p.stdin.close()
            else:
                trace("cli", event)
        code = await p.wait()
        trace("exit", code)
        if resume == FIXED:
            assert code != 0 and results[0]["status"] == "ERROR"
            assert "not found" in results[0]["error"]
        elif not self.resuming and self.barrier:
            assert self.killed and code == -signal.SIGKILL
            assert len(results) == int(self.barrier == "result")
        else:
            assert code == 0 and events[0] == "init"
            if not text:
                assert events == ["init"]
        return [r["response"].strip() for r in results]

    def check_first(self, output):
        if self.case in ("seed", "init"):
            assert not self.requests and not self.hooks
        else:
            assert history(self.requests[0]) == "TASK"
        if self.case in ("steer", "steer-kill"):
            assert history(self.requests[1]) == TOOL + " STEER"
        if self.case == "queue":
            assert history(self.requests[1]) == TOOL
            assert history(self.requests[2]) == FINAL + " STEER"
        if not self.barrier or self.case == "final":
            expected = {
                "pause": [""],
                "seed": [],
                "queue": ["FINAL_MARK", "NEXT_MARK"],
                "continue": ["FINAL_MARK\nNEXT_MARK"],
            }
            assert output == expected.get(self.case, ["FINAL_MARK"]), output
        if self.case in ("deny", "broken"):
            assert any(h["hookEventName"] == "PreToolUse" for h in self.hooks)
        dispatched = "CALL" in self.expected and self.case not in ("pre", "deny")
        assert len(self.calls) == int(dispatched)

    async def run(self):
        if self.case == "seed":
            await self.cli("TASK_MARK", FIXED)
            assert not self.requests and not self.hooks
        output = await self.cli("" if self.case == "seed" else "TASK_MARK")
        assert self.sid
        self.check_first(output)
        transcript = None
        if self.hooks:
            path = Path(self.hooks[0]["transcriptPath"])
            rows = [json.loads(line) for line in path.read_text().splitlines()]
            trace("transcript", rows)
            transcript = markers(rows)

        before = len(self.requests)
        calls = len(self.calls)
        self.resuming = True
        if self.case in ("seed", "blocked", "final"):
            p = await asyncio.create_subprocess_exec(
                AGY,
                "conversations",
                "list",
                env=ENV,
                cwd=WORK,
                stdin=asyncio.subprocess.DEVNULL,
                stdout=asyncio.subprocess.PIPE,
            )
            listing, _ = await p.communicate()
            trace("list", listing.decode())
            assert not p.returncode and self.sid.encode() in listing
            await self.cli("", self.sid)
            assert len(self.requests) == before and len(self.calls) == calls

        recovered = await self.cli("RESUME_MARK", self.sid)
        assert recovered == ["RECOVERED_MARK"]
        extra = int(self.case == "repeat")
        assert len(self.requests) == before + 1 + extra
        assert len(self.calls) == calls + extra
        seen = history(self.requests[before])
        assert seen == (self.expected + " RESUME").strip(), seen
        if extra:
            assert history(self.requests[-1]) == seen + " CALL RESULT"
        print(
            f"PASS {self.case} requests {before} MCP {calls} + {extra} "
            f"transcript {transcript} resumed {seen}"
        )


def fail(loop, context):
    traceback.print_exception(context["exception"])
    os._exit(1)


async def main(case):
    print("===", case)
    setup(case)
    lab = Lab(case)
    asyncio.get_running_loop().set_exception_handler(fail)
    async with (
        await asyncio.start_server(lab.model, "127.0.0.1", 39192),
        await asyncio.start_unix_server(lab.peer, "/tmp/probe.sock"),
    ):
        await asyncio.wait_for(lab.run(), 25)


assert os.getpid() == 1 and Path.cwd() == ROOT
asyncio.run(main(sys.argv[1]))
