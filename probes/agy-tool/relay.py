"""agy starts this as a stdio MCP server. Only the parent holds tool access."""

import os
import select
import socket
import sys

with socket.socket(socket.AF_UNIX) as sock:
    sock.connect(sys.argv[1])
    while True:
        ready, _, _ = select.select([0, sock], [], [])
        if 0 in ready:
            data = os.read(0, 8192)
            if not data:
                break
            sock.sendall(data)
        if sock in ready:
            data = sock.recv(8192)
            if not data:
                break
            sys.stdout.buffer.write(data)
            sys.stdout.buffer.flush()
