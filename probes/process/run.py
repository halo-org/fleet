"""Linux child supervisor. One writer for both output pipes and the outcome."""

import base64
import fcntl
import os
from pathlib import Path
import select
import shutil
import signal
import socket
import struct
import subprocess
import sys
import termios
from time import monotonic

BLOCK = 32768
stopping = False


def stop(signum, frame):
    global stopping
    stopping = True


def kill(child):
    try:
        os.killpg(child.pid, signal.SIGKILL)
    except ProcessLookupError:
        pass


def supervise(child, directory, listener, timeout, data):
    deadline = monotonic() + timeout
    fence = directory.with_suffix(".stop")
    heartbeat = monotonic() + 10
    pending = memoryview(b"R\n")
    inputs = memoryview(data)
    outputs = {child.stdout: "o", child.stderr: "e"}
    counts = {"o": 0, "e": 0}
    remaining = None
    timed_out = False
    terminal = False
    writer = None
    sequence = 0
    for fd in (1, child.stdin.fileno(), child.stdout.fileno(), child.stderr.fileno()):
        os.set_blocking(fd, False)
    if not listener and not inputs:
        child.stdin.close()

    while True:
        now = monotonic()
        if stopping or fence.exists():
            raise InterruptedError("cancelled")
        if remaining is None:
            # Keep the leader waitable until cleanup so its group ID cannot be reused.
            if os.waitid(os.P_PID, child.pid, os.WEXITED | os.WNOHANG | os.WNOWAIT):
                # Don't wait for EOF from a background process inheriting the pipes.
                remaining = {}
                for pipe in list(outputs):
                    size, = struct.unpack("I", fcntl.ioctl(pipe, termios.FIONREAD, bytes(4)))
                    if size:
                        remaining[pipe] = size
                    else:
                        del outputs[pipe]
                child.stdin.close()
                deadline = now + 8
            elif now >= deadline and not timed_out:
                timed_out = True
                kill(child)
                deadline = now + 2
            elif now >= deadline:
                raise TimeoutError("child did not exit")
        elif now >= deadline:
            raise TimeoutError("output stalled")

        if not pending:
            if terminal:
                return
            if remaining is not None and not outputs:
                code = child.wait()
                status = "timeout" if timed_out else str(code if code >= 0 else 128 - code)
                pending = memoryview(f"X{status}:{counts['o']}:{counts['e']}\n".encode())
                terminal = True
            elif now >= heartbeat:
                pending = memoryview(b".\n")

        reads = [] if pending else list(outputs)
        writes = [1] if pending else []
        if not child.stdin.closed:
            if inputs:
                writes.append(child.stdin)
            elif listener:
                reads.append(writer or listener)
        delay = min(0.05, max(0, deadline - now))
        ready, writable, _ = select.select(reads, writes, [], delay)
        if 1 in writable:
            pending = pending[os.write(1, pending):]
            heartbeat = monotonic() + 10
        if listener in ready:
            writer, _ = listener.accept()
            writer.setblocking(False)
            continue
        if writer in ready:
            packet = writer.recv(BLOCK + 9)
            if not 8 <= len(packet) <= BLOCK + 8 or int.from_bytes(packet[:8], 'big') != sequence:
                raise ValueError("invalid stdin sequence")
            inputs = memoryview(packet)[8:]
            if not inputs:
                child.stdin.close()
        ack = b"K"
        if child.stdin in writable:
            try:
                inputs = inputs[os.write(child.stdin.fileno(), inputs):]
            except BrokenPipeError:
                child.stdin.close()
                inputs = memoryview(b'')
                ack = b"C"
            if not listener and not inputs:
                child.stdin.close()
        if writer and not inputs and (writer in ready or child.stdin in writable):
            try:
                writer.sendall(ack)
            except (BrokenPipeError, ConnectionResetError):
                pass  # helper already timed out; cancellation is independent
            writer.close()
            writer = None
            sequence += 1
        pipe = next((p for p in ready if p in outputs), None)
        if pipe is not None:
            limit = BLOCK if remaining is None else min(BLOCK, remaining[pipe])
            chunk = os.read(pipe.fileno(), limit)
            tag = outputs.pop(pipe)
            if chunk:
                pending = memoryview(f"{tag}{counts[tag]}:".encode() + base64.b64encode(chunk) + b"\n")
                counts[tag] += len(chunk)
                if remaining is not None:
                    remaining[pipe] -= len(chunk)
                if remaining is None or remaining[pipe]:
                    outputs[pipe] = tag  # round robin


def run(payload, interactive):
    fields = payload.split(b'\0', 4)
    timeout, _, cwd, env_count, rest = fields
    env = os.environb.copy()
    *values, argc, rest = rest.split(b'\0', int(env_count) + 1)
    for item in values:
        name, value = item.split(b'=', 1)
        env[name] = value
    *argv, ident, data = rest.split(b'\0', int(argc) + 1)
    if not ident.isdigit() or (interactive and data):
        raise ValueError("bad request")
    directory = Path(os.environ.get("TMPDIR", "/tmp")) / ("fleet-p-" + ident.decode())
    directory.mkdir(mode=0o700)
    try:
        lock = os.open(directory, os.O_DIRECTORY)
        fcntl.flock(lock, fcntl.LOCK_EX)
        if stopping or directory.with_suffix(".stop").exists():
            raise InterruptedError("fenced")
        listener = None
        if interactive:
            listener = socket.socket(socket.AF_UNIX, socket.SOCK_SEQPACKET)
            listener.bind(str(directory / "in"))
            listener.listen(1)
        pipe = subprocess.PIPE
        child = subprocess.Popen([b"/usr/bin/env", b"--", *argv], cwd=cwd, env=env,
                                 start_new_session=True, stdin=pipe, stdout=pipe,
                                 stderr=pipe, bufsize=0)
        try:
            supervise(child, directory, listener, float(timeout), data)
        finally:
            if child.returncode is None:
                kill(child)
                child.wait(timeout=2)
    finally:
        shutil.rmtree(directory)


for sig in (signal.SIGHUP, signal.SIGTERM, signal.SIGINT):
    signal.signal(sig, stop)
run(payload, sys.argv[1] == 'interactive')
