import { spawn } from 'node:child_process';
import { mkdtempSync, rmSync } from 'node:fs';
import { tmpdir } from 'node:os';
import { join } from 'node:path';
import { fileURLToPath } from 'node:url';

const cli = fileURLToPath(new URL('fake-cli.mjs', import.meta.url));

// Stand-in for a workspace provider's dedicated environment, NOT a sandbox.
// No choice of program, command line, directory or environment from HTTP.
export function provision() {
  const home = mkdtempSync(join(tmpdir(), 'fake-sprite-'));
  const run = (action) =>
    spawn(process.execPath, [cli, action], {
      cwd: home,
      env: { HOME: home },
      stdio: ['pipe', 'pipe', 'ignore'],
    });
  return {
    login: (paste) => run(paste ? 'code' : 'browser'),
    status: () => run('status'),
    remove: () => rmSync(home, { recursive: true, force: true }),
  };
}

// Plugin side: recognize only the expected challenge. Never forward a transcript.
export function login(environment, paste, publish) {
  const child = environment.login(paste);
  let stopped;
  const checkingTimeout = 5000;
  let checking;
  let prompt = '';
  child.on('error', () => stop('failed'));
  child.stdin.on('error', () => stop('failed'));
  child.stdout.setEncoding('utf8').on('data', (chunk) => {
    if (stopped || prompt === null) return;
    prompt += chunk;
    if (prompt.length > 1024) return stop('failed');
    if (!prompt.includes('\n')) return;
    const match = /^Open (https:\/\/login\.example\.invalid\/authorize)\n/.exec(prompt);
    if (!match) return stop('failed');
    prompt = null;
    publish({ status: 'pending', url: match[1], needs_code: paste });
  });
  child.on('close', () => {
    // Cancellation can race a successful login. Ask a fresh CLI in the same home.
    checking = environment.status();
    const timeout = setTimeout(() => checking.kill('SIGKILL'), checkingTimeout);
    checking.on('error', () => (stopped = 'failed'));
    checking.on('close', (code) => {
      clearTimeout(timeout);
      publish({ status: code === 0 ? 'complete' : (stopped ?? 'failed') });
    });
  });
  function stop(reason) {
    stopped ??= reason;
    if (!checking) child.kill('SIGKILL');
  }
  return { code: (value) => child.stdin.end(`${value}\n`), stop };
}
