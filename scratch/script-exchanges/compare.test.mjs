import assert from 'node:assert/strict';
import test from 'node:test';
import { setImmediate as drain } from 'node:timers/promises';
import { Agent, serve } from './host.mjs';
import { browser, startBrowser } from './browser.mjs';

// Fixed role tool: the provider, not Fleet, owns the session and its lifetime.
test('control: an ordinary browser tool works if a provider already owns the tab', async () => {
  const updates = [];
  const sessions = new Map([['tab1', browser(event => updates.push(event))]]);
  const tools = {
    browser({ session, method, args }, call) {
      const tab = sessions.get(session);
      if (!tab || !Object.hasOwn(tab, method)) throw Error('unavailable');
      return tab[method](args, call);
    },
  };
  await tools.browser({ session: 'tab1', method: 'open', args: { page: 'docs' } }, 'direct');
  await tools.browser({ session: 'tab1', method: 'open', args: { page: 'api' } }, 'nested/1');
  assert.equal(tools.browser({ session: 'tab1', method: 'back' }), 'docs');
  assert.deepEqual(updates.map(x => x.loading), ['docs', 'api']);
  sessions.delete('tab1');
  assert.throws(() => tools.browser({ session: 'tab1', method: 'read' }), /unavailable/);
});

for (const protocol of ['mail', 'invoke']) {
  const tool = protocol === 'mail' ? 'request' : 'invoke';
  const input = (method, args = {}, instance) => protocol === 'mail'
    ? { task: 'web', instance, message: { method, args } }
    : { task: 'web', instance, method, args };

  test(`${protocol}: plain model, two scripts, progress and a later model decision`, async () => {
    const host = new Agent();
    const session = startBrowser(host, protocol); // preconfigured starter, not model-authored JS
    const model = ({ tool, input }) => host.driver().call('direct', tool, input);
    const open = host.driver();
    const docs = input('open', { page: 'docs' });
    assert.deepEqual(await open.call('direct', tool, docs), { page: 'docs' });
    assert.deepEqual(await open.call('direct', tool, docs), { page: 'docs' });
    await assert.rejects(open.call('direct', tool, input('back')), /conflict/);

    const script = host.driver().tools;
    const [api, state] = await Promise.all([
      script[tool](input('open', { page: 'api' })),
      script[tool](input('read')),
    ]);
    assert.deepEqual(api, { page: 'api' });
    assert.deepEqual(state, { page: 'api', visits: 2 });
    assert.equal(await host.driver().tools[tool](input('back')), 'docs');
    await assert.rejects(model({ tool, input: input('toString') }), /not exported/);
    assert.equal(await model({ tool, input: input('download') }), 'pending');

    // End turn. Treat the queued messages as data, never as return values.
    const updates = host.queued.splice(0).map(x => JSON.parse(x.text));
    assert.deepEqual(updates, session.log);
    assert.deepEqual(updates.map(x => x.loading ?? x.question), ['docs', 'api', 'Save this page?']);
    const { request, instance } = updates[2];
    const decide = request => model({ tool, input: input('decide', { request, save: true }, instance) });
    await assert.rejects(decide(updates[0].request), /wrong question/);
    assert.equal(await decide(request), 'saved docs');
    await session.stop();

    const replacement = startBrowser(host, protocol);
    await assert.rejects(decide(request), /stale/);
    assert.deepEqual(await open.call('direct', tool, docs), { page: 'docs' });
    assert.deepEqual(await model({ tool, input: input('read') }), { page: 'blank', visits: 0 });
    assert.equal(host.queued.length, 0);
    await replacement.stop();
  });

  test(`${protocol}: closure fences admission, fails active + queued, pins old calls`, async () => {
    const host = new Agent();
    const { owner } = host.start('web', protocol);
    const old = host.driver();
    const a = old.tools[tool](input('open'));
    const active = await owner.receive();
    const b = old.tools[tool](input('read'));
    assert.equal(owner.queue.length, 1);
    owner.interrupt();
    assert.equal(active.reply('late'), false);
    await Promise.all([assert.rejects(a, /closed/), assert.rejects(b, /closed/)]);
    await assert.rejects(host.driver().tools[tool](input('read')), /closed/);
    assert.throws(() => host.start('web', protocol), /in use/);
    owner.finish();
    await owner.stopped.promise;
    const next = host.start('web', protocol).owner;
    await assert.rejects(old.tools[tool](input('read')), /closed/);
    assert.equal(next.queue.length, 0);
    next.finish();
  });
}

test('mail: two equal requests answered backwards; no next-event guessing', async () => {
  const host = new Agent();
  const { owner } = host.start('pool', 'mail');
  const message = { task: 'pool', message: 'work' };
  const first = host.driver().tools.request(message);
  const second = host.driver().tools.request(message);
  const a = await owner.receive();
  const b = await owner.receive();
  b.reply('second');
  assert.equal(await second, 'second');
  assert.equal(b.reply('duplicate'), false);
  a.reply('first');
  assert.equal(await first, 'first');
  owner.finish();
});

test('mail: send completes before receive, even if nobody ever handles it', async () => {
  const host = new Agent();
  const { owner } = host.start('busy', 'mail');
  const ack = await host.driver().tools.send({ task: 'busy', message: 'stop after this job' });
  assert.equal(owner.queue[0].id, ack.accepted);
  owner.finish();
  assert.equal(owner.queue.length, 0);
});

test('invoke: a busy serial handler cannot acknowledge a notification', async () => {
  const host = new Agent();
  const { owner } = host.start('busy', 'invoke');
  const gate = Promise.withResolvers();
  const running = serve(owner, { work: () => gate.promise, notify: () => 'ok' });
  const work = host.driver().tools.invoke({ task: 'busy', method: 'work' });
  const notified = host.driver().tools.invoke({ task: 'busy', method: 'notify' });
  await drain();
  assert.equal(owner.pending.size, 2);
  assert.equal(owner.queue.length, 1);
  gate.resolve('done'); // an independent release, NOT the queued notification
  assert.deepEqual(await Promise.all([work, notified]), ['done', 'ok']);
  owner.finish();
  await running;
});

test('a reply can reach a later caller that the service cannot address by name', async () => {
  const host = new Agent();
  const service = host.start('web', 'mail');
  const client = host.start('later', 'mail');
  const request = client.tools.request({ task: 'web', message: 'title' });
  const msg = await service.owner.receive();
  await assert.rejects(service.tools.send({ task: 'later', message: 'docs' }), /unknown/);
  msg.reply('docs');
  assert.equal(await request, 'docs');
  service.owner.finish();
  client.owner.finish();
});

test('dropping the sender wait does not recall an accepted operation', async () => {
  const host = new Agent();
  const { owner } = host.start('worker', 'mail');
  const sender = host.driver();
  const op = () => sender.call('one', 'request', { task: 'worker', message: 'click' });
  const stopWaiting = Promise.withResolvers();
  const view = Promise.race([op(), stopWaiting.promise]);
  stopWaiting.resolve('interrupted');
  assert.equal(await view, 'interrupted');
  const message = await owner.receive();
  message.reply('clicked');
  assert.equal(await op(), 'clicked');
  assert.equal(owner.queue.length, 0);
  owner.finish();
});
