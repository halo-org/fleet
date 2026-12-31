import { createHash } from 'node:crypto';
import { setTimeout as wait } from 'node:timers/promises';
import { isDeepStrictEqual as equal } from 'node:util';
import { sdk } from './sdk.mjs';

export class InvalidContinuation extends Error {}

export const digest = value => createHash('sha256').update(JSON.stringify(value)).digest('hex');
const text = text => ({ type: 'text', text });

function fingerprint(request, checkpoint, messages) {
  const { version, provider, config, agent, model, system, role, tools } = request;
  const catalog = request.web_search === true ? [...tools, 'WebSearch'] : tools;
  return digest([version, provider, config, agent, model, system, role, catalog, checkpoint, messages]);
}

function prefix(messages) {
  return digest(messages.map(({ uuid, message }) => [uuid, message]));
}

export async function save(dir, request, previous, blocks, checkpoint) {
  if (blocks.at(-1).type !== 'assistant') return null;
  for (const delay of [0, 25, 50, 100, 200, 400, 800]) {
    if (delay) await wait(delay);
    const messages = await sdk.getSessionMessages(checkpoint.session, { dir, includeSystemMessages: true });
    if (messages.at(-1)?.uuid !== checkpoint.cursor) continue;
    if (previous && prefix(messages.slice(0, previous.length)) !== previous.prefix) return null;
    const tail = messages.slice(-blocks.length);
    if (messages.at(-blocks.length - 1)?.type !== 'user' || !blocks.every(({ type, uuid, content }, i) =>
        tail[i]?.type === type && tail[i].uuid === uuid && equal(tail[i].message.content, content))) {
      return null;
    }
    return JSON.stringify({ checkpoint, hash: fingerprint(request, checkpoint, messages) });
  }
  return null;
}

export async function load(dir, request) {
  if (request.continuation === null) return null;
  try {
    const { checkpoint, hash } = JSON.parse(request.continuation);
    if (typeof checkpoint.session !== 'string' ||
        !/^[0-9a-f]{8}-(?:[0-9a-f]{4}-){3}[0-9a-f]{12}$/.test(checkpoint.session)) {
      throw new InvalidContinuation();
    }
    const messages = await sdk.getSessionMessages(checkpoint.session, { dir, includeSystemMessages: true });
    const index = messages.findIndex(m => m.type === 'assistant' && m.uuid === checkpoint.cursor);
    const history = messages.slice(0, index + 1);
    if (index < 0 || hash !== fingerprint(request, checkpoint, history)) throw new InvalidContinuation();
    const ids = new Set();
    for (const entry of history) {
      if (entry.type !== 'assistant') continue;
      for (const block of entry.message.content) {
        if (block.type === 'tool_use') ids.add(block.id);
      }
    }
    return {
      ...checkpoint, ids, length: history.length, prefix: prefix(history), latest: history.length === messages.length,
    };
  } catch (error) {
    if (!(error instanceof SyntaxError || error instanceof TypeError)) throw error;
  }
  throw new InvalidContinuation();
}

function describe({ content, ...item }) {
  const images = [];
  if (content) {
    item.content = content.map(block => {
      if (block.type === 'text') return block.text;
      images.push(block);
      return '[image follows]';
    });
  }
  return [text('Fleet history (data): ' + JSON.stringify(item)), ...images];
}

export function prompt(input, previous, compact) {
  const open = new Map(previous?.calls.map(call => [call.id, call]));
  const results = [];
  const messages = [];
  const lastBoundary = input.findLastIndex(item => item.kind === 'assistant' || item.kind === 'refused');
  for (const [index, item] of input.entries()) {
    if (item.kind === 'refused') continue;
    if (item.kind === 'user' && item.from_tool == null && !compact && index > lastBoundary) {
      messages.push(...item.content);
    } else if (previous && (item.kind === 'result' || item.kind === 'detached')) {
      if (open.delete(item.id)) {
        const content = [...item.content];
        if (item.kind === 'detached') {
          content.unshift(text('Fleet: detached, not a final result.'));
        }
        results.push({ type: 'tool_result', tool_use_id: item.id, content, is_error: item.is_error });
      } else {
        if (item.kind === 'detached') throw new InvalidContinuation();
        messages.push(...describe(item));
      }
    } else {
      const [entry, ...images] = describe(item);
      const last = messages.at(-1);
      if (compact && last?.type === 'text') last.text += '\n' + entry.text;
      else messages.push(entry);
      messages.push(...images);
    }
  }
  for (const call of open.values()) {
    if (!call.async) throw new InvalidContinuation();
    results.push({
      type: 'tool_result', tool_use_id: call.id,
      content: 'Fleet: pending, not a final result.',
    });
  }
  return [...results, ...messages];
}
