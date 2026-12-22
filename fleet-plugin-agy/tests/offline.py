"""Test workspace only. Select the loopback Gemini fixture at process launch."""

import asyncio
import json
import os
import socket
from pathlib import Path

spawn = asyncio.create_subprocess_exec


async def offline(*argv, env, **kwargs):
    assert socket.if_nameindex() == [(1, "lo")]
    assert argv[argv.index("acp") - 1:] == (
        "/run/lab/bin/agy", "acp", "--disable-telemetry", "--include-default-customizations=false",
        "--agent", "fleet",
    )
    assert env["AGY_CLI_DISABLE_AUTO_UPDATE"] == "true"
    fail = Path("../fail-launch")
    if fail.exists():
        fail.unlink()
        raise FileNotFoundError
    home = Path(env["HOME"])
    path = home / ".gemini/antigravity-cli/settings.json"
    settings = json.loads(path.read_bytes())
    settings["modelProvider"] = "gemini"
    path.write_text(json.dumps(settings))
    env["GEMINI_API_KEY"] = "offline_dummy"
    env["GOOGLE_GEMINI_BASE_URL"] = "http://127.0.0.1:39192"
    process = await spawn(*argv, env=env, **kwargs)
    assert os.getpgid(process.pid) == os.getpgrp()
    trace = home / f"{process.pid}.acp"
    readline = process.stdout.readline

    async def observe():
        line = await readline()
        with trace.open("ab") as log:
            log.write(line)
        return line

    process.stdout.readline = observe
    return process


asyncio.create_subprocess_exec = offline
