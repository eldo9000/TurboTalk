#!/usr/bin/env node
// Minimal MCP server over stdio (newline-delimited JSON-RPC 2.0), no
// dependencies. Keeps one index in memory and refreshes it incrementally
// before each tool call, so answers track the working tree.

import readline from 'node:readline';
import { resolveRoot } from './config.mjs';
import { TOOLS } from './tools.mjs';
import { openWorkspace, runTool } from './workspace.mjs';

// The repository of the session's working directory when it holds a Tauri app
// (TurboTalk), else CODE_INTEL_ROOT / this tool's repo.
// Copied from Flicker's tools/code-intel on 2026-12-12; Flicker's copy is upstream.
const ROOT = resolveRoot();
const SERVER = { name: 'turbotalk-code-intel', version: '0.1.0' };
const INSTRUCTIONS = [
  'Code intelligence for Tauri + Svelte repositories (Flicker, TurboTalk, LibreWin-OS): the Svelte/TypeScript frontend and the frontend <-> Rust Tauri command boundary.',
  'Use code_intel_refs for "who uses this function/component" (it includes Svelte markup handlers and <Component> tags),',
  'code_intel_command for one command end to end, code_intel_command_audit to check the whole boundary,',
  'code_intel_file_deps for imports/importers, code_intel_unused_exports for dead-export leads and code_intel_layers for architecture layer rules.',
  'Repositories with several apps (LibreWin-OS) take an optional app argument.',
  'Rust-internal call graphs are not covered here; use codebase-memory (trace_path) for those.',
].join(' ');

let cis = null;
const workspace = () => (cis ??= openWorkspace(ROOT));

const send = (msg) => process.stdout.write(`${JSON.stringify(msg)}\n`);
const reply = (id, result) => send({ jsonrpc: '2.0', id, result });
const fail = (id, code, message) => send({ jsonrpc: '2.0', id, error: { code, message } });

function handle(msg) {
  const { id, method, params } = msg;
  const isRequest = id !== undefined && id !== null;
  switch (method) {
    case 'initialize':
      return reply(id, {
        protocolVersion: params?.protocolVersion ?? '2025-06-18',
        capabilities: { tools: { listChanged: false } },
        serverInfo: SERVER,
        instructions: INSTRUCTIONS,
      });
    case 'ping':
      return reply(id, {});
    case 'tools/list':
      return reply(id, { tools: TOOLS.map(({ name, description, inputSchema }) => ({ name, description, inputSchema })) });
    case 'tools/call': {
      const tool = TOOLS.find((t) => t.name === params?.name);
      if (!tool) return reply(id, { content: [{ type: 'text', text: `unknown tool: ${params?.name}` }], isError: true });
      try {
        const text = runTool(workspace(), tool, params.arguments ?? {});
        return reply(id, { content: [{ type: 'text', text }] });
      } catch (e) {
        return reply(id, { content: [{ type: 'text', text: `code-intel error: ${e?.stack ?? e}` }], isError: true });
      }
    }
    default:
      if (isRequest && !method?.startsWith('notifications/')) return fail(id, -32601, `method not found: ${method}`);
      return undefined;
  }
}

const rl = readline.createInterface({ input: process.stdin });
rl.on('line', (line) => {
  if (!line.trim()) return;
  let msg;
  try {
    msg = JSON.parse(line);
  } catch {
    return fail(null, -32700, 'parse error');
  }
  for (const m of Array.isArray(msg) ? msg : [msg]) handle(m);
});
rl.on('close', () => process.exit(0));
