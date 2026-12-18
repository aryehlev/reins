#!/usr/bin/env bash
# SPDX-License-Identifier: Apache-2.0
#
# Cross-checks for the platforms the release machine cannot run (docs/releasing.md).
#
#   windows  Build and link every crate and every test binary of the workspace for
#            x86_64-pc-windows-gnu (mingw-w64 gcc as the linker), then clippy with -D warnings
#            for the same target. Nothing is run: Wine does not run Windows programs on the
#            release machine, so `cargo test` on Windows is a release step on a Windows host.
#   macos    `cargo check` and clippy (-D warnings) for x86_64-apple-darwin. There is no macOS
#            SDK, so nothing is linked or run: ring's C and assembly compile against the shim
#            headers in ci/macos-check/include, and SQLite is not compiled at all
#            (LIBSQLITE3_SYS_USE_PKG_CONFIG=1; `check` does not link). `cargo test` on a Mac is a
#            release step.
#   go       `go vet ./...` with GOOS=windows and GOOS=darwin in bindings/go and examples/port.
#
# Usage:
#   CARGO_TARGET_DIR=<scratch directory> ci/cross-check.sh [windows] [macos] [go]
#
# * Without arguments every section runs.
# * CARGO_TARGET_DIR is required and must lie outside the repository's own target/: cross builds
#   are large and would mix with the native build. Delete the directory afterwards.
# * Debug information and incremental data are off (debug = 0 for the dev and test profiles,
#   CARGO_INCREMENTAL=0), which keeps a Windows build of every test binary to about 6 GB.
# * Cargo runs with --locked; set CARGO_NET_OFFLINE=true to forbid downloads.
# * Each step writes a log to $CARGO_TARGET_DIR/cross-check-logs/. The script ends with one line per
#   step (status, seconds, and the targets that failed or warned) and exits 1 when a step failed.
#
# Requirements: the Rust targets x86_64-pc-windows-gnu and x86_64-apple-darwin (rustup target add),
# x86_64-w64-mingw32-gcc (mingw-w64), clang and llvm-ar for the macOS section, and Go for the go
# section. A missing requirement fails its section; it is never skipped silently.

set -u -o pipefail

repo=$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd -P)

usage() {
  awk 'NR > 2 && /^#/ { sub(/^# ?/, ""); print; next } NR > 2 { exit }' "${BASH_SOURCE[0]}"
}

# The absolute, symlink-free form of a path that may not exist yet (relative to the caller's
# working directory).
absolute() {
  if realpath -m / >/dev/null 2>&1; then
    realpath -m "$1"
  else
    (mkdir -p "$1" && cd "$1" && pwd -P)
  fi
}

sections=()
for arg in "$@"; do
  case "$arg" in
    windows | macos | go) sections+=("$arg") ;;
    -h | --help) usage; exit 0 ;;
    *) echo "cross-check: unknown argument $arg (expected windows, macos or go)" >&2; exit 2 ;;
  esac
