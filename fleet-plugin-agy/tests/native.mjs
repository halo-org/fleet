import assert from 'node:assert/strict';
import { spawn } from 'node:child_process';
import { randomUUID } from 'node:crypto';
import { test } from 'node:test';
import { Job } from '../runtime/native.mjs';

test('a rejected update cannot block teardown behind unread stdout', { timeout: 5000 }, async () => {
  const sessionId = randomUUID();
  const job = new Job('.', { tools: [] });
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
      const result = { sessionId, agentInfo: { version: '1.6.1' }, agentCapabilities: {}, protocolVersion: 1 };
      console.log(JSON.stringify({ jsonrpc: '2.0', id, result }));
    }
  `]);
  try {
    await job.initialize(child, null);
    await assert.rejects(job.advance(null, [{ text: 'start', images: [] }]), /unexpected agy update/);
  } finally {
    await job.close();
  }
  assert.equal(child.stdout.destroyed, true);
});
