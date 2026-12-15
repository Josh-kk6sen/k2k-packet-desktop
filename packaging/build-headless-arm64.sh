#!/bin/bash
# Build the headless (no GUI toolkit) k2k-headless arm64 binary + .deb inside
# an emulated arm64 Debian container.
#
# Run from the host:
#   mkdir -p ~/headless-build/out-arm64
#   docker run --rm --platform linux/arm64 \
#     -v ~/k2k-packet-public:/src:ro \
#     -v ~/k2k-packet-public/packaging:/packaging:ro \
#     -v ~/headless-build/out-arm64:/out \
#     debian:bookworm bash /packaging/build-headless-arm64.sh
#
# Same shape as build-headless-armhf.sh, but the target is arm64 (TesterPi is
# aarch64). It needs NO GTK/WebKit dev packages — that is the whole point of the
# headless target — so it is far quicker than the desktop bundle build.
set -euo pipefail

export DEBIAN_FRONTEND=noninteractive
apt-get update -qq
apt-get install -y -qq --no-install-recommends \
  build-essential pkg-config libudev-dev curl ca-certificates git dpkg-dev file rsync \
  >/tmp/apt.log 2>&1 || { tail -40 /tmp/apt.log; exit 1; }

if ! command -v cargo >/dev/null; then
  curl -sSf https://sh.rustup.rs | sh -s -- -y --profile minimal >/tmp/rustup.log 2>&1
  # shellcheck disable=SC1091
  . "$HOME/.cargo/env"
fi
export PATH="$HOME/.cargo/bin:$PATH"
rustc --version; cargo --version; uname -m

# Copy the source in: the host tree's src-tauri/target is x86 and must not be
# reused. `dist/` IS needed — the front-end is embedded at compile time.
mkdir -p /build/src
rsync -a --delete \
  --exclude node_modules --exclude src-tauri/target --exclude .git --exclude target \
  /src/ /build/src/
cd /build/src/src-tauri

export CARGO_TARGET_DIR=/build/target
cargo build --release --no-default-features --features headless --bin k2k-headless

BIN=/build/target/release/k2k-headless
file "$BIN"
ldd "$BIN"

# ── package ────────────────────────────────────────────────────────────────
VERSION=$(grep -m1 '^version' Cargo.toml | sed 's/.*"\(.*\)".*/\1/')
STAGE=/build/deb
rm -rf "$STAGE"
mkdir -p "$STAGE/usr/bin" \
         "$STAGE/usr/share/doc/k2k-packet-headless" \
         "$STAGE/lib/systemd/system" \
         "$STAGE/DEBIAN"
install -m 0755 "$BIN" "$STAGE/usr/bin/k2k-headless"
install -m 0644 /packaging/k2k-headless.service "$STAGE/lib/systemd/system/"
install -m 0644 /packaging/README.headless "$STAGE/usr/share/doc/k2k-packet-headless/README"

SIZE_KB=$(du -sk "$STAGE/usr" "$STAGE/lib" | awk '{s+=$1} END {print s}')
cat > "$STAGE/DEBIAN/control" <<EOF
Package: k2k-packet-headless
Version: $VERSION
Architecture: arm64
Installed-Size: $SIZE_KB
Maintainer: K2KDesktop
Section: hamradio
Priority: optional
Depends: libc6, libgcc-s1, libudev1
Description: K2K Packet Desktop - browser-served backend (no GUI toolkit)
 The full K2K packet terminal: the same AX.25/KISS/AGW engine, settings,
 message board and logs as the desktop app, served to a browser over HTTP
 with no window, no GTK and no WebKitGTK. Runs on a Raspberry Pi (64-bit)
 alongside Direwolf and is driven from any machine on the LAN.
EOF

dpkg-deb --root-owner-group -Zxz -b "$STAGE" "/out/k2k-headless_${VERSION}_arm64.deb"
# Also drop the raw binary next to the deb so it can be scp'd straight to a Pi.
install -m 0755 "$BIN" "/out/k2k-headless"
ls -lh "/out/k2k-headless_${VERSION}_arm64.deb" "/out/k2k-headless"
echo "EXIT=0"
