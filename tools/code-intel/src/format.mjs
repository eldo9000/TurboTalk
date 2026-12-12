// Compact text output shared by the CLI and the MCP server.

const pad = (s, n) => String(s).padEnd(n);

function groupByFile(rows) {
  const m = new Map();
  for (const r of rows) {
    if (!m.has(r.file)) m.set(r.file, []);
    m.get(r.file).push(r);
  }
  return m;
}

const tidy = (enc) => enc.replace(/ › \(anonymous\)/g, ' › λ').replace(/^\(markup\) › /, '');

export function formatStatus(ci) {
  const s = ci.stats;
  const lines = [
    `code-intel index built ${ci.builtAt.toISOString()} in ${s.ms} ms (${s.parsedThisBuild} files re-parsed)`,
    `frontend files: ${s.frontendFiles}   rust files: ${s.rustFiles}`,
    `symbols: ${s.symbols}   references: ${s.references}`,
    `tauri commands defined: ${s.commands}   registered (generate_handler!/collect_commands!): ${s.registered}`,
  ];
  if (s.parseErrors.length) {
    lines.push(`parse errors (${s.parseErrors.length}): these files are NOT indexed`);
    for (const e of s.parseErrors) lines.push(`  ${e.file}: ${e.error}`);
  } else lines.push('parse errors: none');
  return lines.join('\n');
}

