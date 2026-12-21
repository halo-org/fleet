import assert from "node:assert/strict";
import { randomUUID } from "node:crypto";
import { readFileSync, writeFileSync } from "node:fs";
import { networkInterfaces } from "node:os";
import { createSdkMcpServer, query, tool } from "@anthropic-ai/claude-agent-sdk";
import { z } from "zod";
import { fake, proposal } from "./messages.mjs";
import { continuation, decode, describe, ModelError, prompt } from "./mapping.mjs";

const { HOME, PATH, TMPDIR } = process.env;
assert.deepEqual(Object.keys(networkInterfaces()), ["lo"]);
assert.equal(process.cwd(), HOME);
assert.match(HOME, /^\/tmp\/fleet-wire\.\w+$/);
assert.equal(HOME, TMPDIR);
writeFileSync("canary", "LOCAL FILE CONTENT");

const model = "claude-sonnet-4-6";
const name = "mcp__fleet__lookup";
const offered = new Map([[name, { key: "lookup", is_async: false }]]);
const text = (text) => ({ type: "text", text });
const user = (...content) => ({ type: "user", content });
const simple = [user(text("test"))];
const attachment = (blob_id, media_type, name) => ({
  type: "attachment",
  blob_id,
  media_type,
  name,
});
const image = attachment("340282366920938463463374607431768211455", "image/png", "plot.png");
const pdf = attachment("2", "application/pdf", "sample.pdf");
const audio = attachment("3", "audio/wav", "sample.wav");
const video = attachment("4", "video/mp4", "sample.mp4");
const fixture = (file) =>
  readFileSync(new URL(`../../../fleet-store/tests/fixtures/${file}`, import.meta.url));
const png = fixture("image.png");
const document = Buffer.from("%PDF-1.4\n%%EOF");
const blobs = {
  get(id) {
    if (id === image.blob_id)
      return {
        image: { width: 2, height: 1 },
        media_type: image.media_type,
        size: png.length,
      };
    if (id === pdf.blob_id) return { media_type: pdf.media_type, size: document.length };
    assert.equal(id, "5");
  },
  read(id, limit) {
    const bytes = id === image.blob_id ? png : document;
    assert(bytes.length <= limit);
    return bytes;
  },
};

let queries = 0,
  posts = 0;
async function run(
  label,
  script,
  {
    input = simple,
    resume,
    options,
    env,
    discover = false,
    defaultSearch = false,
    defaultFlag = false,
    expand = false,
    handler,
    limit,
  } = {},
) {
  const message = await prompt(input, resume?.calls ?? [], blobs, limit);
  if (expand) delete message.client_composed;
  const { origin, requests, close } = await fake(script);
  const events = [],
    chunks = [];
  let batch, models, failure;
  const stop = async (input) => {
    batch = input.tool_calls.map((c) => c.tool_use_id);
    return { continue: false, stopReason: "Fleet will supply results" };
  };
  const receipt = async () => ({ content: [text("PROPOSAL ONLY")] });
  const server = createSdkMcpServer({
    name: "fleet",
    tools: [tool("lookup", "Look up an item", { q: z.string() }, handler ?? receipt)],
  });
  try {
    const q = query({
      prompt: (async function* () {
        yield message;
      })(),
      options: {
        ...(resume
          ? {
              resume: resume.session,
              resumeSessionAt: resume.cursor,
              forkSession: true,
            }
          : { sessionId: randomUUID() }),
        tools: [],
        settingSources: [],
        strictMcpConfig: true,
        allowedTools: [name],
        mcpServers: { fleet: server },
        settings: {
          autoCompactEnabled: false,
          precomputeCompactionEnabled: false,
          idleCompaction: false,
          ...(defaultFlag ? {} : { switchModelsOnFlag: false }),
        },
        promptSuggestions: false,
        includePartialMessages: true,
        systemPrompt: { type: "custom", prompt: "PROBE", snapshot: false },
        model,
        thinking: { type: "adaptive", display: "summarized" },
        effort: "high",
        maxTurns: handler ? 2 : 1,
        hooks: handler ? {} : { PostToolBatch: [{ hooks: [stop], onFailure: "block" }] },
        ...options,
        env: {
          PATH,
          HOME,
          TMPDIR,
          CLAUDE_CONFIG_DIR: HOME + "/.claude",
          ANTHROPIC_BASE_URL: origin,
          ANTHROPIC_API_KEY: "dummy",
          CLAUDE_CODE_DISABLE_NONESSENTIAL_TRAFFIC: "1",
          ...(defaultSearch ? {} : { ENABLE_TOOL_SEARCH: "false" }),
          CLAUDE_CODE_MAX_RETRIES: "0",
          CLAUDE_CODE_DISABLE_NONSTREAMING_FALLBACK: "1",
          ...env,
        },
      },
    });
    if (discover) models = await q.supportedModels();
    for await (const event of q) events.push(event);
  } catch (error) {
    failure = error;
  } finally {
    close();
  }
  let error;
  try {
    for (const chunk of decode({ events, batch, failure, resume }, offered)) chunks.push(chunk);
  } catch (e) {
    if (!(e instanceof ModelError)) throw e;
    error = e;
  }
  const result = events.find((m) => m.type === "result");
  assert.equal(chunks.filter(([type]) => type === "ResponseEnd").length, error ? 0 : 1);
  for (const req of requests) {
    assert(req.stream || env?.CLAUDE_CODE_DISABLE_NONSTREAMING_FALLBACK === "0");
    const expected = defaultSearch ? ["DeferredToolPlaceholder", name] : [name];
    assert.deepEqual(
      req.tools.map((t) => t.name),
      expected,
      label,
    );
  }
  queries++;
  posts += requests.length;
  if (process.argv[2] === "--trace")
    console.log(
      JSON.stringify({
        label,
        models,
        requests,
        events,
        chunks,
        failure: failure?.message,
        error: error?.kind,
        reason: error?.message,
      }),
    );
  else
    console.log(
      label,
      requests.length,
      result?.terminal_reason ?? result?.subtype,
      error ? `${error.kind}: ${error.message}` : "ResponseEnd",
    );
  return { requests, events, chunks, result, error, failure, models };
}

