// Tauri command extraction for the Rust backend.
//
// Reads `#[tauri::command]` / `#[command]` functions (name, parameters, cfg
// gates, module path) and the `tauri::generate_handler![...]` registration
// list. Comments and string literals are blanked first, so commented-out code
// and text inside strings never count.

import fs from 'node:fs';
import path from 'node:path';
import { LineIndex, snakeToCamel } from './files.mjs';

/** Replaces comments and string/char literal contents with spaces (newlines kept). */
export function maskRust(src) {
  const out = src.split('');
  const n = src.length;
  const blank = (from, to) => {
    for (let k = from; k < to && k < n; k++) if (out[k] !== '\n') out[k] = ' ';
  };
  let i = 0;
  while (i < n) {
    const c = src[i];
    const d = src[i + 1];
    if (c === '/' && d === '/') {
      const end = src.indexOf('\n', i);
      const stop = end === -1 ? n : end;
      blank(i, stop);
      i = stop;
    } else if (c === '/' && d === '*') {
      let depth = 1;
      let j = i + 2;
      while (j < n && depth > 0) {
        if (src[j] === '/' && src[j + 1] === '*') {
          depth++;
          j += 2;
        } else if (src[j] === '*' && src[j + 1] === '/') {
          depth--;
          j += 2;
        } else j++;
      }
      blank(i, j);
      i = j;
    } else if ((c === 'r' || (c === 'b' && d === 'r')) && /[#"]/.test(src[c === 'r' ? i + 1 : i + 2] ?? '') && !/[A-Za-z0-9_]/.test(src[i - 1] ?? '')) {
      // raw string r"..." / r#"..."# / br"..."
      let j = c === 'r' ? i + 1 : i + 2;
      let hashes = 0;
      while (src[j] === '#') {
        hashes++;
        j++;
      }
      if (src[j] !== '"') {
        i++;
        continue;
      }
      const close = `"${'#'.repeat(hashes)}`;
      const end = src.indexOf(close, j + 1);
      const stop = end === -1 ? n : end + close.length;
      blank(j + 1, stop - close.length);
      i = stop;
    } else if (c === '"') {
      let j = i + 1;
      while (j < n && src[j] !== '"') j += src[j] === '\\' ? 2 : 1;
      blank(i + 1, j);
      i = j + 1;
    } else if (c === "'") {
      // char literal vs lifetime: 'a' / '\n' / '\u{..}' are chars; 'a alone is a lifetime
      const m = /^'(\\(u\{[0-9a-fA-F]+\}|x[0-9a-fA-F]{2}|.)|[^\\'\n])'/.exec(src.slice(i, i + 12));
      if (m) {
        blank(i + 1, i + m[0].length - 1);
        i += m[0].length;
      } else i++;
    } else i++;
  }
  return out.join('');
}

function matchClose(masked, openIdx, open, close) {
  let depth = 0;
  for (let i = openIdx; i < masked.length; i++) {
    if (masked[i] === open) depth++;
    else if (masked[i] === close) {
      depth--;
      if (depth === 0) return i;
    }
  }
  return -1;
}

function splitTopLevel(s) {
  const parts = [];
  let depth = 0;
  let cur = '';
  for (const ch of s) {
    if ('<([{'.includes(ch)) depth++;
    else if ('>)]}'.includes(ch)) depth--;
    if (ch === ',' && depth === 0) {
      parts.push(cur);
      cur = '';
    } else cur += ch;
  }
  if (cur.trim()) parts.push(cur);
  return parts.map((p) => p.trim()).filter(Boolean);
}

// Parameters Tauri injects itself; they are not sent from the frontend.
const INJECTED = /^(&\s*)?(tauri::)?(State|AppHandle|Window|WebviewWindow|Webview|ipc::Request|Request|ipc::InvokeMessage)\b/;

function parseParams(text) {
  return splitTopLevel(text).map((p) => {
    const colon = p.indexOf(':');
    const rawName = colon === -1 ? p : p.slice(0, colon);
    const type = colon === -1 ? '' : p.slice(colon + 1).trim().replace(/\s+/g, ' ');
    const name = rawName.replace(/^mut\s+/, '').replace(/^_+(?=[a-z])/, '').trim();
    const t = type.replace(/^tauri::/, '');
    return {
      name: rawName.replace(/^mut\s+/, '').trim(),
      jsName: name,
      type,
      injected: INJECTED.test(t) || /\bState</.test(t) || /^(tauri::)?(AppHandle|Window|WebviewWindow)(<.*>)?$/.test(t),
      optional: /^Option\s*</.test(t),
    };
  });
}

/** Module path of a source file inside the crate, e.g. src/cmds/project.rs -> cmds::project. */
export function fileModulePath(rel, srcRoot) {
  const inner = path.posix.relative(srcRoot, rel).replace(/\.rs$/, '');
  if (inner === 'lib' || inner === 'main') return '';
  return inner.replace(/\/mod$/, '').split('/').join('::');
}

/**
 * Extracts Tauri commands (and inline-module spans) from one Rust file.
 * @param {string} root repository root
 * @param {string} file repo-relative file path
 * @param {string} srcRoot repo-relative crate src directory
 */
