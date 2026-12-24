import assert from 'node:assert/strict';
import { createHash, randomUUID } from 'node:crypto';
import { mkdirSync, mkdtempSync, readFileSync, renameSync, rmSync, writeFileSync } from 'node:fs';
import { connect } from 'node:net';
import { tmpdir } from 'node:os';
import { join } from 'node:path';
import { after, test } from 'node:test';
import { Job, ResumeRejected } from '../runtime/native.mjs';
import { start } from '../runtime/worker.mjs';

const cwd = process.cwd();
const root = mkdtempSync(join(tmpdir(), 'agy-'));
process.chdir(root);
const stop = await start('test');
after(async () => {
  await stop();
  process.chdir(cwd);
  rmSync(root, { recursive: true });
});

const completed = { reason: 'completed' };
const message = text => ({ text, media: [] });

function client(t) {
  const agent = randomUUID();
  const key = createHash('sha256').update(`["test", "${agent}"]`).digest('hex');
  const prompts = [];
  t.mock.method(Job.prototype, 'start', async function (session) {
    this.session = session ?? randomUUID();
    this.exited = new Promise(resolve => { this.close = resolve; });
  });
  t.mock.method(Job.prototype, 'advance', async (result, prompt) => {
    assert.equal(result, null);
    prompts.push(prompt.map(m => m.text).join('\n\n'));
    return { blocks: [] };
  });
  const send = async delta => {
    const socket = connect('test.sock');
    socket.end(JSON.stringify({ context: { provider: 'test', agent, tools: [] },
      messages: [], result: null, turnEnd: null, history: null, legacy: false, ...delta }) + '\n');
    let reply = '';
    for await (const chunk of socket) reply += chunk;
    return JSON.parse(reply);
  };
  return { key, send, prompts };
}

test('legacy compaction without a journal or visible history preserves the new request once', async t => {
  const { key, send, prompts } = client(t);
  mkdirSync(key);
  const delta = { turnEnd: completed, messages: [message('current')] };
  const first = await send({ ...delta, checkpoint: { native: 'old' }, legacy: true });
  assert.equal(first.type, 'invalid_compaction');
  const rebuilt = { ...delta, checkpoint: 'rebuild', history: '[]' };
  const divergent = await send({ ...rebuilt, messages: [message('other')] });
  assert.equal(divergent.type, 'stall');
  const ready = await send(rebuilt);
  assert.equal(ready.type, 'ready');
  assert.deepEqual(await send(rebuilt), ready);
  const next = { checkpoint: { native: ready.token } };
  const answer = await send(next);
  assert.equal(answer.type, 'segment');
  assert.deepEqual(await send(next), answer);
  assert.equal(prompts.length, 1);
  assert.match(prompts[0], /^Fleet context reset\.[^\n]+\n\ncurrent$/);
});

test('shrink older context, then the newest excerpt, never the current message', async t => {
  const { send, prompts } = client(t);
  const history = JSON.stringify([{ user: 'old'.repeat(1000) }, { assistant: 'recent'.repeat(600) }]);
  const current = 'x'.repeat(127 * 1024);
  const ready = await send({ checkpoint: 'imported', history, turnEnd: completed, messages: [message(current)] });
  await send({ checkpoint: { native: ready.token } });
  assert.ok(Buffer.byteLength(prompts[0]) <= 128 * 1024);
  assert.match(prompts[0], /"assistant":"recent.*…"/);
  assert.ok(!prompts[0].includes('old'));
  assert.ok(prompts[0].endsWith('\n\n' + current));
});

test('an unverified active checkpoint asks for new input without replaying the old prompt', async t => {
  const { send, prompts } = client(t);
  const active = { checkpoint: { native: 'old' }, messages: [message('uncertain')] };
  const reset = await send(active);
  assert.equal(reset.type, 'reset');
  assert.deepEqual(await send(active), reset);
  const current = 'y'.repeat(128 * 1024);
  const ready = await send({ checkpoint: { native: reset.token }, turnEnd: completed,
    history: '[{"user":"prior"}]', messages: [message(current)] });
  await send({ checkpoint: { native: ready.token } });
  assert.equal(prompts.length, 1);
  assert.ok(prompts[0].startsWith('Fleet context reset.'));
  assert.ok(prompts[0].endsWith('\n\n' + current));
  assert.doesNotMatch(prompts[0], /uncertain|"prior"/);
});

