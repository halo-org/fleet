"""Runs behind the wrapper in place of the remote harness."""

import secrets
import subprocess
import sys
import time
from pathlib import Path

mode = sys.argv[1]
assert sys.stdin.readline() == "prompt\n"
if mode == "early":
    sys.exit(9)
if mode == "abandon":
    print("waiting for more input", flush=True)
    assert sys.stdin.read() == ""
    Path("saw-eof").touch()
    time.sleep(30)
if mode == "duplex":
    nonce = secrets.token_hex(16)
    print(nonce, flush=True)
    assert sys.stdin.readline() == nonce + "\n"
assert sys.stdin.read() == ("x" * 262144 if mode == "fixed" else "")
if mode == "fixed":
    print("preview", flush=True)
    while not Path("allow").exists():
        time.sleep(0.005)
if mode == "cancel":
    subprocess.Popen(["bash", "-c", "sleep 1; touch survived"])
    print("running", flush=True)
    time.sleep(30)
if mode == "nonzero":
    sys.exit(7)
sys.stderr.buffer.write(bytes(range(256)) * 4096)
print("done", flush=True)
