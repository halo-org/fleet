// UI side. No access to inference, MCP traffic, hooks or native storage.
import assert from 'node:assert/strict';
import { spawn } from 'node:child_process';
import { once } from 'node:events';
import { createInterface } from 'node:readline';

export async function run({ acp, cwd, env, ...options }) {
  const args = acp
    ? ['acp', '--disable-telemetry', '--include-default-customizations=false']
    : ['--no-server', '--disable-slash-commands', '--input-format', 'stream-json',
       '--output-format', 'stream-json', '-p', ''];
  const child = spawn('/probe/antigravity', [...args, '--agent', 'fleet'], {
    cwd, env, stdio: ['pipe', 'pipe', 'inherit'],
  });
  const exit = once(child, 'exit');
  const lines = createInterface({ input: child.stdout })[Symbol.asyncIterator]();
  const timer = setTimeout(() => child.kill('SIGKILL'), 15000);

  function send(message) {
    console.log('client', JSON.stringify(message));
    child.stdin.write(JSON.stringify(message) + '\n');
  }

  async function read() {
    const { value, done } = await lines.next();
    assert(!done, 'unexpected agy EOF');
    console.log(acp ? 'acp' : 'print', value);
    return JSON.parse(value);
  }

  try {
    const result = acp ? await session(send, read, cwd, options) : await print(send, read, options);
    child.stdin.end();
    for await (const line of lines) {
      console.log('trailing', line);
      const message = JSON.parse(line);
      assert(acp && message.method === 'session/update' && !('id' in message));
    }
    assert.deepEqual(await exit, [0, null]);
    return result;
  } finally {
    clearTimeout(timer);
    child.kill('SIGKILL');
  }
}

async function session(send, read, cwd, { servers, load, append, eager, configure, beforePrompt, decide, text }) {
  let id = 0;
  const updates = [];
  const permissions = [];
  async function rpc(method, params) {
    send({ jsonrpc: '2.0', id: ++id, method, params });
    for (;;) {
      const message = await read();
      if (message.method === 'session/update') {
        assert(!('id' in message));
        updates.push(message.params.update);
      } else if (message.method === 'session/request_permission') {
        permissions.push(message.params);
        const kind = decide(message.params);
        const option = message.params.options.find(o => o.kind === kind);
        assert(option);
        const outcome = { outcome: 'selected', optionId: option.optionId };
        send({ jsonrpc: '2.0', id: message.id, result: { outcome } });
      } else {
        assert(!message.method, `unexpected callback: ${message.method}`);
        assert.equal(message.id, id);
        assert(!message.error, JSON.stringify(message.error));
        return message.result;
      }
    }
  }

  const init = await rpc('initialize', { protocolVersion: 1, clientCapabilities: {} });
  assert.equal(init.agentInfo.version, '1.6.1');
  const setup = { cwd, mcpServers: servers };
  const antigravity = {};
  if (eager) antigravity.eagerMcpServers = ['fleet'];
  if (append) antigravity.systemPrompt = { append };
  if (eager || append) setup._meta = { antigravity };
  const info = load ? await rpc('session/load', { ...setup, sessionId: load })
                    : await rpc('session/new', setup);
  const { sessionId } = info;
  assert(sessionId && (!load || load === sessionId));
  if (configure) {
    await rpc('session/set_config_option', { sessionId, configId: 'model', value: 'gemini-3.8-flash' });
    await rpc('session/set_mode', { sessionId, modeId: 'plan' });
  }
  if (beforePrompt) await beforePrompt();
  const replay = updates.splice(0);
  const result = await rpc('session/prompt', { sessionId, prompt: [{ type: 'text', text }] });
  return { sessionId, init, info, replay, updates, permissions, result };
}

async function print(send, read, { text }) {
  const init = await read();
  assert.equal(init.event, 'init');
  const updates = [];
  send({ event: 'user', message: { role: 'user', content: text } });
  for (;;) {
    const message = await read();
    if (message.event === 'result') {
      return { sessionId: init.conversation_id, init: init.init, updates, result: message.result };
    }
    assert.equal(message.event, 'step_update');
    updates.push(message.step_update);
  }
}
