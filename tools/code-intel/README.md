# code-intel (TurboTalk copy)

Copied from Flicker's `tools/code-intel` on 2026-12-12 and adapted for
TurboTalk (server name `turbotalk-code-intel`, root-level frontend layout,
parsers loaded from TurboTalk's own `node_modules`). Flicker's copy is
upstream: port fixes in either direction by hand.

It covers what codebase-memory-mcp gets wrong or skips in a Tauri + Svelte app:

- **Svelte markup.** References from `onclick={...}`, `<Component>` tags,
  directives, `{@render}` and `{#each}` / `{#snippet}` scopes, read from the real
  Svelte AST.
- **The frontend <-> Rust command boundary.** Every `invoke('x')` (including
  calls through `src/bindings.ts`) matched to its `#[tauri::command]` and its
  `generate_handler!` registration.
- **Boundary checks.** Unknown or unregistered commands, dangling handler
  entries, and argument-name mismatches.
- **Layer rules.** `layers` checks the rules in the repo-root `code-intel.json`.

For Rust-internal call graphs use codebase-memory (`trace_path`). Development
tool only: nothing here ships in the app. Registered for Claude Code in the
repo's `.mcp.json`; `npm test` here runs its own tests.

## Use

```bash
node tools/code-intel/src/cli.mjs audit                         # check the command boundary
node tools/code-intel/src/cli.mjs refs openHelp                 # who uses a symbol
node tools/code-intel/src/cli.mjs refs Overlay.svelte          # where a component is rendered
node tools/code-intel/src/cli.mjs refs lib/help/help-topics.ts#openHelp
node tools/code-intel/src/cli.mjs command load_timeline_clips   # one command end to end
node tools/code-intel/src/cli.mjs commands                      # all commands, registration, call counts
node tools/code-intel/src/cli.mjs deps lib/timeline/store.svelte.ts
node tools/code-intel/src/cli.mjs unused app/src/lib/edit/      # exported values nothing else uses
node tools/code-intel/src/cli.mjs unused app/src/ --only=dead   # ...that nothing uses at all
node tools/code-intel/src/cli.mjs unused-imports app/src/       # imports a file never uses
node tools/code-intel/src/cli.mjs layers                        # architecture layer rules
node tools/code-intel/src/cli.mjs status
```

## Other repositories

The tool indexes the git repository of the working directory when that repo
holds a Tauri app, else Flicker. `--root=<repo>` (or `CODE_INTEL_ROOT`) picks
one explicitly:

```bash
cd ~/Github/TurboTalk && node ~/Github/Flicker/tools/code-intel/src/cli.mjs audit
node tools/code-intel/src/cli.mjs audit --root=../LibreWin-OS --app=gallery
```

Each tracked `tauri.conf.json` marks an app: the crate is its folder, the
frontend is `src/` beside it. So Flicker is `app/`, TurboTalk is the repo root,
and LibreWin-OS has one app per `apps/*/`. With several apps every command runs
on each one, under an `## app:` header; `--app=<name>` (or the MCP `app`
argument) picks one. Commands registered from a dependency crate that is not in
the repo (LibreWin's `librewin_common` git dependency) are listed as INFO, not
errors. Parsers load from Flicker's `app/node_modules` (the tested versions),
or the app's own when Flicker's are not installed: an older acorn-typescript in
LibreWin's `settings` app failed on its own valid `main.ts`.

A `code-intel.json` at the repo root can list apps by hand
(`"apps": [{ "name", "frontendSrc", "crateSrc", "handlerFile" }]`) and holds the
layer rules.

## Layer rules

`code-intel.json` lists layers, each with `paths` (globs) and `may_not_import`
(layer names). A file belongs to the first layer whose globs match it, so narrow
layers (tests, FFI) go first. Edges are frontend imports (static, dynamic and
re-exports) and Rust `crate::a::b` paths, resolved to `a/b.rs`, `a/b/mod.rs`,
`a.rs` or `a/mod.rs`; `#[cfg(test)]` code is skipped. `layers --strict` exits 1
on a violation. Flicker's rules came from the retired `.jcodemunch.jsonc`; on
2026-11-10 they report 22 existing violations (21 native-runtime files calling
into `cmds/`, one in `canonical_document.rs`), so the check is not a CI gate.

Add `--tests` to include test files, and `--types` to list exported types in
`unused`.

`unused` sorts what it finds into four groups: **dead** (nothing uses it,
not even its own file), **file-local** (only its own file uses it, so only the
`export` keyword can go), **test-only** (only tests use it from outside) and
**reexport-only** (another file re-exports it but nothing imports that
re-export; drop the re-export line before the `export`). `--only=<group>`
shows one. Names destructured from `await import()`, by declaration or by
assignment (`({ a } = await import('./x'))`), count as uses.

A command that is registered on purpose with no frontend caller (a debug
probe, a bridge-only command) can carry a marker in the comments above its
`#[tauri::command]`, so `audit` lists it with its reason instead of as unused:

```rust
// code-intel: backend-only: watchdog self-test, run by hand in debug builds
#[tauri::command]
pub fn diagnostics_debug_stall_main(ms: u64) -> Result<(), String> {
```

`audit --strict` exits 1 on any ERROR finding or on a file that fails to
parse. `scripts/local-ci.sh` runs it as gate `[1c/8]` (after this tool's own
tests), so a renamed command, a missing registration or a wrong argument key
fails local CI before the cargo steps.

The same tools are served over MCP by `src/mcp-server.mjs` (registered for
Claude Code as `flicker-code-intel`, user-wide, so it follows the session's
repository): `code_intel_refs`, `code_intel_command`,
`code_intel_command_list`, `code_intel_command_audit`, `code_intel_file_deps`,
`code_intel_unused_exports`, `code_intel_unused_imports`, `code_intel_layers` and `code_intel_status`.

## How it works

- Parsers are the ones the app already installs (`app/node_modules`:
  `svelte/compiler`, `acorn`, `@sveltejs/acorn-typescript`), so there are no new
  dependencies. Run `npm install` in `app/` first.
- Files come from `git ls-files` (tracked plus untracked, not ignored) under
  `app/src` and `app/src-tauri/src` (`src/bin` excluded).
- Each file's extraction is cached by mtime and size. A cold build takes about
  2 s; a rebuild with no changes takes about 60 ms. The MCP server rebuilds
  before every call, so answers always match the working tree.
- Rust is read with a small lexer that blanks comments and strings, so a
  commented-out `#[tauri::command]` or one inside a string never counts.

## Limits

- Command names built at runtime (`invoke(\`x_${y}\`)`, `invoke(table[key])`)
  can't be linked; `audit` lists those call sites.
- Component instance exports are traced through `bind:this={x}` then `x.method()`
  (or `x?.method()`) in the same file. A component reference kept in an array
  (`bind:this={refs[i]}`) or passed to other code is not followed, so `unused`
  marks those exports as possibly reached that way.
- Names are resolved through imports, re-exports and dynamic `import()`, with
  shadowing respected. Values passed around and called later (callbacks, stored
  functions) count as a reference where they're passed, not where they're
  called.
- `unused` is a lead, not proof: string-keyed or reflective access isn't
  visible.

## Tests

```bash
cd tools/code-intel && npm test
```

The fixture test builds a small repository with one of each planted defect
(shadowing, barrel re-exports, markup calls, unknown and unregistered commands,
wrong argument names, a mistake through a wrapper, a commented-out command, a
dangling handler entry) and checks the tool finds each one. It also starts the
MCP server and calls it.
