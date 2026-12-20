import json, subprocess, sys, os
from pathlib import Path

home = Path(os.environ['HOME'])
cmd = [sys.argv[1], '--no-server', '--agent', 'limited', '--output-format', 'stream-json', '--input-format', 'stream-json']
p = subprocess.Popen(cmd, stdin=subprocess.PIPE, stdout=subprocess.PIPE, text=True)
def prompt(text):
    print(json.dumps({'event':'user','message':{'content':text}}), file=p.stdin, flush=True)
    for line in p.stdout:
        e = json.loads(line)
        if e['event'] == 'result':
            print(e)
            assert e['result']['status'] == 'SUCCESS'
            return e['result']['conversation_id']
    raise AssertionError('no result')

def requests():
    return [json.loads(line)['contents'] for line in (home / 'req').read_text().splitlines() if json.loads(line).get('tools')]
try:
    sid = prompt('hello')
    if (home / "fail-PreInvocation").exists():
        assert len(requests()) == 2
        print("Observed unwanted second request; reject this session")
        sys.exit(0)
    assert len(requests()) == 1
    assert len(json.loads((home / 'batch').read_text())) == 2
    assert json.loads((home / 'batch').read_text())[1]['args']['Arguments']['key']=='A' * 50000+'-end'
    assert len((home / 'log').read_text().splitlines()) == 2
    assert 'TERMINAL_CUSTOM_HOOK' in (home / 'hooks').read_text()
    # Only after the host decides to schedule another generation.
    (home / 'next').touch()
    assert sid == prompt('queued client request')
    assert len(requests()) == 2
    req = json.dumps(requests()[-1])
    print(req[-1400:])
    assert req.count('proposal only') == 2 and req.count('queued client request') == 1
    assert 'server restart' not in req
    assert sid == prompt('late result: marker-17')
    assert len(requests()) == 3
    assert json.dumps(requests()[-1]).count('marker-17') == 1
finally:
    p.stdin.close()
    print((home / 'hooks').read_text())
    p.wait(timeout=5)
