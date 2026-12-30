"""Exercise the embedded bootstrap on Linux without Fleet or a native login."""

import fcntl
import hashlib
import json
import os
import select
import signal
import socket
import subprocess
import sys
import tempfile
import unittest
from pathlib import Path

RUNTIME = Path(__file__).resolve().parents[1] / 'runtime'
COMMAND = ['node', '--input-type=module', '-e', (RUNTIME / 'bootstrap.mjs').read_text(),
           (RUNTIME / 'lock.py').read_text()]
BUNDLE = (json.dumps({name: (RUNTIME / name).read_text()
                      for name in ('worker.mjs', 'native.mjs', 'io.mjs', 'relay.mjs')}) + '\n').encode()


class Ownership(unittest.TestCase):
    def setUp(self):
        self.root = Path(self.enterContext(tempfile.TemporaryDirectory()))
        self.lock = self.root / 'agy.lock'

    def launch(self, group=0):
        worker = self.enterContext(subprocess.Popen(
            COMMAND, cwd=self.root, env={'PATH': f"{self.root}:{os.environ['PATH']}", 'HOME': str(self.root)},
            stdin=subprocess.PIPE, stdout=subprocess.PIPE, process_group=group,
        ))
        self.addCleanup(worker.kill)
        worker.stdin.write(BUNDLE)
        worker.stdin.flush()
        return worker

    def ready(self, worker):
        self.assertTrue(select.select([worker.stdout], [], [], 5)[0])
        name = worker.stdout.read(32).decode()
        self.assertRegex(name, '^[0-9a-f]{32}$')
        return self.root / f'{name}.sock'

    def test_legacy_and_unknown_locks_require_fencing(self):
        self.lock.mkdir(mode=0o700)
        self.assertEqual(self.launch().wait(5), 5)
        unknown = self.lock / 'unknown'
        unknown.mkdir()
        self.assertEqual(self.launch().wait(5), 5)
        unknown.rmdir()
        self.lock.rmdir()
        self.lock.write_text('old lock')
        self.assertEqual(self.launch().wait(5), 5)
        self.assertEqual(self.lock.read_text(), 'old lock')
        self.lock.unlink()
        self.lock.symlink_to('.')
        self.assertEqual(self.launch().wait(5), 5)
        self.assertTrue(self.lock.is_symlink())
        self.assertEqual(list(self.root.iterdir()), [self.lock])
        self.lock.unlink()
        self.assertEqual(self.launch(group=None).wait(5), 6)
        self.ready(self.launch())

    def test_concurrent_first_start(self):
        workers = [self.launch(), self.launch()]
        winners = []
        for worker in workers:
            self.assertTrue(select.select([worker.stdout], [], [], 5)[0])
            if worker.stdout.read(32):
                winners.append(worker)
            else:
                self.assertEqual(worker.wait(5), 2)
        self.assertEqual(len(winners), 1)

    def test_exclusive_until_graceful_exit(self):
        for stop in (signal.SIGTERM, None):
            worker = self.launch()
            path = self.ready(worker)
            with socket.socket(socket.AF_UNIX) as client:
                client.connect(str(path))
                client.sendall(b'{')
                self.assertEqual(self.launch().wait(5), 2)
                if stop:
                    worker.send_signal(stop)
                else:
                    worker.stdin.close()
                self.assertEqual(worker.wait(5), 0)
                self.assertFalse(path.exists())

        events = [json.loads(line) for line in (self.root / 'agy.events').read_text().splitlines()]
        self.assertEqual([entry['event'] for entry in events], ['start', 'shutdown', 'stopped'] * 2)
        self.assertEqual([entry['reason'] for entry in events if 'reason' in entry], ['SIGTERM', 'stdin-eof'])
        self.assertNotEqual(events[0]['incarnation'], events[3]['incarnation'])
        self.assertTrue(all(entry['ageMs'] >= 0 for entry in events))
        self.assertNotIn(path.stem, str(events))

    def test_relay_distinguishes_missing_and_stale_owner_sockets(self):
        for code in (10, 11):
            if code == 11:
                with socket.socket(socket.AF_UNIX) as owner:
                    owner.bind(str(self.root / 'stale.sock'))
            relay = subprocess.run(['node', '--input-type=module', '-e', (RUNTIME / 'relay.mjs').read_text()],
                                   env={'PATH': os.environ['PATH'], 'FLEET_AGY_OWNER': 'stale'}, cwd=self.root,
                                   input=b'private input', capture_output=True, timeout=5)
            self.assertEqual(relay.returncode, code)
            self.assertEqual(relay.stdout + relay.stderr, b'')

    def test_native_child_keeps_the_lock_after_leader_death(self):
        cli = self.root / 'agy'
        cli.write_text(f'''#!{sys.executable} -I
import os, socket
assert os.path.samefile(3, os.environ['HOME'])
with socket.socket(socket.AF_UNIX) as peer:
    peer.settimeout(5)
    peer.connect(os.environ['HOME'] + '/ready')
    peer.recv(1)
''')
        cli.chmod(0o700)
        worker = self.launch()
        path = self.ready(worker)
        with socket.socket(socket.AF_UNIX) as server, socket.socket(socket.AF_UNIX) as client:
            server.settimeout(5)
            server.bind(str(self.root / 'ready'))
            server.listen()
            client.connect(str(path))
            client.sendall(b'{"context":{"provider":"probe","agent":42,"tools":[],"system":"test"},'
                           b'"token":null,"messages":[{"text":"open"}]}\n')
            peer, _ = server.accept()
            with peer:
                worker.kill()
                worker.wait(5)
                directory = os.open(self.root, os.O_DIRECTORY)
                self.addCleanup(os.close, directory)
                with self.assertRaises(BlockingIOError):
                    fcntl.flock(directory, fcntl.LOCK_EX | fcntl.LOCK_NB)

    def test_leader_death_with_a_survivor_without_inherited_fds(self):
        worker = self.launch()
        self.ready(worker)
        journal = self.root / (hashlib.sha256(b'["probe", 42]').hexdigest() + '.json')
        journal.write_bytes(b'{"session":"uncertain"}\n')
        directory = os.open(self.root, os.O_DIRECTORY)
        self.addCleanup(os.close, directory)
        with self.assertRaises(BlockingIOError):
            fcntl.flock(directory, fcntl.LOCK_EX | fcntl.LOCK_NB)
        with subprocess.Popen(['cat'], stdin=subprocess.PIPE, process_group=worker.pid) as survivor:
            worker.kill()
            worker.wait(5)
            fcntl.flock(directory, fcntl.LOCK_EX | fcntl.LOCK_NB)
            fcntl.flock(directory, fcntl.LOCK_UN)
            self.assertEqual(self.launch().wait(5), 2)
            survivor.stdin.close()
        replacement = self.launch()
        self.ready(replacement)
        os.killpg(replacement.pid, signal.SIGKILL)
        replacement.wait(5)
        path = self.ready(self.launch())
        with socket.socket(socket.AF_UNIX) as client:
            client.settimeout(5)
            client.connect(str(path))
            client.sendall(b'{"context":{"provider":"probe","agent":42},"token":null,"messages":[]}\n')
            with client.makefile('rb') as output:
                reply = json.loads(output.readline())
            self.assertEqual(reply['type'], 'stall')
            self.assertIn('interrupted agy generation', reply['message'])
        self.assertEqual(journal.read_bytes(), b'{"session":"uncertain"}\n')


if __name__ == '__main__':
    unittest.main()
