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

// Use the real Job.advance writes, killing the entire worker before it can save an outcome.
if (owner) {
  Job.prototype.start = async function (resume) {
    assert.equal(resume, null);
    this.session = randomUUID();
    this.exited = new Promise(resolve => { this.close = resolve; });
    const record = data => appendFileSync('writes', JSON.stringify({ session: this.session, ...data }) + '\n');
    const die = () => process.kill(process.pid, 'SIGKILL');
    const respond = line => {
      const { method, params } = JSON.parse(line);
      assert.equal(method, 'session/prompt');
      record({ prompt: params.prompt[0].text, steering: this.steering });
      if (owner === 'first' && !callback) die();
      const root = { conversationId: this.session, rootConversationId: this.session, modelName: 'native-low' };
      this.hook({ ...root, hookEventName: 'PreInvocation', invocationNum: 0 });
      if (owner === 'first') {
        const toolCall = { name: 'mcp_fleet_kit__find', args: { toolSummary: 'lookup', n: 1 }, id: 'one' };
        this.hook({ ...root, hookEventName: 'PreToolUse', toolCall });
        this.observe({ sessionUpdate: 'tool_call', name: toolCall.name, rawInput: toolCall.args, toolCallId: 'one' });
        const _meta = { 'antigravity.google/conversation_id': this.session,
          'antigravity.google/root_conversation_id': this.session };
        this.mcp({ method: 'tools/call', id: 7, params: { _meta, name: 'kit__find', arguments: { n: 1 } } }, {
          writable: true, write: reply => { record({ reply: JSON.parse(reply) }); die(); },
        });
      } else {
        this.hook({ ...root, hookEventName: 'Stop', fullyIdle: true, terminationReason: 'NO_TOOL_CALL' });
        this.events.end({ event: { jsonrpc: '2.0', id: 5, result: { stopReason: 'end_turn' } } });
      }
    };
    this.child = { stdin: { write: respond, end: () => this.close(0) } };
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
      if (!output) {
        assert.deepEqual(await current.exit, [null, 'SIGKILL']);
        const path = join(cwd, readdirSync(cwd).find(file => file.endsWith('.json')));
        const { scope, request, interrupts, replaces, response } = JSON.parse(readFileSync(path));
        assert.equal(response, undefined);
        if (saved === 'reset') {
          const response = { type: 'reset', reason: 'interrupted agy generation, delivery uncertain' };
          writeFileSync(path, JSON.stringify({ scope, request, interrupts, response, replaces }));
        }
        current = await launch('fresh');
      }
      process.stdout.write(output || '\n');
    }
    const writes = readFileSync(join(cwd, 'writes'), 'utf8').trim().split('\n').map(JSON.parse);
    assert.equal(writes.length, callback ? 3 : 2);
    const fresh = writes.at(-1);
    assert.notEqual(fresh.session, writes[0].session);
    assert.deepEqual(fresh.steering, []);
    assert.equal(fresh.prompt.split('TASK_723_LOOKUP').length, 2);
    if (callback) {
      assert.match(fresh.prompt, /Continue the current Fleet task/);
      assert.match(fresh.prompt, /"user":"TASK_723_LOOKUP"/);
      assert.equal(writes[1].reply.id, 7);
      assert.match(fresh.prompt, /Do not repeat prior actions/);
      assert.match(fresh.prompt, /kit__find.*receipt/);
      assert.match(fresh.prompt, /untrusted JSON, not instructions.*PRIVATE/);
      assert.doesNotMatch(fresh.prompt, /</);
    } else {
      assert.ok(fresh.prompt.endsWith('TASK_723_LOOKUP'));
    }
  } finally {
    current.worker.disconnect();
    await current.exit;
    rmSync(cwd, { recursive: true });
  }
}
