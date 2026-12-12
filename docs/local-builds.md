# Local Builds (Save GitHub Runner Costs)

Building locally instead of on GitHub runners saves money. Here's what you can
do on each machine.

## Windows Machine

Prerequisites:
- Node.js 22+
- Rust toolchain (`x86_64-pc-windows-msvc`)
- Git

### Dev Build (installer)

```powershell
git pull
npm ci
npm run package
```

Installer appears in `build/`. No GitHub runner minutes consumed.

For the full suite (Rust lint, frontend tests), run:
```powershell
cargo clippy --manifest-path src-tauri/Cargo.toml --all-targets
cargo fmt --manifest-path src-tauri/Cargo.toml --check
npm run typecheck
cargo test --manifest-path src-tauri/Cargo.toml
```

### Release Builds

Release builds still need GitHub (the signing certificate lives in GitHub
Secrets). Tag-push triggers on GitHub are cheap because releases are rare.

## Mac (Your Primary Machine)

```bash
npm run build-whisper   # once, or to change whisper.cpp version (scripts/build-whisper.sh)
npm run local-install   # build, sign, verify, install to /Applications
```

- The Whisper sidecars (`whisper-server`, `whisper-cli`) are static builds of
  official whisper.cpp (ggml + Metal embedded, no dylibs). `build-whisper`
  clones the tagged release, builds it, and refuses binaries that link anything
  outside `/usr/lib` and `/System/Library`. After rebuilding, regenerate
  `src-tauri/binaries/MANIFEST.sha256`
  (`shasum -a 256 ggml-silero-v5.1.2.bin whisper-*-aarch64-apple-darwin`).
- Builds are signed with the local "Developer ID Application" identity and the
  hardened runtime (`tauri.conf.json` → `bundle.macOS`), so macOS keeps the
  Microphone / Accessibility / Input Monitoring grants across reinstalls.
  Notarization is skipped unless `APPLE_ID`/`APPLE_PASSWORD`/`APPLE_TEAM_ID`
  are set; it is only needed to run the app on other Macs.
- `npm run tauri dev` runs as "Turbo Talk Dev" (`com.turbotalk.dictation2.dev`,
  data in `~/Library/Application Support/turbotalk-dev/`), separate from the
  installed app.

## What Still Needs GitHub

| Build type | Why it stays |
|------------|-------------|
| Release builds (tag push) | Signing keys are GitHub Secrets |
| ISO builds (LibreWin-OS) | Requires Linux Docker pipeline + 5+ GB downloads |
