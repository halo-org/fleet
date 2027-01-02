// One agent. In-memory stand-in for a store transaction and a snapshotted owner.
import { readFileSync } from 'node:fs';
import { runInNewContext } from 'node:vm';

const aliases = ['invoke', 'request', 'send'];
const prelude = readFileSync(new URL('../../fleet-plugin-codemode/src/prelude.js', import.meta.url), 'utf8');

class Inbox {
  queue = [];
  pending = new Set();
  ready = Promise.withResolvers();
  stopped = Promise.withResolvers();
  closing = false;

  constructor(instance, protocol) {
    this.instance = instance;
    this.protocol = protocol;
  }

  accept(id, payload, kind) {
    if (this.closing) throw Error('closed');
    if ((kind === 'invoke' ? 'invoke' : 'mail') !== this.protocol) throw Error('unsupported');
    const result = Promise.withResolvers();
    const settle = (outcome, value) => {
      if (!this.pending.delete(result)) return false;
      result[outcome](value);
      return true;
    };
    const item = { id, payload };
    if (kind !== 'send') {
      this.pending.add(result);
      item.reply = value => settle('resolve', structuredClone(value));
      item.fail = error => settle('reject', error);
    } else {
      result.resolve({ accepted: id });
    }
    this.queue.push(item);
    this.ready.resolve();
    return result.promise;
  }

  async receive() {
    while (!this.closing && !this.queue.length) await this.ready.promise;
    if (this.closing) return null;
    const next = this.queue.shift();
    if (!this.queue.length) this.ready = Promise.withResolvers();
    return next;
  }

  interrupt() {
    this.closing = true;
    this.queue.length = 0;
    for (const result of this.pending) result.reject(Error('closed'));
    this.pending.clear();
    this.ready.resolve();
  }

  finish() {
    this.interrupt();
    this.stopped.resolve();
  }
}

export class Agent {
  tasks = new Map();
  receipts = new Map();
  queued = [];
  serial = 0;

  // Model calls get one operation per driver. Script calls get nested slots.
  driver() {
    return this.#context(++this.serial);
  }

  #context(driver) {
    const visible = new Map(this.tasks);
    const call = async (slot, tool, input) => {
      if (!aliases.includes(tool)) throw Error('unknown tool');
      const id = `${driver}/${slot}`;
      const args = JSON.stringify([tool, input]);
      const old = this.receipts.get(id);
      if (old) {
        if (old.args !== args) throw Error('conflict');
        return structuredClone(await old.result);
      }
      const { task, instance, ...body } = input;
      const owner = visible.get(task);
      if (!owner) throw Error('unknown');
      if (owner.instance === driver) throw Error('self');
      if (instance !== undefined && instance !== owner.instance) throw Error('stale');
      const payload = tool === 'invoke' ? body : body.message;
      const result = owner.accept(id, structuredClone(payload), tool);
      this.receipts.set(id, { args, result });
      return structuredClone(await result);
    };
    let slot = 0;
    const tools = {};
    for (const tool of aliases) tools[tool] = input => call(++slot, tool, input);
    return { driver, call, tools };
  }

  start(task, protocol) {
    if (this.tasks.has(task)) throw Error('in use');
    const owner = new Inbox(++this.serial, protocol);
    this.tasks.set(task, owner);
    const { tools } = this.#context(owner.instance);
    const context = {};
    runInNewContext(prelude, context)(1024, wire => {
      if (owner.closing) throw Error('closed');
      const { send } = JSON.parse(wire);
      if (send === undefined) throw Error('only agent.send modeled');
      this.queued.push({ task, text: send });
      return String(++this.serial);
    });
    owner.stopped.promise.then(() => {
      if (this.tasks.get(task) === owner) this.tasks.delete(task);
    });
    return { owner, tools, agent: context.agent };
  }
}

// Dynamically address methods without adding per-task tools to the role catalog.
export async function serve(owner, methods) {
  for (;;) {
    const item = await owner.receive();
    if (!item) return;
    try {
      const { method, args } = item.payload;
      if (!Object.hasOwn(methods, method)) throw Error('not exported');
      item.reply(await methods[method](args, item.id));
    } catch (error) {
      item.fail(error);
    }
  }
}
