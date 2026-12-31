#!/bin/sh
set -eu

CARGO_TARGET_DIR=/tmp/flyplayer/target
ARCHIVE="$HOME/.cache/flyplayer-target.tar.zst"
REPO_ROOT=$(CDPATH= cd "$(dirname "$0")/.." && pwd)

restore() {
    if [ -f "$ARCHIVE" ] && [ ! -e "$CARGO_TARGET_DIR" ]; then
        mkdir -p /tmp/flyplayer
        zstd -dc "$ARCHIVE" | tar --format=posix -pxf - -C /tmp/flyplayer
    fi
}

pack() {
    {
        tar --format=posix --exclude=target/debug/incremental --exclude=target/fast/incremental \
            -pcf - -C /tmp/flyplayer target || echo failed >&3
    } | zstd -T0 -9 -o "${ARCHIVE}.tmp"
}

case ${1:-} in
    restore) restore ;;
    save)
        if [ ! -d "$CARGO_TARGET_DIR" ]; then
            echo "Missing $CARGO_TARGET_DIR" >&2
            exit 1
        fi
        mkdir -p "$HOME/.cache"
        trap 'rm -f "${ARCHIVE}.tmp"' 0
        trap 'exit 1' HUP INT TERM
        tar_error=$(pack 3>&1)
        [ -z "$tar_error" ] || exit 1
        mv -f "${ARCHIVE}.tmp" "$ARCHIVE"
        ;;
    clean) rm -rf /tmp/flyplayer ;;
    test)
        shift
        restore
        status=0
        CARGO_TARGET_DIR="$CARGO_TARGET_DIR" CARGO_BUILD_JOBS=4 \
            cargo test --manifest-path "$REPO_ROOT/linux_rust/Cargo.toml" "$@" || status=$?
        if [ -d /tmp/flyplayer ]; then
            echo "Reminder: run $0 save before $0 clean to keep the build cache." >&2
        fi
        exit "$status"
        ;;
    *) echo "Usage: $0 {restore|save|clean|test [args...]}" >&2; exit 2 ;;
esac
