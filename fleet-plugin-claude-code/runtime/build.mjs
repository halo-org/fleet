import assert from 'node:assert/strict';
import { execFileSync } from 'node:child_process';
import { createHash } from 'node:crypto';
import { readFileSync, readdirSync, writeFileSync } from 'node:fs';
import { createRequire, isBuiltin } from 'node:module';
import { join, resolve } from 'node:path';

process.chdir(process.argv[2]);
for (const file of readdirSync(import.meta.dirname)) {
  if (file.endsWith('.mjs')) writeFileSync(file, readFileSync(join(import.meta.dirname, file)));
}
const sources = process.env.FLEET_CLAUDE_CODE_NPM;
for (const file of ['package.json', 'package-lock.json']) {
  writeFileSync(file, readFileSync(join(sources ?? import.meta.dirname, file)));
}
execFileSync('npm', ['ci', '--ignore-scripts', '--omit=optional', '--include=dev', '--no-audit', '--no-fund',
  ...(sources ? ['--offline', '--cache=.npm'] : [])], { stdio: 'inherit' });

const require = createRequire(resolve('package.json'));
const sdk = '@anthropic-ai/claude-agent-sdk';
const { claudeCodeVersion } = require(`./node_modules/${sdk}/package.json`);
assert.equal(claudeCodeVersion, '2.1.353');
const { outputFiles: [bundle], metafile } = await require('esbuild-wasm').build({
  entryPoints: ['worker.mjs'], bundle: true, write: false, metafile: true,
  platform: 'node', target: 'node24', format: 'esm',
  define: { CLAUDE_CODE_VERSION: JSON.stringify(claudeCodeVersion) },
});
const [output] = Object.values(metafile.outputs);
for (const { path } of output.imports) assert(isBuiltin(path), `External module: ${path}`);

const packages = new Set();
for (const file of Object.keys(output.inputs)) {
  if (!file.startsWith('node_modules/')) continue;
  const [, name] = /^node_modules\/((?:@[^/]+\/)?[^/]+)\//.exec(file);
  assert.equal(file.lastIndexOf('node_modules/'), 0, `Review nested dependency: ${file}`);
  packages.add(name);
}
const notices = [];
for (const name of [...packages].sort()) {
  const dir = `node_modules/${name}`;
  const { version, license } = require(`./${dir}/package.json`);
  if (name === sdk) {
    assert.equal(version, '0.3.353', 'Review SDK terms before upgrading');
    assert.equal(license, 'SEE LICENSE IN README.md');
    notices.push('Proprietary SDK. Review Anthropic Commercial Terms before redistribution.');
  } else {
    assert(['MIT', 'ISC', 'BSD-3-Clause'].includes(license), `Review ${name} license: ${license}`);
  }
  const files = readdirSync(dir).filter(file => /^(license|notice|copying)(\.|$)/i.test(file)).sort();
  assert(files.some(file => /^license/i.test(file)), `Missing license: ${name}`);
  notices.push(`${name}@${version}`, ...files.map(file => readFileSync(join(dir, file), 'utf8')));
}
assert(packages.has(sdk) && packages.has('@modelcontextprotocol/sdk'));
const code = `/*! Third party notices\n${notices.join('\n').replaceAll('*/', '* /')}\n*/\n${bundle.text}`;
writeFileSync('adapter.mjs', code);
writeFileSync('adapter.sha256', createHash('sha256').update(code).digest('hex'));
