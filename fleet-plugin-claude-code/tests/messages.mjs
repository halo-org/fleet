import assert from 'node:assert/strict';
import { execFileSync, spawn } from 'node:child_process';
import { createHash } from 'node:crypto';
import { once } from 'node:events';
import { globSync, readFileSync, readdirSync, readlinkSync, rmSync, writeFileSync } from 'node:fs';
import { createServer } from 'node:http';
import { createServer as listen } from 'node:net';
import { networkInterfaces } from 'node:os';
import { json } from 'node:stream/consumers';
import { setTimeout as wait } from 'node:timers/promises';

assert.deepEqual(Object.keys(networkInterfaces()), ['lo']);
assert.equal(process.cwd(), process.env.HOME);
const target = listen(() => assert.fail('Claude connected to a search result'));
target.listen(0, '127.0.0.1');
await once(target, 'listening');
const url = `https://127.0.0.1:${target.address().port}/result`;
const search = { name: 'WebSearch', id: 'toolu_search', input: { query: 'squares' } };
const hosted = [
  { type: 'server_tool_use', id: 'srvtoolu_1', name: 'web_search', input: search.input },
  { type: 'web_search_tool_result', tool_use_id: 'srvtoolu_1', content: [
    { type: 'web_search_result', title: 'Squares', url, encrypted_content: 'dummy', page_age: null },
  ] },
  'Found',
];
const requests = [];
const square = { name: 'mcp__fleet__square', id: 'toolu_square', input: { n: 17 } };
const two = { ...square, id: 'toolu_two', input: { n: 2 } };
const three = { ...square, id: 'toolu_three', input: { n: 3 } };
const replies = [[square], [two, three], ['DONE'], ['SUMMARY'], [{ thinking: 'test' }, 'FIRST']];
let rejection;
const server = createServer(async (req, res) => {
  assert.equal(req.method, 'POST');
  assert.equal(req.url.split('?')[0], '/v1/messages');
  assert.equal(req.headers['x-api-key'], 'dummy');
  const body = await json(req);
  assert(body.stream);
  requests.push(body);
  if (rejection) {
    res.writeHead(400, { 'content-type': 'application/json' });
    res.end(JSON.stringify({ type: 'error', error: { type: 'invalid_request_error', message: rejection } }));
    return;
  }
  const blocks = replies.shift();
  assert(blocks, 'unexpected inference');
  res.writeHead(200, { 'content-type': 'text/event-stream' });
  const send = (type, fields = {}) => res.write(`event: ${type}\ndata: ${JSON.stringify({ type, ...fields })}\n\n`);
  send('message_start', { message: {
    type: 'message', role: 'assistant', model: body.model, id: `msg_${requests.length}`,
    content: [], stop_reason: null, usage: {
      input_tokens: 10, output_tokens: 1,
      cache_read_input_tokens: blocks[0] === 'QUEUED' ? null : 17, cache_creation_input_tokens: 13,
    },
  } });
  if (blocks[0] === 'pause') {
    send('content_block_start', { index: 0, content_block: { type: 'text', text: '' } });
    return;
  }
  for (const [index, block] of blocks.entries()) {
    if (block.type === 'web_search_tool_result') {
      send('content_block_start', { index, content_block: block });
      send('content_block_stop', { index });
      continue;
    }
    if (block.thinking) {
      send('content_block_start', { index, content_block: { type: 'thinking', thinking: '', signature: '' } });
      send('content_block_delta', { index, delta: { type: 'thinking_delta', thinking: block.thinking } });
      send('content_block_delta', { index, delta: { type: 'signature_delta', signature: 'c2ln' } });
      send('content_block_stop', { index });
      continue;
    }
    // Hold the first callback past the idle lease and the CLI's first heartbeat.
    if (index && block.id) await wait(block === three ? 31_000 : 300);
    const plain = typeof block === 'string';
    send('content_block_start', { index, content_block: plain ? { type: 'text', text: '' }
      : { type: block.type ?? 'tool_use', id: block.id, name: block.name, input: {} } });
    send('content_block_delta', { index, delta: plain ? { type: 'text_delta', text: block }
      : { type: 'input_json_delta', partial_json: JSON.stringify(block.input) } });
    send('content_block_stop', { index });
  }
  send('message_delta', { delta: {
    stop_reason: blocks.some(b => b.id && !b.type) ? 'tool_use' : 'end_turn', stop_sequence: null,
  }, usage: { input_tokens: null, cache_read_input_tokens: null, cache_creation_input_tokens: null, output_tokens: 35 } });
  send('message_stop');
  res.end();
});
server.listen(0, '127.0.0.1');
await once(server, 'listening');
process.env.ANTHROPIC_BASE_URL = `http://127.0.0.1:${server.address().port}`;
process.env.ANTHROPIC_API_KEY = 'dummy';
assert.deepEqual(readdirSync('private').sort(), ['node_modules', 'package-lock.json', 'package.json']);
assert.deepEqual(readdirSync(process.env.PATH).sort(), ['claude', 'node']);
assert.equal(execFileSync('claude', ['--version'], { encoding: 'utf8' }).trim(), '2.1.353 (Claude Code)');

