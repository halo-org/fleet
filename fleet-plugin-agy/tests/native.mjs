import assert from 'node:assert/strict';
import { spawn } from 'node:child_process';
import { randomUUID } from 'node:crypto';
import { test } from 'node:test';
import { Job, ResumeRejected } from '../runtime/native.mjs';

const init = {
  protocolVersion: 1,
  agentInfo: { name: 'Antigravity ACP Server', version: '1.6.99' },
  authMethods: [{ id: 'oauth-personal' }],
  agentCapabilities: {
    sessionCapabilities: { resume: {} },
    _meta: { antigravity: { turnUsage: true } },
  },
};

function server(hello, earlyText, error) {
  const sessionId = randomUUID();
  return spawn(process.execPath, ['--input-type=module', '-e', `
    import { createInterface } from 'node:readline';
    const sessionId = '${sessionId}';
    for await (const line of createInterface({ input: process.stdin })) {
      const { id, method } = JSON.parse(line);
      if (method === 'session/resume') {
        console.log(JSON.stringify({ jsonrpc: '2.0', id, error: ${JSON.stringify(error)} }));
        break;
      }
      if (method === 'session/prompt') {
        const params = { sessionId, update: { sessionUpdate: 'invalid' } };
        const update = JSON.stringify({ jsonrpc: '2.0', method: 'session/update', params });
        process.stdout.write((update + '\\n').repeat(20000));
        break;
      }
      const result = method === 'initialize' ? ${JSON.stringify(hello)} : {
        sessionId,
        models: { availableModels: [{ modelId: 'test-low' }] },
        configOptions: [{ id: 'model', currentValue: 'test' }, { id: 'thought_level', currentValue: 'low' }],
      };
      const reply = JSON.stringify({ jsonrpc: '2.0', id, result });
      const timing = ${JSON.stringify(earlyText)};
      if (timing && method === 'session/set_config_option') {
        const update = { sessionUpdate: 'agent_message_chunk', content: { type: 'text', text: 'early' } };
        const event = JSON.stringify({ jsonrpc: '2.0', method: 'session/update', params: { sessionId, update } });
        console.log((timing === 'before' ? [event, reply] : [reply, event]).join('\\n'));
        break;
      }
      console.log(reply);
    }
  `], { env: {} });
}

async function rejectSetup(hello, reason) {
  const job = new Job('.', { tools: [], model: 'test' });
  try {
    await assert.rejects(job.initialize(server(hello), null), reason);
  } finally {
    await job.close();
  }
}

test('reject incompatible ACP servers before opening a session', async () => {
  for (const hello of [
    { ...init, protocolVersion: 2 },
    { ...init, agentInfo: { name: 'other', version: '1.6.3' } },
    { ...init, agentCapabilities: { ...init.agentCapabilities, sessionCapabilities: {} } },
    { ...init, agentCapabilities: { ...init.agentCapabilities, _meta: {} } },
  ]) {
    await rejectSetup(hello, /unsupported agy ACP/);
  }
});

test('native login requires personal auth support', async () => {
  for (const authMethods of [[{ id: 'gemini-api-key' }], {}, [null]]) {
    await rejectSetup({ ...init, authMethods }, /unsupported agy native login/);
  }
});

test('authentication and unrelated resume errors do not request a context reset', async () => {
  for (const error of [
    { code: -32000, message: 'Authentication required' },
    { code: -32603, message: 'Internal error' },
  ]) {
    const job = new Job('.', { tools: [] });
    try {
      await assert.rejects(job.initialize(server(init, null, error), randomUUID()), failure =>
        !(failure instanceof ResumeRejected) && failure.message === `agy ACP request 2 failed: ${error.code}`);
    } finally {
      await job.close();
    }
  }
});

test('reject unsolicited text on either side of the final setup reply', { timeout: 5000 }, async () => {
  for (const timing of ['before', 'after']) {
    const job = new Job('.', { tools: [], model: 'test' });
    try {
      await assert.rejects(async () => {
        await job.initialize(server(init, timing), null);
        await job.exited;
        await job.advance(null, [{ text: 'start', media: [] }]);
      }, /unexpected agy setup update/);
      assert.ok(!job.prompted);
    } finally {
      await job.close();
    }
  }
});

