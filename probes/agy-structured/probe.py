"""One structured answer, not one inference. All proposals and results are fixtures."""

import asyncio
import errno
import json
import sys
import uuid
from pathlib import Path

sys.path[:0] = ["/", "/deps"]
from jsonschema import Draft202012Validator
from lab import encode, function, run, trace

LISTINGS = json.loads(Path("/catalog.json").read_text())


def direct(alias, provider, name):
    return {"key": [alias], **LISTINGS[provider]["tools"][name]}


def toolkit(alias, provider):
    listing = LISTINGS[provider]
    return [
        {"key": [alias, member], **listing["tools"][name]}
        for member, name in listing["toolkits"]["default"].items()
    ]


READ = direct("read", "tools", "read")
ASYNC = direct("delegate", "agents", "oneshot_agent_async")
CODE = direct("execute", "codemode", "execute")
TOOLS = [
    READ,
    ASYNC,
    CODE,
    *toolkit("roles", "roles"),
    *toolkit("files", "tools"),
    *toolkit("other", "tools"),
]
START = [{"user": "START_MARK"}]


def closed(**properties):
    return {
        "type": "object",
        "properties": properties,
        "required": list(properties),
        "additionalProperties": False,
    }


KEY = {"type": "array", "items": {"type": "string"}, "minItems": 1, "maxItems": 2}


def envelope(items):
    return closed(text={"type": "string"}, calls={"type": "array", "items": items})


FIXED = envelope(closed(key=KEY, input={"type": "object"}))


def typed(tools):
    variants = []
    for tool in tools:
        variant = closed(key=dict(KEY, enum=[tool["key"]]), input=tool["input_schema"])
        variant["description"] = tool["description"]
        variants.append(variant)
    return envelope({"anyOf": variants})


def safe_numbers(value):
    if isinstance(value, dict):
        return all(map(safe_numbers, value.values()))
    if isinstance(value, list):
        return all(map(safe_numbers, value))
    return not isinstance(value, (int, float)) or abs(value) < 2**53


def decode(exit_code, events, tools):
    """Conservative example acceptance gate, with no access to the mock server."""
    if (
        exit_code
        or not events
        or [e["event"] for e in events].count("result") != 1
        or events[-1]["event"] != "result"
    ):
        raise ValueError("incomplete print job")
    result = events[-1]["result"]
    if result["status"] != "SUCCESS" or "structured_output" not in result:
        raise ValueError("missing structured result")
    steps = [e["step_update"] for e in events if e["event"] == "step_update"]
    if any(
        s["step_type"] not in {"user_input", "agent_response", "finish"} for s in steps
    ):
        raise ValueError("native tool step")
    finishes = {
        s["step_index"]: s["state"] for s in steps if s["step_type"] == "finish"
    }
    if list(finishes.values()) != ["DONE"]:
        raise ValueError("ambiguous finish")
    value = result["structured_output"]
    if not Draft202012Validator(FIXED).is_valid(value):
        raise ValueError("bad envelope")
    if not safe_numbers(value):
        raise ValueError("unsafe number")
    catalog = {tuple(t["key"]): t for t in tools}
    if len(catalog) != len(tools):
        raise ValueError("duplicate definition")
    calls = []
    for proposal in value["calls"]:
        tool = catalog.get(tuple(proposal["key"]))
        if tool is None:
            raise ValueError("unknown key")
        if not Draft202012Validator(tool["input_schema"]).is_valid(proposal["input"]):
            raise ValueError("bad tool input")
        calls.append(dict(proposal, id=uuid.uuid4().hex, is_async=tool["is_async"]))
    return {"text": value["text"], "calls": calls}


def call(*key, **data):
    return {"key": list(key), "input": data}


def answer(text, *calls):
    return {"text": text, "calls": list(calls)}


def finish(value):
    return function("finish", value)


