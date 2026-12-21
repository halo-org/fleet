"""Loopback Gemini fixture and assertions, outside the adapter."""

import asyncio
import json
import sys

from adapter import LIMIT, ROOT, SCHEMA, Reject, Session, packet

FAULTS = {
    "fail-post": ["PostInvocation"],
    "fail-both": ["PostInvocation", "PreInvocation"],
    "fail-tool": ["PreToolUse"],
    "fail-stop": ["Stop"],
    "fail-after": ["PostInvocation"],
}
CASES = [
    "held",
    "gate",
    "no-ids",
    "mixed",
    "gate-async",
    "gate-detach",
    "gate-interrupt",
    "gate-retry",
    "async",
    "detach",
    "interrupt",
    "retry",
    "expiry",
    *FAULTS,
    "finish",
    "no-finish",
]


class Gemini:
    def __init__(self, case):
        self.case = case
        self.requests = []
        self.declarations = []
        self.first = True
        self.inputs = [
            {"value": "a" * 50000 + "-end" if case == "gate" else "twin"}
        ] * 2
        self.interrupt = None

    async def serve(self, reader, writer):
        head = (await reader.readuntil(b"\r\n\r\n")).decode().split("\r\n")
        headers = dict(line.lower().split(": ", 1) for line in head[1:] if line)
        body = json.loads(await reader.readexactly(int(headers["content-length"])))
        tools = {
            f["name"]: f
            for t in body.get("tools", [])
            for f in t["functionDeclarations"]
        }
        if tools:
            self.declarations.append(tools)
            self.requests.append(body["contents"])
            print("  Gemini", len(self.requests), list(tools))
            if self.interrupt:
                self.interrupt.kill()
                self.interrupt = None
                writer.close()
                return
        value = {
            "assistant": "intro" if self.first else "done",
            "calls": self.inputs if self.first else [],
        }
        if not tools:
            print("  Gemini without tools", head[0])
            parts = [{"text": "title"}]
        elif self.case == "fail-both" and len(self.requests) == 2:
            parts = [{"text": "unwanted extra generation"}]
        elif self.case == "no-finish":
            parts = [{"text": json.dumps(value)}]
        elif "finish" in tools:
            parts = [{"functionCall": {"name": "finish", "args": value}}]
        else:
            parts = [{"text": value["assistant"]}]
            for index, data in enumerate(value["calls"]):
                fn = {
                    "name": "call_mcp_tool",
                    "args": {
                        "ServerName": "probe",
                        "ToolName": "count",
                        "Arguments": data,
                    },
                }
                if self.case != "no-ids":
                    fn["id"] = f"gem-{index}"
                parts.append({"functionCall": fn})
            if self.case == "mixed" and len(self.requests) == 1:
                parts[-1] = {
                    "functionCall": {"name": "manage_task", "id": "builtin", "args": {}}
                }
        writer.write(b"HTTP/1.0 200 OK\r\nContent-Type: text/event-stream\r\n\r\n")
        frames = (
            [parts]
            if self.case == "gate" or len(parts) == 1
            else [parts[:2], parts[2:]]
        )
        for index, frame in enumerate(frames):
            candidate = {"content": {"role": "model", "parts": frame}}
            reply = {"candidates": [candidate]}
            if index == len(frames) - 1:
                candidate["finishReason"] = "STOP"
                reply["usageMetadata"] = {
                    "promptTokenCount": 10,
                    "candidatesTokenCount": 3,
                    "totalTokenCount": 13,
                }
            writer.write(b"data: " + packet(reply) + b"\n")
            await writer.drain()
            if "finishReason" not in candidate:
                await asyncio.sleep(0.25)
        writer.close()


def check_wire(contents, history, mode, native):
    parts = [part for msg in contents for part in msg["parts"]]
    functions = [
        part["functionResponse"] for part in parts if "functionResponse" in part
    ]
    calls = history[1]["calls"]
    prompts = [
        json.loads(line)["fleet"]
        for p in parts
        for line in p.get("text", "").splitlines()
        if line.startswith('{"fleet":')
    ]
    if not native:
        assert not functions and prompts == [history]
        return
    assert len(functions) == len(native) == len(calls) == 2
    first_delta = []
    for e in history[2:]:
        if "assistant" in e:
            break
        first_delta.append(e)
    projected = [
        e
        for e in history
        if "assistant" not in e
        and not (mode == "held" and e in first_delta and "state" in e)
    ]
    assert [e for prompt in prompts for e in prompt] == projected
    for call, response in zip(calls, functions, strict=True):
        key = call["id"]
        assert native[response["id"]] == key
        data = json.loads(response["response"]["output"])
        if mode == "gate":
            assert data == {"id": key, "state": "proposal only"}
        else:
            expected = next(
                (e for e in first_delta if e.get("id") == key),
                {"id": key, "state": "pending"},
            )
            assert data == expected


