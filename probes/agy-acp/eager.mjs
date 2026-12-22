import assert from 'node:assert/strict';
import { randomUUID } from 'node:crypto';
import { networkInterfaces } from 'node:os';
import { setTimeout as sleep } from 'node:timers/promises';
import { run } from './client.mjs';
import { listen, setup } from './fixture.mjs';
import { reply, tool } from './peer.mjs';

assert.equal(process.pid, 1, 'use run.sh');
assert.deepEqual(Object.keys(networkInterfaces()), ['lo']);

const chart = {
  name: 'get_chart-2', description: 'CHART_MARK',
  inputSchema: {
    type: 'object', additionalProperties: true,
    properties: {
      color: { type: 'string', enum: ['red', 'blue'] },
      geometry: { type: 'object', properties: { size: { type: 'integer', minimum: 1 } }, required: ['size'] },
    },
    required: ['geometry'],
  },
};
const collision = {
  ...tool,
  inputSchema: {
    type: 'object', properties: { n: { type: 'integer' }, toolSummary: { type: 'integer' } },
    required: ['n', 'toolSummary'],
  },
};
const png = {
  mimeType: 'image/png',
  data: 'iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAQAAAC1HAwCAAAAC0lEQVR42mNkYAAAAAYAAjCB0C8AAAAASUVORK5CYII=',
};
const cases = {
  pair: {},
  anonymous: { policy: 'allow' },
  image: { policy: 'allow' },
  error: { policy: 'allow' },
  reject: {},
  permit: { hook: 'allow' },
  deny: { policy: 'deny', hook: 'allow', error: /deny rule/ },
  block: { policy: 'allow', hook: 'block', error: /GUARD_MARK/ },
  broken: { policy: 'allow', hook: 'broken' },
  wrapperGuard: { policy: 'allow', hook: 'block', matcher: 'call_mcp_tool', error: /GUARD_MARK/ },
  opposite: { invalid: /unknown tool/ },
  type: {},
  collision: {},
  stdio: { transport: 'stdio', policy: 'allow' },
  global: { transport: 'global', policy: 'allow' },
};

function checkDeclarations(request, catalog, direct) {
  const declarations = request.tools.flatMap(t => t.functionDeclarations);
  const expected = direct ? catalog.map(t => 'mcp_fleet_' + t.name) : ['call_mcp_tool'];
  expected.push('list_resources', 'read_resource', 'manage_task');
  assert.deepEqual(declarations.map(f => f.name).sort(), expected.sort());
  const system = request.systemInstruction.parts.map(p => p.text).join('');
  assert.match(system, /ROLE_MARK/);
  assert.doesNotMatch(system, /lookup|get_chart|call_mcp_tool|SCHEMA_MARK|CHART_MARK/);
  if (!direct) {
    assert.doesNotMatch(JSON.stringify(declarations), /lookup|get_chart|SCHEMA_MARK|CHART_MARK/);
    const wrapper = declarations.find(f => f.name === 'call_mcp_tool');
    assert.deepEqual(wrapper.parametersJsonSchema.required, ['ServerName', 'ToolName', 'Arguments']);
    return;
  }
  for (const { name, description, inputSchema } of catalog) {
    const f = declarations.find(f => f.name === 'mcp_fleet_' + name);
    assert(f.description.endsWith(description));
    const { toolSummary } = f.parametersJsonSchema.properties;
    assert.equal(toolSummary.type, 'string');
    assert.deepEqual(f.parametersJsonSchema, {
      additionalProperties: false, ...inputSchema,
      properties: { ...inputSchema.properties, toolSummary },
      required: [...inputSchema.required, 'toolSummary'],
    });
  }
}

function responses(request) {
  return request.contents.flatMap(c => c.parts).filter(p => p.functionResponse).map(p => p.functionResponse);
}

function checkIdentity(update, call) {
  assert.equal(update.toolCallId, call.id);
  assert.equal(update.name, call.name);
  assert.deepEqual(update.rawInput, call.args);
}

function checkDispatch(message, sessionId, toolName, input, call) {
  const { params } = message;
  assert.equal(params.name, toolName);
  assert.deepEqual(params.arguments, input);
  assert.equal(params._meta['antigravity.google/conversation_id'], sessionId);
  assert.equal(params._meta['antigravity.google/root_conversation_id'], sessionId);
  assert(!JSON.stringify(message).includes(call.id));
}

