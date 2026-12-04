// Defines console and makes the clock and random numbers throw. Takes the most UTF-16 code units
// the log may hold, and returns the log's lines and the function that formats values as text.
((limit) => {
  const { construct } = Reflect;
  const unavailable = (what) => () => {
    throw new Error(`${what} not available because a run must be reproducible.`);
  };
  const now = unavailable("The current time is");
  const date = new Proxy(Date, {
    apply: now,
    construct: (target, values, newTarget) =>
      values.length === 0 ? now() : construct(target, values, newTarget),
  });
  Date.now = now;
  Date.prototype.constructor = date;
  globalThis.Date = date;
  Math.random = unavailable("Random numbers are");

  const lines = [];
  let length = 0;
  const { stringify } = JSON;
  const { toString } = Object.prototype;
  const format = (value) => {
    if (typeof value === "string") {
      return value;
    }
    try {
      const json = stringify(value);
      if (json !== undefined) {
        return json;
      }
    } catch {}
    try {
      return String(value);
    } catch {
      return toString.call(value);
    }
  };
  const log = (...values) => {
    const line = values.map(format).join(" ");
    length += line.length + 1;
    if (length > limit) {
      throw new RangeError("The log is too long.");
    }
    lines.push(line);
  };
  globalThis.console = { log, info: log, warn: log, error: log };
  return { lines, format };
});