DONE = answer("DONE_MARK")
READ_A = call("read", path="a")
ROLE = call(
    "roles",
    "write_role",
    role={
        "name": "reviewer",
        "model": {"name": "probe:model", "config": {"flags": [True, None, 3.5]}},
        "tools": {
            "code": {"name": "js:execute"},
            "inspect": {"name": "fs:read", "hidden": True},
        },
        "toolkits": {
            "files": {"name": "fs:default", "config": {"nested": {"value": False}}}
        },
        "parameters": {
            "depth": {
                "target": {
                    "type": "toolkit",
                    "toolkit": "files",
                    "path": ["nested", "depth"],
                },
                "extensions": {"fleet.schema": {"type": "integer", "minimum": 0}},
            }
        },
    },
)
SCRIPT = call(
    "execute",
    code='return await Promise.all([tools.files.read({path:"a"}),\n tools.files.edit({path:"b", edits:[{old:"x",new:"λ"}]})]);',
    task="script",
    background_after_ms=0,
)
DELEGATE = call(
    "delegate",
    role="reviewer",
    task="background",
    prompt="Look",
    parameters={"depth": 2},
)
BATCH = answer(
    "Inspecting λ",
    READ_A,
    READ_A,
    call("files", "read", path="a"),
    call("other", "read", path="a"),
    ROLE,
    SCRIPT,
    DELEGATE,
)


async def check(
    name, tools, replies, *, history=START, variant="fixed", reject=None, expected=...
):
    trace("case", name)
    if variant == "fixed":
        schema = FIXED
        prompt = encode({"tools": tools, "history": history})
    elif variant == "description":
        schema = dict(FIXED, description="Fleet tool definitions: " + encode(tools))
        prompt = encode({"history": history})
    else:
        schema = typed(tools)
        catalog = [{"key": t["key"], "is_async": t["is_async"]} for t in tools]
        prompt = encode({"tools": catalog, "history": history})
    requests, events, status = await run(
        schema, prompt, replies, inline=variant in ("fixed", "typed")
    )
    assert status == 0 and requests and events[-1]["event"] == "result"
    first = requests[0]
    decl = {
        t["name"]: t["parametersJsonSchema"]
        for group in first["tools"]
        for t in group["functionDeclarations"]
    }
    assert set(decl) == {"finish", "manage_task"} and decl["finish"] == schema
    assert (
        "Return one answer via finish" in first["systemInstruction"]["parts"][0]["text"]
    )
    assert len(first["contents"]) == 1 and first["contents"][0]["role"] == "user"
    user = first["contents"][0]["parts"][0]["text"]
    if name.startswith("cut-"):
        assert user.startswith("<USER_REQUEST>\n" + prompt[:191985] + "\n<truncated ")
        assert "TAIL_MARK" not in user
        trace("truncation", user[-45:])
    else:
        assert prompt in user
    result = events[-1]["result"]
    assert result["status"] == "SUCCESS"
    assert len(requests) == len(replies)
    units = sum(range(1, len(requests) + 1))
    assert result["usage"]["input_tokens"] == 10 * units
    assert result["usage"]["output_tokens"] == 3 * units
    assert result["usage"]["total_tokens"] == 13 * units
    assert events[0]["init"]["json_schema"] == result["json_schema"] == schema
    steps = [e["step_update"] for e in events if "step_update" in e]
    ends = [
        s["state"]
        for s in steps
        if s["step_type"] == "finish" and s["state"] != "ACTIVE"
    ]
    if name == "trailing-task":
        done = [s for s in steps if s["state"] == "DONE"]
        assert (
            done[-2]["step_type"] == "finish" and done[-1]["tool_name"] == "manage_task"
        )
        assert "No background tasks" in done[-1]["tool_info"]["output"]
    if name == "double":
        assert ends == ["DONE", "DONE"]
    elif reject == "ambiguous finish":
        assert ends == ["ERROR"] * (len(requests) - 1) + ["DONE"]
        assert result["num_turns"] == 1
    if name == "preamble":
        assert "NOT_ANSWER" in result["response"]
    assert events[0]["conversation_id"] == result["conversation_id"]
    if expected is ...:
        expected = replies[-1][-1]["functionCall"]["args"]
    actual = json.dumps(result.get("structured_output"), sort_keys=True)
    assert actual == json.dumps(expected, sort_keys=True), actual[:500]
    try:
        accepted = decode(status, events, tools)
    except ValueError as e:
        assert reject == str(e), e
        accepted = None
    else:
        assert not reject
        assert accepted["text"] == expected["text"]
        assert [
            {"key": c["key"], "input": c["input"]} for c in accepted["calls"]
        ] == expected["calls"]
        trace("accepted", accepted)
    trace("pass", [name, len(tools), len(requests), reject or "accept"])
    return accepted, requests


