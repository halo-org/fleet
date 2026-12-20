# Can the native loop yield without abandoning the session?

Scratch experiments, not production plugins. Both run unmodified harnesses with real MCP servers, synthetic model responses from loopback servers, dummy credentials and fresh temporary homes. The probes stand in for Fleet scheduling. No Fleet tool actually runs here. Linux x64. Don't run with live credentials.

## Claude

Copy `claude/checkpoint.mjs` into an empty directory. With Node 26:

```sh
npm install --ignore-scripts @anthropic-ai/claude-agent-sdk@0.3.353
for mode in async direct mixed slow timeout failure; do
  timeout 25 node checkpoint.mjs "$mode" || exit 1
done
```

One SDK query with streaming input. The fake model emits two identical calls; the adapter tracks their IDs separately. The first MCP callback starts before the second streamed call. Don't wait for both callbacks before yielding. The first call models an async tool; the second varies by scenario.

* `async`: answer both with proposal receipts, not promises of execution. Stop in PostToolBatch. No second inference until the next prompt. The prompt reaches request two and a late result reaches request three once.
* `direct`: once the scheduler supplies a blocking result, answer both MCP callbacks and continue the native loop normally.
* `mixed`: a steering message is also due. Return the result, stop before the next inference and submit the message on the same query. Request two includes both the result and the steer, not one or the other.
* `slow`: exercise the fallback when a blocking call is likely to outlast MCP. Finish with proposal receipts and stop. Deliver the committed result as **labeled text** on the next prompt, not as a native tool result. This is lower fidelity; the fixture isn't an escaping or trust policy.
* `timeout`: force MCP timeout. Even when the SDK emits success, the hook sees different results. Stop and reject the native state; don't present a transport timeout as a Fleet tool result.
* `failure`: throw in PostToolBatch with `onFailure: 'block'`. Verify there was only one inference. With the default policy the throw allowed an unexpected second inference. Require positive hook confirmation before trusting a stopped session.

## Antigravity

From `agy/`, with the unmodified 1.6.1 binary, Python 3 and port 39192 available:

```sh
for mode in normal fail-post fail-both; do
  bash run.sh /absolute/path/to/agy "$mode" || exit 1
done
```

The first PreToolUse hook already sees both requests in the transcript, including a 50k argument. The hook transcript is a version-sensitive projection, not a stable call identity contract. Return provisional receipts and stop in PostInvocation. Test queued input then a late result on the same NDJSON process. With PostInvocation failing, PreInvocation stops the next inference. If **both** fail, the third test deliberately detects an unwanted inference. The CLI reported success. These hooks aren't a security boundary. Reject the whole attempt on missing confirmation. No authority to execute tools should live in this process.

## Design implication

Only Fleet can authorize an effect by committing a tool call. A worker may privately prepare a stopped native session; it cannot run tools or infer that a proposal was committed. Resume only from the corresponding continuation supplied by Fleet. If a live session is stale, forked, expired or unverified, rebuild from Fleet history. Never replay actions to reconstruct context. These probes don't establish live billing, arbitrary history import, exact context preservation, or a guarantee against wasted inference.
