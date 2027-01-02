// Single agent, one serialized host step per operation. IDs stand in for payloads.
// All calls start together and are detached unless explicitly marked foreground.
import assert from 'node:assert/strict';

export class Mailbox {
  mail = [];
  log = [];
  foreground = new Set();
  active = true;
  receipts = new Map();

  constructor(...calls) {
    this.live = new Set(calls);
  }

  get pending() {
    return this.mail.filter(m => m.to === 'model');
  }

  get quiet() {
    return !this.active && !this.pending.length;
  }

  get idle() {
    return this.quiet && !this.live.size;
  }

  post(to, tag, from = 'model') {
    assert(this.live.has(to), 'closed destination');
    this.mail.push({ to, tag, from });
  }

  notify(tag, owner) {
    for (const call of this.live) {
      if (!owner || owner === call) this.post(call, tag, 'host');
    }
  }

  position() {
    return this.mail.length;
  }

  input(tag, from = 'user') {
    assert(from === 'user' || this.live.has(from), 'closed sender');
    this.mail.splice(this.position(tag, from), 0, { to: 'model', tag, from });
    if (tag.startsWith('steer:')) this.notify(tag);
  }

  remove(message) {
    assert(this.mail.includes(message));
    this.mail.splice(this.mail.indexOf(message), 1);
  }

  withdraw(tag) {
    const message = this.pending.find(m => m.tag === tag);
    this.remove(message);
    this.notify(`withdrawn:${tag}`, message.from);
    if (this.quiet) this.notify('quiet');
  }

  commit(messages) {
    for (const m of messages) {
      this.remove(m);
      this.active = true;
      this.log.push(m.tag);
      if (m.from !== 'user') this.notify(`consumed:${m.tag}`, m.from);
    }
  }

  eligible() {
    return this.pending.filter(m => !this.active || m.tag.startsWith('steer:')).slice(0, 1);
  }

  pump() {
    if (!this.foreground.size) this.commit(this.eligible());
  }

  end() {
    assert(this.active && !this.foreground.size);
    this.log.push('end');
    this.active = false;
    if (this.quiet) this.notify('quiet');
  }

  finish(call) {
    assert(this.live.delete(call));
    this.foreground.delete(call);
    this.mail = this.mail.filter(m => m.to !== call);
    this.commit(this.pending.filter(m => m.from === call));
    this.log.push(`result:${call}`);
    this.active = true;
    this.notify(`done:${call}`);
  }

  take(call, tags) {
    const message = this.mail.find(m => m.to === call && tags.includes(m.tag));
    if (!message) return [];
    this.remove(message);
    return [message.tag];
  }

  // A positive decision and its receipt are one step. [] means would block.
  receive(call, key, ...tags) {
    assert(this.live.has(call), 'closed receiver');
    const id = JSON.stringify([call, key]);
    const prior = this.receipts.get(id);
    if (prior) {
      assert.deepEqual(prior.tags, tags);
      return prior.ready;
    }
    const ready = this.take(call, tags);
    if (ready.length) this.receipts.set(id, { tags, ready });
    return ready;
  }
}

// Control: add Fleet's model routing to the mailbox, without changing receives.
export class Routed extends Mailbox {
  position(tag, from) {
    if (from !== 'user' || tag.startsWith('steer:')) return this.mail.length;
    const before = this.mail.findIndex(m => m.to === 'model' && m.from !== 'user');
    return before < 0 ? this.mail.length : before;
  }

  eligible() {
    const steering = this.pending.filter(m => m.tag.startsWith('steer:'));
    if (steering.length) return steering;
    return this.active ? [] : this.pending.slice(0, 1);
  }
}

// No host notices in a call's inbox. Only directed data is consumed.
export class Select extends Routed {
  outcomes = new Map();

  notify(tag, owner) {
    if (owner) this.outcomes.set(tag, owner);
  }

  ready(call, tag) {
    if (tag === 'quiet') return this.quiet;
    if (tag.startsWith('done:')) return this.log.includes(`result:${tag.slice(5)}`);
    if (tag.startsWith('steer:')) {
      return this.log.includes(tag) || this.pending.some(m => m.tag === tag);
    }
    return this.outcomes.get(tag) === call;
  }

  take(call, tags) {
    const facts = tags.filter(tag => this.ready(call, tag));
    return [...super.take(call, tags), ...facts];
  }
}
