"""Run via run.sh only. Only the observer gets to see the Gemini requests."""

import asyncio
import json
import sys
import tempfile
from contextlib import contextmanager
from pathlib import Path

from probe import ROOT, SCHEMA, responses, setup
from server import Fixture, call, packet

OVERFLOW = "The input token count (1234567) exceeds the maximum number of tokens allowed (1048576)."


class Gemini(Fixture):
    tokens = 10
    error = None

    async def model(self, reader, writer):
        path, req = await self.read_request(reader)
        self.requests.append(req)
        contents = str(req["contents"])
        self.trace("model.in", [path, req["systemInstruction"], contents[:1500]])
        if self.error:
            self.trace("model.error", self.error)
            writer.write(
                b"HTTP/1.0 400 Bad Request\r\nContent-Type: application/json\r\n\r\n"
            )
            writer.write(
                packet(
                    {
                        "error": {
                            "code": 400,
                            "message": self.error,
                            "status": "INVALID_ARGUMENT",
                        }
                    }
                )
            )
            writer.close()
            return
        if "Wrap your response in <summary>" in contents:
            parts = [{"text": "<summary>NATIVE_MARK</summary>"}]
        elif self.case == "receipts":
            parts = (
                [call("same", 1), call("same", 2)]
                if not self.calls
                else [{"text": "DONE"}]
            )
        else:
            schema = next(
                tool["parametersJsonSchema"]
                for group in req["tools"]
                for tool in group["functionDeclarations"]
                if tool["name"] == "finish"
            )
            if "summary" in schema["properties"]:
                args = {"summary": "FLEET_MARK"}
            elif "calls" in schema["properties"]:
                args = {"text": f"ANSWER_{len(self.requests)}", "calls": []}
            else:
                args = {"text": "FRESH_MARK"}
            parts = [{"functionCall": {"name": "finish", "args": args}}]
        await self.respond(writer, [parts], self.tokens)


@contextmanager
def session(role="ROLE_ONE", mcp=False):
    with tempfile.TemporaryDirectory() as tmp:
        home = Path(tmp)
        setup(home, structured=not mcp, prompt=role)
        (home / "tmp").mkdir()
        yield home
    assert not home.exists()


def message(text, role="user"):
    return {"event": "user", "message": {"role": role, "content": text}}


async def cli(
    home, text, *, resume=None, schema=SCHEMA, agent="limited", override=None, raw=None
):
    env = {
        "PATH": "/usr/bin:/bin",
        "TMPDIR": str(home / "tmp"),
        "HOME": str(home),
        "AGY_CLI_DISABLE_AUTO_UPDATE": "true",
        "GEMINI_API_KEY": "offline_dummy",
        "GOOGLE_GEMINI_BASE_URL": "http://127.0.0.1:39192",
    }
    if override is not None:
        env["AGY_CLI_AUTO_COMPACT_OVERRIDE"] = override
    args = [
        "--no-server",
        "--agent",
        agent,
        "--output-format",
        "stream-json",
        "--print-timeout",
        "10s",
    ]
    if resume:
        args.extend(["--resume", resume])
    if schema:
        args.extend(["--json-schema", json.dumps(schema)])
    if text == "/compact" and schema is None:
        args.extend(["-p", text])
        data = b""
    else:
        args.extend(
            ["--disable-slash-commands", "--input-format", "stream-json", "-p", ""]
        )
        data = packet(raw or message(text))
    p = await asyncio.create_subprocess_exec(
        ROOT / "antigravity",
        *args,
        env=env,
        cwd=home / "work",
        stdin=-1,
        stdout=-1,
        stderr=-1,
    )
    try:
        out, err = await p.communicate(data)
    finally:
        if p.returncode is None:
            p.kill()
            await p.wait()
    events = [json.loads(line) for line in out.splitlines()]
    results = [e["result"] for e in events if e["event"] == "result"]
    assert len(results) <= 1
    result = results[0] if results else {}
    steps = [e["step_update"]["step_type"] for e in events if "step_update" in e]
    print(
        "cli",
        p.returncode,
        steps,
        result.get("status"),
        result.get("usage"),
        err.decode()[:300],
        flush=True,
    )
    return p.returncode, result, steps, err.decode()


async def turn(home, text, **kwargs):
    code, result, steps, _ = await cli(home, text, **kwargs)
    assert code == 0 and result["status"] == "SUCCESS", result
    if kwargs.get("resume"):
        assert result["conversation_id"] == kwargs["resume"]
    return result, steps


