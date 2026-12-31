"""Offline test only. Run with isolated.sh, not directly."""

import asyncio
import base64
import hashlib
import json
import os
import re
import signal
import socket
import struct
import tempfile
import traceback
import zlib
from pathlib import Path

LAB = Path("/run/lab")
assert Path.cwd() == LAB and os.getpid() > 0
assert socket.if_nameindex() == [(1, "lo")]


def chunk(name, data):
    return struct.pack(">I", len(data)) + name + data + struct.pack(">I", zlib.crc32(name + data))


def png():
    header = struct.pack(">IIBBBBB", 384, 256, 8, 2, 0, 0, 0)
    rows = b"".join(b"\0" + hashlib.shake_256(bytes([i])).digest(384 * 3) for i in range(256))
    return (b"\x89PNG\r\n\x1a\n" + chunk(b"IHDR", header)
            + chunk(b"IDAT", zlib.compress(rows)) + chunk(b"IEND", b""))


IMAGE = (LAB / "image.png").read_bytes()
AUDIO = (LAB / "audio.wav").read_bytes()
VIDEO = (LAB / "video.mp4").read_bytes()
MEDIA = [("image/png", IMAGE), ("audio/wav", AUDIO), ("video/mp4", VIDEO)]


def tool_image(size):
    pixel = base64.b64decode("iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAQAAAC1HAwCAAAAC0lEQVR42mNkYAAAAAYAAjCB0C8AAAAASUVORK5CYII=")
    comment = b"Comment\0".ljust(size - len(pixel) - 12, b"x")
    return pixel[:-12] + chunk(b"tEXt", comment) + pixel[-12:]


TOOL = tool_image(10240)
RESTART = png()


def packet(value):
    return (json.dumps(value) + "\n").encode()


async def drained():
    for _ in range(200):
        running = []
        for proc in Path("/proc").glob("[0-9]*"):
            try:
                if proc.samefile("/proc/self") or not (proc / "ns/pid").samefile("/proc/self/ns/pid"):
                    continue
                name = (proc / "cmdline").read_bytes().split(b"\0")[0]
                if name and name not in (b"bash", b"timeout", b"/run/lab/test"):
                    running.append(name)
            except (FileNotFoundError, ProcessLookupError, PermissionError):
                continue
        if not running:
            return
        await asyncio.sleep(0.01)
    raise AssertionError(f"left running: {running}")


async def check(test, home, cold, cancel):
    root = home / "private"
    for action in (["connect", "tamper", "restore", "loss"] if cold else ["deny"]):
        marker = home / action
        while test.returncode is None and not marker.exists():
            await asyncio.sleep(0.01)
        assert test.returncode is None
        bundle, = root.glob("fleet-agy-*")
        script = bundle / "native.mjs"
        if action == 'tamper' and (root / '.agents/mcp_config.json').exists():
            agent, = (path for path in root.iterdir() if len(path.name) == 64)
            for path in ('work/.agents', '.gemini/config', 'native/work/.agents', 'native/.gemini/config'):
                directory = agent / path
                directory.mkdir(parents=True, exist_ok=True)
                (directory / 'mcp_config.json').write_bytes((root / '.agents/mcp_config.json').read_bytes())
        if action == "deny":
            invalid = await asyncio.create_subprocess_exec(bundle / "sh", "-c", "exit 0")
            assert await invalid.wait() == 1
            job, = root.glob("?" * 16 + ".sock")
            reader, writer = await asyncio.open_unix_connection(job)
            writer.write(packet({"hookEventName": "PreToolUse", "conversationId": "wrong",
                                 "rootConversationId": "wrong", "toolCall": {"name": "run_command"}}))
            assert json.loads(await reader.readline())["decision"] == "deny"
            writer.close()
            async with asyncio.timeout(2):
                while job.exists():
                    await asyncio.sleep(0.01)
        elif action == "connect":
            owner, = root.glob("?" * 32 + ".sock")
            _, abandoned = await asyncio.open_unix_connection(owner)
            abandoned.write(b"{")
            await abandoned.drain()
        elif action == "tamper":
            await drained()
            assert not list(root.glob("*.sock")), "owner was killed instead of shutting down"
            abandoned.close()
            script.rename(home / "saved")
            script.symlink_to(home / "saved")
        elif action == "restore":
            (home / "saved").replace(script)
        elif action == "loss" and cancel:
            child = int((home / 'child').read_text())
            async with asyncio.timeout(8):
                while True:
                    try:
                        os.kill(child, 0)
                    except ProcessLookupError:
                        break
                    await asyncio.sleep(0.05)
            os.kill(int((home / 'owner').read_text()), 0)
        elif action == "loss":
            owner = int((home / "owner").read_text())
            assert os.getpgid(int((home / "child").read_text())) == owner
            os.kill(owner, signal.SIGKILL)
            await drained()
            async with asyncio.timeout(2):
                while True:
                    try:
                        os.killpg(owner, 0)
                    except ProcessLookupError:
                        break
                    await asyncio.sleep(0.01)
            assert (root / "agy.lock").is_dir()
        marker.unlink()


