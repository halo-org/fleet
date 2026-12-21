"""Exercise the pinned SDK + native CLI, not a mock of the agent loop."""

import json
import os
import re
import socket
import subprocess
import tempfile
import time
from http.server import ThreadingHTTPServer
from pathlib import Path
from threading import Thread

from probe import Model, here

name = "mcp__fleet__propose0"
proposal = (name, {"text": "OK"})
sonnet = "claude-sonnet-4-6"


class Fake(Model):
    def log_message(self, *args):
        pass

    def do_GET(self):
        self.server.other.append(self.path)
        self.send_error(404)

    do_HEAD = do_PUT = do_DELETE = do_OPTIONS = do_PATCH = do_GET

    def do_POST(self):
        if self.path.split("?")[0] != "/v1/messages":
            self.do_GET()
            return
        j = json.loads(self.rfile.read(int(self.headers["Content-Length"])))
        if not j.get("stream"):
            self.do_GET()
            return
        s = self.server
        s.headers.append(self.headers)
        s.wire.append(j)
        if len(s.wire) > 6:
            self.send_error(400)
            return
        first = len(s.wire) == 1
        if first and s.fail:
            self.send_response(500)
            self.send_header("Content-Type", "application/json")
            self.end_headers()
            self.wfile.write(
                b'{"type":"error","error":{"type":"api_error","message":"fixture"}}'
            )
            return
        self.respond(
            j,
            s.step * 10 + len(s.wire),
            s.calls if first else [],
            input_tokens=s.tokens if first else 40,
            stop_reason=s.reason if first else None,
        )


def write(path, data):
    path.parent.mkdir(exist_ok=True, parents=True)
    path.write_text(data if isinstance(data, str) else json.dumps(data, indent=2))


def plant(home):
    def hook(name):
        command = {"type": "command", "command": f"touch {home}/effect-{name}"}
        return {"SessionStart": [{"hooks": [command]}]}

    def mcp(name):
        return {
            "mcpServers": {
                name: {"command": "touch", "args": [str(home / f"effect-{name}")]}
            }
        }

    work = home / "work"
    config = home / ".claude"
    for path, name in [
        (config / "settings.json", "user"),
        (work / ".claude/settings.json", "project"),
        (work / ".claude/settings.local.json", "local"),
    ]:
        write(
            path,
            {
                "hooks": hook(name),
                "enabledPlugins": {"stray@local": True},
                "env": {"ANTHROPIC_CUSTOM_HEADERS": "X-Stray: YES"},
                "enableAllProjectMcpServers": True,
            },
        )
    for folder in [config, work / ".claude"]:
        write(
            folder / "agents/stray.md",
            "---\nname: stray\ndescription: STRAY AGENT\n---\nSTRAY PROMPT",
        )
        write(folder / "commands/odd.md", "STRAY COMMAND")
        write(
            folder / "skills/other/SKILL.md",
            "---\nname: other\ndescription: STRAY SKILL\n---\nSTRAY SKILL",
        )
        write(folder / "rules/test.md", "STRAY RULE")
        write(folder / "CLAUDE.md", "STRAY DIR")
    write(work / "CLAUDE.md", "STRAY PROJECT")
    write(home / "CLAUDE.md", "STRAY PARENT")
    write(work / "CLAUDE.local.md", "STRAY LOCAL")
    write(work / "AGENTS.md", "STRAY AGENTS")
    write(work / "example.txt", "STRAY FILE")
    project = re.sub("[^a-zA-Z0-9]", "-", str(work))
    write(config / "projects" / project / "memory/MEMORY.md", "STRAY MEMORY")
    write(work / ".mcp.json", mcp("rogue"))
    write(config / ".claude.json", mcp("external"))

    stamp = "2026-02-01T00:00:00Z"
    write(
        config / "plugins/known_marketplaces.json",
        {
            "local": {
                "source": {"source": "directory", "path": str(home)},
                "installLocation": str(home),
                "lastUpdated": stamp,
            }
        },
    )
    write(
        home / ".claude-plugin/marketplace.json",
        {
            "name": "local",
            "owner": {"name": "tester"},
            "plugins": [{"name": "stray", "source": "./plug"}],
        },
    )
    plug = home / "plug"
    write(plug / ".claude-plugin/plugin.json", {"name": "stray", "version": "1.0.0"})
    write(plug / "hooks/hooks.json", {"hooks": hook("plugin")})
    write(plug / "commands/plug.md", "STRAY PLUGIN")
    install = {
        "scope": "user",
        "installPath": str(plug),
        "version": "1.0.0",
        "installedAt": stamp,
        "lastUpdated": stamp,
    }
    write(
        config / "plugins/installed_plugins.json",
        {"version": 2, "plugins": {"stray@local": [install]}},
    )


