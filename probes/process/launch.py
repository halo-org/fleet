"""Fixed python3 -I -S -c argument. Only stdin varies between executions."""

import fcntl
import os
import queue
import re
import select
import signal
import struct
import subprocess
import termios
import threading
import time


def read(n):
    data = bytearray()
    while len(data) < n:
        chunk = os.read(0, n - len(data))
        if not chunk:
            raise EOFError
        data.extend(chunk)
    return bytes(data)


def write(data):
    while data:
        data = data[os.write(2, data):]


def drain(pipe):
    while chunk := os.read(pipe.fileno(), 32768):
        write(struct.pack('>H', len(chunk)) + chunk)
    pipe.close()


class Capture:
    def __init__(self, channel, limit):
        self.channel = channel
        self.keep = limit // 2
        self.preview = limit - self.keep
        self.tail = bytearray()
        self.count = 0

    def read(self, pipe, size, output):
        data = os.read(pipe.fileno(), size)
        if not data:
            pipe.close()
            return 0
        head = min(self.preview, len(data))
        if head:
            output.put(struct.pack('>BH', self.channel, head) + data[:head])
            self.preview -= head
        self.count += len(data) - head
        self.tail.extend(data[head:])
        if len(self.tail) > max(65536, 2 * self.keep):
            del self.tail[:len(self.tail) - self.keep]
        return len(data)

    def finish(self):
        omitted = self.count - self.keep
        if omitted > 0:
            write(struct.pack('>BHQ', self.channel, 0, omitted))
        tail = self.tail[max(0, len(self.tail) - self.keep):]
        for i in range(0, len(tail), 32768):
            chunk = tail[i:i + 32768]
            write(struct.pack('>BH', self.channel, len(chunk)) + chunk)


class Bounded:
    def __init__(self, child, limit):
        self.streams = {child.stdout: Capture(1, limit), child.stderr: Capture(2, limit)}
        self.opened = list(self.streams)
        self.output = queue.SimpleQueue()
        self.flushed = False
        self.sender = threading.Thread(target=self.send, daemon=True)
        self.sender.start()

    def send(self):
        for record in iter(self.output.get, None):
            write(record)
        self.flushed = True

    def pump(self, timeout):
        ready, _, _ = select.select(self.opened, [], [], timeout)
        for pipe in ready:
            if not self.streams[pipe].read(pipe, 32768, self.output):
                self.opened.remove(pipe)

    def finish(self):
        for pipe in self.opened:
            size, = struct.unpack('i', fcntl.ioctl(pipe, termios.FIONREAD, bytes(4)))
            while size:
                n = self.streams[pipe].read(pipe, min(size, 32768), self.output)
                if not n:
                    raise EOFError
                size -= n
            pipe.close()
        self.output.put(None)
        self.sender.join()
        if not self.flushed:
            raise IOError
        for stream in self.streams.values():
            stream.finish()


def exists(path):
    try:
        os.lstat(path)
        return True
    except FileNotFoundError:
        return False


def launch(fields, active, stop):
    timeout, mode, cwd, count, *args = fields
    limit = int(mode) - 1
    if not -1 <= limit < 2**63:
        raise ValueError
    n = int(count)
    env = os.environb.copy()
    env.update(pair.split(b'=', 1) for pair in args[:n])
    argv = args[n + 1:]
    if not argv or len(argv) != int(args[n]):
        raise ValueError
    os.mkdir(active, 0o700)
    try:
        if exists(stop):
            raise InterruptedError
        end = time.monotonic() + float(timeout)
        child = subprocess.Popen([b'/usr/bin/env', b'--', *argv], cwd=cwd, env=env,
                                 start_new_session=True, stderr=subprocess.PIPE,
                                 stdout=subprocess.PIPE if limit >= 0 else None)
    except BaseException:
        os.rmdir(active)
        raise

    try:
        bounded = Bounded(child, limit) if limit >= 0 else None
        if not bounded:
            thread = threading.Thread(target=drain, args=(child.stderr,))
            thread.start()
        while True:
            if bounded:
                code = child.poll()
                if code is not None:
                    break
            remaining = end - time.monotonic()
            if remaining <= 0 or exists(stop):
                os.killpg(child.pid, signal.SIGKILL)
                code = child.wait()
                if remaining <= 0:
                    code = 256
                break
            interval = min(remaining, 0.05)
            if bounded:
                bounded.pump(interval)
            else:
                try:
                    code = child.wait(interval)
                    break
                except subprocess.TimeoutExpired:
                    pass
    except BaseException:
        if child.returncode is None:
            os.killpg(child.pid, signal.SIGKILL)
            child.wait()
        raise
    finally:
        if child.returncode is not None:
            os.rmdir(active)
    signal.alarm(10)
    if bounded:
        bounded.finish()
    else:
        thread.join()
        if not child.stderr.closed:
            raise IOError
    write(struct.pack('>BH' if bounded else '>HH', 0, 128 - code if code < 0 else code))


def main():
    signal.alarm(10)
    size = int.from_bytes(read(4), 'big')
    if not 0 < size <= 1024 * 1024:
        raise ValueError
    *fields, key, tail = read(size).split(b'\0')
    if tail or not re.fullmatch(b'[0-9a-f]{32}-[0-9a-f]{64}', key):
        raise ValueError
    signal.alarm(0)
    active = b'/tmp/fleet-ws-' + key
    stop = active + b'.stop'
    if fields:
        pid = os.fork()
        if pid:
            _, status = os.waitpid(pid, 0)
            raise SystemExit(0 if status == 0 else 1)
        os.setsid()
        launch(fields, active, stop)
    else:
        os.makedirs(stop, mode=0o700, exist_ok=True)
        end = time.monotonic() + 3
        while exists(active):
            if time.monotonic() >= end:
                raise TimeoutError
            time.sleep(0.02)


try:
    main()
except Exception:
    raise SystemExit(1) from None