export function formatRefs(ci, query, { includeTests = false, limit = 200 } = {}) {
  const syms = ci.findSymbols(query);
  if (!syms.length) {
    const near = [...ci.symbols.values()].filter((s) => s.name.toLowerCase().includes(query.toLowerCase().replace(/^.*#/, ''))).slice(0, 10);
    return [`no frontend symbol matches "${query}".`, ...(near.length ? ['did you mean:', ...near.map((s) => `  ${s.id} (${s.declKind})`)] : [])].join('\n');
  }
  const out = [];
  for (const s of syms) {
    const all = ci.references(s.id, { includeTests: true });
    const refs = includeTests ? all : all.filter((r) => !r.test);
    const files = groupByFile(refs);
    const hidden = all.length - refs.length;
    out.push(
      `${s.name} (${s.declKind}) ${s.file}:${s.line}${s.exportedAs ? (s.exportedAs === s.name || s.exportedAs === 'default' ? ' [exported]' : ` [exported as ${s.exportedAs}]`) : ' [not exported]'}`,
    );
    out.push(`  ${refs.length} reference(s) in ${files.size} file(s)${hidden ? `; ${hidden} more in tests (include_tests to show)` : ''}`);
    let shown = 0;
    for (const [file, rows] of files) {
      out.push(`  ${file}`);
      for (const r of rows.sort((a, b) => a.line - b.line)) {
        if (shown++ >= limit) break;
        out.push(`    L${pad(r.line, 5)} ${pad(r.kind, 9)} ${pad(r.context, 13)} ${tidy(r.enclosing)}${r.member ? `  (.${r.member})` : ''}`);
      }
      if (shown >= limit) {
        out.push(`  … truncated at ${limit} rows`);
        break;
      }
    }
    out.push('');
  }
  if (syms.length > 1) out.unshift(`${syms.length} symbols named "${query}"; qualify as path#name to pick one.\n`);
  return out.join('\n').trimEnd();
}

function fmtDef(d) {
  const params = d.params.filter((p) => !p.injected).map((p) => `${p.jsName}${p.optional ? '?' : ''}: ${p.type}`);
  return [
    `  rust: ${d.path}  ${d.file}:${d.line}${d.async ? '  async' : ''}${d.testOnly ? '  [test-only module]' : ''}`,
    `    frontend args: ${params.length ? `{ ${params.join(', ')} }` : '(none)'}${d.renameAll ? `  rename_all=${d.renameAll}` : ''}`,
    ...(d.cfg.length ? [`    cfg: ${d.cfg.join(' / ')}`] : []),
  ];
}

export function formatCommand(ci, name, { includeTests = false } = {}) {
  const r = ci.commandReport(name);
  if (!r.defs.length) {
    const near = [...ci.commandsByName.keys()].filter((n) => n.includes(name)).slice(0, 15);
    return [`no #[tauri::command] named "${name}".`, ...(near.length ? ['similar:', ...near.map((n) => `  ${n}`)] : [])].join('\n');
  }
  const out = [`command ${name}`];
  for (const d of r.defs) out.push(...fmtDef(d));
  if (r.registration.length) {
    for (const g of r.registration) {
      out.push(`  registered: ${ci.handler.file}:${g.entry.line}${g.entry.cfg.length ? `  cfg(${g.entry.cfg.join(') cfg(')})` : ''}${g.how === 'name' ? '  (matched by name; path differs)' : ''}`);
    }
  } else out.push('  registered: NO, not in generate_handler!; invoking it fails at runtime');
  const uses = r.uses.filter((u) => includeTests || !u.test);
  const direct = uses.filter((u) => u.direct);
  const indirect = uses.filter((u) => !u.direct);
  const checks = new Map(r.checks.map((c) => [c.use, c]));
  out.push(`  frontend: ${direct.length} direct invoke(s), ${indirect.length} other mention(s)${r.uses.length - uses.length ? `; ${r.uses.length - uses.length} in tests hidden` : ''}`);
  for (const u of direct) {
    const c = checks.get(u) ?? {};
    let note = c.status;
    if (c.status === 'mismatch') note = `MISMATCH${c.extra.length ? ` extra=[${c.extra}]` : ''}${c.missing.length ? ` missing=[${c.missing}]` : ''}`;
    if (c.status === 'unknown-args') note = 'args not an object literal (unchecked)';
    if (c.status === 'partial') note = 'object spread (extra keys checked only)';
    const how = u.viaWrapper ? `via ${u.viaWrapper.split(' (')[0]}` : u.injected ? `${u.injected} (injected)` : 'invoke';
    out.push(`    ${u.file}:${u.line}  ${how}  ${tidy(u.enclosing)}  [${note}]`);
  }
  for (const u of indirect) out.push(`    ${u.file}:${u.line}  via ${u.via}  ${tidy(u.enclosing)}`);
  const listings = r.listings.filter((l) => includeTests || !l.test);
  if (listings.length) out.push(`  listed by name in text (not a call): ${listings.map((l) => `${l.file}:${l.line}`).join(', ')}`);
  return out.join('\n');
}

export function formatCommandList(ci) {
  const rows = [...ci.commandsByName.keys()].sort().map((n) => {
    const reg = ci.registration.get(n);
    const uses = ci.commandUses.get(n) ?? [];
    const d = uses.filter((u) => u.direct && !u.test).length;
    const i = uses.filter((u) => !u.direct && !u.test).length;
    return `${pad(n, 52)} ${reg ? 'reg' : '---'}  direct=${d} other=${i}`;
  });
  return [`${rows.length} commands (reg = in generate_handler!)`, ...rows].join('\n');
}

export function formatAudit(ci, { includeTests = false } = {}) {
  const a = ci.commandAudit({ includeTests });
  const out = ['Tauri command audit (frontend <-> Rust)', ''];
  const section = (title, items, render, severity) => {
    out.push(`${severity} ${title}: ${items.length}`);
    for (const it of items) out.push(...[render(it)].flat().map((l) => `    ${l}`));
    out.push('');
  };
  section('invoke() of a command that is not defined', a.unknownInvokes, (u) => `'${u.value}'  ${u.file}:${u.line}  ${tidy(u.enclosing)}`, 'ERROR');
  section('invoked but not registered in generate_handler!', a.notRegisteredButInvoked, (x) => [`${x.name}  (${x.defs[0].file}:${x.defs[0].line})`, ...x.uses.map((u) => `  called at ${u.file}:${u.line}`)], 'ERROR');
  section('generate_handler! entries with no matching #[tauri::command]', a.unresolvedEntries, (e) => `${e.path}  ${ci.handler.file}:${e.line}`, 'ERROR');
  section(
    'argument names that do not match the Rust parameters',
    a.argMismatches,
    (m) => `${m.name}  ${m.use.file}:${m.use.line}${m.extra.length ? `  extra=[${m.extra}]` : ''}${m.missing.length ? `  missing=[${m.missing}]` : ''}  expected={${m.expected}}`,
    'ERROR',
  );
  section('#[tauri::command] functions never registered', a.definedNotRegistered, (x) => `${x.name}  ${x.defs[0].file}:${x.defs[0].line}${x.mentions ? `  (${x.mentions} non-invoke mention(s))` : ''}`, 'WARN ');
  section(
    'registered commands with no frontend reference (may be bridge/e2e-only)',
    a.registeredNoFrontend,
    (x) =>
      `${x.name}  ${x.def.file}:${x.def.line}${x.entry.cfg.length ? `  cfg(${x.entry.cfg.join(') cfg(')})` : ''}${
        x.listedIn.length ? `  (listed in ${[...new Set(x.listedIn.map((l) => l.file.split('/').pop()))].join(', ')})` : ''
      }`,
    'INFO ',
  );
  if (a.externalEntries?.length)
    section('registered from a dependency crate outside this repo (not checked)', a.externalEntries, (e) => `${e.path}  ${ci.handler.file}:${e.line}`, 'INFO ');
  section('marked backend-only (registered on purpose, no frontend caller)', a.backendOnly, (x) => `${x.name}  ${x.def.file}:${x.def.line}${x.reason ? `  ${x.reason}` : ''}`, 'INFO ');
  section('invoke() wrappers detected (calls through them are checked as invokes)', a.wrappers, (w) => `${w.qualified}  ${w.file}:${w.line}  name=arg${w.cmdIndex}${w.argsIndex != null ? ` args=arg${w.argsIndex}` : '  args unchecked'}`, 'INFO ');
  section('invoke() calls with a computed command name (not linked)', a.dynamicInvokes, (d) => `${d.file}:${d.line}  invoke(${d.arg})  ${tidy(d.enclosing)}`, 'INFO ');
  return out.join('\n').trimEnd();
}

export function formatFileDeps(ci, q, { includeTests = false } = {}) {
  const f = ci.resolveFile(q);
  if (!f) return `no indexed frontend file matches "${q}".`;
  if (Array.isArray(f)) return [`"${q}" is ambiguous:`, ...f.map((x) => `  ${x}`)].join('\n');
  const imps = ci.imports(f);
  const local = imps.filter((i) => i.target);
  const external = [...new Set(imps.filter((i) => !i.target && !i.source.startsWith('.')).map((i) => i.source))];
  const broken = imps.filter((i) => !i.target && !i.asset && i.source.startsWith('.'));
  const assets = [...new Set(imps.filter((i) => i.asset).map((i) => i.asset))];
  const importers = ci.importers(f).filter((i) => includeTests || !/__tests__|\.test\./.test(i.file));
  const byTarget = new Map();
  for (const i of local) {
    if (!byTarget.has(i.target)) byTarget.set(i.target, []);
    byTarget.get(i.target).push(i.local ? (i.imported === i.local ? i.local : `${i.imported} as ${i.local}`) : i.imported);
  }
  const out = [f, `  imports ${byTarget.size} project file(s):`];
  for (const [t, names] of byTarget) out.push(`    ${t}  {${[...new Set(names)].join(', ')}}`);
  if (assets.length) out.push(`  assets/data (not indexed): ${assets.join(', ')}`);
  if (external.length) out.push(`  packages: ${external.join(', ')}`);
  if (broken.length) out.push('  UNRESOLVED relative imports:', ...broken.map((b) => `    '${b.source}' at L${b.line}`));
  const uniq = [...new Map(importers.map((i) => [i.file, i])).values()];
  out.push(`  imported by ${uniq.length} file(s):`, ...uniq.map((i) => `    ${i.file}:${i.line}${i.typeOnly ? ' (type-only)' : ''}`));
  return out.join('\n');
}

const UNUSED_GROUPS = [
  ['dead', 'not used anywhere (candidates to delete)'],
  ['file-local', 'used only in their own file (the `export` can go)'],
  ['test-only', 'used outside their file only by tests'],
  ['reexport-only', 're-exported by another file that nothing imports it from (drop the re-export line first)'],
];

export function formatUnused(ci, { pathPrefix = '', includeTests = false, includeTypes = false, only = null, limit = 300 } = {}) {
  const all = ci.unusedExports({ pathPrefix, includeTests, includeTypes });
  const rows = only ? all.filter((r) => r.status === only) : all;
  const out = [
    `${rows.length} exported ${includeTypes ? 'symbol' : 'value'}(s) with no reference outside their own file${pathPrefix ? ` under ${pathPrefix}` : ''}${includeTypes ? '' : ' (types and interfaces skipped; include_types to list them)'}.`,
    'Markup, component tags and re-export chains are counted; dynamic or string-based access is not, so check before deleting.',
  ];
  let shown = 0;
  for (const [status, title] of UNUSED_GROUPS) {
    const group = rows.filter((r) => r.status === status);
    if (!group.length) continue;
    out.push('', `${title}: ${group.length}`);
    for (const r of group) {
      if (shown++ >= limit) break;
      const note = r.file.endsWith('.svelte') && r.declKind !== 'component' ? '  [component instance export: may be reached through a stored or passed component reference]' : '';
      out.push(`  ${r.file}:${r.line}  ${r.name} (${r.declKind})${note}`);
    }
  }
  if (rows.length > limit) out.push(`  … ${rows.length - limit} more (narrow with a path prefix or only=dead)`);
  return out.join('\n');
}

export function formatUnusedImports(ci, { pathPrefix = '', includeTests = false, limit = 300 } = {}) {
  const rows = ci.unusedImports({ pathPrefix, includeTests });
  const out = [`${rows.length} import(s) never used in the importing file${pathPrefix ? ` under ${pathPrefix}` : ''}.`];
  for (const r of rows.slice(0, limit)) {
    const what = r.imported === r.local ? r.local : `${r.imported} as ${r.local}`;
    out.push(`  ${r.file}:${r.line}  ${what}${r.typeOnly ? ' (type)' : ''}  from '${r.source}'`);
  }
  if (rows.length > limit) out.push(`  … ${rows.length - limit} more`);
  return out.join('\n');
}
