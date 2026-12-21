"""Loopback double for Fleet's unversioned and Api-Beta exec requests."""

import asyncio
from collections import Counter
import json
import os
from pathlib import Path
import shutil
import tempfile
from urllib.parse import parse_qs, urlsplit

HERE = Path(__file__).resolve().parent
ROOT = HERE.parents[1]
BOOT = "import sys\nb=sys.stdin.buffer.read()\nif len(b)!=int(sys.argv[2]): sys.exit(1)\nsource,payload=b.split(b'\\0',1)\nexec(source)"
MODES = ["fixed", "interactive", "nonzero", "early", "timeout", "cancel", "abandon", "blocked",
         "nocommit", "truncated", "badexit", "gap", "badbase64", "oversize", "denied", "lostack", "closed"]
LIVE = {"interactive", "early", "abandon", "blocked", "nocommit", "lostack", "closed"}
DROP = {"cancel", "abandon", "blocked", "nocommit", "lostack"}
CORRUPT = {"truncated", "badexit", "gap", "badbase64", "oversize"}


async def request_body(reader):
    body = bytearray()
    while True:
        length = int(await reader.readline(), 16)
        if not length:
            assert await reader.readline() == b"\r\n"
            return bytes(body)
        assert len(body) + length <= 512 * 1024
        body.extend(await reader.readexactly(length))
        assert await reader.readexactly(2) == b"\r\n"


def validated(body, args, beta, query):
    python, isolated, command, boot, op, size = args
    assert (python, isolated, command, boot) == ("python3", "-I", "-c", BOOT)
    assert size == str(len(body))
    script, payload = body.split(b'\0', 1)
    control = op in ("write", "cancel")
    assert script == (HERE / ("control.py" if control else "run.py")).read_bytes()
    ident = payload.split(b'\0', 1)[0] if control else payload.split(b'\0', 13)[12]
    assert ident in [str(i).encode() for i in range(len(MODES))]
    mode = MODES[int(ident)]
    timeout = 500 if mode == "timeout" else (1800000 if mode == "fixed" else 15000)
    if beta:
        timeout = min(timeout, 590000)
        assert query.pop("timeout_ms") == [str(22000 if control else timeout + 10000)]
    assert query == {"stdin": ["true"]}
    if not control:
        assert op == ("interactive" if mode in LIVE else "fixed")
        expected = [f"{timeout/1000:.3f}", str(2**63 - 1), "/home/sprite/work", "3", "NAME=default",
                    "ROLE=model", "NAME=private\nvalue", "4", "python3", "peer.py", mode,
                    "private argument", ident.decode(), ""]
        data = b"" if mode in LIVE else b"prompt\n"
        if mode == "fixed":
            data += bytes(range(256)) * 1024
        assert payload == b'\0'.join(s.encode() for s in expected) + data
        body = body.replace(b"\0/home/sprite/work\0", b"\0work\0", 1)
        args[-1] = str(len(body))
    elif op == "cancel":
        assert payload == ident + b'\0'
    else:
        assert mode in LIVE
    return body, mode, op


def chunk(writer, data):
    writer.write(b"%x\r\n" % len(data) + data + b"\r\n")


def outer(data):
    # Output markers inserted independently of both application records and HTTP chunks.
    return b''.join(b'\1' + data[i:i+3079] for i in range(0, len(data), 3079))


