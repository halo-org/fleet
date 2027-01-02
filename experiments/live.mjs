// Runnable in-memory sketch: no persistence, security boundary or runtime integration.
import {test} from 'node:test';
import assert from 'node:assert/strict';

class Inbox {
  pending = [];
  changed = Promise.withResolvers();
  put(item) {
    this.pending.push(item);
    this.changed.resolve();
    this.changed = Promise.withResolvers();
  }
  async receive() {
    while (!this.pending.length) await this.changed.promise;
    return this.pending.shift();
  }
}

// Requests and one-way messages can share delivery; replies aren't new mail.
class Service extends Inbox {
  send(data) { this.put({data}); }
  request(data) {
    const {resolve, promise} = Promise.withResolvers();
    this.put({data,reply:resolve});
    return promise;
  }
}

// Simulates model-side inputs. Owner notifications can be accepted only by
// that owner, never by another script doing a receive(). Task results are
// ordinary events, not additional mailbox items.
class Model {
  queue = [];
  tasks = new Map();
  updates = new Inbox();
  events = [];
  notify(data) {
    const {resolve,promise} = Promise.withResolvers();
    this.updates.put({data, accepted:resolve});
    return promise;
  }
  start(name, promise) {
    const task = {done:false};
    this.tasks.set(name,task);
    task.ready = promise.then(value=>{
      this.events.push({name,value});
      task.done = true;
    });
  }
  async wait({all=[], messages=false}) {
    const tasks = all.map(n=>this.tasks.get(n));
    for (;;) {
      const running = tasks.filter(t=>!t.done);
      const item = messages && this.updates.pending.shift();
      if (item) {
        this.events.push({update:item.data});
        item.accepted();
      }
      if (item || (tasks.length && !running.length)) return;
      const wake = running.map(t=>t.ready);
      if (messages) wake.push(this.updates.changed.promise);
      await Promise.race(wake);
    }
  }
}

test('model task request, selective wait, and a script client share a stateful service',async()=>{
  const model = new Model();
  const browser = new Service();
  const run = (async()=>{
    let page = 'blank';
    for (;;) {
      const {data,reply} = await browser.receive();
      if (data.stop) return;
      if (data.navigate) {
        await model.notify('loading'); // require acceptance before proceeding
        page = data.navigate;
      }
      reply?.(page);
    }
  })();
  model.queue.push('user wants a different job');
  model.start('navigate',browser.request({navigate:'A'}));
  const client = browser.request({read:true});
  await model.wait({all:['navigate'],messages:true});
  assert.deepEqual(model.events,[{update:'loading'}]);
  await model.wait({all:['navigate']});
  assert.equal(await client,'A');
  assert.deepEqual(model.events,[{update:'loading'},{name:'navigate',value:'A'}]);
  assert.equal(model.queue.length,1);
  browser.send({stop:true});
  await run;
});

test('joining a job does not pull unrelated progress into the turn',async()=>{
  const model = new Model();
  model.notify('later');
  model.start('build',Promise.resolve(5));
  await model.wait({all:['build']});
  assert.deepEqual(model.events,[{name:'build',value:5}]);
  await model.wait({messages:true});
  assert.deepEqual(model.events.at(-1),{update:'later'});
});

test('a second request to a serial server cannot answer its in-flight question',async()=>{
  const server = new Service();
  const model = new Model();
  const approval = Promise.withResolvers();
  const run = (async()=>{
    const req = await server.receive();
    await model.notify('approve?');
    req.reply(await approval.promise);
  })();
  model.start('job',server.request('start'));
  await model.wait({messages:true});
  server.send('yes');
  await new Promise(setImmediate);
  assert.equal(server.pending.length,1);
  assert.equal(model.tasks.get('job').done,false);
  approval.resolve('yes'); // direct return path bypasses the queue
  await model.wait({all:['job']});
  await run;
  assert.deepEqual(model.events.at(-1),{name:'job',value:'yes'});
});

// No timeouts: let all runnable JS continuations drain, inspect, then release
// the blocked operation to verify that delivery really was the missing edge.
for (const policy of ['end-turn','join','accept']) test(`request with progress: ${policy}`,async()=>{
  const model = new Model();
  model.queue.push('next job');
  const worker = async()=>{
    await model.notify('progress');
    return 'work done';
  };
  model.start('job',worker());
  if (policy==='end-turn') model.events.push({user:model.queue.shift()});
  const wait = model.wait({all:['job'],messages:policy==='accept'});
  await new Promise(setImmediate);
  assert.equal(model.tasks.get('job').done,policy==='accept');
  assert.equal(model.queue.length,policy==='end-turn'?0:1);
  if (policy!=='accept') await model.wait({messages:true});
  await wait;
  assert.deepEqual(model.events.at(-1),{name:'job',value:'work done'});
});
