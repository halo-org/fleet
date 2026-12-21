"""One local Bash process per fixed request. No HTTP or sockets."""

import os
import subprocess
import tempfile
import time
from concurrent.futures import ThreadPoolExecutor
from pathlib import Path


HERE = Path(__file__).resolve().parent
LARGE = bytes(range(256)) * 8192


def run(script, data=b'', *, mode='open', ms=4000):
    # A fully received request, independent of the response pipe.
    with tempfile.TemporaryFile() as body:
        body.write(data)
        body.seek(0)
        return subprocess.Popen(
            ['bash', HERE / 'run.sh', 'test', str(ms), mode, 'bash', '-c', script],
            stdin=body, stdout=subprocess.PIPE,
        )


def send(data=b'', op='write', size=None):
    length = len(data) if size is None else size
    return subprocess.run(
        ['bash', HERE / 'send.sh', 'test', op, str(length)],
        input=data, capture_output=True, timeout=2,
    ).returncode


def finish(proc, expected=0):
    output, _ = proc.communicate(timeout=6)
    assert proc.returncode == expected, proc.returncode
    assert not Path('post-test').exists()
    return output


def fixed():
    with run('cat; exit 17', LARGE, mode='fixed') as p:
        assert finish(p, 17) == LARGE


def prompt():
    with run('read q; echo "$q $$"; read a; echo "$a"; cat', b'challenge\n') as p:
        challenge, pid = p.stdout.readline().split()
        assert challenge == b'challenge'
        assert send(b'answer-' + pid + b'\n') == 0
        assert p.stdout.readline() == b'answer-' + pid + b'\n'
        assert send(b'last', 'eof') == 0
        assert finish(p) == b'last'
    assert send(b'late') == 3
    assert not Path('post-test').exists()


def large():
    with run('echo ready; cat', LARGE) as p, ThreadPoolExecutor(1) as pool:
        assert p.stdout.readline() == b'ready\n'
        # Drain while writing: the command echoes more than either pipe holds.
        writer = pool.submit(send, LARGE[::-1], 'eof')
        assert finish(p) == LARGE + LARGE[::-1]
        assert writer.result() == 0


def half_close():
    with run('echo ready; cat; echo done; sleep .2') as p:
        assert p.stdout.readline() == b'ready\n'
        assert send(b'short', 'eof', size=8) == 4
        assert send(b'er\n') == 0
        assert p.stdout.readline() == b'shorter\n'
        assert send(op='eof') == 0
        assert p.stdout.readline() == b'done\n'
        assert send(b'late') == 3
        assert finish(p) == b''


def blocked():
    for close in ['', 'exec 0<&-;']:
        with run(close + ' echo ready; sleep 10', ms=1400) as p:
            assert p.stdout.readline() == b'ready\n'
            start = time.monotonic()
            assert send(LARGE) == 124
            assert time.monotonic() - start < 1.35
            assert finish(p, 124) == b''


def cleanup():
    with subprocess.Popen(
        ['bash', HERE / 'run.sh', 'test', '250', 'open', 'sleep', '10'],
        stdin=subprocess.PIPE,
    ) as p:
        assert p.wait(timeout=1) == 124
        assert not Path('post-test').exists()
    with run('sleep 10 & echo done', LARGE) as p:
        assert finish(p) == b'done\n'
    with run('echo ready; cat', LARGE, ms=250) as p:
        assert p.stdout.readline() == b'ready\n'
        # Stop draining the response while both directions are under pressure.
        assert p.wait(timeout=1) == 124
        assert not Path('post-test').exists()


def group():
    with run('(sleep .5; touch escaped) & echo ready; cat; wait', ms=250) as p:
        assert p.stdout.readline() == b'ready\n'
        assert send(op='eof') == 0
        assert finish(p, 124) == b''
    time.sleep(.35)
    assert not Path('escaped').exists()


def disconnect():
    for kill in [False, True]:
        with run('echo ready; if ! read line; then touch false-eof; fi', ms=300) as p:
            assert p.stdout.readline() == b'ready\n'
            p.stdout.close()
            if kill:
                p.kill()
            assert p.wait(timeout=1) == (-9 if kill else 124)
            time.sleep(.45 if kill else .05)
            assert not Path('false-eof').exists()
            assert not Path('post-test').exists()


def main():
    if not __debug__:
        raise RuntimeError('Run without -O')
    with tempfile.TemporaryDirectory() as root:
        os.chdir(root)
        os.environ.clear()
        os.environ.update(PATH='/usr/bin:/bin', TMPDIR=root)
        for test in [fixed, prompt, large, half_close, blocked, cleanup, group, disconnect]:
            test()
            print('PASS', test.__name__)


if __name__ == '__main__':
    main()
