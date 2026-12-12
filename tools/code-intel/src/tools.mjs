// Tool definitions shared by the MCP server and the CLI.

import { formatLayers } from './layers.mjs';
import { formatStatus, formatRefs, formatCommand, formatCommandList, formatAudit, formatFileDeps, formatUnused, formatUnusedImports } from './format.mjs';

const bool = (description) => ({ type: 'boolean', description });

export const TOOLS = [
  {
    name: 'code_intel_status',
    cli: 'status',
    description: 'Index status for the Svelte/TS frontend + Tauri command map of each app in the repository: file counts, symbol and reference counts, parse errors. The index rebuilds incrementally before every call, so results reflect the working tree.',
    inputSchema: { type: 'object', properties: {} },
    run: (ci) => formatStatus(ci),
  },
  {
    name: 'code_intel_refs',
    cli: 'refs',
    positional: 'symbol',
    description:
      'Every reference to a frontend symbol (function, const, class, type, Svelte component) across .svelte/.ts/.js, read from the real AST. Includes Svelte markup: onclick={...} handlers, <Component> tags, use:/transition: directives, {@render}. Follows imports and re-export chains and ignores shadowed locals. Query by name ("openHelp"), component file ("EditInspector.svelte"), or path#name ("lib/help/help-topics.ts#openHelp").',
    inputSchema: {
      type: 'object',
      properties: {
        symbol: { type: 'string', description: 'name, Component.svelte, or path#name' },
        include_tests: bool('also list references from test files (default false)'),
        limit: { type: 'integer', description: 'max rows per symbol (default 200)' },
      },
      required: ['symbol'],
    },
    run: (ci, a) => formatRefs(ci, a.symbol, { includeTests: Boolean(a.include_tests), limit: a.limit ?? 200 }),
  },
  {
    name: 'code_intel_command',
    cli: 'command',
    positional: 'name',
    description:
      "One Tauri command end to end: the Rust #[tauri::command] (file, line, frontend argument names in camelCase), its generate_handler! registration and cfg gates, every frontend invoke('name') with an argument-name check, and indirect mentions (command names passed through wrappers or lookup tables).",
    inputSchema: {
      type: 'object',
      properties: { name: { type: 'string', description: 'command name, e.g. load_timeline_clips' }, include_tests: bool('include test files') },
      required: ['name'],
    },
    run: (ci, a) => formatCommand(ci, a.name, { includeTests: Boolean(a.include_tests) }),
  },
  {
    name: 'code_intel_command_list',
    cli: 'commands',
    description: 'All Tauri commands with registration state and frontend reference counts.',
    inputSchema: { type: 'object', properties: {} },
    run: (ci) => formatCommandList(ci),
  },
  {
    name: 'code_intel_command_audit',
    cli: 'audit',
    description:
      'Checks the frontend <-> Rust command boundary: invokes of undefined or unregistered commands, generate_handler! entries with no function, argument-name mismatches (Tauri expects camelCase keys), #[tauri::command] functions never registered, registered commands nothing in the frontend references, and invokes with computed names.',
    inputSchema: { type: 'object', properties: { include_tests: bool('count calls from test files') } },
    run: (ci, a) => formatAudit(ci, { includeTests: Boolean(a.include_tests) }),
  },
  {
    name: 'code_intel_file_deps',
    cli: 'deps',
    positional: 'file',
    description: 'What a frontend file imports (project files with the names taken, packages, unresolved relative imports) and which files import it, including dynamic import() and re-exports.',
    inputSchema: {
      type: 'object',
      properties: { file: { type: 'string', description: 'repo path or unique suffix, e.g. lib/timeline/store.svelte.ts' }, include_tests: bool('list test importers too') },
      required: ['file'],
    },
    run: (ci, a) => formatFileDeps(ci, a.file, { includeTests: Boolean(a.include_tests) }),
  },
  {
    name: 'code_intel_unused_exports',
    cli: 'unused',
    positional: 'path_prefix',
    description:
      'Exported frontend symbols that nothing outside their own file references (markup and component tags counted). Symbols used only by tests are listed and flagged unless include_tests is true. A lead for dead code, not proof: string-based or dynamic access is not seen.',
    inputSchema: {
      type: 'object',
      properties: {
        path_prefix: { type: 'string', description: 'limit to files under this path, e.g. app/src/lib/edit/' },
        include_tests: bool('treat test usage as usage'),
        include_types: bool('also list exported types/interfaces (noisy: many are exported only as part of a signature)'),
        only: { type: 'string', enum: ['dead', 'file-local', 'test-only', 'reexport-only'], description: 'show one group: dead (used nowhere), file-local (only its own file uses it; the export can go), test-only, reexport-only (only an unused re-export reaches it)' },
      },
    },
    run: (ci, a) =>
      formatUnused(ci, { pathPrefix: a.path_prefix ?? '', includeTests: Boolean(a.include_tests), includeTypes: Boolean(a.include_types), only: a.only ?? null }),
  },
  {
    name: 'code_intel_unused_imports',
    cli: 'unused-imports',
    positional: 'path_prefix',
    description:
      'Imports a frontend file never uses (script, markup, component tags, directives, types and re-exports all count as uses). Side-effect imports are not listed.',
    inputSchema: {
      type: 'object',
      properties: {
        path_prefix: { type: 'string', description: 'limit to files under this path, e.g. app/src/lib/audio/' },
        include_tests: bool('check test files too'),
      },
    },
    run: (ci, a) => formatUnusedImports(ci, { pathPrefix: a.path_prefix ?? '', includeTests: Boolean(a.include_tests) }),
  },
  {
    name: 'code_intel_layers',
    cli: 'layers',
    description:
      'Checks the architecture layer rules in code-intel.json (repository root): a file in one layer may not import a file in a layer it lists under may_not_import. Edges are frontend imports and Rust crate:: paths. Reports each violation with file and line.',
    inputSchema: { type: 'object', properties: {} },
    run: (ci) => formatLayers(ci, ci.layers ?? []),
  },
];

// Every tool takes an optional `app` for repositories with several Tauri apps.
for (const t of TOOLS) {
  t.inputSchema.properties.app = { type: 'string', description: 'app name when the repository has several Tauri apps (default: all)' };
}