function blocks(request) {
  return request.messages.flatMap(m => m.content);
}

function processes() {
  const ns = readlinkSync('/proc/self/ns/pid');
  return globSync('/proc/[0-9]*').flatMap(dir => {
    try {
      if (readlinkSync(`${dir}/ns/pid`) !== ns) return [];
      const [pid, name, state, parent, group] = readFileSync(`${dir}/stat`, 'utf8').split(' ');
      const local = Number(readFileSync(`${dir}/status`, 'utf8').match(/^NSpid:.+$/m)[0].split(/\s+/).at(-1));
      return state === 'Z' ? [] : [{ pid, name, parent, group, local }];
    } catch { return []; }
  });
}

async function gone(pid) {
  for (let i = 0; i < 100; i++) {
    if (!processes().some(p => p.pid === pid)) return;
    await wait(20);
  }
  assert.fail(`Process ${pid} survived`);
}

async function run(test) {
  const rust = spawn(process.argv[2], [
    '--ignored', '--exact', `wasm_process::claude_code::${test}`, '--nocapture',
  ], { stdio: 'inherit' });
  assert.equal((await once(rust, 'exit'))[0], 0);
}

let killed;
const restart = listen(async socket => {
  assert.equal(requests.length, 2);
  const all = processes();
  const worker = all.find(p => p.name.startsWith('(node') && p.local !== process.pid);
  assert.equal(worker.group, worker.pid);
  const cli = all.find(p => p.parent === worker.pid);
  assert.equal(cli.group, worker.pid);
  killed = cli.pid;
  process.kill(cli.local, 'SIGSTOP');
  process.kill(worker.local, 'SIGKILL');
  await gone(worker.pid);
  const files = globSync('.claude/projects/*/*.jsonl');
  assert.equal(files.length, 1);
  const history = readFileSync(files[0], 'utf8').trim().split('\n').map(line => JSON.parse(line));
  assert.deepEqual(history.filter(m => m.type === 'assistant').map(m => m.message.content[0].id),
    [square.id, two.id, three.id]);
  socket.end(Buffer.of(1));
});
restart.listen('restart.sock');
await run('committed_result');
restart.close();
assert(killed);
await gone(killed);
const [adapter] = globSync('private/fleet-claude-code-*.mjs');
const code = readFileSync(adapter);
assert.equal(adapter, `private/fleet-claude-code-${createHash('sha256').update(code).digest('hex')}.mjs`);
writeFileSync(adapter, 'throw Error("stale bundle")');
assert.equal(requests.length, 5);
const [first, resumed, recovered, summary, cold] = requests;
assert.equal(blocks(first).at(-1).text, 'Square\u2028the chosen\u2029number');
assert.deepEqual(first.tools.map(t => t.name), [square.name]);
assert.equal(first.tools[0].input_schema.properties.n.type, 'integer');
const [proposal, result] = blocks(resumed).filter(b => ['tool_use', 'tool_result'].includes(b.type));
assert.equal(proposal.id, square.id);
assert.deepEqual(proposal.input, square.input);
assert.equal(result.tool_use_id, proposal.id);
assert.match(JSON.stringify(result.content), /289/);
const restored = blocks(recovered).filter(b => b.type === 'tool_result');
assert.deepEqual(restored.map(b => b.tool_use_id).sort(), [square.id, three.id, two.id]);
for (const { id, input } of [square, two, three]) {
  const value = restored.find(b => b.tool_use_id === id).content;
  assert.deepEqual(JSON.parse(value[0].text), { square: input.n ** 2 });
}
assert.deepEqual(summary.tools, []);
assert.match(JSON.stringify(summary.system), /Retain numbers/);
assert.match(JSON.stringify(summary.messages), /289/);
assert.doesNotMatch(JSON.stringify(summary.messages), /Next/);
assert.deepEqual(cold.tools.map(t => t.name), ['mcp__fleet__math__square']);
assert.match(JSON.stringify(cold.messages), /SUMMARY.*Next/);
const image = readFileSync(new URL('../../fleet-store/tests/fixtures/image.png', import.meta.url));
assert.equal(blocks(cold).find(b => b.type === 'image').source.data, image.toString('base64'));

