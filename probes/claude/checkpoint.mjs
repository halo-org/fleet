// Run with @anthropic-ai/claude-agent-sdk@0.3.353. No model credentials.
import {
  query,
  createSdkMcpServer,
  tool,
} from "@anthropic-ai/claude-agent-sdk";
import http from "node:http";
import { randomUUID } from "node:crypto";
import fs from "node:fs";
import assert from "node:assert/strict";
const root = fs.mkdtempSync("/tmp/fleet-cold-");
process.chdir(root);
const name = "mcp__fleet__test";
const mode = process.argv[2] ?? "async";
const sid = randomUUID();
let state = 0;
const requests = [];
const server = http.createServer(async (req, res) => {
  let data = "";
  for await (const b of req) data += b;
  let j = JSON.parse(data);
  if (!j.stream || !JSON.stringify(j.messages).includes("next question")) {
    res.writeHead(400);
    res.end();
    return;
  }
  requests.push(j);
  console.log(
    "model request",
    requests.length,
    j.tools?.map((t) => t.name),
    j.messages.map((m) => m.role),
  );
  res.writeHead(200, { "content-type": "text/event-stream" });
  const emit = (type, fields = {}) =>
    res.write(
      `event: ${type}\ndata: ${JSON.stringify({ type, ...fields })}\n\n`,
    );
  emit("message_start", {
    message: {
      type: "message",
      role: "assistant",
      model: j.model,
      id: `msg_${state}`,
      content: [],
      stop_reason: null,
      usage: { input_tokens: 40, output_tokens: 1 },
    },
  });
  for (let index = 0; index < (state ? 1 : 2); index++) {
    emit("content_block_start", {
      index,
      content_block: state
        ? { type: "text", text: "" }
        : { type: "tool_use", id: `toolu_${index}`, name, input: {} },
    });
    emit("content_block_delta", {
      index,
      delta: state
        ? { type: "text_delta", text: "done" }
        : { type: "input_json_delta", partial_json: "{}" },
    });
    emit("content_block_stop", { index });
    await new Promise((r) => setTimeout(r, 250));
  }
  emit("message_delta", {
    delta: {
      stop_reason: state ? "end_turn" : "tool_use",
      stop_sequence: null,
    },
    usage: { output_tokens: 35 },
  });
  emit("message_stop");
  state++;
  res.end();
});
server.listen(0, "127.0.0.1");
await new Promise((r) => server.once("listening", r));
const gate = Promise.withResolvers();
const calls = [];
const proposed = new Set();
const fleet = createSdkMcpServer({
  name: "fleet",
  tools: [
    tool("test", "test", {}, async (input, extra) => {
      const id = extra._meta?.["claudecode/toolUseId"];
      calls.push(id);
      console.log("MCP waiting for result", id);
      const results = await gate.promise;
      assert(results.has(id));
      return { content: [{ type: "text", text: results.get(id) }] };
    }),
  ],
});

let batches = 0;
let expected;
let stale = false;
function supply(second) {
  expected = new Map([
    ["toolu_0", "proposal only: background task 0"],
    ["toolu_1", second],
  ]);
  gate.resolve(expected);
}

const batch = async (input) => {
  batches++;
  if (mode === "failure") throw new Error("injected hook failure");
  // Hooks may fail open on an exception. Explicitly stop instead of throwing.
  stale =
    !expected ||
    input.tool_calls.length !== 2 ||
    !input.tool_calls.every(
      (t) =>
        expected.has(t.tool_use_id) &&
        t.tool_response?.[0]?.text === expected.get(t.tool_use_id),
    );
  if (stale) return { continue: false, stopReason: "Discard session" };
  return mode === "direct"
    ? {}
    : { continue: false, stopReason: "Fleet will provide further input." };
};
const messages = [];
let notify;
function push(text) {
  messages.push({
    type: "user",
    message: { role: "user", content: text },
    parent_tool_use_id: null,
    session_id: sid,
  });
  notify?.();
}
async function* prompts() {
  while (true) {
    if (!messages.length) await new Promise((r) => (notify = r));
    yield messages.shift();
  }
}
const it = query({
  prompt: prompts(),
  options: {
    sessionId: sid,
    hooks: { PostToolBatch: [{ hooks: [batch], onFailure: "block" }] },
    model: "claude-sonnet-4-6",
    systemPrompt: "Test",
    settingSources: [],
    tools: [],
    strictMcpConfig: true,
    cwd: root,
    includePartialMessages: true,
    mcpServers: { fleet },
    allowedTools: [name],
    env: {
      PATH: process.env.PATH,
      HOME: root,
      CLAUDE_CONFIG_DIR: root + "/.claude",
      MCP_TOOL_TIMEOUT: mode === "timeout" ? "1000" : "60000",
      ANTHROPIC_API_KEY: "dummy",
      ANTHROPIC_BASE_URL: "http://127.0.0.1:" + server.address().port,
      CLAUDE_CODE_DISABLE_NONESSENTIAL_TRAFFIC: "1",
    },
  },
});
let receipts = 0;
try {
  push("next question");
  for await (const m of it) {
    if (m.type === "assistant")
      for (const b of m.message.content)
        if (b.type === "tool_use") {
          assert.equal(b.name, name);
          proposed.add(b.id);
        }
    if (m.event?.type === "message_stop" && requests.length === 1) {
      assert.equal(proposed.size, 2);
      // Simulated scheduler. For mixed batches do not return results until the next generate.
      if (mode === "timeout") {
        await new Promise((r) => setTimeout(r, 2400));
        supply("too late");
      } else if (mode === "async" || mode === "slow")
        supply("proposal only: pending 1");
      else {
        await new Promise((r) => setTimeout(r, 300));
        assert.equal(requests.length, 1);
        supply("committed result 1");
      }
    }
    if (m.type !== "result") continue;
    console.log("result", m.subtype, m.is_error, m.result);
    assert(!m.is_error);
    assert.equal(batches, 1);
    assert.equal(m.session_id, sid);
    if (mode === "failure") {
      assert.equal(requests.length, 1);
      break;
    }
    if (mode === "timeout") {
      assert(stale);
      assert.equal(requests.length, 1);
      console.log("Discarding stale session");
      break;
    }
    assert(!stale);
    if (!receipts++ && mode !== "direct") {
      assert.equal(requests.length, 1);
      assert.equal(m.result, "");
      if (mode === "slow") {
        await new Promise((r) => setTimeout(r, 1600));
        assert.equal(requests.length, 1);
        push('<task_result id="1">committed result 1</task_result>');
      } else
        push(mode === "async" ? "queued client message" : "steering message");
    } else if (requests.length === 2) {
      const delta = JSON.stringify(requests[1].messages.slice(1));
      console.log(delta.slice(-940));
      assert.equal(
        delta.match(/proposal only/g)?.length,
        mode === "async" || mode === "slow" ? 2 : 1,
      );
      if (mode !== "async") assert(delta.includes("committed result 1"));
      if (mode !== "direct" && mode !== "slow")
        assert(
          delta.includes(
            mode === "async" ? "queued client message" : "steering message",
          ),
        );
      push("task 0 late result: marker-17");
    } else break;
  }
  if (mode !== "timeout" && mode !== "failure") {
    assert.equal(requests.length, 3);
    assert.equal(
      JSON.stringify(requests[2].messages).match(/marker-17/g)?.length,
      1,
    );
    assert.equal(calls.length, 2);
  }
} finally {
  it.close();
  server.close();
  process.chdir("/tmp");
  fs.rmSync(root, { recursive: true, force: true });
}
