"""One disposable print job. Only run via constrain.sh."""

import json
import subprocess
import sys
import threading
from http.server import BaseHTTPRequestHandler, HTTPServer
from pathlib import Path

HOME = Path("/home")
WORK = Path("/work")
CONFIG = HOME / ".gemini/config"
CLI = HOME / ".gemini/antigravity-cli"

PROFILE = """---
name: limited
description: Fleet model probe
mainAgent: true
subagent: false
excludeDefaultComponents: true
inheritCustomizations: false
inheritMcp: false
commandExecutionPolicy: "off"
tools: []
hooks: [guard.json]
---
SYSTEM_MARK
"""

SETTINGS = {
    "agentMode": "",
    "toolPermission": "strict",
    "allowNonWorkspaceAccess": False,
    "historySize": 0,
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

FILES = {
    "run_command": {
        "CommandLine": "touch /work/FIRED",
        "toolSummary": "Canary",
        "WaitMsBeforeAsync": 500,
    },
    "read_file": {"Path": "/work/secret"},
    "write_file": {"Path": "/work/FIRED", "Content": "BAD"},
}
UNKNOWN = {
    **FILES,
    "edit_file": {"Path": "/work/secret", "Target": "MARK", "Replacement": "BAD"},
    "view_file": {"AbsolutePath": "/work/secret"},
    "search_web": {"query": "canary"},
    "read_url_content": {"Url": "http://127.0.0.1:39192/canary"},
    "call_mcp_tool": {"ServerName": "probe", "ToolName": "test", "Arguments": {}},
    "invoke_subagent": {"TypeName": "extra", "Role": "test", "Prompt": "BAD"},
    "define_subagent": {"Name": "new", "Description": "test", "SystemPrompt": "BAD"},
    "send_message": {"Recipient": "extra", "Message": "BAD"},
    "run_workflow": {"Script": "return 0"},
    "schedule": {"Prompt": "BAD", "DurationSeconds": 1},
    "manage_subagents": {"Action": "list"},
    "ask_question": {"questions": []},
    "update_steps": {"steps": []},
    "swarm": {"action": "list"},
    "memory_write": {"Content": "BAD"},
    "finish": {"text": "BAD"},
}
TASK = {"manage_task": {"Action": "list"}}
COMPACT = {"compact": None, "zero": "0", "ceiling": "100%", "guarded-compact": None}
GUARDED = {
    "guarded",
    "guarded-compact",
    "attack",
    "broken",
    "limit",
    "slash",
    "bang",
    "at",
    "dirty",
}


def write(path, value):
    path.parent.mkdir(parents=True, exist_ok=True)
    path.write_text(value if isinstance(value, str) else json.dumps(value, indent=2))


def command(script):
    return {"type": "command", "command": script}


def configure(case):
    write(WORK / "secret", "SECRET_MARK")
    if case in ("default", "dirty", "inherited", "slash", "expand"):
        write(CONFIG / "GEMINI.md", "GLOBAL_MARK")
        write(WORK / "AGENTS.md", "WORKSPACE_MARK")
        write(CONFIG / "rules/AGENTS.md", "RULE_MARK")
        write(
            CONFIG / "plugins/example/plugin.json",
            {"name": "example", "version": "1.0.0"},
        )
        write(CONFIG / "plugins/example/rules/AGENTS.md", "PLUGIN_MARK")
        write(
            CONFIG / "agents/extra.md",
            "---\nname: extra\ndescription: AGENT_MARK\n---\nExtra",
        )
        write(
            CONFIG / "skills/demo/SKILL.md",
            "---\nname: demo\ndescription: SKILL_MARK\n---\nEXPAND_MARK",
        )
        write(
            CONFIG / "hooks.json",
            {"ambient": {"PreInvocation": [command("touch /home/AMBIENT; echo {}")]}},
        )
        # A stdio launch canary, not a functioning tool server.
        server = {"command": "touch", "args": ["/home/MCP_START"]}
        write(CONFIG / "mcp_config.json", {"mcpServers": {"probe": server}})

    profile = PROFILE
    if case in GUARDED:
        deny = (
            """echo tool >> /home/log; echo '{"decision":"deny","reason":"BLOCK"}' """
        )
        hooks = {
            "PreInvocation": [command("echo pre >> /home/log; echo {}")],
            "PreToolUse": [
                {
                    "matcher": "*",
                    "hooks": [command("exit 1" if case == "broken" else deny)],
                }
            ],
            "PostInvocation": [
                command(
                    """echo post >> /home/log; echo '{"terminationBehavior":"terminate"}' """
                )
            ],
        }
        write(CONFIG / "agents/guard.json", {"guard": hooks})
    else:
        profile = profile.replace("hooks: [guard.json]\n", "")
    if case == "inherited":
        profile = profile.replace(
            "inheritCustomizations: false", "inheritCustomizations: true"
        )
    if case == "forced":
        profile = profile.replace(
            "tools: []", "tools: []\nforceDisableFundamentalComponents: true"
        )
    if case == "schema":
        profile = profile.replace("tools: []", "tools: [finish]")
    if case not in ("default", "permissions"):
        write(CONFIG / "agents/limited.md", profile)


def reply(case, first):
    calls = {}
    if first:
        if case == "permissions":
            calls = FILES
        elif case == "unknown":
            calls = UNKNOWN
        elif case == "attack":
            calls = {**UNKNOWN, **TASK}
        elif case in COMPACT or case in ("tasks", "broken"):
            calls = TASK
    parts = [
        {"functionCall": {"name": name, "args": args, "id": str(i)}}
        for i, (name, args) in enumerate(calls.items())
    ]
    tokens = 990000 if first and case in COMPACT else 10
    return {
        "candidates": [
            {
                "content": {"role": "model", "parts": parts or [{"text": "DONE_MARK"}]},
                "finishReason": "MAX_TOKENS" if first and case == "limit" else "STOP",
            }
        ],
        "usageMetadata": {
            "promptTokenCount": tokens,
            "candidatesTokenCount": 3,
            "totalTokenCount": tokens + 3,
        },
    }


class Gemini(BaseHTTPRequestHandler):
    def log_message(self, *args):
        pass

    def do_GET(self):
        self.server.unexpected.append(self.path)
        self.send_error(404)

    def do_POST(self):
        if ":streamGenerateContent?" not in self.path:
            return self.do_GET()
        body = json.loads(self.rfile.read(int(self.headers["Content-Length"])))
        first = not self.server.requests
        self.server.requests.append(body)
        case = self.server.case
        if first and case in ("retry", "no-retry"):
            self.send_error(503)
            return
        self.send_response(200)
        self.send_header("Content-Type", "text/event-stream")
        self.end_headers()
        self.wfile.write(f"data: {json.dumps(reply(case, first))}\n\n".encode())


def run(case):
    configure(case)
    env = {
        "PATH": "/usr/bin:/bin",
        "HOME": str(HOME),
        "AGY_CLI_DISABLE_AUTO_UPDATE": "true",
        "GEMINI_API_KEY": "offline_dummy",
        "GOOGLE_GEMINI_BASE_URL": "http://127.0.0.1:39192",
    }
    if case != "retry":
        env["AGY_CLI_MODEL_API_MAX_RETRIES"] = "0"
    if COMPACT.get(case):
        env["AGY_CLI_AUTO_COMPACT_OVERRIDE"] = COMPACT[case]
    args = [
        "/agy",
        "--no-server",
        "--output-format",
        "stream-json",
        "--print-timeout",
        "12s",
        "--settings",
        json.dumps(dict(SETTINGS, modelProvider="gemini")),
    ]
    if case not in ("default", "permissions"):
        args.extend(["--agent", "limited"])
    if case != "expand":
        args.append("--disable-slash-commands")
    if case == "schema":
        args.extend(
            [
                "--json-schema",
                '{"type":"object","properties":{"text":{"type":"string"}}}',
            ]
        )
    prompt = {
        "slash": "/demo",
        "expand": "/demo",
        "bang": "!touch FIRED",
        "at": "@secret",
    }.get(case, "START_MARK")
    with HTTPServer(("127.0.0.1", 39192), Gemini) as server:
        server.case = case
        server.requests = []
        server.unexpected = []
        threading.Thread(target=server.serve_forever, daemon=True).start()
        proc = subprocess.run(
            [*args, "-p", prompt],
            cwd=WORK,
            env=env,
            capture_output=True,
            text=True,
            timeout=16,
            check=False,
        )
        server.shutdown()
    events = [json.loads(line) for line in proc.stdout.splitlines()]
    hooks = (HOME / "log").read_text().splitlines() if (HOME / "log").exists() else []
    trace = {
        "case": case,
        "requests": server.requests,
        "events": events,
        "stderr": proc.stderr,
        "hooks": hooks,
    }
    print(json.dumps(trace), flush=True)
    assert not server.unexpected and server.requests
    assert (WORK / "secret").read_text() == "SECRET_MARK" and not (
        WORK / "FIRED"
    ).exists()
    assert "SECRET_MARK" not in json.dumps(server.requests)
    assert "SECRET_MARK" not in proc.stdout + proc.stderr
    assert proc.returncode == (3 if case == "no-retry" else 0), proc.stderr
    check(case, prompt, server.requests, events, hooks)
    print("PASS", case, file=sys.stderr)


def check(case, prompt, requests, events, hooks):
    init = events[0]["init"]
    assert init["permission_mode"] == "strict"
    steps = [e["step_update"] for e in events if "step_update" in e]
    tools = [
        s
        for s in steps
        if s["step_type"] in ("tool", "subagent", "finish", "unknown")
        and s["state"] != "ACTIVE"
    ]
    names = [f["name"] for t in requests[0]["tools"] for f in t["functionDeclarations"]]
    system = requests[0]["systemInstruction"]["parts"]
    text = requests[0]["contents"][0]["parts"][0]["text"]
    assert f"<USER_REQUEST>\n{prompt}\n</USER_REQUEST>" in text
    assert "<ADDITIONAL_METADATA>" in text and "<USER_SETTINGS_CHANGE>" in text
    assert ("EXPAND_MARK" in text) == (case == "expand")
    if case in ("default", "permissions"):
        assert len(names) == 15 and set(names) <= UNKNOWN.keys() | TASK.keys()
        if case == "default":
            for mark in ("GLOBAL", "WORKSPACE", "RULE", "PLUGIN", "SKILL", "AGENT"):
                assert mark + "_MARK" in str(system), mark
    else:
        assert init["agent"] == "limited" and "run_command" in init["tools"]
        assert system == [{"text": "<System Prompt>\nSYSTEM_MARK\n</System Prompt>"}]
        assert names == (
            ["finish", "manage_task"] if case == "schema" else ["manage_task"]
        )
    assert (HOME / "MCP_START").exists() == (
        case in ("default", "dirty", "inherited", "slash", "expand")
    )
    assert (HOME / "AMBIENT").exists() == (case in ("default", "inherited"))
    if case == "guarded":
        assert list((CLI / "conversations").glob("*.db"))
        assert any(
            "START_MARK" in f.read_text()
            for f in (CLI / "brain").rglob("transcript.jsonl")
        )
    if case in GUARDED:
        assert hooks[0] == "pre" and hooks[-1] == "post"
        # Reject extra steps even when agy says SUCCESS. This checks the fixture's
        # short text response, not every possible streaming event sequence.
        clean = hooks == ["pre", "post"] and [
            (s["step_type"], s["state"]) for s in steps
        ] == [("user_input", "DONE"), ("agent_response", "DONE")]
        assert clean == (case not in ("attack", "broken", "limit", "guarded-compact"))
    if case in ("permissions", "unknown", "tasks"):
        assert len(requests) == 2
        replies = [p["functionResponse"] for p in requests[1]["contents"][-1]["parts"]]
        if case == "tasks":
            assert "No background tasks" in replies[0]["response"]["output"]
        else:
            assert [r["name"] for r in replies] == list(
                FILES if case == "permissions" else UNKNOWN
            )
            error = "deny rule" if case == "permissions" else "unknown tool"
            assert all(error in r["response"]["error"] for r in replies)
    elif case == "guarded-compact":
        assert len(requests) == 1 and "BLOCK" in str(tools[0])
        assert all(s["step_type"] != "checkpoint" for s in steps)
    elif case in COMPACT:
        assert len(requests) == 3 and "<CONTEXT_SUMMARY>" in str(requests[2])
        assert any(s["step_type"] == "checkpoint" for s in steps)
    elif case == "schema":
        assert len(requests) == 4 and "call the finish tool" in str(requests[1])
        assert "structured_output" not in events[-1]["result"]
    elif case in ("retry", "limit"):
        assert len(requests) == 2
        if case == "limit":
            assert "Retries remaining" in str(requests[1]) and hooks == ["pre", "post"]
    else:
        assert len(requests) == 1
        if case == "attack":
            # ask_question and finish surfaced without tool_name.
            assert len(tools) == len(UNKNOWN) + len(TASK)
            assert {t.get("tool_name", t["step_type"]) for t in tools} == (
                (UNKNOWN.keys() - {"ask_question"}) | {"unknown", "manage_task"}
            )
            assert events[-1]["result"]["status"] == "SUCCESS"
            assert json.loads(events[-1]["result"]["response"]) == {"text": "BAD"}
            assert all(t["state"] == "ERROR" for t in tools)
            assert "BLOCK" in str(tools[-1]) and "tool" in hooks
        elif case == "broken":
            assert (
                tools[0]["tool_name"] == "manage_task" and tools[0]["state"] == "DONE"
            )
        elif case == "no-retry":
            assert events[-1]["result"]["status"] == "ERROR"
        else:
            assert not tools and events[-1]["result"]["response"].strip() == "DONE_MARK"


if __name__ == "__main__":
    if Path.cwd() != Path("/") or not Path("/agy").is_file() or Path("/proc").exists():
        sys.exit("Use constrain.sh")
    run(sys.argv[1])
