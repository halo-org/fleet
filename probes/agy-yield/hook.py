"""PreInvocation steering mailbox and PostToolUse crash barrier for gem-2."""

import json
import socket
import sys
from pathlib import Path

event = json.load(sys.stdin)
if event["hookEventName"] == "PostToolUse":
    barrier = Path.home().parent / "crash.sock"
    if event["toolCall"]["id"] == "gem-2" and barrier.exists():
        with socket.socket(socket.AF_UNIX) as gate:
            gate.connect(str(barrier))
            gate.sendall((json.dumps(event) + "\n").encode())
            gate.recv(1)
    print("{}")
    sys.exit()

assert event["hookEventName"] == "PreInvocation"
mail = Path.home() / "steer.json"
if mail.exists():
    steps = [{"userMessage": text} for text in json.loads(mail.read_text())]
    mail.unlink()
    print(json.dumps({"injectSteps": steps}))
else:
    print("{}")