async def serve(reader, writer, root, beta, calls, exits):
    method, target, version = (await reader.readline()).decode().split()
    assert (method, version) == ("POST", "HTTP/1.1")
    uri = urlsplit(target)
    assert uri.path == "/v1/sprites/fixture/exec"
    headers = (await reader.readuntil(b"\r\n\r\n")).lower()
    assert b"authorization: bearer offline\r\n" in headers
    assert b"transfer-encoding: chunked\r\n" in headers
    assert b"content-type: application/octet-stream\r\n" in headers
    assert (b"sprites-api-beta: 2026-12-01\r\n" in headers) == beta
    assert b"sprites-api-version:" not in headers
    query = parse_qs(uri.query)
    args = query.pop("cmd")
    body, mode, op = validated(await request_body(reader), args, beta, query)
    calls[mode, op] += 1
    start = op in ("interactive", "fixed")
    print("POST", mode, op, len(body), flush=True)
    if mode == "denied" and start:
        writer.write(b"HTTP/1.1 429 Busy\r\nContent-Length: 0\r\n\r\n")
        return
    pipe = asyncio.subprocess.PIPE
    proc = await asyncio.create_subprocess_exec(
        *args, stdin=pipe, stdout=pipe, stderr=pipe, cwd=root,
        env={"PATH": "/usr/bin:/bin", "HOME": str(root), "TMPDIR": str(root)},
    )
    proc.stdin.write(body)
    proc.stdin.close()
    if mode == "lostack" and op == "write":
        assert await proc.stdout.read() == b"K\n" and await proc.wait() == 0
        while not (root / "work/consumed").exists():
            await asyncio.sleep(0.01)
        writer.write(b"HTTP/1.1 502 Lost\r\nContent-Length: 0\r\n\r\n")
        return
    writer.write(b"HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\nContent-Type: application/octet-stream\r\n\r\n")
    closed = mode == "closed" and op == "write" and calls[mode, op] == 2
    transmitted = 0
    buffered = bytearray()
    while data := await proc.stdout.read(16384):
        if start and mode in CORRUPT:
            buffered.extend(data)
            continue
        if closed:
            buffered.extend(data)
        packet = outer(data)
        transmitted += len(packet)
        if mode == "blocked" and start and (root / "stalled").exists():
            continue
        chunk(writer, packet[:1])
        chunk(writer, packet[1:])
        if mode == "blocked" and start:
            try:
                await asyncio.wait_for(writer.drain(), 0.35)
            except TimeoutError:
                assert proc.returncode is None and not (root / "work/overran").exists()
                assert (root / "work/writing").exists()
                print("HTTP response stalled after", transmitted, "bytes", flush=True)
                (root / "stalled").touch()
                while proc.returncode is None:
                    await asyncio.sleep(0.01)
        else:
            await writer.drain()
    error = await proc.stderr.read()
    code = await proc.wait()
    exits[mode, op] = code
    if start and mode in DROP or mode == "blocked" and op == "write" and code:
        assert code != 0, (mode, op, code)
        return
    assert code == 0, (mode, op, error)
    assert not error
    suffix = b'\3\0'
    if start and mode in CORRUPT:
        assert buffered.endswith(b'X0:8:0\n')
        if mode == "badexit":
            suffix = b'\3\1'
        if mode == "truncated":
            buffered = buffered[:-1]
        if mode == "gap":
            buffered = buffered.replace(b'o0:', b'o1:')
        if mode == "badbase64":
            buffered = buffered.replace(b'o0:', b'o0:?')
        if mode == "oversize":
            buffered = b'R\no0:' + b'x' * 44001
        chunk(writer, outer(buffered) + suffix)
    else:
        chunk(writer, suffix[:1])
        chunk(writer, suffix[1:])
    chunk(writer, b"")
    await writer.drain()
    if closed:
        assert buffered == b'C\n'
        (root / "work/closed-ack").touch()
    if start and mode not in CORRUPT:
        print("wrapper response bytes", mode, transmitted + 2, flush=True)


async def main(root, beta):
    (root / "work").mkdir()
    shutil.copy(HERE / "peer.py", root / "work")
    calls, exits, tasks = Counter(), {}, []

    async def handle(reader, writer):
        try:
            await asyncio.wait_for(serve(reader, writer, root, beta, calls, exits), 20)
        except Exception as e:
            print("fixture failure", repr(e), flush=True)
            raise
        finally:
            writer.close()

    def accept(reader, writer):
        tasks.append(asyncio.create_task(handle(reader, writer)))

    server = await asyncio.start_server(accept, "127.0.0.1", 0)
    async with server:
        config = {"api_beta": "2026-12-01"} if beta else {}
        test = await asyncio.create_subprocess_exec(
            "cargo", "test", "--locked", "--offline", "-p", "fleet-wasm", "--lib", "remote_process",
            "--", "--ignored", "--nocapture", cwd=ROOT,
            env=dict(os.environ, FIXTURE_PORT=str(server.sockets[0].getsockname()[1]), FIXTURE_DIR=str(root),
                     FIXTURE_CONFIG=json.dumps(config)),
        )
        status = await test.wait()
    await asyncio.gather(*tasks)
    assert status == 0
    expected = Counter((m, "interactive" if m in LIVE else "fixed") for m in MODES)
    expected.update((m, "cancel") for m in DROP | CORRUPT | {"denied"})
    expected.update({("interactive", "write"): 3, ("blocked", "write"): 2, ("closed", "write"): 2,
                     ("abandon", "write"): 1, ("nocommit", "write"): 1, ("lostack", "write"): 1})
    assert calls == expected, calls
    assert exits["blocked", "write"] != 0
    assert not (root / "work/saw-eof").exists()
    assert not (root / "work/overran").exists()
    await asyncio.sleep(1.1)
    assert not (root / "work/survived").exists()
    assert all(d.suffix == ".stop" for d in root.glob("fleet-p-*"))
    print("verified", config, len(MODES), "starts,", calls.total(), "POSTs", flush=True)


if __name__ == "__main__":
    if not __debug__:
        raise RuntimeError("this fixture needs assertions enabled")
    for beta in (False, True):
        with tempfile.TemporaryDirectory() as tmp:
            asyncio.run(main(Path(tmp), beta))
