# TASK-90 — Audit sweep (2026-12-12)

Goal: fix what the 2026-12-12 audit found, then ship TurboTalk as a properly signed, installed app instead of running
`tauri dev`. Work happens on branch `audit-fixes`. Each item is checked off with a one-line note on what was done and
how it was proved. "Needs Elliott" marks steps only the owner can do (TCC grants, hands-on dictation tests).

Legend: `[ ]` open · `[x]` done · `[~]` decided not to do (reason given)

## A. Packaging & config

- [ ] A1 Single instance on macOS: add `tauri-plugin-single-instance`; fix the false PID-file comment in `main.rs:5-6`.
- [ ] A2 Separate dev identity: dev builds get their own bundle id (e.g. `com.turbotalk.dictation2.dev`) via a dev
      config overlay, so dev and installed app never share config/TCC. Read the id from config in `permissions.rs:632`
      instead of hardcoding it.
- [ ] A3 Capabilities: add `core:window:allow-hide` and `core:app:allow-version` to `capabilities/main.json`; delete
      `splash.json` and `status.json`. Consider removing destructive commands from the overlay window's reach.
- [ ] A4 Updater: either remove plugin/capability/endpoint/npm dep, or wire `UpdateManager`. Default: remove (personal,
      locally installed app).
- [ ] A5 Unused npm deps `@tauri-apps/plugin-autostart`, `-process` (verify Rust-side use before removing the crates).
- [ ] A6 Clean-clone build: untrack `src-tauri/binaries/media-toggle-*` (dead, `media_toggle.c` is compiled via
      `build.rs`), fix `.gitignore` reference to nonexistent `fetch-binaries`, fix `docs/local-builds.md` `npm test`
      reference, make `build-macos.sh` run preflight + verify (or delete it in favour of npm scripts).
- [ ] A7 Untrack the six `.DS_Store` files.
- [ ] A8 `cargo update` to clear the 29 `cargo audit` advisories (stale lockfile); re-run `cargo audit`.
- [ ] A9 Dev port 19131 hard-coded in three places (`vite.config.js`, `tauri.conf.json`, `scripts/dev-server.mjs`) —
      single source if cheap.

## B. Signing & Whisper sidecar (blocks the installed app)

- [ ] B1 Whisper libs: `libggml-metal.so`, `libggml-blas.so`, `libonnxruntime.dylib` in `src-tauri/binaries/` are
      6-byte `dummy` placeholders; `libggml.0.dylib` hard-codes `/opt/homebrew/Cellar/ggml/0.15.3/libexec` as its
      backend dir; no CPU backend bundled. Build whisper.cpp self-contained (static ggml, Metal embedded) or otherwise
      make whisper-server work without Homebrew. Remove dummies, update `tauri.macos.conf.json` resources, regenerate
      `MANIFEST.sha256`.
- [ ] B2 Preflight rejects placeholder-sized libs; `verify-macos-bundle.mjs` runs the bundled `whisper-server --help`
      (or equivalent) from inside the `.app` and checks it finds a backend.
- [ ] B3 Sign with the existing "Developer ID Application" identity, `hardenedRuntime: true`.
- [ ] B4 Trim entitlements: drop `allow-jit`, `allow-unsigned-executable-memory`; drop `disable-library-validation`
      once all bundled code is signed by the same team. Keep `audio-input`, `apple-events`.
- [ ] B5 Needs Elliott: install signed build, grant Mic/Accessibility/Input Monitoring once, confirm they survive a
      reinstall.

## C. Paste / settings / platform (Rust)

- [ ] C1 HIGH `paste/ax_inject.rs:72-84`: AXValue fallback replaces the whole field. Remove it (fall through to the
      clipboard tier).
- [ ] C2 HIGH `paste/mod.rs:144-147`: clipboard restored after fixed 200 ms; slow apps paste the old clipboard. Longer
      / smarter restore; mark transcript pasteboard item `org.nspasteboard.TransientType` (+ ConcealedType optional).
- [ ] C3 HIGH `lib.rs:1478-1484`: config saved unconditionally at startup even when parsing failed → user config
      replaced by defaults. Skip save (back up the bad file) on parse error.
- [ ] C4 `settings.rs:465` (+ history): atomic writes (temp file + rename), restrictive permissions.
- [ ] C5 `paste/mod.rs:53` `dispatch_native` `rx.recv()` with no timeout → use `recv_timeout`.
- [ ] C6 Panics: `diagnostic_log.rs:268` byte-slices at 2000 (char boundary); `paste/clipboard.rs:126`
      `CString::new(..).expect` on NUL; `Mutex::lock().unwrap()` at `lib.rs:255,275`, `tray.rs:189`.
- [ ] C7 `hotkey.rs:2504` event-tap callback blocking `send` on bounded(64) → `try_send`; tap as `ListenOnly` if it
      never modifies events (verify — suppression of the hotkey may require Default).
- [ ] C8 Transcript logging: `startup_logging.rs:79` / `diagnostic_log.rs:58` write every dictation in plaintext in
      debug builds (14 days). Make it opt-in (setting, default off) regardless of build type; delete existing logs is
      Elliott's call (not done automatically).
- [ ] C9 `emergency.log` unbounded (22 MB) + world-readable `/tmp/turbotalk-emergency.log` mirror: cap/rotate, drop
      the `/tmp` mirror, files 0600.
- [ ] C10 Telegram feature: strip URL from reqwest errors (`without_url()`) so the token can't reach logs/UI.
- [ ] C11 `lib.rs:362-395` `delete_backend_model`: allow-list `variant`, reject `canon == canon_base`.
- [ ] C12 Panic hook (`main.rs:35`) also writes to the emergency/diag log; `process::exit` in `permissions.rs:594`
      skips whisper-server shutdown — route through the normal exit.
