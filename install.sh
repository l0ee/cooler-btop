#!/usr/bin/env bash
set -euo pipefail

ROOT_DIR=$(CDPATH='' cd -- "$(dirname -- "$0")" && pwd)
DIST_DIR="$ROOT_DIR/dist"

if ! command -v cargo >/dev/null 2>&1; then
    printf '%s\n' 'cargo is not installed. Install the Rust toolchain first.' >&2
    exit 1
fi

mkdir -p "$DIST_DIR"
cargo build --manifest-path "$ROOT_DIR/Cargo.toml" --release --locked --bin cooler-btop

binary_path="$ROOT_DIR/target/release/cooler-btop"
if [ ! -x "$binary_path" ]; then
    printf 'Expected binary was not built: %s\n' "$binary_path" >&2
    exit 1
fi

install -Dm 0755 "$binary_path" "$DIST_DIR/cooler-btop"

printf '%s\n' \
    "Built native release binary in $DIST_DIR/cooler-btop." \
    "No package or daemon service was installed." \
    "To install for only your user, run:" \
    "  install -Dm 0755 $(printf '%q' "$DIST_DIR/cooler-btop") \"\$HOME/.local/bin/cooler-btop\""
