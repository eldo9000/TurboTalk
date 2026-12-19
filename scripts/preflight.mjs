#!/usr/bin/env node
// Preflight: fail fast if a sidecar/companion lib is missing before tauri bundles a broken installer.
// Host-OS-aware: each host builds for its own OS (cross-compile is out of scope for v1 beta).
// Wired via package.json "package" script (npm run package = preflight && tauri build && rename-artifact)
// to keep the diff minimal and leave tauri.conf.json untouched.
//
// Sidecars are produced/installed by TASK-27 (per-host whisper.cpp build).
// If a check fails on a host where TASK-27 has not been run, that's the expected error.

import { execFileSync } from 'node:child_process';
import { createHash } from 'node:crypto';
import { readFileSync, statSync } from 'node:fs';
import { resolve, dirname } from 'node:path';
import { fileURLToPath } from 'node:url';
import { assertNoCoreMLLinkage } from './lib/dylib-guard.mjs';

const repoRoot = resolve(dirname(fileURLToPath(import.meta.url)), '..');

// Per-host required asset list. Each entry is a repo-relative path under src-tauri/binaries/.
// Keep this list narrow: only files that, if missing, will produce a broken bundle.
let required;
switch (process.platform) {
  case 'darwin':
    required = [
      'src-tauri/binaries/whisper-cli-aarch64-apple-darwin',
      'src-tauri/binaries/whisper-server-aarch64-apple-darwin',
      // Static builds (scripts/build-whisper.sh): ggml + Metal are inside the
      // executables, so no dylibs ship alongside them.
      'src-tauri/binaries/ggml-silero-v5.1.2.bin',
    ];
    break;
  case 'win32':
    // Windows: upstream whisper-bin-x64 ships a shared build. Companion DLLs
    // sit alongside the .exe and are bundled via tauri.conf.json
    // bundle.windows.resources. Run `npm run fetch-sidecars` to populate.
    required = [
      'src-tauri/binaries/whisper-cli-x86_64-pc-windows-msvc.exe',
      'src-tauri/binaries/whisper-server-x86_64-pc-windows-msvc.exe',
      'src-tauri/binaries/whisper.dll',
      'src-tauri/binaries/ggml.dll',
      'src-tauri/binaries/ggml-base.dll',
      'src-tauri/binaries/ggml-cpu.dll',
      'src-tauri/binaries/onnxruntime.dll',
      'src-tauri/binaries/ggml-silero-v5.1.2.bin',
    ];
    break;
  case 'linux':
    // Linux: whisper.cpp built statically per TASK-27 ships a single binary.
    // If a future TASK-27 variant ships .so files alongside the binary, add them here.
    required = [
      'src-tauri/binaries/whisper-cli-x86_64-unknown-linux-gnu',
    ];
    break;
  default:
    console.error(`[preflight] unsupported host platform: ${process.platform}`);
    console.error('[preflight] supported hosts: darwin, win32, linux');
    process.exit(1);
}

let missingCount = 0;
for (const rel of required) {
  const abs = resolve(repoRoot, rel);
  let st;
  try {
    st = statSync(abs);
  } catch {
    console.error(`[preflight] missing required bundle asset: ${rel}`);
    console.error(`[preflight]   expected at: ${abs}`);
    console.error('[preflight]   run `npm run fetch-sidecars` on this host to populate it');
    missingCount += 1;
    continue;
  }
  // Placeholder files (a past build shipped 6-byte "dummy" libraries that the
  // manifest happily verified) are rejected by size, not just emptiness.
  if (!st.isFile() || st.size < 4096) {
    console.error(`[preflight] required bundle asset is empty, a placeholder or not a file: ${rel}`);
    console.error(`[preflight]   path: ${abs}`);
    console.error('[preflight]   re-run `npm run fetch-sidecars` to refresh it');
    missingCount += 1;
  }
}

if (missingCount > 0) {
  console.error(`[preflight] ${missingCount} required asset(s) missing for host ${process.platform}`);
  process.exit(1);
}

if (process.platform === 'darwin') {
  const server = resolve(repoRoot, 'src-tauri/binaries/whisper-server-aarch64-apple-darwin');
  for (const name of ['whisper-server', 'whisper-cli']) {
    const bin = resolve(repoRoot, `src-tauri/binaries/${name}-aarch64-apple-darwin`);
    const links = execFileSync('otool', ['-L', bin], { encoding: 'utf8' });
    // Only system libraries/frameworks may be linked: anything else would have
    // to be found at runtime (e.g. from Homebrew) and break on other machines.
    const nonSystem = links
      .split('\n')
      .slice(1)
      .map((line) => line.trim())
      .filter((line) => line && !line.startsWith('/usr/lib/') && !line.startsWith('/System/Library/'));
    if (nonSystem.length > 0) {
      console.error(`[preflight] ${name} is not self-contained; non-system links:`);
      for (const line of nonSystem) console.error(`[preflight]   ${line}`);
      console.error('[preflight]   run `npm run build-whisper` before packaging');
      process.exit(1);
    }
  }

  try {
    assertNoCoreMLLinkage(server, 'whisper-server');
  } catch (err) {
    console.error(err.message);
    console.error('[preflight]   run `npm run build-whisper` to rebuild the Metal-only sidecar');
    process.exit(1);
  }

}

if (['darwin', 'win32'].includes(process.platform)) {
  const vad = resolve(repoRoot, 'src-tauri/binaries/ggml-silero-v5.1.2.bin');
  const vadSize = statSync(vad).size;
  if (vadSize < 10_000) {
    console.error('[preflight] ggml-silero-v5.1.2.bin is missing or a placeholder');
    console.error('[preflight]   run `npm run fetch-vad-model`');
    process.exit(1);
  }
}

// Verify committed native binary hashes against MANIFEST.sha256 (macOS only).
if (process.platform === 'darwin') {
  const manifestPath = resolve(repoRoot, 'src-tauri/binaries/MANIFEST.sha256');
  const binariesDir = resolve(repoRoot, 'src-tauri/binaries');
  const manifest = readFileSync(manifestPath, 'utf8');
  let manifestOk = 0;
  let manifestErrors = 0;
  for (const line of manifest.split('\n')) {
    const trimmed = line.trim();
    if (!trimmed || trimmed.startsWith('#')) continue;
    const parts = trimmed.split(/\s+/);
    if (parts.length < 2) continue;
    const [expectedHash, ...nameParts] = parts;
    const fileName = nameParts.join(' ');
    const filePath = resolve(binariesDir, fileName);
    let st;
    try {
      st = statSync(filePath);
    } catch {
      console.error(`[preflight] manifest: missing file — ${fileName}`);
      manifestErrors += 1;
      continue;
    }
    if (!st.isFile()) {
      console.error(`[preflight] manifest: not a file — ${fileName}`);
      manifestErrors += 1;
      continue;
    }
    const actualHash = createHash('sha256').update(readFileSync(filePath)).digest('hex');
    if (actualHash !== expectedHash) {
      console.error(`[preflight] manifest: SHA-256 mismatch — ${fileName}`);
      console.error(`  expected: ${expectedHash}`);
      console.error(`  actual:   ${actualHash}`);
      manifestErrors += 1;
    } else {
      manifestOk += 1;
    }
  }
  if (manifestErrors > 0) {
    console.error(`[preflight] ${manifestErrors} manifest verification error(s)`);
    process.exit(1);
  }
  console.log(`[preflight] manifest: ${manifestOk} file(s) verified`);
}

console.log(`[preflight] all required bundle assets present for host ${process.platform}`);
