"""Exercise actual Sprites exec wrapper locally. No live cloud, account or production plugin."""

import base64
import json
import shutil
import subprocess
import tempfile
import time
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
from pathlib import Path
from threading import Thread

here = Path(__file__).resolve().parent
requests = []


class Model(BaseHTTPRequestHandler):
    def do_POST(self):
        j = json.loads(self.rfile.read(int(self.headers["Content-Length"])))
        assert self.headers["x-api-key"] == "dummy" and j["stream"]
        n = len(requests)
        requests.append(j)
        tools = [("mcp__fleet__test", {})] * [2, 1, 0, 0][n]
        self.respond(j, n, tools)

    def respond(self, j, n, tools, *, input_tokens=40, stop_reason=None):
        self.send_response(200)
        self.send_header("Content-Type", "text/event-stream")
        self.end_headers()

        def send(t, **kw):
            self.wfile.write(
                f"event: {t}\ndata: {json.dumps(dict(type=t, **kw))}\n\n".encode()
            )

        send(
            "message_start",
            message={
                "type": "message",
                "role": "assistant",
                "model": j["model"],
                "id": f"msg_{n}",
                "content": [],
                "stop_reason": None,
                "usage": {"input_tokens": input_tokens, "output_tokens": 1},
            },
        )
        for index in range(len(tools) or 1):
            if tools:
                name, args = tools[index]
                block = {
                    "type": "tool_use",
                    "name": name,
                    "input": {},
                    "id": f"toolu_{n}_{index}",
                }
                delta = {"type": "input_json_delta", "partial_json": json.dumps(args)}
            else:
                block = {"type": "text", "text": ""}
                delta = {"type": "text_delta", "text": "DONE"}
            send("content_block_start", index=index, content_block=block)
            send("content_block_delta", index=index, delta=delta)
            send("content_block_stop", index=index)
        send(
            "message_delta",
            delta={
                "stop_reason": stop_reason or ("tool_use" if tools else "end_turn"),
                "stop_sequence": None,
            },
            usage={"output_tokens": 35},
        )
        send("message_stop")


def execute(home, argv, data=b"", timeout=30):
    wrapper = (
        (here / "../../fleet-plugin-sprites/src/exec.rs")
        .read_text()
        .split('const SCRIPT: &str = r#"')[1]
        .split('"#;')[0]
    )
    env = {
        "PATH": str(
            Path(
                subprocess.check_output(
                    ["node", "-p", "process.execPath"], text=True
                ).strip()
            ).parent
        )
        + ":/usr/bin:/bin",
        "HOME": str(home),
    }
    fields = [str(timeout), "1048576", str(home), "0", str(len(argv)), *argv, ""]
    start = time.monotonic()
    result = subprocess.run(
        ["bash", "-c", wrapper],
        input=b"\0".join(f.encode() for f in fields) + b"\0" + data,
        cwd=home,
        env=env,
        capture_output=True,
        timeout=timeout + 5,
        check=True,
    )
    status, size, head, tail, _, err, _ = result.stdout.splitlines()[-7:]
    assert status == b"exit 0", (status, base64.b64decode(err)[-900:])
    output = base64.b64decode(head) + base64.b64decode(tail)
    assert int(size) == len(output)
    print(argv[0], round(time.monotonic() - start, 3), "seconds")
    return output


def run(home, origin):
    # The component would carry these three files. Stand in for workspace.write.
    for file in ["package-lock.json", "package.json", "step.mjs"]:
        shutil.copyfile(here / file, home / file)
    execute(
        home,
        [
            "npm",
            "ci",
            "--cache",
            str(Path.home() / ".npm"),
            "--offline",
            "--ignore-scripts",
            "--no-audit",
            "--no-fund",
        ],
        timeout=120,
    )
    prev = None
    content = [{"type": "text", "text": "FIRST"}]
    expected = []
    for n in range(4):
        body = {"origin": origin, "content": content, "previous": prev}
        with tempfile.TemporaryDirectory() as empty:
            argv = ["env", f"HOME={empty}", f"CLAUDE_CONFIG_DIR={home}/.claude"]
            reply = json.loads(
                execute(home, [*argv, "node", "step.mjs"], json.dumps(body).encode())
            )
        assert len(requests) == n + 1
        assert not prev or prev["session"] != reply["session"]
        messages = requests[-1]["messages"]
        wire = json.dumps(messages)
        assert (
            wire.count("FIRST") == 1
            and "PROPOSAL ONLY" not in wire
            and "No response requested" not in wire
        )
        results = [
            (b["tool_use_id"], b["content"])
            for m in messages
            for b in m["content"]
            if isinstance(b, dict) and b["type"] == "tool_result"
        ]
        assert results == expected, results
        if n >= 2:
            assert wire.count("STEER") == 1 and reply["answer"] == "DONE"
        if n == 3:
            assert wire.count("FOLLOWUP") == 1
        assert len(reply["calls"]) == [2, 1, 0, 0][n]
        content = []
        for call in reply["calls"]:
            result = "COMMITTED:" + call
            expected.append((call, result))
            content.append(
                {"type": "tool_result", "tool_use_id": call, "content": result}
            )
        if n == 1:
            content.append({"type": "text", "text": "STEER"})
        if n == 2:
            content.append({"type": "text", "text": "FOLLOWUP"})
        prev = reply
    print(
        "4 fresh processes, 4 model requests, 3 structured results, no proposal receipts on wire"
    )


if __name__ == "__main__":
    with (
        tempfile.TemporaryDirectory() as d,
        ThreadingHTTPServer(("127.0.0.1", 0), Model) as server,
    ):
        Thread(target=server.serve_forever, daemon=True).start()
        run(Path(d), f"http://127.0.0.1:{server.server_port}")