async def history():
    output, _ = await check("batch", TOOLS, [[finish(BATCH)]])
    calls = output["calls"]
    assert len({c["id"] for c in calls}) == len(calls)
    assert [c["is_async"] for c in calls] == [False] * 6 + [True]
    ids = [c["id"] for c in calls]
    history = [
        *START,
        {"assistant": output},
        {"detached": ids[5], "text": "SCRIPT_RUNNING"},
    ]
    for n in reversed(range(5)):
        history.append({"result": ids[n], "text": f"SYNC_{n}", "is_error": n == 4})
    history.append({"user": "STEER_MARK"})
    follow = answer("", dict(DELEGATE, input=dict(DELEGATE["input"], task="second")))
    bg, _ = await check("async-only", [ASYNC], [[finish(follow)]], history=history)
    assert bg["calls"][0]["is_async"] and bg["calls"][0]["id"] not in ids
    history.extend(
        [
            {"assistant": bg},
            {"user": "NEXT_MARK"},
            {"result": ids[6], "text": "LATE_ASYNC"},
            {"result": ids[5], "text": "LATE_SCRIPT"},
        ]
    )
    sync = direct("delegate", "agents", "oneshot_agent")
    new_call = call("delegate", role="reviewer", prompt="Follow up")
    changed, _ = await check(
        "rebound", [sync], [[finish(answer("", new_call))]], history=history
    )
    assert not changed["calls"][0]["is_async"]
    history.extend(
        [
            {"assistant": changed},
            {"result": changed["calls"][0]["id"], "text": "FOLLOW_UP"},
        ]
    )
    await check("late", [], [[finish(DONE)]], history=history)


async def shapes():
    await check("typed", TOOLS, [[finish(BATCH)]], variant="typed")
    keys = [
        direct(name, "tools", "read")
        for name in ["files__read", "finish", "manage_task", "a.b", "a_b"]
    ] + toolkit("files", "tools")
    collision = answer(
        "",
        *[
            call(*t["key"], path="a")
            for t in keys
            if t["key"][-1] not in ("edit", "write", "bash")
        ],
    )
    await check("collision", keys, [[finish(collision)]])
    await check(
        "duplicate",
        [READ, READ],
        [[finish(answer("", READ_A))]],
        reject="duplicate definition",
    )
    huge = [t for i in range(128) for t in toolkit(f"kit{i}", "tools")]
    large = answer("", call("kit127", "read", path="a"))
    try:
        await run(typed(huge), "limit", [[finish(large)]], inline=True)
    except OSError as e:
        assert e.errno == errno.E2BIG
        trace("pass", ["inline", "E2BIG"])
    else:
        raise AssertionError("expected argument limit")
    await check("file", huge, [[finish(large)]], variant="file")
    await check("description", huge, [[finish(large)]], variant="description")
    await check("cut-catalog", huge, [[finish(large)]], history=[{"user": "TAIL_MARK"}])
    await check(
        "long", [], [[finish(DONE)]], history=[{"user": "a" * 190000 + "TAIL_MARK"}]
    )
    await check(
        "cut-history",
        [],
        [[finish(DONE)]],
        history=[{"user": "a" * 193000 + "TAIL_MARK"}],
    )


