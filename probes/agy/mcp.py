import sys, json, time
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
        r = {'tools': [dict(name='test', description='Test', inputSchema={'type': 'object', 'properties': {}})]}
    if method == 'tools/call':
        open(__import__('os').environ['HOME'] + '/log', 'a').write(str((time.time(), m)) + '\n')
        time.sleep(1)
        r = {'content': [{'type': 'text', 'text': 'mocked'}]}
    print(json.dumps(dict(jsonrpc='2.0', id=m['id'], result=r)), flush=True)
