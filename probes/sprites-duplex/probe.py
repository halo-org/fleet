"""Offline transport experiment. Run under unshare as described in README.md."""

import base64
import os
import select
import subprocess
import tempfile
import threading
import time
from concurrent.futures import ThreadPoolExecutor
from contextlib import contextmanager
from http.client import HTTPConnection
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
from pathlib import Path
from urllib.parse import quote, urlencode


ROOT = Path(__file__).resolve().parents[2]
EXEC = (ROOT / 'fleet-plugin-sprites/src/exec.rs').read_text()
WRAPPER = EXEC.split('const SCRIPT: &str = r#"', 1)[1].split('"#;', 1)[0]
HEADERS = {'Content-Type': 'application/octet-stream', 'Sprites-Api-Beta': '2026-12-01'}

# A native loop that cannot finish a turn until the caller answers its challenge.
HARNESS = r'''n=0
while IFS= read -r prompt; do
    if [[ $prompt == stop ]]; then exit 0; fi
    ((++n))
    printf 'progress %s\n' "$n"
    printf 'tool %s:%s %s\n' "$$" "$n" "$prompt"
    IFS= read -r answer || exit 17
    [[ $answer == "result $$:$n" ]] || exit 18
    printf 'done %s\n' "$n"
done
'''
READ = 'IFS= read -r line <out && printf "%s\\n" "$line"'
WRITE = 'cat >in'


def path(script):
    query = [('cmd', arg) for arg in ['bash', '-c', script, 'bash']]
    query.extend([('stdin', 'true'), ('timeout_ms', '15000')])
    return '/v1/sprites/runner/exec?' + urlencode(query, quote_via=quote)


def body(directory, script, stdin):
    fields = ['5.000', '4096', directory, '0', '3', 'bash', '-c', script, '']
    return ('\0'.join(fields) + '\0').encode() + stdin


@contextmanager
def child(directory, script):
    with subprocess.Popen(
        ['/bin/bash', '-c', script, 'bash'], cwd=directory,
        env={'PATH': '/usr/bin:/bin', 'TMPDIR': directory},
        stdin=subprocess.PIPE, stdout=subprocess.PIPE,
    ) as proc:
        try:
            yield proc
        finally:
            if proc.poll() is None:
                proc.kill()


class FakeSprite(BaseHTTPRequestHandler):
    protocol_version = 'HTTP/1.1'
    timeout = 10

    def log_message(self, *args):
        pass

    def do_POST(self):
        if 'Authorization' in self.headers:
            return self.send_error(403)
        if self.path == path(HARNESS):
            return self.streaming_exec()
        if self.path == path(WRAPPER):
            return self.buffered_exec()
        self.send_error(404)

    def streaming_exec(self):
        assert self.headers['Transfer-Encoding'] == 'chunked'
        self.send_response(200)
        self.send_header('Transfer-Encoding', 'chunked')
        self.end_headers()
        with child(self.server.directory, HARNESS) as proc, ThreadPoolExecutor(1) as pool:
            upload = pool.submit(self.copy_chunks, proc.stdin)
            for line in proc.stdout:
                reply = b'\x01' + line
                self.wfile.write(b'%x\r\n%s\r\n' % (len(reply), reply))
            upload.result()
            status = proc.wait(timeout=5)
            self.wfile.write(b'2\r\n\x03' + bytes([status]) + b'\r\n0\r\n\r\n')

    def copy_chunks(self, pipe):
        with pipe:
            while size := int(self.rfile.readline(), 16):
                pipe.write(self.rfile.read(size))
                pipe.flush()
                assert self.rfile.read(2) == b'\r\n'
            assert self.rfile.readline() == b'\r\n'

    def buffered_exec(self):
        # Only the two fixed commands below. Never evaluate arbitrary HTTP input.
        directory = self.server.directory
        data = self.rfile.read(int(self.headers['Content-Length']))
        if data == body(directory, READ, b''):
            self.server.reading.set()
        elif not data.startswith(body(directory, WRITE, b'')):
            return self.send_error(400)
        with child(directory, WRAPPER) as proc:
            out, _ = proc.communicate(data, timeout=8)
            assert proc.returncode == 0
        response = b'\x01' + out + b'\x03\x00'
        self.send_response(200)
        self.send_header('Content-Length', str(len(response)))
        self.end_headers()
        self.wfile.write(response)


