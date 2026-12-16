#!/usr/bin/env bash
# Runs every Reins benchmark once, with the fixed iteration counts of docs/benchmarks.md, and
# writes JSON results:
#
#   bench/run.sh [--out DIR] [--no-build]
#
# DIR (default bench/out, which git ignores) receives machine.json, one JSON document per bench
# (rust.json, go.json, python.json, typescript.json), results.json (all of them merged, with the
# statistics) and summary.md (the tables). Every model is scripted: no network, no API keys. The
# release build of reins-runtime and reins-bench comes first (timed apart from the benches);
# --no-build skips it and uses the binaries already built.
#
# Environment: CARGO_TARGET_DIR is respected; GO names the go command (default /usr/local/go/bin/go
# when it exists, else go on PATH); PYTHON and NODE name the interpreters (python3, node).

set -euo pipefail

here="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
root="$(dirname "$here")"
out="$here/out"
build=1

while [ $# -gt 0 ]; do
  case "$1" in
    --out)
      [ $# -ge 2 ] || { echo "run.sh: --out needs a directory" >&2; exit 2; }
      out="$2"
      shift 2
      ;;
    --no-build)
      build=0
      shift
      ;;
    -h | --help)
      sed -n '2,15p' "$0" | sed 's/^# \{0,1\}//'
      exit 0
      ;;
    *)
      echo "run.sh: unknown argument $1" >&2
      exit 2
      ;;
  esac
done

if [ -z "${GO:-}" ]; then
  if [ -x /usr/local/go/bin/go ]; then GO=/usr/local/go/bin/go; else GO=go; fi
fi
PYTHON="${PYTHON:-python3}"
NODE="${NODE:-node}"
target="${CARGO_TARGET_DIR:-$root/target}"
runtime="$target/release/reins-runtime"
rust_bench="$target/release/reins-bench"

mkdir -p "$out"
out="$(cd "$out" && pwd)"
began=$(date +%s)

step() {
  echo "run.sh: [$(($(date +%s) - began)) s] $*" >&2
}

# Every build and bench runs as a child that run.sh waits for, so that SIGTERM, SIGINT or SIGHUP reach
# the trap at once: it passes SIGTERM on to that child (the benches then stop the runtimes they
# started) and waits for it, instead of leaving it running after run.sh is gone.
child=
stop_child() {
  if [ -n "$child" ]; then
    kill -TERM "$child" 2>/dev/null || true
    wait "$child" 2>/dev/null || true
    child=
  fi
}
trap 'stop_child; exit 129' HUP
trap 'stop_child; exit 130' INT
trap 'stop_child; exit 143' TERM

# run_child COMMAND...: runs COMMAND (a program or a function) as that child; returns its status.
run_child() {
  "$@" &
  child=$!
  local status=0
  wait "$child" || status=$?
  child=
  return "$status"
}

cargo_build() { cd "$root" && cargo build --release -p reins-runtime -p reins-bench; }
go_build() { cd "$here/go" && GOTOOLCHAIN=local GOFLAGS=-mod=mod "$GO" build -o "$out/bench-go" .; }

version() {
  # The first line of a tool's version output (or of its error, when it is missing).
  "$@" 2>&1 | head -n 1 || true
}

loadavg() {
  cut -d' ' -f1-3 /proc/loadavg 2>/dev/null || echo unknown
}

if [ "$build" = 1 ]; then
  step "cargo build --release -p reins-runtime -p reins-bench"
  run_child cargo_build
  step "release build done"
fi
for binary in "$runtime" "$rust_bench"; do
  if [ ! -x "$binary" ]; then
    echo "run.sh: $binary is missing; run without --no-build" >&2
    exit 1
  fi
done

