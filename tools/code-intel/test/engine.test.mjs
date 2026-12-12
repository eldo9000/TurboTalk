// Fixture-repo tests: each planted case is something the index must find, or
// must not be fooled by. Run: node --test tools/code-intel/test/

import { test, before, after } from 'node:test';
import assert from 'node:assert/strict';
import fs from 'node:fs';
import os from 'node:os';
import path from 'node:path';
import { spawn, execFileSync } from 'node:child_process';
import { fileURLToPath } from 'node:url';
import { CodeIntel } from '../src/engine.mjs';
import { maskRust } from '../src/rust.mjs';

const HERE = path.dirname(fileURLToPath(import.meta.url));
const REPO = path.resolve(HERE, '../../..');
const PARSER_DIR = REPO; // TurboTalk's frontend (and its svelte/acorn) is at the repo root

const FILES = {
  'app/src/lib/help.ts': `
export function openHelp(id: string) { return id; }
export function unusedThing() {}
export function neverUsed() {}
export function testOnlyThing() {}
export type Topic = string;
export const LOCAL_ONLY = 1;
export function usesLocal() { return LOCAL_ONLY; }
`,
  'app/src/lib/index.ts': `export * from './help.ts';\nexport type { Topic as HelpTopic } from './help.ts';\n`,
  'app/src/lib/relayed.ts': `export const RELAYED = 1;\nexport function readRelayed() { return RELAYED; }\n`,
  'app/src/lib/late.ts': `export const LATE_BOUND = 1;\nexport function readLate() { return LATE_BOUND; }\n`,
  'app/src/lib/late-user.ts': `let LATE_BOUND: number;\nexport async function load() { ({ LATE_BOUND } = await import('./late.ts')); return LATE_BOUND; }\n`,
  'app/src/lib/relay.ts': `export { RELAYED } from './relayed.ts';\n`,
  'app/src/lib/wrap.ts': `
import { invoke } from '@tauri-apps/api/core';
export function call(cmd: string, args: Record<string, unknown>) { return invoke(cmd, args); }
`,
  'app/src/lib/use-wrap.ts': `
import { call } from './wrap.ts';
export async function viaWrapper() { await call('load_things', { wrong: 1 }); await call('load_things', { thingId: 2 }); }
`,
  'app/src/lib/injected.ts': `
export function make(options: { invoke: (c: string, a?: unknown) => Promise<unknown> }) {
  return () => options.invoke('load_things', { thingId: 3, extra: true });
}
`,
  'app/src/lib/Btn.svelte': `<script lang="ts">
  import { openHelp } from './index.ts';
  import type { Topic } from './help.ts';
  import { invoke } from '@tauri-apps/api/core';
  let { label }: { label: Topic } = $props();
  function shadow(openHelp: number) { return openHelp + 1; }
  async function load() {
    await invoke('load_things', { thingId: 1 });
    await invoke('load_things', { thing_id: 1 });
    await invoke('missing_cmd');
    await invoke('unregistered_cmd');
  }
  const table = { a: 'listed_cmd' };
  export function focusMe() {}
  export function neverCalled() {}
</script>
<button onclick={() => openHelp('x')}>{label}</button>
`,
  'app/src/App.svelte': `<script>
  import Btn from './lib/Btn.svelte';
  const NOTES = 'listed_by_text   other_name';
  let btn = $state();
  function poke() { btn?.focusMe(); }
</script>
<Btn label="a" bind:this={btn} />
{#each [1, 2] as openHelp}<span>{openHelp}</span>{/each}
`,
  'app/src/lib/__tests__/help.test.ts': `import { testOnlyThing, openHelp } from '../help.ts';\ntestOnlyThing(); openHelp('t');\n`,
  'app/src/lib/imports.ts': `
import { openHelp, neverUsed } from './help.ts';
import type { Topic } from './help.ts';
import Btn from './Btn.svelte';
export type { Topic };
export const go = () => openHelp('x');
`,
  'app/src/lib/lazy.ts': `
export async function lazy() {
  const help = await import('./help.ts');
  help.unusedThing();
  const { openHelp: open } = await import('./index.ts');
  open('lazy');
  { const help = { unusedThing() {} }; help.unusedThing(); }
}
`,
  'app/src-tauri/src/lib.rs': `
mod cmds;
// #[tauri::command] fn commented_out() {}
pub fn run() {
    tauri::Builder::default()
        .invoke_handler(tauri::generate_handler![
            cmds::things::load_things,
            #[cfg(debug_assertions)]
            cmds::things::listed_cmd,
            cmds::things::listed_by_text,
            cmds::things::kept_cmd,
            cmds::things::gone,
        ]);
}
`,
  'app/src-tauri/src/cmds/mod.rs': 'pub mod things;\n',
  'app/src-tauri/src/cmds/things.rs': `
use tauri::State;
#[tauri::command]
pub fn load_things(thing_id: u32, label: Option<String>, state: State<'_, X>) {}
#[tauri::command]
pub async fn unregistered_cmd(app: tauri::AppHandle) {}
#[tauri::command]
pub fn listed_cmd() {}
#[tauri::command]
pub fn listed_by_text() {}
// code-intel: backend-only (driven by the test bridge)
/// Doc comment between marker and attribute.
#[tauri::command]
pub fn kept_cmd() {}
#[tauri::command]
#[cfg(test)]
pub fn cfg_test_cmd() {}
pub fn not_a_command() { let s = "#[tauri::command] fn fake() {}"; let c = '{'; }
#[cfg(test)]
mod tests {
    #[tauri::command]
    fn test_helper_cmd() {}
}
`,
};