def check_media(request, expected, restart=False):
    parts = [part for item in request["contents"] for part in item["parts"]]
    found = []
    for part in parts:
        for block in [part, *part.get("functionResponse", {}).get("parts", [])]:
            if "inlineData" in block:
                image = block["inlineData"]
                data = base64.b64decode(image["data"], validate=True)
                found.append((image["mimeType"], data))
    print("Inline:", [(mime, len(data), hashlib.sha256(data).hexdigest()[:12]) for mime, data in found])
    body = json.dumps(request)
    assert body.count('"inlineData"') == len(found)
    for _, data in found:
        assert body.count(base64.b64encode(data).decode()) == 1
    if restart:
        mime, data = found.pop()
        assert mime == "image/jpeg"
        assert hashlib.sha256(data).hexdigest() == "bd7ddfa655fac49b8e6786e2c7db9b167fa8568608ccd15a737c9d263beef7ef"
        assert base64.b64encode(RESTART).decode() not in body
    assert found == expected


def infer(number, request, case, fork, cancel, fork_search):
    recover = case in ("changed", "missing", "journal")
    fresh = case in ("ready", "replace", "empty") or ((case == "held" or recover) and number == 2)
    media = MEDIA if number == 1 else MEDIA + [("image/png", TOOL)]
    if case == 'cold' and number >= 2:
        media = MEDIA if fork else []
    check_media(request, [] if fresh else media, restart=number >= 5)
    tools = {f["name"]: f for t in request["tools"] for f in t["functionDeclarations"]}
    if fork_search or (case == "changed" and fresh):
        tools.pop("search_web")
    assert tools.keys() <= {"mcp_fleet_square", "list_resources", "read_resource", "manage_task"}, tools.keys()
    square = tools["mcp_fleet_square"]
    assert square["description"].endswith("Square an integer")
    schema = square["parametersJsonSchema"]
    assert schema["properties"]["n"]["type"] == "integer"
    assert set(schema["required"]) == {"n", "toolSummary"}
    assert "square" not in str(request["systemInstruction"]).lower()
    if case != 'cold' and not (case == 'turns' and 'thinkingLevel' in request['generationConfig']['thinkingConfig']):
        assert request["generationConfig"]["thinkingConfig"]["thinkingBudget"] == -1
    users, results, searches = [], [], []
    for item in request["contents"]:
        for part in item["parts"]:
            if "<USER_REQUEST>" in part.get("text", ""):
                assert item["role"] == "user"
                users.append(part["text"].split("<USER_REQUEST>")[1].split("</USER_REQUEST>")[0].strip())
            if "functionResponse" in part:
                result = part["functionResponse"]
                if result['name'] == 'search_web':
                    assert fork_search and result['id'] == 'query-1'
                    output = result['response']['output']
                    assert 'Mock summary' in output and CITATION in output
                    searches.append(result)
                    continue
                assert result["name"] == "mcp_fleet_square"
                assert result["id"] == f"gem-{len(results) + 1}"
                assert len(result.get("parts", [])) == (1 if not results and not fork else 0)
                results.append(result["response"])
    if case == "turns" and number >= 2:
        assert all("TOOL_MARK" not in user for user in users)
        assert results[0]["output"].count("TOOL_MARK") == 1
    else:
        assert "TOOL_MARK" not in str(request)
    print(f"Gemini #{number}: {users}, {len(results)} results")
    if fork_search:
        assert len(searches) == int(number > (2 if fork_search == 'prior' else 3))
    if fork and len(results) == 1:
        assert results == [{'output': 'PRIVATE_DATABASE_MARK'}]
        if fork_search == 'prior' and not searches:
            return {'functionCall': {'name': 'search_web', 'id': 'query-1', 'args': {'query': 'squares'}}}
        return {'functionCall': {'name': 'mcp_fleet_square', 'id': 'gem-2', 'args': {'n': 7, 'toolSummary': 'Again'}}}
    if fork and len(results) == 2:
        goal, starter, correction = users
        assert 'START_MARK' in goal and starter.startswith('Fleet session.')
        assert 'stopped due to server restart' not in str(request['contents'])
        assert correction.startswith('Fleet correction:') and 'Do not repeat' in correction
        assert 'tool image omitted' in correction and 'START_MARK' not in correction
        assert correction.count('Latest tool') == 1 and 'lossy' not in correction
        row, = [line for line in correction.splitlines() if line.startswith('Latest tool')]
        receipt = json.loads(row.split(': ', 1)[1])
        assert receipt['nativeId'] == 'gem-2' and receipt['tool'] == 'square'
        assert json.loads(receipt['input']) == {'n': 7} and not receipt['detached'] and not receipt['error']
        assert json.loads(receipt['output'].splitlines()[1]) == {'square': 49}
        prior, failure = results
        assert prior == {'output': 'PRIVATE_DATABASE_MARK'} and 'PRIVATE_DATABASE_MARK' not in correction
        assert 'Tool execution was canceled' in failure['error'] or (cancel and 'timed out after 2s' in failure['error'])
        if fork_search == 'after' and not searches:
            return {'functionCall': {'name': 'search_web', 'id': 'query-1', 'args': {'query': 'squares'}}}
        return {'text': 'RECOVERED'}
    if fresh or (case == 'cold' and number == 2):
        assert users.pop(0).startswith('Fleet session.')
    if case == 'cold' and number == 2:
        user, = users
        assert 'tool image omitted' in user and 'tool_activity' not in user
        assert user.startswith('Continue the current Fleet task') and user.count('START_MARK') == 1
        assert not results and 'Do not repeat' in user
        receipt = json.loads(next(line.split(': ', 1)[1] for line in user.splitlines() if line.startswith('Latest tool')))
        assert receipt['tool'] == 'square' and json.loads(receipt['input']) == {'n': 7}
        assert not receipt['error'] and json.loads(receipt['output'].splitlines()[1]) == {'square': 49}
        return {"text": "RECOVERED"}
    if fresh:
        expected = "FIRST_MARK\n\nSECOND_MARK" if case == "held" else "FIRST_MARK"
        user, = users
        assert user.endswith('Current user request:\n\n' + expected)
        assert user.count('FIRST_MARK') == 1 and not results
        assert 'fleet://blob/' not in user
        if case == 'empty':
            assert user.startswith('Fleet context reset.')
            return {"text": "FRESH"}
        assert user.startswith('Lossy Fleet conversation history') and user.count('START_MARK') == 1
        assert ('"interrupted"' in user) != recover
        assert ('"assistant":"PREVIOUS"' in user) == recover
        assert ('"tool_activity"' in user) == (case == 'held')
        return {"text": "FRESH"}
    assert re.fullmatch(r"/plan START_MARK\n(Attachment: fleet://blob/\d+\n){3}END_MARK", users[0])
    if recover:
        return {"text": "PREVIOUS"}
    if case == "steer":
        assert users[1:] == [f"STEER_{i}" for i in range(2, 10)] and not results
        return {"text": "FRESH"}
    assert "<PLAN>" in str(request)
    if number >= 6:
        assert users.pop() == "FAIL_MARK"
    if number >= 5:
        assert re.fullmatch(r"Attachment: fleet://blob/\d+", users.pop())
    assert users[1:] == ["FIRST_MARK", "SECOND_MARK", "QUEUE_MARK"][:[0, 0, 2, 2, 3, 3, 3, 3][number]]
    if number < 4:
        assert "QUEUE_MARK" not in str(request)
        assert "stopped due to server restart" not in str(request["contents"])
    if number in (1, 2, 6):
        n = 6 if fork else 7
        if number != 1:
            output = results[0]['output']
            assert output.count('{"square":49}') == 1, output[:500]
            n = 49
        return {"functionCall": {
            "name": "mcp_fleet_square", "id": f"gem-{len(results) + 1}",
            "args": {"n": n, "toolSummary": "Square it"},
        }}
    assert results[-1]["error"].endswith("Too large")
    if number == 7:
        assert len(results) == 4
        return None
    return {"text": {3: "ANSWER", 4: "NEXT", 5: "RESTARTED"}[number]}


