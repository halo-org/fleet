import assert from 'node:assert/strict';
import { networkInterfaces } from 'node:os';
import { run } from './client.mjs';
import { listen, setup } from './fixture.mjs';
import { tool } from './peer.mjs';

assert.equal(process.pid, 1, 'use run.sh');
assert.deepEqual(Object.keys(networkInterfaces()), ['lo']);
const catalog = `Use call_mcp_tool with ServerName fleet, ToolName and Arguments. ${JSON.stringify(tool)}`;
const lookup = { name: 'call_mcp_tool', args: { ServerName: 'fleet', ToolName: 'lookup', Arguments: { n: 7 } } };
const task = { name: 'manage_task', args: { Action: 'list' } };
const command = { name: 'run_command', args: { CommandLine: 'echo NATIVE_MARK', SafeToAutoRun: false } };
const inherited = { transport: 'global', inherit: true };
const cases = {
  'acp/http': { transport: 'http', policy: 'approve', twice: true, append: catalog, readOnly: true },
  'acp/stdio': { transport: 'stdio', policy: 'approve' },
  'acp/allow': { transport: 'stdio', policy: 'allow' },
  'acp/reject': { transport: 'stdio', policy: 'reject' },
  'acp/deny': { transport: 'stdio', policy: 'deny' },
  'acp/tunnel': { transport: 'acp', policy: 'allow' },
  'acp/global': { ...inherited, policy: 'approve' },
  'acp/no-inherit': { transport: 'global', policy: 'allow' },
  'acp/mixed': { transport: 'http', ambient: true },
  'acp/components': { transport: 'stdio', policy: 'allow', components: true },
  'acp/config': { transport: 'http', policy: 'approve', configure: true, append: catalog },
  'acp/slash': { call: task, slash: true },
  'acp/native': { call: command },
  'acp/task': { call: task },
  'acp/block-task': { call: task, hook: 'block' },
  'acp/broken': { call: task, hook: 'broken' },
  'acp/steer': { transport: 'http', policy: 'approve', hook: 'steer' },
  'acp/block': { transport: 'http', hook: 'block' },
  'acp/load': { transport: 'http', policy: 'allow', append: catalog, reload: true },
  'print/stdio': { ...inherited, policy: 'allow' },
  'print/http': { transport: 'global-http', inherit: true, policy: 'allow', readOnly: true },
  'print/ask': { ...inherited, policy: 'ask' },
  'print/deny': { ...inherited, policy: 'deny' },
  'print/no-inherit': { transport: 'global', policy: 'allow' },
  'print/slash': { call: task, slash: true },
  'print/native': { call: command },
  'print/steer': { ...inherited, policy: 'allow', hook: 'steer' },
  'print/block': { ...inherited, policy: 'allow', hook: 'block' },
};

function declarations(request) {
  return request.tools.flatMap(t => t.functionDeclarations.map(f => f.name)).sort();
}

function results(request) {
  return request.contents.flatMap(c => c.parts).filter(p => p.functionResponse).map(p => p.functionResponse);
}