# The machine description, sampled after the build so that the load average describes the
# machine the benches run on.
step "machine description -> $out/machine.json"
cpu="$(grep -m1 '^model name' /proc/cpuinfo 2>/dev/null | cut -d: -f2- | sed 's/^ *//' || true)"
logical="$(nproc 2>/dev/null || echo unknown)"
if command -v lscpu >/dev/null 2>&1; then
  sockets="$(lscpu | awk -F: '/^Socket\(s\)/ {gsub(/ /, "", $2); print $2}')"
  per_socket="$(lscpu | awk -F: '/^Core\(s\) per socket/ {gsub(/ /, "", $2); print $2}')"
  threads="$(lscpu | awk -F: '/^Thread\(s\) per core/ {gsub(/ /, "", $2); print $2}')"
  cores="$logical logical CPUs (${sockets:-?} socket(s) x ${per_socket:-?} core(s) x ${threads:-?} thread(s))"
else
  cores="$logical logical CPUs"
fi
memory="$(awk '/^MemTotal/ {printf "%.1f GiB", $2 / 1048576}' /proc/meminfo 2>/dev/null || true)"
os="$( (. /etc/os-release 2>/dev/null && echo "${PRETTY_NAME:-}") || uname -s)"
if grep -qw hypervisor /proc/cpuinfo 2>/dev/null; then
  virtualized="yes (the CPU reports the hypervisor flag)"
else
  virtualized="no hypervisor flag reported"
fi
commit="$(git -C "$root" rev-parse --short HEAD 2>/dev/null || echo unknown)"
if [ -n "$(git -C "$root" status --porcelain 2>/dev/null | head -n 1)" ]; then
  commit="$commit (with uncommitted changes)"
fi

BENCH_DATE="$(date -u +%Y-%m-%dT%H:%M:%SZ)" \
BENCH_CPU="${cpu:-unknown}" \
BENCH_CORES="$cores" \
BENCH_MEMORY="${memory:-unknown}" \
BENCH_OS="$os" \
BENCH_KERNEL="$(uname -r)" \
BENCH_ARCH="$(uname -m)" \
BENCH_VIRTUALIZED="$virtualized" \
BENCH_LOADAVG_BEFORE="$(loadavg)" \
BENCH_RUSTC="$(version rustc --version)" \
BENCH_CARGO="$(version cargo --version)" \
BENCH_GO="$(version "$GO" version)" \
BENCH_NODE="$(version "$NODE" --version)" \
BENCH_PYTHON="$(version "$PYTHON" --version)" \
BENCH_PROFILE="release (cargo build --release)" \
BENCH_COMMIT="$commit" \
"$PYTHON" - "$out/machine.json" <<'EOF'
import json
import os
import sys

keys = ["date", "cpu", "cores", "memory", "os", "kernel", "arch", "virtualized", "loadavg_before",
        "rustc", "cargo", "go", "node", "python", "profile", "commit"]
machine = {key: os.environ["BENCH_" + key.upper()] for key in keys}
with open(sys.argv[1], "w") as file:
    json.dump(machine, file, indent=2)
    file.write("\n")
EOF

benches_began=$(date +%s)
step "Rust: in-process engine and the runtime over pipes -> rust.json"
run_child "$rust_bench" --runtime "$runtime" --corpus "$here/corpus" --out "$out/rust.json"

step "Go binding: build and run -> go.json"
run_child go_build
run_child "$out/bench-go" --runtime "$runtime" --out "$out/go.json"

step "Python binding -> python.json"
run_child "$PYTHON" "$here/python/bench.py" --runtime "$runtime" --out "$out/python.json"

step "TypeScript binding -> typescript.json"
run_child "$NODE" "$here/typescript/bench.ts" --runtime "$runtime" --out "$out/typescript.json"
benches_took=$(($(date +%s) - benches_began))

"$PYTHON" - "$out/machine.json" "$(loadavg)" <<'EOF'
import json
import sys

with open(sys.argv[1]) as file:
    machine = json.load(file)
machine["loadavg_after"] = sys.argv[2]
with open(sys.argv[1], "w") as file:
    json.dump(machine, file, indent=2)
    file.write("\n")
EOF

step "statistics -> results.json, summary.md"
"$PYTHON" "$here/summarize.py" "$out"

step "done; the benches took ${benches_took} s"
cat "$out/summary.md"
