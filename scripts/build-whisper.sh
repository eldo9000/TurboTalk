#!/usr/bin/env bash
# Builds self-contained whisper-server and whisper-cli sidecars (macOS arm64):
# static ggml, Metal shaders embedded, no dynamic backend loading. The results
# depend only on system frameworks, so the installed app works without Homebrew.
#
#   scripts/build-whisper.sh [tag]      # default tag below
#
# Output: src-tauri/binaries/whisper-{server,cli}-aarch64-apple-darwin.
# Run `npm run preflight -- --update-manifest` (or see preflight.mjs) afterwards
# if the manifest needs regenerating.
set -euo pipefail

TAG="${1:-v1.9.6}"
REPO_ROOT="$(cd "$(dirname "$0")/.." && pwd)"
OUT="$REPO_ROOT/src-tauri/binaries"
WORK="${WHISPER_BUILD_DIR:-${TMPDIR:-/tmp}/turbotalk-whisper-build}"
SRC="$WORK/whisper.cpp-$TAG"

mkdir -p "$WORK"
if [ ! -d "$SRC/.git" ]; then
  git clone --depth 1 --branch "$TAG" https://github.com/ggml-org/whisper.cpp.git "$SRC"
fi

cmake -S "$SRC" -B "$SRC/build" \
  -DCMAKE_BUILD_TYPE=Release \
  -DCMAKE_OSX_ARCHITECTURES=arm64 \
  -DCMAKE_OSX_DEPLOYMENT_TARGET=13.0 \
  -DBUILD_SHARED_LIBS=OFF \
  -DGGML_NATIVE=OFF \
  -DGGML_BACKEND_DL=OFF \
  -DGGML_METAL=ON \
  -DGGML_METAL_EMBED_LIBRARY=ON \
  -DGGML_BLAS=ON \
  -DGGML_BLAS_VENDOR=Apple \
  -DWHISPER_BUILD_SERVER=ON \
  -DWHISPER_BUILD_EXAMPLES=ON \
  -DWHISPER_BUILD_TESTS=OFF \
  -DWHISPER_SDL2=OFF \
  -DWHISPER_COREML=OFF
cmake --build "$SRC/build" --config Release -j --target whisper-server whisper-cli

for name in whisper-server whisper-cli; do
  bin="$SRC/build/bin/$name"
  # Only system libraries/frameworks may appear.
  if otool -L "$bin" | tail -n +2 | grep -v -E '^\s+(/usr/lib/|/System/Library/)'; then
    echo "[build-whisper] $name links a non-system library" >&2
    exit 1
  fi
  install -m 755 "$bin" "$OUT/$name-aarch64-apple-darwin"
done
echo "[build-whisper] installed whisper-server and whisper-cli ($TAG) into $OUT"
