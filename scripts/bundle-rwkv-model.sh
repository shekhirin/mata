#!/usr/bin/env bash
# scripts/bundle-rwkv-model.sh <model-name> <dest-dir>
#
# Copies an anki-rwkv export bundle (e.g. sm92, sm98) into <dest-dir>/<model-name> for
# shipping inside an app, verifying every copied file that manifest.json lists against
# its recorded byte count and SHA-256. Weights may ship in Mata builds (permission from
# the anki-rwkv author) but are never committed to this repository, so the source is an
# anki-rwkv checkout: ${MATA_RWKV_REFERENCE_DIR:-$HOME/projects/oss/anki-rwkv}.
#
# Used by the iOS and macOS app build phases; safe to re-run (destination is replaced).
set -euo pipefail

if [ $# -ne 2 ]; then
    echo "usage: $0 <model-name e.g. sm92> <dest-dir>" >&2
    exit 2
fi
model="$1"
dest_root="$2"

case "$model" in
    ""|*/*|.*) echo "bundle-rwkv-model: invalid model name: $model" >&2; exit 2 ;;
esac

reference="${MATA_RWKV_REFERENCE_DIR:-$HOME/projects/oss/anki-rwkv}"
src="$reference/qt/aqt/rwkv_inference/$model"
if [ ! -d "$src" ]; then
    echo "bundle-rwkv-model: model bundle not found: $src" >&2
    echo "  set MATA_RWKV_REFERENCE_DIR to an anki-rwkv checkout" >&2
    exit 1
fi
for required in manifest.json architecture.json; do
    if [ ! -f "$src/$required" ]; then
        echo "bundle-rwkv-model: $src is missing $required" >&2
        exit 1
    fi
done
if [ ! -f "$src/weights.f32.bin" ] && [ ! -f "$src/weights.int8.bin" ]; then
    echo "bundle-rwkv-model: $src has no weights.{f32,int8}.bin" >&2
    exit 1
fi

# Xcode build phases run with a minimal PATH; use absolute system tools.
JQ=/usr/bin/jq
SHASUM=/usr/bin/shasum
for tool in "$JQ" "$SHASUM"; do
    [ -x "$tool" ] || { echo "bundle-rwkv-model: missing $tool" >&2; exit 1; }
done

dest="$dest_root/$model"
staging="$dest_root/.$model.staging.$$"
trap 'rm -rf "$staging"' EXIT
rm -rf "$staging"
mkdir -p "$staging"

manifest="$src/manifest.json"
verified=0
for path in "$src"/*; do
    [ -f "$path" ] || continue
    name="$(basename "$path")"
    cp "$path" "$staging/$name"
    expected_sha="$("$JQ" -r --arg f "$name" '.files[$f].sha256 // empty' "$manifest")"
    expected_bytes="$("$JQ" -r --arg f "$name" '.files[$f].bytes // empty' "$manifest")"
    if [ -n "$expected_sha" ]; then
        actual_sha="$("$SHASUM" -a 256 "$staging/$name" | cut -d' ' -f1)"
        actual_bytes="$(wc -c < "$staging/$name" | tr -d ' ')"
        if [ "$actual_sha" != "$expected_sha" ] || [ "$actual_bytes" != "$expected_bytes" ]; then
            echo "bundle-rwkv-model: $model/$name does not match manifest.json" >&2
            echo "  expected $expected_bytes bytes sha256 $expected_sha" >&2
            echo "  actual   $actual_bytes bytes sha256 $actual_sha" >&2
            exit 1
        fi
        verified=$((verified + 1))
    fi
done
if [ "$verified" -eq 0 ]; then
    echo "bundle-rwkv-model: manifest.json in $src lists none of the bundle's files" >&2
    exit 1
fi

rm -rf "$dest"
mv "$staging" "$dest"
trap - EXIT
echo "bundle-rwkv-model: $model -> $dest ($verified files verified)"
