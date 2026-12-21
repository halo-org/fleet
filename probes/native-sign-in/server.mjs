import { createHash, randomUUID } from 'node:crypto';
import { once } from 'node:events';
import { readFileSync } from 'node:fs';
import { createServer } from 'node:http';
import { isDeepStrictEqual as equal } from 'node:util';
import { login, provision } from './harness.mjs';

const address = 'oci://example.invalid/harness';
const preview = {
  sha256: createHash('sha256')
    .update(readFileSync(new URL('harness.mjs', import.meta.url)))
    .digest('hex'),
  imports: ['fleet:providers/environment (simulated)'],
  schema: {
    properties: {
      paste: {
        type: 'boolean',
        title: 'Ask for a code',
        default: true,
        description: 'Offline demo. Use DEMO-42 or turn off to simulate browser-only approval.',
      },
    },
  },
};

function requireThat(condition, status = 400, message = 'Invalid request.') {
  if (!condition) throw Object.assign(new Error(message), { status });
}

// One slot per configured provider. The browser can recover it with a read, even
// if it lost the start response. Nothing is keyed by a role, agent or CLI name.
function signIn(config, lifetime) {
  let state = { status: 'idle' };
  let environment, active;
  function start() {
    requireThat(!active && state.status !== 'complete', 409, 'Check current sign-in.');
    environment ??= provision();
    const id = randomUUID();
    state = { id, status: 'pending' };
    const { promise, resolve } = Promise.withResolvers();
    const timer = setTimeout(() => stop('expired'), lifetime);
    const session = login(environment, config.paste ?? true, (update) => {
      state = { id, ...update };
      if (update.status !== 'pending') {
        clearTimeout(timer);
        active = null;
        resolve();
      }
    });
    active = { ...session, done: promise };
  }
  function stop(reason) {
    state = { id: state.id, status: 'pending' };
    active.stop(reason);
  }
  return {
    request(method, id, codePath, body) {
      if (!id && method === 'POST' && !body) start();
      else if (id) {
        requireThat(active && state.id === id, 409, 'Sign-in changed. Check its status.');
        if (method === 'DELETE' && !codePath && !body) stop('cancelled');
        else {
          requireThat(method === 'POST' && codePath && state.needs_code);
          requireThat(
            typeof body?.code === 'string' &&
              equal(body, { code: body.code }) &&
              /^[A-Za-z0-9._~#=-]{1,256}$/.test(body.code),
            400,
            'Enter only the short sign-in code.',
          );
          state = { id, status: 'pending' };
          active.code(body.code);
        }
      } else requireThat(method === 'GET' && !body);
      return state;
    },
    async close() {
      if (active) {
        stop('expired');
        await active.done;
      }
      environment?.remove();
    },
  };
}

// Minimal in-memory fixtures for Fleet Web's existing setup and review screens.
// No downloads, real plugins, Fleet database, admin session or external API.
export function probe(lifetime = 300_000) {
  const plugins = [{ name: 'sprites', status: 'loaded', source: 'bundled' }];
  const providers = [
    { name: 'sprites', plugin: 'sprites', status: 'loaded', environment_host: true },
  ];
  const slots = new Map();
  function route(method, path, headers, body) {
    if (method === 'GET') {
      if (path === '/providers') return providers;
      if (path === '/plugins') return plugins;
      if (path === '/connections' || path === '/roles') return [];
      if (path === '/agents') return { agents: [] };
    }
    if (method === 'POST' && path === '/plugin-previews') {
      requireThat(equal(body, { url: address }), 400, `Use ${address} in this demo.`);
      return preview;
    }
    const install = /^\/plugins\/([\w-]+)$/.exec(path);
    if (method === 'PUT' && install) {
      const name = install[1];
      requireThat(headers['if-none-match'] === '*' && !plugins.some((p) => p.name === name), 412);
      requireThat(equal(body, { url: address, sha256: preview.sha256 }));
      plugins.push({
        name,
        ...preview,
        url: address,
        status: 'loaded',
        source: 'installed',
        version: '1',
      });
      return null;
    }
    const create = /^\/providers\/([\w-]+)$/.exec(path);
    if ((method === 'POST' && path === '/provider-previews') || (method === 'PUT' && create)) {
      const { plugin, config, capabilities } = body ?? {};
      requireThat(plugins.some((p) => p.name === plugin && p.source === 'installed'));
      requireThat(
        equal(config, {}) ||
          (typeof config?.paste === 'boolean' && equal(config, { paste: config.paste })),
      );
      if (!create) return { requirements: { environment: true } };
      const name = create[1];
      requireThat(headers['if-none-match'] === '*' && !providers.some((p) => p.name === name), 412);
      requireThat(
        equal(capabilities, { environment: 'sprites' }),
        400,
        'Choose the demo environment provider.',
      );
      providers.push({
        name,
        plugin,
        config,
        capabilities,
        status: 'loaded',
        native_sign_in: true,
        version: '1',
      });
      slots.set(name, signIn(config, lifetime));
      return null;
    }
    const match = /^\/providers\/([\w-]+)\/sign-in(?:\/([\w-]+)(\/code)?)?$/.exec(path);
    requireThat(match && slots.has(match[1]), 404, 'Not available in the offline demo.');
    requireThat(headers['if-match'] === '"1"', 412, 'Provider changed. Reopen it.');
    return slots.get(match[1]).request(method, match[2], match[3], body);
  }
  const server = createServer(async (req, res) => {
    res.setHeader('cache-control', 'no-store');
    res.setHeader('read-revision', '1');
    res.setHeader('content-type', 'application/json');
    try {
      requireThat(req.headers.host === `127.0.0.1:${req.socket.localPort}`, 403);
      requireThat(!req.headers.origin || req.headers.origin === 'http://127.0.0.1:3300', 403);
      const path = req.url.split('?')[0];
      if (path === '/agents/subscription' && req.method === 'GET') {
        res.setHeader('content-type', 'text/event-stream');
        return res.write(': demo\n\n');
      }
      let raw = '';
      req.setEncoding('utf8');
      for await (const chunk of req) {
        raw += chunk;
        requireThat(raw.length <= 4096, 413);
      }
      const body = raw ? JSON.parse(raw) : undefined;
      requireThat(!raw || (body && req.headers['content-type'] === 'application/json'));
      res.end(JSON.stringify(route(req.method, path, req.headers, body)));
    } catch (error) {
      res.statusCode = error.status ?? (error instanceof SyntaxError ? 400 : 500);
      res.end(
        JSON.stringify({
          error: { message: error.status ? error.message : 'Demo request failed.' },
        }),
      );
    }
  });
  return {
    async listen(port) {
      server.listen(port, '127.0.0.1');
      await once(server, 'listening');
      return `http://127.0.0.1:${server.address().port}`;
    },
    async close() {
      server.close();
      server.closeAllConnections();
      await Promise.all([...slots.values()].map((slot) => slot.close()));
    },
  };
}

if (import.meta.main) {
  const demo = probe();
  console.log('Offline demo:', await demo.listen(13380));
  process.once('SIGINT', () => demo.close());
  process.once('SIGTERM', () => demo.close());
}
