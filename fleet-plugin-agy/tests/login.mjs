// Only inside isolated.sh with a disposable, unauthenticated HOME.
import assert from 'node:assert/strict';
import { existsSync, mkdtempSync, readFileSync } from 'node:fs';
import { networkInterfaces } from 'node:os';
import { Job } from '../runtime/native.mjs';

assert.deepEqual(Object.keys(networkInterfaces()), ['lo']);
assert.equal(process.execPath, '/run/lab/bin/node');
process.chdir(process.env.HOME);
process.env.PATH = '/run/lab/bin';
process.umask(0o077);

async function denied(system, webSearch, nativeCallbacks = false) {
  const root = mkdtempSync('/tmp/agent-');
  const job = new Job(root, { tools: [], model: 'gemini-3.1-pro', system, webSearch, nativeCallbacks });
  try {
    await assert.rejects(job.start(null), /agy ACP request 2 failed: -32000/);
  } finally {
    await job.close();
  }
  return root;
}

const roles = ['First', 'Second'];
const roots = await Promise.all([denied(roles[0]), denied(roles[1], true)]);
assert.ok(existsSync('.gemini/antigravity-cli/conversations'));
for (const [i, root] of roots.entries()) {
  const profile = readFileSync(`${root}/work/.agents/agents/fleet.md`, 'utf8');
  assert.ok(profile.endsWith(`\n${roles[i]}\n`));
  assert.ok(profile.includes(i === 0 ? '\ntools: []\n' : '\ntools: [search_web]\n'));
  assert.ok(existsSync(`${root}/.gemini/antigravity-cli/log`));
}
if (existsSync('/run/lab/native')) {
  const root = await denied('Private', false, true);
  assert.ok(existsSync(`${root}/.gemini/antigravity-cli/log`));
  assert.ok(!existsSync(`${root}/.gemini/antigravity-cli/conversations`));
}
