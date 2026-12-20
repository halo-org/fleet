import sys, json, time
import os
from pathlib import Path
home = Path(os.environ['HOME'])
for line in sys.stdin:
    m = json.loads(line)
    method = m.get('method')
    params = m.get('params')
    if 'id' not in m:
        continue
    r = {}
    if method == 'initialize':
        r = dict(protocolVersion=params['protocolVersion'], capabilities={'tools': {}}, serverInfo={'name': 'probe', 'version': '1.0'})
    if method == 'tools/list':
        r = {'tools': [dict(name='test', description='Test', inputSchema={'type': 'object', 'properties': {'key':{'type':'string'}}})]}
    if method == 'tools/call':
        open(home / "log", "a").write(str((time.time(), m)) + '\n')
        assert (home / "batch").exists()
        r = {'content': [{'type': 'text', 'text': 'proposal only'}]}
    print(json.dumps(dict(jsonrpc='2.0', id=m['id'], result=r)), flush=True)
