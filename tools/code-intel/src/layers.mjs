// Architecture layer rules: a file in one layer may not import a file in a
// layer it lists under `may_not_import`.
//
// Edges checked:
// - frontend: resolved import / re-export / dynamic import() targets;
// - Rust: `crate::a::b` paths, mapped to `a/b.rs`, `a/b/mod.rs`, `a.rs` or `a/mod.rs`.
// A file belongs to the first layer (in config order) whose globs match it, so
// list narrow layers (tests, FFI) before broad ones.

import fs from 'node:fs';
import path from 'node:path';
import { listRepoFiles } from './files.mjs';
import { maskRust } from './rust.mjs';

export function globToRegExp(glob) {
  let re = '';
  for (let i = 0; i < glob.length; i++) {
    const c = glob[i];
    if (c === '*' && glob[i + 1] === '*') {
      if (glob[i + 2] === '/') {
        re += '(?:.*/)?';
        i += 2;
      } else {
        re += '.*';
        i += 1;
      }
    } else if (c === '*') re += '[^/]*';
    else if (c === '?') re += '[^/]';
    else re += c.replace(/[.+^${}()|[\]\\]/g, '\\$&');
  }
  return new RegExp(`^${re}$`);
}

function compile(layers) {
  return layers.map((l) => ({ ...l, res: l.paths.map(globToRegExp), banned: new Set(l.may_not_import ?? []) }));
}

const layerOf = (compiled, file) => compiled.find((l) => l.res.some((re) => re.test(file)))?.name ?? null;

/** Blanks `#[cfg(test)]` modules and items: test code does not count as a layer edge. */
export function blankTestCode(masked) {
  const out = masked.split('');
  const re = /#\[\s*cfg\s*\(\s*test\s*\)\s*\]/g;
  let m;
  while ((m = re.exec(masked))) {
    let i = m.index + m[0].length;
    let depth = 0;
    for (; i < masked.length; i++) {
      const c = masked[i];
      if (c === '{') depth++;
      else if (c === '}') {
        depth--;
        if (depth === 0) break;
      } else if (c === ';' && depth === 0) break;
    }
    for (let k = m.index; k <= i && k < out.length; k++) if (out[k] !== '\n') out[k] = ' ';
    re.lastIndex = i;
  }
  return out.join('');
}

/** `crate::` module edges for every Rust file under crateSrc (bin/ included); test code skipped. */
function rustEdges(root, crateSrc) {
  const files = listRepoFiles(root, [`${crateSrc}/*.rs`]);
  const known = new Set(files);
  const resolve = (segs) => {
    for (let n = Math.min(segs.length, 3); n >= 1; n--) {
      const base = `${crateSrc}/${segs.slice(0, n).join('/')}`;
      for (const cand of [`${base}.rs`, `${base}/mod.rs`]) if (known.has(cand)) return cand;
    }
    return null;
  };
  const edges = [];
  for (const file of files) {
    const masked = blankTestCode(maskRust(fs.readFileSync(path.join(root, file), 'utf8')));
    const seen = new Set();
    const re = /\bcrate::((?:[a-z_][a-z0-9_]*::)*[a-z_][a-z0-9_]*)/g;
    let m;
    while ((m = re.exec(masked))) {
      const target = resolve(m[1].split('::'));
      if (!target || target === file || seen.has(target)) continue;
      seen.add(target);
      const line = masked.slice(0, m.index).split('\n').length;
      edges.push({ file, line, target });
    }
    // `use crate::{a, b::c}` groups
    const group = /\buse\s+crate::\{([^;]*)\}\s*;/g;
    while ((m = group.exec(masked))) {
      for (const part of m[1].split(',')) {
        const segs = part.trim().split('::').map((s) => s.trim()).filter((s) => /^[a-z_][a-z0-9_]*$/.test(s));
        const target = segs.length ? resolve(segs) : null;
        if (!target || target === file || seen.has(target)) continue;
        seen.add(target);
        edges.push({ file, line: masked.slice(0, m.index).split('\n').length, target });
      }
    }
  }
  return edges;
}

/** Violations of the layer rules for one indexed app. */
export function checkLayers(ci, layers) {
  const compiled = compile(layers);
  const edges = [];
  for (const [file, list] of ci.importsOf) for (const imp of list) if (imp.target) edges.push({ file, line: imp.line, target: imp.target });
  edges.push(...rustEdges(ci.root, ci.opts.crateSrc));
  const violations = [];
  const counted = new Map();
  for (const e of edges) {
    const from = layerOf(compiled, e.file);
    const to = layerOf(compiled, e.target);
    if (!from || !to || from === to) continue;
    counted.set(from, (counted.get(from) ?? 0) + 1);
    const rule = compiled.find((l) => l.name === from);
    if (rule.banned.has(to)) violations.push({ ...e, from, to });
  }
  return { violations, edgesChecked: edges.length, crossLayer: counted };
}

export function formatLayers(ci, layers) {
  if (!layers.length) return 'No layer rules: add a "layers" list to code-intel.json at the repository root.';
  const { violations, edgesChecked } = checkLayers(ci, layers);
  const out = [`Layer rules: ${layers.length} layers, ${edgesChecked} import edges checked.`];
  if (!violations.length) {
    out.push('OK  no layer violations');
    return out.join('\n');
  }
  out.push(`ERROR layer violations: ${violations.length}`);
  const byRule = new Map();
  for (const v of violations) {
    const k = `${v.from} -> ${v.to}`;
    if (!byRule.has(k)) byRule.set(k, []);
    byRule.get(k).push(v);
  }
  for (const [k, list] of [...byRule].sort((a, b) => b[1].length - a[1].length)) {
    out.push(`  ${k}  (${list.length})`);
    for (const v of list.slice(0, 25)) out.push(`    ${v.file}:${v.line}  imports ${v.target}`);
    if (list.length > 25) out.push(`    ... ${list.length - 25} more`);
  }
  return out.join('\n');
}
