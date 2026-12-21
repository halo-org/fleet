"""Relay one native hook to the UI. No model or Fleet API here."""

import json
import socket
import sys

with socket.socket(socket.AF_UNIX) as sock:
    sock.connect(sys.argv[1])
    sock.sendall((json.dumps(json.load(sys.stdin)) + "\n").encode())
    sys.stdout.buffer.write(sock.makefile("rb").readline())
