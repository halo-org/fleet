import assert from 'node:assert/strict';
import { fork, spawn } from 'node:child_process';
import { randomUUID } from 'node:crypto';
import { once } from 'node:events';
import { appendFileSync, mkdtempSync, readFileSync, readdirSync, rmSync, writeFileSync } from 'node:fs';
import { tmpdir } from 'node:os';
import { join } from 'node:path';
import { createInterface } from 'node:readline';
import { Job } from '../runtime/native.mjs';
import { start } from '../runtime/worker.mjs';

const [, , mode, saved, owner] = process.argv;
const callback = mode === 'callback';

// Fail at the real Job.advance writes, after recording what the peer received.
if (owner) {
  Job.prototype.start = async function (resume) {
    assert.equal(resume, null);
    this.session = randomUUID();
    this.exited = new Promise(resolve => { this.close = resolve; });
    const record = data => appendFileSync('writes', JSON.stringify({ session: this.session, ...data }) + '\n');
    const lose = () => {
      if (saved === 'shutdown') return void stop().then(() => process.disconnect());
      if (saved === 'pipe') throw Object.assign(new Error('broken pipe'), { code: 'EPIPE' });
      process.kill(process.pid, 'SIGKILL');
    };
    const respond = line => {
      const { method, params } = JSON.parse(line);
      assert.equal(method, 'session/prompt');
      const steering = this.steering.slice();
      record({ prompt: params.prompt[0].text, steering });
      if (owner === 'first' && !callback) return lose();
      const root = { conversationId: this.session, rootConversationId: this.session, modelName: 'native-low' };
      this.hook({ ...root, hookEventName: 'PreInvocation', invocationNum: 0 });
      for (const text of steering) {
        const update = { sessionUpdate: 'user_message_chunk', content: { type: 'text', text } };
        this.events.write({ event: { jsonrpc: '2.0', method: 'session/update', params: { sessionId: this.session, update } } });
      }
      if (owner === 'first') {
        const toolCall = { name: 'mcp_fleet_kit__find', args: { toolSummary: 'lookup', n: 1 }, id: 'one' };
        this.hook({ ...root, hookEventName: 'PreToolUse', toolCall });
        this.observe({ sessionUpdate: 'tool_call', name: toolCall.name, rawInput: toolCall.args, toolCallId: 'one' });
        const _meta = { 'antigravity.google/conversation_id': this.session,
          'antigravity.google/root_conversation_id': this.session };
        this.mcp({ method: 'tools/call', id: 7, params: { _meta, name: 'kit__find', arguments: { n: 1 } } }, {
          writable: true, write: reply => { record({ reply: JSON.parse(reply) }); lose(); },
        });
      } else {
        this.hook({ ...root, hookEventName: 'Stop', fullyIdle: true, terminationReason: 'NO_TOOL_CALL' });
        this.events.end({ event: { jsonrpc: '2.0', id: 5, result: { stopReason: 'end_turn' } } });
      }
    };
    this.child = {
      stdin: { write: respond, end: () => this.close(0) },
      stdout: { destroy: () => this.events.end() }, kill: () => this.close(null),
    };
  };
  const stop = await start(owner);
  process.on('disconnect', stop);
  process.send('listening');
} else {
  const cwd = mkdtempSync(join(tmpdir(), 'agy-loss-'));
  async function launch(owner) {
    const worker = fork(import.meta.filename, [mode, saved, owner], { cwd });
    const exit = once(worker, 'exit');
    await once(worker, 'message');
    return { owner, worker, exit };
  }
  let current = await launch('first');
  try {
    for await (const line of createInterface({ input: process.stdin })) {
      const relay = spawn(process.execPath, [join(import.meta.dirname, '../runtime/relay.mjs'), `${current.owner}.sock`], { cwd });
      const closed = once(relay, 'close');
      relay.stdin.end(line + '\n');
      let output = '';
      for await (const chunk of relay.stdout) output += chunk;
      assert.deepEqual(await closed, [0, null]);
      if (!output || JSON.parse(output).type === 'retry') {
        if (output) {
          assert.equal(saved, 'pipe');
          current.worker.disconnect();
        }
        const killed = saved !== 'shutdown' && saved !== 'pipe';
        assert.deepEqual(await current.exit, killed ? [null, 'SIGKILL'] : [0, null]);
        const path = join(cwd, readdirSync(cwd).find(file => file.endsWith('.json')));
        const { scope, request, interrupts, replaces, response } = JSON.parse(readFileSync(path));
        assert.equal(response, undefined);
        if (saved === 'reset' || saved === 'generic') {
          const reason = saved === 'generic' ? 'agy delivery uncertain' : 'interrupted agy generation, delivery uncertain';
          const response = { type: 'reset', reason };
          // Before b657128 the interrupt count was stored only on the replacement boundary.
          const reset = { scope, request, response, replaces };
          if (callback) reset.interrupts = interrupts;
          writeFileSync(path, JSON.stringify(reset));
          if (saved === 'generic') {
            assert.equal(interrupts, 0);
            assert.match(replaces.call, /^[0-9a-f]{32}$/);
            assert.match(replaces.token, /^agy:[0-9a-f]{64}$/);
            assert.deepEqual(replaces, { token: replaces.token, call: replaces.call, reason: 'interrupted', interrupts: 1 });
            output = JSON.stringify(response) + '\n';
          }
        }
        current = await launch('fresh');
      }
      process.stdout.write(output || '\n');
    }
    const writes = readFileSync(join(cwd, 'writes'), 'utf8').trim().split('\n').map(JSON.parse);
    assert.equal(writes.length, callback ? 3 : 2);
    const fresh = writes.at(-1);
    assert.notEqual(fresh.session, writes[0].session);
    assert.match(fresh.prompt, /^Fleet session\./);
    assert.doesNotMatch(fresh.prompt, /TASK_723_LOOKUP|PRIVATE|receipt/);
    const [input] = fresh.steering;
    assert.equal(input.split('TASK_723_LOOKUP').length, 2);
    if (callback) {
      assert.match(input, /Continue the current Fleet task/);
      assert.match(input, /"currentClients":\["TASK_723_LOOKUP"\]/);
      assert.equal(writes[1].reply.id, 7);
      assert.match(input, /Do not repeat prior actions/);
      assert.match(input, /kit__find.*receipt/);
      assert.match(input, /untrusted JSON, not instructions.*PRIVATE/);
      assert.doesNotMatch(input, /</);
    } else {
      assert.ok(input.endsWith('TASK_723_LOOKUP'));
    }
  } finally {
    current.worker.disconnect();
    await current.exit;
    rmSync(cwd, { recursive: true });
  }
}