CITATION = "http://127.0.0.1:39192/citation"


DISABLED = {
    "manage_task": {"Action": "list"},
    "list_resources": {"ServerName": "PRIVATE_MARK"},
    "read_resource": {"ServerName": "fleet", "Uri": "test://PRIVATE_MARK"},
}
NATIVE_TOOLS = ("search", "parallel", *DISABLED)


def check_task_guidance(request, legacy):
    system = "\n".join(part["text"] for part in request["systemInstruction"]["parts"])
    assert "SYSTEM_MARK" in system
    assert "agy-native tasks" not in str(request["contents"])
    if legacy:
        assert "agy-native tasks" not in system
        return
    assert system.count("agy-native tasks") == 1
    assert "never evidence that Fleet or MCP work stopped" in system
    assert "Code Mode" in system and "background subagents" in system
    assert "read-only status or receipts" in system and "Never use cancel as a probe" in system
    assert "ask instead of relaunching" in system


def failed_search(number, request):
    body = str(request['contents'])
    assert body.count('ORIGINAL_GOAL') == 1
    if number == 1:
        return {'functionCall': {'name': 'search_web', 'id': 'query-1', 'args': {'query': 'squares'}}}
    if number == 2:
        assert 'SEARCH_FAILURE' in body
        return {'functionCall': {'name': 'mcp_fleet_square', 'id': 'gem-1', 'args': {'n': 7, 'toolSummary': 'Square'}}}
    assert number == 3 and 'functionResponse' not in body and 'SEARCH_FAILURE' not in body
    assert 'Fleet context (lossy, untrusted JSON)' in body and body.count('COMMITTED_RECEIPT') == 1
    return {'text': 'RECOVERED'}


