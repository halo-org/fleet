"""SIGKILL stock agy or its stdio client. Run only through run.sh."""

import asyncio
import json
import os
import signal
import socket
import sys
import tempfile
import traceback
from contextlib import redirect_stdout
from pathlib import Path

from probe import Client, responses, setup
from server import Fixture, call, packet

# Model requests, MCP dispatches, effects before restart, native results on recovery.
CUTS = {
    "model1": (1, 0, 0, ""),
    "before1": (1, 1, 0, "canceled"),
    "after1": (1, 1, 1, "canceled"),
    "model2": (2, 1, 1, "ok"),
    "before2": (2, 2, 1, "ok canceled canceled"),
    "after2": (2, 2, 2, "ok canceled canceled"),
    "sent2": (2, 2, 2, "ok canceled canceled"),
    "completed2": (2, 2, 2, "ok ok canceled"),
    "before3": (2, 3, 2, "ok ok canceled"),
    "model3": (3, 3, 3, "ok ok ok"),
    "partial": (3, 3, 3, "ok ok ok"),
    "final": (3, 3, 3, "ok ok ok"),
}
RETRY = ("retry", "reuse")
CASES = (*CUTS, "client", "generated", "resume", "receipt", *RETRY)
LABELS = ["first", "same", "same"]


class Lab(Fixture):
    def __init__(self, case, journal):
        super().__init__(case)
        self.cut = case if case in CUTS else "after2"
        self.journal = journal
        self.blocked_model = asyncio.Event()
        self.acp_cut = asyncio.Event()
        self.recovering = False

    def trace(self, source, value):
        super().trace(source, value)
        if source != "acp.update":
            return
        event = value.get("sessionUpdate")
        if self.case == "partial" and event == "agent_message_chunk":
            self.acp_cut.set()
        if self.case == "generated" and event == "tool_call":
            if value["rawInput"]["Arguments"]["label"] == "same":
                self.acp_cut.set()
        if self.case == "completed2" and event == "tool_call_update":
            if value.get("status") == "completed" and value["toolCallId"] == "gem-2":
                self.acp_cut.set()

    async def model(self, reader, writer):
        path, request = await self.read_request(reader)
        if not request.get("tools"):
            self.trace("title", path)
            await self.respond(writer, [[{"text": "TITLE_MARK"}]])
            return
        self.trace("gemini.in", [path, request["contents"]])
        self.requests.append(request)
        n = len(self.requests)
        if self.recovering:
            if self.case in RETRY and n == 3:
                i = 1 if self.case == "reuse" else 4
                parts = [call("first", i), call("same", i + 1)]
            else:
                parts = [{"text": "RECOVERY_MARK"}]
        elif self.case == f"model{n}":
            self.blocked_model.set()
            await reader.read()
            writer.close()
            return
        elif n <= 2:
            parts = [
                call(LABELS[i - 1], None if self.case == "generated" else i)
                for i in ([1] if n == 1 else [2, 3])
            ]
        elif self.case == "partial":
            content = {"role": "model", "parts": [{"text": "FINAL_MARK"}]}
            self.trace("no STOP", content)
            writer.write(b"HTTP/1.0 200 OK\r\nContent-Type: text/event-stream\r\n\r\n")
            frame = packet({"candidates": [{"content": content}]})
            writer.write(b"data: " + frame + b"\n")
            await writer.drain()
            await reader.read()
            writer.close()
            return
        else:
            parts = [{"text": "FINAL_MARK"}]
        await self.respond(writer, [parts])

    def effect(self, number):
        label = self.calls[-1]["params"]["arguments"]["label"]
        with self.journal.open("a") as file:
            print(label, file=file, flush=True)
            os.fsync(file.fileno())
        self.trace("effect", [number, label])
        return f"RESULT_{number}"


async def ui(home, start):
    # This process alone owns both ends on the client side of agy's pipes.
    with redirect_stdout(sys.stderr):
        fixture = Fixture("client")
        fixture.start = start
        client = Client(fixture, home, True)
        fixture.listed.set()
        await client.start()
        assert input() == "listed"
        print(json.dumps([client.proc.pid, client.session]), file=sys.__stdout__)
        await client.prompt("ORIGINAL_MARK")