def check_tools(gemini, mode):
    for tools in gemini.declarations:
        if mode == "finish":
            assert set(tools) == {"finish", "manage_task"}
            assert tools["finish"]["parametersJsonSchema"] == SCHEMA
        else:
            assert set(tools) == {
                "call_mcp_tool",
                "list_resources",
                "read_resource",
                "manage_task",
            }


async def run(case):
    assert case in CASES
    print("CASE", case)
    if case in ("finish", "no-finish"):
        mode = "finish"
    elif (
        case.startswith("gate")
        or case == "mixed"
        or (case in FAULTS and case != "fail-after")
    ):
        mode = "gate"
    else:
        mode = "held"
    case = case.removeprefix("gate-")
    gemini = Gemini(case)
    server = await asyncio.start_server(gemini.serve, "127.0.0.1", 39192, limit=LIMIT)
    fleet = await asyncio.create_subprocess_exec(
        ROOT / "agy-probe",
        case,
        stdin=asyncio.subprocess.PIPE,
        stdout=asyncio.subprocess.PIPE,
        limit=LIMIT,
    )
    session = None
    rejected = None
    generations = 0
    discards = 0
    try:
        async for line in fleet.stdout:
            event = json.loads(line)
            if "pending" in event:
                print("  Fleet pending", event["pending"])
                if case == "expiry":
                    await asyncio.wait_for(session.proc.wait(), 8)
                if case == "interrupt":
                    await session.close()
                    session = None
                continue
            history = event["generate"]
            if rejected is not None:
                assert rejected == history
            if not session:
                session = Session(mode)
                await session.start(FAULTS.get(case, ()) if rejected is None else ())
            start = len(gemini.requests)
            if case == "retry" and generations == 1 and rejected is None:
                gemini.interrupt = session.proc
            try:
                reply = await session.generate(history, event["async"])
            except Reject as error:
                print("  discarded:", error)
                if case == "no-finish":
                    assert (
                        str(error) == "missing structured output"
                        and len(gemini.requests) == 4
                    )
                    check_tools(gemini, mode)
                    return
                discards += 1
                reason = {
                    "fail-tool": "unpaired MCP",
                    "expiry": "lost MCP lease",
                    "retry": "CLI exited",
                    "mixed": "unexpected tool",
                }.get(case, "missing invocation barrier")
                assert str(error) == reason
                assert rejected is None and case in (
                    *FAULTS,
                    "retry",
                    "expiry",
                    "mixed",
                )
                expected = {"fail-both": 2, "fail-after": 0, "expiry": 0}.get(case, 1)
                assert len(gemini.requests) - start == expected
                if case in ("fail-post", "fail-after"):
                    assert (
                        session.invocations == [0, 1]
                        and session.stop["terminationReason"] == "TERMINAL_CUSTOM_HOOK"
                    )
                if case == "fail-both":
                    assert session.stop["terminationReason"] == "NO_TOOL_CALL"
                if case == "retry":
                    check_wire(gemini.requests[-1], history, mode, session.native)
                rejected = history
                await session.close()
                session = None
                fleet.stdin.write(packet(None))
                continue
            assert len(gemini.requests) == start + 1 and reply["tokens"] == [10, 3]
            if generations == 0:
                calls = reply["calls"]
                assert (
                    reply["assistant"] == "intro"
                    and [c["input"] for c in calls] == gemini.inputs
                )
                assert calls[0]["id"] != calls[1]["id"]
                if mode == "held":
                    assert session.pending and len(session.native) == 1
                gemini.first = False
            else:
                assert reply["assistant"] == "done" and not reply["calls"]
                if generations == 1:
                    assert history[1]["calls"] == calls
                    if case == "async":
                        assert history[2:] == [{"user": "QUEUED"}]
                    elif case == "detach":
                        assert [item["state"] for item in history[2:]] == [
                            "detached",
                            "result",
                        ]
                    else:
                        assert [item["id"] for item in history[2:4]] == [
                            calls[1]["id"],
                            calls[0]["id"],
                        ]
                        assert history[3]["error"] == (case == "interrupt")
                        assert history[4] == {
                            "user": "RESTART" if case == "interrupt" else "STEER"
                        }
                    if session.native and case != "no-ids":
                        assert list(session.native) == ["gem-0", "gem-1"]
                check_wire(gemini.requests[-1], history, mode, session.native)
            if mode == "finish":
                await session.close()
                session = None
            rejected = None
            generations += 1
            fleet.stdin.write(packet(reply))
        assert await fleet.wait() == 0
        assert generations == {"async": 4, "detach": 3}.get(case, 2)
        check_tools(gemini, mode)
        assert discards == int(case in (*FAULTS, "retry", "expiry", "mixed"))
        assert len(gemini.requests) == generations + discards + (
            case == "fail-both"
        ) - (case in ("expiry", "fail-after"))
    finally:
        if session:
            await session.close()
        if fleet.returncode is None:
            fleet.kill()
            await fleet.wait()
        server.close()
        await server.wait_closed()


async def main():
    for case in sys.argv[1:] or CASES:
        await asyncio.wait_for(run(case), 45)
        print("PASS", case)


if __name__ == "__main__":
    asyncio.run(main())
