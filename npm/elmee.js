#!/usr/bin/env node
// Runs the elmee binary that npm installed for this platform.
const { spawnSync } = require('node:child_process');

const platform = `${process.platform}-${process.arch}`;
let binary;
try {
  binary = require.resolve(`@elmyx-labs/elmee-${platform}/elmee`);
} catch {
  console.error(`elmee: no prebuilt binary for ${platform}; see https://github.com/elmyx-labs/elmee#install`);
  process.exit(1);
}
const run = spawnSync(binary, process.argv.slice(2), { stdio: 'inherit' });
if (run.error) throw run.error;
if (run.signal) process.kill(process.pid, run.signal);
process.exit(run.status ?? 1);
