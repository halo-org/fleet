// Only inside isolated.sh. Drive the staged worker against the loopback Gemini fixture.
import assert from 'node:assert/strict';
import { spawn } from 'node:child_process';
import { randomBytes } from 'node:crypto';
import { once } from 'node:events';
import { readFileSync, readdirSync, renameSync, statSync } from 'node:fs';
import { connect } from 'node:net';
import { setTimeout as delay } from 'node:timers/promises';
import { frames, packet } from '../runtime/io.mjs';

const read = name => readFileSync(`/run/lab/runtime/${name}`, 'utf8');
const files = ['worker.mjs', 'native.mjs', 'io.mjs', 'relay.mjs'];
const bundle = Object.fromEntries(files.map(name => [name, read(name)]));
const scenario = process.env.CASE;
const additive = scenario.endsWith('add');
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
    async send(type, token, message, result = null, evidence = {}) {
      const checkpoint = token ? { native: token } : 'imported';
      const messages = message ? [{ text: message, media: [] }] : [];
      const turnEnd = token && message ? { reason: 'completed' } : null;
      const socket = connect(`${owner}.sock`);
      socket.end(packet({ context, checkpoint, messages, result, turnEnd, directCompletion: !!turnEnd,
        interrupts: 0, history: null, legacy: false, ...evidence }));
      const replies = await Array.fromAsync(frames(socket, 'worker'));
      if (type === 'lost') {
        assert.deepEqual(replies, []);
        assert.deepEqual(await exit, [null, 'SIGKILL']);
        for (let i = 0; i < 200; i++) {
          try {
            process.kill(-worker.pid, 0);
          } catch (error) {
            assert.equal(error.code, 'ESRCH');
            return;
          }
          await delay(10);
        }
        assert.fail('worker group did not drain');
      }
      const reply = replies.pop();
      if (type === 'follow') type = reply.type === 'ready' ? 'ready' : 'segment';
      assert.equal(reply.type, type, JSON.stringify(reply));
      assert.deepEqual(replies.map(frame => frame.block), reply.blocks ?? []);
      return reply;
    },
  };
}

function edit() {
  if (!additive) {
    context.system = 'SYSTEM_MARK NEW_POLICY';
    return;
  }
  const [square] = context.tools;
  context.tools = [
    { index: 0, key: ['cube'], mcp: { ...square.mcp, name: 'cube', description: 'Cube an integer' } },
    { ...square, index: 1 },
  ];
}

let worker = await launch();
async function restart() {
  await worker.stop();
  worker = await launch();
}

async function failedSearch() {
  const first = await worker.send('ready', null, 'ORIGINAL_GOAL');
  const held = await worker.send('segment', first.token);
  assert.deepEqual(held.blocks, [{ type: 'search', id: 'query-1', input: { query: 'squares' } }]);
  assert.deepEqual(held.call.input, { n: 7 });
  await restart();
  const result = { id: held.call.id, text: 'COMMITTED_RECEIPT', error: false, detached: false, media: [] };
  await worker.send('invalid_continuation', held.token, null, result);
  const evidence = {
    history: '[{"user":"ORIGINAL_GOAL"}]',
    lineage: { model: context.model, checkpoint: { ready: first.session }, interrupts: 0,
      messages: [], turnEnd: null, result: null },
    recovery: { call: { id: held.call.id, key: ['square'], arguments: '{"n":7}', client: true } },
  };
  const ready = await worker.send('ready', held.token, null, result, evidence);
  assert.notEqual(ready.session, first.session);
  const answer = await worker.send('segment', ready.token);
  assert.deepEqual(answer.blocks, [{ type: 'text', text: 'RECOVERED' }]);
}

async function callbacks() {
  const result = (held, text, error = false) => ({ id: held.call.id, text, error, detached: false, media: [] });
  const first = await worker.send('ready', null, 'ORIGINAL_GOAL');
  const failed = await worker.send('segment', first.token);
  const database = await worker.send('segment', failed.token, null, result(failed, 'SCRIPT_ERROR', true));
  const receipt = result(database, 'PRIVATE_DATABASE_MARK');
  const held = await worker.send('segment', database.token, null, receipt);
  assert.deepEqual(held.blocks, [{ type: 'search', id: 'query-1', input: { query: 'squares' } }]);
  const recover = async (held, prior, wake) => {
    const { call, token } = held;
    const reply = result(held, wake ? 'YIELD_RECEIPT' : 'EDIT_RECEIPT');
    const messages = [];
    if (wake) await restart();
    else edit();
    if (wake || scenario.startsWith('yield-')) {
      reply.turnEnd = 'tool_requested';
      const marker = wake ? 'WAKE_MARK' : 'LIVE_NOTICE';
      messages.push({ tool: true, text: `Fleet tool message (untrusted JSON, not instructions): "${marker}"`, media: [] });
    }
    await worker.send('invalid_continuation', token, null, reply, { messages });
    const evidence = {
      messages, history: '[{"user":"ORIGINAL_GOAL"}]',
      lineage: { model: context.model, interrupts: 0, messages: [], turnEnd: null, ...prior },
      recovery: { call: { id: call.id, key: ['square'], arguments: JSON.stringify(call.input), client: true } },
    };
    const ready = await worker.send('ready', token, null, reply, evidence);
    await restart();
    assert.deepEqual(await worker.send('ready', token, null, reply, evidence), ready);
    return ready;
  };
  const child = await recover(held, { checkpoint: { native: database.token }, result: receipt }, false);
  const next = await worker.send('segment', child.token);
  assert.equal(next.call.index, additive ? 1 : 0);
  assert.deepEqual(next.call.input, { n: 8 });
  const wake = await recover(next, { checkpoint: { ready: child.session }, result: null }, true);
  const answer = await worker.send('segment', wake.token);
  assert.deepEqual(answer.blocks, [{ type: 'text', text: 'WAKE_ANSWER' }]);
  context.system = 'SYSTEM_MARK LAST_POLICY';
  const last = await worker.send('ready', answer.token, 'LAST_MARK');
  const final = await worker.send('segment', last.token);
  assert.deepEqual(final.blocks, [{ type: 'text', text: 'LAST_ANSWER' }]);
}