function checkOutput(result, last, content, failed) {
  const marker = content.find(p => p.type === 'text')?.text;
  if (failed) {
    assert(result.response.error.includes(marker));
    assert.equal(last.rawOutput, marker);
    return;
  }
  assert.equal(result.response.output, last.rawOutput);
  if (marker) assert(last.rawOutput.startsWith(marker));
  if (content.some(p => p.type === 'image')) {
    assert.deepEqual(result.parts, [{ inlineData: png }]);
    assert.match(last.rawOutput, /Resource offloaded to file:.*\.png/);
    assert.deepEqual(last.content, [{ type: 'content', content: { type: 'text', text: last.rawOutput } }]);
  }
}

async function probe(mode, name, options) {
  const { transport = 'http', policy, hook = 'observe', matcher, invalid, error } = options;
  const eager = mode === 'eager';
  const direct = eager && transport !== 'global';
  const { cwd, env, servers, records } = setup({
    transport, inherit: transport === 'global', policy, hook, matcher, steer: false,
  });
  const catalog = transport !== 'http' ? [tool] : [name === 'collision' ? collision : tool, chart];
  const inputs = [{ n: 7 }];
  if (name === 'pair') inputs.push({ geometry: { size: 1 }, color: 'blue' });
  if (name === 'type') inputs[0].n = 'wrong';
  if (name === 'collision') inputs[0].toolSummary = 3;
  const proposeDirect = name === 'opposite' ? !direct : direct;
  const calls = inputs.map((input, i) => {
    const id = name === 'anonymous' ? undefined : `gem-${i + 1}`;
    const toolName = catalog[i].name;
    if (proposeDirect) {
      const args = name === 'missing' ? input : { ...input, toolSummary: 'Data lookup' };
      return { id, name: 'mcp_fleet_' + toolName, args };
    }
    return { id, name: 'call_mcp_tool', args: { ServerName: 'fleet', ToolName: toolName, Arguments: input } };
  });

  const results = [];
  const lab = await listen(message => {
    const { id, method } = message;
    if (method === 'tools/list') {
      console.log('catalog', JSON.stringify(catalog));
      return { jsonrpc: '2.0', id, result: { tools: catalog } };
    }
    if (method !== 'tools/call') return reply(message);
    const content = [];
    if (name !== 'image') content.push({ type: 'text', text: randomUUID() });
    if (name === 'image' || message.params.name === chart.name) content.push({ type: 'image', ...png });
    const result = { content, isError: name === 'error' };
    results.push(result);
    console.log('mcp.result', JSON.stringify({ id, result }));
    return { jsonrpc: '2.0', id, result };
  });
  const { script, requests } = lab;
  const wire = () => transport === 'http' ? lab.mcp : records('mcp');
  const dispatches = () => wire().filter(m => m.method === 'tools/call');
  const rejected = name === 'reject';
  const brokenSchema = direct && name === 'collision';
  const guarded = !invalid && !brokenSchema && (!matcher || matcher === calls[0].name);
  const dispatch = !brokenSchema && !rejected && !invalid && !error;
  let listings = 0;
  async function beforePrompt() {
    for (let i = 0; i < 200; i++) {
      const count = wire().filter(m => m.method === 'tools/list').length;
      if (count > listings) {
        listings = count;
        await sleep(100);
        return;
      }
      await sleep(10);
    }
    assert.fail('MCP discovery timed out');
  }

  let decisions = 0;
  function decide({ toolCall }) {
    assert.equal(dispatches().length, decisions);
    assert.deepEqual(records('hooks').at(-1).toolCall, calls[decisions]);
    checkIdentity(toolCall, calls[decisions++]);
    return rejected ? 'reject_once' : 'allow_once';
  }

  try {
    if (!brokenSchema) {
      for (const functionCall of calls) script.push({ functionCall });
      if (!rejected) script.push({ text: 'ANSWER_MARK' });
    }
    const client = { acp: true, cwd, env, servers, beforePrompt, decide };
    const ui = await run({ ...client, eager, text: 'START_MARK' });
    const { sessionId, updates, permissions } = ui;
    const hooks = records('hooks');
    for (const event of hooks) console.log('hook.log', JSON.stringify(event));
    for (const message of records('mcp')) console.log('stdio.log', JSON.stringify(message));
    assert.equal(script.length, 0);
    assert.equal(ui.result.stopReason, 'end_turn');
    assert.equal(hooks.length, guarded ? calls.length : 0);
    assert.equal(decisions, policy || invalid || brokenSchema ? 0 : calls.length);
    assert(permissions.every(p => p.sessionId === sessionId));
    assert.equal(dispatches().length, dispatch ? calls.length : 0);
    const summary = { hooks: hooks.length, decisions, calls: dispatches().length, requests: requests.length };
    if (brokenSchema) {
      assert.equal(requests.length, 0);
      assert.match(JSON.stringify(updates), /invalid parameter schema.*required.*equal/);
      return summary;
    }
    assert.match(requests[0].url, /\/gemini-3\.1-pro-preview:/);
    for (const request of requests) checkDeclarations(request, catalog, direct);
    assert.doesNotMatch(JSON.stringify(requests[0].contents), /inlineData|lookup|get_chart|SCHEMA_MARK|CHART_MARK/);
    for (const [i, proposal] of calls.entries()) {
      const id = proposal.id ?? hooks[i].toolCall.id;
      assert(id);
      const call = { ...proposal, id };
      const last = updates.filter(u => u.toolCallId === id).at(-1);
      checkIdentity(last, call);
      assert.equal(last.status, dispatch && name !== 'error' ? 'completed' : 'failed');
      if (guarded) {
        const event = hooks[i];
        assert.equal(event.hookEventName, 'PreToolUse');
        assert.equal(event.conversationId, sessionId);
        assert.equal(event.rootConversationId, sessionId);
        assert.equal(event.modelName, 'gemini-3.1-pro-low');
        assert.deepEqual(event.toolCall, call);
      }
      if (rejected) {
        assert.match(last.rawOutput, /user denied/);
        continue;
      }
      const followup = requests[i + 1];
      const history = followup.contents.flatMap(c => c.parts).filter(p => p.functionCall);
      assert.deepEqual(history.at(-1).functionCall, call);
      const result = responses(followup).at(-1);
      assert.equal(result.id, call.id);
      assert.equal(result.name, call.name);
      if (!dispatch) {
        assert.match(result.response.error, invalid ?? error);
        continue;
      }
      checkDispatch(dispatches()[i], sessionId, catalog[i].name, inputs[i], call);
      const content = transport === 'http' ? results[i].content : [{ type: 'text', text: 'RESULT_MARK' }];
      checkOutput(result, last, content, name === 'error');
    }
    if (name === 'image') {
      for (const reapply of [false, true]) {
        script.push({ text: 'NEXT_MARK' });
        const next = await run({ ...client, load: sessionId, eager: eager && reapply, text: 'NEXT' });
        assert(next.replay.some(u => u.toolCallId === calls[0].id && u.rawOutput?.includes('media_0.png')));
        assert.equal(script.length, 0);
        assert.equal(next.result.stopReason, 'end_turn');
        checkDeclarations(requests.at(-1), catalog, direct && reapply);
        assert.deepEqual(responses(requests.at(-1)), responses(requests[1]));
      }
      assert.equal(dispatches().length, 1);
      summary.requests = requests.length;
    }
    return summary;
  } finally {
    lab.close();
  }
}

const suite = {};
for (const mode of ['default', 'eager']) {
  for (const [name, options] of Object.entries(cases)) suite[`${mode}/${name}`] = options;
}
suite['eager/wrapperGuard'] = { policy: 'allow', hook: 'block', matcher: 'call_mcp_tool' };
suite['eager/type'] = { invalid: /want integer/ };
suite['eager/missing'] = { invalid: /missing property 'toolSummary'/ };

const selected = process.argv.slice(2);
for (const label of selected.length ? selected : Object.keys(suite)) {
  assert(Object.hasOwn(suite, label), `unknown case: ${label}`);
  console.log('===', label);
  const [mode, name] = label.split('/');
  const summary = await probe(mode, name, suite[label]);
  console.log('PASS', label, JSON.stringify(summary));
}
