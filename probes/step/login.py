"""Check CLI prompt handoff across commands offline. Never authorize an account."""

import json
import os
import re
import socket
import subprocess
import sys
import tempfile
import time
from concurrent.futures import ThreadPoolExecutor
from pathlib import Path
from urllib.parse import urlparse


def run_cli(command):
    os.umask(0o077)
    with (
        socket.socket(socket.AF_UNIX) as listener,
        subprocess.Popen(
            command,
            stdin=subprocess.PIPE,
            stdout=subprocess.PIPE,
            stderr=subprocess.STDOUT,
        ) as p,
    ):
        try:
            output = b""
            while b"paste" not in output.lower():
                part = p.stdout.read1(8000)
                assert part and len(output) < 32000
                output += part
            # Do not send the actual login link outside the mock VM in this test.
            url = re.search(rb"https://[^\s]+", output).group().decode()
            origin = urlparse(url).hostname
            listener.bind("login.sock")
            listener.listen()
            listener.settimeout(6)
            while True:
                with listener.accept()[0] as conn:
                    action = conn.recv(20)
                    if action == b"poll":
                        assert p.poll() is None
                        conn.sendall(origin.encode())
                    elif action == b"fixture" and origin == "fixture.invalid":
                        p.stdin.write(b"SYNTHETIC\n")
                        p.stdin.flush()
                        assert p.wait(timeout=2) == 0
                        conn.sendall(b"ok")
                        return
                    else:
                        assert action == b"cancel"
                        conn.sendall(b"cancelled")
                        return
        finally:
            p.kill()
            Path("login.sock").unlink(missing_ok=True)


def client(action):
    with socket.socket(socket.AF_UNIX) as s:
        for _ in range(80):
            try:
                s.connect("login.sock")
                break
            except FileNotFoundError:
                time.sleep(0.08)
        s.sendall(action.encode())
        print(s.recv(200).decode())


def test(claude, agy):
    from probe import execute

    assert subprocess.check_output(["ip", "-br", "link"]).splitlines()[1:] == [], (
        "run in loopback-only network namespace"
    )
    for command, domains in [
        ([claude, "auth", "login"], ["claude.ai", "claude.com"]),
        ([agy, "login", "--no-browser"], ["accounts.google.com"]),
        (
            [
                sys.executable,
                "-c",
                "print('https://fixture.invalid/');print('Paste here',flush=True);assert input()=='SYNTHETIC'",
            ],
            ["fixture.invalid"],
        ),
    ]:
        with tempfile.TemporaryDirectory() as d, ThreadPoolExecutor(1) as pool:
            home = Path(d)
            program = [sys.executable, str(Path(__file__).resolve())]
            session = pool.submit(
                execute, home, [*program, "run"], json.dumps(command).encode()
            )
            origin = execute(home, [*program, "poll"]).strip().decode()
            assert origin in domains
            print(origin, "prompt ready")
            action = "fixture" if origin == "fixture.invalid" else "cancel"
            reply = execute(home, [*program, action]).strip()
            assert reply == (b"ok" if action == "fixture" else b"cancelled")
            assert not session.result() and not (home / "login.sock").exists()


if __name__ == "__main__":
    if sys.argv[1] == "run":
        run_cli(json.load(sys.stdin))
    elif sys.argv[1] == "test":
        test(*sys.argv[2:])
    else:
        client(sys.argv[1])
