import assert from 'node:assert/strict';
import { spawn } from 'node:child_process';
import { randomUUID } from 'node:crypto';
import { test } from 'node:test';
import { Job } from '../runtime/native.mjs';

test('a rejected update cannot block teardown behind unread stdout', { timeout: 5000 }, async () => {
  const sessionId = randomUUID();
  const job = new Job('.', { tools: [], model: 'test' });
  const child = spawn(process.execPath, ['--input-type=module', '-e', `
    import { createInterface } from 'node:readline';
    const sessionId = '${sessionId}';
    for await (const line of createInterface({ input: process.stdin })) {
      const { id, method } = JSON.parse(line);
      if (method === 'session/prompt') {
        const params = { sessionId, update: { sessionUpdate: 'invalid' } };
        const update = JSON.stringify({ jsonrpc: '2.0', method: 'session/update', params });
        process.stdout.write((update + '\\n').repeat(20000));
        break;
      }
      const result = {
        sessionId, agentInfo: { version: '1.6.1' }, agentCapabilities: {}, protocolVersion: 1,
        models: { availableModels: [{ modelId: 'test-low' }] },
        configOptions: [{ id: 'model', currentValue: 'test' }, { id: 'thought_level', currentValue: 'low' }],
      };
      console.log(JSON.stringify({ jsonrpc: '2.0', id, result }));
    }
  `]);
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

test('MCP must match the root guard except for the native summary', () => {
  const job = new Job('.', { model: 'test', tools: [{ mcp: { name: 'lookup' } }] });
  const session = randomUUID();
  job.session = session;
  job.prompted = true;
  const root = { conversationId: session, rootConversationId: session, modelName: 'test-low' };
  job.hook({ ...root, hookEventName: 'PreInvocation', invocationNum: 0 });
  const params = { name: 'lookup', _meta: {
    'antigravity.google/conversation_id': session,
    'antigravity.google/root_conversation_id': session,
  } };
  const call = input => job.mcp({ method: 'tools/call', id: 1, params: { ...params, arguments: input } }, {});
  const input = { n: 2, nested: { toolSummary: 3 } };
  const args = { ...input, toolSummary: 'Test' };
  const guard = name => job.hook({ ...root, hookEventName: 'PreToolUse', toolCall: { name, args, id: 'one' } });
  assert.throws(() => call(input), /unexpected MCP/);
  assert.throws(() => guard('manage_task'), /unexpected native tool/);
  guard('mcp_fleet_lookup');
  assert.throws(() => call(args), /mismatched MCP/);
  assert.throws(() => call({ n: 2 }), /mismatched MCP/);
  call(input);
  assert.deepEqual(job.pending.call.input, input);
  assert.throws(() => call(input), /unexpected MCP/);
});