async function complete(send) {
  const ready = await send({ checkpoint: 'imported', messages: [message('first')] });
  const answer = await send({ checkpoint: { native: ready.token } });
  assert.equal(answer.type, 'segment');
  return answer.token;
}

test('delivery failure is a durable reset; only the next prompt starts a new session', async t => {
  const { send, prompts } = client(t);
  const token = await complete(send);
  Job.prototype.advance.mock.mockImplementationOnce(async (result, prompt) => {
    prompts.push(prompt[0].text);
    throw new Error('PRIVATE');
  });
  const failed = { checkpoint: { native: token }, turnEnd: completed, messages: [message('second')] };
  const reset = await send(failed);
  assert.equal(reset.type, 'reset');
  assert.equal(reset.reason, 'agy delivery uncertain');
  assert.deepEqual(await send(failed), reset);
  const next = { checkpoint: { native: reset.token }, turnEnd: completed, messages: [message('third')] };
  assert.equal((await send(next)).type, 'invalid_continuation');
  const ready = await send({ ...next, history: '[{"user":"second"},{"assistant":"stopped"}]' });
  assert.equal(ready.recovered, true);
  const answer = await send({ checkpoint: { native: ready.token } });
  assert.equal(answer.type, 'segment');
  assert.equal(prompts.length, 3);
  assert.deepEqual(prompts.slice(0, 2), ['first', 'second']);
  assert.match(prompts[2], /^Lossy Fleet conversation history .*\n.*"second".*\nEnd of history. Current user request:\n\nthird$/);
});

test('a lost callback cannot yield the same tool again or accept a different result', async t => {
  const { send, key } = client(t);
  const ready = await send({ checkpoint: 'imported', messages: [message('first')] });
  const request = { checkpoint: { native: ready.token } };
  const call = { id: 'held', index: 0, input: { n: 2 } };
  const socket = { writable: true };
  Job.prototype.advance.mock.mockImplementationOnce(async function () {
    this.pending = { call, socket };
    this.child = { exitCode: null, signalCode: null };
    return { blocks: [], call };
  });
  const response = await send(request);
  assert.equal(response.call.id, 'held');
  const path = `${key}.json`;
  const saved = readFileSync(path);
  const journal = JSON.parse(saved);
  journal.response.call.input.n = 3;
  writeFileSync(path, JSON.stringify(journal));
  assert.equal((await send(request)).type, 'stall');
  assert.deepEqual(JSON.parse(readFileSync(path)), journal);
  writeFileSync(path, saved);
  assert.deepEqual(await send(request), response);
  socket.writable = false;
  const wrong = await send({ checkpoint: { native: response.token }, result: { id: 'other' } });
  assert.equal(wrong.type, 'stall');
  const reset = await send(request);
  assert.equal(reset.type, 'reset');
  assert.equal(reset.reason, 'lost agy callback');
  assert.deepEqual(await send(request), reset);
  assert.equal(Job.prototype.advance.mock.callCount(), 1);
});

test('malformed cold callbacks cannot authorize a reset', async t => {
  const { send, key } = client(t);
  const path = `${key}.json`;
  const checkpoint = { native: 'agy:previous' };
  for (const [session, id] of [['invalid', 'held'], [randomUUID(), undefined]]) {
    const call = { id, index: 0, input: {} };
    const journal = JSON.stringify({ session, response: { type: 'segment', token: checkpoint.native, call } });
    writeFileSync(path, journal);
    const reply = await send({ checkpoint, result: id ? { id } : null });
    assert.equal(reply.type, 'stall');
    assert.equal(readFileSync(path, 'utf8'), journal);
  }
});