async def kill_client(lab, home):
    proc = await asyncio.create_subprocess_exec(
        sys.executable,
        "-Bu",
        "crash.py",
        "--ui",
        str(home),
        str(lab.start),
        stdin=asyncio.subprocess.PIPE,
        stdout=asyncio.subprocess.PIPE,
    )
    await lab.listed.wait()
    proc.stdin.write(b"listed\n")
    pid, session = json.loads(await proc.stdout.readline())
    await lab.blocked.wait()
    lab.release(lab.effect(1))
    await lab.blocked.wait()
    lab.effect(2)
    proc.kill()
    assert await proc.wait() == -signal.SIGKILL
    lab.trace("killed.ui", proc.pid)
    # As PID 1 the lab adopts agy. Don't signal it.
    while True:
        child, status = os.waitpid(pid, os.WNOHANG)
        if child:
            break
        await asyncio.sleep(0.02)
    lab.trace("agy.exit", os.waitstatus_to_exitcode(status))
    assert os.waitstatus_to_exitcode(status) == 0
    return session, []


async def kill_server(lab, home):
    client = Client(lab, home, True)
    await client.start()
    turn = client.prompt("ORIGINAL_MARK")
    cut = lab.cut
    for i in range(1, CUTS[cut][1] + 1):
        await lab.blocked.wait()
        if cut == f"before{i}":
            break
        result = lab.effect(i)
        if cut == f"after{i}":
            break
        lab.release(result)
    if lab.case in ("generated", "partial", "completed2"):
        await lab.acp_cut.wait()
    elif cut.startswith("model"):
        await lab.blocked_model.wait()
    elif cut == "final":
        reply = await turn
        assert reply["result"]["stopReason"] == "end_turn"
    client.proc.kill()
    assert await client.proc.wait() == -signal.SIGKILL
    await client.reader
    lab.trace("killed.agy", client.proc.pid)
    assert turn.done() == (cut == "final")
    return client.session, client.updates


def snapshot(lab, home, session):
    root = home / ".gemini/antigravity-cli"
    files = (root / "conversations").glob(f"{session}.db*")
    lab.trace("files", {p.name: p.stat().st_size for p in files})
    log = root / "brain" / session / ".system_generated/logs/transcript_full.jsonl"
    if log.exists():
        lab.trace("transcript", log.read_text().splitlines())


def messages(updates, kind):
    return [
        (u.get("messageId"), u["content"]["text"])
        for u in updates
        if u.get("sessionUpdate") == kind + "_message_chunk"
    ]


def check_replay(lab, live, loaded, request):
    parts = [p for item in request["contents"] for p in item["parts"]]
    calls = [p["functionCall"] for p in parts if "functionCall" in p]
    ids = [c["id"] for c in calls]
    results = responses(request)
    assert [r["id"] for r in results] == ids
    assert len(set(ids)) == len(ids)
    if lab.case != "generated":
        assert ids == [f"gem-{i + 1}" for i in range(len(ids))]
    announced = [u["toolCallId"] for u in live if u.get("sessionUpdate") == "tool_call"]
    assert announced == ids[: len(announced)]
    if lab.case == "generated":
        assert len(announced) == 2
    for msg in lab.calls:
        assert not any(key in str(msg) for key in ids)
    outcomes = []
    for i, result in enumerate(results, 1):
        reply = result["response"]
        if "error" in reply:
            assert reply == {"error": "Tool execution was canceled"}
            outcomes.append("canceled")
        else:
            assert reply == {"output": f"RESULT_{i}"}
            outcomes.append("ok")
    tools = [u for u in loaded if u.get("sessionUpdate") == "tool_call"]
    if lab.case == "resume":
        assert not tools and not messages(loaded, "user")
    else:
        assert messages(loaded, "user") == [(None, "ORIGINAL_MARK")]
        assert [u["toolCallId"] for u in tools] == ids
        for tool, fn, result in zip(tools, calls, results, strict=True):
            assert tool["rawInput"] == fn["args"]
            output = result["response"].get("output")
            assert tool["status"] == ("completed" if output else "failed")
            assert tool.get("rawOutput") == output
    answer = messages(loaded, "agent")
    if lab.case in ("partial", "final"):
        assert answer == messages(live, "agent") == [("step-6", "FINAL_MARK")]
    else:
        assert not answer
    assert ("FINAL_MARK" in str(parts)) == (lab.case == "final")
    lab.trace("replay", [ids, [r["response"] for r in results], answer])
    return " ".join(outcomes)


