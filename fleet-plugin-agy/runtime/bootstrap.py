"""Publish the component's exact Python bundle in a private workspace."""

import asyncio
import fcntl
import hashlib
import json
import os
import stat
import sys
import tempfile
from pathlib import Path


def check(info, mode):
    if info.st_uid != os.geteuid() or info.st_mode != mode:
        raise ValueError("unsafe agy runtime path")
    if stat.S_ISREG(mode) and info.st_nlink != 1:
        raise ValueError("linked agy runtime file")


def sync_directory(path):
    fd = os.open(path, os.O_DIRECTORY)
    try:
        os.fsync(fd)
    finally:
        os.close(fd)


def stage(bundle):
    root = Path.cwd() / ("fleet-agy-" + hashlib.sha256(bundle).hexdigest())
    files = json.loads(bundle)
    if files.keys() != {"worker.py", "relay.py", "native.py", "launch.py"}:
        raise ValueError("invalid agy bundle")
    if not root.exists():
        with tempfile.TemporaryDirectory(dir=".") as temp:
            for name, source in files.items():
                with (Path(temp) / name).open("xb") as file:
                    file.write(source.encode())
                    file.flush()
                    os.fsync(file.fileno())
            sync_directory(temp)
            os.rename(temp, root)
            sync_directory(root.parent)
    check(root.lstat(), stat.S_IFDIR | 0o700)
    if {item.name for item in root.iterdir()} != files.keys():
        raise ValueError("unexpected agy runtime contents")
    for name, source in files.items():
        path = root / name
        info = path.lstat()
        check(info, stat.S_IFREG | 0o600)
        data = source.encode()
        if info.st_size != len(data) or path.read_bytes() != data:
            raise ValueError("modified agy runtime file")
    return root


os.umask(0o077)
bundle = sys.stdin.buffer.readline()
try:
    lock = os.open("agy.lock", os.O_CREAT | os.O_RDWR | os.O_NOFOLLOW, 0o600)
    check(os.fstat(lock), stat.S_IFREG | 0o600)
    try:
        fcntl.flock(lock, fcntl.LOCK_EX | fcntl.LOCK_NB)
    except BlockingIOError:
        sys.exit(2)
    sys.path.insert(0, str(stage(bundle)))
except ValueError:
    sys.exit(3)
except OSError:
    sys.exit(4)
import worker

asyncio.run(worker.serve(lock))
