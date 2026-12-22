"""Single owner of a provider's private agy sessions and held callbacks."""

import asyncio
import hashlib
import json
import os
import secrets
from pathlib import Path
from weakref import WeakValueDictionary

from native import COMMANDS, Job, LIMIT, Stall, packet, require


class LaunchError(Exception):
    pass


def digest(value):
    return hashlib.sha256(json.dumps(value, sort_keys=True, allow_nan=False).encode()).hexdigest()


def save(path, state):
    temp = path.with_suffix(".tmp")
    with temp.open("wb") as f:
        f.write(packet(state))
        f.flush()
        os.fsync(f.fileno())
    temp.replace(path)
    fd = os.open(path.parent, os.O_DIRECTORY)
    try:
        os.fsync(fd)
    finally:
        os.close(fd)


def confirm_steering(path, request_id):
    approval = path.with_suffix(".steer")
    require(approval.exists() and approval.read_text().strip() == request_id,
            f"Check for interruption before steering. Confirm {request_id} in {approval.name}")
    approval.unlink()


class Worker:
    def __init__(self, lock):
        self.lock = lock
        self.live = {}
        self.locks = WeakValueDictionary()
        self.reapers = set()

    async def reap(self, key, job):
        try:
            await asyncio.wait_for(job.process.wait(), 1800)
        except TimeoutError:
            pass
        async with self.locks.setdefault(key, asyncio.Lock()):
            if self.live.get(key) is job:
                self.live.pop(key)
                await job.close()

    async def generate(self, request, preview):
        context = request["context"]
        key = digest([context["provider"], context["agent"]])
        async with self.locks.setdefault(key, asyncio.Lock()):
            async with asyncio.timeout(540):
                return await self.step(key, request, preview)

    async def step(self, key, request, preview):
        path = Path(key + ".json")
        home = Path.cwd() / key
        context = request["context"]
        scope = digest(context)
        request_id = digest(request)
        messages, result = request["messages"], request["result"]
        require(all(message.strip() for message in messages), "empty agy input")
        for message in messages:
            text = message.casefold()
            require(not any("/" + command in text for command in COMMANDS),
                    "agy ACP cannot disable slash commands")
        job = self.live.get(key)
        session = None
        initial = None
        state = json.loads(path.read_bytes()) if path.exists() else None
        if state is None:
            require(not home.exists(), "missing agy journal")
        previous = state and state.get("response")
        if previous and state["request"] != request_id and previous["type"] == "ready" and request["token"] is None:
            require(messages and not result, "expected initial agy input")
            if job:
                await job.close()
                self.live.pop(key)
                job = None
            previous = None
            state = None
        if previous:
            require(state["scope"] == scope, "agy context changed; reconcile the previous session")
            session = state["session"]
            call = previous.get("call")
            if call:
                require(job and job.session == session and job.holding(call),
                        "lost agy callback; reconcile the committed tool and native session")
            if state["request"] == request_id:
                return previous
            require(previous["token"] == request["token"], "stale or divergent agy request")
            if previous["type"] == "ready":
                require(not result and previous["session"] == session, "unexpected initial result")
                initial = state["initial"]
                if messages:
                    confirm_steering(path, request_id)
            elif call:
                require(result and result["id"] == call["id"], "missing or mismatched Fleet result")
                if messages:
                    confirm_steering(path, request_id)
            else:
                require(not job and not result and messages, "expected a new agy task")
        else:
            require(state is None or state.get("opening"),
                    "interrupted agy generation; reconcile native and Fleet history")
            require(not job and not result and messages and request["token"] is None,
                    "missing agy session state")
            save(path, {"opening": True})

        state = {"scope": scope, "session": session, "request": request_id}
        try:
            if job is None:
                job = Job(home, context, self.lock)
                try:
                    async with asyncio.timeout(60):
                        await job.start(session)
                except Stall:
                    raise
                except Exception as error:
                    raise LaunchError(f"could not initialize agy: {type(error).__name__}") from error
                reaper = asyncio.create_task(self.reap(key, job))
                self.reapers.add(reaper)
                reaper.add_done_callback(self.reapers.discard)
                state["session"] = job.session
            token = secrets.token_hex(32)
            if session is None:
                state["initial"] = messages
                response = {"type": "ready", "token": token, "session": job.session}
            else:
                if initial is not None:
                    job.steering.extend(messages)
                    messages = initial
                save(path, state)
                output = await job.advance(result, messages, preview)
                response = {"type": "segment", "token": token, **output}
            if response["type"] == "ready" or "call" in response:
                self.live[key] = job
            else:
                await job.close()
                self.live.pop(key, None)
            save(path, {**state, "response": response})
            return response
        except BaseException:
            self.live.pop(key, None)
            if job:
                await job.close()
            raise

    async def handle(self, reader, writer):
        async def preview(text):
            if not writer.is_closing():
                try:
                    writer.write(packet({"type": "text", "text": text}))
                    await writer.drain()
                except ConnectionError:
                    writer.close()

        try:
            async with asyncio.timeout(30):
                request = json.loads(await reader.readline())
            response = await self.generate(request, preview)
        except LaunchError as error:
            response = {"type": "retry", "message": str(error)}
        except Stall as error:
            response = {"type": "stall", "message": str(error)}
        except Exception as error:
            response = {"type": "stall", "message": f"agy worker {type(error).__name__}; check session state"}
        try:
            writer.write(packet(response))
            await writer.drain()
        except ConnectionError:
            pass
        finally:
            writer.close()


async def serve(lock):
    worker = Worker(lock)
    owner = secrets.token_hex(16)
    path = Path(owner + ".sock")
    loop = asyncio.get_running_loop()
    closed = asyncio.Event()
    server = await asyncio.start_unix_server(worker.handle, path, limit=LIMIT)
    loop.add_reader(0, closed.set)
    try:
        print(owner, end="", flush=True)
        await closed.wait()
    finally:
        server.close()
        loop.remove_reader(0)
        path.unlink(missing_ok=True)
        await asyncio.gather(*(job.close() for job in worker.live.values()))
