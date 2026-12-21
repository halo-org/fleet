"""A tiny stdin/stdout adapter to the fixture's private Unix socket."""
import socket
import sys

with socket.socket(socket.AF_UNIX) as peer:
    peer.settimeout(5)
    peer.connect('harness.sock')
    sys.stderr.buffer.write(b'\xff' * (512 * 1024))
    sys.stderr.buffer.flush()
    peer.sendall(sys.stdin.buffer.read(len(b'{"step":1}') + 512 * 1024))
    with peer.makefile('rb') as replies:
        sys.stdout.buffer.write(replies.read(16))
        sys.stdout.buffer.flush()
        peer.sendall(sys.stdin.buffer.read())
        peer.shutdown(socket.SHUT_WR)
        sys.stdout.buffer.write(replies.read())
sys.exit(7)
