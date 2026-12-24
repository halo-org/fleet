"""Run synchronously with the Node owner's open workspace directory on fd 3."""

import ctypes
import fcntl
import os
import re
import sys
import tempfile

ROOT = 3
LOCK = 'agy.lock'
RENAME_NOREPLACE = 1


def check_directory(path):
    info = os.lstat(path)
    if info.st_uid != os.geteuid() or info.st_mode != 0o40700:
        sys.exit(5)


def publish(current):
    # Never rename over an empty legacy lock, even on concurrent first use.
    libc = ctypes.CDLL(None, use_errno=True)
    with tempfile.TemporaryDirectory(prefix='.agy-lock-', dir='.') as temp:
        os.mkdir(f'{temp}/{current}', 0o700)
        os.fsync(os.open(temp, os.O_DIRECTORY))
        if libc.renameat2(ROOT, os.fsencode(temp), ROOT, os.fsencode(LOCK), RENAME_NOREPLACE):
            error = ctypes.get_errno()
            raise OSError(error, os.strerror(error))
        os.fsync(ROOT)


def claim():
    group = os.getpgrp()
    if group <= 1 or group != os.getppid():
        sys.exit(6)
    try:
        fcntl.flock(ROOT, fcntl.LOCK_EX | fcntl.LOCK_NB)
    except BlockingIOError:
        sys.exit(2)

    namespace = os.stat('/proc/self/ns/pid').st_ino
    prefix = f'fleet-v1-{namespace}-'
    current = prefix + str(group)
    try:
        check_directory(LOCK)
    except FileNotFoundError:
        return publish(current)

    entries = os.listdir(LOCK)
    if len(entries) != 1:
        sys.exit(5)
    match = re.fullmatch(prefix + '([1-9][0-9]{0,6})', entries[0])
    if not match or int(match[1]) <= 1:
        sys.exit(5)
    previous = f'{LOCK}/{entries[0]}'
    check_directory(previous)
    if os.listdir(previous):
        sys.exit(5)
    # A grandchild can close inherited descriptors. Veto admission while any
    # member of the previous group remains, even after its leader is gone.
    try:
        os.killpg(int(match[1]), 0)
    except ProcessLookupError:
        pass
    else:
        sys.exit(2)
    os.rename(previous, f'{LOCK}/{current}')
    os.fsync(os.open(LOCK, os.O_DIRECTORY))


try:
    claim()
except FileExistsError:
    sys.exit(5)
except (OSError, AttributeError):
    sys.exit(4)
