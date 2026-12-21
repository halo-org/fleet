import assert from 'node:assert/strict';
import { test } from 'node:test';
import { registry } from './registry.mjs';

const model = { plugin: 'model' };
const choice = { own: 'dev:default', review: 'a-7-Team-1' };
const grant = (workspaces) => ({ ...model, capabilities: { workspaces } });
const version = (db, name) => db.list().find((p) => p.name === name).version;

test('setup distinguishes consumers, backends and plugins without setup', () => {
  const db = registry();
  for (const plugin of ['tools', 'skills']) {
    assert.equal(db.preview({ plugin }).requirements.workspaces, true);
    db.put(plugin, { plugin, capabilities: { workspaces: ['dev', 'helpers'] } });
    assert.throws(() => db.open(plugin), /No workspace/);
    assert.throws(() => db.put('bad', { ...grant(choice), plugin }), /not approved/);
  }
  assert.equal(db.preview({ plugin: 'machines' }).requirements.workspaces, false);
  assert.deepEqual(db.preview({ plugin: 'legacy' }), {});
  assert.deepEqual(db.preview({ ...model, config: { remote: true } }), { requirements: { workspaces: false } });
  const preview = db.preview(model);
  assert.equal(preview.requirements.workspaces, 'own');
  assert.deepEqual(preview.workspace_choices.map((entry) => entry.own), ['dev:default', 'lab:default']);
  db.put('one', { ...model, config: { workspaces: choice } });
  assert.throws(() => db.open('one'), /No workspace/);
});

test('only one exact, eligible, current target can be approved', () => {
  const db = registry();
  for (const bad of [true, 'own', null, ['dev'], { private: true }, { ...choice, id: '1' },
    { ...choice, config: {} }, { ...choice, role: ['dev'] }, { ...choice, review: 'a-8' },
    { own: 'other:default', review: 'a-10-Team-1' }, { own: 'helpers:parent', review: 'a-11' }])
    assert.throws(() => db.put('one', grant(bad)), /workspace/i);
});

test('rotation suspends access, not ownership; a different account starts fresh', () => {
  const db = registry();
  db.put('one', grant(choice));
  const home = db.open('one');
  const preview = () => db.preview({ ...model, name: 'one' }).workspace_choices[0];
  const approve = () => db.put('one', grant({ ...choice, review: preview().review }), version(db, 'one'));
  db.backends[0].epoch = 2;
  assert.throws(() => db.open('one'), /Review access/);
  assert.throws(() => db.put('two', grant(choice)), /Review access/);
  assert.equal(db.list().find((p) => p.name === 'one').status, 'failed');
  assert.equal(preview().reuse, true);
  approve();
  assert.equal(db.open('one'), home);
  db.backends[0].account = 'Different';
  assert.throws(() => db.open('one'), /Review access/);
  assert.equal(preview().reuse, false);
  approve();
  assert.notEqual(db.open('one'), home);
  assert.throws(() => db.purge(home), /recovery/);
  assert.ok(db.detached.has(home));
  db.backends[0].account = 'Team';
  db.purge(home);
  assert.equal(db.detached.size, 0);
});

test('one home per configured provider; detach, do not erase or reattach by name', () => {
  const db = registry();
  db.put('one', grant(choice));
  db.put('two', grant(choice));
  const home = db.open('one');
  assert.notEqual(home, db.open('two'));
  assert.throws(() => db.purge(home), /Not detached/);
  db.put('one', grant(choice), version(db, 'one'));
  assert.equal(db.open('one'), home);
  db.put('one', model, version(db, 'one'));
  assert.throws(() => db.open('one'), /No workspace/);
  assert.ok(db.detached.has(home));
  db.purge(home);
  db.put('one', grant(choice), version(db, 'one'));
  const next = db.open('one');
  assert.notEqual(next, home);
  db.remove('one', version(db, 'one'));
  db.put('one', grant(choice));
  assert.notEqual(db.open('one'), next);
  db.put('one', grant({ own: 'lab:default', review: 'a-8-Personal-1' }), version(db, 'one'));
  assert.equal(db.detached.size, 2);
  db.remove('one', version(db, 'one'));
  assert.equal([...db.detached].at(-1).opened, false);
});

test('new code cannot inherit old login access implicitly, even with identical needs', () => {
  const db = registry();
  db.put('one', grant(choice));
  db.put('two', grant(choice));
  const original = db.open('one');
  const { sha256 } = db.pluginPreview();
  const approve = (name) => ({ version: version(db, name), capabilities: { workspaces: { ...choice, review: 'b-7-Team-1' } } });
  const one = approve('one');
  assert.throws(() => db.upgrade({ sha256, providers: { one } }), /Review access/);
  assert.equal(db.open('one'), original);
  db.upgrade({ sha256, providers: { one, two: approve('two') } });
  assert.equal(db.open('one'), original);
  assert.throws(() => db.put('three', grant(choice)), /Review access/);
});