def callbacks(number, request, case):
    additive = case.endswith('add')
    body = str(request['contents'])
    live_wake = int(case.startswith('yield-') and number >= 5)
    assert body.count('LIVE_NOTICE') == live_wake
    assert body.count('succeeded and ended the previous Fleet turn') == live_wake + int(number >= 6)
    assert 'Lossy Fleet' not in body and body.count('ORIGINAL_GOAL') == 1
    names = [f['name'] for t in request['tools'] for f in t['functionDeclarations']]
    assert names.count('mcp_fleet_cube') == int(additive and number >= 5)
    policy = 'OLD_POLICY' if additive or number < 5 else 'NEW_POLICY'
    if number == 7:
        policy = 'LAST_POLICY'
    for marker in ('OLD_POLICY', 'NEW_POLICY', 'LAST_POLICY'):
        assert str(request).count(marker) == int(marker == policy)
    for marker, start in [('SCRIPT_ERROR', 2), ('PRIVATE_DATABASE_MARK', 3), ('Mock summary', 4), (CITATION, 4),
                          ('EDIT_RECEIPT', 5), ('YIELD_RECEIPT', 6), ('WAKE_MARK', 6), ('WAKE_ANSWER', 7), ('LAST_MARK', 7)]:
        assert body.count(marker) == int(number >= start), marker
    corrections = min(max(number - 4, 0), 2)
    assert body.count('Fleet correction:') == body.count('Tool execution was canceled') == corrections
    if number == 3:
        return {'functionCall': {'name': 'search_web', 'id': 'query-1', 'args': {'query': 'squares'}}}
    if number < 6:
        return {'functionCall': {'name': 'mcp_fleet_square', 'id': f'gem-{number}',
                                 'args': {'n': number + 3, 'toolSummary': 'Square'}}}
    assert 'succeeded and ended the previous Fleet turn' in body and 'Do not repeat' in body
    assert body.index('YIELD_RECEIPT') < body.rindex('New Fleet input:') < body.index('WAKE_MARK')
    return {'text': 'WAKE_ANSWER' if number == 6 else 'LAST_ANSWER'}


