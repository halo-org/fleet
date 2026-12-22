"""One-shot steering mailbox. agy invokes this command before each inference."""

import json
import sys
from pathlib import Path

assert json.load(sys.stdin)["hookEventName"] == "PreInvocation"
mail = Path.home() / "steer.json"
if mail.exists():
    steps = [{"userMessage": text} for text in json.loads(mail.read_text())]
    mail.unlink()
    print(json.dumps({"injectSteps": steps}))
else:
    print("{}")
