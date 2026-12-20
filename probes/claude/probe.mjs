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
const history = [
  ["user", "old request"],
  [
    "assistant",
    [
      { type: "text", text: "old answer" },
      { type: "tool_use", id: "toolu_old", name, input: {} },
    ],
  ],
  [
    "user",
    [{ type: "tool_result", tool_use_id: "toolu_old", content: "old result" }],
  ],
];
const sid = randomUUID();
let parentUuid = null;
const entries = history.map(([type, content]) => {
  const uuid = randomUUID();
  let e = {
    type,
    sessionId: sid,
    uuid,
    parentUuid,
    timestamp: new Date().toISOString(),
    cwd: root,
    isSidechain: false,
    message: {
      role: type,
      content,
      ...(type === "assistant"
        ? {
            type: "message",
            id: "msg_old",
            model: "claude-sonnet-4-6",
            stop_reason: "tool_use",
            usage: { input_tokens: 42, output_tokens: 16 },
          }
        : {}),
    },
  };
  parentUuid = uuid;
  return e;
});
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
const store = {
  async append() {},
  async load(k) {
    return k.subpath ? null : entries;
  },
  async listSubkeys() {
    return [];
  },
};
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
try {
  for await (const m of query({
    prompt: "next question",
    options: {
      model: "claude-sonnet-4-6",
      systemPrompt: "Test",
      settingSources: [],
      tools: [],
      strictMcpConfig: true,
      resume: sid,
      sessionStore: store,
      cwd: root,
      includePartialMessages: true,
      mcpServers: { fleet },
      allowedTools: [name],
      env: {
        PATH: process.env.PATH,
        HOME: root,
        CLAUDE_CONFIG_DIR: root + "/.claude",
        ANTHROPIC_API_KEY: "dummy",
        ANTHROPIC_BASE_URL: "http://127.0.0.1:" + server.address().port,
        CLAUDE_CODE_DISABLE_NONESSENTIAL_TRAFFIC: "1",
      },
    },
  })) {
    console.log(
      "event",
      m.type,
      m.subtype || m.event?.type || m.message?.content?.[0]?.id || "",
    );
    if (m.type === "assistant")
      for (const b of m.message.content)
        if (b.type === "tool_use") {
          assert.equal(b.name, name);
          proposed.add(b.id);
        }
    if (m.event?.type === "message_stop" && requests.length === 1) {
      console.log("simulated Fleet commit");
      assert.equal(proposed.size, 2);
      gate.resolve(
        new Map([...proposed].map((id) => [id, "sample result " + id])),
      );
    }
  }
  assert.deepEqual(calls.sort(), ["toolu_0", "toolu_1"]);
  assert.deepEqual(
    requests[0].tools.map((t) => t.name),
    [name],
  );
  assert.equal(requests.length, 2);
  assert.match(JSON.stringify(requests[0].messages), /old result/);
  for (const id of calls) {
    const result = requests[1].messages
      .flatMap((m) => m.content)
      .find((b) => b.tool_use_id === id);
    assert(JSON.stringify(result).includes("sample result " + id));
  }
} finally {
  server.close();
  process.chdir("/tmp");
  fs.rmSync(root, { recursive: true, force: true });
}
