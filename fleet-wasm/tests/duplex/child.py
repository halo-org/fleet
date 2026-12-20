"""Offline peer. Each frame has a four-byte big-endian length."""

import fcntl
import os
from pathlib import Path
import sys
import time


def send(data):
    sys.stdout.buffer.write(len(data).to_bytes(4, 'big') + data)
    sys.stdout.buffer.flush()


# Both processes hold the lock. The descendant never reads stdin or exits on EOF.
lock = open('pid', 'w')
fcntl.flock(lock, fcntl.LOCK_EX | fcntl.LOCK_NB)
if os.fork() == 0:
    time.sleep(60)
    os._exit(0)
pid = os.getpid()
print(pid, file=lock, flush=True)

count = 0
while header := sys.stdin.buffer.read(4):
    count += 1
    size = int.from_bytes(header, 'big')
    prompt = sys.stdin.buffer.read(size)
    assert len(header) == 4 and len(prompt) == size
    sys.stderr.buffer.write(b'x' * (256 * 1024))
    sys.stderr.buffer.flush()
    send(f'{pid}/{count}:'.encode())
    # Only the host test can release the remainder of this response.
    gate = Path(f'resume-{count}')
    while not gate.exists():
        time.sleep(0.01)
    if gate.read_bytes() == b'exit':
        sys.exit(17)
    if prompt:
        send(prompt)
    send(b'')

Path('eof').touch()