test('an existing in-flight journal resets only the exact interrupted request', async t => {
  const { key, send, prompts } = client(t);
  const ready = await send({ checkpoint: 'imported', messages: [message('uncertain')] });
  const request = { checkpoint: { native: ready.token } };
  let pending;
  Job.prototype.advance.mock.mockImplementationOnce(async () => {
    pending = readFileSync(`${key}.json`);
    throw new Error('lost after delivery');
  });
  await send(request);
  writeFileSync(`${key}.json`, pending);
  writeFileSync(`${key}.delivery`, 'pending');
  assert.equal((await send({ checkpoint: { native: 'stale' } })).type, 'stall');
  assert.deepEqual(readFileSync(`${key}.json`), pending);
  const reset = await send(request);
  assert.equal(reset.type, 'reset');
  assert.match(reset.reason, /interrupted agy generation/);
  assert.deepEqual(await send(request), reset);
  assert.deepEqual(prompts, []);
});

test('losing the journal after delivery cannot authorize a repeat of a follow-up', async t => {
  const { key, send, prompts } = client(t);
  const token = await complete(send);
  Job.prototype.advance.mock.mockImplementation(async (result, prompt) => {
    prompts.push(prompt[0].text);
    throw new Error('lost after delivery');
  });
  const next = { checkpoint: { native: token }, turnEnd: completed, messages: [message('second')] };
  assert.equal((await send(next)).type, 'reset');
  renameSync(`${key}.json`, 'saved-journal');
  assert.equal((await send(next)).type, 'stall');
  assert.deepEqual(prompts, ['first', 'second']);
});

test('repeated loss of an unsubmitted replacement ends the turn rather than yielding forever', async t => {
  const { send, prompts } = client(t);
  Job.prototype.start.mock.mockImplementation(async function (session) {
    this.exited = Promise.resolve();
    if (session) throw new ResumeRejected();
    this.session = randomUUID();
  });
  const ready = await send({ checkpoint: 'imported', messages: [message('new')] });
  const replacement = await send({ checkpoint: { native: ready.token } });
  assert.equal(replacement.type, 'ready');
  const reset = await send({ checkpoint: { native: replacement.token } });
  assert.equal(reset.type, 'reset');
  assert.deepEqual(prompts, []);
});

test('returning after a foreign interruption checks the earlier completed agy checkpoint', async t => {
  const { send, prompts } = client(t);
  const token = await complete(send);
  const next = { turnEnd: { reason: 'interrupted', call: null }, messages: [message('new')], history: '[]' };
  assert.equal((await send({ ...next, checkpoint: 'earlier_summary' })).type, 'invalid_compaction');
  const ready = await send({ ...next, checkpoint: { earlier: token } });
  assert.equal(ready.type, 'ready');
  assert.equal(ready.recovered, true);
  assert.deepEqual(prompts, ['first']);
});

test('an unfinished foreign task does not make its input a new agy request', async t => {
  const { send, prompts } = client(t);
  const token = await complete(send);
  const reset = await send({ checkpoint: { earlier: token }, history: '[{"user":"old"}]' });
  assert.equal(reset.type, 'reset');
  assert.deepEqual(prompts, ['first']);
});

test('missing callbacks and uncertain delivery never authorize a new session', async t => {
  const { key, send, prompts } = client(t);
  const checkpoint = { native: 'old' };
  const result = await send({ checkpoint, result: { id: 'held' } });
  assert.equal(result.type, 'stall');
  const interrupted = await send({ checkpoint, turnEnd: { reason: 'interrupted', call: 'held' }, messages: [message('next')] });
  assert.equal(interrupted.type, 'stall');
  const journal = JSON.stringify({ session: 'uncertain', request: 'pending' });
  writeFileSync(`${key}.json`, journal);
  const retry = await send({ checkpoint, turnEnd: completed, messages: [message('next')] });
  assert.equal(retry.type, 'stall');
  assert.equal(readFileSync(`${key}.json`, 'utf8'), journal);
  assert.deepEqual(prompts, []);
});
