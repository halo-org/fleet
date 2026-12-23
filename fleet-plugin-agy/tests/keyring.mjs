// Only inside isolated.sh. Refuse all connections without reading any data.
import assert from 'node:assert/strict';
import { once } from 'node:events';
import { mkdirSync, mkdtempSync, renameSync, symlinkSync } from 'node:fs';
import { createServer } from 'node:net';
import { networkInterfaces } from 'node:os';
import { Job } from '../runtime/native.mjs';

assert.deepEqual(Object.keys(networkInterfaces()), ['lo']);
assert.equal(process.execPath, '/run/lab/bin/node');
process.chdir(process.env.HOME);
process.env.PATH = '/run/lab/bin';
process.umask(0o077);

async function denied(reason) {
  const home = mkdtempSync('/tmp/agent-');
  const job = new Job(home, { tools: [], model: 'gemini-3.1-pro', system: 'Test' });
  try {
    await assert.rejects(job.start(null), reason);
  } finally {
    await job.close();
  }
}

const path = '/run/fleet-agy/bus';
mkdirSync('/run/fleet-agy');
let connections = 0;
const bus = createServer(socket => {
  connections++;
  socket.destroy();
});
bus.listen(path);
await once(bus, 'listening');
try {
  const unauthenticated = /agy ACP request 2 failed: -32000/;
  delete process.env.FLEET_AGY_KEYRING;
  process.env.DBUS_SESSION_BUS_ADDRESS = `unix:path=${path}`;
  await denied(unauthenticated);
  assert.equal(connections, 0);

  delete process.env.DBUS_SESSION_BUS_ADDRESS;
  process.env.FLEET_AGY_KEYRING = '1';
  renameSync(path, `${path}.real`);
  symlinkSync(`${path}.real`, path);
  await denied(/expected private agy keyring bus/);
  assert.equal(connections, 0);

  renameSync(`${path}.real`, path);
  await denied(unauthenticated);
  assert.ok(connections > 0);
} finally {
  bus.close();
}
