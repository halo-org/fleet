import { execFileSync } from 'node:child_process';
import { existsSync, realpathSync } from 'node:fs';
import { mkdir } from 'node:fs/promises';
import { isAbsolute, join } from 'node:path';
import { digest, InvalidContinuation, load, prompt } from './history.mjs';
import { check, StepError } from './proposals.mjs';
import { ContextTooLong } from './response.mjs';
import { loadSdk } from './sdk.mjs';
import { Session } from './session.mjs';

function executable() {
  const path = process.env.PATH.split(':').filter(isAbsolute).map(dir => join(dir, 'claude')).find(existsSync);
  check(path, `Claude Code ${CLAUDE_CODE_VERSION} not found on PATH`);
  const cli = realpathSync(path);
  const version = execFileSync(cli, ['--version'], { encoding: 'utf8', timeout: 10_000, killSignal: 'SIGKILL' });
  check(version.trim() === `${CLAUDE_CODE_VERSION} (Claude Code)`, `Expected Claude Code ${CLAUDE_CODE_VERSION}`);
  return cli;
}

let active;
let parked;
function discard() {
  clearTimeout(parked?.timer);
  parked?.session.close();
  parked = null;
}

async function generate(request, cli) {
  const { agent, instructions, continuation, input } = request;
  check(request.version === 2 && /^[0-9a-f]{32}$/.test(agent), 'Invalid Claude adapter request');
  const compact = instructions !== null;
  check(!compact || (!request.tools.length && continuation === null), 'Invalid summary request');
  const cwd = join(process.env.HOME, 'fleet', agent);
  await mkdir(cwd, { recursive: true, mode: 0o700 });
  const previous = await load(cwd, request);
  const key = previous && digest(request);
  if (key && key === parked?.key) {
    const { token, frames } = parked;
    await load(cwd, { ...request, continuation: token });
    for (const line of frames) process.stdout.write(line);
    return;
  }
  const content = prompt(input, previous, compact);
  let session = parked?.session;
  if (!previous || parked?.token !== continuation || !session.accepts(previous, input)) {
    discard();
    session = new Session(cwd, request, previous, cli);
  }
  active = session;
  clearTimeout(parked?.timer);
  parked = null;
  try {
    const frames = [];
    let size = 0;
    const emit = frame => {
      const line = JSON.stringify(frame) + '\n';
      size += Buffer.byteLength(line);
      check(size <= 32 * 1024 * 1024, 'Claude response too large');
      if (key) frames.push(line);
      process.stdout.write(line);
    };
    const end = await session.generate(request, previous, content, emit);
    emit(end);
    if (end.token && !session.closed) {
      parked = { session, token: end.token, key, frames, timer: setTimeout(discard, 30_000) };
    }
  } finally {
    active = null;
    if (!parked) session.close();
  }
}

function failure(error) {
  if (error instanceof InvalidContinuation) {
    return { type: 'error', kind: 'invalid_continuation', message: 'Claude session unavailable or incompatible' };
  }
  if (error instanceof ContextTooLong) {
    return { type: 'error', kind: 'context_too_long', message: 'Claude prompt too long' };
  }
  if (error instanceof StepError) return { type: 'error', kind: 'other', message: error.message };
  return { type: 'error', kind: 'other', message: 'Claude Code query failed' };
}

let cli;
process.stdin.once('end', () => process.exit());
process.on('exit', () => {
  active?.close();
  discard();
});
let parts = [];
for await (const bytes of process.stdin) {
  parts.push(bytes);
  if (bytes.at(-1) !== 10) continue;
  let request;
  try {
    request = JSON.parse(Buffer.concat(parts));
  } catch {
    process.exit(1);
  }
  parts = [];
  try {
    check(process.env.HOME?.startsWith('/'), 'Claude requires a private absolute HOME');
    if (!cli) {
      await loadSdk();
      cli = executable();
    }
    await generate(request, cli);
  } catch (error) {
    process.stdout.write(JSON.stringify(failure(error)) + '\n');
  }
  process.stdout.write('\0');
}
