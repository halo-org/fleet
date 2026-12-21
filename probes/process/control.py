"""One independent, finite HTTP upload. Never treat disconnect as stdin EOF."""

import fcntl
import os
from pathlib import Path
import signal
import socket
import sys

ident, packet = payload.split(b'\0', 1)
if not ident.isdigit():
    raise ValueError("bad ID")
directory = Path(os.environ.get("TMPDIR", "/tmp")) / ("fleet-p-" + ident.decode())
if sys.argv[1] == "cancel":
    directory.with_suffix(".stop").mkdir(mode=0o700, exist_ok=True)
    try:
        lock = os.open(directory, os.O_DIRECTORY)
    except FileNotFoundError:
        pass
    else:
        signal.alarm(5)
        fcntl.flock(lock, fcntl.LOCK_EX)
else:
    with socket.socket(socket.AF_UNIX, socket.SOCK_SEQPACKET) as conn:
        conn.settimeout(10)
        conn.connect(str(directory / "in"))
        if conn.send(packet) != len(packet):
            raise IOError("short write")
        ack = conn.recv(1)
        if ack == b'C':
            print("C")
            sys.exit(0)
        if ack != b'K':
            raise IOError("unacknowledged write")
print("K")
