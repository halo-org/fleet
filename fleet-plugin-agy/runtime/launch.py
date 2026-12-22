"""Tie agy to its owner even when the backend kills only the workspace child."""

import ctypes
import os
import signal
import sys

PR_SET_PDEATHSIG = 1
if ctypes.CDLL(None).prctl(PR_SET_PDEATHSIG, signal.SIGKILL, 0, 0, 0) != 0:
    sys.exit("cannot bind agy to its owner")
if os.getppid() != int(sys.argv[1]):
    sys.exit("agy owner exited")
os.execv(sys.argv[2], sys.argv[2:])
