"""Local pipes only. Run with assertions enabled and a wall-clock guard."""

import base64
import os
from contextlib import contextmanager
from pathlib import Path
import resource
import signal
import statistics
import subprocess
import tempfile
import time

HERE = Path(__file__).resolve().parent
ROOT = HERE.parents[1]
ENV = {"PATH": "/usr/bin:/bin"}
NATIVE = os.environ.get("CAPTURE")
WRAPPER = [str(Path(NATIVE).resolve())] if NATIVE else [
    "python3", "-IS", "-c", (HERE / "capture.py").read_text()
]
SPRITES = "c67a8cb6b0bd6ea15ae986df2d3ecdbb30a0fc71:probes/process/"


def script(file, name):
    text = (ROOT / file).read_text()
    return text.split(f'const {name}: &str = r#"')[1].split('"#;')[0]


OLD = script("fleet-plugin-sprites/src/exec.rs", "SCRIPT")
LOG = script("fleet-plugin-tools/src/bash/background.rs", "LOG")
COLLECT = script("fleet-plugin-tools/src/bash/background.rs", "COLLECT")
RUN, CONTROL = [subprocess.check_output(["git", "show", SPRITES + name], cwd=ROOT)
                for name in ("run.py", "control.py")]
BOOT = """import sys
source, payload = sys.stdin.buffer.read().split(b'\\0', 1)
exec(source)"""


def raw(command):
    return ["bash", "-c", 'exec 2>&1; exec "$0" "$@"', "bash", "-c", command]


def capture(command, limit):
    return [*WRAPPER, str(limit), "bash", "-c", command]


def result(limit, data, report, exit_code):
    if exit_code != 0 or len(report) > 26:
        raise ValueError("wrapper failed")
    size, status = map(int, report.split())
    if (not 0 <= size < 2**64 or not -127 <= status <= 255
            or report != f"{size} {status}\n".encode() or len(data) != min(size, limit)):
        raise ValueError("invalid capture")
    split = (limit + 1) // 2 if size > limit else size
    return data[:split], size - len(data), data[split:], status


@contextmanager
def launch(root, argv, path="pipe", limit=4096, timeout=15):
    payload = b""
    if path != "pipe":
        fields = [str(timeout), str(limit), ".", "0", str(len(argv)), *argv, "", ""]
        if path == "old":
            argv = ["bash", "-c", OLD, "bash"]
        else:
            assert path == "fixed"
            fields[1] = str(2**63 - 1)
            fields[-2] = "1"
            payload = RUN + b"\0"
            argv = ["python3", "-I", "-c", BOOT, "fixed"]
        payload += "\0".join(fields).encode()
    with subprocess.Popen(argv, cwd=root, env=dict(ENV, TMPDIR=str(root)), start_new_session=True,
                          stdin=subprocess.PIPE, stdout=subprocess.PIPE, stderr=subprocess.PIPE) as p:
        try:
            p.stdin.write(payload)
            p.stdin.close()
            yield p
        finally:
            if p.poll() is None:
                os.killpg(p.pid, signal.SIGKILL)


def cancel_remote(root):
    p = subprocess.run(["python3", "-I", "-c", BOOT, "cancel"], cwd=root,
                       env=dict(ENV, TMPDIR=str(root)), input=CONTROL + b"\0" + b"1\0",
                       capture_output=True, timeout=8, check=True)
    assert p.stdout == b"K\n"


def read(p, path, preview=None, discard=False):
    # Count the supervisor response *before* decoding. No HTTP, no Wasm.
    body = 0
    counts = {b"o": 0, b"e": 0}
    data = bytearray()
    report = bytearray()
    status = None
    if path == "fixed":
        assert p.stdout.readline() == b"R\n"
        body += 2
    while True:
        block = p.stdout.readline() if path == "fixed" else p.stdout.read1(65536)
        if not block:
            break
        body += len(block)
        if path == "fixed":
            if block == b".\n":
                continue
            if block.startswith(b"X"):
                code, out, err = block[1:].split(b":")
                assert (int(out), int(err)) == (counts[b"o"], counts[b"e"])
                status = "timeout" if code == b"timeout" else int(code)
                assert not p.stdout.read()
                break
            prefix, encoded = block[:-1].split(b":")
            kind = prefix[:1]
            assert int(prefix[1:]) == counts[kind]
            block = base64.b64decode(encoded, validate=True)
            counts[kind] += len(block)
            if kind == b"e":
                report.extend(block)
                continue
        if not discard:
            data.extend(block)
        if preview and len(data) >= 5:
            assert data.startswith(b"READY")
            preview()
            preview = None
    stderr = p.stderr.read()
    outer = p.wait(timeout=5)
    if path == "fixed":
        assert outer == 0 and not stderr and status is not None, stderr
    else:
        status = outer
        report.extend(stderr)
        body += len(stderr)
    assert not preview
    return bytes(data), bytes(report), status, body


