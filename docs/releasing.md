# Releasing

How the packages of this repository are released, in order, with the exact commands; what must be true
before a release; and what was dry-run so far. Nothing in this repository has been published. Publishing is
done by the owner of the repository and of the registry accounts, by hand, from a clean checkout of the release
commit; no automation here holds credentials or publishes anything.

## 1. What is released

| Package | Registry and name | Source | Built with | Notes |
|---|---|---|---|---|
| `reins-protocol` | crates.io | `protocol/` | cargo | Ships `README.md` (the specification), `VERSIONING.md` and `schema/`, not the fixtures (its `include` list). |
| `reins-core` | crates.io | `core/` | cargo | |
| `reins-sys` | crates.io | `sys/` | cargo | Windows job objects in safe code over `win32job` 2.1; empty on every other platform. `reins-tools`, `reins-mcp` and `reins-runtime` depend on it for Windows targets. It enforces no resource limits (`win32job` has none for memory or CPU time). |
| `reins-models` | crates.io | `adapters/models/` | cargo | |
| `reins-tools` | crates.io | `adapters/tools/` | cargo | |
| `reins-sqlite` | crates.io | `adapters/sqlite/` | cargo | Compiles SQLite from C source: users need a C compiler. |
| `reins-mcp` | crates.io | `adapters/mcp/` | cargo | |
| `reins-coding` | crates.io | `coding/` | cargo | |
| `reins-runtime` | crates.io (library and the binary `reins-runtime`) | `runtime/` | cargo | The bindings start this binary; users install it with `cargo install reins-runtime --locked` (needs a C compiler, for SQLite). |
| `reins` (facade) | crates.io | repository root | cargo | Packs `src/`, `README.md`, `CHANGELOG.md` only (its `include` list). The name is taken on crates.io: see section 2. |
| `reins` (Python) | PyPI | `bindings/python/` | setuptools 77 or later | The name is taken on PyPI: see section 2. Does not contain the runtime binary. |
| `reins` (TypeScript) | npm | `bindings/typescript/` | `tsc` (`prepack`) | `dist/`, `README.md` and `package.json` only. Does not contain the runtime binary. |
| `github.com/aryehlev/reins/bindings/go` | the Go module proxy, through a git tag | `bindings/go/` | (source) | A module in a subdirectory: tag `bindings/go/vX.Y.Z` (section 4). |

Not released: the conformance suite (`conformance/`), the examples (`examples/`; the Rust crate in
`examples/port/testdata/project/rust` has `publish = false`, `examples/harness_demo/pyproject.toml` carries the
classifier `Private :: Do Not Upload`, which PyPI refuses, and the Go modules of `examples/port`,
`bindings/python/tests/gojournal` and `bindings/typescript/test/gojournal` are never tagged), and the protocol's
fixtures and tools, which live in the repository.

