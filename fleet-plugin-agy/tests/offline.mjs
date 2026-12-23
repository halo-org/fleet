// Test workspace only. Select the loopback Gemini fixture at subprocess launch.
import assert from 'node:assert/strict';
import childProcess from 'node:child_process';
import { appendFileSync, existsSync, readFileSync, unlinkSync, writeFileSync } from 'node:fs';
import { createHash } from 'node:crypto';
import { syncBuiltinESMExports } from 'node:module';
import { networkInterfaces } from 'node:os';

assert.deepEqual(Object.keys(networkInterfaces()), ['lo']);
assert.equal(process.env.PATH, '/run/lab/bin');
assert.equal(process.execPath, '/run/lab/bin/node');
const spawn = childProcess.spawn;
childProcess.spawn = (cli, args, options) => {
  assert.equal(cli, '/run/lab/bin/agy');
  assert.deepEqual(args, ['acp', '--disable-telemetry', '--include-default-customizations=false', '--agent', 'fleet']);
  assert.deepEqual(Object.keys(options.env).sort(), [
    'AGY_CLI_DISABLE_AUTO_UPDATE', 'AGY_CLI_MODEL_API_MAX_RETRIES', 'FLEET_AGY_HOOK', 'HOME', 'PATH',
  ]);
  assert.match(options.env.HOME, /^\/tmp\/[^/]+\/private\/[0-9a-f]{64}$/);
  assert.equal(options.cwd, options.env.HOME + '/work');
  assert.equal(options.env.AGY_CLI_DISABLE_AUTO_UPDATE, 'true');
  assert.match(options.env.PATH, /\/fleet-agy-[0-9a-f]{64}$/);
  if (existsSync('../fail-launch')) {
    unlinkSync('../fail-launch');
    throw new Error('launch failure');
  }
  const path = options.env.HOME + '/.gemini/antigravity-cli/settings.json';
  writeFileSync(path, JSON.stringify({ ...JSON.parse(readFileSync(path)), modelProvider: 'gemini' }));
  options.env.GEMINI_API_KEY = 'offline_dummy';
  options.env.GOOGLE_GEMINI_BASE_URL = 'http://127.0.0.1:39192';
  writeFileSync('../owner', String(process.pid));
  const child = spawn(cli, args, options);
  const write = child.stdin.write.bind(child.stdin);
  child.stdin.write = (line, ...args) => {
    const { method, params } = JSON.parse(line);
    if (method === 'session/new' || method === 'session/resume') {
      assert.deepEqual(params._meta.antigravity.eagerMcpServers, ['fleet']);
      assert.deepEqual(params.mcpServers.map(s => s.name), ['fleet']);
    }
    if (method === 'session/prompt') {
      const media = params.prompt.slice(1);
      const hashes = media.map(block => {
        if (block.type === 'resource') {
          assert.match(block.resource.uri, /^fleet:\/\/blob\/\d+$/);
          assert.equal(block.resource.mimeType, 'video/mp4');
        } else {
          assert.equal(block.type, block.mimeType.split('/')[0]);
        }
        return createHash('sha256').update(block.data ?? block.resource.blob, 'base64').digest('hex');
      });
      appendFileSync('../prompts', JSON.stringify([params.sessionId, hashes]) + '\n');
    }
    return write(line, ...args);
  };
  writeFileSync('../child', String(child.pid));
  return child;
};
syncBuiltinESMExports();
