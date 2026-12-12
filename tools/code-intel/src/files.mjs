// Repository file listing and small text helpers shared by the indexers.

import fs from 'node:fs';
import path from 'node:path';
import { execFileSync } from 'node:child_process';

/** Tracked plus untracked-but-not-ignored files under the given pathspecs. */
export function listRepoFiles(root, pathspecs) {
  const out = execFileSync(
    'git',
    ['ls-files', '--cached', '--others', '--exclude-standard', '--', ...pathspecs],
    { cwd: root, encoding: 'utf8', maxBuffer: 64 * 1024 * 1024 },
  );
  const seen = new Set();
  const files = [];
  for (const line of out.split('\n')) {
    const f = line.trim();
    if (!f || seen.has(f)) continue;
    seen.add(f);
    // git lists deleted-but-tracked files until they are staged; skip them.
    if (!fs.existsSync(path.join(root, f))) continue;
    files.push(f);
  }
  return files.sort();
}

/** mtime + size fingerprint, used to reuse per-file results between builds. */
export function fingerprint(root, file) {
  try {
    const st = fs.statSync(path.join(root, file));
    return `${st.mtimeMs}:${st.size}`;
  } catch {
    return null;
  }
}

/** Maps character offsets to 1-based line numbers. */
export class LineIndex {
  constructor(text) {
    this.text = text;
    this.starts = [0];
    for (let i = 0; i < text.length; i++) if (text.charCodeAt(i) === 10) this.starts.push(i + 1);
  }

  line(offset) {
    let lo = 0;
    let hi = this.starts.length - 1;
    while (lo < hi) {
      const mid = (lo + hi + 1) >> 1;
      if (this.starts[mid] <= offset) lo = mid;
      else hi = mid - 1;
    }
    return lo + 1;
  }

  /** The trimmed source line, cut to `max` characters. */
  snippet(line, max = 140) {
    const start = this.starts[line - 1] ?? 0;
    const end = this.starts[line] ?? this.text.length;
    const s = this.text.slice(start, end).trim();
    return s.length > max ? `${s.slice(0, max - 1)}…` : s;
  }
}

export function isTestPath(file) {
  return /(^|\/)(__tests__|tests?|e2e)\//.test(file) || /\.(test|spec)\.[cm]?[jt]s$/.test(file);
}

export function snakeToCamel(name) {
  return name.replace(/_([a-z0-9])/g, (_, c) => c.toUpperCase());
}
