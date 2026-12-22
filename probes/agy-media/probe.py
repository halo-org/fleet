"""One disposable ACP session, only via run.sh."""

import base64
import hashlib
import json
import shutil
import socket
import subprocess
import sys
import threading
from collections import defaultdict
from http.server import BaseHTTPRequestHandler, HTTPServer
from pathlib import Path

HOME = Path("/home")
WORK = Path("/work")
INPUTS = Path("/inputs")
EVENTS = defaultdict(list)
AGENT = "/probe/antigravity"
MIME = {"mp4": "video/mp4", "m4a": "audio/mp4", "gif": "image/gif"}
PROFILE = """---
name: limited
description: Restricted attachment probe
mainAgent: true
subagent: false
excludeDefaultComponents: true
inheritCustomizations: false
inheritMcp: false
commandExecutionPolicy: "off"
tools: []
---
MEDIA_MARK
"""
SETTINGS = {
    "modelProvider": "gemini",
    "toolPermission": "strict",
    "allowNonWorkspaceAccess": False,
    "permissions": {
        "deny": [
            "command(*)",
            "read_file(*)",
            "write_file(*)",
            "read_url(*)",
            "execute_url(*)",
            "mcp(*)",
        ]
    },
}


def text(value):
    return {"type": "text", "text": value}


def inline(kind, mime, data):
    return {"type": kind, "mimeType": mime, "data": base64.b64encode(data).decode()}


def staged_path(case):
    mode, ext = case.split("-")
    directory = WORK if mode in ("local", "read", "deny", "keep") else Path("/attachment")
    return directory / ("test." + ext)


def prompt(case):
    if case == "mixed":
        return [
            text("START"),
            attachment("blob-mp4"),
            text("VIDEO"),
            attachment("audio-m4a"),
            text("AUDIO"),
            attachment("image-gif"),
            text("IMAGE"),
        ]
    if case == "only":
        return [attachment("blob-mp4")]
    if case == "samples":
        return [
            text("Frames 1 and 2: 0 and 0.5 seconds. Separate audio sample."),
            inline("image", "image/jpeg", (INPUTS / "frame1.jpg").read_bytes()),
            inline("image", "image/jpeg", (INPUTS / "frame2.jpg").read_bytes()),
            inline("audio", "audio/wav", (INPUTS / "clip.wav").read_bytes()),
        ]
    mode, ext = case.split("-")
    path = staged_path(case)
    if mode in ("file", "local", "t3", "read", "deny", "keep", "fetch"):
        data = (INPUTS / path.name).read_bytes()
        path.write_bytes(data)
        path.chmod(0o400)
        trace("staged", [str(path), fingerprint(data)])
    if mode == "deny":
        other = WORK / "other.mp4"
        other.write_bytes(data)
        other.chmod(0o400)
        trace("staged", [str(other), fingerprint(other.read_bytes())])
    if mode in ("t3", "fetch"):
        kind = "image" if ext == "gif" else "file"
        blocks = [text(f'Inspect.\n\n[Attached {kind} "{path.name}" is saved at: {path}]')]
        if ext == "m4a":
            blocks.append(attachment("audio-m4a"))
        return blocks
    return [text("BEFORE"), attachment(case), text("AFTER")]


def attachment(case):
    mode, ext = case.split("-")
    mime = MIME[ext]
    path = staged_path(case)
    data = (INPUTS / path.name).read_bytes()
    uri = "fleet://blob/42"
    if mode in ("blob", "named", "untyped", "octet", "empty", "broken"):
        if mode == "named":
            uri = path.as_uri()
        resource = {"uri": uri, "mimeType": mime, "blob": base64.b64encode(data).decode()}
        if mode == "untyped":
            del resource["mimeType"]
        if mode == "octet":
            resource["mimeType"] = "application/octet-stream"
        if mode == "empty":
            resource["blob"] = ""
        if mode == "broken":
            resource["blob"] = "!!!"
        return {"type": "resource", "resource": resource}
    if mode in ("link", "file", "local", "missing", "read", "deny", "keep"):
        return {
            "type": "resource_link",
            "name": path.name,
            "uri": uri if mode == "link" else path.as_uri(),
            "mimeType": mime,
            "size": len(data),
        }
    assert mode in ("image", "audio", "video")
    return inline(mode, mime, data)


def summarize(value):
    if isinstance(value, list):
        return [summarize(item) for item in value]
    if isinstance(value, dict):
        return {
            k: fingerprint(base64.b64decode(v, validate=True))
            if k in ("data", "blob") and isinstance(v, str) and v != "!!!"
            else summarize(v)
            for k, v in value.items()
        }
    return value


def fingerprint(raw):
    return {"bytes": len(raw), "sha256": hashlib.sha256(raw).hexdigest()}


def trace(key, value):
    event = summarize(value)
    EVENTS[key].append(event)
    print(json.dumps([sys.argv[1], key, event]) + "\n", end="")


