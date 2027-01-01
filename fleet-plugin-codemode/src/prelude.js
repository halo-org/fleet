((pause, message, write, find) => {
  delete globalThis.__pause;
  delete globalThis.__message;
  delete globalThis.__write;
  delete globalThis.__find;
  globalThis.tools ??= {};
  globalThis.search = (query, limit) => find(String(query ?? ''), Number(limit ?? 10));
  globalThis.sleep = async ms => {
    if (!Number.isInteger(ms) || ms < 0 || ms > 4294967295) {
      throw new RangeError('sleep takes an integer from 0 to 4294967295 milliseconds.');
    }
    return pause(ms);
  };
  const text = value => {
    if (typeof value !== 'string') throw new TypeError('Message text must be a string.');
    return value;
  };
  const id = value => {
    if (typeof value !== 'string') throw new TypeError('A message ID must be a string.');
    return value;
  };
  globalThis.agent = {
    send: async value => message({send: text(value)}),
    edit: async (key, value) => message({edit: {id: id(key), text: text(value)}}),
    withdraw: async key => message({withdraw: id(key)}),
    consumed: async key => message({consumed: id(key)}),
  };
  let length = 0;
  const format = value => {
    if (typeof value === 'string') return value;
    try {
      const json = JSON.stringify(value);
      if (json !== undefined) return json;
    } catch {}
    return String(value);
  };
  const log = (...values) => {
    const line = values.map(format).join(' ');
    length += line.length + 1;
    if (length > 1048576) throw new RangeError('The log is too long.');
    write(line);
  };
  globalThis.console = { log, info: log, warn: log, error: log };
})(__pause, __message, __write, __find);