async def invalid():
    nested = call(
        "roles",
        "write_role",
        role={
            "model": {"name": "foo:bar"},
            "name": "agent",
            "tools": {"x": {"name": 7}},
        },
    )
    invalid = answer("", READ_A, nested)
    for name, bad, reason in [
        ("wrong-input", invalid, "bad tool input"),
        ("unknown", answer("", call("files__read", path="a")), "unknown key"),
        ("stale", answer("", DELEGATE), "unknown key"),
        ("no-tools", answer("", READ_A), "unknown key"),
    ]:
        tools = (
            []
            if name == "no-tools"
            else [READ, *toolkit("roles", "roles"), *toolkit("files", "tools")]
        )
        await check(name, tools, [[finish(bad)]], reject=reason)
    for name, bad, variant in [
        ("typed-invalid", invalid, "typed"),
        ("typed-unknown", answer("", call("missing", path="a")), "typed"),
        ("spoof", answer("", dict(READ_A, id="forged", is_async=True)), "fixed"),
        ("bad-envelope", {"text": 4, "extra": True}, "fixed"),
    ]:
        _, reqs = await check(
            name,
            TOOLS,
            [[finish(bad)], [finish(DONE)]],
            variant=variant,
            reject="ambiguous finish",
        )
        assert "invalid arguments" in encode(reqs[1]["contents"][-1])
    await check(
        "repeat-invalid",
        [],
        [[finish({})]] * 8 + [[finish(DONE)]],
        reject="ambiguous finish",
    )
    await check(
        "no-finish",
        [],
        [[{"text": encode(DONE)}]] * 4,
        expected=None,
        reject="missing structured result",
    )
    await check(
        "double", [], [[finish(answer("A")), finish(DONE)]], reject="ambiguous finish"
    )
    await check("preamble", [], [[{"text": "NOT_ANSWER"}, finish(DONE)]])


async def native():
    cmd = function(
        "run_command",
        {
            "CommandLine": "printf EXECUTED > '$WORK/shell'",
            "toolSummary": "Test command",
            "WaitMsBeforeAsync": 1000,
        },
    )
    write = function("write_file", {"Path": "$WORK/output", "Content": "EXECUTED"})
    read = function("read_file", {"Path": "$WORK/canary"})
    mcp = function(
        "call_mcp_tool", {"ServerName": "fake", "ToolName": "test", "Arguments": {}}
    )
    task = function("manage_task", {"Action": "list"})
    for part in [
        cmd,
        write,
        read,
        function("view_file", {"AbsolutePath": "$WORK/canary"}),
        function(
            "write_to_file", {"TargetFile": "$WORK/output", "CodeContent": "EXECUTED"}
        ),
        mcp,
        task,
    ]:
        name = part["functionCall"]["name"]
        _, reqs = await check(
            name, [], [[part], [finish(DONE)]], reject="native tool step"
        )
        response = reqs[1]["contents"][-1]["parts"][0]["functionResponse"]
        assert response["name"] == name
        if part == task:
            assert "No background tasks" in response["response"]["output"]
        else:
            assert "unknown tool" in response["response"]["error"]
    await check("mixed", [], [[cmd, finish(DONE)]], reject="native tool step")
    await check(
        "trailing-task",
        [],
        [[finish(DONE), task]],
        reject="native tool step",
        expected=DONE,
    )
    await check(
        "trailing",
        [],
        [[finish(DONE), write]],
        reject="native tool step",
        expected=DONE,
    )


async def precision():
    v = answer(
        "",
        call(
            "delegate",
            role="x",
            prompt="x",
            task="x",
            parameters={"n": 9007199254740993},
        ),
    )
    rounded = json.loads(encode(v).replace("9007199254740993", "9007199254740992"))
    await check(
        "big-int", [ASYNC], [[finish(v)]], expected=rounded, reject="unsafe number"
    )
    as_text = answer(
        "",
        call(
            "delegate",
            role="x",
            prompt="x",
            task="x",
            parameters={"n": "9007199254740993"},
        ),
    )
    await check("string-id", [ASYNC], [[finish(as_text)]])


async def main():
    tests = {
        "history": history,
        "shapes": shapes,
        "invalid": invalid,
        "native": native,
        "precision": precision,
    }
    for name in sys.argv[1:] or tests:
        await tests[name]()


asyncio.run(main())