function success(trace) {
  assert.ifError(trace.failure);
  assert.ifError(trace.error);
  assert.equal(trace.requests.length, 1);
  const [type, response] = trace.chunks.at(-1);
  assert.equal(type, "ResponseEnd");
  assert.deepEqual(response.usage, {
    input: 41,
    output: 23,
    cache_read: 17,
    cache_write: 13,
    context: 64,
  });
  assert.deepEqual(
    response.output,
    trace.chunks.filter(([k]) => k === "OutputEnd").map((c) => c[2]),
  );
  return response;
}

function media(parts) {
  return parts
    .filter((b) => b.source)
    .map(({ source }) => [source.media_type, Buffer.from(source.data, "base64")]);
}

const first = await run("proposal", [{ blocks: proposal }], {
  discover: true,
  input: [
    user(
      text("Inspect @canary fleet://blob/999"),
      image,
      pdf,
      audio,
      video,
      attachment("5", "image/png"),
      attachment("6", "application/octet-stream", "other.bin"),
    ),
  ],
});
const response = success(first);
const request = first.requests[0];
assert.equal(first.events.find((m) => m.subtype === "init").claude_code_version, "2.1.353");
const metadata = describe(
  { name: model, context_window: 200000, compaction_threshold: 150000 },
  first.models,
);
assert(metadata.extensions.adaptive_thinking && metadata.extensions.effort.includes("high"));
assert.equal(first.result.modelUsage[model].contextWindow, metadata.context_window);
assert.equal(request.model, model);
assert.equal(request.output_config.effort, "high");
assert.deepEqual(request.thinking, { type: "adaptive", display: "summarized" });
assert.equal(request.system.find((b) => b.text === "PROBE").cache_control.type, "ephemeral");
assert.deepEqual(request.tools[0].input_schema.required, ["q"]);
const parts = request.messages[0].content;
assert.equal(parts.at(-1).cache_control.type, "ephemeral");
assert.deepEqual(media(parts), [
  ["image/png", png],
  ["application/pdf", document],
]);
const body = JSON.stringify(parts);
for (const marker of [
  "@canary fleet://blob/999",
  `fleet://blob/${image.blob_id}`,
  "sample.wav",
  "sample.mp4",
  "unavailable",
  "other.bin",
  `<system-reminder>\\n# Environment`,
  `[Image: source: ${HOME}/`,
])
  assert(body.includes(marker));
assert(!JSON.stringify(request).includes("LOCAL FILE CONTENT"));
assert.equal(parts.filter((p) => p.text?.includes("reference only")).length, 3);
assert.deepEqual(response.provenance, {
  provider_id: "claude-probe",
  model_id: model,
});
assert.deepEqual(
  first.chunks.filter(([k]) => !k.endsWith("End")),
  [
    ["ReasoningStart", 0],
    ["ReasoningDelta", 0, "Test "],
    ["ReasoningDelta", 0, "summary"],
    ["ReasoningStart", 1],
    ["TextStart", 2],
    ["TextDelta", 2, "Looking"],
    ["TextDelta", 2, "…"],
    ["ToolCallStart", 3, "toolu_1", "lookup"],
    ["ToolInputDelta", 3, '{"q":'],
    ["ToolInputDelta", 3, '"plot"}'],
    ["ToolCallStart", 4, "toolu_2", "lookup"],
    ["ToolInputDelta", 4, '{"q":"log"}'],
  ],
);
assert.deepEqual(response.output, [
  { type: "reasoning", content: "Test summary", attestation: "c2ln" },
  { type: "reasoning", redacted_content: "b3BhcXVl" },
  text("Looking…"),
  {
    type: "tool_call",
    id: "toolu_1",
    tool: "lookup",
    is_async: false,
    input: { q: "plot" },
  },
  {
    type: "tool_call",
    id: "toolu_2",
    tool: "lookup",
    is_async: false,
    input: { q: "log" },
  },
]);