async def replay(g):
    with session() as home:
        code, result, _, err = await cli(
            home, "", raw={"event": "assistant", "message": {"content": "OLD"}}
        )
        assert code == 0 and not result and "ignoring unsupported" in err
        block = {"type": "tool_result", "tool_use_id": "one", "content": "RESULT"}
        code, result, _, _ = await cli(home, "", raw=message([block]))
        assert code and "not supported" in result["error"] and not g.requests
        for role in ("assistant", "tool"):
            await turn(home, "", raw=message("OLD", role))
            (content,) = g.requests[-1]["contents"]
            assert content["role"] == "user" and "OLD" in content["parts"][0]["text"]
        assert len(g.requests) == 2


async def resume(g):
    with session() as home:
        first, _ = await turn(home, "FIRST")
        sid = first["conversation_id"]
        agents = home / ".gemini/config/agents"
        other = (
            (agents / "limited.md")
            .read_text()
            .replace("limited", "other")
            .replace("ROLE_ONE", "ROLE_TWO")
        )
        (agents / "other.md").write_text(other)
        second, _ = await turn(home, "SECOND", resume=sid, agent="other")
        assert len(g.requests) == 2
        req = g.requests[-1]
        assert "ROLE_ONE" in str(req["systemInstruction"]) and "ROLE_TWO" not in str(
            req
        )
        assert "FIRST" in str(req) and "SECOND" in str(req)
        assert responses(req)[0]["name"] == "finish"
        assert second["usage"]["input_tokens"] == 20
        compacted, steps = await turn(home, "/compact", resume=sid, schema=None)
        assert "checkpoint" in steps and not compacted["response"]
        assert compacted.get("structured_output") == second["structured_output"]
        await turn(home, "THIRD", resume=sid)
        assert len(g.requests) == 4 and "NATIVE_MARK" in str(g.requests[-1])
        control, _ = await turn(home, "CONTROL", agent="other")
        assert control["conversation_id"] != sid and "ROLE_TWO" in str(
            g.requests[-1]["systemInstruction"]
        )
        assert "FIRST" not in str(g.requests[-1])
    with session("ROLE_TWO") as home:
        code, result, _, _ = await cli(home, "FOURTH", resume=sid)
        assert code and "not found" in result["error"] and len(g.requests) == 5
        fresh, _ = await turn(home, "FOURTH")
        assert fresh["conversation_id"] != sid and "ROLE_TWO" in str(
            g.requests[-1]["systemInstruction"]
        )
        assert "NATIVE_MARK" not in str(g.requests[-1]) and "FIRST" not in str(
            g.requests[-1]
        )


async def receipts(g):
    with session(mcp=True) as home:
        stop = {
            "type": "command",
            "command": 'echo \'{"terminationBehavior":"terminate"}\'',
        }
        hooks = home / ".gemini/config/hooks.json"
        hooks.write_text(json.dumps({"probe": {"PostInvocation": [stop]}}))
        task = asyncio.create_task(turn(home, "PROPOSE", schema=None))
        for i in (1, 2):
            await g.blocked.wait()
            g.release(f"RECEIPT_{i} proposal only")
        result, _ = await task
        assert len(g.requests) == 1
        hooks.unlink()
        await turn(
            home,
            "gem-2 RESULT_2; gem-1 RESULT_1",
            resume=result["conversation_id"],
            schema=None,
        )
        assert len(g.calls) == len(g.requests) == 2
        req = g.requests[-1]
        assert [(r["id"], r["response"]["output"]) for r in responses(req)] == [
            ("gem-1", "RECEIPT_1 proposal only"),
            ("gem-2", "RECEIPT_2 proposal only"),
        ]
        assert any(
            c["role"] == "user" and "RESULT_2" in str(c) for c in req["contents"]
        )


async def auto(g):
    for override, tokens, checkpoint in [
        (None, 850000, True),
        ("0", 850000, True),
        ("100%", 850000, False),
        ("100%", 995000, True),
    ]:
        print("auto", override, tokens, flush=True)
        with session() as home:
            start = len(g.requests)
            g.tokens = tokens
            first, _ = await turn(home, "FIRST", override=override)
            g.tokens = 10
            _, steps = await turn(
                home, "SECOND", resume=first["conversation_id"], override=override
            )
            assert ("checkpoint" in steps) == checkpoint
            assert ("NATIVE_MARK" in str(g.requests[-1])) == checkpoint
            assert len(g.requests) - start == (3 if checkpoint else 2)


async def budget(g):
    with session() as home:
        code, result, _, _ = await cli(home, "zero " * 20000, override="1%")
        assert (
            code
            and result["error"].endswith(
                "serializing trajectory: no messages fit within the context token budget"
            )
            and not g.requests
        )
        boundary = ("zero " * 27000)[: 128 * 1024 - 5] + "_END"
        await turn(home, boundary, override="100%")
        text = g.requests[-1]["contents"][0]["parts"][0]["text"]
        assert boundary in text and "<truncated" not in text
        result, steps = await turn(
            home, "BEGIN_" + "zero " * 60000 + "_END", override="100%"
        )
        text = g.requests[-1]["contents"][0]["parts"][0]["text"]
        print("budget", len(text), text[-60:])
        assert "<truncated" in text and "_END" not in text and "checkpoint" not in steps
        g.error = OVERFLOW
        code, failed, _, _ = await cli(home, "AGAIN", resume=result["conversation_id"])
        assert code == 0 and failed["structured_output"] == result["structured_output"]
        assert failed["status"] == "ERROR" and OVERFLOW in failed["error"]
        assert len(g.requests) == 3


