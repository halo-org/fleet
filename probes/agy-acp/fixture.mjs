import assert from 'node:assert/strict';
import { once } from 'node:events';
import { existsSync, mkdirSync, mkdtempSync, readFileSync, writeFileSync } from 'node:fs';
import { createServer } from 'node:http';
import { reply } from './peer.mjs';

const gemini = 'http://127.0.0.1:39192';
const url = 'http://127.0.0.1:39193/fleet';
const node = '/probe/node';
const peer = '/probe/peer.mjs';

export function setup({ transport, policy, hook, matcher = '*', steer = true, inherit, ambient, components, readOnly }) {
  const home = mkdtempSync('/tmp/session-');
  const cwd = readOnly ? '/empty' : home + '/work';
  const config = home + '/.gemini/config';
  const agents = config + '/agents';
  const app = home + '/.gemini/antigravity-cli';
  if (readOnly) {
    assert.throws(() => writeFileSync(cwd + '/test', ''), { code: 'EROFS' });
  } else mkdirSync(cwd);
  mkdirSync(agents, { recursive: true });
  mkdirSync(app);
  const env = {
    PATH: '/usr/bin:/bin', HOME: home,
    AGY_CLI_DISABLE_AUTO_UPDATE: 'true', AGY_CLI_MODEL_API_MAX_RETRIES: '0',
    GEMINI_API_KEY: 'offline_dummy', GOOGLE_GEMINI_BASE_URL: gemini,
  };
  const permissions = {
    allow: [], deny: ['command(*)', 'read_file(*)', 'write_file(*)', 'read_url(*)', 'execute_url(*)'],
  };
  if (policy === 'allow' || policy === 'deny') permissions[policy].push('mcp(fleet/lookup)');
  writeFileSync(app + '/settings.json', JSON.stringify({
    modelProvider: 'gemini', agentMode: '', allowNonWorkspaceAccess: false, historySize: 0, permissions,
  }));
  writeFileSync(agents + '/fleet.md', `---
name: fleet
description: Fleet assistant
mainAgent: true
subagent: false
excludeDefaultComponents: ${!components}
inheritCustomizations: false
inheritMcp: ${!!inherit}
commandExecutionPolicy: "off"
tools: []
${hook ? 'hooks: [guard.json]' : ''}
---
ROLE_MARK
`);
  if (hook) {
    const command = { type: 'command', command: `${node} ${peer} hook ${home}/hooks ${hook}` };
    writeFileSync(agents + '/guard.json', JSON.stringify({ fleet: {
      PreInvocation: steer ? [command] : [], PreToolUse: [{ matcher, hooks: [command] }],
    } }));
  }

  const stdio = { command: node, args: [peer, 'stdio', home + '/mcp'] };
  const servers = [];
  if (transport === 'stdio') {
    servers.push({ name: 'fleet', ...stdio, env: [{ name: 'MARKER', value: 'ENV_MARK' }] });
  } else if (transport === 'http') {
    servers.push({ name: 'fleet', type: 'http', url, headers: [{ name: 'X-Probe', value: 'HEADER_MARK' }] });
  } else if (transport === 'acp') {
    servers.push({ name: 'fleet', type: 'acp', serverId: 'fleet:1' });
  }
  if (transport === 'global' || transport === 'global-http' || ambient) {
    const server = transport === 'global-http' ? { url, headers: { 'X-Probe': 'HEADER_MARK' } } : stdio;
    const name = ambient ? 'ambient' : 'fleet';
    writeFileSync(config + '/mcp_config.json', JSON.stringify({
      mcpServers: { [name]: { ...server, enabledTools: ['lookup'] } },
    }));
  }
  function records(file) {
    const path = home + '/' + file;
    if (!existsSync(path)) return [];
    return readFileSync(path, 'utf8').trim().split('\n').map(line => JSON.parse(line));
  }
  return { cwd, env, servers, records };
}

async function body(request) {
  let text = '';
  for await (const chunk of request) text += chunk;
  return JSON.parse(text);
}

export async function listen(respond = reply) {
  const mcp = [];
  const tools = createServer(async (req, res) => {
    if (req.url.startsWith('/.well-known/')) {
      console.log('discovery', req.url);
      return res.writeHead(404).end();
    }
    assert.equal(req.url, '/fleet');
    if (req.method === 'GET') return res.writeHead(405, { Allow: 'POST' }).end();
    assert.equal(req.method, 'POST');
    assert.equal(req.headers['x-probe'], 'HEADER_MARK');
    const message = await body(req);
    console.log('http', JSON.stringify(message));
    mcp.push(message);
    const answer = respond(message);
    if (!answer) return res.writeHead(202).end();
    res.writeHead(200, { 'Content-Type': 'application/json' }).end(JSON.stringify(answer));
  });

  const requests = [];
  const script = [];
  const model = createServer(async (req, res) => {
    assert.match(req.url, /^\/v1beta\/models\/[^/]+:streamGenerateContent\?alt=sse$/);
    assert.equal(req.headers['x-goog-api-key'], 'offline_dummy');
    const request = await body(req);
    let part = { text: 'TITLE' };
    if (request.tools) {
      console.log('gemini', req.url, JSON.stringify(request));
      requests.push({ url: req.url, ...request });
      part = script.shift();
      assert(part, 'unscripted model request');
      console.log('proposal', JSON.stringify(part));
    } else {
      console.log('aux', JSON.stringify(request.contents));
    }
    const response = {
      candidates: [{ content: { role: 'model', parts: [part] }, finishReason: 'STOP' }],
      usageMetadata: {
        promptTokenCount: 10, cachedContentTokenCount: 2, candidatesTokenCount: 3,
        thoughtsTokenCount: 4, totalTokenCount: 17,
      },
    };
    res.writeHead(200, { 'Content-Type': 'text/event-stream' });
    res.end(`data: ${JSON.stringify(response)}\n\n`);
  });
  for (const server of [model, tools]) {
    server.listen(server === model ? 39192 : 39193, '127.0.0.1');
    await once(server, 'listening');
  }
  return { mcp, requests, script, close() { model.close(); tools.close(); } };
}
