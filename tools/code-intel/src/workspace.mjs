// One CodeIntel index per Tauri app in a repository, plus running a tool
// across them (LibreWin-OS has several apps; Flicker and TurboTalk have one).

import { CodeIntel } from './engine.mjs';
import { loadRepoConfig, parserDirFor } from './config.mjs';

export function openWorkspace(root) {
  const cfg = loadRepoConfig(root);
  return cfg.apps.map((app) => {
    const ci = new CodeIntel(root, { ...app, parserDir: (process.env.CODE_INTEL_PARSER_DIR ?? process.env.FLICKER_CODE_INTEL_PARSER_DIR) ?? parserDirFor(root, app) });
    ci.appName = app.name;
    ci.layers = cfg.layers;
    return ci;
  });
}

/** The apps a call targets: the one named by `app`, else all of them. */
export function pickApps(cis, app) {
  if (!app) return cis;
  const hit = cis.filter((c) => c.appName === app);
  if (!hit.length) throw new Error(`unknown app "${app}"; apps here: ${cis.map((c) => c.appName).join(', ')}`);
  return hit;
}

export function runTool(cis, tool, args) {
  const picked = pickApps(cis, args.app);
  for (const ci of picked) ci.refresh();
  if (picked.length === 1) return tool.run(picked[0], args);
  return picked.map((ci) => `## app: ${ci.appName}  (${ci.opts.frontendSrc}, ${ci.opts.crateSrc})\n\n${tool.run(ci, args)}`).join('\n\n');
}
