import json, os, sys
from pathlib import Path

home = Path(os.environ['HOME'])
e = json.load(sys.stdin)
kind = e['hookEventName']
if kind == 'PreToolUse' and not (home / 'batch').exists():
    steps = [json.loads(line) for line in Path(e['transcriptPath']).read_text().splitlines()]
    plan = next(s for s in reversed(steps) if s['type'] == 'PLANNER_RESPONSE')
    (home / 'batch').write_text(json.dumps(plan['tool_calls']))
stop = kind in ('PreInvocation','PostInvocation') and (home / 'log').exists() and not (home / 'next').exists()
if stop and (home / ("fail-" + kind)).exists():
    sys.exit(1)
with (home / 'hooks').open('a') as f:
    print(kind, e.get('invocationNum'), e.get('stepIdx'), e.get('terminationReason'), stop, file=f)
print(json.dumps({'terminationBehavior':'terminate'} if stop else {}))