let dir;
let ci;

before(() => {
  dir = fs.mkdtempSync(path.join(os.tmpdir(), 'code-intel-fixture-'));
  for (const [f, body] of Object.entries(FILES)) {
    fs.mkdirSync(path.dirname(path.join(dir, f)), { recursive: true });
    fs.writeFileSync(path.join(dir, f), body);
  }
  // The fixture uses an app/ subfolder layout, so it names its app explicitly.
  fs.writeFileSync(
    path.join(dir, 'code-intel.json'),
    JSON.stringify({ apps: [{ name: 'fixture', appDir: 'app', frontendSrc: 'app/src', crateSrc: 'app/src-tauri/src' }] }),
  );
  execFileSync('git', ['init', '-q'], { cwd: dir });
  ci = new CodeIntel(dir, { parserDir: PARSER_DIR });
  ci.build();
});

after(() => fs.rmSync(dir, { recursive: true, force: true }));

const refsOf = (q, opts) => ci.findSymbols(q).flatMap((s) => ci.references(s.id, opts));

test('every file parses', () => {
  assert.deepEqual(ci.stats.parseErrors, []);
});

test('markup handler calls resolve through a barrel re-export', () => {
  const refs = refsOf('lib/help.ts#openHelp');
  const btn = refs.filter((r) => r.file === 'app/src/lib/Btn.svelte');
  assert.equal(btn.length, 1, JSON.stringify(refs));
  assert.equal(btn[0].context, 'markup');
  assert.equal(btn[0].kind, 'call');
  assert.equal(btn[0].line, 17);
});

test('shadowed names are not references', () => {
  const refs = refsOf('lib/help.ts#openHelp', { includeTests: true });
  // not the parameter inside shadow(), not the {#each} variable in App.svelte
  assert.ok(!refs.some((r) => r.file === 'app/src/App.svelte'));
  assert.ok(!refs.some((r) => r.enclosing.startsWith('shadow')));
  assert.equal(refs.filter((r) => r.test).length, 1);
});

test('component tags count as references', () => {
  const refs = refsOf('Btn.svelte');
  assert.deepEqual(refs.map((r) => [r.file, r.kind, r.line]), [['app/src/App.svelte', 'component', 7]]);
});

test('type references are tracked, including type-only re-exports', () => {
  const refs = refsOf('lib/help.ts#Topic');
  assert.ok(refs.some((r) => r.file === 'app/src/lib/Btn.svelte' && r.kind === 'type'));
});

test('dynamic import bindings resolve, and a shadowing local does not', () => {
  const unused = refsOf('lib/help.ts#unusedThing').filter((r) => r.file === 'app/src/lib/lazy.ts');
  assert.deepEqual(unused.map((r) => r.line), [4]);
  const open = refsOf('lib/help.ts#openHelp').filter((r) => r.file === 'app/src/lib/lazy.ts');
  assert.deepEqual(open.map((r) => [r.line, r.kind]), [[6, 'call']]);
});

test('unused imports: type-only export lists count as a use', () => {
  const rows = ci.unusedImports().filter((r) => r.file === 'app/src/lib/imports.ts');
  assert.deepEqual(rows.map((r) => r.local).sort(), ['Btn', 'neverUsed']);
});

test('unused exports are grouped as dead, file-local and test-only', () => {
  const status = Object.fromEntries(ci.unusedExports().map((s) => [s.name, s.status]));
  assert.equal(status.unusedThing, undefined); // used through a dynamic import
  assert.equal(status.LOCAL_ONLY, 'file-local');
  assert.equal(status.testOnlyThing, 'test-only');
  assert.equal(status.go, 'dead');
  // used in its own file, but another file re-exports it: the `export` must stay
  assert.equal(status.RELAYED, 'reexport-only');
  // destructured by assignment from a dynamic import in another file: used, not listed
  assert.equal(status.LATE_BOUND, undefined);
  // instance exports: called through bind:this, or not at all
  assert.equal(status.focusMe, undefined);
  assert.equal(status.neverCalled, 'dead');
});

test('unused exports', () => {
  const names = ci.unusedExports().map((s) => `${s.name}${s.testOnly ? ':test' : ''}`);
  assert.ok(names.includes('neverUsed'));
  assert.ok(names.includes('testOnlyThing:test'));
  assert.ok(!names.includes('openHelp'));
  assert.ok(!ci.unusedExports({ includeTests: true }).some((s) => s.name === 'testOnlyThing'));
});