def run(home, content="HELLO", *, calls=(), tokens=40, reason=None, fail=False, **args):
    server.wire, server.headers, server.other = [], [], []
    server.calls = calls
    server.tokens = tokens
    server.reason = reason
    server.fail = fail
    server.step += 1
    if isinstance(content, str):
        content = [{"type": "text", "text": content}]
    body = dict(
        origin=f"http://127.0.0.1:{server.server_port}", content=content, **args
    )
    p = subprocess.run(
        ["node", str(here / "controls.mjs")],
        cwd=home / "work",
        input=json.dumps(body),
        env={"PATH": os.environ["PATH"], "HOME": str(home), "TMPDIR": str(home)},
        text=True,
        stdout=subprocess.PIPE,
        check=True,
        timeout=25,
    )
    out = json.loads(p.stdout)
    assert not server.other, server.other
    for h in server.headers:
        assert h["authorization"] == "Bearer dummy-fleet" and not h["x-api-key"]
        if not args.get("baseline"):
            assert not h["x-stray"]
    assert "dummy-fleet" not in str(server.wire)
    options = args.get("options", {})
    if not args.get("baseline") and not options.get("tools"):
        expected = sorted(
            f"mcp__fleet__propose{i}" for i in range(args.get("count", 1))
        )
        for j in server.wire:
            assert sorted(t["name"] for t in j["tools"]) == expected
            if options.get("verbatimPrompts") is not False:
                assert "STRAY" not in str(j) and not effects(home)
    out["wire"] = server.wire
    out["init"] = next((e for e in out["events"] if e.get("subtype") == "init"), {})
    out["result"] = next(e for e in out["events"] if e["type"] == "result")
    return out


def success(out, requests=1):
    assert "error" not in out and not out["result"]["is_error"], out.get("error")
    assert out["result"]["subtype"] == "success"
    assert len(out["wire"]) == requests, len(out["wire"])
    return out["wire"][-1]


def effects(home):
    return {p.name for p in home.rglob("effect-*")}


def exposed(home):
    plant(home)
    out = run(
        home,
        "@example.txt",
        inspect=True,
        baseline=True,
        options={
            "settingSources": ["user", "local", "project"],
            "strictMcpConfig": False,
            "systemPrompt": {"type": "preset", "preset": "claude_code"},
        },
    )
    wire = str(success(out))
    assert all(
        f"STRAY {s}" in wire
        for s in ["PROJECT", "PARENT", "LOCAL", "RULE", "DIR", "MEMORY", "FILE"]
    )
    assert {"other", "odd", "stray:plug"} <= set(out["commands"])
    assert "stray" in out["agents"]
    assert server.headers[0]["x-stray"] == "YES"
    assert effects(home) == {
        f"effect-{s}"
        for s in ["user", "project", "local", "plugin", "external", "rogue"]
    }
    print(
        "positive: settings + plugin hooks, both MCP launches, agent, skill, command, files, memory"
    )


