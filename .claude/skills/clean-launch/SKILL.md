---
name: clean-launch
version: 1.0.0
description: |
  Clean-launch a TurboTalk dev build. Kills any running instance, nukes
  stale caches (node_modules, Tauri gen/schemas, optionally Cargo target/),
  reinstalls deps, and starts the dev server. Use when artifacts feel stale
  or after major dependency / toolchain changes — not as a daily driver.
allowed-tools:
  - Bash
---

# TurboTalk Clean Launch

Kill any running instance, clean regenerable artifacts, reinstall, and start fresh.

## Working directory

All commands run from `../../TurboTalk/`.

## Steps

### 1. Kill any running TurboTalk processes

```bash
pkill -f "turbotalk" 2>/dev/null; pkill -f "tauri dev" 2>/dev/null; true
```

Wait 2 seconds for processes to die.

### 2. Decide: full clean or light clean?

**Light clean (default)** — fast, covers 99% of stale-cache problems:
- Delete `node_modules/`
- Delete `src-tauri/gen/schemas/`

**Full clean** — use only when the user explicitly says "full clean" or after a Rust dependency / toolchain change. Adds ~5–10 min cold Cargo rebuild:
- Everything in light clean, plus
- `cargo clean` in `src-tauri/` (nukes `target/`)

Default to **light clean** unless the user's message contains "full" or "cargo".

### 3. Light clean

```bash
rm -rf node_modules
rm -rf src-tauri/gen/schemas
```

### 4. Reinstall JS deps

```bash
npm install
```

Confirm `node_modules/.bin/tauri` exists before continuing.

### 5. (Full clean only) Nuke Cargo artifacts

```bash
cd src-tauri && cargo clean && cd ..
```

Warn the user this adds ~5–10 min to the build.

### 6. Launch dev server

```bash
node_modules/.bin/tauri dev > /tmp/turbotalk-dev.log 2>&1 &
echo "PID: $!"
```

### 7. Wait for ready signal

Poll `/tmp/turbotalk-dev.log` until one of:
- `Running /...turbotalk` — **success**, app window should be open
- `error[` — **compile error**, stop and show the last 40 lines of the log

```bash
until grep -q "Running /\|error\[" /tmp/turbotalk-dev.log 2>/dev/null; do sleep 3; done
tail -20 /tmp/turbotalk-dev.log
```

## Report

State:
- What was cleaned and what was skipped
- PID of the running process
- Whether it launched clean or hit a compile error