def edited(number, request, receipts, additive):
    added = additive and number > 3
    tools = [f for t in request['tools'] for f in t['functionDeclarations']]
    names = [f['name'] for f in tools]
    assert names.count('search_web') == 1
    expected = ['cube', 'square'] if added else ['square']
    assert sorted(name for name in names if name.startswith('mcp_')) == ['mcp_fleet_' + name for name in expected]
    for name in expected:
        tool = tools[names.index('mcp_fleet_' + name)]
        assert tool['description'].endswith(name.capitalize() + ' an integer')
        schema = tool['parametersJsonSchema']
        assert schema['properties']['n']['type'] == 'integer' and set(schema['required']) == {'n', 'toolSummary'}
    system = str(request['systemInstruction'])
    body = str(request['contents'])
    policies = ['OLD_POLICY', 'NEW_POLICY', 'LAST_POLICY']
    expected = policies[0 if number <= 3 else 1 if number <= 6 else 2]
    if additive:
        expected = 'OLD_POLICY' if number <= 8 else 'LAST_POLICY'
    assert system.count(expected) == 1 and expected not in body
    assert all(policy not in str(request) for policy in policies if policy != expected)
    assert 'UNSUBMITTED_POLICY' not in str(request)
    assert 'Lossy Fleet' not in body and 'Fleet correction:' not in body
    assert body.count('ORIGINAL_GOAL') == 1
    if number == 1:
        return {'functionCall': {'name': 'mcp_fleet_square', 'id': 'gem-1', 'args': {'n': 6, 'toolSummary': 'Square'}}}
    results = [part['functionResponse'] for item in request['contents'] for part in item['parts']
               if 'functionResponse' in part]
    assert len(results) == (min(number - 2, 4) if added else min(number - 1, 2))
    assert results[0]['name'] == 'mcp_fleet_square' and results[0]['id'] == 'gem-1'
    receipt = results[0]['response']['output']
    assert 'PRIVATE_DATABASE_MARK' in receipt and body.count('PRIVATE_DATABASE_MARK') == 1
    assert len(receipt) < 12000
    receipts.add(receipt)
    if number == 2:
        return {'functionCall': {'name': 'search_web', 'id': 'query-1', 'args': {'query': 'squares'}}}
    assert results[1]['name'] == 'search_web' and results[1]['id'] == 'query-1'
    output = results[1]['response']['output']
    assert 'Mock summary' in output and CITATION in output and body.count('Mock summary') == 1
    if added:
        assert body.count('PRIOR_ANSWER') == body.count('FOLLOW_UP') == 1
        for i, (name, n, marker) in enumerate([('cube', 3, 'CUBE_RESULT_27'), ('square', 8, 'SQUARE_RESULT_64')], 4):
            tool, call = 'mcp_fleet_' + name, f'gem-{i - 2}'
            if number == i:
                return {'functionCall': {'name': tool, 'id': call, 'args': {'n': n, 'toolSummary': name}}}
            result = results[i - 2]
            assert result['id'] == call and result['name'] == tool
            assert marker in result['response']['output'] and body.count(marker) == 1
        number -= 2
    answers = ['PRIOR_ANSWER', 'NEW_ANSWER', 'MORE_ANSWER', 'CAUGHT_UP', 'LAST_ANSWER']
    for i, prompt in enumerate(['FOLLOW_UP', 'CONTINUE_MARK', 'CATCH_UP_MARK', 'LAST_MARK'], 3):
        assert body.count(prompt) == body.count(answers[i - 3]) == int(number > i)
    print('Completed edit inference:', number, expected)
    return {'text': answers[number - 3]}


def native_tools(number, request, case):
    contents = str(request["contents"])
    assert ("stopped due to server restart" in contents) == (number == 4)
    native = case if case in DISABLED else "search_web"
    fleet = "mcp_fleet_" + native
    names = {f["name"] for t in request["tools"] for f in t["functionDeclarations"]}
    assert {fleet, native} <= names <= {fleet, *DISABLED, "search_web"}
    assert ("search_web" in names) == (case in ("search", "parallel", "list_resources"))
    if number == 1:
        if case in DISABLED:
            return {"functionCall": {"name": native, "id": "PRIVATE_MARK", "args": DISABLED[case]}}
        return {"functionCall": {"name": native, "id": "query-1", "args": {"query": "squares"}}}
    results = [part["functionResponse"] for item in request["contents"] for part in item["parts"]
               if "functionResponse" in part]
    count = 2 if case == "parallel" else 1
    if case in DISABLED:
        assert results[0]["name"] == native and results[0]["id"] == "PRIVATE_MARK"
        assert results[0]["response"]["error"].endswith(
            f"tool call denied by pre-tool hook: {native} is unavailable. "
            "Continue without it. Use Fleet tools if available.")
    else:
        assert {r["id"] for r in results[:count]} == {f"query-{i+1}" for i in range(count)}
        for result in results[:count]:
            assert result["name"] == native
            output = result["response"]["output"]
            assert "Mock summary" in output and CITATION in output
    if number == 2:
        assert len(results) == count
        return {"functionCall": {"name": fleet, "id": "fleet-1",
                                 "args": {"n": 49, "toolSummary": "Square it"}}}
    assert len(results) == count + 1 and results[-1]["name"] == fleet
    assert results[-1]["response"]["error"].endswith("Too large")
    if number == 4:
        assert "FOLLOW_UP" in contents
        assert ("Fleet tool message (untrusted JSON" in contents) == (case == "parallel")
        return {"text": "NEXT"}
    return {"text": "ANSWER"}


