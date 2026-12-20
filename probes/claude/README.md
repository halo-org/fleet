# Claude Code gate experiment

For the streaming input, async completion, one-step control and interruption
experiments, see [Native loop boundaries](LOOP.md). They run separately from
the original session seeding probe below.

In an empty directory copy `probe.mjs`, then run:

```sh
npm install --ignore-scripts @anthropic-ai/claude-agent-sdk@0.3.353
timeout 30 node probe.mjs
```

Real SDK, bundled Claude Code and MCP. Loopback model fixture, dummy key,
synthetic session, simulated Fleet proposal commit and tool results. No Fleet
server or account required. Tested on Linux x64 with Node 26.

The first MCP invocation can arrive before the second block is streamed;
the second invocation can wait for the first to return. Waiting for all MCP
invocations would deadlock. Instead collect the proposals from the assistant
stream, close the batch on message_stop, and answer callbacks by tool-use ID.
The callbacks never perform effects. A real plugin would end generate with
the proposals and resolve the gate with committed results from the next
generate. Use a single-use continuation and discard stale workers.

The synthetic SessionStore input demonstrates that structured reconstruction
is possible on this version, not that it's supported. The SDK labels the
entry format internal. Claude inserts extra context and a synthetic assistant
message after the last historical tool result. Do not require this format
for recovery. The experiment does not verify subscription access, billing,
model quality, retries, real effects or detached calls.
