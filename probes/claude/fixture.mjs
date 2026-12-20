import {
  createSdkMcpServer,
  query,
  tool,
} from "@anthropic-ai/claude-agent-sdk";
import assert from "node:assert/strict";
import { randomUUID } from "node:crypto";
import { once } from "node:events";
import fs from "node:fs";
import http from "node:http";
import os from "node:os";
import { PassThrough } from "node:stream";
import { setTimeout as sleep } from "node:timers/promises";
import { z } from "zod";

assert.deepEqual(
  Object.keys(os.networkInterfaces()),
  ["lo"],
  "use run-loop.sh",
);
const prompt = "Build revision 42 in the background and inspect the manifest.";
export const calls = {
  build: ["build", "42", "STARTED toolu_build revision 42"],
  manifest: ["read", "manifest.json", "MANIFEST version 7"],
  lock: ["read", "deps.lock", "LOCK version 8"],
};
const toolName = (name) => `mcp__fleet__${name}`;
const blocks = (text) => [{ type: "text", text }];

async function respond(res, model, n, ids, mark, wait) {
  res.on("close", () => {
    if (!res.writableEnded) mark(`disconnect ${n}`);
  });
  res.writeHead(200, { "content-type": "text/event-stream" });
  function emit(type, fields = {}) {
    res.write(
      `event: ${type}\ndata: ${JSON.stringify({ type, ...fields })}\n\n`,
    );
  }
  emit("message_start", {
    message: {
      type: "message",
      role: "assistant",
      model,
      id: `msg_${n}`,
      content: [],
      stop_reason: null,
      usage: { input_tokens: 40, output_tokens: 1 },
    },
  });
  emit("content_block_start", {
    index: 0,
    content_block: { type: "text", text: "" },
  });
  emit("content_block_delta", {
    index: 0,
    delta: { type: "text_delta", text: `Step ${n}. ` },
  });
  if (n === 2) await wait("finish stream");
  if (res.destroyed) return;
  emit("content_block_delta", {
    index: 0,
    delta: { type: "text_delta", text: ids.length ? "Checking." : "Done." },
  });
  emit("content_block_stop", { index: 0 });
  for (const [i, id] of ids.entries()) {
    const index = i + 1;
    const [name, target] = calls[id];
    mark(`emit ${id}`);
    emit("content_block_start", {
      index,
      content_block: {
        type: "tool_use",
        id: `toolu_${id}`,
        name: toolName(name),
        input: {},
      },
    });
    emit("content_block_delta", {
      index,
      delta: {
        type: "input_json_delta",
        partial_json: JSON.stringify({ target }),
      },
    });
    emit("content_block_stop", { index });
    if (n === 1 && i === 0) await sleep(100);
  }
  mark(`end ${n}`);
  emit("message_delta", {
    delta: {
      stop_reason: ids.length ? "tool_use" : "end_turn",
      stop_sequence: null,
    },
    usage: { output_tokens: 35 },
  });
  emit("message_stop");
  res.end();
}