test('a rejected update cannot block teardown behind unread stdout', { timeout: 5000 }, async () => {
  const job = new Job('.', { tools: [], model: 'test' });
  const child = server(init);
  try {
    await job.initialize(child, null);
    await assert.rejects(job.advance(null, [{ text: 'start', media: [] }]), /unexpected agy update/);
  } finally {
    await job.close();
  }
  assert.equal(child.stdout.destroyed, true);
});

test('end_turn and usage cannot replace the root Stop hook', async () => {
  const job = new Job('.', { tools: [] });
  job.child = { stdin: { write() {}, end() {} } };
  job.exited = Promise.resolve(0);
  job.invocations = 1;
  const result = { stopReason: 'end_turn', usage: { outputTokens: 12 } };
  job.events.end({ event: { jsonrpc: '2.0', id: 5, result } });
  await assert.rejects(job.advance(null, [{ text: 'start', media: [] }]), /incomplete agy task/);
});

test('a successful Fleet result cannot become a failed native call', async () => {
  const job = new Job('.', { tools: [] });
  const name = 'mcp_fleet_lookup';
  job.session = randomUUID();
  job.announced = { name, id: 'one' };
  job.pending = { reply: {}, socket: { write() {} } };
  const update = { sessionUpdate: 'tool_call_update', toolCallId: 'one', name, status: 'failed' };
  job.events.end({ event: {
    jsonrpc: '2.0', method: 'session/update', params: { sessionId: job.session, update },
  } });
  await assert.rejects(job.advance({ text: 'ok', media: [], error: false }), /unexpected agy tool outcome/);
});

function searchJob(webSearch) {
  const job = new Job('.', { model: 'test', webSearch, tools: [{ mcp: { name: 'search_web' } }] });
  const session = randomUUID();
  job.session = session;
  job.prompted = true;
  const root = { conversationId: session, rootConversationId: session, modelName: 'test-low' };
  job.hook({ ...root, hookEventName: 'PreInvocation', invocationNum: 0 });
  const guard = (name, args) => job.hook({ ...root, hookEventName: 'PreToolUse', toolCall: { name, args, id: 'one' } });
  const params = { name: 'search_web', _meta: {
    'antigravity.google/conversation_id': session,
    'antigravity.google/root_conversation_id': session,
  } };
  const call = input => job.mcp({ method: 'tools/call', id: 1, params: { ...params, arguments: input } }, {});
  return { job, guard, call };
}

test('native search requires a matching hook and cannot authorize a same-name Fleet tool', () => {
  const { job, guard, call } = searchJob(true);
  const name = 'search_web';
  const args = { query: 'squares', domain: 'example.org' };
  for (const other of ['read_url', 'run_command', 'read_file', 'manage_task', 'mcp_fleet_other']) {
    assert.throws(() => guard(other, { toolSummary: 'Test' }), /unexpected native tool/);
  }
  assert.throws(() => guard(name, { ...args, url: 'example.org' }), /unexpected agy search input/);
  const update = { name, rawInput: args, toolCallId: 'one' };
  job.observe({ ...update, sessionUpdate: 'tool_call' });
  const done = { ...update, sessionUpdate: 'tool_call_update', status: 'completed' };
  assert.throws(() => job.observe(done), /mismatched agy/);
  assert.throws(() => guard(name, { query: 'other' }), /mismatched agy/);
  guard(name, args);
  assert.throws(() => call(args), /unexpected MCP/);
  assert.deepEqual(job.observe(done), { type: 'search', id: 'one', input: args });
  guard('mcp_fleet_search_web', { toolSummary: 'Test' });
});

test('MCP must match the root guard except for the native summary', () => {
  const { job, guard, call } = searchJob();
  const input = { n: 2, nested: { toolSummary: 3 } };
  const args = { ...input, toolSummary: 'Test' };
  assert.throws(() => call(input), /unexpected MCP/);
  assert.throws(() => guard('search_web', args), /unexpected native tool/);
  const native = { sessionUpdate: 'tool_call', name: 'search_web', rawInput: { query: 'test' }, toolCallId: 'one' };
  assert.throws(() => job.observe(native), /unexpected native tool/);
  guard('mcp_fleet_search_web', args);
  assert.throws(() => call(args), /mismatched MCP/);
  assert.throws(() => call({ n: 2 }), /mismatched MCP/);
  call(input);
  assert.deepEqual(job.pending.call.input, input);
  assert.throws(() => call(input), /unexpected MCP/);
});
