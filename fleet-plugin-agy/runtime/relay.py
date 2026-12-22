"""Connect a workspace child, agy stdio MCP server or command hook to its owner."""

import os
import select
import socket
import sys


def relay(path):
    with socket.socket(socket.AF_UNIX) as peer:
        peer.connect(path)
        readers = [peer, 0]
        while True:
            ready, _, _ = select.select(readers, [], [])
            if 0 in ready:
                data = os.read(0, 65536)
                if data:
                    peer.sendall(data)
                else:
                    peer.shutdown(socket.SHUT_WR)
                    readers.remove(0)
            if peer in ready:
                data = peer.recv(65536)
                if not data:
                    return
                sys.stdout.buffer.write(data)
                sys.stdout.buffer.flush()


if __name__ == "__main__":
    relay(sys.argv[1] if len(sys.argv) > 1 else os.environ["FLEET_AGY_OWNER"] + ".sock")
