import { query } from "@anthropic-ai/claude-agent-sdk";
import { McpServer } from "@modelcontextprotocol/sdk/server/mcp.js";
import {
  ListToolsRequestSchema,
  CallToolRequestSchema,
} from "@modelcontextprotocol/sdk/types.js";
import assert from "node:assert/strict";
import { createHash } from "node:crypto";
import { once } from "node:events";
import { readFileSync } from "node:fs";
import http from "node:http";
import { networkInterfaces } from "node:os";

assert.deepEqual(Object.keys(networkInterfaces()), ["lo"]);
assert.equal(process.cwd(), process.env.HOME);
const definitions = JSON.parse(readFileSync("tools.json", "utf8"));
assert.equal(definitions.length, 8);
const prefix = "mcp__fleet__";
function alias(key) {
  const stem = key.join("__").replace(/[^A-Za-z0-9_-]/g, "_");
  const suffix = createHash("sha256")
    .update(JSON.stringify(key))
    .digest("hex")
    .slice(0, 16);
  return `${stem.slice(0, 64 - prefix.length - suffix.length - 1)}_${suffix}`;
}

const long = "work".repeat(30);
const examples = [
  ["edit", ["file__edit"], { path: "a", edits: [{ old: "x", new: "y" }] }],
  ["read", ["file", "edit"], { path: "b" }],
  ["bash", ["a.b"], { command: "not executed", background_after_ms: 0 }],
  ["wait", ["a:b"], { tasks: ["sample"], until: "any" }],
  [
    "oneshot_agent_async",
    [long + "a"],
    { role: "nobody", prompt: "test", task: "sample", parameters: { v: 1 } },
  ],
  ["write", [long + "b"], { path: "c", content: "not written" }],
];
function catalog(extra) {
  const tools = new Map();
  function add(tool, key) {
    const name = alias(key);
    assert.match(prefix + name, /^[A-Za-z0-9_-]{1,64}$/);
    assert(!tools.has(name));
    tools.set(name, { ...tool, key });
  }
  for (const tool of definitions) add(tool, [tool.namespace, tool.name]);
  for (const [name, key] of examples)
    add(
      definitions.find((t) => t.name === name),
      key,
    );
  for (let i = 0; i < extra; i++)
    add(definitions[i % definitions.length], [
      `kit${i}`,
      definitions[i % definitions.length].name,
    ]);
  return tools;
}

function respond(res, model, calls) {
  res.writeHead(200, { "content-type": "text/event-stream" });
  const send = (type, fields = {}) =>
    res.write(
      `event: ${type}\ndata: ${JSON.stringify({ type, ...fields })}\n\n`,
    );
  send("message_start", {
    message: {
      type: "message",
      role: "assistant",
      model,
      id: calls ? "msg_calls" : "msg_done",
      content: [],
      stop_reason: null,
      usage: { input_tokens: 40, output_tokens: 1 },
    },
  });
  for (const [index, call] of (calls ?? [null]).entries()) {
    send("content_block_start", {
      index,
      content_block: call ? { ...call, input: {} } : { type: "text", text: "" },
    });
    send("content_block_delta", {
      index,
      delta: call
        ? { type: "input_json_delta", partial_json: JSON.stringify(call.input) }
        : { type: "text_delta", text: "DONE" },
    });
    send("content_block_stop", { index });
  }
  send("message_delta", {
    delta: {
      stop_reason: calls ? "tool_use" : "end_turn",
      stop_sequence: null,
    },
    usage: { output_tokens: 35 },
  });
  send("message_stop");
  res.end();
}

