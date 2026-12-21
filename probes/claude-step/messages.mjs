import assert from 'node:assert/strict';
import { randomUUID } from 'node:crypto';
import { once } from 'node:events';
import { globSync, readFileSync } from 'node:fs';
import http from 'node:http';
import { step } from './step.mjs';

async function respond(res, model, blocks, reason) {
  res.writeHead(200, { 'content-type': 'text/event-stream' });
  const emit = (type, fields = {}) =>
    res.write(`event: ${type}\ndata: ${JSON.stringify({ type, ...fields })}\n\n`);
  emit('message_start', {
    message: {
      type: 'message', role: 'assistant', model, id: `msg_${randomUUID()}`,
      content: [], stop_reason: null, usage: { input_tokens: 40, output_tokens: 1 },
    },
  });
  for (const [index, block] of blocks.entries()) {
    if (index && blocks[index - 1].type === 'tool_use') await firstTool.promise;
    const text = block.type === 'text';
    emit('content_block_start', {
      index, content_block: text ? { type: 'text', text: '' } : { ...block, input: {} },
    });
    emit('content_block_delta', {
      index, delta: text ? { type: 'text_delta', text: block.text }
        : { type: 'input_json_delta', partial_json: JSON.stringify(block.input) },
    });
    emit('content_block_stop', { index });
  }
  const stop = blocks.some(b => b.type === 'tool_use') ? 'tool_use' : 'end_turn';
  emit('message_delta', {
    delta: { stop_reason: reason ?? stop, stop_sequence: null }, usage: { output_tokens: 35 },
  });
  emit('message_stop');
  res.end();
}

// Test oracle only: check the UUIDs in the copied prefix, not just visible prompt text.
function assistants(session) {
  const paths = globSync(`config/projects/*/${session}.jsonl`);
  assert.equal(paths.length, 1);
  return readFileSync(paths[0], 'utf8').trim().split('\n').map(line => JSON.parse(line))
    .filter(m => m.type === 'assistant')
    .map(m => ({ uuid: m.uuid, id: m.message.id, content: m.message.content }));
}

const command = JSON.parse(readFileSync(0, 'utf8'));
const prefix = command.previous ? assistants(command.previous.session) : [];
const firstTool = Promise.withResolvers();
const requests = [];
const server = http.createServer(async (req, res) => {
  let body = '';
  for await (const chunk of req) body += chunk;
  const j = JSON.parse(body);
  assert.equal(req.method, 'POST');
  assert.equal(new URL(req.url, 'http://localhost').pathname, '/v1/messages');
  assert.equal(req.headers['x-api-key'], 'dummy');
  assert.equal(j.model, command.model);
  assert.ok(j.system.some(b => b.text === command.system));
  assert.deepEqual(j.tools.map(t => t.name).sort(), command.tools.map(t => `mcp__fleet__${t}`).sort());
  requests.push(j.messages);
  if (requests.length === 1 && command.fault === 'overloaded') {
    res.writeHead(529, { 'content-type': 'application/json', 'retry-after': '0' });
    return res.end(JSON.stringify({ type: 'error', error: { type: 'overloaded_error', message: 'test' } }));
  }
  assert.equal(j.stream, true);
  if (requests.length === 1) await respond(res, j.model, command.reply, command.reason);
  else await respond(res, j.model, [{ type: 'text', text: 'extra request' }]);
});
server.listen(0, '127.0.0.1');
await once(server, 'listening');
const origin = `http://127.0.0.1:${server.address().port}`;
let result;
try {
  result = await step({ ...command, origin, onFirstTool: firstTool.resolve });
} catch (e) {
  result = { error: e.stack };
} finally {
  server.close();
}
if (!result.error) {
  if (command.previous) {
    assert.notEqual(result.session, command.previous.session);
    assert.equal(prefix.at(-1).uuid, command.previous.cursor);
    assert.deepEqual(assistants(command.previous.session), prefix);
  }
  const history = assistants(result.session);
  assert.deepEqual(history.slice(0, prefix.length), prefix);
  assert.equal(history.at(-1).uuid, result.cursor);
  assert.deepEqual(history.slice(prefix.length).flatMap(m => m.content), result.blocks);
}
for (const messages of requests) {
  for (const message of messages) {
    if (typeof message.content === 'string') message.content = [{ type: 'text', text: message.content }];
    for (const block of message.content) delete block.cache_control;
  }
  const first = messages[0].content;
  while (first[0]?.text?.startsWith('<system-reminder>')) first.shift();
}
console.log(JSON.stringify({ ...result, requests }));
