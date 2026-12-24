#!/usr/bin/env bash
# Build bash.wasm, the shell that child kind "bash" runs.
#
#   QUICKJS_SOURCE  quickjs-ng/quickjs checkout at the pinned commit
#   WASI_SDK_PATH   unpacked wasi-sdk 34
#   OUTPUT          new directory for bash.wasm, BUILD-RECEIPT.txt and LICENSES.txt
#
# Needs node, npm and a native C compiler with cmake. npm packages come from
# package-lock.json, so every input is pinned.
set -euo pipefail
: "${QUICKJS_SOURCE:?}" "${WASI_SDK_PATH:?}" "${OUTPUT:?}"
port=$(cd "$(dirname "$0")" && pwd)
pinned=d7215b0ad3fc2c562e8317fd9bca058fd4863804

[[ $(git -C "$QUICKJS_SOURCE" rev-parse HEAD) == "$pinned" ]] ||
  { echo "QuickJS source is not commit $pinned" >&2; exit 1; }
git -C "$QUICKJS_SOURCE" diff --quiet HEAD ||
  { echo "QuickJS source has local changes" >&2; exit 1; }
[[ ! -e $OUTPUT ]] || { echo "$OUTPUT already exists" >&2; exit 1; }
mkdir -p "$OUTPUT"
work=$(mktemp -d)
trap 'rm -rf "$work"' EXIT

cp -r "$port/package.json" "$port/package-lock.json" "$port/src" "$work"
(cd "$work" && npm ci --no-audit --no-fund --ignore-scripts)
node "$work/src/patch-just-bash.mjs" "$work/node_modules/just-bash/dist/bundle/browser.js"
"$work/node_modules/.bin/esbuild" "$work/src/main.js" --bundle --minify --format=esm \
  --target=es2023 --external:host --external:qjs:std --external:qjs:os \
  --alias:node:zlib="$work/src/zlib.js" --outfile="$work/bundle.js"

cmake -S "$QUICKJS_SOURCE" -B "$work/qjsc" -DCMAKE_BUILD_TYPE=Release >/dev/null
cmake --build "$work/qjsc" --target qjsc -j2 >/dev/null
"$work/qjsc/qjsc" -m -s -s -n bash -N shell_bundle -M host,host -o "$work/bundle.c" "$work/bundle.js"

q=$QUICKJS_SOURCE
"$WASI_SDK_PATH/bin/clang" --target=wasm32-wasip1 -O2 -DNDEBUG -D_GNU_SOURCE \
  -D_WASI_EMULATED_PROCESS_CLOCKS -D_WASI_EMULATED_SIGNAL -DQUICKJS_NG_BUILD \
  -ffile-prefix-map="$work"=. -ffile-prefix-map="$q"=quickjs -w -I "$q" \
  "$port/src/main.c" "$work/bundle.c" \
  "$q/quickjs.c" "$q/quickjs-libc.c" "$q/libregexp.c" "$q/libunicode.c" "$q/dtoa.c" \
  -lwasi-emulated-process-clocks -lwasi-emulated-signal \
  -Wl,-z,stack-size=8388608 -Wl,--stack-first -Wl,--strip-all -o "$OUTPUT/bash.wasm"

{
  echo "quickjs_commit=$pinned"
  echo "wasi_sdk=$(head -1 "$WASI_SDK_PATH/VERSION")"
  echo "package_lock_sha256=$(sha256sum "$port/package-lock.json" | cut -d' ' -f1)"
  (cd "$OUTPUT" && sha256sum bash.wasm)
} > "$OUTPUT/BUILD-RECEIPT.txt"
node "$work/src/licenses.mjs" "$work" "$QUICKJS_SOURCE" > "$OUTPUT/LICENSES.txt"
cat "$OUTPUT/BUILD-RECEIPT.txt"

# The program accepts only the module whose digest is recorded here.
built=$(sha256sum "$OUTPUT/bash.wasm" | cut -d' ' -f1)
if [[ $built != "$(cat "$port/bash.wasm.sha256")" ]]; then
  echo "bash.wasm.sha256 names another module; after a change to the port, record $built there" >&2
  exit 1
fi