async function probe(mode) {
  const deferred = mode === "deferred";
  const always = mode === "always";
  const raw = mode === "raw";
  const tools = catalog(raw ? 0 : 256);
  const offered = new Map(tools);
  if (raw) {
    for (const name of ["raw.name", "raw:name", long + "a", long + "b"])
      offered.set(name, definitions[0]);
  }
  const selected = deferred ? examples.slice(0, 1) : examples;
  const calls = selected.map(([, key, input], i) => ({
    type: "tool_use",
    id: `toolu_${i}`,
    name: prefix + alias(key),
    input,
  }));
  const received = new Map();
  const instance = new McpServer({ name: "fleet", version: "1" });
  const server = instance.server;
  server.registerCapabilities({ tools: {} });
  server.setRequestHandler(ListToolsRequestSchema, () => ({
    tools: Array.from(offered, ([name, t]) => ({
      name,
      description: t.description,
      inputSchema: t.input_schema,
      ...(always ? { _meta: { "anthropic/alwaysLoad": true } } : {}),
    })),
  }));
  server.setRequestHandler(CallToolRequestSchema, ({ params }) => {
    const id = params._meta["claudecode/toolUseId"];
    const tool = tools.get(params.name);
    assert(tool && !received.has(id));
    received.set(id, [tool.name, tool.key, params.arguments]);
    return { content: [{ type: "text", text: `proposal ${id}` }] };
  });
  let requests = 0;
  const api = http.createServer(async (req, res) => {
    let body = "";
    req.setEncoding("utf8");
    for await (const chunk of req) body += chunk;
    assert.equal(req.headers["x-api-key"], "dummy");
    assert.equal(new URL(req.url, "http://localhost").pathname, "/v1/messages");
    const j = JSON.parse(body);
    assert(j.stream);
    const fleet = j.tools.filter((t) => t.name.startsWith(prefix));
    const expected = new Map(tools);
    if (raw) expected.set("raw_name", definitions[0]);
    if (deferred) {
      expected.clear();
      if (requests)
        expected.set(alias(selected[0][1]), tools.get(alias(selected[0][1])));
    }
    const names = Array.from(expected.keys(), (name) => prefix + name);
    if (deferred) names.push("DeferredToolPlaceholder", "ToolSearch");
    assert.deepEqual(j.tools.map((t) => t.name).sort(), names.sort());
    console.log(
      mode,
      requests + 1,
      fleet.length,
      "schemas,",
      Buffer.byteLength(body),
      "bytes",
    );
    for (const t of fleet) {
      assert.equal(t.defer_loading ?? false, deferred);
      const source = expected.get(t.name.slice(prefix.length));
      assert.deepEqual(t.input_schema, source.input_schema);
      assert.equal(t.description, source.description);
    }
    const blocks = j.messages.flatMap((m) => m.content);
    const step = requests++ - Number(deferred);
    if (step < 0) {
      const lines = new Set(blocks.flatMap((b) => b.text?.split("\n") ?? []));
      for (const name of tools.keys()) assert(lines.has(prefix + name));
      respond(res, j.model, [
        {
          type: "tool_use",
          id: "toolu_find",
          name: "ToolSearch",
          input: { query: "select:" + calls[0].name },
        },
      ]);
      return;
    }
    if (deferred) {
      const result = blocks.find(
        (b) => b.type === "tool_result" && b.tool_use_id === "toolu_find",
      );
      assert.deepEqual(result.content, [
        { type: "tool_reference", tool_name: calls[0].name },
      ]);
    }
    assert(step < 2);
    if (step) {
      assert.deepEqual(
        blocks
          .filter((b) => b.type === "tool_use" && b.name !== "ToolSearch")
          .map(({ type, id, name, input }) => ({ type, id, name, input })),
        calls,
      );
      const results = blocks.filter((b) => b.type === "tool_result");
      for (const { id } of calls) {
        const result = results.find((r) => r.tool_use_id === id);
        assert(!result.is_error, JSON.stringify(result));
        assert(JSON.stringify(result.content).includes(`proposal ${id}`));
      }
    }
    respond(res, j.model, step === 0 ? calls : null);
  });
  api.listen(0, "127.0.0.1");
  await once(api, "listening");
  try {
    const q = query({
      prompt: "Probe",
      options: {
        model: "claude-sonnet-4-6",
        tools: deferred || always ? ["ToolSearch"] : [],
        systemPrompt: { type: "custom", prompt: "Probe", snapshot: false },
        settingSources: [],
        strictMcpConfig: true,
        persistSession: false,
        allowedTools: Array.from(tools.keys(), (n) => prefix + n),
        mcpServers: { fleet: { type: "sdk", name: "fleet", instance } },
        env: {
          PATH: process.env.PATH,
          HOME: process.env.HOME,
          TMPDIR: process.env.HOME,
          CLAUDE_CONFIG_DIR: process.env.HOME + "/.claude",
          CLAUDE_CODE_DISABLE_NONESSENTIAL_TRAFFIC: "1",
          ANTHROPIC_BASE_URL: `http://127.0.0.1:${api.address().port}`,
          ANTHROPIC_API_KEY: "dummy",
          ...(deferred || always || mode === "no-search-tool"
            ? { ENABLE_TOOL_SEARCH: "true" }
            : {}),
        },
      },
    });
    const proposals = [];
    let answer;
    for await (const m of q) {
      if (m.type === "assistant")
        for (const b of m.message.content) {
          if (b.type === "tool_use" && b.name.startsWith(prefix)) {
            const t = tools.get(b.name.slice(prefix.length));
            proposals.push([b.id, t.key, t.is_async, b.input]);
          }
        }
      if (m.type === "result") answer = m.result;
    }
    assert.equal(answer, "DONE");
    assert.equal(requests, deferred ? 3 : 2);
    assert.deepEqual(
      proposals,
      selected.map(([name, key, input], i) => [
        calls[i].id,
        key,
        name === "oneshot_agent_async",
        input,
      ]),
    );
    assert.deepEqual(
      calls.map((c) => received.get(c.id)),
      selected,
    );
  } finally {
    api.close();
  }
}
for (const mode of ["raw", "large", "no-search-tool", "deferred", "always"])
  await probe(mode);
