#!/usr/bin/env bash
set -euo pipefail

usage() {
    printf 'Usage: %s [--fast | --release | -h | --help]\n' "${0##*/}"
    printf 'Default: Rust, invariants, Android, and existing Linux binary checks.\n'
    printf '  --fast     Rust tests, Clippy, and static invariants only.\n'
    printf '  --release  Also build and verify the Linux release binary.\n'
}

mode=default
for argument in "$@"; do
    case "$argument" in
        -h|--help) usage; exit 0 ;;
        --fast|--release)
            if [[ "$mode" != default ]]; then
                printf '[FAIL] Choose only one of --fast and --release.\n' >&2
                exit 2
            fi
            mode=${argument#--}
            ;;
        *) printf '[FAIL] Unknown argument: %s\n' "$argument" >&2; exit 2 ;;
    esac
done

REPO_ROOT=$(cd -- "$(dirname -- "${BASH_SOURCE[0]}")/.." && pwd)
cd "$REPO_ROOT"
export CARGO_TARGET_DIR=/tmp/flyplayer/target
export GRADLE_USER_HOME=/tmp/flyplayer/gradle
export CARGO_BUILD_JOBS=4
mkdir -p /tmp/flyplayer/work
export TMPDIR=/tmp/flyplayer/work

section=Setup
trap 'status=$?; printf "[FAIL] %s (exit %s)\n" "$section" "$status" >&2; exit "$status"' ERR
section='Step 1 — Rust unit tests'
printf '\n[RUN] %s\n' "$section"
scripts/dev-cache.sh test
printf '[PASS] %s\n' "$section"

section='Step 2 — Rust Clippy'
printf '\n[RUN] %s\n' "$section"
cargo clippy --manifest-path linux_rust/Cargo.toml --all-targets
printf '[PASS] %s\n' "$section"

section='Step 3 — Static invariant checks'
printf '\n[RUN] %s\n' "$section"
python3 - <<'PY'
import collections
import pathlib
import re
import subprocess
import sys
import tomllib

def check(condition, message):
    print(f"[{'PASS' if condition else 'FAIL'}] {message}", flush=True)
    if not condition:
        sys.exit(1)

line_count = len(pathlib.Path('PROJECT_MAP.md').read_text().splitlines())
check(line_count <= 350, f'PROJECT_MAP.md: {line_count}/350 lines')
buffer = pathlib.Path('linux_rust/vendor/softbuffer/src/backends/wayland/buffer.rs').read_text()
check(buffer.count('wl_shm::Format::Argb8888') >= 2
      and 'wl_shm::Format::Xrgb8888' not in buffer, 'Wayland ARGB8888 formats')
with pathlib.Path('linux_rust/Cargo.toml').open('rb') as manifest_file:
    manifest = tomllib.load(manifest_file)
release = manifest.get('profile', {}).get('release', {})
check(release.get('opt-level') == 'z' and release.get('panic') == 'abort',
      'Release opt-level and panic settings')
approved = {'slint', 'serde', 'serde_json', 'ureq', 'image', 'libc'}
dependencies = set(manifest.get('dependencies', {}))
check(dependencies == approved,
      f'Direct Cargo dependencies: {sorted(dependencies)}')
declarations = collections.defaultdict(list)
token_pattern = r'//[^\n]*|/\*[\s\S]*?\*/|r(\#*)"[\s\S]*?"\1|"(?:\\.|[^"\\])*"|[A-Za-z_][A-Za-z_0-9]*|[^\s]'
for source_file in sorted(pathlib.Path('linux_rust/src').glob('*.rs')):
    tokens = [match.group() for match in re.finditer(token_pattern, source_file.read_text())
              if not match.group().startswith(('//', '/*'))]
    depth = 0
    for index, token in enumerate(tokens):
        if not depth and tokens[index:index + 3] == ['extern', '"system"', '{']:
            depth = 1
            continue
        if depth:
            if token == '{' and tokens[index - 2:index] != ['extern', '"system"']:
                depth += 1
            elif token == '}':
                depth -= 1
            elif token == 'fn':
                declarations[tokens[index + 1]].append(str(source_file))
duplicates = {name: paths for name, paths in declarations.items() if len(paths) > 1}
check(not duplicates, f'Win32 extern declarations: {duplicates or "no duplicates"}')
tracked = subprocess.check_output(['git', 'ls-files', '-z']).split(b'\0')
forbidden = [path.decode(errors='replace') for path in tracked
             if path.lower().endswith((b'.jks', b'.keystore', b'.apk'))]
check(not forbidden, f'Tracked signing keys/APKs: {forbidden or "none"}')
PY
printf '[PASS] %s\n' "$section"

if [[ "$mode" != fast ]]; then
    section='Step 4 — Android unit tests & lintDebug'
    printf '\n[RUN] %s\n' "$section"
    java_version=$(java -version 2>&1 || true)
    java_major=$(sed -nE 's/.*version "([0-9]+).*/\1/p' <<< "$java_version")
    if [[ -z "${JAVA_HOME:-}" || "${java_major:-0}" -ge 25 ]]; then
        if [[ -f /tmp/flyplayer/jdk17/bin/javac ]]; then
            export JAVA_HOME=/tmp/flyplayer/jdk17
            export PATH="$JAVA_HOME/bin:$PATH"
        fi
    fi
    if [[ -z "${ANDROID_HOME:-}" && -z "${ANDROID_SDK_ROOT:-}" && -d /tmp/flyplayer/android-sdk ]]; then
        export ANDROID_HOME=/tmp/flyplayer/android-sdk
        export ANDROID_SDK_ROOT="$ANDROID_HOME"
    fi
    (cd android && ./gradlew testDebugUnitTest lintDebug --max-workers=4)
    printf '[PASS] %s\n' "$section"
fi

if [[ "$mode" == release ]]; then
    section='Step 5 — Release build'
    printf '\n[RUN] %s\n' "$section"
    make -B -C linux RUST_BIN="$CARGO_TARGET_DIR/release/flyplayer"
    printf '[PASS] %s\n' "$section"
fi
if [[ "$mode" != fast ]] && { [[ "$mode" == release ]] || [[ -x linux/flyplayer ]]; }; then
    section='Step 5 — Linux DT_NEEDED allowlist'
    if [[ "$(uname -s)" == Linux ]] && command -v readelf >/dev/null 2>&1; then
        printf '\n[RUN] %s\n' "$section"
        needed=$(readelf -d linux/flyplayer)
        python3 - "$needed" <<'PY'
import re
import sys

expected = {'libm.so.6', 'libfontconfig.so.1', 'libgcc_s.so.1',
            'libc.so.6', 'ld-linux-x86-64.so.2'}
actual = set(re.findall(r'\(NEEDED\).*?\[([^\]]+)\]', sys.argv[1]))
if actual != expected:
    sys.exit(f'[FAIL] DT_NEEDED: missing={sorted(expected - actual)}, extra={sorted(actual - expected)}')
PY
        printf '[PASS] %s\n' "$section"
    else
        printf '[SKIP] %s (requires Linux and readelf)\n' "$section"
    fi
fi
printf '\n[PASS] All requested verification steps completed.\n'