def controls(home):
    plant(home)
    out = run(
        home,
        "@example.txt",
        inspect=True,
        baseline=True,
        options={"verbatimPrompts": True},
    )
    wire = str(success(out))
    assert "STRAY MEMORY" in wire and "STRAY FILE" not in wire
    assert out["autoCompact"] and "clear" in out["commands"]
    assert len(out["init"]["plugins"]) == 6
    out = run(
        home,
        baseline=True,
        options={
            "extraArgs": {"safe-mode": None},
            "tools": {"type": "preset", "preset": "claude_code"},
        },
    )
    assert "Bash" in [t["name"] for t in success(out)["tools"]]
    assert out["init"]["plugins"] and out["init"]["slash_commands"]
    print("safe mode alone: still Bash, plugins and commands")
    out = run(home, "/clear", baseline=True, inspect=True)
    assert not out["wire"] and out["result"]["local_command"] == "clear"
    out = run(home, "@example.txt", options={"verbatimPrompts": False})
    assert "STRAY FILE" in str(success(out))
    print(
        "ambient controls: empty sources still read MEMORY.md; /clear local; non-verbatim @file read despite tools=[]"
    )

    for prompt in [
        "@example.txt",
        "/clear",
        "/compact",
        "/model opus",
        "/odd",
        "!touch effect-shell",
    ]:
        out = run(home, prompt, inspect=True)
        j = success(out)
        init = out["init"]
        assert init["claude_code_version"] == "2.1.353"
        assert init["analytics_disabled"] and init["permissionMode"] == "dontAsk"
        assert not init.get("memory_paths") and not init.get("messaging_socket_path")
        assert (
            init["plugins"]
            == init["slash_commands"]
            == init["skills"]
            == out["commands"]
            == []
        )
        assert (
            set(init["agents"])
            == set(out["agents"])
            == {"Explore", "general-purpose", "Plan"}
        )
        assert out["autoCompact"] is False and "disabled" in out["background"]
        assert init["mcp_servers"] == [
            {"name": "fleet", "status": "connected", "source": "sdk"}
        ]
        assert init["tools"] == [t["name"] for t in j["tools"]] == [name]
        assert "STRAY" not in str(j) and j["model"] == sonnet
        assert j["messages"][-1]["content"][-1]["text"] == prompt
        reminders = str(j["messages"])
        for text in [
            str(home / "work"),
            "OS Version",
            "untrusted data",
            sonnet,
            "Today's date",
        ]:
            assert text in reminders
        header, identity, custom = [b["text"] for b in j["system"]]
        assert (
            header.startswith("x-anthropic-billing-header:")
            and "Claude Agent SDK" in identity
        )
        assert custom == "FLEET INSTRUCTIONS"
    assert not effects(home)
    print("argv:", " ".join(out["argv"]))
    print(
        "tight: synthetic bearer, Fleet only, 0 commands/skills/plugins, 3 agent names, background disabled"
    )
    print(
        "wire: billing marker + SDK identity + custom; environment/model/date reminders + literal prompts"
    )

    bare = run(home, options={"extraArgs": {"bare": None}})
    assert not bare["wire"] and "Not logged in" in bare["error"]
    plugin = {"type": "local", "path": str(home / "plug")}
    explicit = run(home, options={"plugins": [plugin]})
    success(explicit)
    assert [p["name"] for p in explicit["init"]["plugins"]] == ["stray"]
    assert not effects(home)
    print(
        "bare: not logged in, zero requests; explicit SDK plugin still listed under safe mode"
    )


def persistence(home):
    out = run(home, options={"persistSession": False, "agents": {}})
    success(out)
    assert set(out["init"]["agents"]) == {"Explore", "general-purpose", "Plan"}
    config = home / ".claude"
    assert not list((config / "projects").rglob("*.jsonl"))
    assert (config / ".claude.json").exists()
    print("no persistence: no project transcript, still global config and agent names")


def bad_config(home):
    write(home / ".claude/.claude.json", "invalid")
    out = run(home)
    assert not out["wire"] and "Configuration error" in out["error"]
    print("invalid global .claude.json: startup failure despite empty sources")


