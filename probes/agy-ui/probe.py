"""Compare stock agy stdio interfaces. Run only via run.sh."""

import asyncio
import base64
import json
import socket
import sys
import tempfile
import time
from pathlib import Path

sys.path.insert(0, "/probe")
from fixture import Gemini, setup

PNG = "iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAQAAAC1HAwCAAAAC0lEQVR42mNkYAAAAAYAAjCB0C8AAAAASUVORK5CYII="
CASES = [
    "stream",
    "tool",
    "image",
    "audio",
    "resource",
    "link",
    "config",
    "compact",
    "auto",
    "400",
    "429",
    "503",
    "limit",
    "missing",
    "cross",
    "no-usage",
    "pdf",
    "bad-image",
    "resume",
    "literal",
    "bad-pdf",
    "unsigned",
    "eof",
    "later",
    "safety",
    "overlap",
]
EXTRA = ["print/bad-model", "acp/mid", "acp/cancel"]


def pdf():
    doc = "%PDF-1.4\n"
    xref = "xref\n0 4\n0000000000 65535 f \n"
    for i, obj in enumerate(
        [
            "/Type /Catalog /Pages 2 0 R",
            "/Type /Pages /Kids [3 0 R] /Count 1",
            "/Type /Page /Parent 2 0 R /MediaBox [0 0 100 100] /Resources << >>",
        ],
        1,
    ):
        xref += f"{len(doc):010} 00000 n \n"
        doc += f"{i} 0 obj\n<< {obj} >>\nendobj\n"
    doc += xref + f"trailer\n<< /Size 4 /Root 1 0 R >>\nstartxref\n{len(doc)}\n%%EOF\n"
    return base64.b64encode(doc.encode()).decode()


def text(value):
    return {"type": "text", "text": value}