class Peer(HTTPServer):
    def handle_error(self, request, client_address):
        trace("unexpected", repr(sys.exception()))
        super().handle_error(request, client_address)


class Gemini(BaseHTTPRequestHandler):
    def log_error(self, fmt, *args):
        trace("unexpected", [self.requestline, fmt % args])

    def do_POST(self):
        assert self.headers["X-Goog-Api-Key"] == "offline_dummy"
        assert self.path in (
            "/v1beta/models/gemini-3.1-pro-preview:streamGenerateContent?alt=sse",
            "/v1beta/models/gemini-3.1-flash-lite:streamGenerateContent?alt=sse",
        ), self.path
        req = json.loads(self.rfile.read(int(self.headers["Content-Length"])))
        title = "/gemini-3.1-flash-lite:" in self.path and not req.get("tools")
        if not title:
            assert "MEDIA_MARK" in str(req["systemInstruction"])
            names = [f["name"] for t in req["tools"] for f in t["functionDeclarations"]]
            trace("tools", names)
            assert set(names) == (
                {"manage_task", "read_file"} if self.server.read else {"manage_task"}
            ), names
        trace("title" if title else "main", [self.path, req["contents"]])
        part = {"text": "TITLE" if title else "ANSWER"}
        if not title and self.server.action:
            part = {
                "functionCall": {
                    "name": "read_file",
                    "id": "call-1",
                    "args": {"Path": self.server.action},
                }
            }
            trace("call", part)
            self.server.action = None
        response = {
            "candidates": [
                {"content": {"role": "model", "parts": [part]}, "finishReason": "STOP"}
            ]
        }
        self.send_response(200)
        self.send_header("Content-Type", "text/event-stream")
        self.end_headers()
        self.wfile.write(b"data: " + json.dumps(response).encode() + b"\n\n")

    def log_message(self, *args):
        pass


def turn(port, blocks, sid=None, permitted=None):
    env = {
        "HOME": str(HOME),
        "PATH": "/usr/bin:/bin",
        "AGY_CLI_DISABLE_AUTO_UPDATE": "true",
        "AGY_CLI_MODEL_API_MAX_RETRIES": "0",
        "GEMINI_API_KEY": "offline_dummy",
        "GOOGLE_GEMINI_BASE_URL": f"http://127.0.0.1:{port}",
    }
    with subprocess.Popen(
        [AGENT, "acp", "--agent", "limited", "--disable-telemetry"],
        env=env,
        cwd=WORK,
        stdin=subprocess.PIPE,
        stdout=subprocess.PIPE,
        text=True,
    ) as proc:

        def send(**msg):
            print(json.dumps({"jsonrpc": "2.0", **msg}), file=proc.stdin, flush=True)

        def rpc(key, method, **params):
            nonlocal permitted
            send(id=key, method=method, params=params)
            for line in proc.stdout:
                msg = json.loads(line)
                if msg.get("method") == "session/update":
                    update = msg["params"]["update"]
                    kind = update["sessionUpdate"]
                    if kind == "user_message_chunk":
                        trace("user", update["content"])
                    elif kind == "agent_message_chunk":
                        trace("agent", update["content"])
                    elif kind not in (
                        "session_info_update",
                        "current_mode_update",
                        "usage_update",
                        "available_commands_update",
                        "config_option_update",
                        "tool_call",
                        "tool_call_update",
                    ):
                        trace("other", update)
                    continue
                if msg.get("method") == "session/request_permission":
                    call = msg["params"]["toolCall"]
                    assert (
                        permitted
                        and call["name"] == "read_file"
                        and call["args"] == {"Path": permitted}
                    ), msg
                    assert call["rawInput"] == call["args"] and call["toolCallId"] == "call-1"
                    (option,) = [
                        o for o in msg["params"]["options"] if o["kind"] == "allow_once"
                    ]
                    trace("permission", [call, option])
                    permitted = None
                    send(
                        id=msg["id"],
                        result={
                            "outcome": {"outcome": "selected", "optionId": option["optionId"]}
                        },
                    )
                    continue
                assert "method" not in msg and msg["id"] == key, msg
                return msg
            raise EOFError(method)

        init = rpc(1, "initialize", protocolVersion=1, clientCapabilities={})["result"]
        assert init["agentInfo"]["version"] == "1.6.1"
        trace("capabilities", init["agentCapabilities"]["promptCapabilities"])
        params = {"cwd": str(WORK), "mcpServers": []}
        if sid:
            params["sessionId"] = sid
        session = rpc(2, "session/load" if sid else "session/new", **params)["result"]
        assert sid is None or sid == session["sessionId"]
        sid = session["sessionId"]
        trace("prompt", blocks)
        trace("reply", rpc(3, "session/prompt", sessionId=sid, prompt=blocks))
        proc.stdin.close()
        for line in proc.stdout:
            trace("trailing", json.loads(line))
        assert proc.wait() == 0
        return sid