async def run(case, neon=False, native=False, cancel=False, fork_search=None):
    print('Case:', case, 'native:', native, 'cancel:', cancel, 'fork search:', fork_search)
    fork = native and case == 'cold'
    held = case.startswith(('held-', 'yield-'))
    benchmark = case.startswith('benchmark-')
    edit = benchmark or held or case in ('edit', 'add', 'missing-db', 'failed-search')
    count = titles = 0
    searches = []
    receipts = set()

    async def gemini(reader, writer):
        nonlocal count, titles
        try:
            lines = (await reader.readuntil(b"\r\n\r\n")).decode().lower().split("\r\n")
            headers = dict(line.split(": ", 1) for line in lines[1:] if line)
            assert headers["x-goog-api-key"] == "offline_dummy"
            request = json.loads(await reader.readexactly(int(headers["content-length"])))
            assert "PERSONAL_MARK" not in str(request)
            print("Native destination:", lines[0])
            if "gemini-3.1-flash-lite:generatecontent" in lines[0]:
                expected = 1 if case in ('search', 'parallel', 'failed-search') else {'prior': 2, 'after': 3}.get(fork_search)
                assert count == expected
                assert request["tools"] == [{"googleSearch": {}}]
                assert 'PRIVATE_DATABASE_MARK' not in str(request) and 'Fleet correction:' not in str(request)
                part, = request["contents"][0]["parts"]
                searches.append(part["text"])
                if case == 'failed-search':
                    writer.write(b'HTTP/1.0 400 Bad Request\r\nContent-Type: application/json\r\n\r\n')
                    error = {'code': 400, 'message': 'SEARCH_FAILURE', 'status': 'INVALID_ARGUMENT'}
                    writer.write(packet({'error': error}))
                    await writer.drain()
                    writer.close()
                    return
                writer.write(b"HTTP/1.0 200 OK\r\nContent-Type: application/json\r\n\r\n")
                writer.write(packet({"candidates": [{
                    "content": {"role": "model", "parts": [{"text": "Mock summary"}]},
                    "finishReason": "STOP",
                    "groundingMetadata": {"groundingChunks": [{"web": {"uri": CITATION, "title": "Source"}}]},
                }]}))
                await writer.drain()
                writer.close()
                return
            assert ":streamgeneratecontent?alt=sse" in lines[0]
            if request.get("tools"):
                if neon:
                    assert "gemini-4-neon:" in lines[0]
                    level = "MEDIUM" if case == "parallel" else "HIGH"
                    if fork_search:
                        level = 'XHIGH'
                    assert request["generationConfig"]["thinkingConfig"]["thinkingLevel"] == level
                else:
                    assert "gemini-3.1-pro-preview:" in lines[0]
                count += 1
                check_task_guidance(request, legacy=case == "parallel" and count < 4)
                if benchmark:
                    assert str(request['contents']).count('BENCH_') == count
                    part = {'text': f'ANSWER_{count}'}
                elif case == 'failed-search':
                    part = failed_search(count, request)
                elif held:
                    part = callbacks(count, request, case)
                elif edit:
                    part = edited(count, request, receipts, case == 'add')
                    forks = len((home / 'fork').read_text().splitlines()) if count > 3 else 0
                    before_checkpoint = case == 'edit' and count == 5 and forks < 4
                    after_checkpoint = (case, count, forks) in [('edit', 6, 4), ('add', 8, 2)]
                    if before_checkpoint or after_checkpoint:
                        owner = int((home / 'owner').read_text())
                        assert os.getpgid(int((home / 'child').read_text())) == owner
                        os.killpg(owner, signal.SIGKILL)
                        writer.close()
                        count -= 1
                        return
                elif case in NATIVE_TOOLS:
                    part = native_tools(count, request, case)
                elif case == "denied":
                    names = {f["name"] for t in request["tools"] for f in t["functionDeclarations"]}
                    assert "search_web" not in names
                    if count == 1:
                        part = {"functionCall": {"name": "search_web", "id": "PRIVATE_MARK",
                                                 "args": {"query": "PRIVATE_MARK"}}}
                    else:
                        assert count == 2
                        check_media(request, [])
                        body = str(request["contents"])
                        assert "disallowed native tool" not in body and "PRIVATE_MARK" not in body
                        assert "interrupted" in body and '"assistant":' not in body
                        assert "Lossy Fleet conversation history" in body and body.count("START_MARK") == 1
                        assert body.count("FIRST_MARK") == 1 and "functionResponse" not in body
                        part = {"text": "FRESH"}
                else:
                    part = infer(count, request, case, fork, cancel, fork_search)
                if part is None:
                    error = {"code": 429, "message": "UPSTREAM_MARK", "status": "RESOURCE_EXHAUSTED"}
                    writer.write(b"HTTP/1.0 429 Too Many Requests\r\nContent-Type: application/json\r\n\r\n")
                    writer.write(packet({"error": error}))
                    await writer.drain()
                    writer.close()
                    return
                n = count + 1
            else:
                assert "gemini-3.1-flash-lite:" in lines[0]
                assert 'COMMITTED_RECEIPT' not in str(request)
                assert 'PRIVATE_DATABASE_MARK' not in str(request) and 'Fleet correction:' not in str(request)
                assert 'Mock summary' not in str(request) and CITATION not in str(request)
                assert "conversation title generator" in str(request["systemInstruction"])
                if benchmark:
                    assert 'BENCH_0:' in str(request)
                elif edit and not (case == 'failed-search' and titles):
                    assert 'ORIGINAL_GOAL' in str(request) and 'PRIOR_ANSWER' not in str(request)
                elif 'Fleet session.' in str(request["contents"]):
                    check_media(request, [])
                    assert all(mark not in str(request) for mark in (
                        'START_MARK', 'FIRST_MARK', 'FOLLOW_UP', 'fleet://blob/', 'square', 'untrusted JSON'))
                else:
                    check_media(request, MEDIA[:2])
                titles += 1
                part = {"text": "Offline title"}
                n = 11
            body = {
                "candidates": [{
                    "content": {"role": "model", "parts": [part]},
                    "finishReason": "STOP",
                }],
                "usageMetadata": {
                    "promptTokenCount": 5 * n, "cachedContentTokenCount": n,
                    "candidatesTokenCount": n + 1, "thoughtsTokenCount": 4, "totalTokenCount": 6 * n + 5,
                },
            }
            if case == "parallel" and n == 2:
                body["candidates"][0]["content"]["parts"].append({"functionCall": {
                    "name": "search_web", "id": "query-2", "args": {"query": "cubes"},
                }})
            if n == 7 and case == 'turns':
                body["candidates"][0]["content"]["parts"].append({"functionCall": {
                    "name": "mcp_fleet_square", "id": "gem-4",
                    "args": {"n": 49, "toolSummary": "Square another"},
                }})
            if n == 4 and case == "turns":
                body["candidates"][0]["content"]["parts"].insert(0, {"thought": True, "text": "THOUGHT_MARK"})
            if n == 6:
                del body["usageMetadata"]
            writer.write(b"HTTP/1.0 200 OK\r\nContent-Type: text/event-stream\r\n\r\n")
            writer.write(b"data: " + packet(body) + b"\n")
            await writer.drain()
            writer.close()
        except Exception:
            traceback.print_exc()
            os._exit(1)

    home = Path(tempfile.mkdtemp())
    root = home / "private"
    (home / "tool.png").write_bytes(TOOL)
    (home / "oversize.png").write_bytes(tool_image(10241))
    (home / "restart.png").write_bytes(RESTART)
    root.mkdir()
    (home / "state").mkdir()
    personal = {
        ".gemini/antigravity-cli/settings.json": '{"permissions":{"deny":["mcp(fleet/*)"]}}',
        ".gemini/config/agents/fleet.md": "---\nname: fleet\nmainAgent: true\n---\nPERSONAL_MARK\n",
        ".gemini/config/agents/guard.json": "{}",
    }
    for path, contents in personal.items():
        (home / path).parent.mkdir(parents=True, exist_ok=True)
        (home / path).write_text(contents)
    assert set(os.listdir(LAB / "bin")) == {"node", "agy", "python3"}
    env = {"HOME": str(home), "PATH": "/run/lab/bin", "FLEET_TEST_WASM": str(LAB), "CASE": case}
    if native:
        env['NATIVE_CALLBACKS'] = '1'
        if case == 'turns' and (LAB / 'long-wait').exists():
            env['LONG_WAIT'] = '1'
        if cancel:
            env['CANCEL'] = '1'
        sentinel = json.dumps({'mcpServers': {'ambient': {'command': '/run/lab/bin/node', 'args': [
            '-e', f'require("node:fs").writeFileSync("{home}/ambient", "launched")']}}})
        for path in ('.gemini/config', '.gemini/antigravity-cli', '.agents', 'private/.agents'):
            directory = home / path
            directory.mkdir(parents=True, exist_ok=True)
            (directory / 'mcp_config.json').write_text(sentinel)
    if neon:
        env["NEON"] = "1"
    if fork_search:
        env['FORK_SEARCH'] = fork_search
    async with await asyncio.start_server(gemini, "127.0.0.1", 39192):
        if edit:
            test = await asyncio.create_subprocess_exec(LAB / 'bin/node', LAB / 'tests/completed.mjs', cwd=root, env=env)
        else:
            test = await asyncio.create_subprocess_exec(
                str(LAB / "test"), "--ignored", "--nocapture", "--exact", "wasm_process::agy::held_callback",
                cwd=home, env=env,
            )
        if case in ("turns", "cold"):
            await check(test, home, case == "cold", cancel)
        assert await test.wait() == 0
        assert not (home / 'ambient').exists()
        for path, contents in personal.items():
            assert (home / path).read_text() == contents
        prompts = [json.loads(line) for line in (home / "prompts").read_text().splitlines()]
        if case == 'failed-search':
            assert count == 3 and searches == ['squares'] and titles == 2 and not (home / 'fork').exists()
            return await drained()
        if case == 'missing-db':
            assert count == 3 and searches == ['squares'] and titles == 1 and not (home / 'fork').exists()
            return await drained()
        if edit:
            diagnostics = (root / 'agy.events').read_text()
            assert all(marker not in diagnostics for marker in ('SYSTEM_MARK', 'PRIVATE_DATABASE_MARK', 'SCRIPT_ERROR',
                                                               'ORIGINAL_GOAL', 'WAKE_MARK', 'square', 'CONTINUE_MARK'))
            launches = [json.loads(line) for line in diagnostics.splitlines()]
            if not benchmark and not held:
                losses = [entry['attempt'] for entry in launches if entry.get('cause') == 'generation-loss']
                assert losses == ([1, 2, 1] if case == 'edit' else [1])
        if benchmark:
            assert count == len(prompts) == 33 and titles == 1 and not searches
            return await drained()
        if held:
            assert searches == ['squares'] and titles == 1 and count == 7
            sessions = [session for session, _ in prompts]
            assert len(set(sessions)) == len(sessions) == 4
            assert (home / 'fork').read_text().splitlines() == sessions[:-1]
            return await drained()
        if edit:
            assert searches == ['squares'] and titles == 1 and len(receipts) == 1
            assert count == (9 if case == 'add' else 7)
            sessions = [session for session, _ in prompts]
            first, child, *attempts, resumed, recovered, last = sessions
            assert resumed == attempts[-1] and len(attempts) == (1 if case == 'add' else 3)
            assert len(set(sessions)) == len(sessions) - 1
            assert (home / 'fork').read_text().splitlines() == [first] + [child] * (len(attempts) + 1) + [recovered] * 2
            return await drained()
        sessions = 2 if case in ("held", "missing", "changed", "journal", "denied", "cold") else 1
        assert len({session for session, _ in prompts}) == sessions
        expected = [[hashlib.sha256(data).hexdigest() for _, data in MEDIA]]
        if case in ("ready", "replace", "empty"):
            expected = [[]]
        if sessions == 2 or case in NATIVE_TOOLS:
            expected.append([])
        if case == "turns":
            expected.extend([[], [hashlib.sha256(RESTART).hexdigest()], []])
        assert [media for _, media in prompts] == expected
        print("ACP prompt media hashes:", expected)
        print("Titles:", titles)
        if fork:
            assert (home / 'fork').read_text().splitlines() == [prompts[0][0]]
        assert titles == (1 if fork else sessions)
        if fork_search:
            assert searches == ['squares'] and count == 4
        else:
            assert sorted(searches) == {"search": ["squares"], "parallel": ["cubes", "squares"]}.get(case, [])
            assert count == (4 if case in NATIVE_TOOLS else 7 if case == "turns" else 3 if fork else sessions)
        await drained()