export function extractRustFile(root, file, srcRoot) {
  const src = fs.readFileSync(path.join(root, file), 'utf8');
  const masked = maskRust(src);
  const lines = new LineIndex(src);
  const baseMod = fileModulePath(file, srcRoot);
  const rec = { file, module: baseMod, commands: [], handler: null };

  // inline modules: `mod name {` with their brace span and cfg(test) flag
  const mods = [];
  const modRe = /\bmod\s+([A-Za-z_][A-Za-z0-9_]*)\s*\{/g;
  let m;
  while ((m = modRe.exec(masked))) {
    const open = masked.indexOf('{', m.index);
    const close = matchClose(masked, open, '{', '}');
    const before = src.slice(Math.max(0, m.index - 200), m.index);
    const testOnly = /#\[cfg\(\s*test\s*\)\]\s*(pub(\([^)]*\))?\s*)?$/.test(before);
    mods.push({ name: m[1], start: open, end: close === -1 ? masked.length : close, testOnly });
  }
  const modAt = (offset) => {
    const chain = mods.filter((x) => x.start < offset && offset < x.end).sort((a, b) => a.start - b.start);
    return { path: chain.map((x) => x.name), testOnly: chain.some((x) => x.testOnly) };
  };

  const attrRe = /#\[\s*(tauri::)?command\b(\s*\(([^\]]*)\))?\s*\]/g;
  while ((m = attrRe.exec(masked))) {
    // find the fn that follows, skipping further attributes and visibility
    const after = masked.slice(m.index + m[0].length);
    const fm = /^(\s*(#\[[^\]]*\]\s*)*)(pub(\([^)]*\))?\s+)?(async\s+)?(unsafe\s+)?fn\s+(r#)?([A-Za-z_][A-Za-z0-9_]*)/.exec(after);
    if (!fm) continue;
    const name = fm[8];
    const fnStart = m.index + m[0].length + fm.index + fm[0].length;
    let p = fnStart;
    while (p < masked.length && masked[p] !== '(' && masked[p] !== '<') p++;
    if (masked[p] === '<') p = matchClose(masked, p, '<', '>') + 1;
    while (p < masked.length && masked[p] !== '(') p++;
    const close = matchClose(masked, p, '(', ')');
    const params = close > p ? parseParams(masked.slice(p + 1, close)) : [];

    // attribute arguments come from the original text (strings were masked)
    const attrArgs = m[3] ? src.slice(m.index, m.index + m[0].length) : '';
    const snakeArgs = /rename_all\s*=\s*"snake_case"/.test(attrArgs);
    for (const prm of params) prm.jsName = snakeArgs ? prm.jsName : snakeToCamel(prm.jsName);

    // cfg attributes directly above the command attribute or between it and fn
    const above = src.slice(Math.max(0, m.index - 400), m.index);
    const aboveAttrs = (/((?:\s*#\[[^\]]*\]\s*)*)$/.exec(above)?.[1] ?? '').trim();
    const between = src.slice(m.index + m[0].length, m.index + m[0].length + fm[1].length);
    const cfg = [...`${aboveAttrs}\n${between}`.matchAll(/#\[\s*cfg\s*\(([^\]]*)\)\s*\]/g)].map((x) => x[1].trim());

    // `// code-intel: backend-only <reason>` in the comment/attribute block above
    // the command: registered on purpose with no frontend caller.
    const lineStart = src.lastIndexOf('\n', m.index) + 1;
    const block = (/((?:[ \t]*(?:\/\/[^\n]*|#\[[^\n]*\])\n)*)$/.exec(src.slice(Math.max(0, lineStart - 2000), lineStart))?.[1] ?? '');
    const backendOnly = /code-intel:\s*backend-only\b[\s:—-]*(.*)/.exec(block)?.[1].trim() ?? null;

    const { path: inner, testOnly } = modAt(m.index);
    const modulePath = [baseMod, ...inner].filter(Boolean).join('::');
    rec.commands.push({
      name,
      file,
      line: lines.line(m.index + m[0].length + fm.index + fm[0].length - name.length),
      module: modulePath,
      path: modulePath ? `${modulePath}::${name}` : name,
      async: Boolean(fm[5]),
      params,
      cfg,
      // inside a #[cfg(test)] module, or gated #[cfg(test)] itself
      testOnly: testOnly || cfg.some((c) => c === 'test'),
      renameAll: snakeArgs ? 'snake_case' : null,
      backendOnly,
    });
  }

  // tauri::generate_handler![...] or, with tauri-specta, collect_commands![...]
  const hm = /\b(?:generate_handler|collect_commands)!\s*\[/.exec(masked);
  if (hm) {
    const open = masked.indexOf('[', hm.index);
    const close = matchClose(masked, open, '[', ']');
    const entries = [];
    // walk entries in the original text so cfg(feature = "x") strings survive
    let depth = 0;
    let start = open + 1;
    for (let i = open + 1; i <= close; i++) {
      const ch = masked[i];
      if ('([{'.includes(ch)) depth++;
      else if (')]}'.includes(ch) && i !== close) depth--;
      if ((ch === ',' && depth === 0) || i === close) {
        const rawOrig = src.slice(start, i);
        const rawMasked = masked.slice(start, i);
        const cfg = [...rawOrig.matchAll(/#\[\s*cfg\s*\(([^\]]*)\)\s*\]/g)].map((x) => x[1].trim());
        const pathText = rawMasked.replace(/#\[[^\]]*\]/g, '').trim();
        if (pathText) {
          const off = rawMasked.replace(/#\[[^\]]*\]/g, (s) => ' '.repeat(s.length)).search(/[A-Za-z_]/);
          entries.push({
            path: pathText.replace(/^crate::/, '').replace(/\s+/g, ''),
            name: pathText.split('::').pop().trim(),
            cfg,
            line: lines.line(start + Math.max(0, off)),
          });
        }
        start = i + 1;
      }
    }
    rec.handler = { file, line: lines.line(hm.index), entries };
  }
  return rec;
}
