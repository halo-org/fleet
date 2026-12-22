// Test workspace only. Select the loopback Gemini fixture at subprocess launch.
import assert from 'node:assert/strict';
import childProcess from 'node:child_process';
import { existsSync, unlinkSync, writeFileSync } from 'node:fs';
import { syncBuiltinESMExports } from 'node:module';
import { networkInterfaces } from 'node:os';

assert.deepEqual(Object.keys(networkInterfaces()), ['lo']);
assert.equal(process.env.PATH, '/run/lab/bin');
assert.equal(process.execPath, '/run/lab/bin/node');
const spawn = childProcess.spawn;
childProcess.spawn = (cli, args, options) => {
  assert.equal(cli, '/run/lab/bin/agy');
  assert.equal(args[0], '--no-server');
  assert.equal(options.env.AGY_CLI_DISABLE_AUTO_UPDATE, 'true');
  assert.match(options.env.PATH, /\/fleet-agy-[0-9a-f]{64}$/);
  if (existsSync('../fail-launch')) {
    unlinkSync('../fail-launch');
    throw new Error('launch failure');
  }
  const index = args.indexOf('--settings') + 1;
  args[index] = JSON.stringify({ ...JSON.parse(args[index]), modelProvider: 'gemini' });
  options.env.GEMINI_API_KEY = 'offline_dummy';
  options.env.GOOGLE_GEMINI_BASE_URL = 'http://127.0.0.1:39192';
  writeFileSync('../owner', String(process.pid));
  const child = spawn(cli, args, options);
  writeFileSync('../child', String(child.pid));
  return child;
};
syncBuiltinESMExports();
