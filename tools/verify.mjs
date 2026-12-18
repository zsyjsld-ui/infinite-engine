// Run from any directory with Rust 1.85+, the wasm32 target and Node.js 22+.
// Linux also runs the local-only Python 3 fleet tests.
// Set CARGO_NET_OFFLINE=true to use a populated local Cargo cache.
import { spawnSync } from 'node:child_process';
import { readdirSync } from 'node:fs';
import { fileURLToPath } from 'node:url';

const root = fileURLToPath(new URL('../', import.meta.url));
const webTests = 'crates/infinite-client/web/tests';
const feature = 'infinite-server/webtransport';

function run(command, ...args) {
  console.log('\n>', command, ...args);
  const result = spawnSync(command, args, { cwd: root, stdio: 'inherit' });
  if (result.error) throw result.error;
  if (result.status !== 0) process.exit(result.status ?? 1);
}

function cargo(subcommand, ...args) {
  run('cargo', subcommand, '--locked', ...args);
}

run(process.execPath, '--test', 'crates/infinite-server/src/owner/health.test.mjs',
  'crates/infinite-server/src/owner/planning.test.mjs');
run(process.execPath, '--check', 'tools/fleet/browser.mjs');
run(process.execPath, '--check', 'tools/fleet/preview-world.mjs');
run(process.execPath, '--check', 'crates/infinite-server/src/owner/quick.mjs');
run(process.execPath, '--check', 'crates/infinite-server/src/owner/panel.mjs');
run(process.execPath, '--check', 'crates/infinite-server/src/owner/releases.mjs');
run(process.execPath, '--check', 'crates/infinite-server/src/owner/wizard.mjs');
run(process.execPath, '--check', 'crates/infinite-server/src/owner/pair.mjs');
if (process.platform === 'linux') run('python3', '-B', 'tools/fleet/test_fleet.py', '-v');
cargo('check', '--workspace', '--all-targets');
cargo('test', '-p', 'infinite-server', '--lib');
cargo('test', '-p', 'infinite-server', '--example', 'deploy_check');
cargo('test', '--release', '-p', 'infinite-server', '--example', 'deploy_check',
  'battle::', '--', '--ignored', '--test-threads=1');
cargo('check', '--workspace', '--all-targets', '--features', feature);
cargo('test', '--workspace', '--features', feature, '--no-fail-fast');
// Use the same location as the JS fixtures even if CARGO_TARGET_DIR is set.
cargo('build', '--release', '-p', 'infinite-client', '--target', 'wasm32-unknown-unknown', '--target-dir', 'target');

const tests = readdirSync(new URL('../' + webTests + '/', import.meta.url))
  .filter(name => name.endsWith('.test.mjs')).sort().map(name => webTests + '/' + name);
if (!tests.length) throw new Error('No browser bridge tests found');
run(process.execPath, '--test', ...tests);