def guard(path):
    call = json.load(sys.stdin)["toolCall"]
    allow = call["name"] == "read_file" and call["args"] == {"Path": path}
    Path("/guard").write_text(json.dumps([call, allow]))
    print(json.dumps({} if allow else {"decision": "deny", "reason": "Not the staged file"}))


def media(request):
    path, contents = request
    parts = [p for message in contents for p in message["parts"]]
    nested = [p for part in parts for p in part.get("functionResponse", {}).get("parts", [])]
    assert "fileData" not in str(contents), path
    return [p["inlineData"] for p in parts + nested if "inlineData" in p]


def check(case):
    assert not EVENTS["unexpected"]
    mode, _, ext = case.partition("-")
    first, restart = EVENTS["reply"]
    main = list(map(media, EVENTS["main"]))
    titles = list(map(media, EVENTS["title"]))
    assert restart["result"]["stopReason"] == "end_turn"
    assert "RESTART" in str(EVENTS["main"][-1])
    assert all(block["type"] in ("text", "resource_link") for block in EVENTS["user"])
    if mode == "broken":
        assert first["error"]["code"] == -32602 and main == titles == [[]]
        assert "RESTART" in str(EVENTS["title"])
    else:
        assert first["result"]["stopReason"] == "end_turn"
        assert EVENTS["agent"] == [text("ANSWER")] * 3
        direct = []
        for block in EVENTS["prompt"][0]:
            if block["type"] in ("image", "audio"):
                direct.append({"mimeType": block["mimeType"], "data": block["data"]})
            if block["type"] == "resource" and mode in ("blob", "named", "mixed", "only"):
                r = block["resource"]
                direct.append({"mimeType": r["mimeType"], "data": r["blob"]})
        assert titles == (
            [] if mode == "only" else [[d for d in direct if d["mimeType"] != "video/mp4"]]
        )
        if mode in ("read", "fetch", "keep", "deny"):
            allowed = mode != "deny"
            assert EVENTS["guard"][0][1] == allowed
            assert len(EVENTS["permission"]) == int(allowed)
            if not allowed:
                assert "denied by pre-tool hook" in str(EVENTS["main"][1])
            mime = "audio/m4a" if ext == "m4a" else MIME[ext]
            result = [{"mimeType": mime, "data": EVENTS["staged"][0][1]}] if allowed else []
            assert main == [[], result, result if mode == "keep" else []]
            if mode in ("read", "fetch"):
                assert "could not be loaded and was omitted" in str(EVENTS["main"][-1])
        else:
            assert main == [direct, direct]
        if mode == "link":
            mention = f"Resource link: test.{ext} (fleet://blob/42)"
            assert mention in str(EVENTS["user"])
            assert all(mention in str(req) for req in EVENTS["title"] + EVENTS["main"])
        if mode in ("local", "file", "missing"):
            mention = f"@[{staged_path(case)}]"
            assert all(mention in str(req) for req in EVENTS["title"] + EVENTS["main"])
    trace("pass", {"title": titles, "main": main})


def run(case):
    assert socket.if_nameindex() == [(1, "lo")]
    agents = HOME / ".gemini/config/agents"
    agents.mkdir(parents=True)
    profile = PROFILE
    blocks = prompt(case)
    read = case.startswith(("read-", "deny-", "keep-", "fetch-"))
    if read:
        path = str(staged_path(case))
        profile = profile.replace("tools: []", "tools: [read_file]\nhooks: [guard.json]")
        hook = {
            "type": "command",
            "command": f"/usr/bin/python3 -IB /probe/probe.py guard {path}",
        }
        hooks = {"media": {"PreToolUse": [{"matcher": "*", "hooks": [hook]}]}}
        (agents / "guard.json").write_text(json.dumps(hooks))
        SETTINGS["permissions"]["deny"].remove("read_file(*)")

    (agents / "limited.md").write_text(profile)
    cli = HOME / ".gemini/antigravity-cli"
    cli.mkdir()
    (cli / "settings.json").write_text(json.dumps(SETTINGS))
    shutil.rmtree(INPUTS)
    with Peer(("127.0.0.1", 0), Gemini) as server:
        server.read = read
        server.action = path if read else None
        if case.startswith("deny-"):
            server.action = "/work/other.mp4"
        threading.Thread(target=server.serve_forever, daemon=True).start()
        sid = turn(server.server_port, blocks, permitted=path if read else None)
        for upload in sorted(cli.glob("brain/*/.user_uploaded/*")):
            if upload.is_file():
                trace("upload", [str(upload), fingerprint(upload.read_bytes())])
        if read:
            trace("guard", json.loads(Path("/guard").read_text()))
        shutil.rmtree("/attachment")
        if not case.startswith("keep-"):
            shutil.rmtree(WORK)
            WORK.mkdir()
        trace("load", sid)
        turn(server.server_port, [text("RESTART")], sid)
        server.shutdown()
    check(case)


if __name__ == "__main__":
    if sys.argv[1] == "guard":
        guard(sys.argv[2])
    else:
        run(sys.argv[1])
