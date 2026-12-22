"""One headless agy task. Only the worker can release a held MCP request."""

import asyncio
import json
import os
import secrets
import shlex
import shutil
import sys
import uuid
from pathlib import Path

ROOT = Path(__file__).resolve().parent
PYTHON = [sys.executable, "-I", "-B", "-S"]
RELAY = [*PYTHON, str(ROOT / "relay.py")]
LIMIT = 16 * 1024 * 1024
PROFILE = """---
name: fleet
description: Fleet assistant
mainAgent: true
subagent: false
excludeDefaultComponents: true
inheritCustomizations: false
inheritMcp: true
commandExecutionPolicy: "off"
tools: []
hooks: [guard.json]
---
"""


class Stall(Exception):
    pass


def require(condition, message):
    if not condition:
        raise Stall(message)


def packet(value):
    return (json.dumps(value, allow_nan=False) + "\n").encode()


class Job:
    def __init__(self, home, context, lock):
        self.lock = lock
        self.home = home
        self.context = context
        self.tools = {tool["mcp"]["name"]: tool for tool in context["tools"]}
        self.socket = Path.cwd() / (secrets.token_hex(8) + ".sock")
        self.events = asyncio.Queue(64)
        self.pending = None
        self.guards = []
        self.steering = []
        self.invocations = 0
        self.expected_users = 1
        self.session = None
        self.process = None
        self.server = None
        self.reader = None
        self.failed = False

    def configure(self):
        agents = self.home / ".gemini/config/agents"
        agents.mkdir(parents=True, exist_ok=True)
        (self.home / "work").mkdir(exist_ok=True)
        prompt = PROFILE + self.context["system"] + "\n"
        if self.tools:
            prompt += (
                "\nUse call_mcp_tool with ServerName fleet, ToolName and Arguments. "
                "Only these tools are available:\n"
                + json.dumps([tool["mcp"] for tool in self.tools.values()]) + "\n"
            )
        (agents / "fleet.md").write_text(prompt)
        hook = {"type": "command", "command": shlex.join([*RELAY, str(self.socket)])}
        hooks = {
            "PreInvocation": [hook],
            "PreToolUse": [{"matcher": "*", "hooks": [hook]}],
        }
        (agents / "guard.json").write_bytes(packet({"fleet": hooks}))
        mcp = {
            "command": RELAY[0],
            "args": [*RELAY[1:], str(self.socket)],
            "enabledTools": list(self.tools),
        }
        servers = {"fleet": mcp} if self.tools else {}
        (agents.parent / "mcp_config.json").write_bytes(packet({"mcpServers": servers}))
        settings = {
            "agentMode": "",
            "allowNonWorkspaceAccess": False,
            "historySize": 0,
            "permissions": {
                "allow": [f"mcp(fleet/{name})" for name in self.tools],
                "deny": ["command(*)", "read_file(*)", "write_file(*)", "read_url(*)", "execute_url(*)"],
            },
        }
        env = {
            "HOME": str(self.home),
            "PATH": "/usr/bin:/bin",
            "AGY_CLI_DISABLE_AUTO_UPDATE": "true",
            "AGY_CLI_MODEL_API_MAX_RETRIES": "0",
        }
        return settings, env

    async def start(self, resume):
        settings, env = self.configure()
        self.server = await asyncio.start_unix_server(self.peer, self.socket, limit=LIMIT)
        cli = shutil.which("agy") or shutil.which("antigravity")
        if not cli or not os.path.isabs(cli):
            raise FileNotFoundError("agy not installed on trusted PATH")
        args = [
            *PYTHON, str(ROOT / "launch.py"), str(os.getpid()), cli,
            "--no-server", "--disable-slash-commands",
            "--agent", "fleet", "--model", self.context["model"],
            "--settings", json.dumps(settings), "--print-timeout", "30m",
            "--input-format", "stream-json", "--output-format", "stream-json", "-p", "",
        ]
        if resume:
            args += ["--resume", resume]
        self.process = await asyncio.create_subprocess_exec(
            *args, env=env, cwd=self.home / "work", pass_fds=(self.lock,),
            stdin=asyncio.subprocess.PIPE, stdout=asyncio.subprocess.PIPE,
            stderr=asyncio.subprocess.DEVNULL, limit=LIMIT,
        )
        event = json.loads(await self.process.stdout.readline())
        require(event["event"] == "init", "agy did not initialize")
        session = event["conversation_id"]
        require(str(uuid.UUID(session)) == session and resume in (None, session), "wrong agy session")
        self.session = session
        self.reader = asyncio.create_task(self.read_events())

    async def close(self):
        if self.server:
            self.server.close()
            self.socket.unlink(missing_ok=True)
        if self.reader:
            self.reader.cancel()
        self.kill()
        if self.process:
            await self.process.wait()

    def kill(self):
        if self.process and self.process.returncode is None:
            try:
                self.process.kill()
            except ProcessLookupError:
                pass

    async def read_events(self):
        try:
            async for line in self.process.stdout:
                await self.events.put(json.loads(line))
        except (ValueError, OSError):
            self.failed = True
        await self.events.put(None)

    async def peer(self, reader, writer):
        try:
            async for line in reader:
                request = json.loads(line)
                if "hookEventName" in request:
                    try:
                        response = self.hook(request)
                    except Exception:
                        self.failed = True
                        response = {"decision": "deny", "reason": "Invalid Fleet hook context"}
                    writer.write(packet(response))
                    await writer.drain()
                    if self.failed:
                        self.kill()
                    return
                self.mcp(request, writer)
                await writer.drain()
        except Exception:
            self.failed = True
            self.kill()
            await self.events.put(None)
        finally:
            writer.close()

    def hook(self, event):
        require(self.session and event["rootConversationId"] == event["conversationId"] == self.session,
                "wrong agy hook session")
        require(event["modelName"] == self.context["model"], "unexpected agy model")
        if event["hookEventName"] == "PreInvocation":
            require(not self.pending and event["invocationNum"] == self.invocations,
                    "unexpected agy invocation")
            self.invocations += 1
            messages, self.steering = self.steering, []
            self.expected_users += len(messages)
            return {"injectSteps": [{"userMessage": text} for text in messages]}
        call = event["toolCall"]
        args = call["args"]
        if (call["name"] != "call_mcp_tool" or args.get("ServerName") != "fleet"
                or args.get("ToolName") not in self.tools):
            self.failed = True
            return {"decision": "deny", "reason": "Only advertised Fleet tools are available"}
        self.guards.append((args["ToolName"], args.get("Arguments", {})))
        return {}

    def mcp(self, request, writer):
        method = request["method"]
        require(method != "notifications/cancelled", "agy canceled the callback")
        if "id" not in request:
            return
        reply = {"jsonrpc": "2.0", "id": request["id"]}
        if method == "initialize":
            reply["result"] = {
                "protocolVersion": request["params"]["protocolVersion"],
                "capabilities": {"tools": {}},
                "serverInfo": {"name": "fleet", "version": "1"},
            }
        elif method == "tools/list":
            reply["result"] = {"tools": [tool["mcp"] for tool in self.tools.values()]}
        elif method == "tools/call":
            params = request["params"]
            meta = params["_meta"]
            require(self.session and all(meta["antigravity.google/" + key] == self.session
                    for key in ("conversation_id", "root_conversation_id")), "wrong MCP session")
            name, args = params["name"], params.get("arguments", {})
            require(self.invocations and not self.pending and isinstance(args, dict)
                    and name in self.tools and (name, args) in self.guards, "unexpected MCP request")
            self.guards.remove((name, args))
            call = {"id": secrets.token_hex(16), "index": self.tools[name]["index"], "input": args}
            self.pending = (call, writer, reply)
            self.events.put_nowait({"event": "callback", "call": call})
            return
        elif method == "ping":
            reply["result"] = {}
        else:
            reply["error"] = {"code": -32601, "message": "Method not found"}
        writer.write(packet(reply))

    def holding(self, expected):
        return (not self.failed and self.process.returncode is None and self.pending is not None
                and self.pending[0] == expected and not self.pending[1].is_closing())

    async def advance(self, result, messages, preview):
        if result is None:
            self.process.stdin.write(packet({
                "event": "user", "message": {"role": "user", "content": "\n\n".join(messages)},
            }))
            await self.process.stdin.drain()
        else:
            _, writer, reply = self.pending
            self.pending = None
            self.steering.extend(messages)
            reply["result"] = {
                "content": [{"type": "text", "text": result["text"]}],
                "isError": result["error"],
            }
            writer.write(packet(reply))
            await writer.drain()

        usage = {"input": 0, "output": 0, "cache_read": 0, "context": 0}
        text = ""
        final = None
        while True:
            event = await self.events.get()
            require(not self.failed, "agy callback, hook or output failure")
            if event is None:
                require(final and await self.process.wait() == 0 and self.invocations
                        and not self.pending and not self.guards and not self.steering
                        and self.expected_users == 0, "incomplete agy task")
                return {"text": text.strip(), "usage": usage}
            kind = event["event"]
            require(final is None, "extra agy output")
            if kind == "callback":
                require(self.holding(event["call"]), "lost MCP callback")
                return {"call": event["call"], "text": text.strip(), "usage": usage}
            if kind == "result":
                final = event["result"]
                require(final["conversation_id"] == self.session and final["status"] == "SUCCESS"
                        and not final.get("denied_actions") and final["response"].strip() and text.strip(),
                        "agy did not return a successful answer")
                self.process.stdin.close()
                continue
            require(kind == "step_update", "unknown agy event")
            step = event[kind]
            require(step["conversation_id"] == self.session, "wrong agy step session")
            if step["step_type"] == "agent_response":
                if delta := step.get("text_delta"):
                    text += delta
                    require(len(text) <= LIMIT, "agy response too large")
                    await preview(delta)
                if step["state"] == "DONE" and (tokens := step.get("usage")):
                    cache = tokens.get("cache_read_tokens", 0)
                    usage["input"] += tokens["input_tokens"] + cache
                    usage["output"] += tokens["output_tokens"]
                    usage["cache_read"] += cache
                    usage["context"] = tokens["total_tokens"] + cache
            elif step["step_type"] == "user_input" and step["state"] == "DONE":
                self.expected_users -= 1
            elif step["step_type"] == "tool":
                require(step["tool_name"] == "call_mcp_tool", "unexpected native tool")
            else:
                require(step["step_type"] in ("system_message", "checkpoint"), "unexpected agy step")
