#!/usr/bin/env bash
# delocate resolves dependencies before applying exclusions.
set -euo pipefail
tmp=$(mktemp -d)
trap 'rm -rf "$tmp"' EXIT
python -m pip download --quiet --no-deps --only-binary=:all: --python-version 3.11 \
    --platform macosx_11_0_arm64 --dest "$tmp" 'fsspec-rs>=0.5.0,<0.6'
python -m zipfile -e "$tmp"/fsspec_rs-*.whl "$tmp"
DYLD_LIBRARY_PATH="$tmp/fsspec_rs/lib" delocate-wheel --require-archs "$1" --exclude libfsspec.dylib -w "$2" -v "$3"
