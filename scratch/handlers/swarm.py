"""Deterministic single-step scheduler. Empty ready queue + pending join = stuck."""

from collections import deque
from random import Random


class Reply:
    def __init__(self):
        self.value = None
        self.listeners = []

    def then(self, resume):
        if self.value is None:
            self.listeners.append(resume)
        else:
            resume(self.value)

    def finish(self, value):
        assert self.value is None and value is not None
        self.value = value
        for resume in self.listeners:
            resume(value)
        self.listeners.clear()


class Swarm:
    def __init__(self, mode, slots=8, limit=100_000, guard=True):
        self.mode = mode
        self.slots = slots
        self.limit = limit
        self.guard = guard
        self.ready = deque()
        self.queue = deque()
        self.workers = {}
        self.waiting = {}
        self.join = Reply()
        self.active = self.peak = self.busy = 0
        self.shared = 0

    def spawn(self, worker, handler):
        assert worker not in self.workers
        self.workers[worker] = (handler, Reply())

    def wait(self, caller, target):
        if self.guard:
            node = target
            while node != caller and node in self.waiting:
                node = self.waiting[node]
            if node == caller:
                error = Reply()
                error.finish("cycle")
                return error
        self.waiting[caller] = target
        return self.workers[target][1]

    def submit(self, worker):
        handler, reply = self.workers[worker]
        if self.active >= self.limit:
            self.busy += 1
            reply.finish("busy")
            return
        self.active += 1
        self.peak = max(self.active, self.peak)
        code = handler(self, worker)
        hold = self.mode == "host-held"

        def resume(value):
            if hold:
                self.ready.append(lambda: step(value))
            else:
                self.schedule(lambda: step(value))

        def step(value=None):
            self.waiting.pop(worker, None)
            try:
                awaited = code.send(value)
            except StopIteration as end:
                self.active -= 1
                reply.finish(end.value)
                if hold:
                    self.slots += 1
                    self.admit()
            else:
                awaited.then(resume)
            if not hold:
                self.slots += 1
                self.admit()

        if self.mode == "parent-inbox":
            self.join.then(lambda _: self.schedule(step))
        else:
            self.schedule(step)

    def schedule(self, step):
        self.queue.append(step)
        self.admit()

    def admit(self):
        if self.queue and self.slots:
            self.slots -= 1
            self.ready.append(self.queue.popleft())

    def run(self, roots, window=None):
        # Parent concurrently asks workers and awaits every response, including errors.
        pending = set(roots)
        incoming = deque(roots)

        def start():
            if not incoming:
                return
            worker = incoming.popleft()
            self.workers[worker][1].then(lambda _: complete(worker))
            self.submit(worker)

        def complete(worker):
            pending.remove(worker)
            if incoming and window:
                self.ready.append(start)
            if not pending:
                self.join.finish("done")

        for _ in range(min(window or len(roots), len(roots))):
            start()
        while self.ready:
            self.ready.popleft()()
        assert bool(pending) == (self.join.value is None)
        return [self.workers[w][1].value for w in roots]


def define(offset, depth):
    # Parent-defined tool captures a per-worker constant. Worker awaits its result.
    def handler(s, worker):
        if depth:
            child = (worker, depth)
            s.spawn(child, define(offset, depth - 1))
            s.submit(child)
            return (yield s.wait(worker, child))
        observed = s.shared
        io = Reply()
        if s.mode == "pump-ordered":
            # message_agent was issued first. The nested I/O completes, but its
            # result cannot be delivered until the earlier reply is delivered.
            first = s.workers[0][1]
            s.ready.append(lambda: first.then(lambda _: io.finish(10)))
        else:
            s.ready.append(lambda: io.finish(10))
        value = yield io
        if s.mode.startswith("pump"):
            s.shared = observed + 1
        return offset + value

    return handler


def batch(mode, count, depth, window=None, **options):
    s = Swarm(mode, **options)
    for w in range(count):
        s.spawn(w, define(w, depth))
    values = s.run(range(count), window)
    done = sum(isinstance(x, int) for x in values)
    assert all(v in (None, "busy") or v == w + 10 for w, v in enumerate(values))
    print(
        f"{mode:14} n={count:5} depth={depth:2} ok={done:5} "
        f"stuck={values.count(None):5} busy={s.busy:5} peak={s.peak:5}",
        f"counter={s.shared}" if mode.startswith("pump") else f"window={window}",
    )
    return s, done


def cycles():
    def link(target):
        def handler(s, worker):
            return (yield s.wait(worker, target))

        return handler

    for n in (1, 2, 17):
        for guard in (False, True):
            for seed in range(100):
                roots = list(range(n))
                Random(seed).shuffle(roots)
                s = Swarm("host", guard=guard)
                for w in roots:
                    s.spawn(w, link((w + 1) % n))
                assert s.run(roots) == ["cycle" if guard else None] * n
    print(
        "self/pair/17-worker rings x 100 orders: stuck unguarded, cycle error propagated guarded"
    )


if __name__ == "__main__":
    for mode in ("parent-inbox", "pump-ordered", "pump", "host-held", "host"):
        s, done = batch(mode, 64, 2)
        assert done == (64 if mode in ("pump", "host") else 0)
        if mode == "pump":
            assert s.shared < done
    assert batch("host-held", 1, 8)[1] == 0
    assert batch("host", 1, 64, slots=1)[1] == 1
    assert batch("host", 10_000, 2)[1] == 10_000
    s, done = batch("host", 10_000, 0, limit=128)
    assert (done, s.busy, s.peak) == (128, 9872, 128)
    s, done = batch("host", 128, 1, limit=128)
    assert s.join.value and done == 0 and s.busy == 128
    s, done = batch("host", 10_000, 2, limit=128, window=42)
    assert done == 10_000 and s.peak <= 126 and not s.active
    cycles()
