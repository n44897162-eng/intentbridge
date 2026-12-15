import { spawnSync } from 'node:child_process';
import { existsSync } from 'node:fs';
import { resolve } from 'node:path';

const root = resolve(import.meta.dirname, '..');
// Run tsc through its JS entry point with the current node binary. Spawning
// node_modules/.bin/tsc directly works on POSIX (shebang script) but fails on
// Windows, where there is no extension-less executable (ENOENT surfaces as a
// null status that the loop below would mislabel as a type error).
const tsc = resolve(root, 'node_modules/typescript/bin/tsc');
const projects = [
  'packages/protocol',
  'packages/engine-wasm',
  'core/action-ir',
  'packages/web-core',
  'apps/web-runner',
  'apps/web-shell',
  'packages/editor-ui',
  'apps/web-extension',
];
let failed = false;
for (const project of projects) {
  const config = resolve(root, project, 'tsconfig.json');
  if (!existsSync(config)) continue;
  const result = spawnSync(process.execPath, [tsc, '-p', config, '--noEmit'], {
    cwd: root,
    stdio: 'inherit',
  });
  if (result.error) console.error(String(result.error));
  console.log(`${result.status === 0 ? 'ok  ' : 'FAIL'} typecheck ${project}`);
  if (result.status !== 0) failed = true;
}
process.exit(failed ? 1 : 0);