test('rust command extraction ignores comments, strings and test modules', () => {
  const names = ci.commandDefs.map((d) => d.name).sort();
  assert.deepEqual(names, ['cfg_test_cmd', 'kept_cmd', 'listed_by_text', 'listed_cmd', 'load_things', 'test_helper_cmd', 'unregistered_cmd']);
  const helper = ci.commandDefs.find((d) => d.name === 'test_helper_cmd');
  assert.equal(helper.testOnly, true);
  assert.equal(ci.commandDefs.find((d) => d.name === 'cfg_test_cmd').testOnly, true);
  // test-only commands are not reported as "never registered"
  assert.ok(!ci.commandAudit().definedNotRegistered.some((x) => x.name === 'cfg_test_cmd'));
  const load = ci.commandDefs.find((d) => d.name === 'load_things');
  assert.equal(load.path, 'cmds::things::load_things');
  assert.deepEqual(load.params.filter((p) => !p.injected).map((p) => [p.jsName, p.optional]), [['thingId', false], ['label', true]]);
  assert.equal(ci.commandDefs.find((d) => d.name === 'unregistered_cmd').params.filter((p) => !p.injected).length, 0);
});

test('generate_handler entries, cfg gates and dangling entries', () => {
  const listed = ci.registration.get('listed_cmd')[0];
  assert.deepEqual(listed.entry.cfg, ['debug_assertions']);
  assert.deepEqual(ci.unresolvedEntries.map((e) => e.path), ['cmds::things::gone']);
});

test('command audit finds each planted defect', () => {
  const a = ci.commandAudit();
  assert.deepEqual(a.unknownInvokes.map((u) => u.value), ['missing_cmd']);
  assert.deepEqual(a.notRegisteredButInvoked.map((x) => x.name), ['unregistered_cmd']);
  const mism = a.argMismatches.map((m) => `${m.use.file.split('/').pop()}:${m.use.line} +${m.extra} -${m.missing}`).sort();
  assert.deepEqual(mism, ['Btn.svelte:9 +thing_id -thingId', 'injected.ts:3 +extra -', 'use-wrap.ts:3 +wrong -thingId']);
  assert.deepEqual(a.wrappers.map((w) => w.qualified), ['call']);
  // the lookup-table mention counts as a frontend reference; the text listing is shown separately
  const noRef = a.registeredNoFrontend.map((x) => [x.name, x.listedIn.length]);
  assert.deepEqual(noRef, [['listed_by_text', 1]]);
  // a backend-only marker moves a command out of that list, keeping its reason
  assert.deepEqual(a.backendOnly.map((x) => [x.name, x.reason]), [['kept_cmd', '(driven by the test bridge)']]);
});

test('per-file cache: an unchanged rebuild parses nothing', () => {
  const s = ci.build();
  assert.equal(s.parsedThisBuild, 0);
});

test('maskRust keeps lifetimes and blanks strings and comments', () => {
  const m = maskRust(`fn a<'x>(s: &'x str) { let q = "}{"; /* } */ let c = '}'; } // }`);
  assert.equal((m.match(/\{/g) || []).length, 1);
  assert.equal((m.match(/\}/g) || []).length, 1);
  assert.ok(m.includes("<'x>"));
});

test('MCP server answers initialize, tools/list and a tool call', async () => {
  const child = spawn(process.execPath, [path.join(HERE, '../src/mcp-server.mjs')], {
    env: { ...process.env, CODE_INTEL_ROOT: dir, CODE_INTEL_PARSER_DIR: PARSER_DIR },
    stdio: ['pipe', 'pipe', 'inherit'],
  });
  const replies = new Map();
  let buf = '';
  child.stdout.on('data', (d) => {
    buf += d;
    let i;
    while ((i = buf.indexOf('\n')) !== -1) {
      const msg = JSON.parse(buf.slice(0, i));
      buf = buf.slice(i + 1);
      replies.set(msg.id, msg);
    }
  });
  const send = (m) => child.stdin.write(`${JSON.stringify(m)}\n`);
  send({ jsonrpc: '2.0', id: 1, method: 'initialize', params: { protocolVersion: '2025-06-18', capabilities: {}, clientInfo: { name: 't', version: '0' } } });
  send({ jsonrpc: '2.0', method: 'notifications/initialized' });
  send({ jsonrpc: '2.0', id: 2, method: 'tools/list' });
  send({ jsonrpc: '2.0', id: 3, method: 'tools/call', params: { name: 'code_intel_command', arguments: { name: 'load_things' } } });
  const deadline = Date.now() + 15000;
  while (replies.size < 3 && Date.now() < deadline) await new Promise((r) => setTimeout(r, 50));
  child.kill();
  assert.equal(replies.get(1).result.serverInfo.name, 'turbotalk-code-intel');
  assert.ok(replies.get(2).result.tools.some((t) => t.name === 'code_intel_refs'));
  const text = replies.get(3).result.content[0].text;
  assert.match(text, /cmds::things::load_things/);
  assert.match(text, /MISMATCH extra=\[thing_id\] missing=\[thingId\]/);
});