let child;
async function step(request, ...blocks) {
  if (blocks.length) replies.push(blocks);
  child ??= spawn(process.execPath, [adapter], { stdio: ['pipe', 'pipe', 'inherit'] });
  child.stdin.write(JSON.stringify(request) + '\n');
  const parts = [];
  for await (const bytes of child.stdout.iterator({ destroyOnReturn: false })) {
    parts.push(bytes);
    if (bytes.at(-1) === 0) {
      return JSON.parse(Buffer.concat(parts).subarray(0, -1).toString().trim().split('\n').at(-1));
    }
  }
  assert.fail('Unexpected adapter exit');
}

async function rejected(request, message) {
  rejection = message;
  try {
    return await step(request);
  } finally {
    rejection = null;
  }
}

const say = text => ({ kind: 'user', content: [{ type: 'text', text }] });
const request = {
  version: 2, agent: '1'.repeat(32), provider: 'fixture', model: first.model, system: 'test',
  tools: [{ name: 'square', inputSchema: first.tools[0].input_schema, description: 'Square', async: true }],
  continuation: null, instructions: null, input: [say('/clear @file\u2028one\u2029two')],
};
replies.push([square], ['QUEUED'], ['LATE']);
await run('async_queue');
assert.equal(requests.length, 8);
const queued = blocks(requests.at(-2));
assert.match(JSON.stringify(queued.find(b => b.type === 'tool_result')), /pending/);
assert.equal(queued.at(-1).text, 'Queued question');
assert.doesNotMatch(JSON.stringify(queued.find(b => b.type === 'tool_result')), /289/);
assert.match(JSON.stringify(requests.at(-1).system), /Changed after queue/);
assert.match(JSON.stringify(requests.at(-1).messages), /Fleet history.*Queued question.*QUEUED.*toolu_square.*289/);

assert.deepEqual(readFileSync(adapter), code);
replies.push([{ ...square, name: 'mcp__fleet__math__square' }], ['pause'], ['recovered']);
await run('lease_and_disconnect');
for (const body of requests.slice(-2)) {
  const results = blocks(body).filter(b => b.type === 'tool_result');
  assert.deepEqual(results.map(b => [b.tool_use_id, b.content[0].text]), [[square.id, 'once']]);
}

replies.push([search], hosted, ['answer'], ['summary']);
await run('web_search');
const [offered, backend, answer, compact] = requests.slice(-4);
assert.deepEqual(offered.tools.map(t => t.name).sort(), ['WebSearch', 'mcp__fleet__math__square']);
assert.deepEqual(backend.tools, [{ type: 'web_search_20250305', name: 'web_search', max_uses: 8 }]);
assert.match(JSON.stringify(backend.messages), /squares/);
const found = blocks(answer).find(b => b.type === 'tool_result');
assert.equal(found.tool_use_id, search.id);
assert(found.content.includes(url));
assert.deepEqual(compact.tools, []);

replies.push(['reduced summary'], ['continued']);
await run('oversized_foreign_history');
const [reduced, continued] = requests.slice(-2);
assert.deepEqual(reduced.tools, []);
const entries = blocks(reduced).at(-1).text.split('\n');
assert.equal(entries.length, 3);
assert.match(entries[0], /Fleet history.*Square/);
assert.match(entries[1], /"call":"old"/);
assert.match(entries[2], /Earlier tool output omitted.*answer: 289/);
assert.match(blocks(continued).at(-1).text, /reduced summary/);

