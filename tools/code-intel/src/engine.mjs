// Links per-file extraction results into a queryable index.
//
// Per-file results are cached by mtime+size, so a rebuild after an edit only
// re-parses the files that changed; linking is cheap and always redone.

import fs from 'node:fs';
import path from 'node:path';
import { listRepoFiles, fingerprint, isTestPath } from './files.mjs';
import { loadParsers, extractFrontendFile, resolveSpecifier } from './frontend.mjs';
import { extractRustFile } from './rust.mjs';

export const DEFAULTS = {
  appDir: 'app',
  frontendSrc: 'app/src',
  crateSrc: 'app/src-tauri/src',
  handlerFile: 'app/src-tauri/src/lib.rs',
};

export class CodeIntel {
  constructor(root, options = {}) {
    this.root = path.resolve(root);
    this.opts = { ...DEFAULTS, ...options };
    this.cache = new Map(); // file -> { fp, rec }
    this.builtAt = null;
    this.stats = null;
  }

  // ------------------------------------------------------------------ build

  build() {
    const t0 = Date.now();
    // Parsers come from the app's node_modules; tests point this at the real
    // app while indexing a fixture repository.
    loadParsers(this.opts.parserDir ?? (process.env.CODE_INTEL_PARSER_DIR ?? process.env.FLICKER_CODE_INTEL_PARSER_DIR) ?? path.join(this.root, this.opts.appDir));
    const { frontendSrc, crateSrc } = this.opts;
    const frontendFiles = listRepoFiles(this.root, [
      `${frontendSrc}/*.svelte`,
      `${frontendSrc}/*.ts`,
      `${frontendSrc}/*.js`,
      `${frontendSrc}/*.mjs`,
    ]).filter((f) => !f.includes('/node_modules/'));
    const rustFiles = listRepoFiles(this.root, [`${crateSrc}/*.rs`]).filter((f) => !f.startsWith(`${crateSrc}/bin/`));

    let parsed = 0;
    const live = new Set();
    const get = (file, fn) => {
      live.add(file);
      const fp = fingerprint(this.root, file);
      const hit = this.cache.get(file);
      if (hit && hit.fp === fp) return hit.rec;
      const rec = fn();
      parsed++;
      this.cache.set(file, { fp, rec });
      return rec;
    };
    this.frontend = frontendFiles.map((f) => get(f, () => extractFrontendFile(this.root, f)));
    this.rust = rustFiles.map((f) => get(f, () => extractRustFile(this.root, f, crateSrc)));
    for (const k of [...this.cache.keys()]) if (!live.has(k)) this.cache.delete(k);

    this.link();
    this.builtAt = new Date();
    this.stats = {
      frontendFiles: frontendFiles.length,
      rustFiles: rustFiles.length,
      parsedThisBuild: parsed,
      parseErrors: this.frontend.filter((r) => r.error).map((r) => ({ file: r.file, error: r.error })),
      symbols: this.symbols.size,
      references: this.refCount,
      commands: this.commandDefs.length,
      registered: this.handlerEntries.length,
      ms: Date.now() - t0,
    };
    return this.stats;
  }

  /** Rebuilds when any indexed file changed (cheap stat check). */
  refresh() {
    return this.build();
  }

  // ------------------------------------------------------------------- link

