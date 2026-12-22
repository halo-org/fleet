import { createConnection } from 'node:net';

let path = process.argv[2] ?? `${process.env.FLEET_AGY_OWNER}.sock`;
if (process.argv[1]?.endsWith('/sh')) {
  if (process.argv.length !== 4 || process.argv[2] !== '-c' || process.argv[3] !== 'fleet-hook') process.exit(1);
  path = process.env.FLEET_AGY_HOOK;
}
const peer = createConnection(path);
process.stdin.pipe(peer).pipe(process.stdout);
peer.once('end', () => process.stdin.destroy());
