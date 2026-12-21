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


def run():
    with open('children', 'a') as log:
        print(os.getpid(), file=log)
    seed = json.loads(input())
    query = seed['history'][-1]['user'][0]['text']
    rpc(1, 'initialize', {'protocolVersion': '2025-06-18', 'capabilities': {},
                          'clientInfo': {'name': 'fake', 'version': '0'}})
    send({'jsonrpc': '2.0', 'method': 'notifications/initialized'})
    tools = rpc(2, 'tools/list', {})['tools']
    if query == 'hang':
        time.sleep(60)
    if query == 'oversize':
        return 'x' * 70000
    if query == 'envelope':
        return 'x' * 65520
    if query == 'remember':
        return seed['history'][-2]['assistant']
    if not tools:
        return 'no tools'

    tool = tools[0]
    assert tool['inputSchema']['type'] == 'object'
    name = 'hidden' if query == 'forbidden' else tool['name']
    if query == 'broken-pipe':
        os.close(0)
        send({'jsonrpc': '2.0', 'id': 3, 'method': 'tools/call',
              'params': {'name': name, 'arguments': {'query': query, 'system': seed['system']}}})
        time.sleep(60)
    if query == 'preface':
        send({'delta': 'Looking it up'})
        assert json.loads(input()) == {'continue': True}
    preview = query == 'preview'
    rounds = {'twice': 2, 'forever': 100}.get(query, 1)
    for turn in range(rounds):
        result = rpc(3 + turn, 'tools/call', {
            'name': name, 'arguments': {'query': query, 'system': seed['system']},
        })
        query = result['content'][0]['text']
        if result['isError']:
            return 'tool error: ' + query
    suffix = ': ' + result['structuredContent']['label']
    if preview:
        for delta in [query, suffix]:
            send({'delta': delta})
            assert json.loads(input()) == {'continue': True}
    return query + suffix


def child():
    send({'final': run()})
    sys.stdout.close()
