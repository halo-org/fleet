import assert from 'node:assert/strict';
import { Mailbox, Routed, Select } from './host.mjs';
import { Waits } from './waits.mjs';

function* orders(steps) {
  if (!steps.length) yield [];
  for (const step of steps) {
    for (const rest of orders(steps.filter(s => s !== step))) yield [step, ...rest];
  }
}

function trace(Host, steps) {
  const h = new Host('a');
  h.end();
  for (const step of steps) {
    switch (step) {
      case 'send': h.input('x', 'a'); break;
      case 'user': h.input('u'); break;
      case 'finish': h.finish('a'); break;
      case 'pump': h.pump(); break;
      default: h.input(step);
    }
  }
  while (!h.idle) {
    assert(h.log.length < 16, 'stuck');
    h.pump();
    if (h.active && !h.eligible().length) h.end();
  }
  assert.equal(h.log.filter(e => e === 'x').length, 1);
  assert(h.log.indexOf('x') < h.log.indexOf('result:a'));
  return h.log.slice(1).join(' ');
}

let schedules = 0;
let different = 0;
for (const steps of orders(['send', 'user', 'steer:1', 'steer:2', 'pump', 'finish'])) {
  if (steps.indexOf('finish') < steps.indexOf('send')) continue;
  schedules++;
  const expected = trace(Select, steps);
  if (trace(Mailbox, steps) !== expected) different++;
  assert.equal(trace(Routed, steps), expected);
}
assert.equal(schedules, 360);
assert(different > 0);
console.log(`Model traces: ${different}/${schedules} differ; with Fleet routing: 0`);
for (const Host of [Mailbox, Select]) {
  console.log(Host.name, trace(Host, ['send', 'user', 'steer:1', 'steer:2', 'pump', 'finish']));
}

for (const Host of [Mailbox, Select]) {
  const h = new Host('a', 'b');
  h.input('x', 'a');
  h.input('y', 'b');
  h.input('z', 'a');
  h.input('u');
  h.input('steer:1');
  h.withdraw('z');
  assert.deepEqual(h.receive('a', 1, 'withdrawn:z'), ['withdrawn:z']);
  h.finish('a');
  assert.deepEqual(h.log, ['x', 'result:a']);
  assert.deepEqual(h.pending.map(m => m.tag).sort(), ['steer:1', 'u', 'y']);
  assert.throws(() => h.receive('a', 2, 'consumed:x'), /closed/);
  assert.throws(() => h.post('a', 'late'), /closed/);
  console.log(Host.name, 'flush only a; withdrawal, closed receipt and late post checked');
}

// Giving the model a selective take from a script is a policy change, even
// with a correctly routed queue. Compare it to ordinary parked intake.
for (const targeted of [false, true]) {
  const h = new Select('a');
  h.input('x', 'a');
  h.input('user');
  h.end();
  if (targeted) h.commit(h.pending.filter(m => m.from === 'a'));
  else h.pump();
  assert.equal(h.log.at(-1), targeted ? 'x' : 'user');
  assert.deepEqual(h.receive('a', 1, 'consumed:x'), targeted ? ['consumed:x'] : []);
  console.log(targeted ? 'Targeted model take:' : 'Parked intake:', h.log.at(-1));
}

// A worker asks a question and stays alive to take the answer. A user cuts in.
const duplex = new Select('worker');
duplex.input('question', 'worker');
duplex.input('user');
duplex.end();
duplex.pump();
assert.deepEqual(duplex.receive('worker', 0, 'consumed:question'), []);
duplex.end();
duplex.pump();
assert.deepEqual(duplex.receive('worker', 0, 'consumed:question'), ['consumed:question']);
assert.deepEqual(duplex.receive('worker', 1, 'answer'), []);
duplex.post('worker', 'later');
duplex.post('worker', 'answer');
const delivered = duplex.receive('worker', 1, 'answer');
assert.deepEqual(delivered, ['answer']);
// Restore the script before the receive, not the host. No second dequeue.
assert.deepEqual(duplex.receive('worker', 1, 'answer'), delivered);
assert.deepEqual(duplex.receive('worker', 2, 'answer'), []);
assert.deepEqual(duplex.receive('worker', 3, 'later'), ['later']);
duplex.finish('worker');
assert.deepEqual(duplex.log, ['end', 'user', 'end', 'question', 'result:worker']);
console.log('Duplex:', duplex.log.join(' '), '(private answer replayed)');

