"""Crash a handler subprocess at durable boundaries. Separate SQLite effect sink."""

import os
import sqlite3
import subprocess
import sys
from pathlib import Path
from tempfile import TemporaryDirectory

SCHEMA = """
create table bindings(child primary key, definition, capture, closed default 0);
create table calls(child, invocation, arg, result, primary key(child, invocation));
insert into bindings(child, definition, capture) values (1, 'add/v1', 7), (2, 'add/v1', 9);
"""


def close(db, child):
    with db:
        db.execute("update bindings set closed=1 where child=?", (child,))
        db.execute(
            "update calls set result='cancel' where child=? and result is null",
            (child,),
        )


def run(db, sink, child=1, invocation=10, arg=3, keyed=True, cut="", cancel=""):
    def boundary(name):
        if name == cancel:
            close(db, child)
        if name == cut:
            os._exit(77)

    key = (child, invocation)
    with db:
        db.execute("begin immediate")
        version, capture, closed = db.execute(
            "select definition, capture, closed from bindings where child=?", (child,)
        ).fetchone()
        old = db.execute(
            "select arg, result from calls where child=? and invocation=?", key
        ).fetchone()
        if old:
            if old[0] != arg:
                return "conflict"
            if old[1] is not None:
                return old[1]
        if closed:
            return "closed"
        if not old:
            db.execute("insert into calls values (?, ?, ?, null)", (*key, arg))
    boundary("accepted")
    assert version == "add/v1"
    value = capture + arg
    # External commit is deliberately not atomic with the result receipt.
    with sink:
        op = f"{child}/{invocation}/0" if keyed else None
        sink.execute("insert or ignore into effects values (?, ?)", (op, value))
    boundary("effect")
    with db:
        db.execute(
            "update calls set result=? where child=? and invocation=? and result is null",
            (value, *key),
        )
    boundary("result")
    return db.execute(
        "select result from calls where child=? and invocation=?", key
    ).fetchone()[0]


def trial(keyed, cut):
    with TemporaryDirectory() as path:
        db = sqlite3.connect(Path(path) / "host")
        sink = sqlite3.connect(Path(path) / "sink")
        db.executescript(SCHEMA)
        sink.execute("create table effects(op unique, value)")
        # Unkeyed operations use SQL NULL, which does not conflict with another NULL.
        proc = subprocess.run(
            [sys.executable, str(Path(__file__).resolve()), cut, str(int(keyed))],
            check=False,
            cwd=path,
            timeout=10,
        )
        assert proc.returncode == 77
        for _ in range(10):
            assert run(db, sink, keyed=keyed) == 10
        count = sink.execute("select count(*) from effects").fetchone()[0]
        assert count == 1 + (not keyed and cut == "effect")
        print(f"crash after {cut:8} keyed={int(keyed)} effects={count} (10 replays)")
        db.close()
        sink.close()


def cancellation():
    db = sqlite3.connect(":memory:")
    sink = sqlite3.connect(":memory:")
    db.executescript(SCHEMA)
    sink.execute("create table effects(op unique, value)")
    assert run(db, sink, cancel="effect") == "cancel"
    close(db, 1)
    assert run(db, sink) == "cancel"
    assert run(db, sink, invocation=11) == "closed"
    assert run(db, sink, child=2, cancel="result") == 12
    assert run(db, sink, child=2) == 12
    assert run(db, sink, child=2, arg=4) == "conflict"
    assert sink.execute("select value from effects order by value").fetchall() == [
        (10,),
        (12,),
    ]
    print(
        "close before receipt: cancel, effect remains; close after: result retained; sibling isolated"
    )
    db.close()
    sink.close()


def callback_order():
    # A reentrant script assigns nested call keys by callback arrival order.
    for scoped in (False, True):
        db = sqlite3.connect(":memory:")
        sink = sqlite3.connect(":memory:")
        db.executescript(SCHEMA)
        sink.execute("create table effects(op unique, value)")

        def deliver(order, scoped=scoped, db=db, sink=sink):
            results = []
            for position, worker in enumerate(order):
                key = (worker, 0) if scoped else (1, position)
                results.append(run(db, sink, *key, arg=worker))
            return results

        first = deliver([1, 2])
        assert deliver([2, 1]) == (first[::-1] if scoped else ["conflict"] * 2)
        assert sink.execute("select count(*) from effects").fetchone()[0] == 2
        db.close()
        sink.close()
    print("reversed arrivals: 2 positional conflicts, 0 per-invocation conflicts")


if __name__ == "__main__":
    if len(sys.argv) > 1:
        run(
            sqlite3.connect("host"),
            sqlite3.connect("sink"),
            cut=sys.argv[1],
            keyed=bool(int(sys.argv[2])),
        )
    else:
        for stage in ("accepted", "effect", "result"):
            for dedup in (False, True):
                trial(dedup, stage)
        cancellation()
        callback_order()
