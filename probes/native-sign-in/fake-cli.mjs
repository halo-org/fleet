import { existsSync, writeFileSync } from 'node:fs';
import { setTimeout as wait } from 'node:timers/promises';

// The CLI owns its session. No credentials, SDK, browser or network.
if (process.argv[2] === 'status') process.exit(existsSync('.signed-in') ? 0 : 1);

console.error('Private diagnostic (must never reach Fleet Web)');
console.log('Open https://login.example.invalid/authorize');
if (process.argv[2] === 'code') {
  let input = '';
  for await (const chunk of process.stdin) input += chunk;
  if (input !== 'DEMO-42\n') process.exit(1);
} else {
  await wait(3000);
}
writeFileSync('.signed-in', 'demo', { mode: 0o600 });
