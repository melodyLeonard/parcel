#!/bin/bash
set -euo pipefail
cd "$SRCROOT/../../.."
case "$PLATFORM_NAME:$ARCHS" in
  iphoneos:*) triple=aarch64-apple-ios ;;
  iphonesimulator:x86_64) triple=x86_64-apple-ios ;;
  iphonesimulator:*) triple=aarch64-apple-ios-sim ;;
  *) exit 1 ;;
esac
unset CFLAGS CXXFLAGS LDFLAGS
export PATH="$HOME/.cargo/bin:$PATH"
cargo build --release --locked -p parcel-apple-share --target "$triple"
cp "${CARGO_TARGET_DIR:-target}/$triple/release/libparcel_apple_share.a" "$BUILT_PRODUCTS_DIR/"
