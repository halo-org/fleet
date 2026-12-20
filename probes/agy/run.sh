#!/usr/bin/env bash
# Pass the path to the unmodified agy 1.6.1 executable.
set -eu
agy=$(realpath "$1")
home=$(mktemp -d)
cp server.py mcp.py hook.py test.py "$home"
cd "$home"
trap 'rm -rf "$home"' EXIT
mkdir -p .gemini/config/agents .gemini/antigravity-cli work
cat >.gemini/config/agents/limited.md <<'AGENT'
---
name: limited
description: Restricted agent
excludeDefaultComponents: true
tools: []
---
Answer using probe test.
AGENT
echo '{"modelProvider":"gemini","permissions":{"deny":["command(*)","write_file(*)"],"allow":["mcp(probe/test)"]}}' >.gemini/antigravity-cli/settings.json
printf '{"mcpServers":{"probe":{"command":"python3","args":["%s/mcp.py"],"enabledTools":["test"]}}}' "$home" >.gemini/config/mcp_config.json
cat >.gemini/config/hooks.json <<JSON
{"probe":{
  "PreToolUse":[{"matcher":"*","hooks":[{"type":"command","command":"python3 $home/hook.py"}]}],
  "PostInvocation":[{"type":"command","command":"python3 $home/hook.py"}],
  "PreInvocation":[{"type":"command","command":"python3 $home/hook.py"}],
  "Stop":[{"type":"command","command":"python3 $home/hook.py"}]
}}
JSON
python3 server.py & p=$!
trap 'kill "$p" || :; rm -rf "$home"' EXIT
sleep .5
kill -0 "$p"
if [[ ${2:-} == fail-post || ${2:-} == fail-both ]]; then touch fail-PostInvocation; fi
if [[ ${2:-} == fail-both ]]; then touch fail-PreInvocation; fi
cd work
env -i HOME="$home" PATH="$PATH" GEMINI_API_KEY=offline_dummy GOOGLE_GEMINI_BASE_URL=http://127.0.0.1:39192 timeout 25 python3 ../test.py "$agy"
