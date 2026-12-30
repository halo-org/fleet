import { createConnection } from 'node:net';

let path = process.argv[2] ?? `${process.env.FLEET_AGY_OWNER}.sock`;
if (process.argv[1]?.endsWith('/sh')) {
  if (process.argv.length !== 4 || process.argv[2] !== '-c' || process.argv[3] !== 'fleet-hook') process.exit(1);
  path = process.env.FLEET_AGY_HOOK;
}
const peer = createConnection(path);
if (process.env.FLEET_AGY_OWNER) {
  peer.on('error', error => {
    if (error.code === 'ENOENT') process.exit(10);
    if (error.code === 'ECONNREFUSED') process.exit(11);
    if (error.code === 'ECONNRESET' || error.code === 'EPIPE') process.exit(12);
    process.exit(1);
  });
}
process.stdin.pipe(peer).pipe(process.stdout);
peer.once('end', () => process.stdin.destroy());
