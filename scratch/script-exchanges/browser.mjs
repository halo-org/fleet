import { serve } from './host.mjs';

// Deterministic stand-in for one open tab. Each service keeps its own history.
export function browser(report) {
  const history = ['blank'];
  let prompt;
  return {
    async open({ page }, request) {
      await report({ request, loading: page });
      history.push(page);
      return { page };
    },
    back() {
      if (history.length > 1) history.pop();
      return history.at(-1);
    },
    read() {
      return { page: history.at(-1), visits: history.length - 1 };
    },
    async download(_, request) {
      if (prompt) throw Error('already pending');
      prompt = { request, page: history.at(-1) };
      await report({ ...prompt, question: 'Save this page?' });
      return 'pending'; // Free the foreground turn and the serial receiver.
    },
    decide({ request, save }) {
      if (!prompt || request !== prompt.request) throw Error('wrong question');
      const page = prompt.page;
      prompt = null;
      return save ? `saved ${page}` : 'discarded';
    },
  };
}

// Mailbox policy belongs to this script. It could instead batch or defer replies.
async function receiveLoop(owner, handle) {
  for (;;) {
    const msg = await owner.receive();
    if (!msg) return;
    try {
      const result = await handle(msg.payload, msg.id);
      msg.reply?.(result);
    } catch (error) {
      if (!msg.fail) throw error;
      msg.fail(error);
    }
  }
}

export function startBrowser(host, protocol) {
  const log = [];
  const sink = host.start('metrics', protocol).owner;
  const append = event => log.push(event);
  const metrics = protocol === 'mail'
    ? receiveLoop(sink, append)
    : serve(sink, { append });

  const { owner, tools, agent } = host.start('web', protocol);
  const tab = browser(async event => {
    const update = { instance: owner.instance, ...event };
    await agent.send(JSON.stringify(update));
    if (protocol === 'mail') {
      await tools.send({ task: 'metrics', message: update });
    } else {
      await tools.invoke({ task: 'metrics', method: 'append', args: update });
    }
  });
  const web = protocol === 'mail'
    ? receiveLoop(owner, ({ method, args }, id) => {
        if (!Object.hasOwn(tab, method)) throw Error('not exported');
        return tab[method](args, id);
      })
    : serve(owner, tab);

  return {
    log,
    instance: owner.instance,
    async stop() {
      owner.interrupt();
      await web;
      owner.finish();
      sink.interrupt();
      await metrics;
      sink.finish();
    },
  };
}
