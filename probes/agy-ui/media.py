"""Stock ACP media probes. Use run.sh only."""

import asyncio
import base64
import hashlib
import io
import json
import random
import socket
import struct
import sys
import tempfile
import wave
import zlib
from pathlib import Path

sys.path.insert(0, "/probe")
from fixture import Gemini, setup
from probe import Client, pdf, text

M = 1 << 20


def encoded(data):
    return base64.b64encode(data).decode()


def wav(size, seed=1):
    out = io.BytesIO()
    with wave.open(out, "wb") as f:
        f.setparams((1, 1, 8000, 0, "NONE", "not compressed"))
        f.writeframes(bytes([seed]) * (size - 44))
    assert len(out.getvalue()) == size
    return {"type": "audio", "mimeType": "audio/wav", "data": encoded(out.getvalue())}


def png(width=8, height=8, seed=1, *, size=None, noise=False):
    def chunk(kind, data):
        crc = struct.pack(">I", zlib.crc32(kind + data))
        return struct.pack(">I", len(data)) + kind + data + crc

    rng = random.Random(seed)
    color = rng.randbytes(3)
    pixels = b"".join(
        b"\0" + (rng.randbytes(width * 3) if noise else color * width) for _ in range(height)
    )
    header = struct.pack(">IIBBBBB", width, height, 8, 2, 0, 0, 0)
    data = b"\x89PNG\r\n\x1a\n" + chunk(b"IHDR", header)
    end = chunk(b"IDAT", zlib.compress(pixels, 1)) + chunk(b"IEND", b"")
    if size is not None:
        data += chunk(b"paDd", b"x" * (size - len(data) - len(end) - 12))
    data += end
    assert size is None or len(data) == size
    return {"type": "image", "mimeType": "image/png", "data": encoded(data)}


def document(size=None):
    data = base64.b64decode(pdf())
    if size:
        data = data.replace(b"%%EOF", b" " * (size - len(data)) + b"%%EOF")
    return {
        "type": "resource",
        "resource": {
            "uri": "fleet://blob/3",
            "mimeType": "application/pdf",
            "blob": encoded(data),
        },
    }


def shots(n, side):
    return [png(side, side, i, noise=True) for i in range(n)]


def issue(a, b):
    return [text("A"), wav(a), wav(b)] + [png(500, 800, i, noise=True) for i in range(17)]


def three():
    return [text("A")] + [wav(7_000_000, i) for i in range(3)]


def mixed():
    return [png(), wav(7 * M), document(), wav(7 * M, 2), png(9)]


