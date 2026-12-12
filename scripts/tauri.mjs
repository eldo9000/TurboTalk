// Wrapper for `npm run tauri ...`: `tauri dev` always merges tauri.dev.conf.json
// so dev builds get their own bundle identifier (separate TCC grants) and never
// collide with the installed app. Other subcommands pass through unchanged.
import { spawn } from 'node:child_process';
import { resolve } from 'node:path';

const projectRoot = resolve(new URL('..', import.meta.url).pathname);
const args = process.argv.slice(2);
if (args[0] === 'dev' && !args.some((a) => a === '--config' || a === '-c')) {
  args.push('--config', 'src-tauri/tauri.dev.conf.json');
}

const child = spawn(resolve(projectRoot, 'node_modules/.bin/tauri'), args, {
  cwd: projectRoot,
  stdio: 'inherit',
});
for (const signal of ['SIGINT', 'SIGTERM', 'SIGHUP']) {
  process.on(signal, () => child.kill(signal));
}
child.on('exit', (code, signal) => process.exit(signal ? 1 : (code ?? 1)));
