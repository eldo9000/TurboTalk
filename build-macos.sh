#!/usr/bin/env bash
# TurboTalk — macOS build. Thin wrapper over `npm run package`, which runs
# fetch-vad-model, gen-icons, preflight, fetch-onnxruntime, tauri build,
# verify-macos-bundle and rename-artifact. Output: build/TurboTalk-<version>-macos-arm64.dmg
set -euo pipefail
cd "$(dirname "$0")"
npm install
exec npm run package
