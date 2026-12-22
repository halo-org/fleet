"""One agy ACP prompt. Only the worker can release a held MCP request."""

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
COMMANDS = {"plan", "learn", "usage"}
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


def counters(tokens):
    cache = tokens.get("cachedReadTokens", 0)
    writes = tokens.get("cachedWriteTokens", 0)
    return {
        "input": tokens.get("inputTokens", 0) + cache + writes,
        "output": tokens.get("outputTokens", 0),
        "cache_read": cache,
        "cache_write": writes,
    }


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
        self.expected_users = []
        self.announced = []
        self.usage = counters({})
        self.used = 0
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
        config = self.home / ".gemini/antigravity-cli"
        config.mkdir(exist_ok=True)
        (config / "settings.json").write_bytes(packet(settings))
        return env

    async def start(self, resume):
        env = self.configure()
        self.server = await asyncio.start_unix_server(self.peer, self.socket, limit=LIMIT)
        cli = shutil.which("agy") or shutil.which("antigravity")
        if not cli or not os.path.isabs(cli):
            raise FileNotFoundError("agy not installed on trusted PATH")
        args = [
            *PYTHON, str(ROOT / "launch.py"), str(os.getpid()), cli,
            "acp", "--disable-telemetry", "--include-default-customizations=false", "--agent", "fleet",
        ]
        self.process = await asyncio.create_subprocess_exec(
            *args, env=env, cwd=self.home / "work", pass_fds=(self.lock,),
            stdin=asyncio.subprocess.PIPE, stdout=asyncio.subprocess.PIPE,
            stderr=asyncio.subprocess.DEVNULL, limit=LIMIT,
        )
        init = await self.setup(1, "initialize", {"protocolVersion": 1, "clientCapabilities": {}})
        require(init["protocolVersion"] == 1 and init["agentInfo"]["version"] == "1.6.1",
                "unsupported agy ACP version")
        params = {"cwd": str(self.home / "work"), "mcpServers": []}
        if resume:
            self.session = resume
            params["sessionId"] = resume
        opened = await self.setup(2, "session/load" if resume else "session/new", params)
        session = opened["sessionId"]
        require(str(uuid.UUID(session)) == session and resume in (None, session), "wrong agy session")
        self.session = session
        await self.setup(3, "session/set_model", {"sessionId": session, "modelId": self.context["model"]})
        self.reader = asyncio.create_task(self.read_events())

    async def send(self, number, method, params):
        self.process.stdin.write(packet({
            "jsonrpc": "2.0", "id": number, "method": method, "params": params,
        }))
        await self.process.stdin.drain()

    async def setup(self, number, method, params):
        await self.send(number, method, params)
        while True:
            event = json.loads(await self.process.stdout.readline())
            if "method" not in event:
                return self.reply(event, number)
            self.update(event)

    def reply(self, event, number):
        require(event.get("id") == number, "wrong agy ACP reply ID")
        if "error" in event:
            raise Stall(f"agy ACP request {number} failed with code {event['error']['code']}")
        return event["result"]

    def update(self, event):
        require(event["method"] == "session/update" and "id" not in event,
                "unexpected agy ACP request or notification")
        require(self.session and event["params"]["sessionId"] == self.session, "wrong agy update session")
        update = event["params"]["update"]
        if update["sessionUpdate"] == "available_commands_update":
            names = {command["name"] for command in update["availableCommands"]}
            require(names <= COMMANDS, "unexpected agy slash command")
        return update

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
            self.expected_users.extend(messages)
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
            self.events.put_nowait((name, call))
            return
        elif method == "ping":
            reply["result"] = {}
        else:
            reply["error"] = {"code": -32601, "message": "Method not found"}
        writer.write(packet(reply))

    def holding(self, expected):
        return (not self.failed and self.process.returncode is None and self.pending is not None
                and self.pending[0] == expected and not self.pending[1].is_closing())

    def observe(self, update):
        kind = update["sessionUpdate"]
        if kind == "agent_message_chunk":
            return update["content"]["text"]
        if kind == "user_message_chunk":
            require(self.expected_users and self.expected_users.pop(0) == update["content"]["text"],
                    "unexpected agy steering echo")
        elif kind == "usage_update":
            if tokens := update.get("_meta", {}).get("antigravity", {}).get("turnUsage"):
                self.usage = counters(tokens)
                self.used = update["used"]
        elif kind in ("tool_call", "tool_call_update"):
            require(update["name"] == "call_mcp_tool", "unexpected native tool")
            if kind == "tool_call":
                args = update["args"]
                require(args["ServerName"] == "fleet" and args["ToolName"] in self.tools,
                        "unexpected agy MCP tool")
                self.announced.append((args["ToolName"], args.get("Arguments", {})))
        else:
            require(kind in ("available_commands_update", "session_info_update",
                             "config_option_update", "agent_thought_chunk"), "unexpected agy update")

    async def advance(self, result, messages, preview):
        if result is None:
            await self.send(4, "session/prompt", {
                "sessionId": self.session, "prompt": [{"type": "text", "text": "\n\n".join(messages)}],
            })
        else:
            _, writer, reply = self.pending
            self.pending = None
            self.steering.extend(messages)
            content = [{"type": "text", "text": result["text"]}]
            if result["image"]:
                content.append(result["image"])
            reply["result"] = {"content": content, "isError": result["error"]}
            writer.write(packet(reply))
            await writer.drain()

        before = self.usage
        text = ""
        callback = None
        final = False
        while True:
            event = await self.events.get()
            require(not self.failed, "agy callback, hook or output failure")
            if event is None:
                require(final and await self.process.wait() == 0 and self.invocations
                        and not self.pending and not self.guards and not self.steering
                        and not self.expected_users and not self.announced, "incomplete agy task")
                break
            if final:
                require(isinstance(event, dict) and "method" in event
                        and self.update(event)["sessionUpdate"] == "session_info_update",
                        "extra agy output")
                continue
            if isinstance(event, tuple):
                callback = event
            elif "method" not in event:
                reply = self.reply(event, 4)
                require(reply["stopReason"] == "end_turn" and text.strip(),
                        "agy did not return a successful answer")
                if tokens := reply.get("usage"):
                    self.usage = counters(tokens)
                final = True
                self.process.stdin.close()
            elif delta := self.observe(self.update(event)):
                text += delta
                require(len(text) <= LIMIT, "agy response too large")
                await preview(delta)
            if callback and self.announced:
                name, call = callback
                require(self.holding(call), "lost MCP callback")
                require(self.announced.pop(0) == (name, call["input"]), "mismatched agy tool announcement")
                break

        usage = {key: value - before[key] for key, value in self.usage.items()}
        require(min(usage.values()) >= 0, "agy turn usage regressed")
        usage["context"] = self.used
        output = {"text": text.strip(), "usage": usage}
        if callback:
            output["call"] = callback[1]
        return output