- [ ] C13 Focus capture is dead on macOS (`legacy.rs:115`, `focus_capture.rs:196,204` return None off main thread;
      snapshot taken at paste time). Either fix (snapshot at key-down on main thread) or remove the feature and the
      per-paste osascript activate.
- [ ] C14 Two command registries (`collect_commands!` vs `generate_handler!`) → use the specta builder's
      `invoke_handler` only.

## D. Audio / transcription pipeline (Rust)

- [ ] D1 HIGH `transcribe.rs:1571-1578`: failed segment → `""`, silent hole in paste. Track failures; on any, fall back
      to re-transcribing the full capture (or surface an error).
- [ ] D2 HIGH `audio.rs:597-616,809-823,968`: pre-roll never cleared on stop/pause → tail of previous dictation
      prepended to the next. Clear on stop (and decide whether pre-roll is meaningful with a paused stream).
- [ ] D3 HIGH cancel during Transcribing: `abort_active()` kills server, in-flight job rebuilds it; `worker_for` holds
      `WORKER` mutex during 5-10 s build; `abort_active` called under recorder state lock. Cancel token, no build under
      lock, no abort under state lock.
- [ ] D4 `cleanup.rs:120-143`: byte offsets from `to_lowercase()` applied to original → panic on e.g. 'İ'. Match
      case-insensitively on the original string. Add a test.
- [ ] D5 Whisper: vocabulary prompt not applied to segments (`transcribe.rs:1547` unboosted); `join_segments` strips
      every trailing "." (`:1674`).
- [ ] D6 `audio.rs:905-916` backpressure drops not covered: if `backpressure_drops > 0`, force batch path.
- [ ] D7 `kill_orphans` (`transcribe.rs:1286-1294`) matches symlink path, child spawned from canonical path → pidfile
      or canonical match; consider parent-death detection since `setsid` detaches.
- [ ] D8 Max recording duration auto-stop; `reqwest` connect/read timeouts on model downloads (`lib.rs:627,919`);
      stale `cancel_download` entry cancels next download.
- [ ] D9 (plausible) cancel during FinalizingAudio races start/stop (`recorder.rs:141-145`): capture-level mutex across
      start/stop.
- [ ] D10 `audio.rs:1060` NoStream early return leaks feeder → later hang. Tear down before returning. Watchdog race
      (`audio.rs:832` vs `461-466`).
- [ ] D11 Fixed temp paths `turbotalk-bytes-fallback.wav` (`transcribe.rs:577`), `whisper-server-stderr.log` → unique
      tempfiles. Port bind-then-drop race / readiness poll stops checking `try_wait` after 500 ms.
- [ ] D12 Failing tests: `transcribe::tests::detect_garbage_alternating_bigram_passes`,
      `detect_garbage_war_stutter_caught_by_bigram`.
- [ ] D13 Dead: `ollama.rs` + its registered commands (LLM cleanup is gone), `TranscriptionWorker` alias, unused `bin`
      field, stale whisper-cli comments. Retry logic triplicated in `run_raw*` (dedupe if low-risk).

## E. Frontend

- [ ] E1 `Overlay.svelte:261` async `onMount` → cleanup never runs (~17 listeners leak). Use App.svelte's pattern.
- [ ] E2 `Onboarding.svelte:112` polling race after unmount.
- [ ] E3 Escape-hide should respect open modals (after A3 grants hide).
- [ ] E4 Dead: `PROMPT_PRESETS`, `DEFAULT_CLASSIFIER_PROMPT`, unneeded `export`s in `lib/prompts.ts`; unused
      `altModelVariant` import in `ModelsTab.svelte`; `refreshOllamaSetup` + ollama state in `App.svelte:279-283`;
      duplicate zoom application (`$effect` at 441 vs `applyZoomAndSave`).
- [ ] E5 Add `svelte-check` to `typecheck` and fix what it finds.

## F. Structure & docs

- [ ] F1 AGENTS.md: fix Key Modules (`paste/` three tiers, not arboard+osascript); reconcile the osascript rule with
      `focus_capture.rs:91` / `synthetic_keys.rs:9` (fix code or document the exception).
- [ ] F2 Stale comments: `paste/clipboard.rs:1-14`, `diagnostics.rs:326`, `legacy.rs:6-41`, `hotkey.rs:849`,
      `settings.rs:424`, `lib.rs:1616-1618`, `submit_bug_report` "webhook", `arm_hold_cancel_if_busy`,
      `audio_finalizer.rs:11`.
- [ ] F3 Dead platform code: non-native clipboard snapshot path, `frontmost_bundle_id`/`frontmost_app_name`,
      `paste/keyboard_layout.rs`, `clear_force_onboarding` ≡ `set_setup_complete`.
- [ ] F4 (later, own task) Split `hotkey.rs` (2,959 lines): lifecycle state machine / platform input / side effects;
      scoped guard for the 16 `media_control::resume()` sites. Layer check currently reports 12 violations.
- [ ] F5 Clippy warnings (12).

## G. Finish

- [ ] G1 `cargo test`, `cargo clippy`, `npm run typecheck`, `code-intel audit` + `layers` all green/understood.
- [ ] G2 `npm run local-install` produces a signed app in /Applications.
- [ ] G3 Needs Elliott: hands-on proof — hold hotkey, dictate into an editor, cancel mid-transcription, long dictation,
      dictate into a field with existing text (C1), paste into a slow app (C2).
- [ ] G4 Update SESSION-STATUS.md / TRUTH.md.

## Log

- 2026-12-12: audit done; task file written.
