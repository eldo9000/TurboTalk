// Wrapper for `npm run tauri ...`: `tauri dev` always merges tauri.dev.conf.json
// so dev builds get their own bundle identifier (separate TCC grants) and never
// collide with the installed app. Other subcommands pass through unchanged.
import { spawn } from 'node:child_process';
import { fileURLToPath } from 'node:url';
import { resolve } from 'node:path';

const projectRoot = fileURLToPath(new URL('..', import.meta.url));
const args = process.argv.slice(2);
if (args[0] === 'dev' && !args.some((a) => a === '--config' || a === '-c')) {
  args.push('--config', 'src-tauri/tauri.dev.conf.json');
}

const child = spawn(process.execPath, [resolve(projectRoot, 'node_modules/@tauri-apps/cli/tauri.js'), ...args], {
  cwd: projectRoot,
  stdio: 'inherit',
});
for (const signal of ['SIGINT', 'SIGTERM', 'SIGHUP']) {
  process.on(signal, () => child.kill(signal));
}
child.on('exit', (code, signal) => process.exit(signal ? 1 : (code ?? 1)));