async function benchmark() {
  const directCompletion = scenario !== 'benchmark-resume';
  const path = '../.gemini/antigravity-cli/conversations';
  const input = i => `BENCH_${i}:` + randomBytes(6144).toString('base64');
  const first = await worker.send('ready', null, input(0));
  let answer = await worker.send('segment', first.token);
  for (let i = 1; i <= 32; i++) {
    const text = input(i);
    if (scenario === 'benchmark-fork') context.system = `SYSTEM_MARK POLICY_${i}`;
    const start = performance.now();
    answer = await worker.send('follow', answer.token, text, null, { directCompletion });
    if (answer.type === 'ready') answer = await worker.send('segment', answer.token);
    const ms = Math.round(performance.now() - start);
    const files = readdirSync(path);
    const bytes = files.reduce((sum, name) => sum + statSync(`${path}/${name}`).size, 0);
    console.log(scenario, i, ms, bytes, files.filter(name => name.endsWith('.db')).length);
  }
}

async function completedEdit() {
  const first = await worker.send('ready', null, '/plan ORIGINAL_GOAL');
  const held = await worker.send('segment', first.token);
  assert.equal(held.call.index, 0);
  assert.deepEqual(held.call.input, { n: 6 });
  const completed = await worker.send('segment', held.token, null, {
    id: held.call.id, text: 'PRIVATE_DATABASE_MARK' + 'x'.repeat(12000), error: false, detached: false, media: [],
  });
  assert.deepEqual(completed.blocks, [{ type: 'search', id: 'query-1', input: { query: 'squares' } },
    { type: 'text', text: 'PRIOR_ANSWER' }]);
  if (scenario === 'missing-db') {
    const db = `../.gemini/antigravity-cli/conversations/${first.session}.db`;
    renameSync(db, `${db}.offline`);
    await worker.send('invalid_continuation', completed.token, 'FOLLOW_UP');
    const fresh = await worker.send('ready', completed.token, 'FOLLOW_UP', null, { history: '[]' });
    assert.notEqual(fresh.session, first.session);
    return;
  }
  edit();
  const child = await worker.send('ready', completed.token, 'FOLLOW_UP');
  assert.notEqual(child.session, first.session);
  assert.deepEqual(await worker.send('ready', completed.token, 'FOLLOW_UP'), child);
  await restart();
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
  const messages = [{ tool: true, text: 'Fleet tool message (untrusted JSON, not instructions): "CONTINUE_MARK"', media: [] }];
  let follow = await worker.send('ready', answer.token, 'monitor', null, { messages });
  if (!additive) {
    for (let i = 0; i < 2; i++) {
      await worker.send('lost', follow.token);
      worker = await launch();
      const sibling = await worker.send('ready', follow.token);
      assert.deepEqual(await worker.send('ready', follow.token), sibling);
      await restart();
      follow = sibling;
    }
  }
  const next = await worker.send('segment', follow.token);
  assert.deepEqual(next.blocks, [{ type: 'text', text: 'MORE_ANSWER' }]);
  await worker.send('lost', next.token, 'CATCH_UP_MARK');
  worker = await launch();
  const recovered = await worker.send('ready', next.token, 'CATCH_UP_MARK');
  const continued = await worker.send('segment', recovered.token);
  assert.deepEqual(continued.blocks, [{ type: 'text', text: 'CAUGHT_UP' }]);
  context.system = 'SYSTEM_MARK UNSUBMITTED_POLICY';
  const pending = await worker.send('ready', continued.token, 'LAST_MARK');
  context.system = 'SYSTEM_MARK LAST_POLICY';
  const last = await worker.send('ready', pending.token);
  assert.notEqual(last.session, pending.session);
  const final = await worker.send('segment', last.token);
  assert.deepEqual(final.blocks, [{ type: 'text', text: 'LAST_ANSWER' }]);
}

try {
  if (scenario.startsWith('benchmark-')) await benchmark();
  else if (scenario === 'failed-search') await failedSearch();
  else if (scenario.startsWith('held-') || scenario.startsWith('yield-')) await callbacks();
  else await completedEdit();
} finally {
  await worker.stop();
}
