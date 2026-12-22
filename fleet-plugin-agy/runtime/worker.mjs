import { createHash, randomBytes } from 'node:crypto';
import {
  closeSync, existsSync, fsyncSync, openSync, readFileSync, renameSync, statSync, unlinkSync, writeFileSync,
} from 'node:fs';
import { resolve } from 'node:path';
import { check, frames, LIMIT, listen, packet, parse, Stall } from './io.mjs';
import { Job } from './native.mjs';

class LaunchError extends Error {}

// The provider and agent digest locates the existing journal, including undelivered work.
function canonical(value) {
  if (Array.isArray(value)) return '[' + value.map(canonical).join(', ') + ']';
  if (value && typeof value === 'object') {
    return '{' + Object.keys(value).sort().map(k => `${canonical(k)}: ${canonical(value[k])}`).join(', ') + '}';
  }
  return JSON.stringify(value).replace(/[\u007f-\uffff]/g, c => '\\u' + c.charCodeAt(0).toString(16).padStart(4, '0'));
}

const digest = value => createHash('sha256').update(canonical(value)).digest('hex');

function save(key, state) {
  const data = packet(state);
  check(Buffer.byteLength(data) <= 2 * LIMIT, 'agy journal too large');
  writeFileSync(`${key}.tmp`, data, { flush: true });
  renameSync(`${key}.tmp`, `${key}.json`);
  const fd = openSync('.', 'r');
  try {
    fsyncSync(fd);
  } finally {
    closeSync(fd);
  }
}

function confirmSteering(key, id) {
  const path = `${key}.steer`;
  check(existsSync(path) && statSync(path).size <= 128 && readFileSync(path, 'utf8').trim() === id,
    `Check for interruption before steering. Confirm ${id} in ${path}`);
  unlinkSync(path);
}

const live = new Map();
const tasks = new Map();
let stopping = false;

function schedule(key, run) {
  const previous = tasks.get(key) ?? Promise.resolve();
  const task = previous.then(run, run).finally(() => {
    if (tasks.get(key) === task) tasks.delete(key);
  });
  tasks.set(key, task);
  return task;
}

async function close(key, job) {
  if (live.get(key) === job) {
    live.delete(key);
    await job.close();
  }
}

async function step(key, request, preview) {
  check(!stopping, 'agy worker stopping');
  const { context, token, messages, result } = request;
  const path = `${key}.json`;
  const home = resolve(key);
  const scope = digest(['acp', context]);
  const id = digest(request);
  for (const { text } of messages) {
    check(text.trim(), 'empty agy input');
    check(!/\/(plan|learn|usage)/i.test(text), 'agy ACP cannot disable slash commands');
  }
  let job = live.get(key);
  let session = null;
  let initial;
  let state;
  if (existsSync(path)) {
    check(statSync(path).size <= 2 * LIMIT, 'agy journal too large');
    state = parse(readFileSync(path), 'agy journal');
  } else {
    check(!existsSync(home), 'missing agy journal');
  }
  const previous = state?.response;
  if (previous?.type === 'ready' && state.request !== id && token === null) {
    check(messages.length && !result, 'expected initial agy input');
    if (job) await close(key, job);
    job = null;
    save(key, { opening: true });
  } else if (previous) {
    check(state.scope === scope, 'agy context changed; reconcile the previous session');
    session = state.session;
    const { call } = previous;
    if (call) {
      check(job?.session === session && job.holding(call),
        'lost agy callback; reconcile the committed tool and native session');
    }
    if (state.request === id) return previous;
    check(previous.token === token, 'stale or divergent agy request');
    if (previous.type === 'ready') {
      check(!result && previous.session === session, 'unexpected initial result');
      initial = state.initial;
    } else if (call) {
      check(result?.id === call.id, 'missing or mismatched Fleet result');
    } else {
      check(!job && !result && messages.length, 'expected a new agy task');
    }
    if ((initial || call) && messages.length) {
      check(messages.every(message => !message.images.length), 'agy steering only supports text');
      confirmSteering(key, id);
    }
  } else {
    check(!state || state.opening, 'interrupted agy generation; reconcile native and Fleet history');
    check(!job && !result && messages.length && token === null, 'missing agy session state');
    save(key, { opening: true });
  }

  state = { scope, session, request: id };
  const deadline = setTimeout(() => job.fail(), 540_000);
  try {
    if (!job) {
      check(!stopping, 'agy worker stopping');
      job = new Job(home, context);
      live.set(key, job);
      const launch = setTimeout(() => job.fail(), 60_000);
      try {
        await job.start(session);
      } catch (error) {
        if (error instanceof Stall) throw error;
        throw new LaunchError(`could not initialize agy: ${error.code ?? error.name}`);
      } finally {
        clearTimeout(launch);
      }
      job.timer = setTimeout(() => job.fail(), 1_800_000);
      job.exited.then(() => schedule(key, () => close(key, job)));
      state.session = job.session;
    }
    if (!job.images) {
      check(!result?.images.length && (initial ?? messages).every(message => !message.images.length),
        'agy ACP does not support image prompts');
    }
    const next = randomBytes(32).toString('hex');
    let response;
    if (!session) {
      state.initial = messages;
      response = { type: 'ready', token: next, session: job.session };
    } else {
      if (initial || result) {
        for (const { text } of messages) job.steering.push(text);
      }
      save(key, state);
      const output = await job.advance(result, initial ?? messages, preview);
      response = { type: 'segment', token: next, ...output };
      if (!response.call) await close(key, job);
    }
    save(key, { ...state, response });
    return response;
  } catch (error) {
    if (job) await close(key, job);
    throw error;
  } finally {
    clearTimeout(deadline);
  }
}

async function handle(socket) {
  let response;
  let size = 0;
  const preview = text => {
    const data = packet({ type: 'text', text });
    size += Buffer.byteLength(data);
    if (socket.writable && size <= LIMIT) socket.write(data);
  };
  const timer = setTimeout(() => socket.destroy(), 30_000);
  try {
    const { value: request } = await frames(socket, 'Fleet request').next();
    clearTimeout(timer);
    const { provider, agent } = request.context;
    const key = digest([provider, agent]);
    response = await schedule(key, () => step(key, request, preview));
  } catch (error) {
    response = {
      type: error instanceof LaunchError ? 'retry' : 'stall',
      message: error instanceof Stall || error instanceof LaunchError ? error.message :
        `agy worker ${error.code ?? error.name}; check session state`,
    };
  } finally {
    clearTimeout(timer);
  }
  if (socket.writable) socket.end(packet(response));
}

export async function start(owner) {
  const disconnect = await listen(`${owner}.sock`, handle);
  return async () => {
    stopping = true;
    disconnect();
    for (const job of live.values()) job.fail();
    await Promise.allSettled(tasks.values());
    await Promise.all(Array.from(live, ([key, job]) => close(key, job)));
  };
}