const checkpoint = frame => JSON.parse(frame.token).checkpoint;
const resultOf = (call, output) => ({ kind: 'result', id: call.id, is_error: false, content: say(output).content });
const manifest = 'private/node_modules/@anthropic-ai/claude-agent-sdk/package.json';
const metadata = readFileSync(manifest);
writeFileSync(manifest, JSON.stringify({ ...JSON.parse(metadata), version: '0.3.352' }));
assert.match((await step(request)).message, /Expected Claude Agent SDK 0\.3\.353/);
writeFileSync(manifest, metadata);
const switched = { ...request, input: [say('old question'), { kind: 'refused' }, say('new question')] };
assert.equal((await step(switched, 'answer')).type, 'end');
const prompt = blocks(requests.at(-1));
assert.match(prompt.at(-2).text, /Fleet history.*old question/);
assert.equal(prompt.at(-1).text, 'new question');
const batch = await step(request, square, two);
assert.equal(batch.type, 'end', JSON.stringify(batch));
assert(batch.token);
assert.equal(blocks(requests.at(-1)).at(-1).text, '/clear @file\u2028one\u2029two');
const resume = { ...request, continuation: batch.token, input: [resultOf(two, 'four'), resultOf(square, 'value')] };
const held = await step(resume, three);
assert.equal(checkpoint(held).session, checkpoint(batch).session);
const delivered = blocks(requests.at(-1)).filter(b => b.type === 'tool_result');
assert.deepEqual(delivered.map(b => [b.tool_use_id, b.content[0].text.trimEnd()]), [[square.id, 'value'], [two.id, 'four']]);
assert.deepEqual(await step(resume), held);
const third = await step({ ...request, continuation: held.token, input: [resultOf(three, 'nine')] }, 'final');
assert.equal(checkpoint(third).session, checkpoint(batch).session);
assert.deepEqual(blocks(requests.at(-1)).filter(b => b.type === 'tool_result').map(b => b.tool_use_id),
  [square.id, two.id, three.id]);
const next = { ...request, continuation: batch.token, input: [
  { kind: 'result', id: two.id, is_error: true, content: say('failed').content }, say('steer'),
] };
const second = await step(next, 'waiting');
assert.equal(second.type, 'end', JSON.stringify(second));
const results = blocks(requests.at(-1)).filter(b => b.type === 'tool_result');
assert.equal(results.length, 2);
assert.match(JSON.stringify(results.find(b => b.tool_use_id === square.id)), /pending/);
assert.equal(results.find(b => b.tool_use_id === two.id).is_error, true);
assert.doesNotMatch(JSON.stringify(results), /steer|value|four/);
assert.equal(blocks(requests.at(-1)).at(-1).text, 'steer');
assert.doesNotMatch(JSON.stringify(requests.at(-1).messages), /nine|"final"|toolu_three/);
const late = { kind: 'result', id: square.id, is_error: false, content: say('late').content };
const lateAnswer = await step({ ...next, continuation: second.token, input: [late] }, 'ok');
assert.equal(checkpoint(lateAnswer).session, checkpoint(second).session);
assert.match(JSON.stringify(requests.at(-1).messages.at(-1)), /toolu_square.*late/);
const detached = { ...late, kind: 'detached', content: say('background').content };
const fork = await step({ ...next, input: [detached, ...next.input, late] }, 'noted');
assert.equal(fork.type, 'end');
const forked = blocks(requests.at(-1)).filter(b => b.type === 'tool_result' && b.tool_use_id === square.id);
assert.equal(forked.length, 1);
assert.match(JSON.stringify(forked), /background/);
assert.match(JSON.stringify(requests.at(-1).messages.at(-1)), /toolu_square.*late/);
const older = { ...late, id: 'toolu_before_summary' };
const after = await step({ ...next, continuation: second.token, input: [older] }, 'noted');
assert.equal(after.type, 'end');
assert.match(JSON.stringify(requests.at(-1).messages.at(-1)), /toolu_before_summary.*late/);
const count = requests.length;
for (const change of [{ system: 'different' }, { role: '{}' }, { config: 'new' }, { tools: [] },
  { agent: '2'.repeat(32) }, { continuation: batch.token.replace(checkpoint(batch).cursor, checkpoint(held).cursor) }]) {
  assert.equal((await step({ ...next, ...change })).kind, 'invalid_continuation');
}
const { session } = checkpoint(batch);
const files = globSync(`.claude/projects/*/${session}.jsonl`);
assert.equal(files.length, 1);
rmSync(files[0]);
assert.equal((await step(next)).kind, 'invalid_continuation');
assert.equal(requests.length, count);
const overflow = await rejected(request, 'prompt is too long: 210000 tokens > 200000 maximum');
assert.equal(overflow.kind, 'context_too_long');
const history = {
  ...request, tools: [], instructions: 'Summarize',
  input: [say('private prompt'), { kind: 'user', content: [
    { type: 'text', text: 'attachment' },
    { type: 'image', source: { type: 'base64', media_type: 'image/png', data: image.toString('base64') } },
  ] }, say('last')],
};
const firstAttempt = requests.length;
const invalid = await rejected(history, 'messages.0.content.1.image.source.base64: invalid base64 data: SECRET');
assert.equal(invalid.kind, 'other');
assert.match(invalid.message, /invalid_request .*HTTP 400.*image_error.*prompt blocks=3, images=1, text bytes=\d+/);
assert.doesNotMatch(invalid.message, /private prompt|SECRET/);
const [before, picture, tail] = blocks(requests[firstAttempt]).slice(-3);
assert.match(before.text, /private prompt.*\n.*attachment/);
assert.equal(picture.type, 'image');
assert.match(tail.text, /last/);
const unknown = await rejected(request, 'messages.0.content: invalid value SECRET');
assert.equal(unknown.kind, 'other');
assert.match(unknown.message, /HTTP 400.*api_error/);
assert.doesNotMatch(unknown.message, /SECRET/);
assert.equal((await step(request, square, { ...two, name: 'Bash' })).kind, 'other');
assert.equal((await step(request, { ...two, name: 'Bash' })).kind, 'other');
assert.equal((await step(request, search)).kind, 'other');
const enabled = { ...request, web_search: true };
assert.equal((await step(enabled, { ...two, name: 'WebFetch', input: { url, prompt: 'read' } })).kind, 'other');
assert.equal((await step(enabled, { ...two, name: 'Bash' })).kind, 'other');
replies.push([search], hosted, [square]);
const searched = await step(enabled);
assert(searched.token, JSON.stringify(searched));
const follow = { ...request, continuation: searched.token, input: [resultOf(square, '289')] };
assert.equal((await step(follow)).kind, 'invalid_continuation');
const done = await step({ ...follow, web_search: true }, 'done');
assert.equal(checkpoint(done).session, checkpoint(searched).session);
assert.deepEqual(blocks(requests.at(-1)).filter(b => b.type === 'tool_result').map(b => b.tool_use_id),
  [search.id, square.id]);
