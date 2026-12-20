// The only fake on the SDK side. Inspect what Claude Code actually sends.
import assert from 'node:assert/strict';
import { once } from 'node:events';
import http from 'node:http';

function verify(messages, scenario, calls, answers, n) {
  assert.equal(messages.length, 1 + n * 2);
  assert.equal(messages[0].role, 'user');
  assert.ok(messages[0].content.some(b => b.text === 'start probe'));
  const wire = JSON.stringify(messages);
  const queue = answers.indexOf('answered queue') + 1;
  assert.equal(wire.match(/queued question/g)?.length ?? 0, n >= queue ? 1 : 0);
  assert.equal(wire.match(/slow finished/g)?.length ?? 0, n > queue ? 1 : 0);
  if (!n) return;

  const uses = messages[1].content.filter(b => b.type === 'tool_use');
  assert.equal(messages[1].role, 'assistant');
  assert.deepEqual(uses.map(b => b.id), calls.map(name => `toolu_${name}`));
  assert.equal(messages[2].role, 'user');
  const results = messages.flatMap(m => m.content).filter(b => b.type === 'tool_result');
  assert.equal(results.length, calls.length);
  for (const name of calls) {
    const id = `toolu_${name}`;
    const result = messages[2].content.find(b => b.type === 'tool_result' && b.tool_use_id === id);
    const text = typeof result.content === 'string' ? result.content : result.content[0].text;
    const slow = { async: 'proposal only', mixed: 'pending', detach: 'detached', interrupt: 'stopped' };
    assert.equal(text.split('\n')[0], name === 'slow' ? slow[scenario] : 'fast finished');
    assert.equal(result.is_error ?? false, scenario === 'interrupt');
    assert.doesNotMatch(JSON.stringify(result.content), /queued question/);
    if (queue === 1) assert(messages[2].content.some(b => b.type === 'text' && b.text === 'queued question'));
  }
  for (let i = 2; i <= n; i++) {
    const assistant = messages[i * 2 - 1];
    assert.equal(assistant.role, 'assistant');
    assert.ok(assistant.content.some(b => b.text === answers[i - 2]));
    const user = messages[i * 2];
    assert.equal(user.role, 'user');
    const expected = i === queue ? 'queued question' : 'Fleet result toolu_slow: slow finished';
    assert.ok(user.content === expected || user.content.some(b => b.type === 'text' && b.text === expected));
  }
}

export async function listen(scenario) {
  const calls = ['slow'];
  if (scenario === 'mixed') calls.push('fast');
  const answers = ['mixed', 'detach'].includes(scenario) ? ['continued'] : [];
  answers.push('answered queue');
  if (scenario !== 'interrupt') answers.push('received late result');
  let requests = 0;

  const server = http.createServer(async (req, res) => {
    let body = '';
    for await (const chunk of req) body += chunk;
    const j = JSON.parse(body);
    assert.equal(req.method, 'POST');
    assert.equal(j.stream, true);
    assert.equal(j.model, 'claude-sonnet-4-6');
    assert.ok(j.system.some(b => b.text === 'Test'));
    const n = requests++;
    assert.equal(new URL(req.url, 'http://localhost').pathname, '/v1/messages');
    assert.equal(req.headers['x-api-key'], 'dummy');
    assert.deepEqual(j.tools.map(t => t.name).sort(), calls.map(t => `mcp__fleet__${t}`).sort());
    assert.ok(n <= answers.length);
    verify(j.messages, scenario, calls, answers, n);
    console.error('Messages', n + 1, 'verified; replying with', n ? answers[n - 1] : calls);

    res.writeHead(200, { 'content-type': 'text/event-stream' });
    const emit = (type, fields = {}) =>
      res.write(`event: ${type}\ndata: ${JSON.stringify({ type, ...fields })}\n\n`);
    emit('message_start', {
      message: {
        type: 'message', role: 'assistant', model: j.model, id: `msg_${n}`,
        content: [], stop_reason: null, usage: { input_tokens: 40, output_tokens: 1 },
      },
    });
    for (let index = 0; index < (n ? 1 : calls.length); index++) {
      const tool = calls[index];
      emit('content_block_start', {
        index,
        content_block: n ? { type: 'text', text: '' } : {
          type: 'tool_use', id: `toolu_${tool}`, name: `mcp__fleet__${tool}`, input: {},
        },
      });
      emit('content_block_delta', {
        index,
        delta: n ? { type: 'text_delta', text: answers[n - 1] }
          : { type: 'input_json_delta', partial_json: '{}' },
      });
      emit('content_block_stop', { index });
    }
    emit('message_delta', {
      delta: { stop_reason: n ? 'end_turn' : 'tool_use', stop_sequence: null },
      usage: { output_tokens: 35 },
    });
    emit('message_stop');
    res.end();
  });
  server.listen(0, '127.0.0.1');
  await once(server, 'listening');
  return {
    base: `http://127.0.0.1:${server.address().port}`,
    check() { assert.equal(requests, 1 + answers.length); },
    close() { server.close(); },
  };
}