  link() {
    const fileSet = new Set(this.frontend.map((r) => r.file));
    this.byFile = new Map(this.frontend.map((r) => [r.file, r]));

    // resolved imports per file
    this.importsOf = new Map();
    this.importersOf = new Map();
    for (const r of this.frontend) {
      const list = [];
      const add = (source, typeOnly, line, imp) => {
        const target = resolveSpecifier(r.file, source, fileSet);
        // .json/.css/asset imports are not indexed but are not broken either
        const asset =
          !target && source.startsWith('.') && fs.existsSync(path.join(this.root, path.posix.join(path.posix.dirname(r.file), source.split('?')[0])))
            ? path.posix.normalize(path.posix.join(path.posix.dirname(r.file), source.split('?')[0]))
            : null;
        list.push({ ...imp, source, target, asset, typeOnly, line });
        if (target) {
          if (!this.importersOf.has(target)) this.importersOf.set(target, []);
          this.importersOf.get(target).push({ file: r.file, line, typeOnly });
        }
      };
      for (const imp of r.imports) add(imp.source, imp.typeOnly, imp.line, imp);
      for (const di of r.dynamicImports) add(di.source, false, di.line, { local: null, imported: '(dynamic import)' });
      for (const ex of r.exports) if (ex.source) add(ex.source, false, ex.line, { local: null, imported: `(re-export ${ex.name})` });
      this.importsOf.set(r.file, list);
    }

    // exports per file
    this.exportsOf = new Map();
    for (const r of this.frontend) {
      const m = new Map();
      for (const ex of r.exports) if (ex.form !== 'star') m.set(ex.name, ex);
      this.exportsOf.set(r.file, { named: m, stars: r.exports.filter((e) => e.form === 'star' && e.name === '*') });
    }

    // symbol catalog: every top-level declaration plus each component
    this.symbols = new Map();
    for (const r of this.frontend) {
      const exportedLocals = new Map();
      for (const ex of r.exports) if (ex.local) exportedLocals.set(ex.local, ex.name);
      for (const [name, info] of Object.entries(r.topLevel)) {
        this.symbols.set(`${r.file}#${name}`, {
          id: `${r.file}#${name}`,
          file: r.file,
          name,
          declKind: info.declKind,
          line: info.line,
          exportedAs: exportedLocals.get(name) ?? null,
        });
      }
      if (r.lang === 'svelte') {
        const comp = path.posix.basename(r.file, '.svelte');
        this.symbols.set(`${r.file}#default`, {
          id: `${r.file}#default`,
          file: r.file,
          name: comp,
          declKind: 'component',
          line: 1,
          exportedAs: 'default',
        });
      }
    }

    // references
    this.refsBySymbol = new Map();
    this.refCount = 0;
    const push = (id, ref) => {
      if (!this.refsBySymbol.has(id)) this.refsBySymbol.set(id, []);
      this.refsBySymbol.get(id).push(ref);
      this.refCount++;
    };
    for (const r of this.frontend) {
      const imps = new Map(this.importsOf.get(r.file).filter((i) => i.local).map((i) => [i.local, i]));
      for (const ref of r.refs) {
        const base = { ...ref, file: r.file, test: isTestPath(r.file) };
        if (ref.dyn) {
          const target = resolveSpecifier(r.file, ref.dyn.source, fileSet);
          const wanted = ref.dyn.imported === '*' ? ref.member : ref.dyn.imported;
          if (!wanted) continue;
          if (!target) {
            if (!ref.dyn.source.startsWith('.')) push(`pkg:${ref.dyn.source}#${wanted}`, base);
            continue;
          }
          const origin = this.resolveExport(target, wanted);
          push(origin ? `${origin.file}#${origin.local}` : `${target}#${wanted}`, base);
          continue;
        }
        const imp = imps.get(ref.name);
        if (imp) {
          if (!imp.target) {
            const ext = imp.imported === '*' ? `${imp.source}#${ref.member ?? '*'}` : `${imp.source}#${imp.imported}`;
            push(`pkg:${ext}`, base);
            continue;
          }
          const wanted = imp.imported === '*' ? ref.member : imp.imported;
          if (!wanted) continue;
          const origin = this.resolveExport(imp.target, wanted);
          push(origin ? `${origin.file}#${origin.local}` : `${imp.target}#${wanted}`, base);
        } else if (r.topLevel[ref.name]) {
          push(`${r.file}#${ref.name}`, { ...base, local: true });
        }
      }
      // `x.method()` where `<Comp bind:this={x}>`: a use of Comp's exported `method`
      for (const b of r.bindThis ?? []) {
        const imp = imps.get(b.component);
        if (!imp?.target || !imp.target.endsWith('.svelte')) continue;
        for (const ref of r.refs) {
          if (ref.dyn || ref.name !== b.local || !ref.member) continue;
          push(`${imp.target}#${ref.member}`, { ...ref, file: r.file, test: isTestPath(r.file), kind: 'instance', name: `${b.local}.${ref.member}` });
        }
      }
    }

    // Tauri commands
    this.commandDefs = this.rust.flatMap((r) => r.commands);
    this.commandsByName = new Map();
    for (const d of this.commandDefs) {
      if (!this.commandsByName.has(d.name)) this.commandsByName.set(d.name, []);
      this.commandsByName.get(d.name).push(d);
    }
    const handler = this.rust.find((r) => r.file === this.opts.handlerFile)?.handler ?? this.rust.find((r) => r.handler)?.handler;
    this.handler = handler ?? null;
    this.handlerEntries = handler?.entries ?? [];
    this.registration = new Map(); // command name -> [{ entry, def, how }]
    this.unresolvedEntries = [];
    this.externalEntries = [];
    const external = new Set((this.opts.externalCrates ?? []).map((n) => n.replace(/-/g, '_')));
    for (const e of this.handlerEntries) {
      const defs = this.commandsByName.get(e.name) ?? [];
      let def = defs.find((d) => d.path === e.path);
      let how = 'path';
      if (!def && defs.length === 1) {
        def = defs[0];
        how = 'name';
      }
      if (!def) {
        // Registered from a dependency crate outside this repo (e.g. a git
        // dependency): its #[tauri::command] source is not here to check.
        if (external.has(e.path.split('::')[0])) this.externalEntries.push(e);
        else this.unresolvedEntries.push(e);
        continue;
      }
      if (!this.registration.has(e.name)) this.registration.set(e.name, []);
      this.registration.get(e.name).push({ entry: e, def, how });
    }

    // invoke() wrappers: functions that forward a parameter as the command name
    this.wrappers = this.frontend.flatMap((r) => (r.wrappers ?? []).map((w) => ({ ...w, file: r.file })));
    const wrapperFor = (r, lit) => {
      const c = lit.call;
      if (!c) return null;
      const last = c.callee.split('.').pop();
      const local = (r.wrappers ?? []).find((w) => w.name === last && w.cmdIndex === c.index);
      if (local && (c.head === last || c.callee.startsWith('this.') || c.head === null)) return { ...local, file: r.file };
      if (c.head) {
        const imp = (this.importsOf.get(r.file) ?? []).find((i) => i.local === c.head && i.target);
        if (imp && imp.imported !== '*') {
          const origin = this.resolveExport(imp.target, imp.imported);
          const w = origin && this.wrappers.find((x) => x.file === origin.file && x.name === origin.local && x.cmdIndex === c.index);
          if (w) return w;
        }
      }
      return null;
    };

    this.commandUses = new Map(); // name -> [literal use]
    this.unknownInvokes = [];
    this.dynamicInvokes = [];
    for (const r of this.frontend) {
      const test = isTestPath(r.file);
      for (const raw of r.literals) {
        let lit = raw;
        const w = !raw.direct && wrapperFor(r, raw);
        if (w) {
          const args = w.argsIndex != null ? raw.call.args[w.argsIndex] ?? { keys: [], spread: false, known: true } : { keys: [], spread: false, known: false };
          lit = { ...raw, direct: true, args, viaWrapper: `${w.qualified} (${w.file}:${w.line})` };
        }
        const known = this.commandsByName.has(lit.value);
        if (!known) {
          if (lit.direct && !this.externalEntries.some((e) => e.name === lit.value)) this.unknownInvokes.push({ ...lit, file: r.file, test });
          continue;
        }
        if (!this.commandUses.has(lit.value)) this.commandUses.set(lit.value, []);
        this.commandUses.get(lit.value).push({ ...lit, file: r.file, test });
      }
      for (const d of r.dynamicInvokes) this.dynamicInvokes.push({ ...d, file: r.file, test });
    }
    this.textListings = new Map(); // name -> [{ file, line }] from whitespace-separated name lists
    for (const r of this.frontend) {
      const test = isTestPath(r.file);
      for (const w of r.words ?? []) {
        if (!this.commandsByName.has(w.value)) continue;
        if (!this.textListings.has(w.value)) this.textListings.set(w.value, []);
        this.textListings.get(w.value).push({ file: r.file, line: w.line, test });
      }
    }
  }

