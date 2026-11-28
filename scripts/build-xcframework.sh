#!/usr/bin/env bash
# Builds MataCoreFFI.xcframework (macOS arm64, iOS arm64, iOS Simulator arm64) and the
# UniFFI Swift bindings for apple/MataCoreFFI.
#
#   scripts/build-xcframework.sh            release build
#   scripts/build-xcframework.sh --profile fast
#
# Outputs (all ignored):
#   output/ffi/MataCoreFFI.xcframework
#   output/ffi/test-model/ (synthetic RWKV bundle the Swift tests schedule with)
#   apple/MataCoreFFI/Sources/MataCore/Generated/mata_ffi.swift
set -euo pipefail

root=$(cd "$(dirname "$0")/.." && pwd)
cd "$root"

profile=release
while [ $# -gt 0 ]; do
  case "$1" in
    --profile) shift; profile="${1:?--profile requires a value}" ;;
    -h|--help) sed -n '2,10p' "$0"; exit 0 ;;
    *) echo "build-xcframework: unknown option: $1" >&2; exit 2 ;;
  esac
  shift
done
profile_dir=$profile
[ "$profile" = dev ] && profile_dir=debug

# The Nix dev shell points DEVELOPER_DIR at its macOS-only SDK; iOS SDKs and xcodebuild
# come from the host Xcode.
xcode_dev=${MATA_XCODE_DEVELOPER_DIR:-/Applications/Xcode.app/Contents/Developer}
if [ ! -d "$xcode_dev" ]; then
  echo "build-xcframework: Xcode not found at $xcode_dev (set MATA_XCODE_DEVELOPER_DIR)" >&2
  exit 1
fi
xcrun() { DEVELOPER_DIR="$xcode_dev" /usr/bin/xcrun "$@"; }

targets=(aarch64-apple-darwin aarch64-apple-ios aarch64-apple-ios-sim)
sysroot=$(rustc --print sysroot)
missing=()
for t in "${targets[@]}"; do
  [ -d "$sysroot/lib/rustlib/$t" ] || missing+=("$t")
done
if [ ${#missing[@]} -gt 0 ]; then
  echo "build-xcframework: Rust toolchain lacks targets: ${missing[*]} (add them in flake.nix)" >&2
  exit 1
fi

export MACOSX_DEPLOYMENT_TARGET=${MACOSX_DEPLOYMENT_TARGET:-14.0}
export IPHONEOS_DEPLOYMENT_TARGET=${IPHONEOS_DEPLOYMENT_TARGET:-17.0}
export IPHONESIMULATOR_DEPLOYMENT_TARGET=$IPHONEOS_DEPLOYMENT_TARGET

# C dependencies (bundled SQLite, zstd) for iOS must be compiled by Xcode's clang (cc-rs adds
# the iOS -isysroot and min-version flags). Target-scoped variables leave host build
# scripts on the Nix toolchain.
xcode_clang=$(xcrun -f clang)
xcode_ar=$(xcrun -f ar)
export CC_aarch64_apple_ios="$xcode_clang" AR_aarch64_apple_ios="$xcode_ar"
export CC_aarch64_apple_ios_sim="$xcode_clang" AR_aarch64_apple_ios_sim="$xcode_ar"

out=output/ffi
rm -rf "$out"
mkdir -p "$out/include"

# cc-rs locates iOS SDKs by running `xcrun` from PATH; the Nix shell's `xcrun` only knows
# its macOS SDK, so iOS builds see a shim that forwards to Xcode's.
shim="$out/xcrun-shim"
mkdir -p "$shim"
printf '#!/bin/sh\nDEVELOPER_DIR="%s" exec /usr/bin/xcrun "$@"\n' "$xcode_dev" >"$shim/xcrun"
chmod +x "$shim/xcrun"

for t in "${targets[@]}"; do
  echo "==> cargo rustc mata-ffi ($t, $profile)"
  # Only the staticlib goes into the xcframework; skipping cdylib avoids linking
  # (and needing a linker) for iOS.
  path=$PATH
  case "$t" in *-ios*) path="$root/$shim:$PATH" ;; esac
  PATH="$path" cargo rustc --locked --offline -p mata-ffi --lib --crate-type staticlib \
    --profile "$profile" --target "$t"
done

echo "==> generating Swift bindings"
# Library mode reads UniFFI metadata from the host dylib.
cargo build --locked --offline -p mata-ffi --lib --profile "$profile"
dylib="target/$profile_dir/libmata_ffi.dylib"
cargo run --locked --offline -q -p mata-ffi --features bindgen --bin uniffi-bindgen --profile "$profile" -- \
  generate --library "$dylib" --language swift --out-dir "$out/bindings"

cp "$out/bindings/mata_ffiFFI.h" "$out/include/"
cp "$out/bindings/mata_ffiFFI.modulemap" "$out/include/module.modulemap"

echo "==> assembling MataCoreFFI.xcframework"
args=()
for t in "${targets[@]}"; do
  args+=(-library "target/$t/$profile_dir/libmata_ffi.a" -headers "$out/include")
done
DEVELOPER_DIR="$xcode_dev" /usr/bin/xcodebuild -create-xcframework "${args[@]}" \
  -output "$out/MataCoreFFI.xcframework" >/dev/null

generated=apple/MataCoreFFI/Sources/MataCore/Generated
mkdir -p "$generated"
cp "$out/bindings/mata_ffi.swift" "$generated/"

# Mata schedules only with a model; Swift tests load this small synthetic one (the same
# seed the Rust FFI tests use) instead of committing weights.
cargo run --locked --offline -q -p mata-scheduler --example write_synthetic_bundle --profile "$profile" -- \
  "$out/test-model"

echo "built $out/MataCoreFFI.xcframework"
