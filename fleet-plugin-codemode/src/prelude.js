// Defines the script globals and returns the log and the function that formats values as text.
((limit, enqueue) => {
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
  const { isInteger } = Number;
  globalThis.sleep = async (ms) => {
    if (!isInteger(ms) || ms < 0 || ms > 4294967295) {
      throw new RangeError("sleep takes an integer from 0 to 4294967295 milliseconds.");
    }
    return enqueue(ms);
  };
  const message = (text) => {
    if (typeof text !== "string") throw new TypeError("Message text must be a string.");
    return text;
  };
  const id = (value) => {
    if (typeof value !== "string") throw new TypeError("A message ID must be a string.");
    return value;
  };
  globalThis.agent = {
    send: async (text) => enqueue(stringify({ __proto__: null, send: message(text) })),
    edit: async (value, text) => enqueue(stringify({
      __proto__: null, edit: { __proto__: null, id: id(value), text: message(text) },
    })),
    withdraw: async (value) => enqueue(stringify({ __proto__: null, withdraw: id(value) })),
    consumed: async (value) => enqueue(stringify({ __proto__: null, consumed: id(value) })),
  };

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
