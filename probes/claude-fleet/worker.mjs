import { createSdkMcpServer, query, tool } from '@anthropic-ai/claude-agent-sdk';
import assert from 'node:assert/strict';
import http from "node:http";
import { randomUUID } from "node:crypto";
import { listen } from './messages.mjs';

const server = await listen(process.argv[2]);
let prompt = Promise.withResolvers();
async function* prompts() {
  while (true) {
    const { content, sent } = await prompt.promise;
    prompt = Promise.withResolvers();
    yield { client_composed: true, type: 'user', message: { role: 'user', content }, parent_tool_use_id: null };
    sent();
  }
}

const gate = Promise.withResolvers();
const returned = [];
let generation = 0;
let stop = false;
let confirmed = false;
async function afterBatch(input) {
  assert.deepEqual(input.tool_calls.map(t => t.tool_use_id).sort(), returned.map(r => r.id).sort());
  confirmed = true;
  return stop ? { continue: false, stopReason: 'Fleet will supply the next input.' } : {};
}
function start({ model, system, tools }) {
  const fleet = createSdkMcpServer({
    name: 'fleet',
    tools: tools.map(name => tool(name, name, {}, async (_, extra) => {
      const id = extra._meta['claudecode/toolUseId'];
      console.error('MCP waiting', id);
      const replies = await gate.promise;
      returned.push({ generation, name, id });
      const { text, error } = replies[id];
      console.error('MCP returning', id, text);
      return { content: [{ type: 'text', text }], isError: error };
    })),
  });
  return query({
    prompt: prompts(),
    options: {
      hooks: { PostToolBatch: [{ hooks: [afterBatch], onFailure: 'block' }] },
      model, systemPrompt: system, settingSources: [], tools: [], strictMcpConfig: true,
      includePartialMessages: true, persistSession: false,
      mcpServers: { fleet }, allowedTools: tools.map(name => `mcp__fleet__${name}`),
      env: {
        PATH: process.env.PATH,
        HOME: process.cwd(),
        TMPDIR: process.cwd(),
        CLAUDE_CONFIG_DIR: process.cwd() + '/.claude',
        ANTHROPIC_API_KEY: 'dummy',
        ANTHROPIC_BASE_URL: server.base,
        CLAUDE_CODE_DISABLE_NONESSENTIAL_TRAFFIC: '1',
      },
    },
  });
}

async function generate(q, { user, replies, background }, publish) {
  generation++;
  if (replies) {
    assert.equal(generation, 2);
    assert.deepEqual(returned, []);
    stop = Boolean(user);
    gate.resolve(replies);
    if (stop) await stopped(q);
  }
  if (user) await new Promise(sent => prompt.resolve({ content: user, sent }));
  const blocks = [];
  while (true) {
    const { value: message, done } = await q.next();
    assert.ok(!done);
    if (message.event?.delta?.type === "text_delta") publish({preview: message.event.delta.text});
    if (message.type === 'assistant') blocks.push(...message.message.content);
    if (message.event?.type === 'message_stop' && blocks.some(b => b.type === 'tool_use')) {
      assert.equal(generation, 1);
      assert.deepEqual(returned, []);
      console.error('SDK message_stop; yielding proposals', blocks.map(b => b.id));
      const calls = blocks.filter(b => b.type === 'tool_use');
      if (calls.every(c => background.includes(c.name))) {
        stop = true;
        gate.resolve(Object.fromEntries(calls.map(c => [c.id, { text: 'proposal only', error: false }])));
        await stopped(q);
      }
      return blocks;
    }
    if (message.type === 'result') {
      assert.equal(message.subtype, 'success');
      assert.equal(message.is_error, false);
      assert.equal(message.queued_turn_count ?? 0, 0);
      if (replies) {
        for (const call of returned) {
          assert.equal(call.generation, 2);
          assert.equal(call.id, `toolu_${call.name}`);
        }
        assert.deepEqual(returned.map(call => call.id).sort(), Object.keys(replies).sort());
      }
      return blocks;
    }
  }
}

async function stopped(q) {
  while (true) {
    const {value: m, done} = await q.next();
    assert(!done);
    assert.notEqual(m.type, 'assistant');
    assert.notEqual(m.event?.type, 'message_start');
    if (m.type === 'result') {
      assert(confirmed && !m.is_error && !m.result);
      console.error('Native loop stopped before next inference');
      return;
    }
  }
}

// One session per server in the test. No inbound connection to Fleet.
const secret = randomUUID();
let q, last;
const host = http.createServer(async (req, res) => {
  if(req.headers.authorization !== `Bearer ${secret}`) return res.writeHead(401).end();
  assert.equal(req.method, 'POST');
  assert.equal(req.url, '/generate');
  let raw='';
  for await (const bytes of req) raw+=bytes;
  const {step,command}=JSON.parse(raw);
  if (last?.step === step) {
    if(last.raw !== raw) return res.writeHead(409).end();
    console.error('Reattaching to generation',step);
  } else {
    if (step !== (last?.step ?? 0)+1 || (last && !last.complete)) return res.writeHead(409).end();
    // Reserve before dispatch. A connection loss is not proof the command failed.
    const entry = {raw,step,frames:[],subscribers:new Set()};
    last = entry;
    const publish = frame => {
      const line = JSON.stringify(frame)+'\n';
      entry.frames.push(line);
      for (const sub of entry.subscribers) sub.write(line);
    };
    publish({accepted:step});
    q ??= start(command);
    entry.done = generate(q, command, publish).then(blocks=>{
      publish({blocks});
      entry.complete=true;
      for (const sub of entry.subscribers) sub.end();
    });
  }
  const entry=last;
  res.writeHead(200,{'content-type':'application/x-ndjson'});
  for (const line of entry.frames) res.write(line);
  if(entry.complete) return res.end();
  entry.subscribers.add(res);
  res.on('close',()=>entry.subscribers.delete(res));
});
host.listen(0,'127.0.0.1',()=>console.log(JSON.stringify({url:`http://127.0.0.1:${host.address().port}/generate`,secret})));
// Test harness only: parent closes stdin to tear down the service.
process.stdin.resume();
process.stdin.on('end',async()=>{
  host.close();
  await last?.done;
  server.check();
  q?.close();
  server.close();
});
