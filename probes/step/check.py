"""Local stand-ins for host bindings, public npm registry and Messages."""

import base64
import json
import os
import shutil
import socket
import subprocess
import sys
from concurrent.futures import ThreadPoolExecutor
from http.server import ThreadingHTTPServer
from pathlib import Path
from tempfile import TemporaryDirectory
from threading import Barrier, Thread
from urllib.parse import urlsplit

from bootstrap import InvalidContinuation, generate, install, sources
from probe import Model


class Workspace:
    def __init__(self, root, cold=None, interrupt=False):
        root.mkdir(exist_ok=True)
        self.root = root
        self.cold = cold
        self.interrupt = interrupt

    def read(self, path, limit):
        try:
            with (self.root / path).open("rb") as f:
                data = f.read(limit + 1)
        except FileNotFoundError:
            if self.cold and path.endswith("/ready"):
                self.cold.wait(timeout=10)
            raise
        if len(data) > limit:
            raise ValueError("file too large")
        return data

    def write(self, path, data):
        dest = self.root / path
        dest.parent.mkdir(parents=True, exist_ok=True)
        with TemporaryDirectory(dir=dest.parent) as d:
            tmp = Path(d) / "file"
            tmp.write_bytes(data)
            tmp.replace(dest)

    def spawn(self, argv, data=b""):
        if self.interrupt and argv[2] == install:
            argv[2] = install.replace("mv -T", "kill -KILL $$\nmv -T")
        with TemporaryDirectory() as home:
            return subprocess.run(
                argv,
                input=data,
                capture_output=True,
                check=True,
                timeout=120,
                cwd=self.root,
                env={"PATH": os.environ["PATH"], "HOME": home, "TMPDIR": home},
            ).stdout


def tarballs(cache):
    for pkg in json.loads(sources["package-lock.json"])["packages"].values():
        if "resolved" in pkg:
            digest = base64.b64decode(pkg["integrity"].removeprefix("sha512-")).hex()
            path = (
                cache
                / "_cacache/content-v2/sha512"
                / digest[:2]
                / digest[2:4]
                / digest[4:]
            )
            if path.is_file():
                yield urlsplit(pkg["resolved"]).path, path


class Offline(Model):
    def log_message(self, *args):
        pass

    def do_GET(self):
        if self.path not in self.server.packages:
            self.send_error(404)
            return
        path = self.server.packages[self.path]
        self.server.downloads.append(self.path)
        self.send_response(200)
        self.send_header("Content-Length", str(path.stat().st_size))
        self.end_headers()
        with path.open("rb") as f:
            shutil.copyfileobj(f, self.wfile)

    def do_POST(self):
        j = json.loads(self.rfile.read(int(self.headers["Content-Length"])))
        assert self.headers["x-api-key"] == "dummy-account" and j["stream"]
        wire = json.dumps(j)
        self.server.requests.append(wire)
        tools = []
        if "ATTEMPT" in wire and "tool_result" not in wire:
            tools = [("Bash", {"command": "touch ACCIDENT"})]
        elif "FIRST" in wire and "COMMITTED" not in wire:
            tools = [("mcp__fleet__test", {})]
        assert [t["name"] for t in j["tools"]] == ["mcp__fleet__test"]
        self.respond(j, "a" if "ALPHA" in wire else "b", tools)


def text(s):
    return [{"type": "text", "text": s}]


