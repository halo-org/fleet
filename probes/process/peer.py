"""Staged stand-in for a line-oriented CLI, not a login or model call."""

import secrets
import sys
import time

mode = sys.argv[1]
assert sys.stdin.buffer.readline() == b"prompt\n"
if mode == "early":
    sys.exit(9)
if mode != "duplex":
    if mode == "after-eof":
        assert sys.stdin.buffer.read() == b""
    print("running", flush=True)
    time.sleep(20)
    sys.exit(8)

sys.stderr.buffer.write(bytes(range(256)) * 4096)
sys.stderr.buffer.flush()
nonce = secrets.token_hex(16)
print(nonce, flush=True)
assert sys.stdin.buffer.readline() == (nonce + "\n").encode()
assert sys.stdin.buffer.read() == bytes(range(256)) * 384
print("done", flush=True)