def connect(server):
    return HTTPConnection(*server.server_address, timeout=10)


def captured(output, expected):
    status, size, head, tail, err_size, err, err_tail = output.splitlines()
    assert status == f'exit {expected}'.encode(), (status, base64.b64decode(err))
    out = base64.b64decode(head, validate=True)
    assert len(out) == int(size) and (tail, err_size, err, err_tail) == (b'', b'0', b'', b'')
    return out


def batch(server, script, data=b''):
    conn = connect(server)
    try:
        payload = body(server.directory, script, data)
        conn.request('POST', path(WRAPPER), payload, HEADERS)
        response = conn.getresponse()
        assert response.status == 200
        wire = response.read()
        assert wire.startswith(b'\x01') and wire.endswith(b'\x03\x00')
        return captured(wire[1:-2], 0)
    finally:
        conn.close()


def turns(exchange, receive):
    pid = None
    for n, prompt in enumerate([b'first', b'second'], 1):
        assert exchange(prompt + b'\n') == f'progress {n}\n'.encode()
        tool, token, echo = receive().split()
        assert tool == b'tool' and echo == prompt
        if pid is None:
            pid = int(token.split(b':')[0])
        assert token == f'{pid}:{n}'.encode()
        assert exchange(b'result ' + token + b'\n') == f'done {n}\n'.encode()
    return pid


def direct(server):
    conn = connect(server)
    try:
        conn.putrequest('POST', path(HARNESS))
        conn.putheader('Transfer-Encoding', 'chunked')
        for name, value in HEADERS.items():
            conn.putheader(name, value)
        conn.endheaders()
        response = None

        def exchange(line):
            for part in [line[:-1], line[-1:]]:
                conn.send(b'%x\r\n%s\r\n' % (len(part), part))
            return receive()

        def receive():
            nonlocal response
            if response is None:
                response = conn.getresponse()
                assert response.status == 200
            reply = response.readline()
            assert reply.startswith(b'\x01')
            return reply[1:]

        pid = turns(exchange, receive)
        conn.send(b'0\r\n\r\n')
        assert response.read() == b'\x03\x00'
        print(f'PASS direct: six replies from pid {pid} before request EOF, then exit 0')
    finally:
        conn.close()


def control(directory):
    # Isolate the plugin wrapper from any buffering in HTTP.
    with child(directory, WRAPPER) as proc:
        proc.stdin.write(body(directory, HARNESS, b'first\n'))
        proc.stdin.flush()
        deadline = time.monotonic() + 3
        while True:
            spool = next(Path(directory).glob('tmp.*/1'), None)
            if spool and (challenge := spool.read_bytes()).endswith(b':1 first\n'):
                break
            assert time.monotonic() < deadline, 'no challenge in stdout spool'
            time.sleep(0.01)
        assert challenge.startswith(b'progress 1\ntool ')
        assert proc.poll() is None and not select.select([proc.stdout], [], [], 0)[0]
        output, _ = proc.communicate(timeout=5)
        assert proc.returncode == 0 and captured(output, 17) == challenge
        print('PASS control: challenge on disk but not stdout until stdin EOF (exit 17)')


def split(server):
    for name in ['in', 'out']:
        os.mkfifo(Path(server.directory, name), 0o600)
    script = 'exec 0<>in 1<>out\n' + HARNESS
    with child(server.directory, script) as runner, ThreadPoolExecutor(1) as pool:
        def receive():
            return batch(server, READ)

        def exchange(line):
            server.reading.clear()
            reply = pool.submit(receive)
            assert server.reading.wait(timeout=5)
            assert batch(server, WRITE, line) == b''
            return reply.result()

        assert turns(exchange, receive) == runner.pid
        assert batch(server, WRITE, b'stop\n') == b''
        assert runner.wait(timeout=5) == 0
        print(f'PASS split: six replies from pid {runner.pid} over buffered execs, then stop')


def run():
    with (
        tempfile.TemporaryDirectory() as directory,
        ThreadingHTTPServer(('127.0.0.1', 0), FakeSprite) as server,
    ):
        server.directory = directory
        server.reading = threading.Event()
        thread = threading.Thread(target=server.serve_forever)
        thread.start()
        try:
            direct(server)
            control(directory)
            split(server)
        finally:
            server.shutdown()
            thread.join()


if __name__ == '__main__':
    if not __debug__:
        raise RuntimeError('Run without -O; assertions are part of the experiment')
    run()
