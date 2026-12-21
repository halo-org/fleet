"""One UI connection to stock agy. Only CLI stdin and stdout carry user traffic."""

import asyncio
import json


class Client:
    def __init__(self, mode, home, trace):
        self.acp = mode == "acp"
        self.home = home
        self.trace = trace
        self.replies = {}
        self.updates = []
        self.partial = asyncio.Event()

    async def start(self, tasks, load=None):
        if self.acp:
            args = ["acp", "--disable-telemetry"]
        else:
            args = [
                "--no-server",
                "--disable-slash-commands",
                "--input-format", "stream-json",
                "--output-format", "stream-json",
                "-p", "",
            ]
        self.proc = await asyncio.create_subprocess_exec(
            "/probe/antigravity", *args, "--agent", "limited",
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
        tasks.create_task(self.read())
        if self.acp:
            init = await self.rpc("initialize", {"protocolVersion": 1, "clientCapabilities": {}})
            assert init["agentInfo"]["version"] == "1.6.1"
            params = {"cwd": str(self.home / "work"), "mcpServers": []}
            if load:
                result = await self.rpc("session/load", dict(params, sessionId=load))
                assert result["sessionId"] == load
            else:
                result = await self.rpc("session/new", params)
            self.session = result["sessionId"]

    async def read(self):
        async for line in self.proc.stdout:
            event = json.loads(line)
            if self.acp and "id" in event:
                self.trace("acp.reply", event)
                result = event["result"]
                self.replies[event["id"]].set_result(result)
            elif self.acp:
                assert event["method"] == "session/update", event
                update = event["params"]["update"]
                if update["sessionUpdate"] != "available_commands_update":
                    self.trace("acp.update", update)
                    self.updates.append(update)
                if update["sessionUpdate"] == "agent_message_chunk":
                    self.partial.set()
            elif event["event"] != "init":
                self.trace("print", event)
                if event["event"] == "result":
                    oldest = next(f for f in self.replies.values() if not f.done())
                    oldest.set_result(event["result"])
                elif event.get("step_update", {}).get("text_delta"):
                    self.partial.set()

    def send(self, message):
        self.trace("client", message)
        self.proc.stdin.write((json.dumps(message) + "\n").encode())

    def expect_reply(self):
        key = len(self.replies) + 1
        self.replies[key] = asyncio.get_running_loop().create_future()
        return key

    def rpc(self, method, params):
        key = self.expect_reply()
        self.send({"jsonrpc": "2.0", "id": key, "method": method, "params": params})
        return self.replies[key]

    def prompt(self, text):
        if self.acp:
            return self.rpc("session/prompt", {
                "sessionId": self.session,
                "prompt": [{"type": "text", "text": text}],
            })
        key = self.expect_reply()
        self.send({"event": "user", "message": {"role": "user", "content": text}})
        return self.replies[key]

    def cancel(self):
        self.send({
            "jsonrpc": "2.0",
            "method": "session/cancel",
            "params": {"sessionId": self.session},
        })

    async def close(self):
        self.proc.stdin.close()
        try:
            status = await asyncio.wait_for(self.proc.wait(), 3)
            assert status == 0, status
        except TimeoutError:
            self.proc.kill()
            await self.proc.wait()
            raise
