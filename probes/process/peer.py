"""A binary peer behind the actual supervisor."""

import fcntl
import os
from pathlib import Path
import secrets
import select
import subprocess
import sys
import time

mode = sys.argv[1]
assert sys.argv[2] == "private argument"
assert os.environ["NAME"] == "private\nvalue" and os.environ["ROLE"] == "model"
source = sys.stdin.buffer
binary = bytes(range(256)) * 4096
if mode == "early":
    sys.exit(9)
assert source.readline() == b"prompt\n"
if mode == "interactive":
    fcntl.fcntl(0, fcntl.F_SETPIPE_SZ, 4096)
    challenge = secrets.token_hex(16).encode() + b"\n"
    os.write(1, challenge)
    sys.stderr.buffer.write(binary)
    sys.stderr.flush()
    assert source.read() == challenge + binary[:32768-len(challenge)]
elif mode in ("abandon", "nocommit", "lostack"):
    if mode == "lostack":
        Path("consumed").touch()
    else:
        print("waiting", flush=True)
    assert source.read() == b""
    Path("saw-eof").touch()
    time.sleep(30)
elif mode == "closed":
    os.close(0)
    print("closed", flush=True)
    while not Path("closed-ack").exists():
        time.sleep(0.01)
    sys.exit(8)
elif mode == "blocked":
    fcntl.fcntl(0, fcntl.F_SETPIPE_SZ, 4096)
    print("flood", flush=True)
    select.select([0], [], [])
    Path("writing").touch()
    for _ in range(32):
        sys.stderr.buffer.write(binary)
    Path("overran").touch()
else:
    assert source.read() == (binary[:262144] if mode == "fixed" else b"")
    if mode == "fixed":
        print("preview", flush=True)
        while not Path("../allow").exists():
            time.sleep(0.005)
        sys.stderr.buffer.write(binary)
    elif mode in ("timeout", "cancel"):
        subprocess.Popen(["bash", "-c", "sleep 1; touch survived"])
        print("partial", flush=True)
        time.sleep(30)
    elif mode == "nonzero":
        subprocess.Popen(["sleep", "2"])
        sys.exit(7)
    else:
        print("preview", flush=True)
        sys.exit(0)
sys.stdout.buffer.write(binary)
print("done", flush=True)
