"""Offline native harness double. Owns the loop and talks JSON-RPC over pipes."""

import json
from pathlib import Path
import sys
import time


def send(method, params, **fields):
    print(json.dumps(dict(jsonrpc="2.0", method=method, params=params, **fields)), flush=True)


def request(rpc_id, method, params):
    send(method, params, id=rpc_id)
    frame = json.loads(input())
    assert frame["id"] == rpc_id and frame["jsonrpc"] == "2.0"
    return frame


def text(value):
    send("notifications/fleet/text", {"text": value})


start = json.loads(input())
assert start["system"] == "Work locally."
history = start["history"]
mode = next(item["user"][0]["text"] for item in reversed(history) if "user" in item)
version = "2025-06-18"
init = request(0, "initialize", {
    "protocolVersion": version,
    "clientInfo": {"name": "offline", "version": "0"},
    "capabilities": {},
})
assert init["result"]["protocolVersion"] == version
send("notifications/initialized", {})
tools = request(1, "tools/list", {})["result"]["tools"]
by_key = {tuple(tool["_meta"]["fleet/key"]): tool for tool in tools}
assert ("secret",) not in by_key
assert by_key["files", "write"]["inputSchema"]["required"] == ["path"]


def call(rpc_id, key, **arguments):
    name = by_key[key]["name"]
    return request(rpc_id, "tools/call", {"name": name, "arguments": arguments})["result"]


if mode == "work":
    assert len(history) == 1
    denied = request(2, "tools/call", {"name": "secret", "arguments": {}})
    assert denied["error"]["code"] == -32602
    text("Writing")
    saved = call("write", ("files", "write"), path="note", content="hello")
    assert not saved["isError"] and Path("note").read_text() == "hello"
    short = call(3, ("limited",), path="note")
    assert short["isError"] and "limit" in short["content"][0]["text"]
    read = call(4, ("files", "read"), path="note")
    text(read["content"][0]["text"])
elif mode == "follow":
    assert history[-2] == {"end": "completed"}
    assert history[-3]["assistant"] == [{"text": "hello"}]
    assert len([item for item in history if "result" in item]) == 3
    text("remembered")
elif mode == "crash":
    if "result" not in history[-1]:
        saved = call(2, ("files", "write"), path="note", content="once")
        assert not saved["isError"]
        text("uncommitted")
        send("notifications/fleet/complete", {})
        sys.exit(17)
    assert history[-1]["result"] == history[-2]["assistant"][0]["id"]
    assert not history[-1]["output"]["isError"]
    text("recovered")
elif mode == "switch":
    assert history[1]["provider"] == "previous"
    assert history[1]["assistant"][0] == {"text": "writing"}
    assert "opaque" not in str(history)
    assert history[2]["result"] == history[1]["assistant"][1]["id"]
    assert history[2]["output"]["isError"]
    read = call(2, ("files", "read"), path="note")
    text(read["content"][0]["text"])
elif mode == "interrupt":
    Path("waiting").touch()
    time.sleep(60)
elif mode == "malformed":
    print("not JSON", flush=True)
    sys.exit(0)
else:
    raise AssertionError(mode)

send("notifications/fleet/complete", {})