  /** Follows re-export chains to the declaring file. Returns { file, local } or null. */
  resolveExport(file, name, seen = new Set()) {
    const key = `${file}#${name}`;
    if (seen.has(key)) return null;
    seen.add(key);
    const ex = this.exportsOf.get(file);
    const rec = this.byFile.get(file);
    if (!ex || !rec) return null;
    const e = ex.named.get(name);
    if (e) {
      if (e.form === 'component') return { file, local: 'default' };
      if (e.form === 'reexport') {
        const target = resolveSpecifier(file, e.source, this.byFile);
        return target ? this.resolveExport(target, e.imported, seen) : null;
      }
      const local = e.local ?? 'default';
      // `import { a } from './x'; export { a };`
      const imp = rec.imports.find((i) => i.local === local);
      if (imp) {
        const target = resolveSpecifier(file, imp.source, this.byFile);
        if (target && imp.imported !== '*') return this.resolveExport(target, imp.imported, seen);
        return null;
      }
      return { file, local: rec.topLevel[local] ? local : e.form === 'default' && !e.local ? 'default' : local };
    }
    for (const s of ex.stars) {
      const target = resolveSpecifier(file, s.source, this.byFile);
      const hit = target && this.resolveExport(target, name, seen);
      if (hit) return hit;
    }
    return null;
  }

