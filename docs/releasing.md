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

Every package is at **0.1.0** and speaks protocol version 1 (revision 1.2 when this was written; the HTTP work
of step 7 is to add revision 1.3). The minimum Rust versions are verified with the lock file of the repository
(section 6): 1.85 for `reins-protocol`, `reins-core` and `reins-mcp`; 1.88 for `reins-models`, `reins-tools`,
`reins-coding` and the facade with its default features; 1.89 for `reins-sqlite`, `reins-runtime` and the
facade's feature `sqlite`.

## 2. Prerequisites only the owner can meet

These block a real release. None of them can be done from here.

1. **Licence texts.** Every manifest declares `MIT OR Apache-2.0` (`Cargo.toml`, `pyproject.toml` as an SPDX
   expression, `package.json`), but the repository has no licence files. The owner chooses and adds the texts
   (conventionally `LICENSE-MIT` and `LICENSE-APACHE` at the root), and then makes every package carry them,
   because each package holds only its own directory:
   - crates: a copy or a symbolic link in each crate directory (cargo packs the content of a link), and
     `"/LICENSE-*"` added to the `include` lists of `protocol/Cargo.toml` and the root `Cargo.toml`;
   - Python: copies in `bindings/python/` and `license-files = ["LICENSE-*"]` in `[project]` (PEP 639 does not
     allow paths outside the project directory);
   - npm: copies in `bindings/typescript/` (npm always packs `LICENSE*`), and the assertion of
     `test/package.test.ts` that only `dist/`, `README.md` and `package.json` are packed extended to them;
   - Go: copies in `bindings/go/`, because the module zip holds only that directory (pkg.go.dev shows the
     documentation of a module only when it finds a licence it recognises).
2. **Names.** Checked read-only on 2026-12-16:
   - crates.io: `reins` is taken by an unrelated crate (version 0.0.1). `reins-protocol`, `reins-core`,
     `reins-models`, `reins-tools`, `reins-sqlite`, `reins-mcp`, `reins-coding` and `reins-runtime` are free.
   - PyPI: `reins` is taken by an unrelated project (version 0.1.0).
   - npm: `reins` is free.

   The plan asks for `reins` as the package name everywhere. The owner either obtains the names or chooses
   others. A different crates.io name for the facade can keep the import path: `[package] name = "<new name>"`
   with `[lib] name = "reins"`, so that code still says `use reins::…`. A different PyPI distribution name keeps
   the import package `reins` (`[project] name` changes, `src/reins` does not); the READMEs' install lines
   change with it. Until then, publish the crates with `--exclude reins` (section 5) and skip PyPI.
3. **Accounts and credentials** on crates.io (an API token with the `publish-new` and `publish-update`
   scopes), PyPI (trusted publishing or an API token) and npm (an account with two-factor authentication),
   kept in the owner's environment or keychain, never in the repository.
4. **The `CHANGELOG.md` entry** for the version (section 3, item 9).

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
   cargo +1.85.0 check --locked -p reins-protocol -p reins-core -p reins-mcp
   cargo +1.88.0 check --locked -p reins-models -p reins-tools -p reins-coding -p reins
   cargo +1.89.0 check --locked --workspace --all-features
   rm -rf /tmp/reins-msrv; unset CARGO_TARGET_DIR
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
7. **Step 7 checks.** The HTTP step adds the OpenAPI checks to `protocol/tools/validate.py` (step 2 runs
   them), the HTTP conformance runs (step 6, which then fills the `http` column), the raw-integration test, the
   bench scripts and `docs/release-tests.md`. Their commands are added to this list, in the step that runs
   them, when that work lands; until then this item is open.
8. **Live smoke tests** (optional, with the owner's own keys in the environment, never committed): see
   "Live smoke tests" in [`adapters/models/README.md`](../adapters/models/README.md). They are not part of
   the offline verification and were not run for 0.1.0.
9. **Changelog.** In [`CHANGELOG.md`](../CHANGELOG.md): move the entries under `[Unreleased]` that the release
   contains into the version's section (for the first release, into `[0.1.0]`, since nothing has been
   published); reconcile that section's "Known limitations" with them (the HTTP entry in particular); remove
   empty headings and the placeholder comments; replace "not published yet" with the release date
   (`YYYY-MM-DD`); leave an empty `[Unreleased]` section on top.
