// Only inside isolated.sh. Drive the staged worker against the loopback Gemini fixture.
import assert from 'node:assert/strict';
import { spawn } from 'node:child_process';
import { once } from 'node:events';
import { readFileSync } from 'node:fs';
import { connect } from 'node:net';
import { frames, packet } from '../runtime/io.mjs';

const read = name => readFileSync(`/run/lab/runtime/${name}`, 'utf8');
const files = ['worker.mjs', 'native.mjs', 'io.mjs', 'relay.mjs'];
const bundle = Object.fromEntries(files.map(name => [name, read(name)]));
const additive = process.env.CASE === 'add';
const context = {
  agent: 'test', provider: 'probe', model: 'gemini-4-neon', thoughtLevel: 'xhigh',
  nativeCallbacks: true, webSearch: true, role: '{}', system: 'SYSTEM_MARK OLD_POLICY',
  tools: [{ index: 0, key: ['square'], mcp: { name: 'square', description: 'Square an integer',
    inputSchema: { type: 'object', properties: { n: { type: 'integer' } }, required: ['n'] } } }],
};

async function launch() {
  const worker = spawn(process.execPath, ['--import', '/run/lab/offline.mjs', '--input-type=module', '-e',
    read('bootstrap.mjs'), read('lock.py')], { detached: true, stdio: ['pipe', 'pipe', 'inherit'] });
  worker.stdin.write(packet(bundle));
  const exit = once(worker, 'exit');
  const [owner] = await Promise.race([once(worker.stdout, 'data'), exit]);
  assert.match(String(owner), /^[0-9a-f]{32}$/);
  return {
    async stop() {
      worker.stdin.end();
      assert.deepEqual(await exit, [0, null]);
    },
    async send(type, token, message, result = null) {
      const checkpoint = token ? { native: token } : 'imported';
      const messages = message ? [{ text: message, media: [] }] : [];
      const turnEnd = token && message ? { reason: 'completed' } : null;
      const socket = connect(`${owner}.sock`);
      socket.end(packet({ context, checkpoint, messages, result, turnEnd, directCompletion: !!turnEnd,
        interrupts: 0, history: null, legacy: false }));
      const replies = await Array.fromAsync(frames(socket, 'worker'));
      const reply = replies.pop();
      assert.equal(reply.type, type, JSON.stringify(reply));
      assert.deepEqual(replies.map(frame => frame.block), reply.blocks ?? []);
      return reply;
    },
  };
}

let worker = await launch();
try {
  const first = await worker.send('ready', null, '/plan ORIGINAL_GOAL');
  const held = await worker.send('segment', first.token);
  assert.equal(held.call.index, 0);
  assert.deepEqual(held.call.input, { n: 6 });
  const completed = await worker.send('segment', held.token, null, {
    id: held.call.id, text: 'PRIVATE_DATABASE_MARK' + 'x'.repeat(12000), error: false, detached: false, media: [],
  });
  assert.deepEqual(completed.blocks, [{ type: 'search', id: 'query-1', input: { query: 'squares' } },
    { type: 'text', text: 'PRIOR_ANSWER' }]);
  if (additive) {
    const [square] = context.tools;
    context.tools = [
      { index: 0, key: ['cube'], mcp: { ...square.mcp, name: 'cube', description: 'Cube an integer' } },
      { ...square, index: 1 },
    ];
  } else context.system = 'SYSTEM_MARK NEW_POLICY';
  const child = await worker.send('ready', completed.token, 'FOLLOW_UP');
  assert.notEqual(child.session, first.session);
  assert.deepEqual(await worker.send('ready', completed.token, 'FOLLOW_UP'), child);
  await worker.stop();
  worker = await launch();
  let answer = await worker.send('segment', child.token);
  if (additive) {
    const ids = new Set([held.call.id]);
    for (const [index, n, text] of [[0, 3, 'CUBE_RESULT_27'], [1, 8, 'SQUARE_RESULT_64']]) {
      assert.deepEqual(answer.blocks, []);
      assert.equal(answer.call.index, index);
      assert.deepEqual(answer.call.input, { n });
      assert.ok(!ids.has(answer.call.id));
      ids.add(answer.call.id);
      answer = await worker.send('segment', answer.token, null, {
        id: answer.call.id, text, error: false, detached: false, media: [],
      });
    }
  }
  assert.ok(!answer.call);
  assert.deepEqual(answer.blocks, [{ type: 'text', text: 'NEW_ANSWER' }]);
  const next = await worker.send('segment', answer.token, 'CONTINUE_MARK');
  assert.deepEqual(next.blocks, [{ type: 'text', text: 'MORE_ANSWER' }]);
  context.system = 'SYSTEM_MARK UNSUBMITTED_POLICY';
  const pending = await worker.send('ready', next.token, 'LAST_MARK');
  context.system = 'SYSTEM_MARK LAST_POLICY';
  const last = await worker.send('ready', pending.token);
  assert.notEqual(last.session, pending.session);
  const final = await worker.send('segment', last.token);
  assert.deepEqual(final.blocks, [{ type: 'text', text: 'LAST_ANSWER' }]);
} finally {
  await worker.stop();
}
