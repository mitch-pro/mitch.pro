#!/usr/bin/env bash
# Vendors @matrix-org/matrix-sdk-crypto-wasm into webserver/chat/vendor/ for
# the /chat/ client (docs/chat-client.md). The package is the Rust
# matrix-sdk-crypto compiled to WebAssembly; the chat client imports it as a
# plain ES module, so there is no build step on our side.
#
# The tarball is checked against the sha512 the npm registry publishes for
# that version before anything is unpacked. To upgrade, change VERSION and
# INTEGRITY (from `npm view @matrix-org/matrix-sdk-crypto-wasm@X dist.integrity`),
# run this, update the import path in webserver/chat/js/crypto.js and delete the
# old directory.
set -euo pipefail

VERSION="19.0.1"
INTEGRITY="sha512-8KtzFk8xGxUGVVCAK4FWB1poOQoKLzy2Z98iudD7cbaciZ6UIkxivYgMA4/f2z3L0nVSAPiWaBp4mwWv2BBocQ=="
URL="https://registry.npmjs.org/@matrix-org/matrix-sdk-crypto-wasm/-/matrix-sdk-crypto-wasm-${VERSION}.tgz"

ROOT="$(cd "$(dirname "$0")/.." && pwd)"
DEST="$ROOT/webserver/chat/vendor/matrix-sdk-crypto-wasm-$VERSION"
WORK="$(mktemp -d)"
trap 'rm -rf "$WORK"' EXIT

curl -fsSL "$URL" -o "$WORK/pkg.tgz"
GOT="sha512-$(openssl dgst -sha512 -binary "$WORK/pkg.tgz" | base64 | tr -d '\n')"
if [ "$GOT" != "$INTEGRITY" ]; then
  echo "integrity mismatch: got $GOT" >&2
  exit 1
fi

mkdir -p "$WORK/x"
tar -xzf "$WORK/pkg.tgz" -C "$WORK/x"
rm -rf "$DEST"
mkdir -p "$DEST/pkg"
cp "$WORK/x/package/LICENSE" "$DEST/"
# Renamed to .js: the static server only sends a JavaScript type for .js files.
cp "$WORK/x/package/index.mjs" "$DEST/index.js"
cp "$WORK/x/package/pkg/matrix_sdk_crypto_wasm_bg.js" "$WORK/x/package/pkg/matrix_sdk_crypto_wasm_bg.wasm" "$DEST/pkg/"
# The static server sends a precompressed copy to browsers that accept gzip.
gzip -9 -k -n "$DEST/pkg/matrix_sdk_crypto_wasm_bg.wasm"
gzip -9 -k -n "$DEST/pkg/matrix_sdk_crypto_wasm_bg.js"
echo "Vendored matrix-sdk-crypto-wasm $VERSION into $DEST"