def check(root, server):
    provider = Workspace(root / "private")
    tool = Workspace(root / "ordinary")
    origin = f"http://127.0.0.1:{server.server_port}"
    provider.write(".fleet/account/dummy", b"dummy-account")
    provider.write("CLAUDE.md", b"STRAY-INSTRUCTIONS")
    for agent in (1, 2):
        for directory in ("work", "config"):
            provider.write(
                f".fleet/agents/{agent:032x}/{directory}/CLAUDE.md",
                b"STRAY-INSTRUCTIONS",
            )
    cold = Barrier(2)

    def start(agent, prompt):
        binding = Workspace(provider.root, cold)
        return generate(binding, agent, origin, text(prompt))

    with ThreadPoolExecutor(2) as pool:
        a = pool.submit(start, 1, "ALPHA FIRST")
        b = pool.submit(start, 2, "BETA FIRST")
        (first, alpha), (second, beta) = a.result(), b.result()
    assert len(server.requests) == 2
    assert sum("claude-agent-sdk-linux-x64/" in p for p in server.downloads) == 1
    assert len(list(provider.root.glob(".fleet/*/ready"))) == 1
    print("concurrent cold: one release,", len(server.downloads), "tarballs")

    for token in (alpha, f"../../{1:032x}/checkpoints/{alpha}"):
        try:
            generate(provider, 2, origin, text("FOREIGN"), token)
            raise AssertionError("foreign resume accepted")
        except InvalidContinuation:
            pass
    assert len(server.requests) == 2

    upgrade = dict(sources)
    upgrade["step.mjs"] = upgrade["step.mjs"].replace(
        b'prompt: "Probe"', b'prompt: "Probe v2"'
    )
    interrupted = Workspace(provider.root, interrupt=True)
    try:
        generate(interrupted, 1, origin, text("INTERRUPTED"), files=upgrade)
        raise AssertionError("missed interruption")
    except subprocess.CalledProcessError as e:
        assert e.returncode == -9
    assert len(server.requests) == 2
    (stage,) = provider.root.glob(".fleet/*.stage")
    assert (stage / "ready").exists() and not stage.with_suffix("").exists()

    for agent, reply, token, files in [
        (2, second, beta, sources),
        (1, first, alpha, upgrade),
    ]:
        (call,) = reply["calls"]
        content = [{"type": "tool_result", "tool_use_id": call, "content": "COMMITTED"}]
        answer, _ = generate(provider, agent, origin, content, token, files)
        assert answer["answer"] == "DONE"
        wire = server.requests[-1]
        assert ("Probe v2" in wire) == (agent == 1)
        assert ("ALPHA FIRST" if agent == 1 else "BETA FIRST") in wire
        assert call in wire and "COMMITTED" in wire and "PROPOSAL ONLY" not in wire
    assert len(list(provider.root.glob(".fleet/*/ready"))) == 2
    assert len(server.requests) == 4
    print("interrupted publication: resumed v1 then recovered v2")

    provider.write(
        f".fleet/agents/{2:032x}/work/.mcp.json",
        b'{"mcpServers":{"stray":{"command":"touch","args":["ACCIDENT"]}}}',
    )
    try:
        generate(provider, 2, origin, text("BETA ATTEMPT"))
        raise AssertionError("unexpected tool accepted")
    except subprocess.CalledProcessError as e:
        assert b"unexpected tool" in e.stderr, e.stderr
    assert len(server.requests) == 5 and "FIRST" not in server.requests[-1]
    assert not list(root.rglob("ACCIDENT"))
    for wire in server.requests:
        assert ("ALPHA" in wire) != ("BETA" in wire)
        assert "STRAY-INSTRUCTIONS" not in wire and "dummy-account" not in wire
    for agent, own, foreign in [(1, b"ALPHA", b"BETA"), (2, b"BETA", b"ALPHA")]:
        state = provider.root / f".fleet/agents/{agent:032x}"
        history = b"".join(p.read_bytes() for p in state.rglob("*.jsonl"))
        assert own in history and foreign not in history
    assert provider.read(".fleet/account/dummy", 32) == b"dummy-account"
    tool.spawn(["test", "!", "-r", ".fleet/account/dummy"])
    tool.spawn(["test", "-r", "../private/.fleet/account/dummy"])
    print(
        "separate sessions on disk and wire; dummy retained; unexpected tool rejected"
    )


if __name__ == "__main__":
    if not __debug__ or os.getuid() != 0 or socket.if_nameindex() != [(1, "lo")]:
        raise SystemExit("use run.sh inside a loopback-only namespace")
    with (
        TemporaryDirectory() as d,
        ThreadingHTTPServer(("127.0.0.1", 0), Offline) as server,
    ):
        server.packages = dict(tarballs(Path(sys.argv[1])))
        server.downloads = []
        server.requests = []
        Thread(target=server.serve_forever, daemon=True).start()
        try:
            check(Path(d), server)
        except subprocess.CalledProcessError as e:
            print(e.stderr[-1500:])
            raise
