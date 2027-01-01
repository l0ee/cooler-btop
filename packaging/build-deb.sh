#!/usr/bin/env bash
set -euo pipefail

# Build a Debian (.deb) package from an already-compiled cooler-btop binary.
# Usage: packaging/build-deb.sh [BINARY_PATH] [OUTPUT_DIR] [DEB_ARCH]

ROOT_DIR=$(CDPATH='' cd -- "$(dirname -- "$0")/.." && pwd)
BINARY_PATH="${1:-$ROOT_DIR/target/release/cooler-btop}"
OUTPUT_DIR="${2:-$ROOT_DIR/dist}"

if [ ! -x "$BINARY_PATH" ]; then
    printf 'Executable binary not found: %s\n' "$BINARY_PATH" >&2
    exit 1
fi

if ! command -v dpkg-deb >/dev/null 2>&1; then
    printf '%s\n' 'dpkg-deb is not installed; install dpkg to build .deb packages.' >&2
    exit 1
fi

VERSION=$(sed -n 's/^[[:space:]]*version[[:space:]]*=[[:space:]]*"\([^"[:space:]]*\)".*/\1/p' "$ROOT_DIR/Cargo.toml" | sed -n '1p')
if [ -z "$VERSION" ]; then
    printf '%s\n' 'Could not determine version from Cargo.toml' >&2
    exit 1
fi

if [ -n "${3:-}" ]; then
    DEB_ARCH="$3"
else
    case "$(uname -m)" in
        x86_64) DEB_ARCH="amd64" ;;
        aarch64) DEB_ARCH="arm64" ;;
        armv7l) DEB_ARCH="armhf" ;;
        *) DEB_ARCH="$(uname -m)" ;;
    esac
fi

mkdir -p -- "$OUTPUT_DIR"
stage_dir=$(mktemp -d)
trap 'rm -rf -- "$stage_dir"' EXIT HUP INT TERM

pkg_root="$stage_dir/cooler-btop_${VERSION}_${DEB_ARCH}"
mkdir -p -- \
    "$pkg_root/DEBIAN" \
    "$pkg_root/usr/bin" \
    "$pkg_root/usr/share/applications" \
    "$pkg_root/usr/share/icons/hicolor/scalable/apps" \
    "$pkg_root/usr/share/metainfo" \
    "$pkg_root/usr/share/man/man1" \
    "$pkg_root/usr/share/doc/cooler-btop"

install -Dm 0755 "$BINARY_PATH" "$pkg_root/usr/bin/cooler-btop"
install -Dm 0644 "$ROOT_DIR/packaging/io.github.l0ee.cooler_btop.desktop" \
    "$pkg_root/usr/share/applications/io.github.l0ee.cooler_btop.desktop"
install -Dm 0644 "$ROOT_DIR/packaging/io.github.l0ee.cooler_btop.svg" \
    "$pkg_root/usr/share/icons/hicolor/scalable/apps/io.github.l0ee.cooler_btop.svg"
install -Dm 0644 "$ROOT_DIR/packaging/io.github.l0ee.cooler_btop.metainfo.xml" \
    "$pkg_root/usr/share/metainfo/io.github.l0ee.cooler_btop.metainfo.xml"
gzip -n -c "$ROOT_DIR/packaging/cooler-btop.1" > "$pkg_root/usr/share/man/man1/cooler-btop.1.gz"
chmod 0644 "$pkg_root/usr/share/man/man1/cooler-btop.1.gz"
install -Dm 0644 "$ROOT_DIR/LICENSE" "$pkg_root/usr/share/doc/cooler-btop/copyright"
install -Dm 0644 "$ROOT_DIR/README.md" "$pkg_root/usr/share/doc/cooler-btop/README.md"

installed_kb=$(du -sk "$pkg_root/usr" | awk '{print $1}')

cat > "$pkg_root/DEBIAN/control" <<EOF
Package: cooler-btop
Version: ${VERSION}
Section: utils
Priority: optional
Architecture: ${DEB_ARCH}
Installed-Size: ${installed_kb}
Maintainer: l0ee <l0ee@users.noreply.github.com>
Homepage: https://github.com/l0ee/cooler-btop
Description: Fast, low-overhead Linux system monitor
 Cooler btop is a native Rust Linux system monitor displaying CPU, memory,
 storage, network, GPU, and process telemetry in a fast terminal interface.
 An explicitly started local read-only web dashboard and JSON/SSE API is
 also available.
EOF
chmod 0644 "$pkg_root/DEBIAN/control"

out_deb="${OUTPUT_DIR}/cooler-btop_${VERSION}_${DEB_ARCH}.deb"
dpkg-deb --root-owner-group --build "$pkg_root" "$out_deb" >/dev/null
printf 'Built Debian package: %s\n' "$out_deb"
