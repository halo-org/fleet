"""Staged stand-in for a line-oriented CLI, not a login or model call."""

import os
import secrets
import sys
import time

mode, token = sys.argv[1:]
assert token == os.environ['TOKEN'] == "quote'\"$()`=\n&%é"
assert os.environ['WORKSPACE'] == 'fixture'
assert 'SPRITES_TOKEN' not in os.environ
assert os.getcwd().endswith('/probes/process')
if mode in ('late', 'truncated'):
    print('started', flush=True)
    sys.exit(0)
if mode not in ('blocked', 'live', 'orphan', 'launcher-lost', 'deadline'):
    assert sys.stdin.buffer.readline() == b'prompt\n'
if mode in ('early', 'bad'):
    sys.exit(9)
if mode == 'status':
    sys.exit(124)
if mode in ('resume', 'wrong', 'expired'):
    assert sys.stdin.buffer.read() == b''
    sys.stderr.buffer.write(bytes(range(256)))
    print('résumé done')
    sys.exit(0)
if mode != 'duplex':
    if mode == 'after-eof':
        assert sys.stdin.buffer.read() == b''
    pid = os.fork()
    if not pid:
        time.sleep(30)
        os._exit(8)
    print(os.getpid(), pid, flush=True)
    if mode in ('blocked', 'live'):
        while True:
            os.write(2, b'x' * 32768)
    time.sleep(30)
    sys.exit(8)

sys.stderr.buffer.write(bytes(range(256)) * 4096)
sys.stderr.buffer.flush()
nonce = secrets.token_hex(16)
print(nonce, flush=True)
assert sys.stdin.buffer.readline() == (nonce + '\n').encode()
assert sys.stdin.buffer.read() == bytes(range(256)) * 384
print('done', flush=True)
