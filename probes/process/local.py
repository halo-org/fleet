"""Run both real wrappers without HTTP, including a completely stopped reader."""

import base64
import os
from pathlib import Path
import resource
import subprocess
import tempfile
import time

from fixture import BOOT, HERE, ROOT

RUN = (HERE / "run.py").read_bytes() + b'\0'
CONTROL = (HERE / "control.py").read_bytes() + b'\0'
SCRIPT = (ROOT / "fleet-plugin-sprites/src/exec.rs").read_text().split('const SCRIPT: &str = r#"')[1].split('"#;')[0]


def launch(root, op, payload):
    if op == "old":
        args = ["bash", "-c", SCRIPT, "bash"]
    else:
        payload = (RUN if op == "fixed" else CONTROL) + payload
        args = ["python3", "-I", "-c", BOOT, op, str(len(payload))]
    proc = subprocess.Popen(args, cwd=root, stdin=subprocess.PIPE, stdout=subprocess.PIPE,
                            stderr=subprocess.PIPE, env={"PATH": "/usr/bin:/bin", "TMPDIR": str(root)})
    proc.stdin.write(payload)
    proc.stdin.close()
    return proc


def command(script, ident="", timeout="10.000", limit=4096):
    fields = [timeout, str(limit), ".", "0", "3", "bash", "-c", script, ident, ""]
    return "\0".join(fields).encode()


def check(root):
    for _ in range(2):
        cancel = launch(root, "cancel", b"1\0")
        assert cancel.stdout.read() == b"K\n" and cancel.wait(timeout=3) == 0
    late = launch(root, "fixed", command("touch late", "1"))
    assert late.wait(timeout=3) != 0 and not (root / "late").exists()

    missing = launch(root, "fixed", command("", "5").replace(b'bash\0', b'./missing\0'))
    records = missing.stdout.read().splitlines()
    assert missing.wait(timeout=3) == 0 and records[1].startswith(b'e0:')
    assert records[-1].startswith(b'X127:0:')

    signal = launch(root, "fixed", command('kill -TERM $$', "2"))
    assert signal.stdout.read() == b"R\nX143:0:0\n" and signal.wait(timeout=3) == 0

    script = 'echo $$ >pid; (sleep 1; touch escaped) & exec yes'
    blocked = launch(root, "fixed", command(script, "3", "0.400"))
    time.sleep(1.5)
    pid = int((root / "pid").read_text())
    # Leader waitable (or gone), group stopped, terminal not delivered yet.
    state = Path(f"/proc/{pid}/stat")
    assert not state.exists() or state.read_text().split()[2] == "Z"
    assert blocked.poll() is None and not (root / "escaped").exists()
    result = blocked.stdout.read()
    assert blocked.wait(timeout=3) == 0
    assert result.splitlines()[-1].startswith(b'Xtimeout:')
    print("late start fenced, repeated cancel, missing program, signal exit, blocked timeout: OK")


def cpu():
    usage = resource.getrusage(resource.RUSAGE_CHILDREN)
    return usage.ru_utime + usage.ru_stime


def compare(root):
    size = 8 * 1024 * 1024
    script = f"head -c {size} /dev/zero; head -c {size} /dev/zero >&2"
    for op, limit in [("old", 4096), ("old", size), ("fixed", 2**63 - 1)]:
        before, start = cpu(), time.monotonic()
        proc = launch(root, op, command(script, "4" if op == "fixed" else "", limit=limit))
        total = 0
        counts = {b'o': 0, b'e': 0}
        for line in proc.stdout:
            total += len(line)
            if op == "fixed" and line[:1] in counts:
                prefix, payload = line.rstrip().split(b':')
                kind = prefix[:1]
                assert int(prefix[1:]) == counts[kind]
                counts[kind] += len(base64.b64decode(payload, validate=True))
        assert proc.wait(timeout=5) == 0, proc.stderr.read()
        if op == "fixed":
            assert counts == {b'o': size, b'e': size}
            assert line == f"X0:{size}:{size}\n".encode()
        print(op, "limit", limit, "body", total, "bytes, children CPU %.3fs, wall %.3fs" %
              (cpu() - before, time.monotonic() - start))


if __name__ == "__main__":
    if not __debug__:
        raise RuntimeError("enable assertions")
    with tempfile.TemporaryDirectory() as tmp:
        check(Path(tmp))
        compare(Path(tmp))
