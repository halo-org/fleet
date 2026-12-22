import assert from 'node:assert/strict';
import { appendFileSync, readFileSync } from 'node:fs';
import { createInterface } from 'node:readline';

export const tool = {
  name: 'lookup',
  description: 'SCHEMA_MARK',
  inputSchema: { type: 'object', properties: { n: { type: 'integer' } }, required: ['n'] },
};

// Same inert MCP server on both transports.
export function reply({ id, method, params }) {
  if (id === undefined) return;
  const response = { jsonrpc: '2.0', id };
  switch (method) {
    case 'initialize':
      response.result = {
        protocolVersion: params.protocolVersion,
        capabilities: { tools: {} },
        serverInfo: { name: 'fleet', version: '1' },
      };
      break;
    case 'tools/list':
      response.result = { tools: [tool] };
      break;
    case 'tools/call':
      assert.equal(params.name, tool.name);
      assert.deepEqual(params.arguments, { n: 7 });
      response.result = { content: [{ type: 'text', text: 'RESULT_MARK' }] };
      break;
    default:
      response.error = { code: -32601, message: 'Method not found' };
  }
  return response;
}

if (process.argv[1] === '/probe/peer.mjs') {
  const [kind, file, action] = process.argv.slice(2);
  const log = value => appendFileSync(file, JSON.stringify(value) + '\n');
  if (kind === 'stdio') {
    log({ cwd: process.cwd(), env: Object.keys(process.env), marker: process.env.MARKER });
    for await (const line of createInterface({ input: process.stdin })) {
      const message = JSON.parse(line);
      log(message);
      const answer = reply(message);
      if (answer) console.log(JSON.stringify(answer));
    }
  } else {
    assert.equal(kind, 'hook');
    const event = JSON.parse(readFileSync(0));
    log(event);
    let answer = {};
    if (event.hookEventName === 'PreToolUse') {
      if (action === 'broken') process.exit(1);
      if (action === 'allow') answer = { decision: 'allow' };
      if (action === 'block') answer = { decision: 'deny', reason: 'GUARD_MARK' };
    } else if (event.invocationNum === 1) {
      answer = { injectSteps: [{ userMessage: 'STEER_MARK' }] };
    }
    console.log(JSON.stringify(answer));
  }
}
