#!/usr/bin/env bash
# Differential JIT fuzzing of slop_js with Fuzzilli.
#
#   fuzz/fuzzilli/run.sh build                 # build the instrumented target and Fuzzilli
#   fuzz/fuzzilli/run.sh build-target          # rebuild only the target (after a pull)
#   fuzz/fuzzilli/run.sh fuzz [jobs] [storage] # fuzz until stopped (Ctrl+C)
#   fuzz/fuzzilli/run.sh repro file.js         # replay one program from crashes/
#
# Environment: FUZZILLI (Fuzzilli checkout, default ../fuzzilli next to this
# repository), SWIFT_BIN (a Swift toolchain's usr/bin, default
# ~/.local/swift-6.2/usr/bin), MEMORY_MAX (systemd memory cap for the whole
# fuzzing run, default 12G), FUZZ_SCOPE=0 (no scope of its own, when a systemd
# service already sets the limits).
set -euo pipefail

HERE="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
REPO="$(cd "$HERE/../.." && pwd)"
FUZZILLI="${FUZZILLI:-$(cd "$REPO/.." && pwd)/fuzzilli}"
SWIFT_BIN="${SWIFT_BIN:-$HOME/.local/swift-6.2/usr/bin}"
TRIPLE="$(rustc -vV | sed -n 's/^host: //p')"
TARGET_DIR="$REPO/target/fuzzilli"
TARGET="$TARGET_DIR/$TRIPLE/release/slop_fuzzilli"
export PATH="$SWIFT_BIN:$PATH"

build_target() {
    # --target keeps the instrumentation away from build scripts.
    (cd "$HERE" && RUSTFLAGS="-Cpasses=sancov-module -Cllvm-args=-sanitizer-coverage-level=3 \
        -Cllvm-args=-sanitizer-coverage-trace-pc-guard -Cforce-frame-pointers=yes" \
        CARGO_TARGET_DIR="$TARGET_DIR" cargo build --release --target "$TRIPLE")
    "$TARGET" --selftest
}

build_fuzzilli() {
    [ -d "$FUZZILLI/Sources/Fuzzilli/Profiles" ] || { echo "no Fuzzilli checkout at $FUZZILLI" >&2; exit 1; }
    cp "$HERE/SlopJSProfile.swift" "$FUZZILLI/Sources/Fuzzilli/Profiles/SlopJSProfile.swift"
    local reg="$FUZZILLI/Sources/Fuzzilli/Profiles/Profile.swift"
    grep -q '"slopjs": slopjsProfile' "$reg" || sed -i 's/^public let profiles = \[/&\n    "slopjs": slopjsProfile,/' "$reg"
    # Fuzzilli asks for Swift tools 6.3 since 2026-10-08 (d530edd), only for a
    # macOS platform bump; on Linux an older 6.x toolchain builds it.
    local have; have="$(swift --version 2>&1 | sed -n 's/.*Swift version \([0-9]*\.[0-9]*\).*/\1/p' | head -1)"
    [ -n "$have" ] && sed -i "1s|swift-tools-version:6\.[0-9]*|swift-tools-version:$have|" "$FUZZILLI/Package.swift"
    (cd "$FUZZILLI" && swift build -c release --product FuzzilliCli)
}

case "${1:-}" in
build)
    build_target
    build_fuzzilli
    ;;
build-target)
    build_target
    ;;
fuzz)
    JOBS="${2:-4}"
    STORAGE="${3:-$REPO/target/fuzzilli-storage}"
    mkdir -p "$STORAGE/corpus"
    # A run stopped during its corpus import leaves old_corpus/, and Fuzzilli then refuses
    # to resume: put the programs back.
    if [ -d "$STORAGE/old_corpus" ]; then
        find "$STORAGE/old_corpus" -maxdepth 1 -type f -exec mv -n -t "$STORAGE/corpus" {} +
        rmdir "$STORAGE/old_corpus" 2>/dev/null || true
    fi
    CMD=("$FUZZILLI/.build/release/FuzzilliCli" --profile=slopjs --jobs="$JOBS" --storagePath="$STORAGE" --resume "$TARGET")
    if [ "${FUZZ_SCOPE:-1}" = 0 ]; then
        exec "${CMD[@]}"
    fi
    # A runaway test must not take the machine down (see SlopBrowse docs/problems.md).
    exec systemd-run --user --scope --quiet -p MemoryMax="${MEMORY_MAX:-12G}" "${CMD[@]}"
    ;;
repro)
    exec "$TARGET" "${2:?a .js file}"
    ;;
*)
    sed -n '2,14p' "$0"
    exit 2
    ;;
esac
