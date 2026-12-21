"""python3 -IS -c <this source> LIMIT SHELL -c SCRIPT"""

import fcntl
import os
import select
import signal
import sys
import termios

limit = int(sys.argv[1])
argv = sys.argv[2:]
keep = limit // 2
preview = limit - keep
tail = bytearray()
total = 0

# The shell inherits stdin and the provider's process group, not our result pipes.
reader, writer = os.pipe()
pid = os.posix_spawnp(
    argv[0], argv, os.environ,
    file_actions=[(os.POSIX_SPAWN_DUP2, writer, fd) for fd in (1, 2)],
    setsigdef=(signal.SIGPIPE, signal.SIGXFSZ),
)
os.close(writer)

remaining = None
while remaining != 0:
    if remaining is None:
        done, status = os.waitpid(pid, os.WNOHANG)
        if done:
            # Snapshot what is already queued. An inherited writer may never stop.
            size = fcntl.ioctl(reader, termios.FIONREAD, bytes(4))
            remaining = int.from_bytes(size, sys.byteorder)
            continue
        if not select.select([reader], [], [], 0.05)[0]:
            continue
    chunk = os.read(reader, 65536 if remaining is None else min(65536, remaining))
    if not chunk:
        _, status = os.waitpid(pid, 0)
        break
    if remaining is not None:
        remaining -= len(chunk)
    total += len(chunk)
    if preview:
        head = chunk[:preview]
        sys.stdout.buffer.write(head)
        sys.stdout.buffer.flush()
        preview -= len(head)
        chunk = chunk[len(head):]
    if keep:
        tail.extend(chunk)
        if len(tail) > keep:
            del tail[:-keep]

os.close(reader)
sys.stdout.buffer.write(tail)
sys.stdout.buffer.flush()
print(total, os.waitstatus_to_exitcode(status), file=sys.stderr)
