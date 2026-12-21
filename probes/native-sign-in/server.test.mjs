import assert from 'node:assert/strict';
import { test } from 'node:test';
import { setTimeout as delay } from 'node:timers/promises';
import { probe } from './server.mjs';

const path = '/providers/demo/sign-in';

async function setup(t, config = {}, lifetime) {
  const server = probe(lifetime);
  const base = await server.listen(0);
  t.after(() => server.close());
  async function api(route, method = 'GET', body, status = 200, version = '1') {
    const response = await fetch(base + route, {
      method,
      headers: {
        'content-type': 'application/json',
        ...(method === 'PUT' ? { 'if-none-match': '*' } : { 'if-match': `"${version}"` }),
      },
      body: JSON.stringify(body),
    });
    assert.equal(response.status, status);
    assert.equal(response.headers.get('cache-control'), 'no-store');
    const result = await response.json();
    if (route.startsWith(path))
      assert.doesNotMatch(JSON.stringify(result), /DEMO-42|Private diagnostic/);
    return result;
  }
  const url = 'oci://example.invalid/harness';
  const { sha256 } = await api('/plugin-previews', 'POST', { url });
  await api('/plugins/harness', 'PUT', { url, sha256 });
  const provider = { plugin: 'harness', config };
  const preview = await api('/provider-previews', 'POST', provider);
  assert.deepEqual(preview.requirements, { environment: true });
  await api(
    '/providers/demo',
    'PUT',
    { ...provider, capabilities: { workspaces: ['sprites'] } },
    400,
  );
  await api('/providers/demo', 'PUT', { ...provider, capabilities: { environment: 'sprites' } });
  return api;
}

async function poll(api, key, value) {
  for (let tries = 0; tries < 250; tries++) {
    const state = await api(path);
    if (state[key] === value) return state;
    await delay(25);
  }
  assert.fail(`No ${key}=${value}`);
}

test('only one code reaches the waiting CLI; the next CLI sees its sign-in', async (t) => {
  const api = await setup(t);
  await api(path, 'POST', { program: 'other' }, 400);
  await api(path, 'POST', undefined, 412, '0');
  assert.deepEqual(await api(path), { status: 'idle' });
  const { id } = await api(path, 'POST');
  await api(path, 'POST', undefined, 409);
  assert.deepEqual(await poll(api, 'needs_code', true), {
    id,
    status: 'pending',
    url: 'https://login.example.invalid/authorize',
    needs_code: true,
  });
  const endpoint = `${path}/${id}/code`;
  for (const code of ['', 'a\nb', 'x'.repeat(257), 'https://example.invalid'])
    await api(endpoint, 'POST', { code }, 400);
  const submitted = await api(endpoint, 'POST', { code: 'DEMO-42' });
  assert.deepEqual(submitted, { id, status: 'pending' });
  const complete = await poll(api, 'status', 'complete');
  assert.deepEqual(complete, { id, status: 'complete' });
  await api(endpoint, 'POST', { code: 'DEMO-42' }, 409);
  assert.deepEqual(await api('/connections'), []);
});

test('cancel stops the child, and a stale code cannot reach a new attempt', async (t) => {
  const api = await setup(t);
  const old = await api(path, 'POST');
  await poll(api, 'needs_code', true);
  await api(`${path}/${old.id}`, 'DELETE');
  await poll(api, 'status', 'cancelled');
  const { id } = await api(path, 'POST');
  await poll(api, 'needs_code', true);
  await api(`${path}/${old.id}/code`, 'POST', { code: 'DEMO-42' }, 409);
  await api(`${path}/${old.id}`, 'DELETE', undefined, 409);
  await api(`${path}/${id}/code`, 'POST', { code: 'wrong' });
  await poll(api, 'status', 'failed');
});

test('browser-only approval never accepts input', async (t) => {
  const api = await setup(t, { paste: false });
  const { id } = await api(path, 'POST');
  await poll(api, 'needs_code', false);
  await api(`${path}/${id}/code`, 'POST', { code: 'DEMO-42' }, 400);
  await poll(api, 'status', 'complete');
});

test('expiry does not need a polling client', async (t) => {
  const api = await setup(t, {}, 100);
  const { id } = await api(path, 'POST');
  await delay(250);
  assert.deepEqual(await poll(api, 'status', 'expired'), { id, status: 'expired' });
});
