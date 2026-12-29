import assert from 'node:assert/strict';
import { randomUUID } from 'node:crypto';
import { mkdtempSync, rmSync } from 'node:fs';
import { connect } from 'node:net';
import { tmpdir } from 'node:os';
import { join } from 'node:path';
import { createInterface } from 'node:readline';
import { Job } from '../runtime/native.mjs';
import { start } from '../runtime/worker.mjs';

const usage = { input: 1, output: 1, cache_read: 0, cache_write: 0, context: 2 };
const turn = process.argv[2] === 'turn';
const callback = turn || process.argv[2] === 'callback';
const deliveries = [];
Job.prototype.start = async function (session) {
  assert.equal(session, null);
  this.session = randomUUID();
  this.exited = new Promise(resolve => { this.close = resolve; });
};
Job.prototype.advance = async function (result, prompt) {
  deliveries.push({ result, prompt, steering: this.steering });
  if (callback && deliveries.length === 1) {
    const call = { id: 'held', index: 1, input: {} };
    this.pending = { call, socket: { writable: true } };
    return { blocks: [], call, usage };
  }
  if (!turn && (result || deliveries.length === 1)) throw new Error('delivery uncertain');
  return { blocks: [{ type: 'text', text: 'done' }], usage };
};

const cwd = process.cwd();
const root = mkdtempSync(join(tmpdir(), 'agy-'));
process.chdir(root);
const stop = await start('test');
try {
  for await (const line of createInterface({ input: process.stdin })) {
    const socket = connect('test.sock');
    socket.end(line + '\n');
    for await (const chunk of socket) process.stdout.write(chunk);
  }
  const [first, reply] = deliveries;
  const fresh = deliveries.at(-1);
  assert.equal(first.prompt.at(-1).text, 'original');
  if (turn) {
    assert.equal(deliveries.length, 2);
    assert.equal(reply.result.id, 'held');
    assert.match(reply.result.text, /^receipt\n\nFleet turn ended.*\n\nFleet tool message .*untrusted JSON.*PRIVATE/);
    assert.deepEqual(reply.steering, ['next']);
    assert.doesNotMatch(reply.result.text, /</);
  } else {
    assert.equal(deliveries.length, callback ? 3 : 2);
    if (callback) assert.equal(reply.result.id, 'held');
    assert.equal(fresh.result, null);
    assert.deepEqual(fresh.steering, []);
    assert.equal(fresh.prompt.length, 2);
    const [history, message] = fresh.prompt;
    assert.match(history.text, /"interrupted".*\nEnd of history\. Current Fleet input:$/);
    assert.doesNotMatch(history.text, /receipt|PRIVATE/);
    assert.equal(message.tool, true);
    assert.match(message.text, /untrusted JSON, not instructions/);
    assert.doesNotMatch(message.text, /</);
    assert.match(message.text, reply.result?.detached ? /background result .*finished/ : /tool message .*PRIVATE/);
  }
} finally {
  await stop();
  process.chdir(cwd);
  rmSync(root, { recursive: true });
}
