import assert from 'node:assert/strict';
import { spawn } from 'node:child_process';
import { randomUUID } from 'node:crypto';
import { test } from 'node:test';
import { LIMIT } from '../runtime/io.mjs';
import { Job, ResumeRejected, TransportLoss, canFork } from '../runtime/native.mjs';

const init = {
  protocolVersion: 1,
  agentInfo: { name: 'Antigravity ACP Server', version: '1.6.99' },
  authMethods: [{ id: 'oauth-personal' }],
  agentCapabilities: {
    sessionCapabilities: { resume: {} },
    _meta: { antigravity: { turnUsage: true, systemPrompt: { append: true } } },
  },
};

function server(hello, earlyText, error, exit) {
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
        const exit = ${JSON.stringify(exit)};
        if (exit === 'kill') process.kill(process.pid, 'SIGKILL');
        if (exit === 'crash') process.kill(process.pid, 'SIGUSR2');
        if (exit === 'error') process.exit(1);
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
    { ...init, agentCapabilities: { ...init.agentCapabilities, _meta: { antigravity: { turnUsage: true } } } },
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

test('a killed ACP process is transport loss, not an ordinary CLI failure', { timeout: 5000 }, async () => {
  for (const exit of ['kill', 'error', 'crash']) {
    const job = new Job('.', { tools: [], model: 'test' });
    try {
      await job.initialize(server(init, null, null, exit), null);
      await assert.rejects(job.advance(null, [{ text: 'start', media: [] }]),
        exit === 'kill' ? TransportLoss : /incomplete agy task/);
    } finally {
      await job.close();
    }
  }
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

const neon = { nativeCallbacks: true, model: 'gemini-4-neon', thoughtLevel: 'xhigh', webSearch: true };
const query = { query: 'squares' };
const priorSearch = { sessionUpdate: 'tool_call', toolCallId: 'prior', name: 'search_web', kind: 'search',
  rawInput: query, args: query, status: 'completed', title: '"squares" on Web' };
const writeArgs = { n: 7, toolSummary: 'write' };
const tail = { sessionUpdate: 'tool_call', toolCallId: 'lost', name: 'mcp_fleet_write', args: writeArgs,
  status: 'failed', title: 'Run mcp_fleet_write', kind: 'other', rawInput: writeArgs };

test('a fork needs a unique failed tail without later activity or an arbitrary tool error', () => {
  const job = new Job('.', { nativeCallbacks: true, tools: [] });
  job.replay({ ...tail, toolCallId: 'ok', status: 'completed' });
  assert.equal(job.replayed, null);
  job.replay({ ...tail, toolCallId: 'error', rawOutput: 'PRIVATE' });
  assert.equal(job.replayed, null);
  job.replay(tail);
  assert.deepEqual(job.replayed, { id: 'lost', name: tail.name, args: writeArgs });
  job.replay({ sessionUpdate: 'agent_message_chunk' });
  assert.equal(job.replayed, null);
  assert.throws(() => job.replay(tail), /duplicate/);
});

test('a completed fork checks historical MCP without dispatch and accepts only new call IDs', () => {
  const tools = [{ index: 0, mcp: { name: 'list' } }, { index: 1, mcp: { name: 'write' } }];
  const job = new Job('.', { ...neon, tools });
  job.session = randomUUID();
  const root = { conversationId: job.session, rootConversationId: job.session, modelName: 'gemini-4-neon-xhigh' };
  job.fork = { completed: 'proof', model: root.modelName };
  const call = { ...tail, toolCallId: 'done', status: 'completed', rawOutput: 'PRIVATE',
    content: [{ type: 'content', content: { type: 'text', text: 'PRIVATE' } }] };
  for (const change of [{ status: 'in_progress' }, { name: 'run_command' },
    { rawInput: {} }, { rawOutput: 'different' }]) {
    assert.throws(() => job.replay({ ...call, toolCallId: randomUUID(), ...change }), /unverified agy Fleet/);
  }
  job.replay(call);
  job.replay(priorSearch);
  assert.equal(job.events.readableLength, 0);
  assert.ok(!job.pending);
  job.prompted = true;
  job.hook({ ...root, hookEventName: 'PreInvocation', invocationNum: 0 });
  const guard = (id, name, args) => job.hook({ ...root, hookEventName: 'PreToolUse', toolCall: { id, name, args } });
  assert.throws(() => guard('prior', 'search_web', query), /duplicate/);
  const fresh = { ...call, status: 'in_progress' };
  assert.throws(() => job.observe(fresh), /duplicate/);
  job.observe({ ...fresh, toolCallId: 'fresh' });
  guard('fresh', tail.name, writeArgs);
  const params = { name: 'write', arguments: { n: 7 }, _meta: {
    'antigravity.google/conversation_id': job.session,
    'antigravity.google/root_conversation_id': job.session,
  } };
  const invoke = change => job.mcp({ id: 1, method: 'tools/call', params: { ...params, ...change } }, {});
  assert.throws(() => invoke({ name: 'list' }), /unexpected MCP/);
  assert.throws(() => invoke({ arguments: { n: 8 } }), /mismatched MCP/);
  assert.ok(!job.pending);
  invoke({});
  assert.equal(job.pending.call.index, 1);
  assert.deepEqual(job.pending.call.input, { n: 7 });
});

test('failed Fleet text is distinct from a success and part of the verified callback prefix', () => {
  const context = { ...neon, tools: [{ mcp: { name: 'write' } }] };
  const live = new Job('.', context);
  const failure = { ...tail, toolCallId: 'error', rawOutput: 'syntax error',
    content: [{ type: 'content', content: { type: 'text', text: 'syntax error' } }] };
  live.announced = { id: 'error', name: tail.name, args: writeArgs, expectedStatus: 'failed', empty: false };
  live.observe({ ...failure, sessionUpdate: 'tool_call_update' });
  const trace = live.transcript.finish();
  const replay = update => {
    const job = new Job('.', context);
    job.fork = { id: tail.toolCallId, prefix: { trace } };
    if (update) job.replay(update);
    job.replay(tail);
    return job;
  };
  assert.equal(replay(failure).replayed.id, tail.toolCallId);
  assert.throws(() => replay(), /callback prefix/);
  assert.throws(() => replay({ ...failure, status: 'completed' }), /callback prefix/);
  assert.throws(() => replay({ ...failure, content: [] }), /unverified agy Fleet/);
});

test('a native empty MCP result must be empty on both completion and replay', () => {
  const context = { ...neon, tools: [{ mcp: { name: 'write' } }] };
  const terminal = { ...tail, status: 'completed' };
  const live = empty => {
    const job = new Job('.', context);
    job.announced = { id: tail.toolCallId, name: tail.name, args: tail.args, expectedStatus: 'completed', empty };
    job.observe({ ...terminal, sessionUpdate: 'tool_call_update' });
    return job.transcript;
  };
  const loaded = new Job('.', context);
  loaded.fork = { completed: 'proof' };
  loaded.replay(terminal);
  assert.equal(live(true).finish(), loaded.transcript.finish());
  assert.equal(live(false), null);
});

test('a fork recognizes the one-hour Fleet timeout and earlier timeout formats', () => {
  for (const duration of ['1h0m0s', '10m0s', '2s']) {
    const job = new Job('.', { nativeCallbacks: true, tools: [] });
    const text = `MCP tool call to server "fleet" timed out after ${duration}: context deadline exceeded`;
    job.replay({ ...tail, rawOutput: text, content: [{ type: 'content', content: { type: 'text', text } }] });
    assert.deepEqual(job.replayed, { id: 'lost', name: tail.name, args: writeArgs });
  }
});

test('no Fleet call without the correction echo or for repeated IDs or immediate replay', () => {
  const job = new Job('.', { nativeCallbacks: true, tools: [{ mcp: { name: 'write' } }], model: 'test' });
  const session = randomUUID();
  const root = { conversationId: session, rootConversationId: session, modelName: 'test-high' };
  const { name, args } = tail;
  job.session = session;
  job.prompted = true;
  job.fork = { model: root.modelName };
  job.correctionPending = true;
  job.steering = ['receipt'];
  job.replay(tail);
  const update = { sessionUpdate: 'tool_call', toolCallId: 'new', name, rawInput: args };
  const tool = { ...root, hookEventName: 'PreToolUse', toolCall: { name, args, id: 'new' } };
  assert.throws(() => job.hook(tool), /unexpected agy hook/);
  const inject = job.hook({ ...root, hookEventName: 'PreInvocation', invocationNum: 0 });
  assert.deepEqual(inject, { injectSteps: [{ userMessage: 'receipt' }] });
  assert.throws(() => job.observe(update), /missing agy correction/);
  job.observe({ sessionUpdate: 'user_message_chunk', content: { type: 'text', text: 'receipt' } });
  assert.throws(() => job.observe({ ...update, toolCallId: 'lost' }), /duplicate/);
  job.observe(update);
  job.hook(tool);
  const params = { name: 'write', arguments: { n: 7 }, _meta: {
    'antigravity.google/conversation_id': session,
    'antigravity.google/root_conversation_id': session,
  } };
  assert.throws(() => job.mcp({ id: 1, method: 'tools/call', params }, {}), /repeated lost agy callback/);
  assert.ok(!job.pending);
});

test('only explicit Neon xhigh can fork with search enabled', () => {
  assert.ok(canFork(neon));
  for (const change of [{ nativeCallbacks: false }, { model: 'gemini-3.1-pro' },
    { thoughtLevel: 'high' }, { thoughtLevel: null }]) {
    assert.ok(!canFork({ ...neon, ...change }));
  }
});

test('a replayed search must be completed, consistent and allowed, and cannot follow the lost tail', () => {
  const disabled = new Job('.', { ...neon, webSearch: false, tools: [] });
  assert.throws(() => disabled.replay(priorSearch), /unverified agy search/);
  for (const change of [{ status: 'in_progress' }, { status: 'failed' }, { args: { query: 'other' } },
    { name: 'mcp_fleet_search_web' }, { kind: 'other' }]) {
    const job = new Job('.', { ...neon, tools: [] });
    assert.throws(() => job.replay({ ...priorSearch, ...change }), /unverified agy search/);
  }
  const job = new Job('.', { ...neon, tools: [] });
  job.replay(tail);
  assert.equal(job.replayed.id, 'lost');
  job.replay(priorSearch);
  assert.equal(job.replayed, null);
  assert.throws(() => job.replay(priorSearch), /duplicate/);
});

test('a fork gates search at the hook and a new search cannot bypass the lost call guard', () => {
  const job = new Job('.', { ...neon, tools: [{ mcp: { name: 'search_web' } }] });
  const session = randomUUID();
  const root = { conversationId: session, rootConversationId: session, modelName: 'gemini-4-neon-xhigh' };
  const name = 'mcp_fleet_search_web';
  const args = { n: 7, toolSummary: 'Write' };
  job.session = session;
  job.replay(priorSearch);
  job.replay({ sessionUpdate: 'tool_call', toolCallId: 'lost', name, args, status: 'failed',
    title: `Run ${name}`, kind: 'other', rawInput: args });
  job.fork = { model: root.modelName };
  job.correctionPending = true;
  job.steering = ['receipt'];
  job.prompted = true;
  job.hook({ ...root, hookEventName: 'PreInvocation', invocationNum: 0 });
  const search = id => job.hook({ ...root, hookEventName: 'PreToolUse', toolCall: { id, name: 'search_web', args: query } });
  assert.throws(() => search('fresh'), /missing agy correction/);
  job.observe({ sessionUpdate: 'user_message_chunk', content: { type: 'text', text: 'receipt' } });
  assert.throws(() => search('prior'), /duplicate/);
  assert.throws(() => search('lost'), /duplicate/);
  const fresh = { ...priorSearch, toolCallId: 'fresh', status: 'in_progress' };
  job.observe(fresh);
  search('fresh');
  const result = job.observe({ ...fresh, sessionUpdate: 'tool_call_update', status: 'completed' });
  assert.deepEqual(result, { type: 'search', id: 'fresh', input: query });
  assert.throws(() => search('fresh'), /duplicate/);
  job.hook({ ...root, hookEventName: 'PreInvocation', invocationNum: 1 });
  job.hook({ ...root, hookEventName: 'PreToolUse', toolCall: { id: 'retry', name, args } });
  const params = { name: 'search_web', arguments: { n: 7 }, _meta: {
    'antigravity.google/conversation_id': session,
    'antigravity.google/root_conversation_id': session,
  } };
  assert.throws(() => job.mcp({ id: 1, method: 'tools/call', params }, {}), /repeated lost agy callback/);
});

function searchJob(webSearch) {
  const job = new Job('.', { model: 'test', webSearch, tools: [{ mcp: { name: 'search_web' } }] });
  const session = randomUUID();
  job.session = session;
  job.prompted = true;
  const root = { conversationId: session, rootConversationId: session, modelName: 'test-low' };
  job.hook({ ...root, hookEventName: 'PreInvocation', invocationNum: 0 });
  const guard = (name, args, id = 'one') => job.hook({ ...root, hookEventName: 'PreToolUse', toolCall: { name, args, id } });
  const params = { name: 'search_web', _meta: {
    'antigravity.google/conversation_id': session,
    'antigravity.google/root_conversation_id': session,
  } };
  const call = input => job.mcp({ method: 'tools/call', id: 1, params: { ...params, arguments: input } }, {});
  return { job, guard, call };
}

function helper(name, args) {
  const read = name === 'read_resource';
  const call = {
    sessionUpdate: 'tool_call', name, toolCallId: 'one', args, rawInput: args, status: 'in_progress',
    kind: read ? 'read' : 'other', title: read ? `Resource ${args?.Uri ?? ''}` : `Run ${name}`,
  };
  const reason = `${name} is unavailable. Continue without it. Use Fleet tools if available.`;
  const text = `tool call denied by pre-tool hook: ${reason}`;
  const denied = {
    ...call, sessionUpdate: 'tool_call_update', status: 'failed', rawOutput: text,
    content: [{ type: 'content', content: { type: 'text', text } }],
  };
  return { call, reason, denied };
}

const { call: task, reason, denied } = helper('manage_task', { Action: 'list' });

test('manage_task requires the matching hook denial before another tool can run', () => {
  const { job, guard, call } = searchJob(true);
  assert.equal(job.observe(task), undefined);
  assert.throws(() => job.observe(denied), /unverified/);
  assert.throws(() => guard(task.name, { Action: 'status', TaskId: 'other' }), /mismatched/);
  assert.deepEqual(guard(task.name, task.args), { decision: 'deny', reason });
  assert.throws(() => call(task.args), /unexpected MCP/);
  assert.throws(() => guard('mcp_fleet_search_web', { toolSummary: 'Test' }), /incomplete/);
  assert.throws(() => guard('search_web', { query: 'test' }), /incomplete/);
  assert.equal(job.observe(denied), undefined);
  assert.throws(() => job.observe(denied), /unverified/);
  guard('search_web', { query: 'test' });
  assert.throws(() => job.observe(task), /overlapping/);
});

test('a failed manage_task update alone is not proof of denial', () => {
  const { job, guard } = searchJob();
  assert.deepEqual(guard(task.name, task.args), { decision: 'deny', reason });
  assert.throws(() => job.observe(denied), /unverified/);
  assert.throws(() => job.observe({ ...task, status: 'completed' }), /unexpected/);
  job.observe(task);
  assert.throws(() => job.observe(task), /mismatched/);
  assert.throws(() => guard(task.name, task.args), /mismatched/);
  const other = { Action: 'status', TaskId: 'other' };
  for (const change of [
    { toolCallId: 'other' }, { rawInput: {} }, { args: other, rawInput: other },
    { status: 'completed' }, { rawOutput: 'not found' },
    { content: [] }, { locations: [{ path: 'unexpected' }] },
  ]) {
    assert.throws(() => job.observe({ ...denied, ...change }), /unverified/);
  }
  assert.equal(job.observe(denied), undefined);
});

test('resource helpers cannot share denial evidence even with identical IDs and inputs', () => {
  const { job, guard } = searchJob();
  const args = { ServerName: 'fleet' };
  const list = helper('list_resources', args);
  const read = helper('read_resource', args);
  assert.deepEqual(guard('list_resources', args), { decision: 'deny', reason: list.reason });
  assert.throws(() => job.observe(read.call), /mismatched/);
  job.observe(list.call);
  assert.throws(() => job.observe(read.denied), /unverified/);
  assert.throws(() => job.observe({ ...list.denied, status: 'completed' }), /unverified/);
  assert.equal(job.observe(list.denied), undefined);

  assert.throws(() => job.observe({ ...read.call, title: 'Resource PRIVATE' }),
    { message: 'unexpected agy read_resource announcement' });
  job.observe(read.call);
  assert.throws(() => job.observe(read.denied), /unverified/);
  assert.throws(() => guard('list_resources', args), /mismatched/);
  assert.deepEqual(guard('read_resource', args), { decision: 'deny', reason: read.reason });
  assert.equal(job.observe(read.denied), undefined);
});

test('only stock resource inputs qualify for a verified denial', () => {
  for (const [name, args] of [
    ['list_resources', {}], ['list_resources', { ServerName: '' }],
    ['list_resources', { ServerName: 'fleet', Uri: 'PRIVATE' }],
    ['read_resource', { Uri: 1 }], ['read_resource', { uri: 'PRIVATE' }],
    ['read_resource', []], ['read_resource', null],
  ]) {
    const { job, guard } = searchJob();
    assert.throws(() => guard(name, args), { message: `disallowed native tool at PreToolUse: ${name}` });
    assert.throws(() => job.observe(helper(name, args).call), { message: `disallowed native tool at tool_call: ${name}` });
  }
});

test('native search requires a matching hook and cannot authorize a same-name Fleet tool', () => {
  const { job, guard, call } = searchJob(true);
  const name = 'search_web';
  const args = { query: 'squares', domain: 'example.org' };
  for (const other of ['read_url', 'run_command', 'read_file', 'manage_task', 'mcp_fleet_other']) {
    assert.throws(() => guard(other, { toolSummary: 'Test' }), /disallowed native tool at PreToolUse/);
  }
  assert.throws(() => guard(name, { ...args, url: 'example.org' }), /unexpected agy search input/);
  const update = { name, rawInput: args, toolCallId: 'one' };
  job.observe({ ...update, sessionUpdate: 'tool_call' });
  const done = { ...update, sessionUpdate: 'tool_call_update', status: 'completed' };
  assert.throws(() => job.observe(done), /missing agy search PreToolUse/);
  assert.throws(() => guard(name, { query: 'other' }), /mismatched agy/);
  guard(name, args);
  assert.throws(() => call(args), /unexpected MCP/);
  assert.deepEqual(job.observe(done), { type: 'search', id: 'one', input: args });
  guard('mcp_fleet_search_web', { toolSummary: 'Test' });
});

test('concurrent searches require their own hook, announcement and outcome', () => {
  const { job, guard } = searchJob(true);
  const name = 'search_web';
  const first = { sessionUpdate: 'tool_call', name, toolCallId: 'one', rawInput: { query: 'first' } };
  const second = { ...first, toolCallId: 'two', rawInput: { query: 'second' } };
  const end = call => job.observe({ ...call, sessionUpdate: 'tool_call_update', status: 'completed' });
  job.observe(first);
  guard(name, second.rawInput, 'two');
  job.observe(second);
  assert.throws(() => job.observe(first), /duplicate agy search tool_call/);
  assert.throws(() => guard(name, second.rawInput, 'two'), /duplicate agy search PreToolUse/);
  assert.throws(() => end(first), /missing agy search PreToolUse/);
  assert.throws(() => end({ ...second, rawInput: first.rawInput }), /mismatched agy search update/);
  assert.throws(() => guard('mcp_fleet_search_web', { toolSummary: 'Test' }), /during agy search/);
  guard(name, first.rawInput);
  for (const call of [second, first]) {
    assert.deepEqual(end(call), { type: 'search', id: call.toolCallId, input: call.rawInput });
    assert.throws(() => end(call), /unmatched search_web tool_call_update/);
  }
});

test('a manage_task denial without its outcome cannot complete a turn', async () => {
  const { job, guard } = searchJob();
  job.child = { stdin: { write() {}, end() {} } };
  job.exited = Promise.resolve(0);
  job.observe(task);
  guard(task.name, task.args);
  job.stop = 'NO_TOOL_CALL';
  job.events.end({ event: { jsonrpc: '2.0', id: 5, result: { stopReason: 'end_turn' } } });
  await assert.rejects(job.advance(null, [{ text: 'start', media: [] }]), /incomplete agy task/);
});

test('a search hook while awaiting exit still requires an announcement and outcome', async () => {
  const { job, guard } = searchJob(true);
  const exit = Promise.withResolvers();
  job.exited = exit.promise;
  job.child = { stdin: { write() {}, end() {} } };
  job.events.end({ event: { jsonrpc: '2.0', id: 5, result: { stopReason: 'end_turn' } } });
  const answer = job.advance(null, [{ text: 'start', media: [] }]);
  await new Promise(setImmediate);
  guard('search_web', { query: 'late' });
  job.stop = 'NO_TOOL_CALL';
  exit.resolve(0);
  await assert.rejects(answer, /incomplete agy task/);
});

test('outstanding searches share a byte budget until completion', () => {
  const { job, guard } = searchJob(true);
  const name = 'search_web';
  const args = { query: 'x'.repeat(LIMIT / 2) };
  const first = { name, toolCallId: 'one', rawInput: args };
  job.observe({ ...first, sessionUpdate: 'tool_call' });
  guard(name, args);
  assert.throws(() => guard(name, args, 'two'), /too many outstanding/);
  job.observe({ ...first, sessionUpdate: 'tool_call_update', status: 'completed' });
  guard(name, args, 'two');
});

test('tool diagnostics identify the phase without echoing arbitrary names, IDs or arguments', () => {
  const { job, guard } = searchJob(true);
  const name = 'mcp_fleet_PRIVATE';
  const call = { sessionUpdate: 'tool_call', name, toolCallId: 'PRIVATE', rawInput: { query: 'PRIVATE' } };
  assert.throws(() => job.observe(call), { message: 'disallowed native tool at tool_call: Fleet MCP' });
  assert.throws(() => job.observe({ ...call, sessionUpdate: 'tool_call_update' }),
    { message: 'unmatched agy tool_call_update: Fleet MCP' });
  assert.throws(() => guard('PRIVATE', call.rawInput), { message: 'disallowed native tool at PreToolUse: unknown tool' });
  assert.throws(() => guard('mcp_fleet_search_web', {}), /missing Fleet toolSummary/);
});

test('MCP must match the root guard except for the native summary', () => {
  const { job, guard, call } = searchJob();
  const input = { n: 2, nested: { toolSummary: 3 } };
  const args = { ...input, toolSummary: 'Test' };
  assert.throws(() => call(input), /unexpected MCP/);
  assert.throws(() => guard('search_web', args), /disallowed native tool at PreToolUse: search_web/);
  const native = { sessionUpdate: 'tool_call', name: 'search_web', rawInput: { query: 'test' }, toolCallId: 'one' };
  assert.throws(() => job.observe(native), /disallowed native tool at tool_call: search_web/);
  guard('mcp_fleet_search_web', args);
  assert.throws(() => call(args), /mismatched MCP/);
  assert.throws(() => call({ n: 2 }), /mismatched MCP/);
  call(input);
  assert.deepEqual(job.pending.call.input, input);
  assert.throws(() => call(input), /unexpected MCP/);
});
