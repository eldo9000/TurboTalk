import { test } from 'node:test';
import assert from 'node:assert/strict';
import fs from 'node:fs';
import os from 'node:os';
import path from 'node:path';
import { globToRegExp, blankTestCode } from '../src/layers.mjs';
import { cargoDependencies } from '../src/config.mjs';

test('layer globs: ** spans folders, * stays inside one', () => {
  const re = globToRegExp('app/src/**/*.svelte');
  assert.ok(re.test('app/src/App.svelte'));
  assert.ok(re.test('app/src/lib/edit/EditTab.svelte'));
  assert.ok(!re.test('app/src/lib/x.ts'));
  const one = globToRegExp('app/src-tauri/src/native_*.rs');
  assert.ok(one.test('app/src-tauri/src/native_video.rs'));
  assert.ok(!one.test('app/src-tauri/src/cmds/native_video.rs'));
});

test('test-only Rust code is blanked, other code kept', () => {
  const src = 'use crate::a;\n#[cfg(test)]\nuse crate::b;\n#[cfg(test)]\nmod tests {\n  fn x() { crate::c::f(); }\n}\nfn y() { crate::d::g(); }\n';
  const out = blankTestCode(src);
  assert.ok(out.includes('crate::a') && out.includes('crate::d'));
  assert.ok(!out.includes('crate::b') && !out.includes('crate::c'));
  assert.equal(out.split('\n').length, src.split('\n').length);
});

test('Cargo dependencies are read from every dependency table', () => {
  const dir = fs.mkdtempSync(path.join(os.tmpdir(), 'code-intel-'));
  const file = path.join(dir, 'Cargo.toml');
  fs.writeFileSync(file, '[package]\nname = "x"\n[dependencies]\nlibrewin-common = { git = "x" }\nserde = "1"\n[dependencies.tauri]\nversion = "2"\n[dev-dependencies]\ntempfile = "3"\n');
  assert.deepEqual(cargoDependencies(file).sort(), ['librewin_common', 'serde', 'tauri', 'tempfile']);
});
