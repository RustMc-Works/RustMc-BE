#!/usr/bin/env bash
# Builds one ready-made package: dist/rustmc-nightly-<target>.tar.gz and its checksum.
# Used by .github/workflows/nightly.yml.  Targets: linux-x86_64, linux-aarch64, android-aarch64
set -euo pipefail
target="${1:?which target}"
profile="${PROFILE:-release}"
root="$(cd "$(dirname "$0")/.." && pwd)"
cd "$root"

# The installer prepares sources, libraries and fixes exactly as on a user's device.
git archive --format=tar.gz --prefix=src/ HEAD -o "${TMPDIR:-/tmp}/rustmc-src.tar.gz"
android=0
[ "$target" = android-aarch64 ] && android=1
RUSTMC_TARBALL_URL="file://${TMPDIR:-/tmp}/rustmc-src.tar.gz" RUSTMC_PREPARE_ONLY=1 \
    RUSTMC_FORCE_ANDROID_FIX="$android" bash install.sh --dir "$root/build"

cd build
extra=()
out=target
if [ "$android" = 1 ]; then
    ndk="${ANDROID_NDK_LATEST_HOME:-${ANDROID_NDK_HOME:?no Android NDK}}"
    tools="$ndk/toolchains/llvm/prebuilt/linux-x86_64/bin"
    export CARGO_TARGET_AARCH64_LINUX_ANDROID_LINKER="$tools/aarch64-linux-android24-clang"
    export CC_aarch64_linux_android="$tools/aarch64-linux-android24-clang"
    export CXX_aarch64_linux_android="$tools/aarch64-linux-android24-clang++"
    export AR_aarch64_linux_android="$tools/llvm-ar"
    extra=(--target aarch64-linux-android)
    out=target/aarch64-linux-android
fi
flag=()
folder=debug
if [ "$profile" = release ]; then
    flag=(--release)
    folder=release
fi
cargo build ${flag[@]+"${flag[@]}"} ${extra[@]+"${extra[@]}"}

stage="$(mktemp -d)"
cp "${CARGO_TARGET_DIR:-$out}/$folder/rustmc" "$stage/rustmc"
printf '#!/bin/sh\ncd "$(dirname "$0")" && exec ./rustmc "$@"\n' >"$stage/start.sh"
cp "$root/build/rm-libs/LICENSE" "$stage/LICENSE-rm-libs"
cp "$root/build/rm-libs/NOTICE" "$stage/NOTICE-rm-libs"
chmod +x "$stage/rustmc" "$stage/start.sh"
mkdir -p "$root/dist"
name="rustmc-nightly-$target.tar.gz"
tar -czf "$root/dist/$name" -C "$stage" .
(cd "$root/dist" && sha256sum "$name" >"$name.sha256")
rm -rf "$stage"
echo "built dist/$name"