assert.throws(() => continuation(response, "other"), { kind: "InvalidContinuation" });
const resume = continuation(response, model);
const plot = {
  type: "tool_result",
  call_id: "toolu_1",
  output: {
    content: [text("plotted"), image, pdf, audio],
    structured_content: { private: "NOT FOR MODEL" },
    is_error: false,
  },
};
const failed = {
  type: "tool_result",
  call_id: "toolu_2",
  output: { content: [text("failed")], is_error: true },
};
const fork = await run("results", [{}], {
  resume,
  input: [plot, failed, user(text("steer"))],
});
assert.deepEqual(success(fork).output, [text("Done.")]);
assert.equal(fork.result.modelUsage[model].inputTokens, 22);
const messages = fork.requests[0].messages;
assert.deepEqual(
  messages.map((m) => m.role),
  ["user", "assistant", "user"],
);
assert.deepEqual(
  messages[1].content,
  first.events.filter((m) => m.type === "assistant").flatMap((m) => m.message.content),
);
assert.deepEqual(media(messages[0].content), media(parts));
const [ok, err, steer] = messages[2].content;
assert.equal(ok.tool_use_id, plot.call_id);
assert.equal(ok.content[0].text, "plotted");
assert.match(ok.content.at(-1).text, /sample.wav.*reference only/);
assert.deepEqual(media(ok.content), media(parts));
assert.equal(err.tool_use_id, failed.call_id);
assert.equal(err.is_error, true);
assert.deepEqual(err.content, [text("failed")]);
assert.equal(steer.text, "steer");
assert.doesNotMatch(JSON.stringify(messages), /PROPOSAL ONLY|NOT FOR MODEL|No response requested/);
const withImage = {
  ...failed,
  output: { ...failed.output, content: [text("failed"), image] },
};
const mixed = await run("error-image", [{}], {
  resume,
  input: [plot, withImage],
});
success(mixed);
const rewritten = mixed.requests[0].messages.at(-1).content[1];
assert.equal(rewritten.is_error, false);
assert.equal(rewritten.content[0].text.trim(), "This tool call failed.");
assert.equal(rewritten.content[1].text, "failed");
assert.deepEqual(media(rewritten.content), [["image/png", png]]);
await assert.rejects(prompt([plot], resume.calls, blobs), { kind: "Other" });
await assert.rejects(prompt([{ type: "compaction" }], [], blobs), {
  kind: "InvalidCompaction",
});
const denied = new Error("denied");
await assert.rejects(
  prompt([user(image)], [], {
    ...blobs,
    read() {
      throw denied;
    },
  }),
  denied,
);

// Control: let the SDK loop, returning native MCP results instead of injecting committed output.
const mcp = await run("mcp", [{ blocks: proposal }, {}], {
  handler: async ({ q }) => ({
    content: [
      text(`plain-${q}`),
      { type: "image", mimeType: "image/png", data: png.toString("base64") },
      ...(q === "plot"
        ? [
            {
              type: "audio",
              mimeType: "audio/wav",
              data: fixture("audio.wav").toString("base64"),
            },
          ]
        : []),
    ],
    structuredContent: { mcpData: q },
    isError: q === "log",
  }),
});
assert.equal(mcp.requests.length, 2);
assert.equal(mcp.error.kind, "Other");
assert.equal(mcp.error.message, "additional model stream");
const [native, broken] = mcp.requests[1].messages.at(-1).content;
assert.deepEqual(media(native.content), [["image/png", png]]);
assert(native.content.some((b) => b.text === '{"mcpData":"plot"}'));
assert(native.content.some((b) => b.text?.includes("audio/wav") && b.text.includes(HOME)));
assert(!JSON.stringify(native).includes("plain-plot"));
assert.equal(broken.is_error, false);
assert.match(JSON.stringify(broken), /plain-log/);
assert.doesNotMatch(JSON.stringify(broken), /mcpData/);

const expanded = await run("expand", [{}], {
  input: [user(text("Inspect @canary"))],
  expand: true,
});
success(expanded);
assert.match(JSON.stringify(expanded.requests[0]), /LOCAL FILE CONTENT/);