10. **Dry runs** of section 6 on the release commit, without `--allow-dirty`.
11. **Licence texts and names** of section 2 are settled and committed.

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
   time, each after the previous one appears on crates.io): `reins-protocol`; `reins-core`; `reins-mcp`,
   `reins-models`, `reins-sqlite`, `reins-tools` (any order among them); `reins-coding` (it depends on
   `reins-tools` and has `reins-models` as a dev-dependency, so both must be published first); then `reins` and
   `reins-runtime`.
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
the conformance suite) before it got an `include` list; with it, 7.

| Crate | Files | Packaged size (compressed) |
|---|---|---|
| `reins-protocol` | 29 | 711.6 KiB (164.1 KiB) |
| `reins-core` | 51 | 945.5 KiB (214.6 KiB) |
| `reins-models` | 22 | 396.7 KiB (97.3 KiB) |
| `reins-tools` | 29 | 563.1 KiB (136.9 KiB) |
| `reins-sqlite` | 12 | 204.8 KiB (54.5 KiB) |
| `reins-mcp` | 20 | 304.3 KiB (78.0 KiB) |
| `reins-coding` | 35 | 606.4 KiB (147.4 KiB) |
| `reins-runtime` | 42 | 713.5 KiB (171.6 KiB) |
| `reins` | 7 | 91.7 KiB (28.5 KiB) |

**`cargo package --workspace --allow-dirty`** (with `CARGO_TARGET_DIR` in a scratch directory): every crate
packaged and verified, the crates that depend on unpublished members against a local overlay registry that
cargo builds from the packages themselves; it ended with `Verifying reins-runtime v0.1.0` and `Finished`
after 3 min 11 s. The only warnings: `ignoring test 'fixtures'` and `ignoring test 'plan_examples'` of
`reins-protocol`, whose tests read the fixtures that the package leaves out on purpose. The packaged tests of
the other crates also read files of the repository (fixtures, scenarios, workers of other languages); they
run from the repository, not from an unpacked crate.

**`cargo publish --workspace --dry-run --allow-dirty`**: the same packaging and verification, then, in this
order, `Uploading reins-protocol`, `reins-core`, `reins-mcp`, `reins-models`, `reins-sqlite`, `reins-tools`,
`reins-coding`, `reins`, `reins-runtime`, each followed by `warning: aborting upload due to dry run`; exit
status 0. A dry run does not check name ownership, so it does not show that `reins` is taken (section 2).