  // ---------------------------------------------------------------- queries

  /**
   * Finds symbols by `name`, `File.svelte` (component), `path/file.ts#name`,
   * or a file path (all of that file's symbols).
   */
  findSymbols(query) {
    const q = query.trim();
    if (q.includes('#')) {
      const [fileQ, name] = q.split('#');
      return [...this.symbols.values()].filter((s) => (s.file === fileQ || s.file.endsWith(`/${fileQ}`)) && (s.name === name || s.id.endsWith(`#${name}`)));
    }
    if (q.endsWith('.svelte')) {
      return [...this.symbols.values()].filter((s) => s.declKind === 'component' && (s.file === q || s.file.endsWith(`/${q}`)));
    }
    if (/\.(ts|js|mjs)$/.test(q)) {
      return [...this.symbols.values()].filter((s) => s.file === q || s.file.endsWith(`/${q}`));
    }
    return [...this.symbols.values()].filter((s) => s.name === q);
  }

  references(symbolId, { includeTests = false, includeLocal = true } = {}) {
    return (this.refsBySymbol.get(symbolId) ?? []).filter((r) => (includeTests || !r.test) && (includeLocal || !r.local));
  }

  commandReport(name) {
    const defs = this.commandsByName.get(name) ?? [];
    const reg = this.registration.get(name) ?? [];
    const uses = this.commandUses.get(name) ?? [];
    const def = reg[0]?.def ?? defs[0] ?? null;
    const checks = uses.filter((u) => u.direct).map((u) => ({ use: u, ...this.checkArgs(def, u) }));
    return { name, defs, registration: reg, uses, checks, listings: this.textListings.get(name) ?? [] };
  }

  checkArgs(def, use) {
    if (!def || !use.args) return { status: 'no-def' };
    if (!use.args.known) return { status: 'unknown-args' };
    const expected = def.params.filter((p) => !p.injected);
    const names = new Set(expected.map((p) => p.jsName));
    const keys = new Set(use.args.keys);
    const extra = [...keys].filter((k) => !names.has(k));
    const missing = use.args.spread ? [] : expected.filter((p) => !p.optional && !keys.has(p.jsName)).map((p) => p.jsName);
    const status = extra.length || missing.length ? 'mismatch' : use.args.spread ? 'partial' : 'ok';
    return { status, extra, missing, expected: expected.map((p) => `${p.jsName}${p.optional ? '?' : ''}`) };
  }

  commandAudit({ includeTests = false } = {}) {
    const keep = (u) => includeTests || !u.test;
    const unknownInvokes = this.unknownInvokes.filter(keep);
    const notRegisteredButInvoked = [];
    const definedNotRegistered = [];
    const registeredNoFrontend = [];
    const backendOnly = [];
    const argMismatches = [];
    for (const [name, defs] of this.commandsByName) {
      const reg = this.registration.get(name);
      const uses = (this.commandUses.get(name) ?? []).filter(keep);
      const direct = uses.filter((u) => u.direct);
      if (!reg) {
        if (direct.length) notRegisteredButInvoked.push({ name, defs, uses: direct });
        else if (defs.some((d) => !d.testOnly)) definedNotRegistered.push({ name, defs, mentions: uses.length });
        continue;
      }
      if (!uses.length && reg[0].def.backendOnly != null) {
        backendOnly.push({ name, def: reg[0].def, reason: reg[0].def.backendOnly });
      } else if (!uses.length) {
        const listedIn = (this.textListings.get(name) ?? []).filter(keep);
        registeredNoFrontend.push({ name, def: reg[0].def, entry: reg[0].entry, listedIn });
      }
      for (const u of direct) {
        const c = this.checkArgs(reg[0].def, u);
        if (c.status === 'mismatch') argMismatches.push({ name, def: reg[0].def, use: u, ...c });
      }
    }
    return {
      unknownInvokes,
      notRegisteredButInvoked,
      unresolvedEntries: this.unresolvedEntries,
      externalEntries: this.externalEntries,
      argMismatches,
      definedNotRegistered,
      registeredNoFrontend,
      backendOnly,
      dynamicInvokes: this.dynamicInvokes.filter((d) => keep(d) && !d.wrapper),
      wrappers: this.wrappers.filter((w) => includeTests || !isTestPath(w.file)),
    };
  }