Every package is at **0.1.0** and speaks protocol version 1. The specification is at revision 1.4, which is
unreleased and built over the four phases of step 8 ([`roadmap.md`](roadmap.md), section 4): all four phases
are written and implemented by every package, so the revision is complete; it stays unreleased until a release
ships it. The last completed revision is 1.3
(the HTTP binding, remote workers and `path_args` of step 7; revision 1.2 before it). The minimum Rust versions were verified with the lock file of
the repository (section 6) before step 8: 1.85 for `reins-protocol`, `reins-core` and `reins-mcp`; 1.88 for
`reins-models`; 1.89 for `reins-sqlite` and `reins-runtime`. Since phase 2 of step 8, `reins-tools` locks files
with the standard library (`File::try_lock` and `File::try_lock_shared`, stable since Rust 1.89), and so does
`reins-sqlite`. At the end of phase 2 the manifests declared what follows from that: 1.85 for `reins-protocol`, `reins-core` and
`reins-mcp` (the workspace's `rust-version`); 1.88 for `reins-models`, which depends on neither; 1.89 for
`reins-tools`, `reins-sqlite`, `reins-runtime`, and for `reins-coding`, `reins-bench` and the facade, which
depend on `reins-tools`. The declared versions were checked against the code without the older toolchains:
`cargo clippy` with the lint `clippy::incompatible_msrv` finds no standard library item newer than 1.85 in
`reins-protocol`, `reins-core` and `reins-mcp`, and no dependency of theirs in the lock file declares a
`rust-version` above 1.85. Since phase 3 of step 8, `reins-mcp` declares 1.88: its default feature `http` links
`reins-models`, whose HTTP client needs 1.88 in the versions of the lock file, and cargo's `rust-version` is per
package, with or without the feature. The new crate `reins-sys` declares the workspace's 1.85; its dependencies
for Windows (`win32job` 2.1.0, which declares none, `windows` 0.62.2 with 1.82 and `thiserror` 1.0.69 with
1.61) declare nothing above it. Run the checks of section 3 with the toolchains before a release.

## 2. Prerequisites only the owner can meet

These block a real release. None of them can be done from here.

The licence is settled: the Apache License, Version 2.0 (SPDX `Apache-2.0`), chosen by the owner on
2026-12-16. Its text is `LICENSE` at the root, and every package carries a copy, because each package holds
only its own directory: each crate directory (`"/LICENSE"` is in the `include` lists of `protocol/Cargo.toml`
and the root `Cargo.toml`; the other crates pack their whole directory), `bindings/python/`
(`license-files = ["LICENSE"]`; the wheel holds it as `reins-0.1.0.dist-info/licenses/LICENSE`),
`bindings/typescript/` (in `files`) and `bindings/go/` (the module zip holds only that directory, and
pkg.go.dev shows a module's documentation only when it finds a licence it recognises). `tests/licence.rs`
fails when a copy is missing or differs from the root file; the packaging tests of the Python and
TypeScript packages check that the licence is in what they ship.

1. **Names.** Checked read-only on 2026-12-16:
   - crates.io: `reins` is taken by an unrelated crate (version 0.0.1). `reins-protocol`, `reins-core`,
     `reins-models`, `reins-tools`, `reins-sqlite`, `reins-mcp`, `reins-coding` and `reins-runtime` are free.
   - PyPI: `reins` is taken by an unrelated project (version 0.1.0).
   - npm: `reins` is free.

   The plan asks for `reins` as the package name everywhere. The owner either obtains the names or chooses
   others. A different crates.io name for the facade can keep the import path: `[package] name = "<new name>"`
   with `[lib] name = "reins"`, so that code still says `use reins::…`. A different PyPI distribution name keeps
   the import package `reins` (`[project] name` changes, `src/reins` does not); the READMEs' install lines
   change with it. Until then, publish the crates with `--exclude reins` (section 5) and skip PyPI.
2. **Accounts and credentials** on crates.io (an API token with the `publish-new` and `publish-update`
   scopes), PyPI (trusted publishing or an API token) and npm (an account with two-factor authentication),
   kept in the owner's environment or keychain, never in the repository.
3. **The `CHANGELOG.md` entry** for the version (section 3, item 9).
4. **Windows and macOS test runs.** What step 8 verified, in every phase, is: Windows: built and linked
   (x86_64-pc-windows-gnu) plus clippy, no test run (Wine does not start); macOS: cargo check plus clippy only.
   No code of this repository has run on Windows or macOS. The runs are listed in section 3: item 3 for the
   Rust crates ("The owner's Windows test run", "On a Mac") and items 4 and 5 for the Windows branches the
   bindings gained in phase 4. Until they pass, the release notes say that Windows is built and macOS
   type-checked, not tested.
5. **Live wire recordings.** The wire recordings of the model adapters (`adapters/models/tests/wire/anthropic/`
   and `adapters/models/tests/wire/openai/`, eight cases each, `"source": "synthetic"`) and the recorded repair
   of `reins-coding` (`coding/tests/fixtures/repair.jsonl`) were written against local mock servers and the
   scripted model of the exit test: no test or tool of this repository calls a model provider, and no key was
   available. They pin what the adapters send and how they parse what comes back, as the mock servers answer;
   only recordings of the real APIs show whether the APIs still answer that way. Record them with the owner's
   keys (section 3, item 8), then either replace the synthetic cases or commit the live ones next to them.
6. **The sign-off of `reins-sys`.** The one crate that calls the Win32 API, through `win32job` 2.1.0 (with
   `windows` 0.62.2 and `thiserror` 1.0.69 on Windows targets). `reins-sys` itself has no `unsafe` code (the
   workspace forbids it), but `win32job` and `windows` are foreign-call wrappers whose code was not reviewed
   here. The plan (its section 8, decision 1) asks the owner to approve it with a line in the release's
   `CHANGELOG.md` entry after reviewing `sys/` and the versions of `win32job` and `windows` in `Cargo.lock`. A
   refusal means replacing it with the plan's weaker alternative, a launcher that ends trees with `taskkill`,
   with which a killed runtime can leave grandchildren behind on Windows.
7. **Resource limits on Windows.** The runtime enforces none on Windows: `win32job` 2.1 has no memory or
   CPU-time limit, so `workers.limits` and `tools.limits` are refused there when the settings are loaded, naming
   the member ([`sys/README.md`](../sys/README.md)). The owner decides whether a release on Windows ships without
   them (the release notes then say so), or waits for a safe wrapper that offers the limits. Adding them with a
   foreign call or `unsafe` code in this repository is excluded.
8. **The foreign call of the Go worker SDK on Windows.** `bindings/go/worker/protect_windows.go` (since phase 1)
   calls `kernel32!SetStdHandle` through `syscall.NewLazyDLL`, to point the process's standard output handle at
   standard error so that a child process cannot write into the protocol. It is the one foreign call of the
   bindings; the Python binding only checks the handle and warns (no `ctypes`), and phase 4 removed the Go
   runtime stopper's console call for the same reason. The owner either accepts it (and runs the Go worker
   tests on Windows, section 3, item 4) or has it replaced by a check like Python's.

## 3. Pre-release checklist

Run from the repository root of a clean checkout of the release commit on `main` (`git status` prints
nothing). Every step must pass; a red step is fixed in a commit before the release, never skipped.

1. **Versions agree.** Every package, the workspace dependency entries and the version constants that the
   bindings send in `hello` must carry the version being released (here `0.1.0`):

   ```sh
   python3 - 0.1.0 <<'EOF'
   import json, re, subprocess, sys, tomllib
   want, found = sys.argv[1], {}
   meta = json.loads(subprocess.run(["cargo", "metadata", "--no-deps", "--format-version", "1"],
                                    check=True, capture_output=True, text=True).stdout)
   for p in meta["packages"]:
       if p.get("publish") != []:
           found[f"crate {p['name']}"] = p["version"]
   root = tomllib.load(open("Cargo.toml", "rb"))
   for name, dep in root["workspace"]["dependencies"].items():
       if isinstance(dep, dict) and "path" in dep:
           found[f"workspace dependency {name}"] = dep["version"]
   found["pypi reins"] = tomllib.load(open("bindings/python/pyproject.toml", "rb"))["project"]["version"]
   found["npm reins"] = json.load(open("bindings/typescript/package.json"))["version"]
   found["npm lock"] = json.load(open("bindings/typescript/package-lock.json"))["packages"][""]["version"]
   for label, path, pattern in [("go Version", "bindings/go/conn.go", r'const Version = "([^"]+)"'),
                                ("python VERSION", "bindings/python/src/reins/aio.py", r'VERSION = "([^"]+)"'),
                                ("typescript VERSION", "bindings/typescript/src/types.ts", r'VERSION = "([^"]+)"')]:
       found[label] = re.search(pattern, open(path).read()).group(1)
   for key, value in sorted(found.items()):
       print("ok " if value == want else "BAD", key, value)
   sys.exit(any(value != want for value in found.values()))
   EOF
   ```

   To change the version: `version` in `[workspace.package]` and the `version` of every member entry in
   `[workspace.dependencies]` of `Cargo.toml`; `version` in `bindings/python/pyproject.toml`;
   `npm version --no-git-tag-version <version>` in `bindings/typescript` (package and lock file);
   `Version` in `bindings/go/conn.go`, `VERSION` in `bindings/python/src/reins/aio.py` and in
   `bindings/typescript/src/types.ts` (then `npm run build`). The runtime and the Rust adapters take theirs from
   `CARGO_PKG_VERSION`.
2. **Protocol.** `python3 protocol/tools/validate.py` (needs the `jsonschema` package, 4.18 or later; offline).
3. **Rust.**

   ```sh
   cargo fmt --all --check
   cargo build --workspace
   cargo test --workspace
   cargo clippy --workspace --all-targets -- -D warnings
   cargo test -p reins --all-features
   ```

   Minimum Rust versions (installs three toolchains with `rustup toolchain install 1.85.0 1.88.0 1.89.0
   --profile minimal`; a separate target directory keeps the main one clean):

   ```sh
   export CARGO_TARGET_DIR=/tmp/reins-msrv
   cargo +1.85.0 check --locked -p reins-protocol -p reins-core -p reins-sys
   cargo +1.88.0 check --locked -p reins-models -p reins-mcp
   cargo +1.89.0 check --locked -p reins-tools -p reins-sqlite -p reins-coding -p reins
   cargo +1.89.0 check --locked --workspace --all-features
   rm -rf /tmp/reins-msrv; unset CARGO_TARGET_DIR
   ```

   Platforms. The release machine runs Linux, so Windows and macOS are cross-checked there (needs the Rust
   targets `x86_64-pc-windows-gnu` and `x86_64-apple-darwin`, mingw-w64, clang, llvm-ar and Go; see the header
   of the script):

   ```sh
   CARGO_TARGET_DIR=/tmp/reins-cross ci/cross-check.sh
   rm -rf /tmp/reins-cross
   cargo test -p reins --test platform_gates
   ```

   `ci/cross-check.sh` builds and links every crate and test binary for Windows and runs clippy for it,
   type-checks macOS (`cargo check` and clippy; there is no macOS SDK, so nothing is linked) and runs `go vet`
   with `GOOS=windows` and `GOOS=darwin`. It runs no test: Wine does not start on the release machine. Before a
   release, run `cargo test --workspace` on a Windows machine (the tests that need `python3` or POSIX are
   ignored there; `platform_gates` checks that each one is marked) and on a Mac. Until that has been done, the
   release notes say that Windows and macOS are built (Windows) or type-checked (macOS) but not tested.

   **The owner's Windows test run** (step 8, phase 3). What phase 3 verified is: Windows: built and linked
   (x86_64-pc-windows-gnu) plus clippy, no test run (Wine does not start); macOS: cargo check plus clippy only.
   So the Windows code of phase 3 has never run: the job objects of `reins-sys`, the job the runtime
   puts itself in at start, the console signals (Ctrl-C, Ctrl-Break, closing the console, log-off, shutdown),
   the launcher's nested job and the Windows `kill_group` of `reins-tools` and `reins-mcp`. On a Windows machine
   (Windows 8 or later, which nests jobs), with Python installed as `python`:

   ```sh
   cargo test -p reins-sys -p reins-tools
   cargo test -p reins-runtime --test lifecycle workers_die_when_the_runtime_is_killed
   cargo test --workspace
   ```

   The first runs the Windows-only tests of `sys/tests/job.rs` (`processes_in_a_job_end_when_its_handle_closes`,
   `a_raw_handle_can_be_assigned`, `a_grandchild_ends_with_the_job`,
   `closing_a_job_ends_only_its_own_processes`) and the `reins-tools` tests that run on Windows; the second, the
   Windows twin of `adversarial_process.rs` (a runtime ended with `TerminateProcess` takes its worker along); it
   needs `python` on `PATH`. Then check by hand that `reins-runtime` refuses `workers.limits` and `tools.limits`
   at load, naming the member (`tools.limits.memory_mb: ...`): **Windows enforces no resource limits** (the
   owner's decision for phase 3: `reins-sys` over `win32job`, which has no memory or CPU-time limit; point 5 of
   section 10.2 of the build plan is not done), and the release notes must say so. There is no sandbox on
   Windows or macOS.

   **On a Mac**, the launcher's parent watch (`getppid` polling every 100 ms) has only been type-checked, and
   its tests are Linux-only (they read `/proc`): `cargo test --workspace` runs the rest (in
   `cargo test -p reins-tools --test launch`, the exit codes and signals, a parent already gone and the limits'
   bounds). Check by hand that a worker started by `reins-runtime` ends within a second when the runtime is
   killed with `kill -9`, and that `tools.limits.memory_mb` is refused at load (macOS cannot enforce it).

   **On Linux**, the sandbox tests skip, saying so, where user namespaces are not available; on the release
   machine make them fail instead:

   ```sh
   REINS_REQUIRE_SANDBOX=1 cargo test -p reins-tools --test sandbox
   ```

4. **Go** (Go 1.24 or later; the tests build `reins-runtime` themselves):

   ```sh
   (cd bindings/go && GOTOOLCHAIN=local go mod tidy -diff && go vet ./... && go test ./... && go test -race ./...)
   (cd examples/port && GOTOOLCHAIN=local go test ./...)
   ```

   On a Windows machine too (step 8, phase 4). `go test ./...` in `bindings/go` runs the stop plans of a
   runtime the binding started (`internal/httpruntime`: `TestStopPlan`, `TestStopRequestTakesThePlannedBranch`
   and `TestEachStopPlanStopsARealRuntime`, whose Windows plan starts the runtime with `--stdio` and stops it by
   closing that input), and the worker tests that serve over a pipe run the standard output protection of
   section 2, item 8. `TestGoRemoteWorkerStopsOnInterrupt` skips on Windows (Go cannot send `os.Interrupt`
   there): check by hand that a worker serving with `worker.ServeHTTP` in a console exits with status 0 on
   Ctrl-C and on Ctrl-Break. Here all of this ran on Linux only, each platform's branch injected.

5. **Python and TypeScript.**

   ```sh
   (cd bindings/python && python3 -m pytest -q)
   (cd bindings/typescript && npm ci && npx tsc --noEmit && npm test)
   (cd examples && python3 -m pytest harness_demo -q)
   ```

   The Python binding supports 3.10 or later; run its tests under every interpreter that is installed, at
   least the oldest and the newest.

   On a Windows machine too (step 8, phase 4): `tests/test_worker_platform.py` in `bindings/python` (stop
   handlers through `signal.signal` for SIGINT and SIGBREAK, and the check of the standard output handle, which
   warns when a child could write into the protocol) and `test/worker-platform.test.ts` in
   `bindings/typescript` (SIGBREAK, and children started with standard output sent to standard error). Here
   they ran on Linux with `sys.platform` and `process.platform` injected; on Windows they run the real
   branches.
6. **Conformance matrix**, regenerated from fresh results of all four runners (the commands of
   [`conformance/README.md`](../conformance/README.md#running)), then checked:

   ```sh
   cargo build -p reins-runtime
   REINS_CONFORMANCE_RESULTS=$PWD/conformance/results cargo test -p reins-runtime --test conformance
   (cd bindings/go && REINS_RUNTIME=$PWD/../../target/debug/reins-runtime \
     REINS_CONFORMANCE_RESULTS=$PWD/../../conformance/results go test ./conformance -count=1)
   (cd bindings/python && REINS_CONFORMANCE_RESULTS=$PWD/../../conformance/results \
     python3 -m pytest -q tests/test_conformance.py)
   (cd bindings/typescript && REINS_CONFORMANCE_RESULTS=$PWD/../../conformance/results \
     node --test test/conformance.test.ts)
   python3 conformance/tools/matrix.py
   python3 conformance/tools/matrix.py --check
   ```

   Commit the regenerated `conformance/results/*.json` and `conformance/MATRIX.md`; the matrix is the
   "tested transport and capability matrix for each package" that the plan asks every release to publish,
   and the root README links it.
7. **HTTP, raw integrations, release tests and benchmarks.** `protocol/tools/validate.py` (step 2) also checks
   `openapi.yaml` and the HTTP fixtures, and the conformance runs of step 6 play every scenario over HTTP too and
   fill the `http` column. Then the raw integrations (Ruby 3.3, `curl` and `jq` on `PATH`; the test skips without
   Ruby or `curl`, and a release needs it run, not skipped):

   ```sh
   (cd examples && python3 -m pytest raw -q)
   ```

   Check that [`release-tests.md`](release-tests.md) still names the tests that exist (a renamed or removed test
   is a hole in the table) and that its gaps are still the gaps. The benchmark scripts have tests of their own
   (statistics, the numbers `benchmarks.md` quotes, no runtime left behind when a script is stopped):

   ```sh
   python3 -m pytest bench -q
   ```

   The benchmarks themselves are not a pass/fail check; run them when the numbers of
   [`benchmarks.md`](benchmarks.md) are to be refreshed, and then update `bench/results/` and section 4 together
   (the tests above compare them):

   ```sh
   bench/run.sh
   ```
8. **Live smoke tests and live wire recordings** (with the owner's own keys in the environment, never
   committed): see "Wire recordings" and the live tests in [`adapters/models/README.md`](../adapters/models/README.md).
   They are not part of the offline verification and were never run here. To record (section 2, item 5):

   ```sh
   export REINS_LIVE_RECORD_DIR=/tmp/reins-live
   REINS_LIVE_ANTHROPIC=1 ANTHROPIC_API_KEY=… \
     cargo test -p reins-models --test anthropic live_ -- --ignored
   REINS_LIVE_OPENAI_BASE_URL=https://api.openai.com/v1 REINS_LIVE_OPENAI_MODEL=… \
     REINS_LIVE_OPENAI_API_KEY_ENV=OPENAI_API_KEY \
     cargo test -p reins-models --test openai live_ -- --ignored
   ANTHROPIC_API_KEY=… cargo test -p reins-coding --test live -- --ignored
   ```

   `live_smoke_test` writes `<dir>/<provider>/live_text`, `live_wire_cases` writes `<dir>/<provider>/live_<case>`
   for every synthetic case, and the coding test writes `<dir>/repair.jsonl`. Each is scrubbed as it is written
   (every model name becomes `recorded-model`; a case that holds the key, a token, an e-mail address or a model
   identifier is not written). Copy the cases into `adapters/models/tests/wire/<provider>/` and the repair into
   `coding/tests/fixtures/repair.jsonl`, then run `cargo test -p reins-models --test anthropic --test openai`
   (`wire_recordings_replay`, `wire_recordings_are_scrubbed`) and `cargo test -p reins-coding --test recorded`, and read every file
   before committing it.
9. **Changelog.** In [`CHANGELOG.md`](../CHANGELOG.md): move the entries under `[Unreleased]` that the release
   contains into the version's section (for the first release, into `[0.1.0]`, since nothing has been
   published); reconcile that section's "Known limitations" with them (the HTTP entry in particular); remove
   empty headings and the placeholder comments; replace "not published yet" with the release date
   (`YYYY-MM-DD`); leave an empty `[Unreleased]` section on top.
10. **Dry runs** of section 6 on the release commit, without `--allow-dirty`.
11. **Names** of section 2 are settled and committed.

## 4. Tags

* `vX.Y.Z` (for the first release `v0.1.0`) marks the commit from which the crates, the Python package and the
  npm package of a coordinated release were built.
* `bindings/go/vX.Y.Z` (for the first release `bindings/go/v0.1.0`) is the version of the Go module. Go finds
  the version of a module in a subdirectory only through a tag prefixed with that subdirectory; `v0.1.0` alone
  is not a version of `github.com/aryehlev/reins/bindings/go`. The module path in `bindings/go/go.mod`,
  `github.com/aryehlev/reins/bindings/go`, is the repository `https://github.com/aryehlev/reins` plus the
  subdirectory, as Go requires. A major version 2 or later also changes the module path to
  `github.com/aryehlev/reins/bindings/go/v2` (and every import), with the tag `bindings/go/v2.0.0`.
* A package released on its own later gets a tag of its own: `<crate>-vX.Y.Z` for a crate,
  `bindings/python/vX.Y.Z`, `bindings/typescript/vX.Y.Z`.

Tags are annotated and pushed after the registries accepted the packages, so that a failed upload never
leaves a tag behind that names something that was not released. A pushed Go tag cannot be withdrawn from the
module proxy; a broken Go version is retracted with a `retract` directive in a later version's `go.mod`.

## 5. Release commands, in order

From the root of a clean checkout of the release commit, after every item of section 3. Published versions
are permanent on every registry (crates.io and npm allow yanking or deprecating, not replacing; PyPI does not
allow uploading a file name twice), so every command runs once.

1. **Rust crates.** With `--workspace`, cargo packages and verifies every crate first, then uploads them in
   dependency order, waiting for each to appear in the index before it uploads the next. Multi-package
   publishing needs a recent cargo; this was dry-run with cargo 1.97.0:

   ```sh
   cargo publish --workspace --dry-run
   cargo publish --workspace            # or: cargo publish --workspace --exclude reins (section 2, names)
   ```

   The order cargo uses, and the order to follow with an older cargo (`cargo publish -p <crate>`, one at a
   time, each after the previous one appears on crates.io): `reins-protocol`; `reins-core`; `reins-sys` (it
   depends on no crate of the workspace, so it may also go first; `reins-tools`, `reins-mcp` and `reins-runtime`
   depend on it for Windows targets); `reins-models`, `reins-sqlite`, `reins-tools` (any order among them);
   `reins-mcp` (since phase 3 of step 8 it depends on `reins-models`, and has `reins-tools` as a
   dev-dependency); `reins-coding` (it depends on `reins-tools` and has `reins-models` as a dev-dependency, so
   both must be published first); then `reins` and `reins-runtime`. The dry runs of section 6 were made before
   `reins-sys` existed.
2. **Python.** Build in a virtual environment, from the clean checkout. The build writes `build/` and
   `src/reins.egg-info` into `bindings/python`; the last command removes them:

   ```sh
   python3 -m venv /tmp/reins-py && /tmp/reins-py/bin/pip install build twine
   cd bindings/python
   /tmp/reins-py/bin/python -m build --outdir /tmp/reins-py-dist .
   /tmp/reins-py/bin/twine check --strict /tmp/reins-py-dist/*
   /tmp/reins-py/bin/twine upload /tmp/reins-py-dist/reins-0.1.0.tar.gz /tmp/reins-py-dist/reins-0.1.0-py3-none-any.whl
   rm -rf build src/reins.egg-info
   cd ../..
   ```

3. **TypeScript.** `prepack` builds `dist/` with `tsc`; removing `dist/` first keeps files of deleted sources
   out of the package:

   ```sh
   cd bindings/typescript
   rm -rf dist && npm ci && npm pack --dry-run
   npm publish
   cd ../..
   ```

4. **Tags and the Go module.**

   ```sh
   git tag -a v0.1.0 -m "Reins 0.1.0"
   git tag -a bindings/go/v0.1.0 -m "Reins Go binding 0.1.0"
   git push origin v0.1.0 bindings/go/v0.1.0
   GOPROXY=https://proxy.golang.org GOTOOLCHAIN=local go list -m github.com/aryehlev/reins/bindings/go@v0.1.0
   ```

   The last command asks the public module proxy to fetch the new version, which also makes it appear on
   pkg.go.dev.
5. **Check the published packages** from empty scratch directories:

   ```sh
   cargo install reins-runtime --version 0.1.0 --locked --root /tmp/reins-check && /tmp/reins-check/bin/reins-runtime --version
   python3 -m venv /tmp/reins-check-py && /tmp/reins-check-py/bin/pip install reins==0.1.0 && /tmp/reins-check-py/bin/python -c "import reins.aio, reins.worker"
   mkdir /tmp/reins-check-npm && cd /tmp/reins-check-npm && npm init -y >/dev/null && npm install reins@0.1.0 && node --input-type=module -e 'await import("reins"); await import("reins/worker")'
   mkdir /tmp/reins-check-go && cd /tmp/reins-check-go && go mod init example.com/check && go get github.com/aryehlev/reins/bindings/go@v0.1.0
   ```

## 6. Dry runs done for 0.1.0

On 2026-12-16, on Linux x86_64, from the working tree of step 7 with the metadata of this step (uncommitted,
hence `--allow-dirty`), with read-only registry access and no login. Nothing was uploaded and no tag was pushed;
the build outputs were removed afterwards. Toolchains: cargo and rustc 1.97.0 (plus 1.85.0, 1.88.0 and 1.89.0
for the minimum versions), Python 3.12.3 with `build` 1.6.1 and, in the isolated build environment, setuptools
84.2.1; Node.js 22.23.5 with npm 10.9.9; Go 1.24.7.

**`cargo package --list -p <crate>`** for each crate. The facade listed 297 files (every binding, example and
the conformance suite) before it got an `include` list; with it, 7. Re-measured at the end of step 7 (the HTTP
binding, remote workers and `path_args` landed after the first measurement; `reins-runtime` again after the
hardening of step 7, which added `tests/http_hardening.rs` and `tests/lease_hardening.rs`), and once more after
the review of step 7 (`reins-runtime` added `tests/mixed_mode.rs`; the sources of `reins-protocol`,
`reins-sqlite` and the facade grew), and last after the licence was added: each crate packs `LICENSE`, one
file more than before:

| Crate | Files | Packaged size (compressed) |
|---|---|---|
| `reins-protocol` | 31 | 852.7 KiB (201.8 KiB) |
| `reins-core` | 52 | 956.9 KiB (218.4 KiB) |
| `reins-models` | 23 | 407.8 KiB (100.9 KiB) |
| `reins-tools` | 30 | 574.2 KiB (140.5 KiB) |
| `reins-sqlite` | 13 | 218.5 KiB (59.0 KiB) |
| `reins-mcp` | 21 | 315.4 KiB (81.6 KiB) |
| `reins-coding` | 36 | 617.5 KiB (151.1 KiB) |
| `reins-runtime` | 58 | 1.2 MiB (296.6 KiB) |
| `reins` | 8 | 122.2 KiB (39.2 KiB) |

**`cargo package --workspace --allow-dirty`** (with `CARGO_TARGET_DIR` in a scratch directory): every crate
packaged and verified, the crates that depend on unpublished members against a local overlay registry that
cargo builds from the packages themselves; it ended with `Verifying reins-runtime v0.1.0` and `Finished`
after 3 min 28 s (2 min 55 s with the licence, on a fresh target directory; 3 min 11 s at the first measurement; 3 min 14 s after the hardening of step 7; 3 min 6 s
after its review). It also
packages and verifies `reins-bench`, which has `publish = false` and is never published. Until the hardening of
step 7, that package held whatever lay in `bench/` and git did not track (`__pycache__`, the Go bench binary
and the outputs of `bench/out`, 10 MiB of it); `bench/Cargo.toml` now has `include = ["/Cargo.toml",
"/src/**/*.rs"]`, and its package holds 9 files, which `bench/test_bench.py` checks with `cargo package
--list`. The only warnings: `ignoring test 'fixtures'`, `ignoring test
'http'` and `ignoring test 'plan_examples'` of `reins-protocol`, whose tests read the fixtures that the package
leaves out on purpose, and `ignoring test 'licence'` of the facade, whose test compares the copies of `LICENSE`
in the repository.

*Pitfall:* cargo extracts the overlay packages under `~/.cargo/registry/src/-<hash>/` and compiles them into the
target directory as registry crates, which it never rebuilds for the same version. A dry run after the code
changed (the version stays 0.1.0) therefore compiled the dependents against the sources of an earlier dry run
and failed (`reins-core`: no field `path_args`). Before each dry run, remove the earlier extractions and use a
fresh target directory:

```sh
rm -rf ~/.cargo/registry/src/-*/reins-*-0.1.0 /tmp/reins-package
CARGO_TARGET_DIR=/tmp/reins-package cargo package --workspace --allow-dirty
```

The packaged tests of the other crates also read files of the repository (fixtures, scenarios, workers of
other languages); they run from the repository, not from an unpacked crate.

**`cargo publish --workspace --dry-run --allow-dirty`**: the same packaging and verification (20 s on the target
directory of the package run; `reins-bench` is skipped), then, in this order, `Uploading reins-protocol`, `reins-core`, `reins-mcp`, `reins-models`, `reins-sqlite`, `reins-tools`,
`reins-coding`, `reins`, `reins-runtime`, each followed by `warning: aborting upload due to dry run`; exit
status 0. A dry run does not check name ownership, so it does not show that `reins` is taken (section 2).

**Minimum Rust versions** (`--locked`, scratch target directory; measured once, before the HTTP work of step 7
landed, and not repeated at its end, when the three toolchains were no longer installed): 1.85.0 checks `reins-protocol`,
`reins-core` and `reins-mcp`; 1.88.0 checks `reins-models`, `reins-tools`, `reins-coding` and `reins` with its
default features; 1.89.0 checks the workspace with all features. With 1.85.0, `reins-models`, `reins-tools` and
`reins-coding` stop at `rustc 1.85.0 is not supported by the following packages: globset@0.4.22 requires rustc
1.88, icu_collections@2.4.0 requires rustc 1.88, …`, which is why their `rust-version` became 1.88 (it was the
workspace's 1.85). Not measured again in step 8 (no older toolchain is installed in the container of that
work): `reins-tools` and with it `reins-coding`, `reins-bench` and the facade now declare 1.89 (section 1).

**Python** (`python -m build --outdir <scratch> .` in a copy of the files of `bindings/python` that git does not
ignore):
`Successfully built reins-0.1.0.tar.gz and reins-0.1.0-py3-none-any.whl`, with no warning (also at the end of
step 7 and after its hardening, with `build` 1.6.1 in a scratch virtual environment of Python 3.12). Before this step
setuptools warned that `project.license` as a TOML table is deprecated and unsupported from 2027-02-18; the
license is now the SPDX string and the build requires setuptools 77 or later. Contents:

* wheel (140.0 kB and 32 files with the licence; 135.9 kB after the review of step 7, 134.7 kB after its hardening and 133.8 kB at its end, 31 files;
  113.7 kB at the first measurement): the 19 modules of `reins` (18 before `reins/_http.py`), `reins/py.typed`, the 7 schemas
  in `reins/schema/` and the `dist-info` files (`License-Expression: Apache-2.0`, `licenses/LICENSE`, the project URLs and classifiers). No tests, no
  caches.
* sdist (155.2 kB and 38 files with the licence, which it holds as `LICENSE` at its top; 151.1 kB and 37 files after the review of step 7, 148.7 kB after its hardening; 211.9 kB and 50 files at the end of step 7,
  177.2 kB at the first measurement): `pyproject.toml`, `README.md`, `MANIFEST.in`, `PKG-INFO`, `setup.cfg`,
  `src/` with the same modules, `py.typed` and schemas, and `src/reins.egg-info/`. Until the hardening of step
  7 it also held the `tests/test_*.py` modules, which setuptools adds to every sdist by default, without the
  helpers and workers they import, so they did not run from the sdist. `bindings/python/MANIFEST.in` now has
  `prune tests`, and `tests/test_package.py` builds both packages from a copy with compiled caches planted in
  it and checks that they hold the package, its metadata and the licence only (it needs `build` and setuptools 77 or later
  in the environment that runs it, and skips otherwise).
* `twine check --strict`: `PASSED` for both (again after the review and the hardening of step 7, when the wheel installed into
  a fresh Python 3.12 environment and `reins.aio.connect_http` and `reins.worker.serve_http` imported; and at
  the end of step 7, when the wheel also installed with
  `pip install --no-index` into a fresh Python 3.12 environment and `reins.aio.connect_http` and
  `reins.worker.serve_http` imported). At the first measurement the wheel installed with `pip install --no-index` into a fresh
  Python 3.12 environment and the sdist with `pip install` (which fetched setuptools from PyPI to build it);
  `import reins, reins.aio, reins.worker, reins.tools, reins.coding` worked in both, and `py.typed` and the
  schemas are package resources of the installed wheel.

**npm** (`npm pack --dry-run` in `bindings/typescript`): `prepack` ran `npm run build`, then
`package: reins@0.1.0`, `package size: 145.5 kB`, `unpacked size: 622.8 kB`, `total files: 41` with the
licence (141.6 kB, 611.5 kB and 40 files after the review of step 7; 140.4 kB and 607.9 kB after its hardening; 139.6 kB, 605.0 kB and 40 files at the end of step 7; 115.4 kB, 507.2 kB and 38 files at
the first measurement): `README.md`, `LICENSE`, `package.json` and 38 files
under `dist/`, one `.js` and one `.d.ts` for each of the 19 sources in `src/` (18 before `src/http.ts`), and
nothing else. At the end of step 7 the tarball (`npm pack --ignore-scripts`) installed offline into an empty
scratch project, and `reins` (with `Client.connectHTTP`), `reins/worker` (with `serve` and `serveHTTP`),
`reins/tools` and `reins/coding` imported. A real `npm pack --ignore-scripts --pack-destination <scratch>` tarball installed into an empty
scratch project with `npm install --offline <tarball>` (the package has no dependencies); `reins`,
`reins/worker`, `reins/tools`, `reins/coding` and `reins/package.json` imported, and a TypeScript consumer
using `Client`, `script`, `serve`, `editing` and `repair` type-checked against the installed declarations
(`tsc --strict --module nodenext`). `test/package.test.ts` checks the same through a symbolic link to the
package on every `npm test`; this dry run added the tarball and the install. Until the hardening of step 7,
`npm run build` (and so `prepack`) only ran `tsc`, which leaves the outputs of a deleted or renamed source in
`dist/`, and `npm pack` would have shipped them unless `dist/` was removed by hand (section 5 still does, to be
safe). The build now removes `dist/` first, and `test/package.test.ts` plants a stale file in `dist/`, builds,
and checks that every file left maps to a module of `src/`. `npm install --package-lock-only`
left `package-lock.json` unchanged.

**Go**: in `bindings/go`, `go mod tidy -diff` printed nothing, `go build ./...` and `go vet ./...` passed, and
`go.mod` names `github.com/aryehlev/reins/bindings/go`, which matches the remote `origin`
(`https://github.com/aryehlev/reins`). The subdirectory tag was tried end to end on a scratch clone (the
repository itself got no tag): the clone was tagged `bindings/go/v0.1.0`, git was pointed at it with a
throw-away `url.<clone>.insteadOf` configuration, and an empty module ran
`GOPROXY=direct go get github.com/aryehlev/reins/bindings/go@v0.1.0`: `go: added
github.com/aryehlev/reins/bindings/go v0.1.0`, resolved from `refs/tags/bindings/go/v0.1.0` with
`"Subdir":"bindings/go"`. The module zip held 54 files, the 7 embedded schemas among them, and a program
importing `reins`, `reins/coding` and `reins/tools` built and ran. After the hardening of step 7 the module
directory holds 63 files that a tag would carry with `LICENSE` (62 after the review of step 7; 61 at its end; `git ls-files` with untracked files
that are not ignored; no nested module, no `vendor`), and `go mod tidy -diff` still printed nothing.

## 7. Package metadata

What the manifests declare, and where to change it. The metadata of all packages agrees on: version 0.1.0,
licence `Apache-2.0` (text in `LICENSE`, copied into every package directory), repository `https://github.com/aryehlev/reins`, keywords `agent`, `coding`,
`harness`, `sdk`, `llm`.

* `Cargo.toml` (`[workspace.package]`, inherited by every crate): version, edition, `rust-version` 1.85,
  licence, repository, homepage, keywords, categories (`development-tools`). Each crate sets `description` and
  `readme`; `reins-models` and `reins-mcp` set `rust-version` 1.88; `reins-tools`, `reins-sqlite`, `reins-runtime`,
  `reins-coding`, `reins-bench` and the facade set 1.89 (section 1). `reins-protocol`, the facade and `reins-bench` have `include` lists.
* `bindings/python/pyproject.toml`: `license` as an SPDX expression and `license-files` (setuptools 77 or later), keywords,
  classifiers (development status alpha, Linux, typed), project URLs (home page, repository, documentation,
  changelog). `requires-python = ">=3.10"`, no dependencies.
* `bindings/typescript/package.json`: keywords, home page, issues, repository with `directory`, `license`,
  `engines.node >= 22.18`, `main` and `types` for tools that do not read `exports`, `exports` for `.`,
  `./worker`, `./tools`, `./coding`, `files: ["dist", "README.md", "LICENSE"]`, no dependencies.
* `bindings/go/go.mod`: module path and `go 1.24`; the module has no dependencies.

The READMEs of the Python and TypeScript packages link to files of the repository with relative paths (for
example `../../protocol/README.md`). PyPI does not rewrite relative links, so they do not work on the PyPI
page, and they may not work on the npm page either. Rewriting them as absolute links to the repository is a
choice for the owner.
