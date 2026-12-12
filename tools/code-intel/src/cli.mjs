#!/usr/bin/env node
// Command-line front end: node tools/code-intel/src/cli.mjs <command> [arg] [--tests]

import path from 'node:path';
import { resolveRoot } from './config.mjs';
import { TOOLS } from './tools.mjs';
import { openWorkspace, pickApps, runTool } from './workspace.mjs';
import { checkLayers } from './layers.mjs';

function usage() {
  const lines = ['usage: node tools/code-intel/src/cli.mjs <command> [arg] [--tests] [--types] [--only=dead|file-local|test-only|reexport-only] [--root=<repo>] [--app=<name>]', ''];
  for (const t of TOOLS) lines.push(`  ${t.cli}${t.positional ? ` <${t.positional}>` : ''}`.padEnd(30) + t.description.split('. ')[0]);
  return lines.join('\n');
}

const argv = process.argv.slice(2);
const cmd = argv[0];
const tool = TOOLS.find((t) => t.cli === cmd);
if (!tool) {
  console.log(usage());
  process.exit(cmd ? 2 : 0);
}
const args = { include_tests: argv.includes('--tests'), include_types: argv.includes('--types') };
const only = argv.find((a) => a.startsWith('--only='));
if (only) args.only = only.slice('--only='.length);
const flag = (name) => argv.find((a) => a.startsWith(`--${name}=`))?.slice(name.length + 3);
if (flag('app')) args.app = flag('app');
const ROOT = flag('root') ? path.resolve(flag('root')) : resolveRoot();
const positional = argv.slice(1).find((a) => !a.startsWith('--'));
if (tool.positional) {
  if (positional) args[tool.positional] = positional;
  else if (tool.inputSchema.required?.includes(tool.positional)) {
    console.error(`${cmd} needs <${tool.positional}>`);
    process.exit(2);
  }
}
const cis = openWorkspace(ROOT);
console.log(runTool(cis, tool, args));

// `audit --strict`: exit 1 on any ERROR finding (used as a local CI gate), and
// treat parse errors as failures, since an unparsed file is an unchecked file.
if ((cmd === 'audit' || cmd === 'layers') && argv.includes('--strict')) {
  let errors = 0;
  for (const ci of pickApps(cis, args.app)) {
    if (cmd === 'layers') {
      errors += checkLayers(ci, ci.layers ?? []).violations.length;
      continue;
    }
    const a = ci.commandAudit({ includeTests: args.include_tests });
    errors += a.unknownInvokes.length + a.notRegisteredButInvoked.length + a.unresolvedEntries.length + a.argMismatches.length + ci.stats.parseErrors.length;
    if (ci.stats.parseErrors.length) {
      console.log(`\nERROR files that failed to parse (not checked): ${ci.stats.parseErrors.length}`);
      for (const e of ci.stats.parseErrors) console.log(`    ${e.file}: ${e.error}`);
    }
  }
  console.log(errors ? `\ncode-intel ${cmd}: FAILED (${errors} error(s))` : `\ncode-intel ${cmd}: OK (no errors)`);
  process.exit(errors ? 1 : 0);
}
