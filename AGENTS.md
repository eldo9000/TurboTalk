## Skills

All skills live in `../Business-OS/skills/<name>/SKILL.md`. Before any task, scan this directory for available skills. Key ones:

- **`/clean-launch`** — Kill stale caches, reinstall deps, start dev server fresh.
- **`/cp`** — Collect, commit, push.

To load a skill: `Read` its SKILL.md and follow instructions.

## Code intelligence

- **codebase-memory** (global MCP): graph of the whole repo, Rust included. `search_graph` / `trace_path` /
  `get_code_snippet` for "who calls this" in Rust. Project name is the repo path; it auto-refreshes.
- **code-intel** (`tools/code-intel/`, MCP `turbotalk-code-intel` in `.mcp.json`): Svelte markup references and the
  frontend <-> Rust Tauri command boundary. Run `node tools/code-intel/src/cli.mjs audit` after adding, renaming or
  removing a Tauri command or changing its parameters; `layers` checks the layer rules in `code-intel.json`
  (not a gate: it has known violations). Copied from Flicker's `tools/code-intel`; Flicker's copy is upstream.

## Context

TurboTalk is a personal-use voice dictation utility for macOS (not a public product). Push-to-talk → record mic → local Whisper transcription → optional LLM cleanup → paste. Standalone, no product-ecosystem dependencies. Tier 1 operating model — `SESSION-STATUS.md` and `TRUTH.md` only. Don't add heavy ceremony.

## Build & Run

```bash
npm install
npm run tauri dev      # via scripts/tauri.mjs, which merges src-tauri/tauri.dev.conf.json (dev identity)
npm run typecheck      # tsc + svelte-check
npm run package        # produces build/TurboTalk-<version>-macos-arm64.dmg
npm run local-install  # package:app + install:app (app into /Applications)
```

Dev and release are separate identities so they never share config or TCC grants: dev (`tauri dev`) is
`com.turbotalk.dictation2.dev` with data in `~/Library/Application Support/turbotalk-dev`; release is
`com.turbotalk.dictation2` with data in `~/Library/Application Support/turbotalk`.

## Platform API Discipline

TurboTalk touches platform boundaries on every hotkey, audio callback, clipboard op, paste injection, and subprocess spawn. The single largest source of "works but wrong" bugs is agents reaching for shell commands instead of native APIs.

**Three triggers — when you see yourself doing any of these, stop and read the platform overview doc first:**

- **`Command::new("...")` for a platform capability** — spawning `afplay`, `osascript`, `powershell` instead of using the native API.
- **`thread::sleep` in a polling loop** — the correct idiom is an event source, condvar, run-loop callback, or dispatch queue.
- **Touching a platform subsystem** — CoreAudio, CGEventTap, IOHIDManager, NSPasteboard, NSRunningApplication, NSSound, WH_KEYBOARD_LL, Win32 message loops.

**Gate:** before writing code that hits any of these, read the platform's overview doc (Apple Event Handling Guide, MS Keyboard Input Overview, etc.) and name the documented-correct idiom first. If you can't name it, you haven't read enough.

**Known idiom map** (add as you learn):

| Capability | Wrong (shell/poll) | Correct (native API) |
|---|---|---|
| Play a sound | `Command::new("afplay")` / `powershell` | `NSSound::play()` / `PlaySoundW` |
| Activate an app | `Command::new("osascript")` | `NSRunningApplication::activateWithOptions:` |
| Global hotkey (macOS) | — | `CGEventTap` (Accessibility) or `IOHIDManager` (Input Monitoring) |
| Global hotkey (Windows) | `GetAsyncKeyState` polling | `WH_KEYBOARD_LL` + message loop on dedicated thread |
| Clipboard read/write | `arboard` (no changeCount) | `NSPasteboard` with `changeCount` guard |
| Clipboard (Windows) | unconditional restore | `GetClipboardSequenceNumber` guard |
| Wait for a condition | `thread::sleep` poll loop | `Condvar`, `dispatch_async`, run-loop source |
| Audio capture idle | callback runs forever, gate inside | `Stream::pause()` / `Stream::play()` |
| Audio callback buffer | `Mutex<Vec<f32>>` | lock-free SPSC ring (`rtrb`) |
| Tap disabled (macOS) | poll `CGEventTapIsEnabled` every 8s | handle `TapDisabledByTimeout` event in callback |

## Key Modules

See `docs/ARCHITECTURE.md`. Core: `audio.rs` (cpal mic, 45s idle-close, 600 s capture cap), `recorder.rs` (6-state dictation lifecycle), `transcribe.rs` (static whisper.cpp sidecar or Parakeet; no pre-roll — leading words rely on fast stream start + the yellow "connecting" overlay tile), `hotkey/` (CGEventTap listener + dictation lifecycle), `cleanup.rs` (deterministic text cleanup, no LLM; ollama is gone), `paste/` (three tiers: Accessibility injection, then NSPasteboard + synthetic Cmd+V, then clipboard-only).

**Known exception to the no-osascript rule:** `paste/synthetic_keys.rs` sends Cmd+V via `osascript` (System Events) by default. A native `CGEventPost` path exists behind `Config.native_paste_keystroke` (default off, experimental; falls back to osascript on any error). The earlier CGEvent attempt crashed with EXC_BREAKPOINT on macOS 26 ad-hoc builds, most likely from TIS keyboard-layout calls off the main thread; the native path resolves the layout on the main thread. Flip the default and delete the osascript path only after a hands-on test in the Developer ID signed build (TASK-90 B3/G2); until then do not add other osascript uses.

## Habits

- **Name the proof before calling work done.** "It compiles" isn't proof. "I held F1, said 'hello world', and it appeared in the focused window" is.
- **Update `SESSION-STATUS.md`** after meaningful work. **Update `TRUTH.md`** when "what works end-to-end" changes.
- **When a failure isn't obvious, classify it before fixing.**