class Client:
    def __init__(self, acp, home, trace):
        self.acp = acp
        self.home = home
        self.trace = trace
        self.seq = 0
        self.sid = None
        self.events = []
        self.exits = []

    async def start(self, *flags, method="load", slash=False):
        args = ["/probe/antigravity"]
        if self.acp:
            args += ["acp", "--disable-telemetry"]
        else:
            args += [
                "--no-server",
                "--input-format",
                "stream-json",
                "--output-format",
                "stream-json",
                "-p",
                "",
            ]
            if not slash:
                args += ["--disable-slash-commands"]
            if self.sid:
                args += ["--resume", self.sid]
        args += ["--agent", "limited", *flags]
        cwd = str(self.home / "work")
        self.trace("exec", args)
        self.proc = await asyncio.create_subprocess_exec(
            *args,
            env={
                "PATH": "/usr/bin:/bin",
                "HOME": str(self.home),
                "AGY_CLI_DISABLE_AUTO_UPDATE": "true",
                "AGY_CLI_MODEL_API_MAX_RETRIES": "0",
                "GEMINI_API_KEY": "offline_dummy",
                "GOOGLE_GEMINI_BASE_URL": "http://127.0.0.1:39192",
            },
            cwd=cwd,
            stdin=asyncio.subprocess.PIPE,
            stdout=asyncio.subprocess.PIPE,
            stderr=asyncio.subprocess.PIPE,
            limit=8 << 20,
        )
        self.stderr = asyncio.create_task(self.read_stderr())
        if self.acp:
            init = await self.rpc("initialize", protocolVersion=1, clientCapabilities={})
            assert init["result"]["agentInfo"]["version"] == "1.6.1"
            msg = await self.rpc(
                "session/" + (method if self.sid else "new"), cwd=cwd, mcpServers=[]
            )
            if "error" in msg:
                return False
            sid = msg["result"]["sessionId"]
        else:
            msg = await self.read()
            if not msg or msg["event"] != "init":
                return False
            sid = msg["conversation_id"]
        assert self.sid in (None, sid)
        self.sid = sid
        return True

    async def read_stderr(self):
        async for line in self.proc.stderr:
            self.trace("stderr", line.decode().rstrip())

    async def read(self):
        line = await self.proc.stdout.readline()
        if line:
            msg = json.loads(line)
            self.trace("recv", msg)
            self.events.append(msg)
            return msg

    async def send(self, msg):
        self.trace("send", msg)
        self.proc.stdin.write((json.dumps(msg) + "\n").encode())
        await self.proc.stdin.drain()

    async def request(self, method, **params):
        self.seq += 1
        if self.sid and method not in ("initialize", "session/list"):
            params["sessionId"] = self.sid
        await self.send({"jsonrpc": "2.0", "id": self.seq, "method": method, "params": params})
        return self.seq

    async def rpc(self, method, **params):
        key = await self.request(method, **params)
        while msg := await self.read():
            if msg.get("id") == key:
                return msg
            assert msg["method"] == "session/update", msg
        raise EOFError(method)

    async def prompt(self, value):
        if self.acp:
            return await self.rpc(
                "session/prompt", prompt=[text(value)] if isinstance(value, str) else value
            )
        await self.send({"event": "user", "message": {"role": "user", "content": value}})
        while msg := await self.read():
            if msg["event"] == "result":
                return msg
        raise EOFError("print result")

    async def during_stream(self, case):
        if not self.acp:
            await self.send({"event": "user", "message": {"role": "user", "content": "START_MARK"}})
            while (await self.read()).get("step_update", {}).get("text_delta") != "PARTIAL_":
                pass
            await self.prompt("OVERLAP_MARK")
            while (await self.read())["event"] != "result":
                pass
            return
        pending = {await self.request("session/prompt", prompt=[text("START_MARK")])}
        sent = False
        while pending:
            msg = await self.read()
            if "id" in msg:
                pending.remove(msg["id"])
            elif not sent and msg["params"]["update"].get("content") == text("PARTIAL_"):
                sent = True
                if case == "mid":
                    pending.add(
                        await self.request("session/set_model", modelId="gemini-3.8-flash-medium")
                    )
                elif case == "overlap":
                    pending.add(await self.request("session/prompt", prompt=[text("OVERLAP_MARK")]))
                else:
                    await self.send(
                        {
                            "jsonrpc": "2.0",
                            "method": "session/cancel",
                            "params": {"sessionId": self.sid},
                        }
                    )
        assert sent

    async def close(self):
        self.proc.stdin.close()
        while await self.read():
            pass
        await self.stderr
        self.exits.append(await self.proc.wait())
        self.trace("exit", self.exits[-1])