CASES = {
    "order": lambda: [
        text("A"), png(), text("B"), wav(800), text("C"), png(9), text("D"), wav(850),
        text("E"), document(), text("F"),
    ],
    "reverse": lambda: [document(), wav(850), png(9), wav(800), png()],
    "duplicate": lambda: [text("A"), png(), png(), wav(800), wav(800)],
    "many": lambda: [text("A")] + [png(seed=i) for i in range(101)],
    "transformed": lambda: [
        text("A"), png(2500, 1600, noise=True), text("B"), wav(700), png(), text("C"),
        png(1000, 900, noise=True), document(),
    ],
    "cut": lambda: [text("A")] + [png(size=s) for s in (131071, 131072, 131073)],
    "pixels": lambda: [
        text("A"), png(2000, 1000), png(2001, 1000), png(1500, 2001), png(4096, 2048),
    ],
    "jpeg": lambda: [text("A"), png(2000, 2000, noise=True)],
    "png20": lambda: [text("A"), png(size=20 * M)],
    "png20plus": lambda: [text("A"), png(size=20 * M + 1)],
    "wav20": lambda: [text("A"), wav(20 * M)],
    "wav20plus": lambda: [text("A"), wav(20 * M + 1)],
    "pdf20": lambda: [text("A"), document(20 * M)],
    "pdf20plus": lambda: [text("A"), document(20 * M + 1)],
    "png30": lambda: [text("A")] + [png(size=n * M, seed=i) for i, n in enumerate([8, 8, 8, 6])],
    "png30plus": lambda: [text("A"), png(size=15 * M), png(9, size=15 * M + 1)],
    "repeat32": lambda: [text("A")] + [png(size=16 * M)] * 2,
    "four": lambda: [text("A")] + shots(4, 1660),
    "under": lambda: [text("A")] + shots(4, 1510),
    "mixed30": lambda: [text("A"), wav(16 * M), png(size=14 * M)],
    "mixed30plus": lambda: [text("A"), wav(16 * M), png(size=14 * M + 1)],
    "pdfmixed": lambda: [text("A"), png(size=15 * M), document(16 * M)],
    "title-all": lambda: [text("A"), document(10 * M), wav(10 * M), document(10 * M)],
    "title-skip": lambda: [text("A"), wav(10 * M + 1), png(9), wav(800)],
    "mixed-fit": lambda: [text("A"), wav(10 * M), document(20 * M)],
    "mixed-fit-rev": lambda: [text("A"), document(20 * M), wav(10 * M)],
    "issue": lambda: issue(17_000_000, 5_300_000),
    "issue-under": lambda: issue(4_000_000, 3_200_000),
    "mismatch": lambda: [text("A"), {**png(), "mimeType": "image/jpeg"}],
    "gif": lambda: [
        {
            "type": "image",
            "mimeType": "image/gif",
            "data": "R0lGODlhAQABAIAAAAAAAP///ywAAAAAAQABAAACAUwAOw==",
        }
    ],
    "fakewav": lambda: [
        text("A"), {"type": "audio", "mimeType": "audio/wav", "data": encoded(b"bad")}
    ],
    "unsupported": lambda: [
        text("A"), {"type": "audio", "mimeType": "audio/blah", "data": encoded(b"bad")}
    ],
    "filelink": lambda: [text("A")],
    "twotext": lambda: [text("A" + "x" * 120000 + "B"), png(), text("C" + "y" * 120000 + "D")],
    "wave12": lambda: [text("A"), wav(12 * M)],
    "wave13": lambda: [text("A"), wav(13 * M)],
    "two6": lambda: [text("A"), wav(6 * M), wav(6 * M, 2)],
    "two7": lambda: [text("A"), wav(7 * M), wav(7 * M, 2)],
    "withtext": lambda: [text("A" + "x" * 180000 + "B"), wav(12 * M), text("C")],
    "three": three,
    "three-warm": lambda: [text("WARM")],
    "mixed-warm": lambda: [text("WARM")],
    "reverse-warm": lambda: [text("WARM")],
    "image-compact": lambda: [text("A")] + shots(18, 380),
    "auto": lambda: [text("WARM")],
    "auto-pair": lambda: [text("EARLY")] + [png(seed=i) for i in range(8)],
    "auto-one": lambda: [text("WARM")],
    "history": lambda: [text("A"), wav(12 * M)],
}


def binary(block):
    data = base64.b64decode(block.get("data") or block["blob"], validate=True)
    label = [block["mimeType"], len(data), hashlib.sha256(data).hexdigest()[:16]]
    if data.startswith(b"\x89PNG"):
        label.extend(struct.unpack(">II", data[16:24]))
    if data.startswith(b"\xff\xd8"):
        offset = data.index(b"\xff\xc0") + 5
        label.extend(reversed(struct.unpack_from(">HH", data, offset)))
    return label


def describe(part):
    if "inlineData" in part:
        return binary(part["inlineData"])
    if "data" in part:
        return binary(part)
    if "blob" in part.get("resource", {}):
        return binary(part["resource"])
    if "text" not in part:
        return part
    value = part["text"]
    if len(value) > 3000:
        return {
            "bytes": len(value.encode()), "start": value[:120], "end": value[-90:],
            "omissions": [line for line in value.splitlines() if "Attachment omitted" in line],
        }
    return value


async def exercise(name, ui, g, row):
    async def send(blocks):
        row["result"].append(await ui.prompt(blocks))

    blocks = CASES[name]()
    if name == "filelink":
        path = ui.home / "work/doc.pdf"
        path.write_bytes(base64.b64decode(pdf()))
        blocks.append(
            {
                "type": "resource_link",
                "uri": path.as_uri(),
                "mimeType": "application/pdf",
                "name": path.name,
                "size": path.stat().st_size,
            }
        )
    await send(blocks)
    if name == "three-warm":
        await send(three())
        await send("FOLLOW")
    elif name in ("mixed-warm", "reverse-warm"):
        parts = mixed()
        await send([text("MIXED")] + (parts if name == "mixed-warm" else parts[::-1]))
    elif name == "image-compact":
        await send([text("B"), wav(14 * M)])
    elif name == "auto":
        await send([text("B")] + [png(seed=i) for i in range(18)])
    elif name == "auto-pair":
        await send([text("LATE")] + [png(seed=i) for i in range(8, 16)])
    elif name == "auto-one":
        await send([text("B"), wav(M)])
    elif name == "jpeg":
        image = g.requests[0][1]["contents"][0]["parts"][1]["inlineData"]
        await send([text("JPEG")] + [{"type": "image", **image}] * 10)
    elif name in ("mixed30plus", "wave13"):
        await send("FOLLOW")
    elif name == "history":
        for n in range(2, 7):
            await send([text(str(n)), wav(12 * M, n)])
            g.requests[-1][1].clear()
        await ui.close()
        assert await ui.start()
        await send("FOLLOW")