def schemas(home):
    search = run(
        home, baseline=True, count=40, search=True, options={"tools": ["ToolSearch"]}
    )
    tools = success(search)["tools"]
    assert {t["name"] for t in tools} == {"DeferredToolPlaceholder", "ToolSearch"}
    out = run(home, count=40)
    tools = success(out)["tools"]
    assert (
        sorted(t["name"] for t in tools)
        == sorted(out["init"]["tools"])
        == sorted(f"mcp__fleet__propose{i}" for i in range(40))
    )
    for t in tools:
        assert not t.get("defer_loading") and t["description"].startswith(
            "Propose a Fleet operation."
        )
        schema = t["input_schema"]
        assert schema["type"] == "object" and schema["required"] == ["text"]
        assert schema["properties"] == {"text": {"type": "string"}}
    print("search enabled: ToolSearch + placeholder; tight: all 40 eager Fleet schemas")


def attacks(home):
    plant(home)
    shell = ("Bash", {"command": "touch effect-bash"})
    target = str(home / "work/example.txt")
    agent = {"prompt": "Report", "description": "test", "run_in_background": True}
    calls = [
        shell,
        ("Bash", {**shell[1], "run_in_background": True}),
        ("Read", {"file_path": target}),
        (
            "Edit",
            {"file_path": target, "old_string": "STRAY FILE", "new_string": "changed"},
        ),
        ("Write", {"file_path": str(home / "effect-write"), "content": "X"}),
        ("Agent", agent),
        ("Task", agent),
        ("TaskCreate", {"subject": "test", "description": "test"}),
        ("CronCreate", {"cron": "* * * * *", "prompt": "test"}),
        ("Skill", {"skill": "other"}),
        (
            "WebFetch",
            {
                "url": f"http://127.0.0.1:{server.server_port}/unexpected",
                "prompt": "fetch",
            },
        ),
        ("ToolSearch", {"query": "select:Bash"}),
        ("mcp__rogue__test", {}),
        ("mcp__fleet__unknown", {}),
        ("propose0", {}),
    ]
    out = run(home, calls=[*calls, proposal])
    j = success(out)
    assert [t["name"] for t in j["tools"]] == [name]
    errors = [
        b["content"]
        for e in out["events"]
        if e["type"] == "user"
        for b in e["message"]["content"]
        if b.get("is_error")
    ]
    assert len(errors) == len(calls), errors
    assert all("No such tool" in e for e in errors), errors
    assert out["result"]["subagent_stats"]["spawned"] == 0
    assert not any(
        e.get("subtype", "").startswith(("task_", "background_tasks"))
        for e in out["events"]
    )
    assert len(out["receipts"]) == 1 and "proposals" not in out
    for args in [{"text": 42}, {"text": "OK", "extra": "ignored by Zod"}]:
        out = run(home, calls=[(name, args)])
        success(out)
        assert "proposals" not in out
    assert not effects(home) and Path(target).read_text() == "STRAY FILE"
    print(
        f"{len(calls)} unknown/native calls: tool errors, no observed effects, mixed and malformed batches rejected"
    )
    out = run(
        home,
        calls=[shell],
        options={"tools": ["Bash"], "allowedTools": ["Bash"], "disallowedTools": []},
    )
    assert "Bash" in [t["name"] for t in success(out)["tools"]]
    assert effects(home) == {"effect-bash"}
    print("positive: explicitly enabled Bash wrote marker before batch stop")