async def exercise(ui, case):
    if case == "missing":
        ui.sid = "11111111-1111-4111-8111-111111111111"
        assert not await ui.start()
        await ui.close()
        return
    if case == "bad-model":
        assert not await ui.start("--model", "unknown")
        await ui.close()
        return
    assert await ui.start(slash=case == "compact")
    if case in ("tool", "mid") and ui.acp:
        while not (ui.home / "listed").exists():
            await asyncio.sleep(0.01)
        await asyncio.sleep(0.1)
    if case in ("mid", "cancel", "overlap"):
        await ui.during_stream(case)
    elif case in ("image", "audio", "resource", "link", "pdf", "bad-image", "bad-pdf"):
        data = base64.b64encode(b"AUDIO_MARK").decode()
        media = {
            "image": {"type": "image", "mimeType": "image/png", "data": PNG},
            "audio": {"type": "audio", "mimeType": "audio/wav", "data": data},
            "bad-image": {"type": "image", "mimeType": "image/png", "data": "!!!"},
            "pdf": {
                "type": "resource",
                "resource": {"uri": "fleet://blob/3", "mimeType": "application/pdf", "blob": pdf()},
            },
            "bad-pdf": {
                "type": "resource",
                "resource": {
                    "uri": "fleet://blob/3",
                    "mimeType": "application/pdf",
                    "blob": "UERGX01BUks=",
                },
            },
            "resource": {
                "type": "resource",
                "resource": {
                    "uri": "fleet://blob/1",
                    "mimeType": "text/plain",
                    "text": "RESOURCE_MARK",
                },
            },
            "link": {
                "type": "resource_link",
                "uri": "fleet://blob/2",
                "name": "note.txt",
                "mimeType": "text/plain",
            },
        }[case]
        await ui.prompt([text("BEFORE_MARK"), media, text("AFTER_MARK")])
    else:
        await ui.prompt("START_MARK")
    if case == "config":
        if ui.acp:
            await ui.rpc("session/set_model", modelId="gemini-3.1-pro-high")
            await ui.prompt("HIGH_MARK")
            for key, value in [
                ("model", "gemini-3.8-flash"),
                ("thought_level", "medium"),
                ("mode", "plan"),
            ]:
                await ui.rpc("session/set_config_option", configId=key, value=value)
            await ui.rpc("session/set_model", modelId="unknown")
            await ui.rpc("session/set_config_option", configId="thought_level", value="unknown")
        else:
            await ui.close()
            assert await ui.start("--model", "gemini-3.1-pro-high")
            await ui.prompt("HIGH_MARK")
            await ui.close()
            assert await ui.start(
                "--model", "gemini-3.8-flash", "--effort", "medium", "--mode", "plan"
            )
        await ui.prompt("SWITCH_MARK")
    if case in ("compact", "literal"):
        if ui.acp and case == "compact":
            await ui.rpc("session/compact")
        await ui.prompt("/compact")
    if case in ("stream", "compact", "auto", "later", "mid"):
        await ui.prompt("SECOND_MARK")
    await ui.close()
    if case == "cross":
        ui.acp = not ui.acp
    if case not in ("literal", "no-usage"):
        assert await ui.start(method="resume" if case == "resume" else "load")
        if ui.acp:
            await ui.rpc("session/list")
        await ui.prompt("RELOAD_MARK")
        await ui.close()