done
if [ ${#sections[@]} -eq 0 ]; then
  sections=(windows macos go)
fi

if [ -z "${CARGO_TARGET_DIR:-}" ]; then
  echo "cross-check: set CARGO_TARGET_DIR to a scratch directory (never the repository's target/)" >&2
  exit 2
fi
target_dir=$(absolute "$CARGO_TARGET_DIR") || exit 2
shared=$(absolute "$repo/target") || exit 2
case "$target_dir/" in
  "$shared/"*)
    echo "cross-check: CARGO_TARGET_DIR ($target_dir) lies in the repository's target/; use a scratch directory" >&2
    exit 2
    ;;
esac
mkdir -p "$target_dir" || exit 2
cd "$repo" || exit 2
export CARGO_TARGET_DIR="$target_dir"
export CARGO_PROFILE_DEV_DEBUG=0 CARGO_PROFILE_TEST_DEBUG=0
# A one-off build gains nothing from incremental data, which would add gigabytes.
export CARGO_INCREMENTAL=0
export CARGO_TERM_COLOR=never

logs="$target_dir/cross-check-logs"
mkdir -p "$logs" || exit 2
summary=()
failed=0

# The targets a cargo log names as failed or warned, on one line.
targets_of() {
  local log=$1 errors warnings
  errors=$(grep -E '^error: (could not compile|failed to run custom build command for) `' "$log" \
    | sed -E 's/^error: could not compile `([^`]+)` \(([^)]+)\).*/\1 (\2)/; s/^error: could not compile `([^`]+)`.*/\1/' \
    | sed -E 's/^error: failed to run custom build command for `([^`]+)`.*/\1 (build script)/' \
    | sort -u | paste -sd ';' -)
  warnings=$(grep -E '^warning: `[^`]+` \([^)]+\) generated [0-9]+ warning' "$log" \
    | sed -E 's/^warning: `([^`]+)` \(([^)]+)\) generated ([0-9]+) warning.*/\1 (\2): \3/' \
    | sort -u | paste -sd ';' -)
  [ -n "$errors" ] && printf ' failed: %s.' "$errors"
  [ -n "$warnings" ] && printf ' warnings: %s.' "$warnings"
  return 0
}

# step NAME COMMAND...: run COMMAND, log it, record one summary line.
step() {
  local name=$1 log rc start
  shift
  log="$logs/$name.log"
  start=$SECONDS
  printf '== %s: %s\n' "$name" "$*"
  "$@" >"$log" 2>&1
  rc=$?
  local status=ok
  if [ $rc -ne 0 ]; then
    status="FAILED (exit $rc)"
    failed=1
  fi
  summary+=("$(printf '%-30s %-16s %5ss.%s log: %s' "$name" "$status" $((SECONDS - start)) "$(targets_of "$log")" "$log")")
}

# missing NAME REASON: a section that cannot run fails.
missing() {
  summary+=("$(printf '%-30s %-16s %s' "$1" "FAILED" "$2")")
  failed=1
}

has_target() {
  rustup target list --installed 2>/dev/null | grep -qx "$1"
}

windows() {
  local target=x86_64-pc-windows-gnu
  if ! has_target "$target"; then
    missing windows "the Rust target $target is not installed (rustup target add $target)"
    return
  fi
  if ! command -v x86_64-w64-mingw32-gcc >/dev/null; then
    missing windows "x86_64-w64-mingw32-gcc (mingw-w64) is not installed"
    return
  fi
  export CARGO_TARGET_X86_64_PC_WINDOWS_GNU_LINKER=x86_64-w64-mingw32-gcc
  # Every library, binary, test, bench and example, linked.
  step windows-build cargo build --workspace --all-targets --locked --keep-going --target "$target"
  step windows-clippy cargo clippy --workspace --all-targets --locked --keep-going --target "$target" -- -D warnings
}

macos() {
  local target=x86_64-apple-darwin
  if ! has_target "$target"; then
    missing macos "the Rust target $target is not installed (rustup target add $target)"
    return
  fi
  local tool
  for tool in clang llvm-ar; do
    if ! command -v "$tool" >/dev/null; then
      missing macos "$tool is not installed"
      return
    fi
  done
  export LIBSQLITE3_SYS_USE_PKG_CONFIG=1
  export CC_x86_64_apple_darwin=clang AR_x86_64_apple_darwin=llvm-ar
  export CFLAGS_x86_64_apple_darwin="-ffreestanding -nostdlibinc -I$repo/ci/macos-check/include"
  step macos-check cargo check --workspace --all-targets --locked --keep-going --target "$target"
  step macos-clippy cargo clippy --workspace --all-targets --locked --keep-going --target "$target" -- -D warnings
}

go_vet() {
  local go
  go=$(command -v go || echo /usr/local/go/bin/go)
  if [ ! -x "$go" ]; then
    missing go "go is not installed"
    return
  fi
  local os dir
  for os in windows darwin; do
    for dir in bindings/go examples/port; do
      step "go-vet-$os-${dir//\//-}" env GOTOOLCHAIN=local GOFLAGS=-mod=mod GOOS="$os" GOARCH=amd64 \
        "$go" -C "$repo/$dir" vet ./...
    done
  done
}

for section in "${sections[@]}"; do
  case "$section" in
    windows) windows ;;
    macos) macos ;;
    go) go_vet ;;
  esac
done

echo
echo "cross-check summary (CARGO_TARGET_DIR=$target_dir):"
printf '  %s\n' "${summary[@]}"
exit $failed
