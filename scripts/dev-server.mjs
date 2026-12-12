import { execFileSync, spawn } from 'node:child_process';
import { resolve } from 'node:path';
import { DEV_PORT } from './dev-port.mjs';

const projectRoot = resolve(new URL('..', import.meta.url).pathname);
const port = String(DEV_PORT);

function listeningPids() {
  try {
    return execFileSync('lsof', ['-tiTCP:' + port, '-sTCP:LISTEN', '-P'], {
      encoding: 'utf8',
    }).trim().split(/\s+/).filter(Boolean);
  } catch {
    return [];
  }
}

for (const pid of listeningPids()) {
  let command = '';
  try {
    command = execFileSync('ps', ['-p', pid, '-o', 'command='], { encoding: 'utf8' });
  } catch {
    continue;
  }

  // Never kill an unrelated service that happens to use the development port.
  if (command.includes(projectRoot) && command.includes('vite')) {
    try { process.kill(Number(pid), 'SIGTERM'); } catch { /* already gone */ }
  }
}

const vite = spawn(resolve(projectRoot, 'node_modules/.bin/vite'), process.argv.slice(2), {
  cwd: projectRoot,
  stdio: 'inherit',
});

for (const signal of ['SIGINT', 'SIGTERM', 'SIGHUP']) {
  process.on(signal, () => vite.kill(signal));
}

vite.on('exit', (code, signal) => {
  process.exit(signal ? 1 : (code ?? 1));
});