def check(mode, case, ui, requests):
    acp = mode == "acp"
    contents = [req["contents"] for _, req in requests]
    updates = [e["params"]["update"] for e in ui.events if e.get("method") == "session/update"]
    results = [e["result"] for e in ui.events if e.get("event") == "result"]
    steps = [e["step_update"] for e in ui.events if "step_update" in e]
    turns = [e["result"] for e in ui.events if "stopReason" in e.get("result", {})]
    errors = [e["error"]["code"] for e in ui.events if "error" in e]
    users = [u["content"] for u in updates if u["sessionUpdate"] == "user_message_chunk"]
    if case in ("missing", "bad-model"):
        assert not requests
        assert errors == [-32002] if acp else results[0]["status"] == "ERROR" and ui.exits == [1]
        return
    if case not in ("literal", "no-usage"):
        assert "RELOAD_MARK" in str(contents[-1])
        assert ui.exits[-1] == 0
    if case in ("image", "audio", "pdf", "bad-image", "bad-pdf", "link", "resource"):
        if not acp or case.startswith("bad-"):
            assert len(contents) == 1 and "BEFORE_MARK" not in str(contents)
            if acp:
                assert errors == [-32602]
            else:
                assert results[0]["status"] == "ERROR" and ui.exits[0] == 1
            return
        assert len(contents) == 2
        for history in contents:
            parts = history[0]["parts"]
            if case in ("link", "resource"):
                assert ("RESOURCE_MARK" if case == "resource" else "fleet://blob/2") in parts[0][
                    "text"
                ]
            else:
                assert "BEFORE_MARKAFTER_MARK" in parts[0]["text"]
                assert (
                    parts[1]["inlineData"]["data"]
                    == {"image": PNG, "audio": "QVVESU9fTUFSSw==", "pdf": pdf()}[case]
                )
                assert users == [text("BEFORE_MARK"), text("AFTER_MARK")]
    elif case == "stream":
        assert len(contents) == 3 and "THOUGHT_MARK" in str(contents[-1])
        if acp:
            assert [t["usage"]["totalTokens"] for t in turns] == [18, 28, 38]
            assert users == [text("START_MARK"), text("SECOND_MARK")]
            assert [
                u["content"]["text"] for u in updates if u["sessionUpdate"] == "agent_thought_chunk"
            ] == ["THOUGHT_", "MARK", "THOUGHT_MARK"]
        else:
            assert [r["usage"]["total_tokens"] for r in results] == [11, 32, 63]
            assert [s["usage"]["total_tokens"] for s in steps if "usage" in s] == [11, 21, 31]
            assert "THOUGHT_" not in str(ui.events)
    elif case in ("tool", "limit", "safety", "overlap"):
        assert len(contents) == 3
        if case == "tool":
            assert "TOOL_ERROR_MARK" in str(contents[1]) and "TOOL_ERROR_MARK" in str(ui.events)
        if case == "overlap":
            assert "OVERLAP_MARK" in str(contents[1])
        if acp:
            assert sum(t.get("usage", {}).get("totalTokens", 0) for t in turns[:-1]) == 46
        else:
            assert results[-2]["usage"]["total_tokens"] == 32
            if case in ("limit", "safety"):
                assert results[0]["response"].strip() == "ANSWER_2"
    elif case in ("config", "mid"):
        assert len(contents) == 4 and "START_MARK" in str(contents[-1])
        assert "gemini-3.1-pro-preview" in requests[1][0]
        assert "gemini-3.8-flash" in requests[2][0] and "gemini-3.1-pro-preview" in requests[3][0]
        assert requests[2][1]["generationConfig"]["thinkingConfig"]["thinkingLevel"] == "MEDIUM"
        if acp and case == "config":
            assert errors == [-32602, -32602]
    elif case in ("auto", "compact", "literal"):
        compacted = case == "auto" or (case == "compact" and not acp)
        assert ("<CONTEXT_SUMMARY>" in str(contents[-1])) == compacted
        if not acp:
            assert any(s["step_type"] == "checkpoint" and "usage" in s for s in steps) == compacted
        elif case == "auto":
            assert turns[1]["usage"]["totalTokens"] == 66 and "ANSWER_2" not in str(updates)
    elif case in ("400", "429", "503", "later"):
        assert "UPSTREAM_MARK" not in str(contents[-1]) and "START_MARK" in str(contents[-1])
        if acp:
            assert "UPSTREAM_MARK" in str(updates) and turns[-2] == {"stopReason": "end_turn"}
        else:
            assert results[-2]["status"] == "ERROR" and ui.exits[0] == 3
    elif case in ("cross", "resume", "unsigned", "cancel", "eof"):
        assert len(contents) == 2 and "START_MARK" in str(contents[-1])
        if case == "cancel":
            assert turns[0]["stopReason"] == "cancelled" and "PARTIAL_" not in str(contents[-1])
        if case == "resume":
            assert not users
        if case == "cross":
            assert "THOUGHT_MARK" in str(contents[-1])
        if case == "unsigned":
            assert "THOUGHT_MARK" not in str(contents[-1])
        if case == "eof":
            assert "PARTIAL_" in str(contents[-1])
    elif case == "no-usage":
        assert "usage" not in turns[0] if acp else not any(results[0]["usage"].values())


async def run(name):
    mode, case = name.split("/")
    assert name in EXTRA or (mode in ("acp", "print") and case in CASES)
    start = time.monotonic()

    def trace(channel, body):
        print(json.dumps([name, round((time.monotonic() - start) * 1000), channel, body]))

    with tempfile.TemporaryDirectory() as tmp:
        home = Path(tmp)
        setup(home)
        g = Gemini(case, trace)
        ui = Client(mode == "acp", home, trace)
        async with asyncio.timeout(15), asyncio.TaskGroup() as tasks:

            def handle(reader, writer):
                tasks.create_task(g.handle(reader, writer))

            async with await asyncio.start_server(handle, "127.0.0.1", 39192):
                await exercise(ui, case)
        check(mode, case, ui, g.requests)
        trace("pass", len(g.requests))


async def main():
    assert socket.if_nameindex() == [(1, "lo")]
    for name in (
        sys.argv[1:] or [f"{mode}/{case}" for case in CASES for mode in ("acp", "print")] + EXTRA
    ):
        await run(name)


if __name__ == "__main__":
    asyncio.run(main())
