"""Relay MCP stdio without serializing requests behind outstanding replies."""

import shutil
import socket
import sys
import threading

with socket.create_connection(("127.0.0.1", 39193)) as connection:
    threading.Thread(
        target=shutil.copyfileobj,
        args=(connection.makefile("rb", buffering=0), sys.stdout.buffer),
        daemon=True,
    ).start()
    for line in sys.stdin.buffer:
        connection.sendall(line)