const off = await run("off", [{}], {
  options: { thinking: { type: "disabled" } },
  env: { DISABLE_PROMPT_CACHING: "1" },
  input: [user(image, image)],
  limit: png.length,
});
success(off);
assert.equal(off.requests[0].thinking.type, "disabled");
assert.doesNotMatch(JSON.stringify(off.requests[0]), /cache_control/);
assert.equal(media(off.requests[0].messages[0].content).length, 1);
assert.match(JSON.stringify(off.requests[0].messages), /over budget/);
const budget = { type: "enabled", budgetTokens: 4096 };
for (const [target, expected] of [
  [model, "adaptive"],
  ["claude-sonnet-4-5-20250929", "enabled"],
]) {
  const trace = await run(`budget-${target}`, [{}], {
    options: { thinking: budget, model: target, effort: undefined },
  });
  success(trace);
  assert.equal(trace.requests[0].model, target);
  const thinking = trace.requests[0].thinking;
  assert.equal(thinking.type, expected);
  assert.equal(thinking.budget_tokens, expected === "enabled" ? 4096 : undefined);
}
const omitted = await run("omitted", [{}], {
  options: {
    thinking: { type: "adaptive", display: "omitted" },
    effort: "low",
  },
});
success(omitted);
assert.equal(omitted.requests[0].thinking.display, "updates");
assert.equal(omitted.requests[0].output_config.effort, "low");
const forced = await run("forced", [{}], {
  options: { model: "claude-opus-5-5", thinking: { type: "disabled" } },
});
success(forced);
assert.equal(forced.requests[0].model, "claude-opus-5-5");
assert.equal(forced.requests[0].thinking.type, "adaptive");
const search = await run("default-search", [{}], {
  options: { model: "claude-opus-5-5" },
  defaultSearch: true,
});
success(search);
assert.equal(search.requests[0].model, "claude-opus-5-5");
assert.equal(search.requests[0].tools[0].defer_loading, true);

for (const [status, type, message] of [
  [400, "invalid_request_error", "prompt is too long: 300001 tokens > 200000 maximum"],
  [400, "invalid_request_error", "bad field"],
  [401, "authentication_error", "invalid x-api-key"],
  [429, "rate_limit_error", "slow down"],
  [500, "api_error", "failed"],
  [529, "overloaded_error", "overloaded"],
]) {
  const trace = await run(
    `${status} ${message}`,
    Array(5).fill({ status, error: { type, message } }),
  );
  assert(trace.failure);
  if (message === "bad field") {
    assert.equal(trace.requests.length, 3);
    assert.equal(trace.requests[2].thinking.display, undefined);
  } else assert.equal(trace.requests.length, 1);
  assert.equal(trace.result.subtype, "success");
  assert(trace.result.is_error);
  assert.equal(trace.result.api_error_status, status);
  assert.equal(trace.error.kind, message.startsWith("prompt") ? "ContextTooLong" : "Other");
  assert(
    trace.events.some(
      (m) => m.type === "assistant" && m.error && m.message.model === "<synthetic>",
    ),
  );
  assert.deepEqual(trace.chunks, []);
}
const missing = await run("missing", [], {
  resume: { session: randomUUID(), cursor: randomUUID(), calls: [] },
});
assert.equal(missing.requests.length, 0);
assert.equal(missing.error.kind, "InvalidContinuation");
for (const label of ["max_tokens", "refusal", "refusal-no-switch"]) {
  const stop = label === "max_tokens" ? label : "refusal";
  const trace = await run(label, [{ stop }, {}], { defaultFlag: label === "refusal" });
  assert.deepEqual(
    trace.requests.map((r) => r.model),
    [model, model],
  );
  assert(!trace.events.some((m) => m.subtype === "model_refusal_fallback"));
  const reminder = trace.requests[1].messages.at(-1).content[0].text;
  assert.match(reminder, stop === "max_tokens" ? /Output token limit hit/ : /safety classifier/);
  assert.equal(trace.error.message, "additional model stream");
  assert.equal(trace.result.is_error, false);
  assert.equal(trace.result.usage.input_tokens, 22);
  assert.equal(trace.error.kind, "Other");
}
const cut = await run("cut", [{ cut: true }]);
assert.equal(cut.requests.length, 1);
assert(cut.chunks.some(([k]) => k === "TextDelta"));
assert.equal(cut.error.kind, "Other");
assert.equal(cut.error.message, "incomplete block");
assert(cut.events.some((m) => m.aborted));
assert(cut.events.some((m) => m.abandoned_blocks));
const fallback = await run("fallback", [{ cut: true }, {}], {
  env: { CLAUDE_CODE_DISABLE_NONSTREAMING_FALLBACK: "0" },
});
assert.deepEqual(
  fallback.requests.map((req) => req.stream),
  [true, false],
);
assert.equal(fallback.result.result, "Replacement.");
assert.equal(fallback.error.kind, "Other");
assert.equal(fallback.error.message, "incomplete block");
console.error(`passed: ${queries} SDK queries, ${posts} loopback POSTs`);
