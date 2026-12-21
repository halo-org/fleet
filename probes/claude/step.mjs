// One invocation, no persistent daemon or open MCP requests after exit.
import {
  createSdkMcpServer,
  query,
  tool,
} from "@anthropic-ai/claude-agent-sdk";
import assert from "node:assert/strict";
import { randomUUID } from "node:crypto";
import { readFileSync } from "node:fs";
import { z } from "zod";
const { content, previous, agent, system } = JSON.parse(readFileSync(0, "utf8"));
const origin = process.env.PROBE_ORIGIN;
assert.match(agent, /^[0-9a-f]{32}$/);
assert.match(origin, /^http:\/\/127\.0\.0\.1:\d+$/);
const name = "mcp__fleet__square";
const calls = [];
const receipts = [];
const server = createSdkMcpServer({
  name: "fleet",
  tools: [
    tool("square", "Square an integer", { n: z.int() }, async (_, extra) => {
      receipts.push(extra._meta["claudecode/toolUseId"]);
      return { content: [{ type: "text", text: "PROPOSAL ONLY" }] };
    }),
  ],
});
let stopped = false;
const stop = async (input) => {
  assert.deepEqual(
    input.tool_calls.map((c) => c.tool_use_id),
    receipts,
  );
  stopped = true;
  return { continue: false, stopReason: "Fleet will supply the next input" };
};
const q = query({
  prompt: (async function* () {
    yield {
      type: "user",
      message: { role: "user", content },
      parent_tool_use_id: null,
      client_composed: true,
    };
  })(),
  options: {
    ...(previous
      ? {
          resume: previous.session,
          resumeSessionAt: previous.cursor,
          forkSession: true,
        }
      : { sessionId: randomUUID() }),
    maxTurns: 1,
    tools: [],
    permissionMode: "dontAsk",
    settingSources: [],
    strictMcpConfig: true,
    allowedTools: [name],
    mcpServers: { fleet: server },
    systemPrompt: { type: "custom", prompt: system, snapshot: false },
    model: "claude-sonnet-4-6",
    hooks: { PostToolBatch: [{ hooks: [stop], onFailure: "block" }] },
    env: {
      PATH: process.env.PATH,
      HOME: process.env.HOME,
      TMPDIR: process.env.HOME,
      CLAUDE_CONFIG_DIR: `${process.cwd()}/sessions/${agent}`,
      ANTHROPIC_BASE_URL: origin,
      ANTHROPIC_API_KEY: "dummy",
      CLAUDE_CODE_DISABLE_NONESSENTIAL_TRAFFIC: "1",
    },
  },
});
let session, cursor, answer, usage;
for await (const m of q) {
  if (m.type === "assistant") {
    cursor = m.uuid;
    for (const b of m.message.content) {
      if (b.type !== "tool_use") continue;
      assert.equal(b.name, name, "unexpected tool");
      calls.push({ id: b.id, input: b.input });
    }
  }
  if (m.type === "result") {
    assert(!m.is_error);
    session = m.session_id;
    answer = m.result;
    usage = m.usage;
  }
}
assert(session && cursor);
assert.equal(stopped, calls.length > 0);
assert.deepEqual(calls.map((c) => c.id), receipts);
assert.notEqual(session, previous?.session);
console.log(JSON.stringify({ session, cursor, calls, answer, usage }));