def run(root, command, limit, path="pipe", **options):
    with launch(root, capture(command, limit), path) as p:
        data, report, status, _ = read(p, path, **options)
    return result(limit, data, report, status)


def correctness(root, path):
    binary = bytes(range(256)) * 1041 + b"\xff\0\3"
    (root / "binary").write_bytes(binary)
    for limit in [0, 1, 5, 4096, 65537, len(binary) - 1, len(binary), len(binary) + 1]:
        actual = run(root, "cat binary >&2; exit 7", limit, path)
        if len(binary) <= limit:
            assert actual == (binary, 0, b"", 7)
        else:
            assert actual == (binary[:(limit + 1) // 2], len(binary) - limit,
                              binary[len(binary) - limit // 2:], 7)
    (root / "binary").unlink()
    assert run(root, "printf hi", 2**64 - 1, path) == (b"hi", 0, b"", 0)
    assert run(root, "kill -XFSZ $$", 5, path) == (b"", 0, b"", -signal.SIGXFSZ)
    assert run(root, "exit 143", 5, path) == (b"", 0, b"", 143)
    assert run(root, "printf x; kill -TERM $$", 5, path) == (b"x", 0, b"", -15)
    assert run(root, "exec >&- 2>&-; sleep .05; exit 8", 5, path) == (b"", 0, b"", 8)

    gate = root / "release"
    command = """read x && exit 2
printf RE; printf ADY >&2
while [ ! -e release ]; do sleep .01; done
printf '!-done'"""
    assert run(root, command, 10, path, preview=gate.touch) == (b"READY", 1, b"-done", 0)
    gate.unlink()
    inherited = "(sleep 2; touch late) & printf hi; exit 9"
    assert run(root, inherited, 5, path) == (b"hi", 0, b"", 9)
    assert not (root / "late").exists()
    substitution = "printf start; printf wanted > >(sleep .5; cat)"
    assert run(root, substitution, 50, path) == (b"start", 0, b"", 0)
    head, _, _, status = run(root, "printf hi; yes & sleep .02; exit 6", 4, path)
    assert head.startswith(b"hi") and status == 6
    print(path, "binary, merged preview before release, stdin EOF, exits, inherited fds: OK")


def wait_for(file):
    deadline = time.monotonic() + 5
    while not file.exists():
        assert time.monotonic() < deadline, file
        time.sleep(.01)


def controls(root):
    for data, report, code in [(b"", b"", 0), (b"x", b"2 0\n", 0), (b"", b"0 0\n", 1),
                               (b"", b"0 0", 0), (b"", b"0 0\n0 0\n", 0)]:
        try:
            result(5, data, report, code)
        except ValueError:
            continue
        raise AssertionError("accepted a damaged capture")

    # A second stage counting bytes with tee still needs pipe EOF to find the tail.
    command = "(sleep .2; printf late) & printf hi; exit 9"
    pipeline = '"$@" 2>&1 | { head -c 2; tee >(wc -c >&2) | tail -c 2; }; exit "${PIPESTATUS[0]}"'
    with launch(root, ["bash", "-c", pipeline, "bash", "bash", "-c", command]) as p:
        data, report, code, _ = read(p, "pipe")
    assert (data, int(report), code) == (b"hite", 4, 9)
    print("rejected broken results; head/tee/tail included late bytes:", data)
    locale = 'printf "%s" "${LC_CTYPE-unset}"'
    with launch(root, raw(locale)) as p:
        before = read(p, "pipe")[0]
    after = run(root, locale, 40)[0]
    if NATIVE:
        assert before == after
    print("LC_CTYPE:", before, "->", after)


def background(root):
    directory = root / "log"
    command = """echo $$ >shell; printf abc; head -c 16777216 /dev/zero; printf de >&2
touch ready; while [ ! -e release ]; do sleep .01; done; exit 7"""
    with launch(root, ["bash", "-c", LOG, "bash", "log", "-c", command]) as p:
        wait_for(root / "ready")
        size = (directory / "output.log").stat().st_size
        assert size == 16777221
        assert (directory / "pid").read_bytes() == (root / "shell").read_bytes()
        assert p.stdout.read() == b"." and p.poll() is None
        (root / "release").touch()
        assert p.wait(timeout=2) == 7
    for action in ["keep", "remove"]:
        argv = ["bash", "-c", COLLECT, "bash", "log", "5", "3", "2", action]
        with launch(root, argv) as p:
            assert read(p, "pipe")[:3] == (b"abcde", b"16777221\n", 0)
        assert directory.exists() == (action == "keep")
    print("LOG + COLLECT: live PID and", size, "log bytes; 5 returned, keep/remove OK")


def cancellation(root):
    command = """(sleep 1.5; touch leaked) & printf READY
head -c 16777216 /dev/zero; touch flooded; exec yes"""
    for path in ["pipe", "fixed"]:
        with launch(root, capture(command, 10), path) as p:
            wait_for(root / "flooded")
            (root / "flooded").unlink()
            if path == "pipe":
                assert p.stdout.read(5) == b"READY"
                os.killpg(p.pid, signal.SIGKILL)
            else:
                assert p.stdout.readline() == b"R\n"
                assert p.stdout.readline() == b"o0:UkVBRFk=\n"
                cancel_remote(root)
            assert not p.stdout.read() and p.wait(timeout=3) != 0
    cancel_remote(root)
    with launch(root, capture("touch late", 0), "fixed") as p:
        assert p.wait(timeout=3) != 0 and not (root / "late").exists()
    (root / "fleet-p-1.stop").rmdir()
    with launch(root, capture("printf READYdiscardedLAST; sleep 8", 10), "fixed", timeout=1) as p:
        assert read(p, "fixed")[:3] == (b"READY", b"", "timeout")
    time.sleep(1.6)
    assert not (root / "leaked").exists()
    print("group kill, fixed cancel during flood, replay fence, partial timeout: OK")


def disk(root):
    command = "head -c 16777216 /dev/zero; touch ready; while [ ! -e go ]; do sleep .01; done"
    for path, argv in [("old", raw(command)), ("pipe", capture(command, 4096)),
                       ("fixed", capture(command, 4096))]:
        with launch(root, argv, path) as p:
            wait_for(root / "ready")
            files = [f.stat() for f in root.rglob("*") if f.is_file()]
            logical = sum(f.st_size for f in files)
            allocated = sum(f.st_blocks * 512 for f in files)
            assert logical == (16777216 if path == "old" else 0)
            (root / "go").touch()
            assert read(p, path)[2] == 0
        print(path, "at 16 MiB gate: file bytes", logical, "allocated", allocated)
        (root / "ready").unlink()
        (root / "go").unlink()


def cpu():
    usage = resource.getrusage(resource.RUSAGE_CHILDREN)
    return usage.ru_utime + usage.ru_stime


def compare(root):
    limit = 4096
    for size, trials in [(0, 5), (64 * 1024 * 1024, 3)]:
        command = f"printf abc; head -c {size} /dev/zero; printf de >&2" if size else ":"
        for path, wrapper in [("pipe", False), ("pipe", True), ("old", False),
                              ("fixed", False), ("fixed", True)]:
            argv = capture(command, limit) if wrapper else raw(command)
            samples = []
            for _ in range(trials):
                start, before = time.monotonic(), cpu()
                with launch(root, argv, path) as p:
                    data, report, status, body = read(p, path, discard=not wrapper and path != "old")
                samples.append((body, (cpu() - before) * 1000, (time.monotonic() - start) * 1000))
                assert status == 0
                if wrapper:
                    actual = result(limit, data, report, status)
                    expected = (b"abc" + bytes(2045), size + 5 - limit, bytes(2046) + b"de", 0)
                    assert actual == (expected if size else (b"", 0, b"", 0))
                elif path == "old":
                    assert data.startswith(f"exit 0\n{size + 5 if size else 0}\n".encode())
                else:
                    assert body >= size
            medians = [round(statistics.median(column)) for column in zip(*samples)]
            print(size, path, "source" if wrapper else "baseline", "body, child CPU ms, wall ms:", *medians)


if __name__ == "__main__":
    if not __debug__:
        raise RuntimeError("enable assertions")
    for check in [lambda root: correctness(root, "pipe"), lambda root: correctness(root, "fixed"),
                  controls, background, cancellation, disk, compare]:
        with tempfile.TemporaryDirectory() as tmp:
            check(Path(tmp))