  /** Exported symbols nothing outside their own file references. */
  unusedExports({ pathPrefix = '', includeTests = false, includeTypes = false } = {}) {
    const TYPE_KINDS = new Set(['type', 'interface']);
    const out = [];
    const entryFiles = new Set([`${this.opts.frontendSrc}/main.js`, `${this.opts.frontendSrc}/main.ts`]);
    const dynamicTargets = new Set();
    for (const list of this.importsOf.values()) for (const i of list) if (i.imported === '(dynamic import)' && i.target) dynamicTargets.add(i.target);
    // Declarations another file re-exports (`export { a } from './x'`, or import then export):
    // the `export` keyword is needed by that line even when nothing uses the re-export.
    const reexported = new Set();
    for (const [file, ex] of this.exportsOf) {
      for (const e of ex.named.values()) {
        if (e.form === 'component') continue;
        const local = e.local ?? null;
        const viaImport = e.form !== 'reexport' && local && this.byFile.get(file)?.imports.some((i) => i.local === local);
        if (e.form !== 'reexport' && !viaImport) continue;
        const hit = this.resolveExport(file, e.name);
        if (hit && hit.file !== file) reexported.add(`${hit.file}#${hit.local}`);
      }
    }
    for (const s of this.symbols.values()) {
      if (!s.exportedAs) continue;
      if (!includeTypes && TYPE_KINDS.has(s.declKind)) continue;
      if (pathPrefix && !s.file.startsWith(pathPrefix)) continue;
      if (isTestPath(s.file) || entryFiles.has(s.file) || s.file.endsWith('.d.ts')) continue;
      if (s.declKind === 'component' && dynamicTargets.has(s.file)) continue;
      const all = this.refsBySymbol.get(s.id) ?? [];
      const refs = all.filter((r) => r.file !== s.file);
      const live = refs.filter((r) => !r.test);
      if (live.length === 0) {
        const testOnly = refs.length > 0;
        if (testOnly && includeTests) continue;
        // dead: nothing uses it anywhere; file-local: only its own file does (the export can go);
        // test-only: only tests use it from outside; reexport-only: another file re-exports it
        // and nothing uses that re-export (drop the re-export line before the `export`)
        const usedInFile = all.some((r) => r.file === s.file);
        const status = testOnly ? 'test-only' : reexported.has(s.id) ? 'reexport-only' : usedInFile ? 'file-local' : 'dead';
        out.push({ ...s, testOnly, usedInFile, status });
      }
    }
    return out.sort((a, b) => a.file.localeCompare(b.file) || a.line - b.line);
  }

  /**
   * Named, default and namespace imports a file never refers to (script, markup, component tags,
   * types and re-exports all count). Side-effect imports (`import './x.css'`) are not listed.
   */
  unusedImports({ pathPrefix = '', includeTests = false } = {}) {
    const out = [];
    for (const r of this.frontend) {
      if (pathPrefix && !r.file.startsWith(pathPrefix)) continue;
      if (!includeTests && isTestPath(r.file)) continue;
      const used = new Set(r.refs.filter((x) => !x.dyn).map((x) => x.name));
      for (const e of r.exports) if (e.local) used.add(e.local);
      for (const i of this.importsOf.get(r.file) ?? []) {
        if (!i.local || used.has(i.local) || i.imported === '(dynamic import)') continue;
        out.push({ file: r.file, line: i.line, local: i.local, imported: i.imported, source: i.source, typeOnly: i.typeOnly });
      }
    }
    return out.sort((a, b) => a.file.localeCompare(b.file) || a.line - b.line);
  }

  imports(file) {
    return this.importsOf.get(file) ?? null;
  }

  importers(file) {
    return this.importersOf.get(file) ?? [];
  }

  resolveFile(q) {
    if (this.byFile.has(q)) return q;
    const hits = [...this.byFile.keys()].filter((f) => f.endsWith(`/${q}`));
    return hits.length === 1 ? hits[0] : hits.length ? hits : null;
  }
}
