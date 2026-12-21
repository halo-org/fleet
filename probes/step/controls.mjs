// Disposable test driver. Only controls.py supplies options, never the model.
import {
  BUILTIN_TOOL_NAMES,
  createSdkMcpServer,
  query,
  tool,
} from "@anthropic-ai/claude-agent-sdk";
import assert from "node:assert/strict";
import { spawn } from "node:child_process";
import { networkInterfaces } from "node:os";
import { json } from "node:stream/consumers";
import { isDeepStrictEqual } from "node:util";
import { z } from "zod";

assert.deepEqual(Object.keys(networkInterfaces()), ["lo"]);
const {
  origin,
  content,
  options = {},
  count = 1,
  inspect,
  baseline,
  search,
  retry,
  stop = true,
} = await json(process.stdin);
assert.match(origin, /^http:\/\/127\.0\.0\.1:\d+$/);
const log = { events: [], receipts: [], batches: [] };
const tools = Array.from({ length: count }, (_, i) => {
  const name = `propose${i}`;
  return tool(
    name,
    "Propose a Fleet operation." +
      (count > 1 ? " long description".repeat(150) : ""),
    { text: z.string() },
    async (input, extra) => {
      const id = extra._meta["claudecode/toolUseId"];
      log.receipts.push({ id, name: `mcp__fleet__${name}`, input });
      return { content: [{ type: "text", text: "PROPOSAL ONLY" }] };
    },
  );
});
const post = async (input) => {
  log.batches.push(input.tool_calls.map((c) => c.tool_use_id));
  return stop
    ? { continue: false, stopReason: "Fleet owns the next step" }
    : {};
};

const flags = {
  "safe-mode": null,
  restricted: null,
  "no-chrome": null,
  "disable-slash-commands": null,
};
const settings = {
  enabledPlugins: Object.fromEntries(
    [
      "agents-md",
      "privacy",
      "plugin-authoring",
      "flag-gate",
      "flag",
      "verbs",
    ].map((name) => [`cc-plugin-${name}@builtin`, false]),
  ),
  disableClaudeAiConnectors: true,
  disableAllHooks: true,
  disableBundledSkills: true,
  autoMemoryEnabled: false,
  autoCompactEnabled: false,
  idleCompaction: false,
  precomputeCompactionEnabled: false,
  switchModelsOnFlag: false,
  disableAgentView: true,
  disableRemoteControl: true,
  disableWorkflows: true,
  syncClaudeAiPlugins: false,
  syncClaudeAiSkills: false,
  enableArtifact: false,
};
const env = {
  PATH: process.env.PATH,
  HOME: process.env.HOME,
  TMPDIR: process.env.HOME,
  CLAUDE_CONFIG_DIR: process.env.HOME + "/.claude",
  ANTHROPIC_BASE_URL: origin,
  CLAUDE_CODE_DISABLE_NONESSENTIAL_TRAFFIC: "1",
};
const constrained = {
  permissionPrompts: "none",
  disallowedTools: [...BUILTIN_TOOL_NAMES, "Task"],
  verbatimPrompts: true,
  promptSuggestions: false,
  settingsDelivery: "initialize",
  settings,
  env: {
    ...env,
    CLAUDE_CODE_DISABLE_BACKGROUND_TASKS: "1",
    ENABLE_TOOL_SEARCH: "false",
    CLAUDE_CODE_MAX_RETRIES: "0",
  },
};
const allowedTools = tools.map((t) => `mcp__fleet__${t.name}`);
const q = query({
  prompt: (async function* () {
    yield {
      type: "user",
      message: { role: "user", content },
      parent_tool_use_id: null,
    };
  })(),
  options: {
    maxTurns: 1,
    tools: [],
    permissionMode: "dontAsk",
    settingSources: [],
    strictMcpConfig: true,
    allowedTools,
    mcpServers: { fleet: createSdkMcpServer({ name: "fleet", tools }) },
    systemPrompt: {
      type: "custom",
      prompt: "FLEET INSTRUCTIONS",
      snapshot: false,
    },
    model: "claude-sonnet-4-6",
    hooks: { PostToolBatch: [{ hooks: [post], onFailure: "block" }] },
    ...(baseline ? { env } : constrained),
    // Test controls and checkpoint overrides.
    ...(search && { env: { ...env, ENABLE_TOOL_SEARCH: "true" } }),
    ...(retry && { env: { ...constrained.env, CLAUDE_CODE_MAX_RETRIES: "1" } }),
    ...options,
    extraArgs: { ...(!baseline && flags), ...options.extraArgs },
    spawnClaudeCodeProcess: ({ command, args, ...opts }) => {
      log.argv = args;
      return spawn(command, args, opts);
    },
  },
});
try {
  if (inspect) {
    log.agents = (await q.supportedAgents()).map((a) => a.name);
    log.commands = (await q.supportedCommands()).map((c) => c.name);
    const context = await q.getContextUsage({ detail: "summary" });
    log.autoCompact = context.isAutoCompactEnabled;
    try {
      log.background = await q.backgroundTasks();
    } catch (e) {
      log.background = e.message;
    }
  }
  for await (const m of q) log.events.push(m);
} catch (e) {
  log.error = e.message;
} finally {
  q.close();
}

// Never export a partial batch, even when the SDK reports success.
const calls = log.events
  .filter((m) => m.type === "assistant")
  .flatMap((m) => m.message.content)
  .filter((b) => b.type === "tool_use")
  .map(({ id, name, input }) => ({ id, name, input }));
const ids = calls.map((c) => c.id);
const result = log.events.find((m) => m.type === "result");
const init = log.events.find((m) => m.subtype === "init");
if (
  stop &&
  !log.error &&
  !result?.is_error &&
  result?.subtype === "success" &&
  isDeepStrictEqual(init?.tools.toSorted(), allowedTools.toSorted()) &&
  ids.length &&
  new Set(ids).size === ids.length &&
  isDeepStrictEqual(log.batches, [ids]) &&
  isDeepStrictEqual(log.receipts, calls)
)
  log.proposals = calls;
console.log(JSON.stringify(log));