const again = await step({ ...enabled, continuation: done.token, input: [say('next')] }, 'next');
assert.equal(checkpoint(again).session, checkpoint(done).session);
assert.equal(again.usage.reduce((sum, message) => sum + message.output_tokens, 0), 35);
assert.match((await step(enabled, square, search)).message, /unfinished WebSearch/);
replies.push([search, square], hosted);
const mixed = await step(enabled);
assert.deepEqual(checkpoint(mixed).calls, [{ id: square.id, async: true }]);
const combined = await step({ ...enabled, continuation: mixed.token, input: follow.input }, 'mixed');
assert.equal(checkpoint(combined).session, checkpoint(mixed).session);
assert.deepEqual(blocks(requests.at(-1)).filter(b => b.type === 'tool_result').map(b => b.tool_use_id),
  [search.id, square.id]);
const beforeSteer = await step(request, square);
const steered = await step({ ...request, continuation: beforeSteer.token,
  input: [resultOf(square, 'committed'), say('steering')] }, 'answer');
assert.notEqual(checkpoint(steered).session, checkpoint(beforeSteer).session);
const update = blocks(requests.at(-1)).slice(-2);
assert.equal(update[0].tool_use_id, square.id);
assert.equal(update[0].content[0].text, 'committed');
assert.equal(update[1].text, 'steering');

let chain = request;
let warm;
for (let i = 0; i < 65; i++) {
  const call = { ...square, id: `toolu_chain_${i}` };
  const reply = await step(chain, call);
  assert(reply.token, JSON.stringify(reply));
  warm ??= checkpoint(reply).session;
  assert.equal(checkpoint(reply).session, warm);
  chain = { ...request, continuation: reply.token, input: [resultOf(call, '289')] };
}
assert.equal(checkpoint(await step(chain, 'done')).session, warm);
child.stdin.end();
assert.equal((await once(child, 'exit'))[0], 0);
assert.equal(replies.length, 0);
server.close();
target.close();
console.log('Claude Code loopback checks passed');
