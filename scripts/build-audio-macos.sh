#!/bin/bash
set -euo pipefail
ROOT="$(cd "$(dirname "$0")/.." && pwd)"
OUTPUT="${1:?usage: build-audio-macos.sh absolute-output-directory [native|universal-apple-darwin]}"
TARGET="${2:-native}"
export MACOSX_DEPLOYMENT_TARGET=13.0
export CARGO_TARGET_DIR="${CARGO_TARGET_DIR:-$ROOT/target}"
mkdir -p "$OUTPUT"
if [[ "$TARGET" == "universal-apple-darwin" ]]; then
    for ARCH in arm64 x86_64; do
        RUST_ARCH="$ARCH"
        [[ "$ARCH" != "arm64" ]] || RUST_ARCH=aarch64
        cargo build --locked --release --manifest-path "$ROOT/Cargo.toml" -p tailsync-audio-worker --target "$RUST_ARCH-apple-darwin"
        swiftc -O -emit-library -target "$ARCH-apple-macosx13.0" -Xlinker -install_name -Xlinker '@rpath/libtailsync_audio.dylib' "$ROOT/macos/audio-native/AudioNative.swift" -o "$OUTPUT/libtailsync_audio-$ARCH.dylib"
    done
    lipo -create "$CARGO_TARGET_DIR/aarch64-apple-darwin/release/tailsync-audio-worker" "$CARGO_TARGET_DIR/x86_64-apple-darwin/release/tailsync-audio-worker" -output "$OUTPUT/tailsync-audio-worker"
    lipo -create "$OUTPUT/libtailsync_audio-arm64.dylib" "$OUTPUT/libtailsync_audio-x86_64.dylib" -output "$OUTPUT/libtailsync_audio.dylib"
    rm "$OUTPUT/libtailsync_audio-arm64.dylib" "$OUTPUT/libtailsync_audio-x86_64.dylib"
elif [[ "$TARGET" == "native" ]]; then
    cargo build --locked --release --manifest-path "$ROOT/Cargo.toml" -p tailsync-audio-worker
    cp "$CARGO_TARGET_DIR/release/tailsync-audio-worker" "$OUTPUT/tailsync-audio-worker"
    swiftc -O -emit-library -target "$(uname -m)-apple-macosx13.0" -Xlinker -install_name -Xlinker '@rpath/libtailsync_audio.dylib' "$ROOT/macos/audio-native/AudioNative.swift" -o "$OUTPUT/libtailsync_audio.dylib"
else
    echo "Unsupported audio target: $TARGET" >&2; exit 2
fi
"$OUTPUT/tailsync-audio-worker" --self-check | python3 -c 'import json,sys; value=json.load(sys.stdin); assert value.get("protocol")==4 and value.get("profile_version")==1 and value.get("native_abi")==2 and value.get("test_support") is False and not value.get("wasapi_event_experiment",False), "audio component version mismatch or experimental worker"; print(json.dumps(value))'
