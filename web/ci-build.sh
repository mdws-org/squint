#!/usr/bin/env bash
# Build the browser module the way CI does, for byte-identical results.
#
# Run it inside rust:1.101.0-bookworm at the digest in .github/workflows/web.yml,
# with the repository at /__w/squint/squint, which is where a GitHub Actions
# container job checks it out. Cargo's output depends on those paths, so the
# same image at the same paths is what makes a local build match CI's:
#
#   docker run --rm -v "$PWD:/__w/squint/squint" -w /__w/squint/squint \
#     rust@sha256:2c873f08f668851095c2df73442a1a3097ba696d5a3ad46b05b52b69cf6b2e19 \
#     web/ci-build.sh site/web/pkg
#
# It installs wasi-sdk 35 (checked against its release digest) and
# wasm-bindgen-cli at Cargo.lock's version, then runs web/build.sh.
set -euo pipefail

if [ "$(pwd)" != /__w/squint/squint ]; then
  echo "run from /__w/squint/squint (see the top of this file)" >&2
  exit 1
fi

sdk=/opt/wasi-sdk-35.0-x86_64-linux
if [ ! -x "$sdk/bin/clang" ]; then
  curl --fail --silent --show-error --location --output /tmp/wasi-sdk.tar.gz \
    https://github.com/WebAssembly/wasi-sdk/releases/download/wasi-sdk-35/wasi-sdk-35.0-x86_64-linux.tar.gz
  echo "92848e3c1e3ba924d88489232ab916af7e7ff143ae9dd5f0e437ee0ba4e88d72  /tmp/wasi-sdk.tar.gz" | sha256sum --check
  tar -xzf /tmp/wasi-sdk.tar.gz -C /opt
fi

version=$(sed -n '/^name = "wasm-bindgen"$/{n;s/^version = "\(.*\)"$/\1/p;}' web/Cargo.lock)
if [ "$(wasm-bindgen --version 2>/dev/null | awk '{print $2}')" != "$version" ]; then
  cargo install --locked wasm-bindgen-cli --version "$version"
fi

WASI_SDK=$sdk web/build.sh "${1:-site/web/pkg}"