async function probe(name) {
  const options = cases[name];
  assert(options, `unknown case: ${name}`);
  const acp = name.startsWith('acp/');
  const { transport, policy, ambient, hook, inherit, append, configure, slash } = options;
  const { env, cwd, servers, records } = setup(options);
  const lab = await listen();
  const { mcp, requests, script } = lab;
  const calls = () => [...mcp, ...records('mcp')].filter(m => m.method === 'tools/call');
  const call = ambient ? { ...lookup, args: { ...lookup.args, ServerName: 'ambient' } } : options.call ?? lookup;
  const count = options.twice ? 2 : 1;
  const stopped = policy === 'reject' || policy === 'ask';
  for (let i = 1; i <= count; i++) script.push({ functionCall: { ...call, id: `gem-${i}` } });
  if (!stopped) script.push({ text: 'ANSWER_MARK' });

  let decisions = 0;
  function decide({ toolCall }) {
    assert(['approve', 'reject'].includes(policy), 'unexpected permission request');
    assert.equal(calls().length, decisions, 'MCP ran before approval');
    assert.equal(toolCall.toolCallId, `gem-${++decisions}`);
    assert.equal(toolCall.name, lookup.name);
    assert.deepEqual(toolCall.rawInput, lookup.args);
    return policy === 'approve' ? 'allow_once' : 'reject_once';
  }

  try {
    const text = slash ? '/plan START_MARK' : 'START_MARK';
    const ui = await run({ acp, cwd, env, servers, append, configure, decide, text });
    const { sessionId, updates, result } = ui;
    const stdio = records('mcp');
    const hooks = records('hooks');
    for (const event of stdio) console.log('stdio.log', JSON.stringify(event));
    for (const event of hooks) console.log('hook.log', JSON.stringify(event));
    assert.equal(script.length, 0);
    const first = requests[0];
    const names = declarations(first);
    const usable = !!inherit || transport === 'stdio' || transport === 'http';
    const expected = ['manage_task'];
    if (usable) expected.push('call_mcp_tool');
    if (usable || transport === 'global') expected.push('list_resources', 'read_resource');
    assert.deepEqual(names, expected.sort());
    const system = first.systemInstruction.parts.map(p => p.text).join('');
    assert.match(system, /ROLE_MARK/);
    assert.equal(system.includes('lookup'), !!append || !!options.components);
    assert.equal(JSON.stringify(first).includes('SCHEMA_MARK'), !!append);
    if (append) assert(system.endsWith(append));
    assert.equal(JSON.stringify(first.contents).includes('[Slash Command]'), configure || (acp && !!slash));
    if (configure) assert.match(first.url, /\/gemini-3\.8-flash:/);

    if (transport === 'stdio' || transport === 'global' || ambient) {
      assert.equal(stdio[0].cwd, cwd);
      assert(stdio[0].env.includes('GEMINI_API_KEY'));
      if (transport === 'stdio') assert.equal(stdio[0].marker, 'ENV_MARK');
      assert(stdio.some(m => m.method === 'tools/list'));
    } else assert.equal(stdio.length, 0);
    if (transport === 'http' || transport === 'global-http') assert(mcp.some(m => m.method === 'tools/list'));
    else assert.equal(mcp.length, 0);
    const dispatched = usable && !ambient && !stopped && policy !== 'deny' && hook !== 'block';
    assert.equal(calls().length, dispatched ? count : 0);
    for (const { params } of calls()) {
      assert.equal(params._meta['antigravity.google/conversation_id'], sessionId);
      assert.equal(params._meta['antigravity.google/root_conversation_id'], sessionId);
      assert(!JSON.stringify(params).includes('gem-'));
    }
    if (hook) {
      assert.deepEqual(hooks.map(e => e.hookEventName), ['PreInvocation', 'PreToolUse', 'PreInvocation']);
      assert.equal(hooks[1].conversationId, sessionId);
      assert.equal(hooks[1].toolCall.id, 'gem-1');
      assert.equal(hooks[2].invocationNum, 1);
      assert.match(requests[1].contents.at(-1).parts[0].text, /STEER_MARK/);
    } else assert.equal(hooks.length, 0);

    for (let i = 1; i < requests.length; i++) {
      const responses = results(requests[i]);
      assert.equal(responses.length, i);
      const { id, name, response } = responses.at(-1);
      assert.equal(id, `gem-${i}`);
      assert.equal(name, call.name);
      if (dispatched) assert.equal(response.output, 'RESULT_MARK');
      else if (hook === 'block') assert.match(response.error, /GUARD_MARK/);
      else if (call === task) assert.match(response.output, /No background tasks/);
      else if (ambient) assert.match(response.error, /not enabled for server ambient/);
      else if (policy === 'deny') assert.match(response.error, /deny rule/);
      else assert.match(response.error, /unknown tool/);
    }
    if (acp) {
      assert.deepEqual(ui.init.agentCapabilities.mcpCapabilities, { http: true });
      assert.equal(decisions, ['approve', 'reject'].includes(policy) ? count : 0);
      assert(ui.permissions.every(p => p.sessionId === sessionId));
      assert.equal(result.stopReason, 'end_turn');
      assert.equal(result.usage.totalTokens, 17 * requests.length);
      const messages = updates.filter(u => u.sessionUpdate === 'agent_message_chunk');
      assert.equal(messages.map(m => m.content.text).join('').trim(), stopped ? '' : 'ANSWER_MARK');
      const last = updates.filter(u => u.toolCallId === `gem-${count}`).at(-1);
      if (dispatched) assert.equal(last.rawOutput, 'RESULT_MARK');
      if (stopped) assert.match(last.rawOutput, /user denied/);
      if (hook) assert(updates.some(u => u.sessionUpdate === 'user_message_chunk' && u.content.text === 'STEER_MARK'));
    } else {
      assert.equal(result.status, 'SUCCESS');
      assert.equal(result.response.trim(), stopped ? '' : 'ANSWER_MARK');
      if (stopped) assert.equal(result.denied_actions[0].action, 'mcp');
      assert.equal(result.usage.total_tokens, 15 * requests.length);
      assert(ui.init.tools.includes('run_command'));
      if (dispatched) assert(updates.some(u => u.tool_info?.output === 'RESULT_MARK'));
    }
    if (options.reload) {
      script.push({ text: 'NEXT_MARK' });
      const next = await run({ acp, cwd, env, servers: [], load: sessionId, text: 'NEXT', decide });
      assert(next.replay.some(u => u.rawOutput === 'RESULT_MARK'));
      assert.equal(results(requests[2])[0].response.output, 'RESULT_MARK');
      assert.deepEqual(declarations(requests[2]), ['manage_task']);
      assert(!JSON.stringify(requests[2].systemInstruction).includes('SCHEMA_MARK'));
      script.push({ functionCall: { ...lookup, id: 'gem-2' } }, { text: 'LAST_MARK' });
      await run({ acp, cwd, env, servers, load: sessionId, append, text: 'LAST', decide });
      assert.deepEqual(declarations(requests[3]), names);
      assert.deepEqual(requests[3].systemInstruction, first.systemInstruction);
      assert.equal(results(requests[4])[1].response.output, 'RESULT_MARK');
      assert.equal(calls().length, 2);
    }
    console.log('PASS', name, names.join(','), 'permissions', decisions, 'calls', calls().length, 'model', requests.length);
  } finally {
    lab.close();
  }
}

const selected = process.argv.slice(2);
for (const name of selected.length ? selected : Object.keys(cases)) {
  console.log('===', name);
  await probe(name);
}
