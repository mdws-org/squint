#!/usr/bin/env bash
# Build the browser module into site/web/pkg: squint-core for
# wasm32-unknown-unknown through wasm-bindgen.
#
# Needs WASI_SDK (the wasi-sdk 35 directory), the Rust toolchain in
# rust-toolchain.toml with the wasm32-unknown-unknown target, and wasm-bindgen
# at the version in Cargo.lock on PATH. .github/workflows/web.yml installs all
# three.
#
# mozjpeg's C code is compiled by wasi-sdk's clang against wasi-libc, and
# wasi-libc's libc.a is linked for its malloc and string functions. Every
# build path is remapped, so the module is the same bytes wherever it is built.
set -euo pipefail

: "${WASI_SDK:?set WASI_SDK to the wasi-sdk directory}"
web=$(cd "$(dirname "$0")" && pwd)
root=$(dirname "$web")
cargo_home=${CARGO_HOME:-$HOME/.cargo}
target_dir=${CARGO_TARGET_DIR:-$web/target}
sysroot=$WASI_SDK/share/wasi-sysroot

want=$(sed -n '/^name = "wasm-bindgen"$/{n;s/^version = "\(.*\)"$/\1/p;}' "$web/Cargo.lock")
have=$(wasm-bindgen --version | awk '{print $2}')
if [ "$want" != "$have" ]; then
  echo "wasm-bindgen is $have; Cargo.lock has $want" >&2
  exit 1
fi

maps=()
for pair in "$root=/squint" "$cargo_home=/cargo" "$target_dir=/target" "$WASI_SDK=/wasi-sdk"; do
  maps+=("$pair")
done
cmaps=$(printf -- '-ffile-prefix-map=%s ' "${maps[@]}")
rmaps=$(printf -- '--remap-path-prefix=%s ' "${maps[@]}")

export CC_wasm32_unknown_unknown="$WASI_SDK/bin/clang"
export AR_wasm32_unknown_unknown="$WASI_SDK/bin/llvm-ar"
export CFLAGS_wasm32_unknown_unknown="--target=wasm32-wasip1 --sysroot=$sysroot $cmaps"
export CARGO_TARGET_WASM32_UNKNOWN_UNKNOWN_RUSTFLAGS="-C link-arg=-L$sysroot/lib/wasm32-wasip1 -C link-arg=-lc $rmaps"
export CARGO_TARGET_DIR="$target_dir"
# mozjpeg-sys writes a build time into libjpeg's version string, from this
# when it is set and from the clock when it is not.
export SOURCE_DATE_EPOCH=0
# whereat (through zenpixels) writes the first of these it finds into its error
# links, and falls back to the crate version. CI sets GITHUB_SHA to a commit
# that differs on every run.
unset GIT_COMMIT GITHUB_SHA CI_COMMIT_SHA

(cd "$web" && cargo build --locked --release --target wasm32-unknown-unknown)

out=${1:-$root/site/web/pkg}
rm -rf "$out"
wasm-bindgen --target web --no-typescript --out-dir "$out" "$target_dir/wasm32-unknown-unknown/release/squint_web.wasm"
(cd "$out" && sha256sum squint_web_bg.wasm squint_web.js)
