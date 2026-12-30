// Test workspace only. Select the loopback Gemini fixture at subprocess launch.
import assert from 'node:assert/strict';
import childProcess from 'node:child_process';
import { appendFileSync, existsSync, readFileSync, unlinkSync, writeFileSync } from 'node:fs';
import { createHash } from 'node:crypto';
import { syncBuiltinESMExports } from 'node:module';
import { networkInterfaces } from 'node:os';
import { isAbsolute, join, resolve } from 'node:path';

assert.deepEqual(Object.keys(networkInterfaces()), ['lo']);
assert.equal(process.env.PATH, '/run/lab/bin');
assert.equal(process.execPath, '/run/lab/bin/node');
const spawn = childProcess.spawn;
childProcess.spawn = (cli, args, options) => {
  assert.equal(cli, '/run/lab/bin/agy');
  const native = !!process.env.NATIVE_CALLBACKS;
  const root = resolve(options.cwd, native ? '../..' : '..');
  const config = join(root, '.gemini/antigravity-cli');
  assert.equal(options.env.HOME, process.env.HOME);
  const flags = [];
  if (native) {
    const gemini = resolve(options.cwd, '../.gemini');
    assert.equal(resolve(gemini, args[8]), resolve(process.env.HOME, '.gemini/antigravity-cli'));
    flags.push('--gemini-dir', gemini, '--app-data-dir', args[8]);
    const file = join(gemini, 'config/mcp_config.json');
    const mcp = JSON.parse(readFileSync(file));
    const names = process.env.CASE.endsWith('add') && existsSync('../prompts') ? ['cube', 'square'] : ['square'];
    const { permissions } = JSON.parse(readFileSync(join(config, 'settings.json')));
    assert.deepEqual(permissions.allow, names.map(name => `mcp(fleet/${name})`));
    assert.deepEqual(mcp.mcpServers, { fleet: {
      command: process.execPath, args: [join(options.env.PATH, 'relay.mjs'), options.env.FLEET_AGY_HOOK],
      timeoutSeconds: 3600, tools: Object.fromEntries(names.map(name => [name, { eager: true, background: 'off' }])),
    } });
    if (process.env.CANCEL) {
      mcp.mcpServers.fleet.timeoutSeconds = 2;
      writeFileSync(file, JSON.stringify(mcp));
    }
  }
  assert.deepEqual(args.slice(0, -1), [
    'acp', '--disable-telemetry', '--include-default-customizations=false', '--agent', 'fleet', ...flags, '--cli_dir_name',
  ]);
  assert.ok(!isAbsolute(args.at(-1)));
  assert.equal(resolve(options.env.HOME, '.gemini/antigravity-cli', args.at(-1)), config);
  assert.deepEqual(Object.keys(options.env).sort(), [
    'AGY_CLI_DISABLE_AUTO_UPDATE', 'AGY_CLI_MODEL_API_MAX_RETRIES', 'FLEET_AGY_HOOK', 'HOME', 'PATH',
  ]);
  assert.match(root, /^\/tmp\/[^/]+\/private\/[0-9a-f]{64}$/);
  assert.equal(options.cwd, join(root, native ? 'native/work' : 'work'));
  assert.equal(options.env.AGY_CLI_DISABLE_AUTO_UPDATE, 'true');
  assert.match(options.env.PATH, /\/fleet-agy-[0-9a-f]{64}$/);
  if (existsSync('../fail-launch')) {
    unlinkSync('../fail-launch');
    throw new Error('launch failure');
  }
  const path = join(config, 'settings.json');
  writeFileSync(path, JSON.stringify({ ...JSON.parse(readFileSync(path)), modelProvider: 'gemini' }));
  options.env.GEMINI_API_KEY = 'offline_dummy';
  options.env.GOOGLE_GEMINI_BASE_URL = 'http://127.0.0.1:39192';
  writeFileSync('../owner', String(process.pid));
  const child = spawn(cli, args, options);
  const write = child.stdin.write.bind(child.stdin);
  child.stdin.write = (line, ...args) => {
    const { method, params } = JSON.parse(line);
    if (['session/new', 'session/resume', 'session/fork', 'session/load'].includes(method)) {
      assert.equal(params.cwd, options.cwd);
      assert.deepEqual(params._meta.antigravity.eagerMcpServers, native ? undefined : ['fleet']);
      assert.deepEqual(params.mcpServers.map(s => s.name), native ? [] : ['fleet']);
      if (method === 'session/fork') appendFileSync('../fork', params.sessionId + '\n');
    }
    if (method === 'session/new' && process.env.CASE === 'parallel') {
      // Resume a session created before Fleet appended task guidance.
      delete params._meta.antigravity.systemPrompt;
      return write(JSON.stringify({ ...JSON.parse(line), params }) + '\n', ...args);
    }
    if (method === 'session/resume' && existsSync('../missing-session')) {
      params.sessionId = '00000000-0000-4000-8000-000000000000';
      return write(JSON.stringify({ ...JSON.parse(line), params }) + '\n', ...args);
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
