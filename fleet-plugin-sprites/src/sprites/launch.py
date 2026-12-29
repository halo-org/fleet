"""One Sprites exec owns the process. WebSocket exec also carries stdin."""

from contextlib import nullcontext, suppress
import base64
import collections
import fcntl
import os
import re
import select
import signal
import socket
import struct
import subprocess
import sys
import termios
import threading
import time


def receive(server, stdin):
    with suppress(OSError), stdin:
        while not stdin.closed:
            conn, _ = server.accept()
            with conn, suppress(OSError):
                kind = conn.recv(1)
                if kind == b'e':
                    stdin.close()
                elif kind == b'd':
                    while data := conn.recv(32768):
                        stdin.write(data)
                    stdin.flush()
                else:
                    continue
                conn.sendall(b'1')


class Records(collections.deque):
    def __init__(self, reattach):
        self.digest = os.urandom(32).hex().encode() if reattach else None
        super().__init__([b'ready ' + self.digest + b'\n' if reattach else b'ready\n'])

    def chain_record(self, line):
        if self.digest is None:
            return line
        import hashlib
        self.digest = hashlib.sha256(self.digest + line).hexdigest().encode()
        return self.digest + b' ' + line

    def append(self, line):
        super().append(self.chain_record(line))


class Pipe:
    def __init__(self, channel, limit):
        self.channel = channel
        self.head = None if limit < 0 else limit - limit // 2
        self.keep = max(0, limit // 2)
        self.count = 0
        self.tail = bytearray()

    def record(self, data):
        return self.channel + base64.b64encode(data) + b'\n'

    def capture(self, data, pending):
        if self.head is None:
            pending.append(self.record(data))
            return
        n = min(self.head, len(data))
        if n:
            pending.append(self.record(data[:n]))
            self.head -= n
        self.count += len(data) - n
        self.tail.extend(data[n:])
        if len(self.tail) > max(65536, 2 * self.keep):
            del self.tail[:len(self.tail) - self.keep]

    def finish(self):
        if self.count > self.keep:
            yield self.channel + b'-%d\n' % (self.count - self.keep)
        tail = self.tail[max(0, len(self.tail) - self.keep):]
        for i in range(0, len(tail), 32768):
            yield self.record(tail[i:i + 32768])


def supervise(child, deadline, stop, pipes, pending, bounded):
    opened = list(pipes)
    os.set_blocking(1, False)
    heartbeat = time.monotonic() + 10
    while child.poll() is None:
        now = time.monotonic()
        expired = deadline is not None and now >= deadline
        if expired or os.path.lexists(stop) or (OWNER is not None and os.getppid() != OWNER):
            os.killpg(child.pid, signal.SIGKILL)
            child.wait()
            if expired:
                return 256
            break
        if now >= heartbeat and not pending:
            pending.append(b'.\n')
        wait = min(.05, deadline - now) if deadline is not None else .05
        ready, writable, _ = select.select(opened if bounded or not pending else [],
                                           [1] if pending else [], [], wait)
        if writable:
            line = pending[0]
            written = os.write(1, line)
            if written == len(line):
                pending.popleft()
            else:
                pending[0] = line[written:]
            heartbeat = now + 10
        for pipe in ready:
            data = os.read(pipe.fileno(), 32768)
            if data:
                pipes[pipe].capture(data, pending)
            else:
                opened.remove(pipe)
                pipe.close()
    return child.returncode


def launch():
    stream = OWNER is not None
    if stream:
        size = int.from_bytes(sys.stdin.buffer.read(4), 'big')
        header = sys.stdin.buffer.read(size)
        if len(header) != size:
            raise EOFError
    else:
        header = sys.stdin.buffer.read()
    timeout, mode, cwd, count, *args, key, stdin = header.split(b'\0')
    reattach = stream and stdin == b'reattach'
    if reattach:
        stdin = b'piped'
    if stdin not in (b'closed', b'piped') or not re.fullmatch(b'[0-9a-f]{32}-[0-9a-f]{64}', key):
        raise ValueError
    if stream and stdin == b'closed' and sys.stdin.buffer.read(1):
        raise ValueError
    n = int(count)
    env = os.environb.copy()
    env[b'PWD'] = cwd
    env.update(pair.split(b'=', 1) for pair in args[:n])
    argv = args[n + 1:]
    if not argv or len(argv) != int(args[n]):
        raise ValueError
    limit = int(mode) - 1
    active = b'/tmp/fleet-exec-' + key
    stop = active + b'.stop'
    os.mkdir(active, 0o700)
    os.chdir(active)
    lock = os.open('.', os.O_RDONLY)
    try:
        fcntl.flock(lock, fcntl.LOCK_EX)
        if os.path.lexists(stop):
            raise InterruptedError('command cancelled before launch')
        with socket.socket(socket.AF_UNIX) if not stream and stdin == b'piped' else nullcontext() as server:
            if stream:
                # No child data before ready. Leave the pipe itself for the child.
                reader = 0
            else:
                reader, writer = os.pipe()
                if server is None:
                    os.close(writer)
                else:
                    server.bind('input')
                    server.listen(1)
            deadline = time.monotonic() + float(timeout) if timeout else None
            child = subprocess.Popen(['env', '--', *argv], cwd=cwd, env=env,
                                     start_new_session=True, stdin=reader,
                                     stdout=subprocess.PIPE, stderr=subprocess.PIPE)
            try:
                os.close(reader)
                if server is not None:
                    sender = os.fdopen(writer, 'wb')
                    threading.Thread(target=receive, args=(server, sender), daemon=True).start()
                pending = Records(reattach)
                pipes = {child.stdout: Pipe(b'1 ', limit), child.stderr: Pipe(b'2 ', limit)}
                code = supervise(child, deadline, stop, pipes, pending, limit >= 0)
            finally:
                if child.returncode is None:
                    os.killpg(child.pid, signal.SIGKILL)
                    child.wait()
    finally:
        if os.path.exists('input'):
            os.unlink('input')
        os.rmdir(active)
        os.close(lock)

    # Snapshot queued bytes. Descendants can keep the pipes open indefinitely.
    os.set_blocking(1, True)
    for pipe, output in pipes.items():
        if not pipe.closed:
            size, = struct.unpack('i', fcntl.ioctl(pipe, termios.FIONREAD, bytes(4)))
            while size:
                data = os.read(pipe.fileno(), min(size, 32768))
                if not data:
                    raise EOFError
                output.capture(data, pending)
                size -= len(data)
            pipe.close()
    for line in pending:
        sys.stdout.buffer.write(line)
    for output in pipes.values():
        for line in output.finish():
            sys.stdout.buffer.write(pending.chain_record(line))
    sys.stdout.buffer.write(pending.chain_record(b'exit %d\n' % (128 - code if code < 0 else code)))
    sys.stdout.buffer.flush()


OWNER = os.getpid() if sys.argv[1:] == ['stream'] else None
pid = os.fork()
if pid:
    if OWNER is not None:
        os.close(0)
    _, status = os.waitpid(pid, 0)
    sys.exit(0 if status == 0 else 1)
os.setsid()
try:
    launch()
except Exception as error:
    with suppress(OSError):
        reason = str(error) if isinstance(error, OSError) else type(error).__name__
        os.write(1, b'error ' + reason.encode('utf-8', 'replace') + b'\n')
    os._exit(1)
os._exit(0)
