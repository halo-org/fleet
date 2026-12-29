import { createHash } from 'node:crypto';
import { once } from 'node:events';
import { createServer } from 'node:net';

export const LIMIT = 16 * 1024 * 1024;

// The provider and agent digest locates the existing journal, including undelivered work.
export function canonical(value) {
  if (Array.isArray(value)) return '[' + value.map(canonical).join(', ') + ']';
  if (value && typeof value === 'object') {
    return '{' + Object.keys(value).sort().map(k => `${canonical(k)}: ${canonical(value[k])}`).join(', ') + '}';
  }
  return JSON.stringify(value).replace(/[\u007f-\uffff]/g, c => '\\u' + c.charCodeAt(0).toString(16).padStart(4, '0'));
}

export const digest = value => createHash('sha256').update(canonical(value)).digest('hex');
export class Stall extends Error {}

export function check(condition, message) {
  if (!condition) throw new Stall(message);
}

export function parse(bytes, source) {
  return JSON.parse(new TextDecoder('utf-8', { fatal: true }).decode(bytes), (_, value) => {
    if (typeof value === 'number') {
      check(Number.isFinite(value) && Math.abs(value) <= Number.MAX_SAFE_INTEGER, `unsafe number in ${source}`);
    }
    return value;
  });
}

export const packet = value => JSON.stringify(value) + '\n';

export async function* frames(input, source) {
  let parts = [];
  let size = 0;
  for await (const chunk of input.iterator({ destroyOnReturn: false })) {
    let start = 0;
    while (start < chunk.length) {
      const end = chunk.indexOf(10, start);
      const part = chunk.subarray(start, end < 0 ? chunk.length : end);
      size += part.length;
      check(size <= LIMIT, 'agy input too large');
      parts.push(part);
      if (end < 0) break;
      yield parse(Buffer.concat(parts), source);
      parts = [];
      size = 0;
      start = end + 1;
    }
  }
  if (size) yield parse(Buffer.concat(parts), source);
}

export async function listen(path, handle) {
  check(Buffer.byteLength(path) < 108, 'agy socket path too long');
  const clients = new Set();
  const server = createServer({ allowHalfOpen: true }, socket => {
    clients.add(socket);
    socket.on('error', () => socket.destroy());
    socket.once('close', () => clients.delete(socket));
    handle(socket);
  });
  server.maxConnections = 64;
  server.listen(path);
  await once(server, 'listening');
  return () => {
    server.close();
    for (const socket of clients) socket.destroy();
  };
}
