import assert from 'node:assert/strict';
import { randomUUID } from 'node:crypto';
import { networkInterfaces } from 'node:os';
import { createSdkMcpServer, query, tool } from '@anthropic-ai/claude-agent-sdk';
import { z } from 'zod';

const schemas = {
  slow: { task: z.string() },
  fast: { task: z.string() },
  wait: { tasks: z.array(z.string()) },
};

export async function step({ origin, previous, content, tools, system, model, eager, onFirstTool }) {
  assert.equal(process.env.FLEET_DISPOSABLE, '1');
  assert.equal(process.cwd(), process.env.HOME);
  assert.deepEqual(Object.keys(networkInterfaces()), ['lo']);
  assert.match(origin, /^http:\/\/127\.0\.0\.1:\d+$/);
  const session = randomUUID();
  const promptId = randomUUID();
  const complete = Promise.withResolvers();
  const callbacks = [], batches = [], blocks = [], ids = new Set();
  const server = createSdkMcpServer({
    name: 'fleet',
    tools: tools.map(name => tool(name, name, schemas[name], async (input, extra) => {
      callbacks.push({ type: 'tool_use', id: extra._meta['claudecode/toolUseId'], name: `mcp__fleet__${name}`, input });
      if (!eager) {
        onFirstTool();
        await complete.promise;
      }
      return { content: [{ type: 'text', text: 'PRIVATE PROPOSAL ONLY' }] };
    })),
  });
  const stop = async ({ tool_calls }) => {
    batches.push(tool_calls.map(c => ({ type: 'tool_use', id: c.tool_use_id, name: c.tool_name, input: c.tool_input })));
    return { continue: false, stopReason: 'Fleet owns execution' };
  };
  const q = query({
    prompt: (async function* () {
      yield { type: 'user', uuid: promptId, message: { role: 'user', content }, parent_tool_use_id: null, client_composed: true };
    })(),
    options: {
      sessionId: session,
      ...(previous && {
        resume: previous.session, resumeSessionAt: previous.cursor, forkSession: true,
        resumeDropsTurn: previous.guard,
      }),
      maxTurns: 1, includePartialMessages: true,
      tools: [], permissionMode: 'dontAsk', settingSources: [], strictMcpConfig: true,
      allowedTools: tools.map(name => `mcp__fleet__${name}`),
      mcpServers: { fleet: server },
      hooks: { PostToolBatch: [{ hooks: [stop], onFailure: 'block' }] },
      systemPrompt: { type: 'custom', prompt: system, snapshot: false }, model,
      env: {
        PATH: process.env.PATH, HOME: process.env.HOME, TMPDIR: process.env.HOME,
        CLAUDE_CONFIG_DIR: `${process.env.HOME}/config`,
        ANTHROPIC_BASE_URL: origin, ANTHROPIC_API_KEY: 'dummy',
        CLAUDE_CODE_DISABLE_NONESSENTIAL_TRAFFIC: '1',
      },
    },
  });
  let cursor, result;
  for await (const m of q) {
    if (m.type === 'system' && m.subtype === 'init') {
      assert.equal(m.claude_code_version, '2.1.353');
    }
    if (m.type === 'stream_event' && m.event.type === 'message_stop') complete.resolve();
    if (eager && m.type === 'user' && m.message.content[0]?.type === 'tool_result') onFirstTool();
    if (m.type === 'assistant') {
      assert(!m.error && !m.aborted && !m.supersedes?.length, JSON.stringify(m));
      assert.equal(m.parent_tool_use_id, null);
      assert.equal(m.session_id, session);
      cursor = m.uuid;
      ids.add(m.message.id);
      blocks.push(...m.message.content);
    }
    if (m.type === 'result') {
      assert(!result);
      result = m;
    }
  }
  assert(cursor && result && !result.is_error, JSON.stringify(result));
  assert.equal(result.session_id, session);
  assert.equal(ids.size, 1, 'multiple assistant responses');
  const calls = blocks.filter(b => b.type === 'tool_use');
  assert(calls.every(c => c.id && tools.some(name => c.name === `mcp__fleet__${name}`)), 'invalid proposal');
  assert.equal(new Set(calls.map(c => c.id)).size, calls.length, 'duplicate tool ID');
  assert.deepEqual(batches, calls.length ? [calls] : []);
  const byId = (a, b) => a.id.localeCompare(b.id);
  assert.deepEqual(callbacks.sort(byId), calls.toSorted(byId));
  return { session, cursor, blocks, promptId };
}
