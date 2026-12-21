"""Fixed python3 -I -S -c argument. Only stdin varies between executions."""

import os
import re
import signal
import struct
import subprocess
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


def exists(path):
    try:
        os.lstat(path)
        return True
    except FileNotFoundError:
        return False


def launch(fields, active, stop):
    timeout, _, cwd, count, *args = fields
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
                                 start_new_session=True, stderr=subprocess.PIPE)
    except BaseException:
        os.rmdir(active)
        raise

    try:
        thread = threading.Thread(target=drain, args=(child.stderr,))
        thread.start()
        while True:
            remaining = end - time.monotonic()
            if remaining <= 0 or exists(stop):
                os.killpg(child.pid, signal.SIGKILL)
                code = child.wait()
                if remaining <= 0:
                    code = 256
                break
            try:
                code = child.wait(min(remaining, 0.05))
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
    thread.join()
    if not child.stderr.closed:
        raise IOError
    write(struct.pack('>HH', 0, 128 - code if code < 0 else code))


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