async def fleet(g):
    p = await asyncio.create_subprocess_exec(
        ROOT / "agy-history", stdin=-1, stdout=-1, limit=1024 * 1024
    )
    jobs = []
    try:
        async for line in p.stdout:
            job = json.loads(line)
            field = job["field"]
            schema = {
                "type": "object",
                "required": [field],
                "additionalProperties": False,
                "properties": {field: {"type": "string"}},
            }
            g.error = OVERFLOW if len(jobs) in (1, 2) else None
            g.tokens = (
                24000 if field == "text" and job["system"].startswith("ROLE_C") else 10
            )
            with session(job["system"]) as home:
                code, result, steps, _ = await cli(
                    home, job["text"], schema=schema, override="100%"
                )
            jobs.append(job)
            assert len(g.requests) == len(jobs)
            req = g.requests[-1]
            assert job["system"] in req["systemInstruction"]["parts"][0]["text"]
            (content,) = req["contents"]
            assert (
                content["role"] == "user" and job["text"] in content["parts"][0]["text"]
            )
            assert "SECRET_MARK" not in str(req)
            p.stdin.write(
                packet(
                    {
                        "exit": code,
                        "result": result,
                        "checkpoint": "checkpoint" in steps,
                    }
                )
            )
        assert await p.wait() == 0
    finally:
        if p.returncode is None:
            p.kill()
            await p.wait()

    assert [(job["system"].splitlines()[0], job["field"]) for job in jobs] == [
        ("ROLE_A", "text"),
        ("ROLE_B", "text"),
        ("ROLE_B", "summary"),
        ("ROLE_B", "summary"),
        ("ROLE_C", "text"),
        ("ROLE_C", "summary"),
        ("ROLE_D", "summary"),
        ("ROLE_E", "summary"),
    ]
    for job in jobs:
        assert ("KEEP_IDS_MARK" in job["system"]) == (job["field"] == "summary")
    switch, overflow, compact, reduced, after, proactive, rebuilt, trimmed = [
        json.loads(job["text"])["history"] for job in jobs
    ]
    assert switch[0] == {"user": ["OLDEST_MARK"], "from": "client"}
    text, provider, a, b = switch[1]["assistant"]
    assert provider == {
        "provider_tool": "search",
        "id": "p",
        "content": "<PUBLIC_MARK>",
    }
    assert "<PUBLIC_MARK>" not in jobs[0]["text"]
    assert (
        text == {"text": "ASSISTANT_MARK"} and a["id"] == "a" and b == dict(a, id="b")
    )
    assert switch[2]["kind"] == "detach" and switch[2]["id"] == "a"
    assert (
        switch[3]["id"] == "b"
        and switch[3]["error"]
        and switch[3]["structured"] == {"code": 42}
    )
    assert switch[4]["from"] == {"call": "a"}
    assert (
        switch[5]["id"] == "a"
        and switch[5]["kind"] == "result"
        and switch[5]["content"] == ["LATE_MARK"]
    )
    assert (
        overflow
        == compact
        == rebuilt
        == [
            *switch,
            {"assistant": [{"text": "FRESH_MARK"}]},
            {"user": ["NEWEST_MARK"], "from": "client"},
        ]
    )
    assert reduced == compact[1:]
    assert after == [{"summary": "FLEET_MARK"}]
    assert proactive == [
        *after,
        {"assistant": [{"text": "FRESH_MARK"}]},
        {"user": ["FOLLOW_MARK"], "from": "client"},
    ]
    assert trimmed[:-1] == switch[:-1]
    tail = trimmed[-1]["content"][0]
    assert tail.startswith("[Earlier tool output omitted]") and tail.endswith(
        "LATE_MARK"
    )


CASES = {f.__name__: f for f in (replay, resume, receipts, auto, budget, fleet)}


async def main():
    if ROOT != Path("/run/probe"):
        sys.exit("Use run.sh /path/to/antigravity history")
    for name in sys.argv[1:] or CASES:
        print("===", name, flush=True)
        g = Gemini(name)
        model = await asyncio.start_server(g.model, "127.0.0.1", 39192)
        mcp = await asyncio.start_server(g.mcp, "127.0.0.1", 39193)
        async with model, mcp, asyncio.timeout(40):
            await CASES[name](g)
        print("PASS", name, flush=True)


asyncio.run(main())
