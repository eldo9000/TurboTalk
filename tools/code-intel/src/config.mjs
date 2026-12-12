// Finds which repository to index and the Tauri apps inside it.
//
// A repository may hold a `code-intel.json` at its root:
//   { "apps": [{ "name", "frontendSrc", "crateSrc", "handlerFile"? }], "layers": [...] }
// Without one, every tracked `tauri.conf.json` marks an app: its folder is the
// crate (`src-tauri`), the frontend is `src` next to it. That covers Flicker
// (`app/`), TurboTalk (repo root) and LibreWin-OS (`apps/*/`).

import fs from 'node:fs';
import path from 'node:path';
import { execFileSync } from 'node:child_process';
import { fileURLToPath } from 'node:url';

/** The repository this tool itself lives in (its own checkout). */
export const TOOL_REPO = path.resolve(path.dirname(fileURLToPath(import.meta.url)), '../../..');

function gitToplevel(dir) {
  try {
    return execFileSync('git', ['rev-parse', '--show-toplevel'], { cwd: dir, encoding: 'utf8', stdio: ['ignore', 'pipe', 'ignore'] }).trim();
  } catch {
    return null;
  }
}

function tracked(root, pathspecs) {
  const out = execFileSync('git', ['ls-files', '--cached', '--others', '--exclude-standard', '--', ...pathspecs], {
    cwd: root,
    encoding: 'utf8',
    maxBuffer: 16 * 1024 * 1024,
  });
  return out.split('\n').filter((f) => f && !f.includes('/node_modules/') && !f.includes('/target/'));
}

/**
 * Root to index: CODE_INTEL_ROOT, then FLICKER_REPO_ROOT (older name), then
 * the git repo of the working directory when it holds a Tauri app, then this
 * tool's own repository.
 */
export function resolveRoot(cwd = process.cwd()) {
  const fromEnv = process.env.CODE_INTEL_ROOT ?? process.env.TURBOTALK_REPO_ROOT ?? process.env.FLICKER_REPO_ROOT;
  if (fromEnv) return path.resolve(fromEnv);
  const top = gitToplevel(cwd);
  if (top && (fs.existsSync(path.join(top, 'code-intel.json')) || detectApps(top).length)) return top;
  return TOOL_REPO;
}

/** Dependency crate names from a Cargo.toml ([dependencies] tables), underscored. */
export function cargoDependencies(file) {
  if (!fs.existsSync(file)) return [];
  const names = [];
  let inDeps = false;
  for (const line of fs.readFileSync(file, 'utf8').split('\n')) {
    const t = line.trim();
    if (t.startsWith('[')) {
      inDeps = /^\[(target\.[^\]]*\.)?(dev-|build-)?dependencies\]$/.test(t);
      const table = /^\[(?:target\.[^\]]*\.)?(?:dev-|build-)?dependencies\.([A-Za-z0-9_-]+)\]$/.exec(t);
      if (table) names.push(table[1].replace(/-/g, '_'));
      continue;
    }
    const m = inDeps && /^([A-Za-z0-9_-]+)\s*=/.exec(t);
    if (m) names.push(m[1].replace(/-/g, '_'));
  }
  return [...new Set(names)];
}

/** Apps found from tracked tauri.conf*.json files, one per crate folder. */
export function detectApps(root) {
  const seen = new Map();
  for (const conf of tracked(root, ['*tauri.conf.json', '*tauri.conf.*.json'])) {
    const crateDir = path.posix.dirname(conf);
    if (seen.has(crateDir)) continue;
    const appDir = path.posix.dirname(crateDir);
    const rel = (p) => (appDir === '.' ? p : `${appDir}/${p}`);
    if (!fs.existsSync(path.join(root, crateDir, 'src'))) continue;
    seen.set(crateDir, {
      externalCrates: cargoDependencies(path.join(root, crateDir, 'Cargo.toml')),
      name: appDir === '.' ? path.basename(root) : path.posix.basename(appDir),
      appDir,
      frontendSrc: rel('src'),
      crateSrc: `${crateDir}/src`,
      handlerFile: `${crateDir}/src/lib.rs`,
    });
  }
  return [...seen.values()].sort((a, b) => a.name.localeCompare(b.name));
}

/** `{ root, apps, layers }` for a repository. */
export function loadRepoConfig(root) {
  const file = path.join(root, 'code-intel.json');
  const cfg = fs.existsSync(file) ? JSON.parse(fs.readFileSync(file, 'utf8')) : {};
  let found = cfg.apps ?? detectApps(root);
  // No Tauri app found: assume the TurboTalk layout (src + src-tauri/src at the root).
  if (!found.length) found = [{ name: path.basename(root), appDir: '.', frontendSrc: 'src', crateSrc: 'src-tauri/src' }];
  const apps = found.map((a) => ({
    appDir: a.appDir ?? path.posix.dirname(a.frontendSrc),
    handlerFile: a.handlerFile ?? `${a.crateSrc}/lib.rs`,
    ...a,
  }));
  return { root, apps, layers: cfg.layers ?? [] };
}

/**
 * Where the Svelte/acorn parsers load from: this tool's repository (Flicker's
 * `app/`, the versions the tool is tested with) when installed, else the
 * app's own node_modules. Parsers load once per process, so one choice holds
 * for every app; an app's older acorn-typescript can fail on valid TS.
 */
export function parserDirFor(root, app) {
  // TurboTalk's frontend lives at the repo root, so its node_modules are the tool's.
  const tool = TOOL_REPO;
  if (fs.existsSync(path.join(tool, 'node_modules', 'svelte'))) return tool;
  const own = path.join(root, app.appDir);
  if (fs.existsSync(path.join(own, 'node_modules', 'svelte'))) return own;
  return root;
}
