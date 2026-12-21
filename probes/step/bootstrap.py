"""Model-side sketch. The host supplies an already bound provider workspace."""

import hashlib
import json
import re
from pathlib import Path
from uuid import uuid4

here = Path(__file__).resolve().parent
sources = {
    f: (here / f).read_bytes()
    for f in ("package.json", "package-lock.json", "step.mjs")
}

install = r"""set -eu
umask 077
cd .fleet
exec 9>"$1.lock"
flock 9
if test -d "$1"; then exit 0; fi
stage="$1.stage"
rm -rf -- "$stage"
mkdir "$stage"
cp "$1.src"/{package.json,package-lock.json,step.mjs} "$stage/"
(
    cd "$stage"
    sha256sum --check --status
    npm ci --registry "$2" --ignore-scripts --no-audit --no-fund --fetch-retries=0
    test -x node_modules/@anthropic-ai/claude-agent-sdk-linux-x64/claude
    node --input-type=module -e 'import "@anthropic-ai/claude-agent-sdk"'
    printf %s "$1" >ready
)
mv -T -- "$stage" "$1"
"""

launch = r"""set -eu
umask 077
root=$PWD/.fleet
state=$root/agents/$2
mkdir -p "$state/work" "$state/config"
cd "$state/work"
exec env -i PATH="$PATH" HOME="$HOME" TMPDIR="$HOME" \
    CLAUDE_CONFIG_DIR="$state/config" PROBE_ACCOUNT="$root/account" \
    node "$root/$1/step.mjs"
"""


class InvalidContinuation(Exception):
    pass


def ensure(workspace, files, registry):
    checks = "".join(
        f"{hashlib.sha256(data).hexdigest()}  {name}\n"
        for name, data in sorted(files.items())
    ).encode()
    version = hashlib.sha256(install.encode() + checks).hexdigest()
    marker = f".fleet/{version}/ready"
    try:
        ready = workspace.read(marker, 64)
    except FileNotFoundError:
        for name, data in files.items():
            workspace.write(f".fleet/{version}.src/{name}", data)
        workspace.spawn(["bash", "-c", install, "install", version, registry], checks)
        ready = workspace.read(marker, 64)
    if ready != version.encode():
        raise RuntimeError("invalid release marker")
    return version


def generate(workspace, agent_id, origin, content, token=None, files=sources):
    agent = f"{agent_id:032x}"
    checkpoints = f".fleet/agents/{agent}/checkpoints"
    previous = None
    if token is not None:
        if not re.fullmatch("[0-9a-f]{32}", token):
            raise InvalidContinuation
        try:
            previous = json.loads(workspace.read(f"{checkpoints}/{token}", 256))
        except FileNotFoundError as e:
            raise InvalidContinuation from e

    version = ensure(workspace, files, origin)
    request = {"origin": origin, "content": content, "previous": previous}
    reply = json.loads(
        workspace.spawn(
            ["bash", "-c", launch, "launch", version, agent],
            json.dumps(request).encode(),
        )
    )
    checkpoint = {k: reply.pop(k) for k in ("session", "cursor")}
    token = uuid4().hex
    workspace.write(f"{checkpoints}/{token}", json.dumps(checkpoint).encode())
    return reply, token
