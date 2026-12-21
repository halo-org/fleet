"""Offline Linux checks at the actual launcher pipes. Run under timeout."""

import fcntl
import io
import os
from pathlib import Path
import secrets
import struct
import subprocess
import tempfile
import termios
import time


LAUNCH = ['/usr/bin/python3', '-I', '-S', '-c', Path(__file__).with_name('launch.py').read_text()]
ENV = {'PATH': '/usr/bin:/bin'}
PIPE = subprocess.PIPE


def header(*fields):
    data = b''.join(str(field).encode() + b'\0' for field in fields)
    return struct.pack('>I', len(data)) + data


def start(source, limit, deadline=8, cwd='.'):
    key = secrets.token_hex(16) + '-' + secrets.token_hex(32)
    child = ['/usr/bin/python3', '-I', '-S', '-c', 'import os, time\n' + source]
    p = subprocess.Popen(LAUNCH, stdin=PIPE, stdout=PIPE, stderr=PIPE, env=ENV, bufsize=0)
    fcntl.fcntl(p.stderr, fcntl.F_SETPIPE_SZ, 4096)
    mode = 0 if limit is None else limit + 1
    p.stdin.write(header(deadline, mode, cwd, 0, len(child), *child, key))
    return p, key


def check(p, limit, expected, code, preview=b''):
    stdout, records = p.communicate(timeout=10)
    assert p.returncode == 0 and not stdout
    wire = io.BytesIO(preview + records)
    outputs = [bytearray(), bytearray()]
    gaps = [None, None]
    while True:
        channel, n = struct.unpack('>BH', wire.read(3))
        if not channel:
            assert n == code and wire.read() == b''
            break
        assert channel in (1, 2)
        i = channel - 1
        if n:
            outputs[i].extend(wire.read(n))
        else:
            assert gaps[i] is None
            gaps[i] = (len(outputs[i]), struct.unpack('>Q', wire.read(8))[0])
    head = limit - limit // 2
    for data, kept, gap in zip(expected, outputs, gaps):
        if len(data) > limit:
            assert gap == (head, len(data) - limit)
            assert kept == data[:head] + data[len(data) - limit // 2:]
        else:
            assert gap is None and kept == data
    return wire.tell()


def interactive(limit):
    p, _ = start('''
os.write(1, b'READY')
assert os.read(0, 1) == b'!' and not os.read(0, 1)
os.write(2, bytes(range(256)))
os.write(1, b'discardedLAST')
os._exit(124)
''', limit)
    if limit is None:
        assert p.stdout.read(5) == b'READY'
        out, err = p.communicate(b'!', timeout=3)
        assert p.returncode == 0 and out == b'discardedLAST'
        assert err == b'\x01\x00' + bytes(range(256)) + struct.pack('>HH', 0, 124)
    else:
        preview = p.stderr.read(8)
        assert preview == b'\x01\x00\x05READY'
        p.stdin.write(b'!')
        check(p, limit, [b'READYdiscardedLAST', bytes(range(256))], 124, preview)


def wait_until(condition, seconds=3):
    end = time.monotonic() + seconds
    while not condition():
        assert time.monotonic() < end
        time.sleep(0.01)


def blocked(cancel):
    with tempfile.TemporaryDirectory() as cwd:
        p, key = start('''
for i in (1, 2):
    os.write(i, bytes([i]) * 1048576 + b'LAST')
with open('pid', 'w') as f:
    print(os.getpid(), file=f)
time.sleep(20)
''', 65536, 8 if cancel else 2, cwd)
        marker = Path(cwd, 'pid')
        active = Path('/tmp/fleet-ws-' + key)
        wait_until(lambda: marker.exists() and marker.stat().st_size)
        pid = int(marker.read_text())
        assert active.exists() and Path(f'/proc/{pid}').exists()
        assert struct.unpack('i', fcntl.ioctl(p.stderr, termios.FIONREAD, bytes(4)))[0] > 0
        if cancel:
            subprocess.run(LAUNCH, input=header(key), env=ENV, timeout=4, check=True)
            Path(str(active) + '.stop').rmdir()
        wait_until(lambda: not active.exists())
        assert not Path(f'/proc/{pid}').exists() and p.poll() is None
        data = [bytes([i]) * 1048576 + b'LAST' for i in (1, 2)]
        check(p, 65536, data, 137 if cancel else 256)


interactive(None)
interactive(9)
for limit in (0, 1, 2, 255, 256, 257, 513):
    p, _ = start('os.write(1, bytes(range(256))); os.write(2, bytes(range(256))[::-1])', limit)
    check(p, limit, [bytes(range(256)), bytes(range(256))[::-1]], 0)

p, _ = start('''
for _ in range(512):
    os.write(1, bytes(range(256)) * 256)
    os.write(2, b'x' * 65536)
''', 4096)
size = check(p, 4096, [bytes(range(256)) * 131072, b'x' * 33554432], 0)
print('64 MiB across both streams ->', size, 'framed bytes')

with tempfile.TemporaryDirectory() as cwd:
    p, _ = start('''
pid = os.fork()
if not pid:
    for _ in range(500):
        if os.path.exists('release'):
            open('ack', 'w').close()
            break
        time.sleep(0.01)
    os._exit(0)
os.write(1, b'parent')
os._exit(7)
''', 5, cwd=cwd)
    check(p, 5, [b'parent', b''], 7)
    Path(cwd, 'release').touch()
    wait_until(lambda: Path(cwd, 'ack').exists())

blocked(False)
blocked(True)
print('PASS raw duplex, bounded preview, binary limits, volume, inherited pipes, blocked timeout and cancel')
