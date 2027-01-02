// One outstanding wait per driver, at one revision. An edge to model means
// progress needs another model step (e.g. consumption of a pending self-send).
export class Waits {
  edges = new Map();

  constructor(host) {
    this.host = host;
  }

  blocked(withModel) {
    const blocked = new Set(this.edges.keys());
    if (withModel) blocked.add('model');
    let changed;
    do {
      changed = false;
      for (const [call, { until, targets }] of this.edges) {
        const stuck = target => blocked.has(target);
        const waits = until === 'all' ? targets.some(stuck) : targets.every(stuck);
        if (!waits && blocked.delete(call)) changed = true;
      }
    } while (changed);
    return blocked;
  }

  register(call, until, ...targets) {
    this.edges.set(call, { until, targets });
    const foreground = this.host.foreground;
    const reject = this.blocked(false).has(call)
      ? [call]
      : [...this.blocked(true)].filter(id => foreground.has(id));
    for (const victim of reject) this.edges.delete(victim);
    return reject;
  }
}
