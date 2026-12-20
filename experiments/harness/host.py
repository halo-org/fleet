"""One trusted supervisor per private workspace. Only `exchange` runs per generate."""

import json
import secrets
import signal
import socket
import subprocess
import sys
from contextlib import suppress
from pathlib import Path

SOCKET = 'harness.sock'
LIMIT = 64 * 1024
MAX_CALLS = 2


class Rejected(Exception):
    pass


def encode(value):
    return json.dumps(value, sort_keys=True, ensure_ascii=False, separators=(',', ':')).encode()


def split_history(history):
    """Remove the current loop's completed calls from the bootstrap transcript."""
    tape = []
    while len(history) >= 2 and 'reply' in history[-1] and history[-2].get('local'):
        reply = history.pop()
        call = history.pop()
        if reply['reply'] != call['call']:
            raise Rejected('unpaired result')
        tape.append((call, reply['result']))
    if not history or 'user' not in history[-1]:
        raise Rejected('unsupported replay prefix')
    return history, tape


class Loop:
    def __init__(self):
        self.process = None
        self.pending = None
        self.last_resume = None
        self.last_reply = None

    def stop(self):
        self.pending = None
        if self.process:
            self.process.kill()
            self.process.wait()
            with suppress(OSError):
                self.process.stdin.close()
            with suppress(OSError):
                self.process.stdout.close()
            self.process = None

    def send(self, message):
        self.process.stdin.write(encode(message) + b'\n')
        self.process.stdin.flush()

    def receive(self):
        line = self.process.stdout.readline(LIMIT + 1)
        if len(line) > LIMIT:
            raise Rejected('harness frame too large')
        if not line:
            raise Rejected('harness exited before yielding')
        return json.loads(line)

    def answer(self, result):
        self.send({'jsonrpc': '2.0', 'id': self.rpc_id, 'result': result})

    def start(self, context, history):
        self.stop()
        self.last_resume = self.last_reply = None
        self.context = encode(context)
        self.calls = 0
        self.tools = {t['definition']['name']: t for t in context['tools']}
        self.process = subprocess.Popen(
            [sys.executable, '-I', 'fake.py'], stdin=subprocess.PIPE, stdout=subprocess.PIPE
        )
        self.send({'system': context['system'], 'history': history})
        self.request('initialize')
        self.answer({'protocolVersion': '2025-06-18', 'capabilities': {'tools': {}},
                     'serverInfo': {'name': 'fleet-scratch', 'version': '0'}})
        self.request('notifications/initialized')
        self.request('tools/list')
        self.answer({'tools': [t['definition'] for t in self.tools.values()]})

    def request(self, method, message=None):
        if message is None:
            message = self.receive()
        if message.get('jsonrpc') != '2.0' or message.get('method') != method:
            raise Rejected('unexpected harness message')
        if method != 'notifications/initialized':
            self.rpc_id = message['id']
        return message.get('params', {})

    def advance(self, tape):
        while True:
            message = self.receive()
            if 'final' in message:
                if tape:
                    raise Rejected('replay ended early')
                self.stop()
                return {'type': 'final', 'text': message['final']}
            params = self.request('tools/call', message)
            self.calls += 1
            if self.calls > MAX_CALLS:
                raise Rejected('harness call limit')
            name = params['name']
            if name not in self.tools:
                raise Rejected('tool not offered')
            arguments = params.get('arguments', {})
            if not tape:
                self.pending = 'loop-' + secrets.token_hex(16)
                return {'type': 'call', 'id': self.pending, 'name': name, 'arguments': arguments}
            expected, result = tape.pop()
            if (self.tools[name]['key'] != expected['key'] or
                    encode(arguments) != encode(expected['arguments'])):
                raise Rejected('replay diverged')
            self.answer(result)

    def exchange(self, request):
        action = request['action']
        context = request['context']
        if 'history' in action:
            history, tape = split_history(action['history'])
            self.start(context, history)
            return self.advance(tape)

        fingerprint = encode(request)
        if fingerprint == self.last_resume:
            return self.last_reply
        if (action['resume'] != self.pending or encode(context) != self.context or
                self.process.poll() is not None):
            return {'type': 'expired'}
        self.pending = None
        self.answer(action['result'])
        self.last_reply = self.advance([])
        self.last_resume = fingerprint
        return self.last_reply


def deadline(*_):
    raise Rejected('harness step timed out')


def serve():
    signal.signal(signal.SIGALRM, deadline)
    loop = Loop()
    with socket.socket(socket.AF_UNIX) as listener:
        Path(SOCKET).unlink(missing_ok=True)
        listener.bind(SOCKET)
        listener.listen()
        listener.settimeout(30)
        print('ready', flush=True)
        try:
            while True:
                try:
                    connection, _ = listener.accept()
                except TimeoutError:
                    loop.stop()
                    continue
                with connection:
                    connection.settimeout(4)
                    try:
                        request = connection.makefile('rb').read(LIMIT + 1)
                        if not request:
                            continue
                        if request == b'shutdown':
                            return
                        signal.alarm(2)
                        reply = loop.exchange(json.loads(request))
                        if len(encode(reply)) > LIMIT:
                            raise Rejected('harness reply too large')
                    except Rejected as error:
                        loop.stop()
                        reply = {'type': 'rejected', 'reason': str(error)}
                    except (OSError, ValueError, KeyError, TypeError, AttributeError):
                        loop.stop()
                        reply = {'type': 'rejected', 'reason': 'broken harness protocol'}
                    finally:
                        signal.alarm(0)
                    try:
                        connection.sendall(encode(reply))
                    except (BrokenPipeError, ConnectionResetError):
                        pass  # The caller may retry a consumed resume.
        finally:
            loop.stop()


def exchange():
    with socket.socket(socket.AF_UNIX) as client:
        client.connect(SOCKET)
        client.sendall(sys.stdin.buffer.read(LIMIT + 1))
        client.shutdown(socket.SHUT_WR)
        reply = client.makefile('rb').read(LIMIT + 1)
        if not reply:
            sys.exit('supervisor closed without a reply')
        sys.stdout.buffer.write(reply)


if __name__ == '__main__':
    {'serve': serve, 'exchange': exchange}[sys.argv[1]]()