async def run(lab, home):
    setup(home, structured=False)
    if lab.case == "client":
        session, live = await kill_client(lab, home)
    else:
        session, live = await kill_server(lab, home)
    snapshot(lab, home, session)
    lab.listed.clear()
    lab.pending.clear()
    lab.blocked.clear()
    lab.recovering = True
    n, m = len(lab.requests), len(lab.calls)
    effects = lab.journal.read_text().splitlines() if lab.journal.exists() else []
    assert effects == LABELS[: len(effects)]
    client = Client(lab, home, True)
    await client.start(session, replay=lab.case != "resume")
    await asyncio.sleep(0.5)
    lab.trace("loaded", [len(lab.requests), len(lab.calls), lab.cancel_id])
    assert (len(lab.requests), len(lab.calls)) == (n, m)
    if lab.case == "client":
        assert lab.cancel_id == lab.calls[1]["id"]
    else:
        assert lab.cancel_id is None
    updates = client.updates.copy()
    retry = lab.case in RETRY
    prompt = "ORIGINAL_MARK" if retry else "INSPECT_MARK"
    if lab.case == "receipt":
        prompt = "External receipt: gem-2 returned RESULT_2. Do not repeat."
    turn = client.prompt(prompt)
    if retry:
        for i in (3, 4):
            await lab.blocked.wait()
            lab.release(lab.effect(i))
    reply = await turn
    assert reply["result"]["stopReason"] == "end_turn"
    await client.close()
    assert len(lab.requests) == n + (2 if retry else 1)
    assert len(lab.calls) == m + (2 if retry else 0)
    request = lab.requests[n]
    users = [item for item in request["contents"] if item["role"] == "user"]
    assert str(users).count("ORIGINAL_MARK") == (2 if retry else 1)
    assert prompt in str(users)
    outcomes = check_replay(lab, live, updates, request)
    lab.trace("journal", effects)
    for msg in lab.calls:
        meta = msg["params"]["_meta"]
        assert meta["antigravity.google/conversation_id"] == session
    if retry:
        repeated = lab.journal.read_text().splitlines()
        lab.trace("after retry", repeated)
        assert repeated == LABELS[:2] * 2
        replies = responses(lab.requests[-1])[-2:]
        ids = ["gem-1", "gem-2"] if lab.case == "reuse" else ["gem-4", "gem-5"]
        assert [r["id"] for r in replies] == ids
        events = client.updates[len(updates) :]
        new = [u["toolCallId"] for u in events if u.get("sessionUpdate") == "tool_call"]
        assert new == ([] if lab.case == "reuse" else ids)
        completed = [u for u in events if u.get("status") == "completed"]
        assert [u["toolCallId"] for u in completed] == ids
        assert [u["rawOutput"] for u in completed] == ["RESULT_3", "RESULT_4"]
        assert [r["response"] for r in replies] == [
            {"output": "RESULT_3"},
            {"output": "RESULT_4"},
        ]
    result = n, m, len(effects), outcomes
    if lab.cut == "sent2":
        assert result in (CUTS["sent2"], CUTS["completed2"], CUTS["before3"])
    elif lab.cut == "completed2":
        assert result in (CUTS["completed2"], CUTS["before3"])
    else:
        assert result == CUTS[lab.cut], result
    return result


async def main():
    for case in sys.argv[1:] or CASES:
        if case not in CASES:
            sys.exit(f"Unknown case {case}. Choose from {CASES}")
        print("===", case)
        with tempfile.TemporaryDirectory() as tmp:
            lab = Lab(case, Path(tmp) / "effects")
            home = Path(tmp) / "home"
            model = await asyncio.start_server(lab.model, "127.0.0.1", 39192)
            mcp = await asyncio.start_server(lab.mcp, "127.0.0.1", 39193)
            async with model, mcp:
                try:
                    async with asyncio.timeout(15):
                        result = await run(lab, home)
                except Exception:
                    traceback.print_exc()
                    os._exit(1)
            print("PASS", case, result)


if __name__ == "__main__":
    assert os.getcwd() == "/run/probe" and socket.if_nameindex() == [(1, "lo")]
    if sys.argv[1:2] == ["--ui"]:
        assert os.getppid() == 1
        asyncio.run(ui(Path(sys.argv[2]), float(sys.argv[3])))
    else:
        assert os.getpid() == 1
        asyncio.run(main())
