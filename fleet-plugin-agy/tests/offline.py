"""Test workspace only. Select the loopback Gemini fixture at process launch."""

import asyncio
import json
import os
import socket
from pathlib import Path

spawn = asyncio.create_subprocess_exec


async def offline(*argv, env, **kwargs):
    assert socket.if_nameindex() == [(1, "lo")]
    assert argv[argv.index("--no-server") - 1] == "/run/lab/bin/agy"
    assert env["AGY_CLI_DISABLE_AUTO_UPDATE"] == "true"
    fail = Path("../fail-launch")
    if fail.exists():
        fail.unlink()
        raise FileNotFoundError
    args = list(argv)
    index = args.index("--settings") + 1
    settings = json.loads(args[index])
    settings["modelProvider"] = "gemini"
    args[index] = json.dumps(settings)
    env["GEMINI_API_KEY"] = "offline_dummy"
    env["GOOGLE_GEMINI_BASE_URL"] = "http://127.0.0.1:39192"
    process = await spawn(*args, env=env, **kwargs)
    assert os.getpgid(process.pid) == os.getpgrp()
    return process


asyncio.create_subprocess_exec = offline