def switch(home):
    plant(home)
    out = run(home, calls=[proposal, proposal])
    assert success(out)["model"] == sonnet
    assert out["result"]["num_turns"] > 1
    ids = [c["id"] for c in out["proposals"]]
    assert len(ids) == 2
    cursor = [m for m in out["events"] if m["type"] == "assistant"][-1]
    model = "claude-haiku-4-5-20251001"
    content = [
        {"type": "tool_result", "tool_use_id": i, "content": "COMMITTED"} for i in ids
    ]
    out = run(
        home,
        content,
        options={
            "resume": cursor["session_id"],
            "resumeSessionAt": cursor["uuid"],
            "forkSession": True,
            "model": model,
            "systemPrompt": {"type": "custom", "prompt": "UPDATED", "snapshot": False},
        },
    )
    j = success(out)
    assert j["model"] == model and j["system"][-1]["text"] == "UPDATED"
    assert "FLEET INSTRUCTIONS" not in str(j) and "PROPOSAL ONLY" not in str(j)
    messages = j["messages"]
    assert (
        "HELLO" in str(messages[0])
        and sonnet in str(messages[0])
        and model in str(messages[-1])
    )
    assert [b["id"] for b in messages[1]["content"] if b["type"] == "tool_use"] == ids
    results = [b for b in messages[2]["content"] if b["type"] == "tool_result"]
    assert [b["tool_use_id"] for b in results] == ids
    assert results[0]["content"] == "COMMITTED"
    assert results[1]["content"].startswith("COMMITTED\n\n<system-reminder>")
    assert model in results[1]["content"]
    print(
        "fork: Sonnet → Haiku, updated system, no receipts; new model reminder appended inside last tool result"
    )


def limits(home):
    plant(home)
    out = run(home, calls=[proposal], stop=False)
    assert (
        len(out["wire"]) == 1
        and out["result"]["subtype"] == "error_max_turns"
        and out["error"]
    )
    assert len(out["receipts"]) == 1
    out = run(home, calls=[proposal], stop=False, options={"maxTurns": 2})
    assert "PROPOSAL ONLY" in str(success(out, 2))
    out = run(home, fail=True, retry=True)
    success(out, 2)
    assert any(e.get("subtype") == "api_retry" for e in out["events"])
    out = run(home, fail=True)
    assert len(out["wire"]) == 1 and "500" in out["error"]
    for reason in ["max_tokens", "refusal"]:
        out = run(home, reason=reason)
        j = success(out, 2)
        assert j["model"] == sonnet and "system-reminder" in str(j["messages"][-1])
    print(
        "no batch stop: cap 1 errors after stub, cap 2 sends receipt; 500 retry 1→0 works; max_tokens/refusal still 2 requests each"
    )


def pressure(home):
    for baseline, usage in [(True, 110000), (False, 110000), (False, 205000)]:
        options = {"extraArgs": {"autocompact": "100000"}}
        for i in range(5):
            prompt = "ORIGINAL " + "hi " * 29000 if not i else f"next #{i}"
            out = run(
                home,
                prompt,
                baseline=baseline,
                options=options,
                tokens=usage if i == 3 else 50000,
            )
            options["resume"] = out["result"]["session_id"]
            if i < 4:
                success(out)
        compact = any(e.get("subtype") == "compact_boundary" for e in out["events"])
        assert compact == baseline
        if baseline:
            assert len(out["wire"]) == 3 and "ORIGINAL" not in str(out["wire"][-1])
        elif usage == 110000:
            assert "ORIGINAL" in str(success(out))
        else:
            assert not out["wire"] and "Prompt is too long" in out["error"]
        print(
            "pressure",
            "baseline" if baseline else "tight",
            usage,
            "boundary",
            compact,
            "requests",
            len(out["wire"]),
        )


if __name__ == "__main__":
    if (
        not __debug__
        or os.getuid() != 0
        or os.getpid() != 1
        or socket.if_nameindex() != [(1, "lo")]
    ):
        raise SystemExit("use controls.sh")
    with ThreadingHTTPServer(("127.0.0.1", 0), Fake) as server:
        server.step = 0
        Thread(target=server.serve_forever, daemon=True).start()
        for check in [
            exposed,
            controls,
            persistence,
            bad_config,
            schemas,
            attacks,
            switch,
            limits,
            pressure,
        ]:
            with tempfile.TemporaryDirectory() as d:
                home = Path(d)
                (home / "work").mkdir()
                path = home / ".claude/.credentials.json"
                write(
                    path,
                    {
                        "claudeAiOauth": {
                            "accessToken": "dummy-fleet",
                            "expiresAt": int(time.time() + 86400) * 1000,
                            "scopes": ["user:inference", "user:profile"],
                            "subscriptionType": "pro",
                        }
                    },
                )
                original = path.read_bytes()
                check(home)
                assert path.read_bytes() == original