export async function run(test, drive) {
  const cwd = fs.mkdtempSync(`${os.homedir()}/case-`);
  const trace = `traces/${test}.jsonl`;
  fs.mkdirSync("traces", { recursive: true });
  fs.writeFileSync(trace, "");
  const t0 = performance.now();
  const signals = new Map();
  const events = [];
  function signal(label) {
    if (!signals.has(label)) signals.set(label, Promise.withResolvers());
    return signals.get(label);
  }
  const wait = (label) => signal(label).promise;
  function mark(label, data) {
    const entry = { ms: Math.round(performance.now() - t0), label, data };
    events.push(entry);
    fs.appendFileSync(trace, JSON.stringify(entry) + "\n");
    signal(label).resolve(data);
  }
  const timer = setTimeout(() => {
    console.error("timeout", trace, events.at(-1)?.label);
    process.exit(1);
  }, 20000);
  const requests = [];
  let steps;
  const server = http.createServer(async (req, res) => {
    let body = "";
    for await (const b of req) body += b;
    if (!req.url.startsWith("/v1/messages") || !body) {
      mark("other request", { method: req.method, url: req.url });
      res.writeHead(404).end();
      return;
    }
    const j = JSON.parse(body);
    if (!j.stream || !JSON.stringify(j.messages).includes(prompt)) {
      mark("other request", j);
      res.writeHead(400).end();
      return;
    }
    assert.equal(req.headers["x-api-key"], "dummy");
    const n = requests.push(j);
    mark(`request ${n}`, j);
    assert(n <= 8);
    await respond(res, j.model, n, steps[n - 1] ?? [], mark, wait);
  });
  server.listen(0, "127.0.0.1");
  await once(server, "listening");

  async function output(id) {
    assert(Object.hasOwn(calls, id));
    mark(`waiting ${id}`);
    await wait(`commit ${id === "lock" ? 2 : 1}`);
    if (id === "manifest") await wait("release sync");
    mark(`return ${id}`);
    return blocks(calls[id][2]);
  }

  let q, input, reader;
  let results = 0,
    requesting = 0;
  async function read(stream) {
    let n;
    for await (const m of stream) {
      if (m.type === "stream_event") {
        if (m.event.type === "message_start")
          n = Number(m.event.message.id.slice(4));
        mark(`${m.event.type} ${n}`, m);
      } else if (m.type === "system" && m.status === "requesting")
        mark(`requesting ${++requesting}`, m);
      else if (m.type === "result") mark(`result ${++results}`, m);
      else
        mark(
          [
            m.type,
            m.subtype,
            m.message?.content?.[0]?.id,
            m.message?.content?.[0]?.tool_use_id,
          ]
            .filter(Boolean)
            .join(" "),
          m,
        );
    }
    mark("closed");
  }
  function open({
    rewrite = false,
    readOnly = false,
    rewriteTimeout = 10,
    timeout = 10000,
    hooks = {},
    ...options
  } = {}) {
    const fleet = createSdkMcpServer({
      name: "fleet",
      timeout,
      tools: ["build", "read"].map((name) =>
        tool(
          name,
          name,
          { target: z.string() },
          async ({ target }) => {
            mark(`MCP ${name}`, target);
            if (rewrite) return { content: blocks("placeholder") };
            // Baseline only: fixture calls have unique (name, target) pairs.
            const id = Object.keys(calls).find(
              (k) => calls[k][0] === name && calls[k][1] === target,
            );
            return { content: await output(id) };
          },
          readOnly ? { annotations: { readOnlyHint: true } } : undefined,
        ),
      ),
    });
    if (rewrite) {
      hooks = {
        ...hooks,
        PostToolUse: [
          {
            onFailure: "block",
            timeout: rewriteTimeout,
            hooks: [
              async (input) => {
                mark("PostToolUse", input);
                const updatedToolOutput = await output(
                  input.tool_use_id.slice("toolu_".length),
                );
                return {
                  hookSpecificOutput: {
                    hookEventName: "PostToolUse",
                    updatedToolOutput,
                  },
                };
              },
            ],
          },
        ],
      };
    }
    input = new PassThrough({ objectMode: true });
    async function* prompts() {
      for await (const { message, pulled } of input) {
        yield message;
        pulled.resolve();
      }
    }
    mark(options.resume ? "resume" : "open");
    q = query({
      prompt: prompts(),
      options: {
        cwd,
        model: "claude-sonnet-4-6",
        systemPrompt: "Test",
        settingSources: [],
        tools: [],
        strictMcpConfig: true,
        includePartialMessages: true,
        mcpServers: { fleet },
        allowedTools: ["build", "read"].map(toolName),
        hooks,
        env: {
          PATH: process.env.PATH,
          HOME: cwd,
          TMPDIR: os.tmpdir(),
          CLAUDE_CONFIG_DIR: cwd + "/.claude",
          ANTHROPIC_API_KEY: "dummy",
          ANTHROPIC_BASE_URL: "http://127.0.0.1:" + server.address().port,
          CLAUDE_CODE_DISABLE_NONESSENTIAL_TRAFFIC: "1",
        },
        ...options,
      },
    });
    const previous = results;
    reader = read(q).catch((e) => {
      mark("reader error", e.message);
      // Ending input after an error result can also give a nonzero CLI exit.
      if (
        results === previous ||
        !events.findLast((x) => x.data?.type === "result").data.is_error ||
        !/^Claude Code (process exited with code 1$|returned an error result:)/.test(
          e.message,
        )
      )
        throw e;
    });
  }
  async function send(content, fields = {}) {
    const message = {
      type: "user",
      uuid: randomUUID(),
      message: { role: "user", content },
      parent_tool_use_id: null,
      ...fields,
    };
    mark(
      `send ${typeof content === "string" ? content.split(/[: ]/)[0] || "empty" : "blocks"}`,
      message,
    );
    const pulled = Promise.withResolvers();
    input.write({ message, pulled });
    await pulled.promise;
    return message.uuid;
  }
  async function roundTrip() {
    await q.mcpServerStatus();
    mark("status reply");
  }
  async function interrupt() {
    mark("interrupt");
    const receipt = await q.interrupt();
    mark("receipt", receipt);
    return receipt;
  }
  async function close() {
    input.end();
    await reader;
    q.close();
  }
  async function commit(n) {
    await wait(`message_stop ${n}`);
    const delta = await wait(`message_delta ${n}`);
    assert.equal(delta.event.delta.stop_reason, "tool_use");
    const ids = events
      .filter(
        (e) => e.data?.type === "assistant" && e.data.message.id === `msg_${n}`,
      )
      .flatMap((e) =>
        e.data.message.content
          .filter((b) => b.type === "tool_use")
          .map((b) => b.id),
      );
    assert.deepEqual(
      ids,
      steps[n - 1].map((id) => `toolu_${id}`),
    );
    mark(`commit ${n}`, ids);
  }
  async function begin(options, script = [["build", "manifest"], ["lock"]]) {
    steps = script;
    open(options);
    await send(prompt);
    await commit(1);
    if (steps[0].includes("manifest")) await wait("waiting manifest");
    if (steps[0][0] === "build") await wait("return build");
    assert.equal(requests.length, 1);
  }
  async function resume(result, options) {
    await close();
    open({ ...options, resume: result.session_id });
  }
  function batch(callback, settings = {}) {
    let n = 0;
    return {
      PostToolBatch: [
        {
          onFailure: "block",
          timeout: 10,
          ...settings,
          hooks: [
            async (input) => {
              mark(`batch ${++n}`, input);
              const answer = await callback(n, input);
              mark(`answer ${n}`, answer);
              return answer;
            },
          ],
        },
      ],
    };
  }
  try {
    const count = await drive({
      begin,
      send,
      wait,
      mark,
      commit,
      roundTrip,
      interrupt,
      resume,
      requests,
      events,
      batch,
    });
    await close();
    assert.equal(requests.length, count, test);
    assert(!events.some((e) => e.label === "other request"));
    const summary = events
      .filter(
        (e) => e.label.startsWith("request ") || e.label.startsWith("result "),
      )
      .map(({ label, data }) => {
        if (data.type === "result") return data.terminal_reason ?? data.subtype;
        const markers =
          JSON.stringify(data.messages.at(-1)).match(
            /STARTED|MANIFEST|LOCK|COMPLETE|STEER|QUEUED|timed out|placeholder/g,
          ) ?? [];
        return `${label.slice(8)}[${markers.join(",")}]`;
      });
    console.log(test, summary.join(" "));
  } finally {
    clearTimeout(timer);
    q?.close();
    server.closeAllConnections();
    server.close();
  }
}
