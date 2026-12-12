// Per-file extraction for the Svelte/TypeScript frontend.
//
// Every .svelte, .ts and .js file is parsed with the parsers the app already
// ships (svelte/compiler and acorn + @sveltejs/acorn-typescript), so markup
// expressions, component tags and directives are read from a real AST, not
// guessed from text. Each file yields plain JSON (imports, exports, top-level
// names, references and string literals) that the engine links afterwards.

import fs from 'node:fs';
import path from 'node:path';
import { createRequire } from 'node:module';
import { LineIndex } from './files.mjs';

const TAURI_CORE = '@tauri-apps/api/core';
const IDENT_LITERAL = /^[a-z][a-z0-9_]{1,80}$/;

let parsers = null;

/** Loads the parsers from the app's node_modules (no extra dependencies). */
export function loadParsers(appDir) {
  if (parsers) return parsers;
  const req = createRequire(path.join(appDir, 'package.json'));
  const svelte = req('svelte/compiler');
  const acorn = req('acorn');
  const { tsPlugin } = req('@sveltejs/acorn-typescript');
  parsers = { svelte, TsParser: acorn.Parser.extend(tsPlugin()) };
  return parsers;
}

// acorn-typescript trips on type-only export lists. Offsets and newlines are
// kept in both rewrites:
// - `export type { A } from './x'` becomes a plain re-export (the link is kept);
// - `export type { A, B };` is blanked: acorn's export check rejects names that
//   exist only as types, and the list carries no runtime references.
function blankTypeOnlyExportLists(src) {
  return src.replace(/^([ \t]*export\s+)type(\s*\{[^}]*\}\s*)(from\s*(['"])[^'"]*\4)?\s*;?/gm, (m, head, list, from) =>
    from ? `${head}    ${m.slice(head.length + 4)}` : m.replace(/[^\n]/g, ' '),
  );
}

function parseTs(src) {
  const { TsParser } = parsers;
  return TsParser.parse(blankTypeOnlyExportLists(src), {
    ecmaVersion: 'latest',
    sourceType: 'module',
    locations: true,
    allowHashBang: true,
  });
}

// ---------------------------------------------------------------------------
// Binding helpers

function patternIds(p, out = []) {
  if (!p) return out;
  switch (p.type) {
    case 'Identifier':
      out.push(p);
      break;
    case 'ObjectPattern':
      for (const prop of p.properties) patternIds(prop.type === 'RestElement' ? prop.argument : prop.value, out);
      break;
    case 'ArrayPattern':
      for (const el of p.elements) patternIds(el, out);
      break;
    case 'RestElement':
      patternIds(p.argument, out);
      break;
    case 'AssignmentPattern':
      patternIds(p.left, out);
      break;
    case 'TSParameterProperty':
      patternIds(p.parameter, out);
      break;
    default:
      break;
  }
  return out;
}

function unwrapExport(stmt) {
  if ((stmt.type === 'ExportNamedDeclaration' || stmt.type === 'ExportDefaultDeclaration') && stmt.declaration) {
    return stmt.declaration;
  }
  return stmt;
}

/** Names a statement list declares directly (let/const/var/function/class/enum/type). */
function declaredIn(statements, declIds, { includeTypes = false } = {}) {
  const names = new Map();
  const add = (id, declKind) => {
    if (!id) return;
    declIds.add(id);
    if (!names.has(id.name)) names.set(id.name, { declKind, start: id.start });
  };
  for (const raw of statements) {
    const s = unwrapExport(raw);
    switch (s.type) {
      case 'VariableDeclaration':
        for (const d of s.declarations) {
          const isFn = d.init && /Function/.test(d.init.type);
          for (const id of patternIds(d.id)) add(id, isFn ? 'function' : s.kind);
        }
        break;
      case 'FunctionDeclaration':
      case 'TSDeclareFunction':
        add(s.id, 'function');
        break;
      case 'ClassDeclaration':
        add(s.id, 'class');
        break;
      case 'TSEnumDeclaration':
        add(s.id, 'enum');
        break;
      case 'TSInterfaceDeclaration':
        if (includeTypes) add(s.id, 'interface');
        else declIds.add(s.id);
        break;
      case 'TSTypeAliasDeclaration':
        if (includeTypes) add(s.id, 'type');
        else declIds.add(s.id);
        break;
      default:
        break;
    }
  }
  return names;
}

// TS nodes that hold runtime values; every other TS* node is a type position.
const TS_VALUE_NODES = new Set([
  'TSAsExpression',
  'TSSatisfiesExpression',
  'TSNonNullExpression',
  'TSInstantiationExpression',
  'TSEnumDeclaration',
  'TSEnumMember',
  'TSEnumBody',
  'TSParameterProperty',
  'TSExportAssignment',
  'TSModuleDeclaration',
  'TSModuleBlock',
  'TSDeclareFunction',
]);

const SKIP_KEYS = new Set(['loc', 'metadata', 'parent', 'leadingComments', 'trailingComments', 'range']);

// ---------------------------------------------------------------------------
// Extraction

/**
 * Extracts one frontend file. Returns a JSON-serialisable record.
 * @param {string} root repository root
 * @param {string} file repository-relative path
 */
export function extractFrontendFile(root, file) {
  const src = fs.readFileSync(path.join(root, file), 'utf8');
  const lines = new LineIndex(src);
  const isSvelte = file.endsWith('.svelte');
  const rec = {
    file,
    lang: isSvelte ? 'svelte' : file.endsWith('.ts') ? 'ts' : 'js',
    imports: [],
    exports: [],
    topLevel: {},
    refs: [],
    literals: [],
    words: [],
    wrappers: [],
    dynamicInvokes: [],
    dynamicImports: [],
    bindThis: [], // <Comp bind:this={x}>: { local: 'x', component: 'Comp' }
    error: null,
  };

  let programs = [];
  let fragment = null;
  try {
    if (isSvelte) {
      const ast = parsers.svelte.parse(src, { modern: true, filename: file });
      if (ast.module?.content) programs.push({ program: ast.module.content, context: 'module-script' });
      if (ast.instance?.content) programs.push({ program: ast.instance.content, context: 'script' });
      fragment = ast.fragment;
    } else {
      programs.push({ program: parseTs(src), context: 'script' });
    }
  } catch (e) {
    rec.error = String(e?.message ?? e).slice(0, 300);
    return rec;
  }

  const declIds = new WeakSet();

  // --- imports, exports and top-level names (module scope) ----------------
  const importLocals = new Map(); // local -> import record
  const topLevel = new Map();
  for (const { program } of programs) {
    for (const stmt of program.body) {
      if (stmt.type === 'ImportDeclaration') {
        const source = stmt.source.value;
        const typeOnly = stmt.importKind === 'type';
        for (const sp of stmt.specifiers) {
          declIds.add(sp.local);
          const imported =
            sp.type === 'ImportDefaultSpecifier'
              ? 'default'
              : sp.type === 'ImportNamespaceSpecifier'
                ? '*'
                : sp.imported.type === 'Identifier'
                  ? sp.imported.name
                  : String(sp.imported.value);
          const r = {
            local: sp.local.name,
            imported,
            source,
            typeOnly: typeOnly || sp.importKind === 'type',
            line: lines.line(stmt.start),
          };
          importLocals.set(r.local, r);
          rec.imports.push(r);
        }
        if (stmt.specifiers.length === 0) {
          rec.imports.push({ local: null, imported: null, source, typeOnly, line: lines.line(stmt.start) });
        }
      } else if (stmt.type === 'ExportNamedDeclaration') {
        const line = lines.line(stmt.start);
        if (stmt.declaration) {
          const d = stmt.declaration;
          const ids =
            d.type === 'VariableDeclaration'
              ? d.declarations.flatMap((x) => patternIds(x.id))
              : d.id
                ? [d.id]
                : [];
          for (const id of ids) rec.exports.push({ name: id.name, local: id.name, line, form: 'decl' });
        }
        for (const sp of stmt.specifiers ?? []) {
          const localName = sp.local.type === 'Identifier' ? sp.local.name : String(sp.local.value);
          const exported = sp.exported.type === 'Identifier' ? sp.exported.name : String(sp.exported.value);
          if (stmt.source) {
            rec.exports.push({ name: exported, imported: localName, source: stmt.source.value, line, form: 'reexport' });
          } else {
            rec.exports.push({ name: exported, local: localName, line, form: 'specifier' });
          }
        }
      } else if (stmt.type === 'ExportDefaultDeclaration') {
        const d = stmt.declaration;
        const local = d?.id?.name ?? (d?.type === 'Identifier' ? d.name : null);
        rec.exports.push({ name: 'default', local, line: lines.line(stmt.start), form: 'default' });
      } else if (stmt.type === 'ExportAllDeclaration') {
        rec.exports.push({
          name: stmt.exported ? (stmt.exported.name ?? String(stmt.exported.value)) : '*',
          source: stmt.source.value,
          line: lines.line(stmt.start),
          form: 'star',
        });
      }
    }
    for (const [name, info] of declaredIn(program.body, declIds, { includeTypes: true })) {
      if (!topLevel.has(name)) topLevel.set(name, { declKind: info.declKind, line: lines.line(info.start) });
    }
  }
  if (isSvelte) {
    // A component is its file's default export.
    rec.exports.push({ name: 'default', local: null, line: 1, form: 'component' });
    // Snippets declared at the root of the template are visible to the script.
    for (const n of fragment?.nodes ?? []) {
      if (n.type === 'SnippetBlock' && n.expression?.type === 'Identifier') {
        declIds.add(n.expression);
        if (!topLevel.has(n.expression.name)) {
          topLevel.set(n.expression.name, { declKind: 'snippet', line: lines.line(n.start) });
        }
      }
    }
  }
  for (const [name, info] of topLevel) rec.topLevel[name] = info;

  // invoke bindings: `import { invoke } from '@tauri-apps/api/core'` (any alias)
  const invokeLocals = new Set();
  const coreNamespaces = new Set();
  for (const imp of rec.imports) {
    if (imp.source !== TAURI_CORE || !imp.local) continue;
    if (imp.imported === 'invoke') invokeLocals.add(imp.local);
    if (imp.imported === '*') coreNamespaces.add(imp.local);
  }

  // --- walk ----------------------------------------------------------------
  const scopes = []; // inner scopes only; module scope is importLocals/topLevel
  const enclosing = []; // human-readable caller context
  const fnStack = []; // { name, params } of the functions being walked
  let context = 'script';
  let inType = 0;

  const shadowed = (name) => {
    for (let i = scopes.length - 1; i >= 0; i--) if (scopes[i].has(name)) return true;
    return false;
  };
  const pushScope = (names) => scopes.push(names instanceof Set ? names : new Set(names));
  const currentEnclosing = () => (enclosing.length ? enclosing[enclosing.length - 1] : '(top level)');

  // Bindings from `const m = await import('./x')` / `const { a } = await import('./x')`,
  // tied to the scope that declares them so later shadowing still applies.
  const dynBindings = new Map(); // name -> [{ scope, source, imported }]
  const dynLookup = (name) => {
    const list = dynBindings.get(name);
    if (!list) return null;
    for (let i = scopes.length - 1; i >= 0; i--) {
      if (scopes[i].has(name)) return list.find((b) => b.scope === scopes[i]) ?? null;
    }
    return list.find((b) => b.scope === null) ?? null;
  };
  const noteDynamicImport = (decl) => {
    let init = decl.init;
    if (init?.type === 'AwaitExpression') init = init.argument;
    if (init?.type !== 'ImportExpression') return;
    const source = literalString(init.source);
    if (source == null) return;
    const id = decl.id;
    const declaringScope = (name) => {
      for (let i = scopes.length - 1; i >= 0; i--) if (scopes[i].has(name)) return scopes[i];
      return null;
    };
    const add = (name, imported) => {
      if (!dynBindings.has(name)) dynBindings.set(name, []);
      dynBindings.get(name).push({ scope: declaringScope(name), source, imported });
    };
    if (id.type === 'Identifier') add(id.name, '*');
    else if (id.type === 'ObjectPattern') {
      for (const p of id.properties) {
        if (p.type !== 'Property' || p.computed) continue;
        const v = p.value.type === 'AssignmentPattern' ? p.value.left : p.value;
        if (v.type === 'Identifier') add(v.name, String(p.key.name ?? p.key.value));
      }
    }
  };

  const record = (name, node, kind, member = null) => {
    const dyn = dynLookup(name);
    if (dyn) {
      if (dyn.imported === '*' && !member) return; // the namespace object itself
      rec.refs.push({ name, member, kind, context, line: lines.line(node.start), enclosing: currentEnclosing(), dyn: { source: dyn.source, imported: dyn.imported } });
      return;
    }
    if (shadowed(name)) return;
    if (!importLocals.has(name) && !topLevel.has(name)) return;
    rec.refs.push({
      name,
      member,
      kind,
      context,
      line: lines.line(node.start),
      enclosing: currentEnclosing(),
    });
  };

  const fnName = (node, parent, key) => {
    if (node.id?.name) return node.id.name;
    if (parent?.type === 'VariableDeclarator' && parent.id?.type === 'Identifier') return parent.id.name;
    if ((parent?.type === 'Property' || parent?.type === 'MethodDefinition' || parent?.type === 'PropertyDefinition') && parent.key) {
      const k = parent.key.name ?? parent.key.value;
      if (k != null) return String(k);
    }
    if (parent?.type === 'AssignmentExpression') {
      const l = parent.left;
      if (l.type === 'Identifier') return l.name;
      if (l.type === 'MemberExpression' && !l.computed) return l.property.name;
    }
    return null;
  };

  const literalString = (node) => {
    if (node.type === 'Literal' && typeof node.value === 'string') return node.value;
    if (node.type === 'TemplateLiteral' && node.expressions.length === 0) return node.quasis[0]?.value?.cooked ?? null;
    return null;
  };

  const isInvokeCallee = (callee) => {
    if (callee.type === 'Identifier') return invokeLocals.has(callee.name) && !shadowed(callee.name);
    if (callee.type === 'MemberExpression' && !callee.computed && callee.object.type === 'Identifier') {
      return coreNamespaces.has(callee.object.name) && callee.property.name === 'invoke' && !shadowed(callee.object.name);
    }
    return false;
  };

  const describeArgs = (arg) => {
    if (!arg) return { keys: [], spread: false, known: true };
    if (arg.type === 'ObjectExpression') {
      const keys = [];
      let spread = false;
      for (const p of arg.properties) {
        if (p.type === 'SpreadElement') spread = true;
        else if (!p.computed && p.key) keys.push(String(p.key.name ?? p.key.value));
        else spread = true;
      }
      return { keys, spread, known: true };
    }
    return { keys: [], spread: false, known: false };
  };

  const isInjectedInvoke = (callee) => {
    if (callee.type === 'Identifier') return /^(invoke|tauriInvoke|invokeFn|invokeCommand)$/.test(callee.name);
    if (callee.type === 'MemberExpression' && !callee.computed) return /^(invoke|tauriInvoke|invokeFn)$/.test(callee.property.name);
    return false;
  };

  const calleeLabel = (callee) => {
    if (callee.type === 'Identifier') return callee.name;
    if (callee.type === 'MemberExpression' && !callee.computed) return `${calleeLabel(callee.object)}.${callee.property.name}`;
    if (callee.type === 'ThisExpression') return 'this';
    return callee.type;
  };

  const handleLiteral = (node, parent, key, index) => {
    const value = literalString(node);
    if (value == null) return;
    if (!IDENT_LITERAL.test(value)) {
      // Whitespace-separated name lists (e.g. the undo ledger's command table):
      // keep snake_case words so a command listed there is not reported unused.
      if (/\s/.test(value) && value.includes('_')) {
        const line = lines.line(node.start);
        for (const w of new Set(value.split(/[\s,;|]+/))) {
          if (w.includes('_') && IDENT_LITERAL.test(w)) rec.words.push({ value: w, line });
        }
      }
      return;
    }
    const entry = {
      value,
      line: lines.line(node.start),
      enclosing: currentEnclosing(),
      context,
      direct: false,
      via: null,
    };
    if (parent?.type === 'CallExpression' && key === 'arguments') {
      if (index === 0 && isInvokeCallee(parent.callee)) {
        entry.direct = true;
        entry.args = describeArgs(parent.arguments[1]);
      } else if (index === 0 && isInjectedInvoke(parent.callee)) {
        // dependency-injected invoke: options.invoke('x'), this.#invoke('x'), (invoke) => invoke('x')
        entry.direct = true;
        entry.injected = calleeLabel(parent.callee);
        entry.args = describeArgs(parent.arguments[1]);
      } else {
        entry.via = `${calleeLabel(parent.callee)}() arg ${index}`;
        // kept so the engine can treat calls through invoke wrappers as invokes
        entry.call = {
          callee: calleeLabel(parent.callee),
          head: parent.callee.type === 'Identifier' ? parent.callee.name : null,
          index,
          args: parent.arguments.slice(0, 4).map((a, i) => (i === index ? null : describeArgs(a))),
        };
      }
    } else if (parent?.type === 'Property' && key === 'value') {
      entry.via = `property ${parent.key?.name ?? parent.key?.value ?? '?'}`;
    } else if (parent?.type === 'ArrayExpression') {
      entry.via = 'array element';
    } else if (parent) {
      entry.via = parent.type;
    }
    rec.literals.push(entry);
  };

  const walkPatternDefaults = (p) => {
    // Default values inside binding patterns are references.
    if (!p) return;
    if (p.type === 'AssignmentPattern') {
      walk(p.right, p, 'right');
      walkPatternDefaults(p.left);
    } else if (p.type === 'ObjectPattern') {
      for (const prop of p.properties) {
        if (prop.type === 'RestElement') walkPatternDefaults(prop.argument);
        else {
          if (prop.computed) walk(prop.key, prop, 'key');
          walkPatternDefaults(prop.value);
        }
      }
    } else if (p.type === 'ArrayPattern') {
      for (const el of p.elements) walkPatternDefaults(el);
    } else if (p.type === 'RestElement') {
      walkPatternDefaults(p.argument);
    } else if (p.type === 'TSParameterProperty') {
      walkPatternDefaults(p.parameter);
    }
    if (p.typeAnnotation) walk(p.typeAnnotation, p, 'typeAnnotation');
  };

  const bindPattern = (p, scope) => {
    for (const id of patternIds(p)) {
      declIds.add(id);
      scope?.add(id.name);
    }
  };

  const walkChildren = (node, skip = null) => {
    for (const k of Object.keys(node)) {
      if (SKIP_KEYS.has(k) || (skip && skip.has(k))) continue;
      const v = node[k];
      if (Array.isArray(v)) v.forEach((c, i) => walk(c, node, k, i));
      else if (v && typeof v === 'object' && typeof v.type === 'string') walk(v, node, k, 0);
    }
  };

  const walkFunction = (node, parent, key) => {
    const name = fnName(node, parent, key);
    const scope = new Set();
    if (node.id) {
      declIds.add(node.id);
      if (node.type !== 'FunctionDeclaration') scope.add(node.id.name);
    }
    for (const p of node.params) bindPattern(p, scope);
    pushScope(scope);
    // Anonymous callbacks are labelled by what receives them: `$effect(λ)`, `onMount(λ)`.
    const label = name ?? (parent?.type === 'CallExpression' && key === 'arguments' ? `${calleeLabel(parent.callee)}(λ)` : 'λ');
    const outer = enclosing.length ? enclosing[enclosing.length - 1] : null;
    enclosing.push(outer && outer !== '(top level)' && !(name && name.includes('.')) ? `${outer} › ${label}` : label);
    fnStack.push({ name, params: node.params.map(paramName) });
    for (const p of node.params) walkPatternDefaults(p);
    if (node.returnType) walk(node.returnType, node, 'returnType');
    if (node.typeParameters) walk(node.typeParameters, node, 'typeParameters');
    if (node.body) walk(node.body, node, 'body');
    fnStack.pop();
    enclosing.pop();
    scopes.pop();
  };

  const paramName = (p) => (p.type === 'Identifier' ? p.name : p.type === 'AssignmentPattern' && p.left.type === 'Identifier' ? p.left.name : p.type === 'TSParameterProperty' ? paramName(p.parameter) : null);

  // A function that forwards one of its own parameters as the command name to
  // invoke() is a wrapper; calls to it with a literal name count as invokes.
  const noteWrapper = (call) => {
    const fn = fnStack[fnStack.length - 1];
    const a0 = call.arguments[0];
    if (!fn?.name || a0?.type !== 'Identifier') return false;
    const cmdIndex = fn.params.indexOf(a0.name);
    if (cmdIndex === -1) return false;
    const a1 = call.arguments[1];
    const argsIndex = a1?.type === 'Identifier' ? fn.params.indexOf(a1.name) : -1;
    const simple = fn.name.split('.').pop();
    if (!rec.wrappers.some((w) => w.name === simple && w.cmdIndex === cmdIndex)) {
      rec.wrappers.push({ name: simple, qualified: fn.name, cmdIndex, argsIndex: argsIndex === -1 ? null : argsIndex, line: lines.line(call.start) });
    }
    return true;
  };

  function walk(node, parent, key, index) {
    if (!node || typeof node !== 'object') return;
    const t = node.type;
    const enteringType = t.startsWith('TS') && !TS_VALUE_NODES.has(t);
    if (enteringType) inType++;
    try {
      switch (t) {
        case 'ImportDeclaration':
          return;
        case 'ExportNamedDeclaration':
          if (node.source) return;
          if (node.declaration) walk(node.declaration, node, 'declaration');
          for (const sp of node.specifiers ?? []) {
            if (sp.local?.type === 'Identifier') record(sp.local.name, sp.local, 'export');
          }
          return;
        case 'ExportAllDeclaration':
          return;
        case 'Identifier': {
          if (declIds.has(node)) {
            if (node.typeAnnotation) walk(node.typeAnnotation, node, 'typeAnnotation');
            return;
          }
          let kind = inType ? 'type' : 'ref';
          if (!inType && parent?.type === 'CallExpression' && key === 'callee') kind = 'call';
          else if (!inType && parent?.type === 'NewExpression' && key === 'callee') kind = 'new';
          else if (!inType && parent?.type === 'TaggedTemplateExpression' && key === 'tag') kind = 'call';
          record(node.name, node, kind);
          if (node.typeAnnotation) walk(node.typeAnnotation, node, 'typeAnnotation');
          return;
        }
        case 'Literal':
        case 'TemplateLiteral':
          if (!inType) handleLiteral(node, parent, key, index);
          if (t === 'TemplateLiteral') {
            if (parent?.type === 'CallExpression' && key === 'arguments' && index === 0 && isInvokeCallee(parent.callee) && node.expressions.length) {
              rec.dynamicInvokes.push({ line: lines.line(node.start), enclosing: currentEnclosing(), arg: 'template string' });
            }
            walkChildren(node);
          }
          return;
        case 'CallExpression':
          if (isInvokeCallee(node.callee)) {
            const a0 = node.arguments[0];
            if (a0 && literalString(a0) == null && a0.type !== 'TemplateLiteral') {
              rec.dynamicInvokes.push({
                line: lines.line(node.start),
                enclosing: currentEnclosing(),
                arg: src.slice(a0.start, Math.min(a0.end, a0.start + 60)),
                wrapper: noteWrapper(node),
              });
            }
          }
          walkChildren(node);
          return;
        case 'ImportExpression':
          if (literalString(node.source) != null) {
            rec.dynamicImports.push({ source: literalString(node.source), line: lines.line(node.start) });
          }
          walkChildren(node);
          return;
        case 'MemberExpression': {
          const obj = node.object;
          if (!node.computed && obj.type === 'Identifier' && !declIds.has(obj) && (importLocals.get(obj.name)?.imported === '*' || dynLookup(obj.name)?.imported === '*')) {
            let kind = inType ? 'type' : 'ref';
            if (!inType && parent?.type === 'CallExpression' && key === 'callee') kind = 'call';
            record(obj.name, obj, kind, node.property.name);
          } else if (!node.computed && obj.type === 'Identifier' && !declIds.has(obj)) {
            // same as walking the identifier, but keeps the member name (bind:this instance calls use it)
            record(obj.name, obj, inType ? 'type' : 'ref', node.property.name);
          } else {
            walk(obj, node, 'object');
          }
          if (node.computed) walk(node.property, node, 'property');
          return;
        }
        case 'Property':
          if (node.computed) walk(node.key, node, 'key');
          if (node.shorthand && node.value?.type === 'Identifier' && node.key === node.value) {
            walk(node.value, node, 'value');
            return;
          }
          if (node.value && /Function/.test(node.value.type)) walkFunction(node.value, node, 'value');
          else walk(node.value, node, 'value');
          return;
        case 'PropertyDefinition':
        case 'MethodDefinition':
        case 'TSAbstractMethodDefinition':
        case 'TSAbstractPropertyDefinition': {
          if (node.computed) walk(node.key, node, 'key');
          for (const d of node.decorators ?? []) walk(d, node, 'decorators');
          if (node.typeAnnotation) walk(node.typeAnnotation, node, 'typeAnnotation');
          const v = node.value;
          if (v && /Function/.test(v.type)) walkFunction(v, node, 'value');
          else if (v) walk(v, node, 'value');
          return;
        }
        case 'ClassDeclaration':
        case 'ClassExpression': {
          if (node.id) declIds.add(node.id);
          const className = node.id?.name ?? fnName(node, parent, key) ?? '(class)';
          if (node.superClass) walk(node.superClass, node, 'superClass');
          for (const k of ['superTypeArguments', 'superTypeParameters', 'implements', 'typeParameters', 'decorators']) {
            const v = node[k];
            if (Array.isArray(v)) v.forEach((c, i) => walk(c, node, k, i));
            else if (v) walk(v, node, k);
          }
          enclosing.push(className);
          const scope = new Set(node.id && t === 'ClassExpression' ? [node.id.name] : []);
          pushScope(scope);
          for (const m of node.body.body) {
            if ((m.type === 'MethodDefinition' || m.type === 'TSAbstractMethodDefinition') && m.value) {
              const mk = m.key?.name ?? m.key?.value ?? '(computed)';
              enclosing.push(`${className}.${mk}`);
              if (m.computed) walk(m.key, m, 'key');
              const f = m.value;
              const fscope = new Set();
              for (const p of f.params) bindPattern(p, fscope);
              pushScope(fscope);
              fnStack.push({ name: `${className}.${mk}`, params: f.params.map(paramName) });
              for (const p of f.params) walkPatternDefaults(p);
              if (f.returnType) walk(f.returnType, f, 'returnType');
              if (f.body) walk(f.body, f, 'body');
              fnStack.pop();
              scopes.pop();
              enclosing.pop();
            } else {
              walk(m, node.body, 'body');
            }
          }
          scopes.pop();
          enclosing.pop();
          return;
        }
        case 'FunctionDeclaration':
        case 'FunctionExpression':
        case 'ArrowFunctionExpression':
        case 'TSDeclareFunction':
          walkFunction(node, parent, key);
          return;
        case 'AssignmentExpression':
          // `({ a, b } = await import('./x'))` / `m = await import('./x')` into variables declared earlier
          if (node.operator === '=') noteDynamicImport({ id: node.left, init: node.right });
          walkChildren(node);
          return;
        case 'VariableDeclarator': {
          for (const id of patternIds(node.id)) declIds.add(id);
          noteDynamicImport(node);
          walkPatternDefaults(node.id);
          if (node.init && /Function/.test(node.init.type)) walkFunction(node.init, node, 'init');
          else if (node.init) walk(node.init, node, 'init');
          return;
        }
        case 'Program':
          walkChildren(node);
          return;
        case 'BlockStatement':
        case 'StaticBlock':
        case 'TSModuleBlock': {
          pushScope(new Set(declaredIn(node.body, declIds).keys()));
          walkChildren(node);
          scopes.pop();
          return;
        }
        case 'ForStatement':
        case 'ForInStatement':
        case 'ForOfStatement': {
          const scope = new Set();
          const decl = t === 'ForStatement' ? node.init : node.left;
          if (decl?.type === 'VariableDeclaration') for (const d of decl.declarations) bindPattern(d.id, scope);
          pushScope(scope);
          walkChildren(node);
          scopes.pop();
          return;
        }
        case 'CatchClause': {
          const scope = new Set();
          if (node.param) bindPattern(node.param, scope);
          pushScope(scope);
          if (node.param) walkPatternDefaults(node.param);
          walk(node.body, node, 'body');
          scopes.pop();
          return;
        }
        case 'LabeledStatement':
          walk(node.body, node, 'body');
          return;
        case 'BreakStatement':
        case 'ContinueStatement':
          return;
        case 'TSPropertySignature':
        case 'TSMethodSignature':
          if (node.computed) walk(node.key, node, 'key');
          walkChildren(node, new Set(['key']));
          return;
        case 'TSEnumMember':
          if (node.initializer) walk(node.initializer, node, 'initializer');
          return;
        case 'TSEnumDeclaration':
          if (node.id) declIds.add(node.id);
          walkChildren(node, new Set(['id']));
          return;
        case 'TSInterfaceDeclaration':
        case 'TSTypeAliasDeclaration': {
          if (node.id) declIds.add(node.id);
          const scope = new Set((node.typeParameters?.params ?? []).map((p) => p.name?.name ?? p.name).filter(Boolean));
          pushScope(scope);
          walkChildren(node, new Set(['id']));
          scopes.pop();
          return;
        }
        case 'TSTypeParameter':
          if (node.constraint) walk(node.constraint, node, 'constraint');
          if (node.default) walk(node.default, node, 'default');
          return;
        case 'TSQualifiedName':
          walk(node.left, node, 'left');
          return;
        case 'TSModuleDeclaration':
          if (node.body) walk(node.body, node, 'body');
          return;

        // ---- Svelte template --------------------------------------------
        case 'Fragment': {
          const scope = new Set();
          for (const n of node.nodes ?? []) {
            if (n.type === 'ConstTag') for (const d of n.declaration.declarations) bindPattern(d.id, scope);
            if (n.type === 'SnippetBlock' && n.expression?.type === 'Identifier' && !declIds.has(n.expression)) {
              declIds.add(n.expression);
              scope.add(n.expression.name);
            }
          }
          pushScope(scope);
          walkChildren(node);
          scopes.pop();
          return;
        }
        case 'ConstTag':
          for (const d of node.declaration.declarations) {
            walkPatternDefaults(d.id);
            if (d.init) walk(d.init, d, 'init');
          }
          return;
        case 'Component':
        case 'RegularElement':
        case 'SvelteElement':
        case 'SvelteComponent':
        case 'SvelteSelf':
        case 'SvelteWindow':
        case 'SvelteDocument':
        case 'SvelteBody':
        case 'SvelteHead':
        case 'SvelteFragment':
        case 'SvelteBoundary':
        case 'TitleElement':
        case 'SlotElement': {
          const tag = `<${node.name}>`;
          if (t === 'Component') {
            const head = node.name.split('.')[0];
            const member = node.name.includes('.') ? node.name.split('.').slice(1).join('.') : null;
            record(head, node, 'component', member);
            for (const a of node.attributes ?? []) {
              if (a.type === 'BindDirective' && a.name === 'this' && a.expression?.type === 'Identifier' && !member) {
                rec.bindThis.push({ local: a.expression.name, component: head });
              }
            }
          }
          const scope = new Set();
          for (const a of node.attributes ?? []) if (a.type === 'LetDirective') scope.add(a.expression?.name ?? a.name);
          for (const a of node.attributes ?? []) {
            const label = a.name ? `<${node.name} ${a.type === 'Attribute' ? a.name : `${directivePrefix(a.type)}${a.name}`}>` : tag;
            enclosing.push(label);
            walk(a, node, 'attributes');
            enclosing.pop();
          }
          if (node.expression) {
            enclosing.push(`<${node.name} this>`);
            walk(node.expression, node, 'expression');
            enclosing.pop();
          }
          if (node.tag && typeof node.tag === 'object') walk(node.tag, node, 'tag');
          pushScope(scope);
          enclosing.push(tag);
          if (node.fragment) walk(node.fragment, node, 'fragment');
          enclosing.pop();
          scopes.pop();
          return;
        }
        case 'UseDirective':
        case 'TransitionDirective':
        case 'AnimateDirective': {
          const head = node.name.split('.')[0];
          const kind = t === 'UseDirective' ? 'action' : t === 'AnimateDirective' ? 'animate' : 'transition';
          record(head, node, kind, node.name.includes('.') ? node.name.split('.').slice(1).join('.') : null);
          if (node.expression) walk(node.expression, node, 'expression');
          return;
        }
        case 'LetDirective':
          return;
        case 'EachBlock': {
          walk(node.expression, node, 'expression');
          const scope = new Set();
          if (node.context) bindPattern(node.context, scope);
          if (typeof node.index === 'string') scope.add(node.index);
          pushScope(scope);
          if (node.context) walkPatternDefaults(node.context);
          if (node.key) walk(node.key, node, 'key');
          enclosing.push('{#each}');
          if (node.body) walk(node.body, node, 'body');
          enclosing.pop();
          scopes.pop();
          if (node.fallback) walk(node.fallback, node, 'fallback');
          return;
        }
        case 'SnippetBlock': {
          const scope = new Set();
          for (const p of node.parameters ?? []) bindPattern(p, scope);
          pushScope(scope);
          for (const p of node.parameters ?? []) walkPatternDefaults(p);
          enclosing.push(`{#snippet ${node.expression?.name ?? ''}}`);
          walk(node.body, node, 'body');
          enclosing.pop();
          scopes.pop();
          return;
        }
        case 'AwaitBlock': {
          walk(node.expression, node, 'expression');
          if (node.pending) walk(node.pending, node, 'pending');
          const scope = new Set();
          if (node.value) bindPattern(node.value, scope);
          pushScope(scope);
          if (node.then) walk(node.then, node, 'then');
          scopes.pop();
          const escope = new Set();
          if (node.error) bindPattern(node.error, escope);
          pushScope(escope);
          if (node.catch) walk(node.catch, node, 'catch');
          scopes.pop();
          return;
        }
        default:
          walkChildren(node);
          return;
      }
    } finally {
      if (enteringType) inType--;
    }
  }

  for (const { program, context: c } of programs) {
    context = c;
    walk(program, null, null, 0);
  }
  if (fragment) {
    context = 'markup';
    enclosing.push('(markup)');
    walk(fragment, null, null, 0);
    enclosing.pop();
  }
  // `export type { A, B as C };` lists are blanked before parsing (see
  // blankTypeOnlyExportLists); record what they export so the names count.
  for (const m of src.matchAll(/^[ \t]*export\s+type\s*\{([^}]*)\}\s*(?!\s*from\b);?/gm)) {
    const line = lines.line(m.index);
    for (const part of m[1].split(',')) {
      const [local, exported = local] = part.trim().split(/\s+as\s+/).map((x) => x.trim());
      if (local) rec.exports.push({ name: exported, local, line, form: 'type-specifier' });
    }
  }
  return rec;
}

function directivePrefix(type) {
  switch (type) {
    case 'OnDirective':
      return 'on:';
    case 'BindDirective':
      return 'bind:';
    case 'ClassDirective':
      return 'class:';
    case 'StyleDirective':
      return 'style:';
    case 'UseDirective':
      return 'use:';
    case 'TransitionDirective':
      return 'transition:';
    case 'AnimateDirective':
      return 'animate:';
    default:
      return '';
  }
}

// ---------------------------------------------------------------------------
// Module resolution (relative specifiers only; the app uses no path aliases)

const RESOLVE_SUFFIXES = ['', '.ts', '.js', '.svelte', '.svelte.ts', '.svelte.js', '.mjs', '/index.ts', '/index.js'];

/** Resolves an import specifier from `fromFile` to a repo-relative file, or null. */
export function resolveSpecifier(fromFile, spec, fileSet) {
  if (!spec.startsWith('.')) return null;
  const base = path.posix.normalize(path.posix.join(path.posix.dirname(fromFile), spec));
  for (const s of RESOLVE_SUFFIXES) {
    if (fileSet.has(base + s)) return base + s;
  }
  // `./x.js` written for a `./x.ts` source
  if (base.endsWith('.js') && fileSet.has(`${base.slice(0, -3)}.ts`)) return `${base.slice(0, -3)}.ts`;
  return null;
}
