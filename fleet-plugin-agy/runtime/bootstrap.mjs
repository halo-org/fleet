import { spawnSync } from 'node:child_process';
import { createHash, randomBytes } from 'node:crypto';
import {
  closeSync, fsyncSync, lstatSync, mkdtempSync, openSync, readFileSync,
  readdirSync, renameSync, rmSync, writeFileSync,
} from 'node:fs';
import { resolve } from 'node:path';
import { pathToFileURL } from 'node:url';

class Unsafe extends Error {}

function syncDirectory(path) {
  const fd = openSync(path, 'r');
  try {
    fsyncSync(fd);
  } finally {
    closeSync(fd);
  }
}

async function readBundle() {
  const parts = [];
  let size = 0;
  for await (const bytes of process.stdin.iterator({ destroyOnReturn: false })) {
    size += bytes.length;
    if (size > 1024 * 1024) throw new Unsafe();
    parts.push(bytes);
    if (bytes.at(-1) === 10) return Buffer.concat(parts);
  }
  throw new Unsafe();
}

function stage(bundle) {
  const files = JSON.parse(bundle);
  const names = ['io.mjs', 'native.mjs', 'relay.mjs', 'worker.mjs'];
  if (Object.keys(files).length !== names.length || !names.every(name => typeof files[name] === 'string')) {
    throw new Unsafe();
  }
  if (/\s/.test(process.execPath) || Buffer.byteLength(process.execPath) > 250) throw new Unsafe();
  files.sh = `#!${process.execPath}\nimport('./relay.mjs');\n`;
  names.push('sh');
  const mode = name => name === 'sh' ? 0o700 : 0o600;
  const root = resolve('fleet-agy-' + createHash('sha256').update(JSON.stringify(files)).digest('hex'));
  if (!lstatSync(root, { throwIfNoEntry: false })) {
    const temp = mkdtempSync('.stage-');
    try {
      for (const name of names) {
        writeFileSync(`${temp}/${name}`, files[name], { mode: mode(name), flag: 'wx', flush: true });
      }
      syncDirectory(temp);
      renameSync(temp, root);
      syncDirectory('.');
    } finally {
      rmSync(temp, { recursive: true, force: true });
    }
  }
  const dir = lstatSync(root);
  if (dir.uid !== process.geteuid() || dir.mode !== 0o40700 || readdirSync(root).length !== names.length) {
    throw new Unsafe();
  }
  for (const name of names) {
    const path = `${root}/${name}`;
    const info = lstatSync(path, { throwIfNoEntry: false });
    const source = Buffer.from(files[name]);
    if (info?.uid !== process.geteuid() || info.mode !== (0o100000 | mode(name)) || info.nlink !== 1 ||
        info.size !== source.length || !readFileSync(path).equals(source)) throw new Unsafe();
  }
  return pathToFileURL(`${root}/worker.mjs`);
}

if (parseInt(process.versions.node) < 24) process.exit(1);
process.umask(0o077);
const bundle = await readBundle();
const shutdown = Promise.withResolvers();
for (const signal of ['SIGTERM', 'SIGINT', 'SIGHUP']) process.on(signal, () => shutdown.resolve(signal));
const owner = randomBytes(16).toString('hex');
let stop;
try {
  const lock = openSync('.', 'r');
  const result = spawnSync('python3', ['-I', '-S', '-c', process.argv[1]], {
    stdio: ['ignore', 'ignore', 'inherit', lock],
  });
  if (result.status !== 0) process.exit([2, 5, 6].includes(result.status) ? result.status : 4);
  const worker = await import(stage(bundle));
  stop = await worker.start(owner, lock);
} catch (error) {
  process.exit(error instanceof Unsafe ? 3 : 4);
}
process.stdout.write(owner);
if (!process.stdin.readableEnded) {
  process.stdin.once('end', shutdown.resolve);
  process.stdin.resume();
} else shutdown.resolve();
const reason = await shutdown.promise;
process.stdin.destroy();
await stop(reason);
