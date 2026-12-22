import assert from 'node:assert/strict';
import { spawn } from 'node:child_process';
import { randomUUID } from 'node:crypto';
import { test } from 'node:test';
import { packet } from '../runtime/io.mjs';
import { Job } from '../runtime/native.mjs';

test('a rejected step cannot block teardown behind unread stdout', { timeout: 5000 }, async () => {
  const session = randomUUID();
  const init = packet({ event: 'init', conversation_id: session });
  const step = packet({ event: 'step_update', step_update: { conversation_id: session, step_type: 'invalid' } });
  const job = new Job('.', { tools: [] });
  const child = spawn(process.execPath, ['-e', `
    process.stdout.write(${JSON.stringify(init)});
    process.stdin.once('data', () => process.stdout.write(${JSON.stringify(step)}.repeat(20000)));
  `]);
  try {
    await job.initialize(child, null);
    await assert.rejects(job.advance(null, ['start']), /unexpected agy step/);
  } finally {
    await job.close();
  }
  assert.equal(child.stdout.destroyed, true);
});
