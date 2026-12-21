# Appended to fake.py in the provider's single-file runner.
import fcntl
import secrets
import signal
import socket
import subprocess
from contextlib import suppress
from pathlib import Path

SOCKET = 'run/sock'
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
        self.last_resume = self.last_reply = None
        self.previews = {}
        self.cursor = None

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
        self.last_resume = None
        self.previews.clear()
        self.cursor = None
        self.context = encode(context)
        self.calls = 0
        self.tools = {t['definition']['name']: t for t in context['tools']}
        self.process = subprocess.Popen(
            [sys.executable, '-I', '-S', 'runner.py', 'child'],
            stdin=subprocess.PIPE, stdout=subprocess.PIPE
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
            if 'delta' in message:
                if tape or len(self.previews) >= 4:
                    raise Rejected('unexpected preview')
                self.cursor = secrets.token_hex(16)
                return {'type': 'preview', 'delta': message['delta'], 'next': self.cursor}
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
        if 'next' in request:
            cursor = request['next']
            if cursor in self.previews:
                return self.previews[cursor]
            if not self.cursor or self.cursor != cursor:
                return {'type': 'expired'}
            self.cursor = None
            self.send({'continue': True})
            reply = self.advance([])
            if reply['type'] == 'call':
                raise Rejected('text before a tool call is unsupported')
            self.previews[cursor] = reply
            return reply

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
        self.previews.clear()
        self.answer(action['result'])
        self.last_reply = self.advance([])
        self.last_resume = fingerprint
        return self.last_reply


def deadline(*_):
    raise Rejected('harness step timed out')


def step(loop, request, oneshot=False):
    try:
        signal.alarm(2)
        reply = loop.exchange(json.loads(request))
        while oneshot and reply['type'] == 'preview':
            reply = loop.exchange({'next': reply['next']})
        if len(encode(reply)) > LIMIT:
            raise Rejected('harness reply too large')
        return encode(reply)
    except Rejected as error:
        reason = str(error)
    except (OSError, ValueError, KeyError, TypeError, AttributeError):
        reason = 'broken harness protocol'
    finally:
        signal.alarm(0)
    loop.stop()
    loop.last_resume = loop.cursor = None
    loop.previews.clear()
    return encode({'type': 'rejected', 'reason': reason})


def oneshot():
    loop = Loop()
    try:
        sys.stdout.buffer.write(step(loop, sys.stdin.buffer.read(LIMIT + 1), oneshot=True))
    finally:
        loop.stop()


def serve():
    loop = Loop()
    with socket.socket(fileno=int(sys.argv[2])) as listener:
        listener.settimeout(30)
        try:
            while True:
                try:
                    connection, _ = listener.accept()
                except TimeoutError:
                    return
                with connection, suppress(OSError):
                    connection.settimeout(4)
                    with connection.makefile('rb') as stream:
                        request = stream.read(LIMIT + 1)
                    if not request:
                        continue
                    if request == b'shutdown':
                        return
                    if request == b'poweroff' and os.getpgrp() == os.getpid():
                        os.killpg(os.getpid(), signal.SIGKILL)
                    reply = step(loop, request)
                    connection.sendall(reply)
        finally:
            loop.stop()
            Path(SOCKET).unlink(missing_ok=True)


def launch():
    with open('run/owner', 'a') as owner, socket.socket(socket.AF_UNIX) as listener:
        fcntl.flock(owner, fcntl.LOCK_EX | fcntl.LOCK_NB)
        Path(SOCKET).unlink(missing_ok=True)
        listener.bind(SOCKET)
        listener.listen()
        subprocess.Popen(
            [sys.executable, '-I', '-S', 'runner.py', 'serve', str(listener.fileno())],
            start_new_session=True, pass_fds=(listener.fileno(), owner.fileno()),
            stdin=subprocess.DEVNULL, stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL,
        )


def relay():
    request = sys.stdin.buffer.read(LIMIT + 1)
    Path('run').mkdir(mode=0o700, exist_ok=True)
    with socket.socket(socket.AF_UNIX) as client:
        client.settimeout(4)
        with open('run/launch', 'a') as lock:
            fcntl.flock(lock, fcntl.LOCK_EX)
            try:
                client.connect(SOCKET)
            except (FileNotFoundError, ConnectionRefusedError):
                if 'history' not in json.loads(request).get('action', {}):
                    send({'type': 'expired'})
                    return
                launch()
                client.connect(SOCKET)
        client.sendall(request)
        client.shutdown(socket.SHUT_WR)
        with client.makefile('rb') as stream:
            reply = stream.read(LIMIT + 1)
        if not reply:
            sys.exit('supervisor closed without a reply')
        sys.stdout.buffer.write(reply)


if __name__ == '__main__':
    signal.signal(signal.SIGALRM, deadline)
    {'serve': serve, 'relay': relay, 'child': child, 'oneshot': oneshot}[sys.argv[1]]()
