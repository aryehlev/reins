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
| `reins-lsp` | crates.io | `adapters/lsp/` | cargo | Starts language servers, which its users install themselves. |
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
(the HTTP binding, remote workers and `path_args` of step 7; revision 1.2 before it). The minimum Rust versions
the manifests declare are 1.85 for `reins-protocol`, `reins-core` and `reins-sys` (the workspace's `rust-version`);
1.88 for `reins-models` and `reins-mcp`, whose HTTP client needs it in the versions of the lock file; and 1.89 for
`reins-tools`, `reins-sqlite`, `reins-lsp`, `reins-coding`, `reins-runtime`, `reins-bench` and the facade, because
`reins-tools` and `reins-sqlite` lock files with the standard library (`File::try_lock`). CI checks each of them with
its toolchain and the lock file of the repository.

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

1. **Names.** Checked read-only on 2026-12-21:
   - crates.io: `reins` is taken by an unrelated crate (version 0.0.1). `reins-protocol`, `reins-core`,
     `reins-sys`, `reins-models`, `reins-tools`, `reins-sqlite`, `reins-mcp`, `reins-coding` and
     `reins-runtime` are free. `reins-lsp` is newer than this check and was not looked up.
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
4. **Live wire recordings.** The wire recordings of the model adapters (`adapters/models/tests/wire/anthropic/`
   and `adapters/models/tests/wire/openai/`, eight cases each, `"source": "synthetic"`) and the recorded repair
   of `reins-coding` (`coding/tests/fixtures/repair.jsonl`) were written against local mock servers and the
   scripted model of the exit test: no test or tool of this repository calls a model provider, and no key was
   available. They pin what the adapters send and how they parse what comes back, as the mock servers answer;
   only recordings of the real APIs show whether the APIs still answer that way. Record them with the owner's
   keys (section 3, item 8), then either replace the synthetic cases or commit the live ones next to them.
5. **The sign-off of `reins-sys`.** The one crate that calls the Win32 API, through `win32job` 2.1.0 (with
   `windows` 0.62.2 and `thiserror` 1.0.69 on Windows targets). `reins-sys` itself has no `unsafe` code (the
   workspace forbids it), but `win32job` and `windows` are foreign-call wrappers. The source of `win32job` 2.1.0 was
   read for this list on 2026-12-22, and nothing wrong was found in what `reins-sys` uses: five calls
   (`CreateJobObjectW` without a name or security attributes, so the handle is not inherited;
   `SetInformationJobObject` with a default structure, its own size and the one flag that ends the job's processes
   when it closes; `GetCurrentProcess`; `AssignProcessToJobObject`; `CloseHandle`, once, on drop). The errors of
   creating a job, setting its limits and assigning a process are passed on. The crate has no build script and no other dependency than `windows` and `thiserror`. Its
   other functions (queries, memory and affinity) are not called. `windows`, Microsoft's generated bindings, was not
   reviewed. The plan (its section 8, decision 1) asks the owner to approve it with a line in the release's
   `CHANGELOG.md` entry after reviewing `sys/` and the versions of `win32job` and `windows` in `Cargo.lock`. A
   refusal means replacing it with the plan's weaker alternative, a launcher that ends trees with `taskkill`,
   with which a killed runtime can leave grandchildren behind on Windows.

Settled, so no longer on this list: the tests run on Windows and macOS in CI (section 3); a release ships without
resource limits on Windows, where `workers.limits` and `tools.limits` are refused when the settings are loaded
([`roadmap.md`](roadmap.md), section 3); and the Go worker SDK makes no foreign call any more.

## 3. Pre-release checklist

Run from the repository root of a clean checkout of the release commit on `main` (`git status` prints
nothing). Every step must pass; a red step is fixed in a commit before the release, never skipped.

**CI does most of it.** `.github/workflows/ci.yml` runs on every push: the tests of every crate and binding on Linux,
Windows and macOS (steps 3 to 5), the minimum Rust versions, the Linux sandbox tests, `reins-lsp` with the real language
servers, the Go race detector, Python 3.10 and Node.js 24, and steps 2, 6 (the check of the matrix) and 7. It holds no secret, calls no model provider and
publishes nothing. The run of the release commit must be green:

```sh
gh run list --workflow ci --commit "$(git rev-parse HEAD)"
```

The commands below do the same by hand on the release machine; steps 1 and 8 to 11 are not in CI.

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
   --profile minimal`, and `rustup target add --toolchain 1.85.0 x86_64-pc-windows-msvc`, because most of `reins-sys`
   is for Windows only; a separate target directory keeps the main one clean):

   ```sh
   export CARGO_TARGET_DIR=/tmp/reins-msrv
   cargo +1.85.0 check --locked -p reins-protocol -p reins-core -p reins-sys
   cargo +1.85.0 check --locked -p reins-sys --target x86_64-pc-windows-msvc
   cargo +1.88.0 check --locked -p reins-models -p reins-mcp
   cargo +1.89.0 check --locked -p reins-tools -p reins-sqlite -p reins-lsp -p reins-coding -p reins
   cargo +1.89.0 check --locked --workspace --all-features
   rm -rf /tmp/reins-msrv; unset CARGO_TARGET_DIR
   ```

   Windows and macOS. The tests run there in CI. From a Linux machine `ci/cross-check.sh` finds most build problems
   without a push (needs the Rust targets `x86_64-pc-windows-gnu` and `x86_64-apple-darwin`, mingw-w64, clang, llvm-ar
   and Go; see the header of the script): it builds and links every crate and test binary for Windows, type-checks
   macOS, runs clippy for both, and `go vet` with `GOOS=windows` and `GOOS=darwin`:

   ```sh
   CARGO_TARGET_DIR=/tmp/reins-cross ci/cross-check.sh
   rm -rf /tmp/reins-cross
   cargo test -p reins --test platform_gates
   ```

   On Windows the tests that need a POSIX shell do not run, and a plain `cargo test` ignores those that start `python3`;
   CI runs them with `--ignored` (`platform_gates` checks that each one is marked).
   [`release-tests.md`](release-tests.md#gaps) lists what does not run on every platform. The release notes say that
   **Windows enforces no resource limits**, that macOS does not enforce `memory_mb`, and that only Linux has the
   sandbox.

   **On Linux**, the sandbox tests skip, saying so, where user namespaces are not available; on the release
   machine make them fail instead:

   ```sh
   REINS_REQUIRE_SANDBOX=1 cargo test -p reins-tools --test sandbox
   REINS_REQUIRE_SANDBOX=1 cargo test -p reins-runtime --test containment
   ```

   **Language servers.** The tests of `reins-lsp` use a small server of their own. Those with the real servers are
   ignored unless asked for. They need `rust-analyzer`, `gopls`, `pyright-langserver`, `typescript-language-server` and
   `clangd` on the `PATH`, and take up to 5 minutes on a machine with 4 cores. The job `language-servers` of `ci.yml`
   shows how to install them, and the versions the tests passed with:

   ```sh
   cargo test -p reins-lsp --test real -- --ignored
   ```

4. **Go** (Go 1.24 or later; the tests build `reins-runtime` themselves):

   ```sh
   (cd bindings/go && GOTOOLCHAIN=local go mod tidy -diff && go vet ./... && go test ./... && go test -race ./...)
   (cd examples/port && GOTOOLCHAIN=local go test ./...)
   ```

5. **Python and TypeScript.**

   ```sh
   (cd bindings/python && python3 -m pytest -q)
   (cd bindings/typescript && npm ci && npx tsc --noEmit && npm test)
   (cd examples && python3 -m pytest harness_demo -q)
   ```

   The Python binding supports 3.10 or later; run its tests under every interpreter that is installed, at
   least the oldest and the newest.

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
   committed): see [wire recordings](reference/models.md#wire-recordings) and [live tests](reference/models.md#live-tests).
   They are not part of the offline verification and were never run here. To record (section 2, item 4):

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
   dev-dependency); `reins-lsp` (it depends on `reins-tools`); `reins-coding` (it depends on `reins-tools` and
   has `reins-models` as a dev-dependency, so both must be published first); then `reins` and `reins-runtime`.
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

On 2026-12-21, on Linux x86_64, from the working tree of step 9 (hence `--allow-dirty`), with read-only registry
access and no login. Nothing was uploaded, no tag was pushed, and the build outputs were removed afterwards.
Toolchains: cargo and rustc 1.97.0; Python 3.12.3 with `build` 1.6.1 and, in the isolated build environment,
setuptools 84.2.1; Node.js 22.23.5 with npm 10.9.9; Go 1.24.7.

**`cargo package --workspace --allow-dirty`**, on a fresh target directory: every crate packaged and verified in
4 min 30 s on a machine with 4 cores, the crates that depend on unpublished members against a local overlay registry
that cargo builds from the packages themselves. The sizes are of 2026-12-23, with `reins-lsp`, from the same command
with `--no-verify`:

| Crate | Files | Packaged size (compressed) |
|---|---|---|
| `reins-protocol` | 33 | 1.1 MiB (279.9 KiB) |
| `reins-core` | 78 | 2.0 MiB (460.9 KiB) |
| `reins-sys` | 9 | 29.0 KiB (10.2 KiB) |
| `reins-models` | 73 | 534.2 KiB (125.4 KiB) |
| `reins-tools` | 48 | 1.2 MiB (301.8 KiB) |
| `reins-sqlite` | 18 | 381.0 KiB (98.2 KiB) |
| `reins-mcp` | 35 | 637.0 KiB (155.9 KiB) |
| `reins-lsp` | 29 | 662.1 KiB (167.1 KiB) |
| `reins-coding` | 38 | 690.5 KiB (160.4 KiB) |
| `reins-runtime` | 74 | 1.9 MiB (456.4 KiB) |
| `reins` | 8 | 218.9 KiB (72.0 KiB) |

It also packages and verifies `reins-bench` (9 files), which has `publish = false` and is never published;
`bench/test_bench.py` checks what that package holds. The only warnings are `ignoring test ...` for tests that a package
leaves out on purpose, because they read files of the repository: `fixtures`, `http`, `licence`, `plan_examples`, `platform_gates`, `quickstart`, `readmes`, `release_page`. The packaged tests of the other crates
also read files of the repository (fixtures, scenarios, workers of other languages); they run from the repository, not
from an unpacked crate.

*Pitfall:* cargo extracts the overlay packages under `~/.cargo/registry/src/-<hash>/` and compiles them into the
target directory as registry crates, which it never rebuilds for the same version. A dry run after the code
changed (the version stays 0.1.0) then compiles the dependents against the sources of an earlier dry run and can
fail. Before each dry run, remove the earlier extractions and use a fresh target directory:

```sh
rm -rf ~/.cargo/registry/src/-*/reins-*-0.1.0 /tmp/reins-package
CARGO_TARGET_DIR=/tmp/reins-package cargo package --workspace --allow-dirty
```

**`cargo publish --workspace --dry-run --allow-dirty`**: the same packaging and verification (`reins-bench` is
skipped), then `Uploading` for `reins-protocol`, `reins-sys`, `reins-core`, `reins-models`, `reins-sqlite`, `reins-tools`, `reins-coding`, `reins-mcp`, `reins`, `reins-runtime`, in this order, each followed by
`warning: aborting upload due to dry run`; exit status 0. A dry run does not check name ownership, so it does not
show that `reins` is taken (section 2). `reins-lsp` came after this run. It depends on `reins-tools`, and `reins` and
`reins-runtime` depend on it, so cargo uploads it between them.

**Minimum Rust versions**: checked by CI on every push (section 1).

**Tests of the tree** (2026-12-22): items 2 to 7 of section 3 on Linux, and the 25 jobs of CI on Linux, macOS and
Windows, all passed; item 8, which calls the real model APIs, has not been run. The Rust workspace also passed with the checkout inside the home directory (`HOME` set to a
directory above it), which is where CI has it and where the sandbox hides it: a machine whose checkout is elsewhere
does not test that.

**Python** (`python -m build --outdir <scratch> .` in a copy of the files of `bindings/python` that git does not
ignore): `Successfully built reins-0.1.0.tar.gz and reins-0.1.0-py3-none-any.whl`, with no warning, and
`twine check --strict` `PASSED` for both.

* Wheel (185.0 kB, 34 files): the 21 modules of `reins`, `reins/py.typed`, the schemas in `reins/schema/` and the
  `dist-info` files (`License-Expression: Apache-2.0`, `licenses/LICENSE`, the project URLs and classifiers). It
  installed with `pip install --no-index` into a fresh environment, where `reins`, `reins.aio`, `reins.worker`,
  `reins.tools` and `reins.coding` imported.
* sdist (174.4 kB, 40 files): `pyproject.toml`, `README.md`, `LICENSE`, `MANIFEST.in`, `PKG-INFO`, `setup.cfg` and
  `src/`. `MANIFEST.in` keeps the tests out, because they need files of the repository. `tests/test_package.py`
  builds both packages and checks what they hold.

**npm** (`npm pack --dry-run` in `bindings/typescript`, whose `prepack` builds `dist/` afresh): `package size:
199.9 kB`, `unpacked size: 855.8 kB`, `total files: 45`: `README.md`, `LICENSE`, `package.json`, and one `.js` and one
`.d.ts` for each of the 21 sources. The tarball installed offline into an empty project, where `reins`,
`reins/worker`, `reins/tools` and `reins/coding` imported. `test/package.test.ts` checks the same on every `npm test`,
and that a TypeScript consumer type-checks against the declarations.

**Go**: in `bindings/go`, `go mod tidy -diff` printed nothing, `go build ./...` and `go vet ./...` passed, and
`go.mod` names `github.com/aryehlev/reins/bindings/go`, which matches the remote `origin`. The subdirectory tag was
tried end to end on 2026-12-16, on a scratch clone (the repository itself got no tag): with the clone tagged
`bindings/go/v0.1.0`, `GOPROXY=direct go get github.com/aryehlev/reins/bindings/go@v0.1.0` in an empty module
resolved the version, and a program importing `reins`, `reins/coding` and `reins/tools` built and ran.

## 7. Package metadata

What the manifests declare, and where to change it. The metadata of all packages agrees on: version 0.1.0,
licence `Apache-2.0` (text in `LICENSE`, copied into every package directory), repository `https://github.com/aryehlev/reins`, keywords `agent`, `coding`,
`harness`, `sdk`, `llm`.

* `Cargo.toml` (`[workspace.package]`, inherited by every crate): version, edition, `rust-version` 1.85,
  licence, repository, keywords, categories (`development-tools`). Each crate sets `description` and
  `readme`; `reins-models` and `reins-mcp` set `rust-version` 1.88; `reins-tools`, `reins-sqlite`, `reins-lsp`,
  `reins-runtime`, `reins-coding`, `reins-bench` and the facade set 1.89 (section 1). `reins-protocol`, the facade and `reins-bench` have `include` lists.
* `bindings/python/pyproject.toml`: `license` as an SPDX expression and `license-files` (setuptools 77 or later), keywords,
  classifiers (development status alpha, Linux, macOS, Windows, typed), project URLs (home page, repository, documentation,
  changelog). `requires-python = ">=3.10"`, no dependencies.
* `bindings/typescript/package.json`: keywords, home page, issues, repository with `directory`, `license`,
  `engines.node >= 22.18`, `main` and `types` for tools that do not read `exports`, `exports` for `.`,
  `./worker`, `./tools`, `./coding`, `files: ["dist", "README.md", "LICENSE"]`, no dependencies.
* `bindings/go/go.mod`: module path and `go 1.24`; the module has no dependencies.

The READMEs of the Python and TypeScript packages link to files of the repository with absolute links to `main`,
because PyPI does not rewrite relative ones; a test of each package checks it.
