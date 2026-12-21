"""Loopback only, accepts only the two known scripts and fixed test arguments."""

import asyncio
import os
from pathlib import Path
import re
import shutil
import struct
import tempfile
from urllib.parse import parse_qs, urlsplit

HERE = Path(__file__).resolve().parent
ROOT = HERE.parents[1]
RUN = (HERE / "run.sh").read_text()
CANCEL = (ROOT / "fleet-plugin-sprites/src/exec.rs").read_text().split('CANCEL: &str = r#"')[1].split('"#;')[0]
MODES = ["duplex", "fixed", "buffered", "unframed", "truncated", "nonzero", "cancel", "early", "abandon"]


async def request_body(reader):
    while True:
        length = int(await reader.readline(), 16)
        if not length:
            assert await reader.readline() == b"\r\n"
            return
        assert length <= 1024 * 1024
        yield await reader.readexactly(length)
        assert await reader.readexactly(2) == b"\r\n"


def frame(channel, data):
    return struct.pack(">BI", channel, len(data)) + data


def chunk(writer, data):
    writer.write(b"%x\r\n" % len(data) + data + b"\r\n")


async def serve(reader, writer, directory, calls, exits):
    method, target, version = (await reader.readline()).decode().split()
    assert (method, version) == ("POST", "HTTP/1.1")
    uri = urlsplit(target)
    assert uri.path == "/v1/sprites/fixture/exec"
    headers = (await reader.readuntil(b"\r\n\r\n")).lower()
    assert b"authorization: bearer offline\r\n" in headers
    assert b"transfer-encoding: chunked\r\n" in headers
    query = parse_qs(uri.query)
    args = query.pop("cmd")
    assert query == {"stdin": ["true"], "frames": ["length"]}
    if not re.fullmatch("[0-8]", args[4]):
        raise ValueError("bad fixture id")
    mode = MODES[int(args[4])]
    cancel = args[2] == CANCEL
    expected = ["bash", "-c", CANCEL if cancel else RUN, "bash", args[4]]
    if not cancel:
        expected += ["python3", "peer.py", mode]
    if args != expected:
        raise ValueError("not a fixture command")
    operation = (mode, cancel)
    assert operation not in calls
    calls.add(operation)
    print("POST", mode, "cancel" if cancel else "start", flush=True)
    if cancel and mode == "abandon":
        # Simulate a slower cleanup request; observe what reached the peer first.
        await asyncio.sleep(0.05)
        print("peer saw EOF before cancel:", (directory / "saw-eof").exists(), flush=True)
    body = request_body(reader)
    if not cancel and mode == "buffered":
        assert await anext(body) == b"prompt\n"
        try:
            await asyncio.wait_for(anext(body), 0.5)
        except TimeoutError:
            writer.write(b"HTTP/1.1 408 Timeout\r\nContent-Length: 0\r\n\r\n")
            await writer.drain()
            # Don't race delivery of the status with TCP close on the open upload.
            await reader.read()
            return
        raise AssertionError("unexpected reply before challenge")
    if not cancel and mode == "fixed":
        buffered = b"".join([data async for data in body])
        assert buffered == b"prompt\n" + b"x" * 262144
    else:
        buffered = b""

    # Same cancellation paths, under a private directory instead of global /tmp.
    expected[2] = expected[2].replace("/tmp/fleet-exec-", "./fleet-exec-")
    pipe = asyncio.subprocess.PIPE
    proc = await asyncio.create_subprocess_exec(
        *expected, stdin=pipe, stdout=pipe, stderr=pipe, cwd=directory,
        env={"PATH": "/usr/bin:/bin", "HOME": str(directory)},
    )
    writer.write(b"HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n")
    if cancel or mode != "unframed":
        writer.write(b"Sprites-Exec-Frames: length\r\n")
    writer.write(b"\r\n")
    await writer.drain()

    async def upload():
        proc.stdin.write(buffered)
        async for data in body:
            proc.stdin.write(data)
            await proc.stdin.drain()
            if not cancel and mode == "early":
                return
        if not cancel and mode == "abandon":
            print("abandoned body received terminating HTTP chunk", flush=True)
        proc.stdin.close()

    async def relay(stream, channel):
        while data := await stream.read(16384):
            if not cancel and mode == "unframed":
                continue
            packet = frame(channel, data)
            chunk(writer, packet[:3])
            chunk(writer, packet[3:])
            await writer.drain()

    await asyncio.gather(upload(), relay(proc.stdout, 1), relay(proc.stderr, 2))
    code = await proc.wait()
    exits[operation] = code
    print("EXIT", operation, code, flush=True)
    if not cancel and mode in ("unframed", "cancel", "abandon"):
        return
    packet = frame(3, bytes([code]))
    if not cancel and mode == "truncated":
        packet = packet[:-1]
    chunk(writer, packet)
    chunk(writer, b"")
    await writer.drain()
    if not cancel and mode == "early":
        await reader.read()


async def main(directory):
    shutil.copy(HERE / "peer.py", directory)
    calls, exits, tasks = set(), {}, []

    async def handle(reader, writer):
        try:
            await asyncio.wait_for(serve(reader, writer, directory, calls, exits), 20)
        finally:
            writer.close()

    def accept(reader, writer):
        tasks.append(asyncio.create_task(handle(reader, writer)))

    server = await asyncio.start_server(accept, "127.0.0.1", 0)
    async with server:
        test = await asyncio.create_subprocess_exec(
            "cargo", "test", "--locked", "--offline", "-p", "fleet-wasm", "--lib", "remote_process",
            "--", "--ignored", "--nocapture", cwd=ROOT,
            env=dict(os.environ, FIXTURE_PORT=str(server.sockets[0].getsockname()[1]), FIXTURE_DIR=str(directory)),
        )
        status = await test.wait()
    await asyncio.gather(*tasks)
    assert status == 0
    assert calls == {(mode, False) for mode in MODES} | {
        (mode, True) for mode in ("buffered", "unframed", "truncated", "cancel", "early", "abandon")
    }
    assert exits["abandon", False] == 137
    assert exits["cancel", False] == 137
    await asyncio.sleep(1.1)
    assert not (directory / "survived").exists()
    print("fixture verified: 9 starts, 6 cancels, group killed")


if __name__ == "__main__":
    if not __debug__:
        raise RuntimeError("this fixture needs assertions enabled")
    with tempfile.TemporaryDirectory() as tmp:
        asyncio.run(main(Path(tmp)))