def check(row):
    name = row["case"]
    requests = dict(row["requests"])
    first = row["result"][0]
    assert not any(row["exit"])
    rejected = {
        "png20plus": 1, "wav20plus": 1, "pdf20plus": 1, "mismatch": 1,
        "png30plus": 2, "mixed30plus": 2, "repeat32": 2, "pdfmixed": 2, "four": 4, "issue": 10,
    }
    if name in rejected:
        error = first["error"]
        index = rejected[name]
        assert error["code"] == -32602 and f"prompt[{index}]" in error["message"]
        if index > 1:
            assert "total inline media exceeds 30MB limit" in error["message"]
        elif name != "mismatch":
            assert "media exceeds 20MB limit" in error["message"]
        if name == "mixed30plus":
            assert requests["title"] == [["user", "FOLLOW"]]
        else:
            assert not requests
        return
    assert first["result"]["stopReason"] == "end_turn"
    if name in {"wav20", "mixed30", "two7", "three", "wave13", "withtext"}:
        assert "usage" not in first["result"] and "context token budget" in str(row["updates"])
        assert ("1" in requests) == (name == "wave13")
        return
    assert "1" in requests and "usage" in row["result"][-1]["result"]

    def media(parts):
        return [p for p in parts if isinstance(p, list)]

    if name in {"order", "reverse", "duplicate", "many", "mixed-fit", "mixed-fit-rev"}:
        assert media(requests["1"][0]) == media(row["send"][0])
    if name == "order":
        assert "ABCDEF" in requests["1"][0][1]
    if name == "title-all":
        assert media(requests["title"][0]) == media(requests["1"][0]) == media(row["send"][0])
    if name == "title-skip":
        assert media(requests["title"][0]) == media(requests["1"][0])[1:]
    if name == "image-compact":
        assert media(requests["3"][0]) == media(requests["1"][0])[:10]
    if name in {"auto", "auto-pair", "auto-one", "three-warm", "mixed-warm", "reverse-warm"}:
        sent = [item for block in row["send"][:2] for item in media(block)]
        assert [item for c in requests["2"] for item in media(c)] == sent
        assert "Attachment omitted" in str(requests["3"])
        kept = media(requests["3"][0])
        if name == "auto":
            assert kept == sent[:10]
        elif name == "auto-pair":
            assert kept == sent[:5] + sent[8:13]
        else:
            assert kept == [item for item in sent if item[0] != "audio/wav"]
    if name == "history":
        assert [item for c in requests["7"] for item in media(c)] == [
            item for block in row["send"] for item in media(block)
        ]


async def run(name):
    row = {"case": name, "send": [], "requests": [], "routes": {}, "updates": [], "result": []}

    def trace(channel, body):
        if channel.startswith("in:"):
            contents = [[c["role"], *map(describe, c["parts"])] for c in body[2]]
            row["requests"].append([channel[3:], contents])
            row["routes"][channel[3:]] = body[0].split()[1].split(":")[0]
        if channel == "send" and body["method"] == "session/prompt":
            row["send"].append(list(map(describe, body["params"]["prompt"])))
        if channel == "recv" and body.get("method") == "session/update":
            update = body["params"]["update"].copy()
            update.pop("availableCommands", None)
            if "content" in update:
                update["content"] = describe(update["content"])
            row["updates"].append(update)
        if channel == "stderr":
            row.setdefault("stderr", []).append(body[:500])

    with tempfile.TemporaryDirectory() as tmp:
        home = Path(tmp)
        setup(home)
        (home / ".gemini/config/mcp_config.json").unlink()
        g = Gemini("auto" if name.startswith("auto") else "media", trace)
        ui = Client(True, home, trace)
        async with asyncio.timeout(45), asyncio.TaskGroup() as tasks:
            def handle(reader, writer):
                tasks.create_task(g.handle(reader, writer))

            async with await asyncio.start_server(handle, "127.0.0.1", 39192):
                assert await ui.start()
                caps = ui.events[0]["result"]["agentCapabilities"]
                assert caps["promptCapabilities"] == {
                    "image": True, "audio": True, "embeddedContext": True,
                }
                row["updates"].clear()
                await exercise(name, ui, g, row)
                titled = any(r[0] == "title" for r in row["requests"])
                if not titled:
                    await asyncio.sleep(1)
                await ui.close()
        row["exit"] = ui.exits
        print(json.dumps(row))
        check(row)


async def main():
    assert socket.if_nameindex() == [(1, "lo")]
    for name in sys.argv[1:] or CASES:
        await run(name)


if __name__ == "__main__":
    asyncio.run(main())