// All three commits precede the same read. Two observers, only one addressee.
const tags = ['answer', 'done:job', 'steer:1'];
for (const Host of [Routed, Select]) {
  const choices = new Set();
  for (const steps of orders(tags)) {
    const h = new Host('worker', 'job', 'watch');
    for (const step of steps) {
      if (step === 'answer') h.post('worker', step);
      if (step === 'done:job') h.finish('job');
      if (step === 'steer:1') h.input(step);
    }
    const first = h.receive('worker', 1, ...tags);
    choices.add(first.join('+'));
    assert.deepEqual(first, Host === Select ? tags : steps.slice(0, 1));
    const rest = h.receive('worker', 2, ...tags);
    assert.deepEqual(rest, Host === Select ? tags.slice(1) : steps.slice(1, 2));
    assert.deepEqual(h.receive('watch', 1, 'done:job'), ['done:job']);
    h.pump();
    assert.deepEqual(h.receive('watch', 2, 'steer:1'), ['steer:1']);
    assert.equal(h.log.at(-1), 'steer:1');
  }
  console.log(Host.name, 'first reads across 6 orders:', [...choices].join(', '));
}

for (const Host of [Routed, Select]) {
  const h = new Host('listener');
  h.end();
  assert(h.quiet && !h.idle);
  h.input('user');
  const ready = h.receive('listener', 1, 'quiet');
  assert.deepEqual(ready, Host === Select ? [] : ['quiet']);
  h.pump();
  h.end();
  assert.deepEqual(h.receive('listener', 2, 'quiet'), ['quiet']);
  h.finish('listener');
  assert(h.active && !h.idle);
  h.end();
  assert(h.idle);
  console.log(Host.name, 'quiet after new input:', ready.length > 0, '; full idle after final end');
}

for (const Host of [Routed, Select]) {
  const h = new Host('listener');
  h.input('steer:1');
  h.withdraw('steer:1');
  const wake = h.receive('listener', 1, 'steer:1');
  assert.deepEqual(wake, Host === Select ? [] : ['steer:1']);
  console.log(Host.name, 'steer after withdrawal:', wake.length > 0);
}

// f = foreground tasks.wait. b needs the model to consume x before it can finish.
for (const Host of [Routed, Select]) {
  for (const steps of orders(['f', 'a', 'b'])) {
    const h = new Host('f', 'a', 'b');
    h.foreground.add('f');
    h.input('x', 'b');
    h.input('user');
    const graph = new Waits(h);
    const next = { f: 'a', a: 'b', b: 'model' };
    const victims = [];
    for (const call of steps) {
      const tag = call === 'b' ? 'consumed:x' : `done:${next[call]}`;
      assert.deepEqual(h.receive(call, 1, tag), []);
      victims.push(...graph.register(call, 'all', next[call]));
    }
    h.pump();
    assert.deepEqual(h.log, []);
    assert.deepEqual(victims, ['f']);
    h.finish('f'); // conflict returned, not cancellation of the producer
    h.end();
    h.pump();
    assert.deepEqual(h.receive('b', 1, 'consumed:x'), []);
    h.end();
    h.pump();
    assert.deepEqual(h.receive('b', 1, 'consumed:x'), ['consumed:x']);
    h.finish('b');
    assert.deepEqual(h.receive('a', 1, 'done:b'), ['done:b']);
    h.finish('a');
    assert.deepEqual(h.log, ['result:f', 'end', 'user', 'end', 'x', 'result:b', 'result:a']);
  }
  console.log(Host.name, '6/6 indirect cycles released f; user before x; b and a finished');
}

for (const until of ['all', 'any']) {
  const h = new Select('f', 'a', 'escape');
  h.foreground.add('f');
  const graph = new Waits(h);
  assert.deepEqual(graph.register('a', 'all', 'model'), []);
  assert.deepEqual(graph.register('f', until, 'a', 'escape'), until === 'all' ? ['f'] : []);
  if (until === 'any') {
    h.input('user');
    assert.deepEqual(h.receive('f', 1, 'done:a', 'done:escape', 'steer:1'), []);
    h.input('steer:1');
    h.finish('escape');
    assert.deepEqual(h.receive('f', 1, 'done:a', 'done:escape', 'steer:1'), ['done:escape', 'steer:1']);
    h.pump();
    assert.deepEqual(h.log, ['result:escape']);
    h.finish('f');
    h.pump();
    assert.deepEqual(h.log, ['result:escape', 'result:f', 'steer:1']);
  }
}

const h = new Select('f', 'a', 'b');
h.foreground.add('f');
const graph = new Waits(h);
assert.deepEqual(graph.register('a', 'all', 'b'), []);
assert.deepEqual(graph.register('b', 'all', 'a'), ['b']);
assert.deepEqual(graph.register('f', 'all', 'model'), ['f']);
// Without a model edge an empty command inbox looks like independent progress.
assert.deepEqual(h.receive('b', 1, 'command'), []);
assert.deepEqual(graph.register('f', 'all', 'b'), []);
assert.deepEqual(graph.register('b', 'all', 'model'), ['f']);
console.log('Checked any/all escape, steer + finish, task cycle, direct and command waits');
