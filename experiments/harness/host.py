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
MAX_BATCHES = 2
MAX_WIDTH = 2


class Rejected(Exception):
    pass


def encode(value):
    return json.dumps(value, sort_keys=True, ensure_ascii=False, separators=(',', ':')).encode()


def trailing_batches(history):
    batches = 0
    for item in reversed(history):
        if 'user' in item:
            break
        if item.get('local') and any('call' in block for block in item['assistant']):
            batches += 1
    return batches


class Loop:
    def __init__(self):
        self.process = None
        self.stop()

    def stop(self):
        self.token = None
        self.pending = {}
        self.last_resume = self.last_reply = None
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
        self.context = encode(context)
        self.batches = trailing_batches(history)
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
        self.answer({'tools': [dict(t['definition'], _meta={'async': t['async']})
                               for t in self.tools.values()]})

    def request(self, method, message=None):
        if message is None:
            message = self.receive()
        if message.get('jsonrpc') != '2.0' or message.get('method') != method:
            raise Rejected('unexpected harness message')
        if method != 'notifications/initialized':
            self.rpc_id = message['id']
        return message.get('params', {})

    def advance(self):
        frame = self.receive()
        if 'final' in frame:
            self.stop()
            return {'type': 'final', 'text': frame['final']}
        self.batches += 1
        if self.batches > MAX_BATCHES or not 1 <= len(frame['batch']) <= MAX_WIDTH:
            raise Rejected('harness call limit')
        calls = []
        seen = set()
        for message in frame['batch']:
            params = self.request('tools/call', message)
            if self.rpc_id in seen:
                raise Rejected('duplicate RPC id')
            seen.add(self.rpc_id)
            name = params['name']
            if name not in self.tools:
                raise Rejected('tool not offered')
            call = 'loop-' + secrets.token_hex(16)
            self.pending[call] = (self.rpc_id, self.tools[name]['async'])
            calls.append({'id': call, 'name': name, 'arguments': params.get('arguments', {})})
        self.token = secrets.token_hex(16)
        return {'type': 'batch', 'token': self.token, 'calls': calls}

    def match_delta(self, delta):
        """Validate the whole generation before answering even one callback."""
        remaining = self.pending.copy()
        answers = []
        has_sync = any(not background for _, background in remaining.values())
        for event in delta:
            call = event['reply']
            if call not in remaining:
                return None
            rpc, background = remaining.pop(call)
            if event['detached'] and background:
                return None
            state = 'detached' if event['detached'] else 'result'
            answers.append((rpc, call, state, event['result']))
        for call, (rpc, background) in remaining.items():
            if not has_sync or not background:
                return None
            ack = {'content': [{'type': 'text', 'text': 'Pending: ' + call}], 'isError': False}
            answers.append((rpc, call, 'pending', ack))
        return answers

    def exchange(self, request):
        action = request['action']
        context = request['context']
        if 'history' in action:
            self.start(context, action['history'])
            return self.advance()

        fingerprint = encode(request)
        if fingerprint == self.last_resume:
            return self.last_reply
        if (not self.token or action['resume'] != self.token or encode(context) != self.context
                or self.process.poll() is not None):
            return {'type': 'expired'}
        answers = self.match_delta(action['delta'])
        if not answers:
            return {'type': 'expired'}
        self.token = None
        self.pending.clear()
        self.last_resume = self.last_reply = None
        for rpc, call, state, result in answers:
            result['_meta'] = {'call': call, 'state': state}
            self.send({'jsonrpc': '2.0', 'id': rpc, 'result': result})
            with open('callbacks.jsonl', 'ab') as trace:
                trace.write(encode(result) + b'\n')
        self.last_reply = self.advance()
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