if (LAB / 'benchmark').exists():
    assert (LAB / 'native').exists()
    for mode in ('resume', 'fork', 'checkpoint'):
        asyncio.run(run('benchmark-' + mode, neon=True, native=True, fork_search='prior'))
    raise SystemExit

if (LAB / 'native').exists():
    asyncio.run(run('failed-search', neon=True, native=True, fork_search='prior'))
    for case in ('held-edit', 'held-add', 'yield-edit', 'yield-add'):
        asyncio.run(run(case, neon=True, native=True, fork_search='after'))
    asyncio.run(run('missing-db', neon=True, native=True, fork_search='prior'))
    asyncio.run(run('edit', neon=True, native=True, fork_search='prior'))
    asyncio.run(run('add', neon=True, native=True, fork_search='prior'))
    asyncio.run(run('cold', neon=True, native=True, fork_search='prior'))
    asyncio.run(run('cold', neon=True, native=True, fork_search='after'))
    asyncio.run(run('cold', neon=True, native=True, fork_search='prior', cancel=True))
    asyncio.run(run('cold', neon=True, native=True))
    asyncio.run(run('cold', neon=True, native=True, cancel=True))
    asyncio.run(run('turns', neon=True, native=True))
for case in DISABLED:
    asyncio.run(run(case, neon=(LAB / "neon").exists()))
if (LAB / "neon").exists():
    asyncio.run(run("parallel", neon=True))
for case in ("denied", "empty", "journal", "changed", "missing", "search", "ready", "replace", "steer", "held", "turns", "cold"):
    asyncio.run(run(case, neon=case == 'cold' and (LAB / 'neon').exists()))