**Minimum Rust versions** (`--locked`, scratch target directory): 1.85.0 checks `reins-protocol`,
`reins-core` and `reins-mcp`; 1.88.0 checks `reins-models`, `reins-tools`, `reins-coding` and `reins` with its
default features; 1.89.0 checks the workspace with all features. With 1.85.0, `reins-models`, `reins-tools` and
`reins-coding` stop at `rustc 1.85.0 is not supported by the following packages: globset@0.4.22 requires rustc
1.88, icu_collections@2.4.0 requires rustc 1.88, …`, which is why their `rust-version` is now 1.88 (it was the
workspace's 1.85).

**Python** (`python -m build --outdir <scratch> .` in a copy of the files of `bindings/python` that git does not
ignore):
`Successfully built reins-0.1.0.tar.gz and reins-0.1.0-py3-none-any.whl`, with no warning. Before this step
setuptools warned that `project.license` as a TOML table is deprecated and unsupported from 2027-02-18; the
license is now the SPDX string and the build requires setuptools 77 or later. Contents:

* wheel (113.7 kB): the 18 modules of `reins`, `reins/py.typed`, the 7 schemas in `reins/schema/` and the
  `dist-info` files (`License-Expression: MIT OR Apache-2.0`, the project URLs and classifiers). No tests, no
  caches.
* sdist (177.2 kB): `pyproject.toml`, `README.md`, `PKG-INFO`, `setup.cfg`, `src/` with the same modules,
  `py.typed` and schemas, and `src/reins.egg-info/`. It also holds the 13 `tests/test_*.py` modules, which
  setuptools adds to every sdist by default, without the helpers and workers they import, so they do not run
  from the sdist. Harmless; a `MANIFEST.in` in `bindings/python` with the line `prune tests` would drop them
  (not added yet).
* `twine check --strict`: `PASSED` for both. The wheel installed with `pip install --no-index` into a fresh
  Python 3.12 environment and the sdist with `pip install` (which fetched setuptools from PyPI to build it);
  `import reins, reins.aio, reins.worker, reins.tools, reins.coding` worked in both, and `py.typed` and the
  schemas are package resources of the installed wheel.

**npm** (`npm pack --dry-run` in `bindings/typescript`): `prepack` ran `tsc -p tsconfig.build.json`, then
`package: reins@0.1.0`, `package size: 115.4 kB`, `unpacked size: 507.2 kB`, `total files: 38`: `README.md`,
`package.json` and 36 files under `dist/`, one `.js` and one `.d.ts` for each of the 18 sources in `src/`, and
nothing else. A real `npm pack --ignore-scripts --pack-destination <scratch>` tarball installed into an empty
scratch project with `npm install --offline <tarball>` (the package has no dependencies); `reins`,
`reins/worker`, `reins/tools`, `reins/coding` and `reins/package.json` imported, and a TypeScript consumer
using `Client`, `script`, `serve`, `editing` and `repair` type-checked against the installed declarations
(`tsc --strict --module nodenext`). `test/package.test.ts` checks the same through a symbolic link to the
package on every `npm test`; this dry run added the tarball and the install. `npm install --package-lock-only`
left `package-lock.json` unchanged.

**Go**: in `bindings/go`, `go mod tidy -diff` printed nothing, `go build ./...` and `go vet ./...` passed, and
`go.mod` names `github.com/aryehlev/reins/bindings/go`, which matches the remote `origin`
(`https://github.com/aryehlev/reins`). The subdirectory tag was tried end to end on a scratch clone (the
repository itself got no tag): the clone was tagged `bindings/go/v0.1.0`, git was pointed at it with a
throw-away `url.<clone>.insteadOf` configuration, and an empty module ran
`GOPROXY=direct go get github.com/aryehlev/reins/bindings/go@v0.1.0`: `go: added
github.com/aryehlev/reins/bindings/go v0.1.0`, resolved from `refs/tags/bindings/go/v0.1.0` with
`"Subdir":"bindings/go"`. The module zip held 54 files, the 7 embedded schemas among them, and a program
importing `reins`, `reins/coding` and `reins/tools` built and ran.

## 7. Package metadata

What the manifests declare, and where to change it. The metadata of all packages agrees on: version 0.1.0,
licence `MIT OR Apache-2.0`, repository `https://github.com/aryehlev/reins`, keywords `agent`, `coding`,
`harness`, `sdk`, `llm`.

* `Cargo.toml` (`[workspace.package]`, inherited by every crate): version, edition, `rust-version` 1.85,
  licence, repository, homepage, keywords, categories (`development-tools`). Each crate sets `description` and
  `readme`; `reins-models`, `reins-tools`, `reins-coding` and the facade set `rust-version` 1.88,
  `reins-sqlite` and `reins-runtime` 1.89. `reins-protocol` and the facade have `include` lists.
* `bindings/python/pyproject.toml`: `license` as an SPDX expression (setuptools 77 or later), keywords,
  classifiers (development status alpha, Linux, typed), project URLs (home page, repository, documentation,
  changelog). `requires-python = ">=3.10"`, no dependencies.
* `bindings/typescript/package.json`: keywords, home page, issues, repository with `directory`, `license`,
  `engines.node >= 22.18`, `main` and `types` for tools that do not read `exports`, `exports` for `.`,
  `./worker`, `./tools`, `./coding`, `files: ["dist", "README.md"]`, no dependencies.
* `bindings/go/go.mod`: module path and `go 1.24`; the module has no dependencies.

The READMEs of the Python and TypeScript packages link to files of the repository with relative paths (for
example `../../protocol/README.md`). PyPI does not rewrite relative links, so they do not work on the PyPI
page, and they may not work on the npm page either. Rewriting them as absolute links to the repository is a
choice for the owner.
