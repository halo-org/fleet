// Offline wire fixture, not a Fleet plugin or an implementation of workspace I/O.
export function registry() {
  const backends = [
    { name: 'dev', plugin: 'machines', account: 'Team', version: '7', kind: 'isolated', trusted: true },
    { name: 'lab', plugin: 'machines', account: 'Personal', version: '8', kind: 'isolated', trusted: true },
    { name: 'unsigned', plugin: 'machines', version: '9', kind: 'isolated', trusted: true },
    { name: 'other', plugin: 'third-party', account: 'Team', version: '10', kind: 'isolated' },
    { name: 'helpers', plugin: 'agents', version: '11', kind: 'resolver', trusted: true },
    { name: 'local', plugin: 'host', version: '12', kind: 'directory', trusted: true },
  ];
  const records = new Map();
  const detached = new Set();
  let version = 12;
  let code = 'a'.repeat(64);
  const upgrade = 'b'.repeat(64);

  // Stand-ins for setup.requirements(config), not a schema property or an import check.
  function setup(plugin, config) {
    switch (plugin) {
      case 'tools': return { blobs: true, workspaces: true };
      case 'skills': return { blobs: true, skills: true, workspaces: true };
      case 'machines': return { credentials: true, http: ['https://machines.invalid'], workspaces: false };
      case 'model': return { workspaces: config.remote !== true && 'own' };
      case 'legacy': return undefined;
      default: throw new Error('Unknown plugin.');
    }
  }

  function eligible(backend) {
    return backend.trusted && backend.kind === 'isolated' && backend.account;
  }

  // Backend object identity models an incarnation, not its changing version. Each
  // fixture backend exports one concrete item and account stands for verified scope.
  function sameHome(slot, backend) {
    return slot?.backend === backend && slot.account === backend.account;
  }

  function preview({ plugin, config = {}, name }, component = code) {
    const requirements = setup(plugin, config);
    if (!requirements) return {};
    if (requirements.workspaces !== 'own') return { requirements };
    const current = records.get(name);
    const workspace_choices = backends
      .filter((b) => eligible(b) && b.name !== name)
      .map((b) => ({
        own: `${b.name}:default`, plugin: b.plugin, account: b.account,
        review: `${component[0]}-${b.version}-${b.account}-${b.epoch ?? 1}`,
        reuse: current?.plugin === plugin && sameHome(current.slot, b),
      }));
    return { requirements, workspace_choices };
  }

  function provider(name, body, component) {
    if (backends.some((b) => b.name === name)) throw new Error('Backend names are taken.');
    const { plugin, config = {}, capabilities = {} } = structuredClone(body);
    const { requirements, workspace_choices } = preview({ name, plugin, config }, component);
    const grant = capabilities.workspaces;
    let slot;
    if (Array.isArray(grant)) {
      if (!grant.every((n) => typeof n === 'string' && /^[\w-]{1,64}$/.test(n)))
        throw new Error('Expected role workspace namespaces.');
      if (grant.length && requirements?.workspaces === 'own')
        throw new Error('A provider requesting its own workspace cannot use role workspaces.');
    } else if (grant !== undefined) {
      const target = workspace_choices?.find((c) => c.own === grant?.own && c.review === grant.review);
      if (!target || Object.keys(grant).length !== 2)
        throw new Error('Workspace not approved or changed. Review access again.');
      const backend = backends.find((b) => `${b.name}:default` === target.own);
      // Fixture object identity stands in for a host-owned, disjoint ID. Never take one from JSON.
      slot = target.reuse ? records.get(name).slot : { backend, account: backend.account, opened: false };
    }
    return { name, plugin, config, capabilities, slot };
  }

  function publish(name, next) {
    const old = records.get(name)?.slot;
    if (old && old !== next?.slot) detached.add(old);
    if (next) records.set(name, { ...next, version: String(++version) });
    else records.delete(name);
  }

  function check(name, expected) {
    if (records.get(name)?.version !== expected) throw new Error('Provider changed.');
  }

  function approved(entry) {
    const grant = entry.capabilities.workspaces;
    return preview(entry).workspace_choices.some(
      (choice) => choice.reuse && choice.own === grant.own && choice.review === grant.review,
    );
  }

  function pluginPreview() {
    const providers = [];
    for (const record of records.values()) {
      if (record.plugin !== 'model') continue;
      const { requirements: proposed, workspace_choices } = preview(record, upgrade);
      providers.push({ name: record.name, current: preview(record).requirements, proposed, workspace_choices });
    }
    return { sha256: upgrade, imports: ['fleet:providers/workspace-access@0.0.0'], providers };
  }

  return {
    backends, detached, preview, pluginPreview,
    list() {
      const names = backends.map(({ name, plugin, version }) => ({ name, plugin, version }));
      const stored = Array.from(records.values(), ({ slot, ...entry }) => {
        if (slot && !approved(entry))
          return { ...entry, status: 'failed', error: 'Workspace approval expired. Review access again.' };
        return entry;
      });
      return structuredClone([...names, ...stored].map((entry) => ({ status: 'loaded', ...entry })));
    },
    put(name, body, expected) {
      check(name, expected);
      publish(name, provider(name, body, code));
    },
    remove(name, expected) {
      check(name, expected);
      publish(name);
    },
    upgrade({ sha256, providers = {} }) {
      if (sha256 !== upgrade) throw new Error('Wrong component.');
      const pending = [];
      for (const { name } of pluginPreview().providers) {
        const current = records.get(name);
        const replacement = Object.hasOwn(providers, name) && providers[name];
        if (replacement) check(name, replacement.version);
        const capabilities = replacement?.capabilities ?? current.capabilities;
        pending.push(provider(name, { ...current, capabilities }, upgrade));
      }
      code = upgrade;
      for (const entry of pending) publish(entry.name, entry);
    },
    open(name) {
      const current = records.get(name);
      if (!current?.slot) throw new Error('No workspace of its own.');
      if (!approved(current)) throw new Error('Workspace approval expired. Review access again.');
      current.slot.opened = true;
      return current.slot;
    },
    purge(slot) {
      if (!detached.has(slot)) throw new Error('Not detached.');
      if (!backends.some((b) => eligible(b) && sameHome(slot, b)))
        throw new Error('Original account unavailable. Keep for recovery.');
      detached.delete(slot);
    },
  };
}
