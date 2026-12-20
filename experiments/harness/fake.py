"""Deterministic harness: no model SDK, credentials or network."""

import json
import os
import sys
import time


def send(message):
    print(json.dumps(message), flush=True)


def rpc(sequence, method, params):
    send({'jsonrpc': '2.0', 'id': sequence, 'method': method, 'params': params})
    reply = json.loads(input())
    assert reply['jsonrpc'] == '2.0' and reply['id'] == sequence
    return reply['result']


def batch(sequence, names, query, system):
    requests = []
    for index, name in enumerate(names):
        label = f'{query}/{index}' if len(names) > 1 else query
        params = {'name': name, 'arguments': {'query': label, 'system': system}}
        requests.append({'jsonrpc': '2.0', 'id': sequence + index,
                         'method': 'tools/call', 'params': params})
    if query == 'duplicate':
        requests.append(requests[0])
    if query == 'broken-pipe':
        os.close(0)
    send({'batch': requests})
    if query == 'broken-pipe':
        time.sleep(60)
    replies = {}
    for _ in requests:
        reply = json.loads(input())
        assert reply['jsonrpc'] == '2.0' and reply['id'] not in replies
        replies[reply['id']] = reply['result']
    return [replies[r['id']] for r in requests]


def import_history(history):
    pending = {}
    for item in history:
        for block in item.get('assistant', []):
            if 'call' in block:
                pending[block['call']] = block['async']
        if 'reply' in item:
            call = item['reply']
            if item['detached']:
                assert not pending[call]
                pending[call] = True
            else:
                del pending[call]
    assert all(pending.values()), 'cannot generate with a synchronous call outstanding'
    return pending


def run():
    seed = json.loads(input())
    history = seed['history']
    pending = import_history(history)
    last = history[-1]
    rpc(1, 'initialize', {'protocolVersion': '2025-06-18', 'capabilities': {},
                          'clientInfo': {'name': 'fake', 'version': '0'}})
    send({'jsonrpc': '2.0', 'method': 'notifications/initialized'})
    tools = rpc(2, 'tools/list', {})['tools']
    if 'user' not in last:
        # Import, not replay: only the still-unrequested second lookup may run.
        first = next(item['user'][0]['text'] for item in reversed(history) if 'user' in item)
        if first not in ('twice', 'forever') or 'reply' not in last:
            if pending:
                return 'pending: ' + ', '.join(pending)
            return 'imported: ' + seed['system']
        query = last['result']['content'][0]['text']
        if first == 'twice' and query == 'found found twice':
            return query + ': fleet'
    else:
        query = last['user'][0]['text']
    if query in ('queue', 'steer', 'fresh'):
        return 'saw ' + query
    if query == 'hang':
        time.sleep(60)
    if query == 'oversize':
        return 'x' * 70000
    if query == 'envelope':
        return 'x' * 65520
    if query == 'remember':
        return history[-2]['assistant'][0]['text']
    if not tools:
        return 'no tools'

    names = {tool['_meta']['async']: tool['name'] for tool in tools}
    if query in ('async', 'async-pair', 'mixed', 'mixed-next', 'parallel'):
        kinds = {'async': [True], 'async-pair': [True, True], 'parallel': [False, False]}
        selected = [names[k] for k in kinds.get(query, [True, False])]
        replies = batch(3, selected, query, seed['system'])
        if query == 'mixed-next':
            replies = batch(5, [names[False]], 'followup', seed['system'])
        return ' | '.join(r['_meta']['state'] + ': ' + r['content'][0]['text'] for r in replies)

    name = 'hidden' if query == 'forbidden' else names.get(False, tools[0]['name'])
    rounds = {'twice': 2, 'forever': 100, 'detach-next': 2}.get(query, 1)
    for turn in range(rounds):
        result, = batch(3 + turn, [name], query, seed['system'])
        query = result['content'][0]['text']
        if result['isError']:
            return 'tool error: ' + query
    return query + ': ' + result['structuredContent']['label']


if __name__ == '__main__':
    send({'final': run()})
    sys.stdout.close()
