# reins-tools

Repository tools for the Reins runtime: workspaces on real directories, the tools a coding harness
needs (`workspace.*`, `git.*`, `exec.run`, `check`), a subprocess executor with isolation levels
that are detected at runtime, check profiles, and verified diffs that a host can apply to its own
checkout after checking every base hash.

Everything here plugs into the extension points of `reins-core`: `DirWorkspaces` is a
`WorkspaceProvider`, `DirWorkspace` a `Workspace`, and every tool a `Tool`. The tools use two
default methods core's `Workspace` gained for them: `read_limited` (read part of a large file) and
`as_any` (reach the `DirWorkspace` behind a `dyn Workspace`, to see a symbolic link as a link).

| Module | What it is |
|---|---|
| `workspace` | `DirWorkspaces` (provider of `local` and `disposable` workspaces, with `remove_run`, `collect_garbage` and `run_dir`, the directory of one run's copies, which a sandbox may make writable for that run alone), `DirWorkspace`, `WorkspaceOptions`, `GcReport`. |
| `tools` | `ReadTool`, `ListTool`, `SearchTool`, `DiffTool`, `WriteTool`, `ApplyPatch`, `ForkTool`, `DiscardTool`, `GitStatus`, `GitDiff`, `GitLog`, `GitShow`, `ExecTool` (`ExecRule`), `CheckTool`, `CheckList`, and `Toolbox`, which builds them together. |
| `exec` | `Executor`, `ExecConfig`, `Command`, `Output`, `ExecError`. |
| `profiles` | `CheckProfile`, `PassRule`, `Counts`, `Detection`, `detect`, `prefix`, `parse_counts`. |
| `verified` | `VerifiedDiff` (`check`, `apply_to`, `revert_from`; section 5.6 of the protocol, strictly), `fetch` (read a run's diff artifact from an `Engine`). |
| `artifacts` | `ArtifactSink`, `StoreArtifacts` (tools store full logs and diffs in the engine's store). |
| `vdiff` | The verified diff format: produce, parse, apply (text, git extended headers, renames, modes, symbolic links, binary literals). |
| `path`, `filter`, `objects` | Path confinement, ignore rules, the content-addressed object store (partitions, use markers). |

## Wiring it into an engine

```rust
use std::sync::Arc;
use reins_core::engine::Engine;
use reins_core::store::{MemoryStore, Store};
use reins_protocol::common::{EffectClass, WorkspaceKind};
use reins_tools::{CheckProfile, CheckTool, Counts, DirWorkspaces, Executor, StoreArtifacts, Toolbox};

let store: Arc<dyn Store> = Arc::new(MemoryStore::new());
let executor = Arc::new(Executor::new());
let workspaces = DirWorkspaces::builder("/var/lib/my-harness/workspaces")
    .executor(executor.clone())
    .build()?;
let checks = CheckTool::new(executor.clone()).profile(
    CheckProfile::new("tests", &["python3", "-m", "unittest", "-q"]).counts(Counts::Unittest),
)?;
let toolbox = Toolbox::new(executor.clone())
    .artifacts(StoreArtifacts::new(store.clone()))
    .checks(checks);

let mut builder = Engine::builder()
    .store(store)
    .workspaces(Arc::new(workspaces))
    .isolation(&executor.available().await); // none and process; sandbox needs a launcher (below)
for tool in toolbox.tools() {
    builder = builder.tool(tool);
}
let engine = builder /* .controller(..).model_provider(..) */ .build()?;

// The task names the checkout; the run works on a private copy.
let workspace = DirWorkspaces::spec(
    WorkspaceKind::Disposable,
    std::path::Path::new("/home/me/project"),
    vec![EffectClass::FsRead, EffectClass::FsWrite, EffectClass::Exec],
);
```

When the run ends, `result.diffs[0]` names the verified diff of the workspace. The host reads it
and applies it to its checkout:

```rust
let verified = reins_tools::fetch(&engine, &run, &result.diffs[0]).await?;
verified.apply_to(std::path::Path::new("/home/me/project"))?; // stale_revision if anything changed
```

`tests/exit.rs` is this flow end to end: a Python repository with a failing test, a disposable
workspace, a scripted controller and model, `workspace.apply_patch` → `check` → `finish` with
`verify.require`, and the original checkout byte-identical afterwards.

## Workspaces

`DirWorkspaces` keeps its state under one directory (the *state directory*): an object store
partitioned by root, shared by the runs; per run, a marker for every revision it uses; per
workspace, its metadata and, for disposable workspaces and forks, the copy. A provider over the
same state directory in another process reopens a run's workspaces (`OpenWorkspace::reopen`),
forks included.

```text
<state>/roots/<key>/objects/<xx>/<sha256 rest>   file contents, by digest
<state>/roots/<key>/revisions/<revision>.json    manifests (path -> kind, digest, size)
<state>/roots/<key>/lock                         the partition's lock (garbage collection)
<state>/runs/<run>/root                          the key of the run's root
<state>/runs/<run>/revisions/<revision>.json     use markers: the revisions the run keeps
<state>/runs/<run>/workspaces/<id>/              meta.json, tree/ (copies), modes.json
<state>/runs/<run>/opening/<id>                  lock: one open at a time puts a workspace in place
<state>/claims/<run>                             lock: the run's identifier is claimed for a start
<state>/trash/                                   released runs on their way out
```

The key of a partition is the first 32 hexadecimal digits of the SHA-256 of the root's canonical
path (the original directory for a disposable copy; a fork's and a workspace opened from a
revision are their origin's; `none` without a root). Identifiers are percent encoded to one file name
each: lowercase letters, digits, `_` and `-` stay, everything else becomes `%XX`, capital letters included
(`Fix-1` is `%46ix-1`), so that two runs whose identifiers differ only in case have directories of their
own also where the file system folds names (NTFS and APFS by default). A name whose encoding would
exceed 255 bytes is `%%` followed by the SHA-256 of the identifier (64 hexadecimal digits), so long
identifiers never collide with short ones. The metadata of a workspace names its run: a directory that
turns out to hold another run's workspace is never cleared, reused or reopened (`internal`). Objects, manifests
and metadata are written to a temporary file that is flushed to disk and renamed into place, and
the directory is flushed after the rename (Unix), so what the state directory holds survives a
crash of the operating system or a power cut as a durable run journal does; a change of a
workspace flushes its files and the directories it touched the same way. Kinds other than
`local` and `disposable` go to an optional fallback provider (`DirWorkspacesBuilder::fallback`,
for example `MemoryWorkspaces` for `x_memory`) or fail with `isolation_unavailable`, `data.reason`
`workspace` (`errors::workspace_unavailable`, revision 1.4), so the engine reports the workspace
as what is unavailable.

* **`local`** works in place on `root`.
* **`disposable`** copies the content of `root` into `<state>/runs/<run>/workspaces/<id>/tree`
  and works there. The original is never written. Ignored files (build output, `node_modules`)
  are not copied unless `options.copy_ignored` is true; files git tracks are copied even when an
  ignore rule matches them (see *Tracked files* below). Entries that do not count as content
  because their names cannot be represented (files, links and directories) are copied too, so
  commands in the copy see the same tree; `DirWorkspace::skipped()` lists them. Symbolic links
  that point into the original are rewritten to point into the copy; links elsewhere are kept as
  they are.
* **`.git` in disposable copies**: when the root has a `.git` directory and `git` is installed,
  the copy gets its own repository: `git clone --local --no-checkout` (objects are hard-linked,
  which git never modifies in place), its `origin` remote removed, the content copied over, and
  the index reset to `HEAD`. History, branches and uncommitted changes are therefore visible to the
  git tools in the copy; changes that were *staged* in the original show as unstaged. With
  `options.git = "none"`, or without git, the copy has no git data.
* **Forks** (`Workspace::fork`, the `workspace.fork` tool) are disposable copies of a workspace's
  current content, made the same way; the fork's revision is checked to equal its parent's.

Specification options (`task.workspace.options`), stored with the workspace so a reopened
workspace computes revisions under the same rules:

| Option | Type | Default | Meaning |
|---|---|---|---|
| `ignore` | array of strings | `[]` | Extra `.gitignore` lines. |
| `default_ignores` | bool | `true` | Ignore `.git`, `target`, `node_modules`, `__pycache__`, `.venv` (as directories anywhere). |
| `gitignore` | bool | `true` | Honour `.gitignore` files (nested ones too, as git does; no global or `info/exclude` rules). |
| `copy_ignored` | bool | `false` | Copy ignored files into a disposable workspace. |
| `git` | `"clone"` / `"none"` | `"clone"` | Git data of disposable copies. |
| `keep` | array of paths | `[]` | Files that count as content even when an ignore rule matches them. Filled in from `git ls-files` when the workspace is opened (see *Tracked files*). |

Unknown options fail with `validation_failed` (stage `config`).

**Content** is every regular file and symbolic link the ignore rules admit, plus the files in
`keep`; `.git` never counts. Directories count only through their files. Entries whose names
cannot be represented exactly (not UTF-8, control characters, backslashes, trailing whitespace, or
a first name such as `c:notes.txt` that a verified diff's applier reads as a drive prefix)
and special files (named pipes, sockets, devices) are skipped; `DirWorkspace::skipped()` lists what
the last scan skipped.

**Special files are never waited on.** Opening a named pipe for reading waits until something
writes to it, so no read of a workspace opens a path that is not a regular file: it is checked
first, opened without waiting (`O_NONBLOCK`) and checked again on the open handle, so a pipe
swapped in meanwhile is caught as well. A direct read, digest or change of such a path (also
through a link that leads to it) fails at once with `validation_failed`, `data.reason`
`not a regular file` and `data.file` the path; `workspace.read` and `workspace.write` add
`data.path` `/path`. Listings, revisions, diffs, disposable copies and forks leave such files out
(`skipped()` names them), `workspace.search` counts them in `files_skipped`, and
`VerifiedDiff::check`/`apply_to` refuse a checkout whose file is one. The walk reads the
`.gitignore` files itself, the same way: one that is a named pipe, socket or device is skipped
and never opened, one that is a symbolic link is content but its target is not read as rules (as
in git), and one larger than 100 MiB is not read.

**Tracked files.** git's ignore rules apply only to untracked files: a file that is committed
stays tracked even when a later `.gitignore` line matches it, and the project's checks read it.
When the root has a `.git` directory, `git` is installed and `options.git` is `"clone"`, opening a
`local` or `disposable` workspace asks `git ls-files` for the tracked files and adds those that
the ignore rules would leave out to `keep`, so they count as content (and are copied into a
disposable workspace). git runs with hooks, fsmonitor and the user's and system's configuration
disabled. Without git, or when it fails, nothing is added.

**Changes cannot hide files.** A change is refused, and undone, when a file it writes would not
count as content afterwards, or when a file that counted before and that the change does not
delete would stop counting (an edit of `.gitignore` that excludes existing files). Otherwise the
revision and the diff would miss state that commands and checks still see. The error is
`validation_failed` with `data.files`.

**Revisions** are content-addressed: `rev_` followed by the SHA-256 of the canonical manifest
(every path with its kind — file, executable file or link — and the SHA-256 of its content).
Equal revision identifiers mean identical content, in any workspace, run or process. They are
computed incrementally: a file is hashed again only when its size, modification or change time,
inode or mode changed, or when it was modified within two seconds of being hashed (a change in the
same timestamp tick could otherwise go unnoticed). The cache is kept in memory, so the first
revision after a restart hashes every file once.

**Snapshots**: every file content a workspace sees while computing a revision is stored in the
partition of its root, then the manifest, then the run's marker (in this order, each durable), so
`Workspace::diff`, `Workspace::read_at` and `Workspace::list_entries` work from any revision the
run has seen, or another run of the same state directory over the same root has seen —
including after a restart and across forks. A revision of a run over another root is
`not_found` (`data.revision`), even though it is in the state directory. Revisions stored before
the partitions (per-run `objects/` of an older state directory) are still read. A snapshot holds
the partition's lock shared from its first object to its marker; so do reads at a revision.

**Revision sources** (`OpenWorkspace::source`, a revision of another run): the opening run checks
that the source run (or itself) marks the revision, writes its own `root` file and marker first,
then writes the content from the store into a temporary directory under the workspace's
directory and renames it to `tree`; the metadata comes last. A crash at any point leaves either
nothing the run uses or a workspace that opens again; a garbage collection in between finds the
revision marked and keeps its objects.

**Opening a workspace.** Several processes may share one state directory, so an open that puts content in
place takes two kinds of lock files:

* The *claim* of the run (`WorkspaceProvider::claim`), which the engine takes for a `start` before it opens the
  run's workspace and holds until the run is stored. A second process asked to start the same run waits, then
  finds the run. Whatever an open finds under the claim was therefore left by a start that did not finish, and is
  cleared. The file is outside the run's directory, so releasing the run leaves the claim alone, and it is removed
  with the claim. With a fallback provider the claim covers both.
* The *opening* lock of the workspace, which every open that writes content (a first open, a fork, an open from a
  revision) holds from its first write to the metadata. Forks need no claim: only the process that holds the run's
  lease makes them, and a fork clears what a crash left under its identifier.

Both waits are asynchronous (they occupy no thread) and short: after about 5 s (`OPEN_WAIT`) they end with an
`internal` error that is `retryable`, because the holder may be copying a large repository or may be stopped. An
open that fails removes what it placed before it returns. When a start's open fails, the run's directory goes too,
so a start that failed keeps nothing on the disk; an open from a revision keeps the run's marker of it, because the
engine stores a child run before it opens its workspace. An open that is given up (its future is
dropped, for example at a tool call's deadline) stops after the step it is in: the git command, copy or scan runs
to its end, holds the lock until then, and what was placed is removed. Of a first open that is given up only the
run's directory with the empty lock file stays. While such an open is still at work, the run is not released:
`release_run` fails with an `internal` error that is `retryable`, because what the open writes afterwards would come
back under the run's name. (The runtime's sweeper tries again at its next round.) A snapshot takes no such lock,
so one that nobody waits for (of a `revision` call, or the first step of a fork) may end after the release. It then
fails: a use marker is written only into a run's directory that is still there. Nor does a change, which then fails
too: directories are created only below a root that is still there.

A fork takes a snapshot of its source, which can take long, waits for the lock, and only then clears what it finds.
`Workspace::fork_confirmed` asks the engine before the first step and again before the last one whether it still has
the run, so that an engine that was stopped meanwhile does not clear the fork of the run's new owner.

**Retention.** `WorkspaceProvider::discard` (and the `workspace.discard` tool) stores a tombstone
in the workspace's metadata (the revision it had), then deletes its copy; repeating it finishes
the removal, and the workspace then reopens as a `DiscardedWorkspace` whose operations fail with
`not_found` and `data.workspace`. A local workspace's directory is never touched.
`WorkspaceProvider::release_run` (`DirWorkspaces::remove_run`) renames the run's directory into
`<state>/trash`, flushes both directories, then deletes it (`Ok(true)`; `Ok(false)` when the run
had nothing left to release); what a crash leaves in the trash is deleted by the next provider
start or the next collection. `DirWorkspaces::collect_garbage` (blocking) first reads every
marker of every run with no lock held (a marker is named by its revision, whose identifier is
the digest of its content, so what it names never changes), then takes the partitions one at a
time: it takes a partition's lock exclusively without waiting (a partition in use is skipped and
counted in `GcReport::busy`), reads the markers written since, deletes the manifests and objects
no marker names and the temporary files of interrupted writes, and releases the lock before the
next partition. A snapshot therefore waits at most for the deletions of its own partition, never
for the reading of the markers. Nothing a live run marks, and nothing a snapshot or a source
open is writing, is ever deleted. `DirWorkspaces::collect_garbage_if_pending` collects only when
the provider may have garbage: after it starts (what crashes and other processes left), after a
`remove_run` that removed something, and after a collection that failed or found a partition
busy. The host decides when: the runtime releases a run when its retention period is over and
collects (through `collect_garbage_if_pending`) in the same sweep.

**Confinement**: paths are relative, use `/`, and are normalized; empty paths, NUL, backslashes,
absolute paths (also `C:`), `..` that leaves the root, and paths inside `.git` fail with
`validation_failed` (`data.file` names the path). Symbolic links are resolved the way the
operating system resolves them, component by component (at most 40 links): a `..` after a link
applies to where the link leads, not to the path as written. Where a path finally leads must lie
inside the root and outside `.git`; a link on the way may pass through other directories, as long
as the end is inside. A path that leaves the root through a link fails with `validation_failed`
("leaves the workspace through a symbolic link").

Changes are stricter:

* a change names the paths it writes exactly: an entry whose path goes through a symbolic link
  (`link/file.txt` where `link` is a link) is refused ("name the path it leads to instead"), and so
  is replacing a link with a file by writing through it;
* a link a change creates must have a relative, non-empty target, and must resolve inside the root
  against the workspace *as it will be after the change* (links the same change creates or removes
  included), so no combination of new and existing links can lead out;
* two entries that land on the same location, an entry beneath a file or link of the same change,
  and an entry that would replace a directory are refused;
* before a file is staged, the directory it goes into is resolved by the operating system again
  and must still lie inside the root.

All of this is checked before anything is written. The same rules apply to
`VerifiedDiff::apply_to` on a host's checkout. Resolution and use are separate system calls, so a
process that swaps a directory for a link in between can still win the race; the workspaces
protect against a model's paths, not against a hostile process on the same machine.

**Changes** (`write`, `apply_diff`, `revert`) take the workspace's lock, check every expected base
hash first (`stale_revision` with `data.paths` and `data.actual`, nothing changed), compute the
complete result in memory (every hunk must apply, otherwise `validation_failed` and nothing
changes), stage every new file in a temporary file beside its destination, rename them into
place, and delete last. Bytes are never decoded: non-UTF-8 text, binary files and large files
round-trip exactly. A diff with verification lines must also produce the result digests it
states. A failure between two renames (a full disk) can leave a change partly written; the error
says so (`internal`).

## Tools

| Tool | Effects | Idempotent | Isolation | Notes |
|---|---|---|---|---|
| `workspace.read` | `fs.read` | yes | `none` | `path`, `start_line`/`end_line`, `max_bytes` (64 KiB default, 1 MiB max), `revision` (read the file as it was at a revision of the workspace's root, of this run or another run of the state directory). Text as UTF-8, other files base64. Returns the file's digest, usable as `base_hash`. Of a file over 16 MiB only the first 16 MiB are read (memory stays bounded): lines are counted within them, `total_lines` is left out and `truncated` is set when the selection reaches the end of what was read; the digest is still that of the whole file. |
| `workspace.list` | `fs.read` | yes | `none` | `glob` (no `/`: file names; with `/`: whole paths, `**` crosses directories), `max_entries`, `revision` (list a revision instead of the current content), `details` (adds `entries` with each file's `kind` — `file`, `executable` or `link` — and `size`, read from metadata or the manifest without opening any file). Ignore rules apply. With `revision` or `details` at most 100 000 files are looked at. |
| `workspace.search` | `fs.read` | yes | `none` | `pattern` (Rust regex) or `literal`, `case_insensitive`, `glob`, `context` (0–20 lines), `max_matches`. Ignored files, binary files, files over 4 MiB (a larger file is never loaded) and paths that are not regular files (a link to a named pipe, never opened) are skipped. |
| `workspace.diff` | `fs.read` | yes | `none` | The verified diff from `from` (default: the workspace's base revision; any revision of the workspace's root, in this run or another run of the state directory); inline up to `max_inline_bytes`, whole as an artifact. |
| `workspace.write` | `fs.write` | no | `none` | `path`, `content` (null deletes), `encoding` (`utf-8`/`base64`), `base_hash` (required: current digest, or null for a new file). |
| `workspace.apply_patch` | `fs.write` | no | `none` | Exactly one of `patch`: a unified diff (plain, git format, or a verified diff), or `diff_ref` (revision 1.4): `{"run": <child>, "ref": <DiffRef.ref>}`, the diff of a child run this run joined, applied only when none of its files changed here since the child's base revision (see below). For `patch` it declares `paths()` (both sides of renames) and `patch()`, so approvals bind to the base hashes. |
| `workspace.fork` | `fs.read` | yes | `none` | Needs the engine's fork registry (`ToolCall::forks`). |
| `workspace.discard` | `fs.write` | yes | `none` | Discards the workspace the call addresses (a fork or another workspace of the run, never its default: `validation_failed`, `data.reason` `default_workspace`). Arguments `{}`, output `{"discarded": id}`; a repeat succeeds. Needs the engine's registry (`ToolCall::discards`). |
| `git.status`, `git.diff`, `git.log`, `git.show` | `fs.read`, `exec` | yes | `process` | Read-only; see below. |
| `exec.run` | configurable (default `fs.read`, `fs.write`, `exec`) | no (configurable) | configurable (default `process`) | Only argument vectors an `ExecRule` allows. |
| `check` | configurable (default `fs.read`, `exec`) | yes | configurable (default `process`) | Runs a check profile and returns evidence. |
| `check.list` | `fs.read` | yes | `none` | The available check profiles. |

Every tool has an input and an output schema (JSON Schema 2020-12); the tests validate every
output against its schema. Arguments are re-validated by the tools, so they are safe to call
directly.

`Toolbox::tools()` offers all of them; `workspace_tools()` the `workspace.*` tools;
`read_only_tools()` the tools that do not change the workspace (they may run commands);
`fs_read_tools()` the four that only read its content (`workspace.read`, `list`, `search`,
`diff`); `tools_declaring_only(&classes)` the tools whose declared effects are all among
`classes`.

**Base hashes and approvals.** `workspace.apply_patch` returns its patch from `Tool::patch` and its
paths from `Tool::paths`, so the engine stores the patch as the approval's `patch_ref`, binds the
approval to the digest of every touched file (`base_hashes`), and passes those digests to the call
(`ToolCall::base_hashes`). The tool applies the patch only on exactly that content
(`stale_revision` otherwise). The engine itself already refuses an *allow* when a bound file
changed while the request was pending (`request_not_pending`, `invalidated`).

**The diff of a child run (`diff_ref`, revision 1.4; children C11).** A parent applies the
diff a joined child produced with `{"diff_ref": {"run": <the child's run ID>, "ref": <the ref of
a DiffRef of its result>}}`. The tool reads it through its artifact sink,
`ArtifactSink::joined_diff`; `StoreArtifacts` (the sink the runtime and `reins-coding` already
pass) reads it from the engine's store, and refuses with `validation_failed` (`data.stage`
`input`, `data.path`, `data.reason`): `not_joined` at `/diff_ref/run` when the run is not a child
the calling run has joined, `unknown_diff` at `/diff_ref/ref` when the child's result lists no
such diff, `not_a_diff` when the artifact is missing, does not have the digest the `DiffRef`
names, is not UTF-8 text or does not parse, and `too_large` (`data.limit`, `data.size`) past
`MAX_JOINED_DIFF_BYTES` (16 MiB, the size of one message line, which also bounds an inline
`patch`; a constant, not a setting). A sink that does not implement the method (the default)
gives `tool_failed`, as does a tool built without a sink.

The diff leads from the child's base revision, the parent's revision at the spawn. When the
parent's workspace moved on since, the tool diffs it against that revision: if a file the diff
touches (both sides of a rename) changed, the call fails with `stale_revision`, `data.paths` (the
overlap, sorted), `data.expected` (the base revision) and `data.actual` (the current revision),
and nothing changes. A file both sides changed is a conflict even when the changes are equal, and
a workspace that cannot diff against the base revision (another root) reports every touched
path. The controller resolves a conflict, for example with a child spawned from the current
revision that merges both versions. Otherwise the patch applies bound to the touched files'
digests at the base revision (read from the revision's manifest, or `Workspace::read_at` for
other workspaces). Revisions are content-addressed across the runs of a state directory, so a
parent whose workspace did not change since the spawn gets exactly the child's revision.

*Resolved before the policy.* The tool declares the reference with `Tool::patch_ref`, and the
engine (reins-core, `engine/diff_ref.rs`) resolves it before the policy is asked, with the same
checks and refusals (`not_joined`, `unknown_diff`, `not_a_diff`, `too_large`) and the same overlap
check (`stale_revision` with `paths`, `expected` and `actual`): a conflicting call is refused
without an approval and nothing runs. Afterwards the call is a patch like any other: the policy
sees the diff's paths (`Tool::patch_paths`, this tool's own parser), so a rule with `paths`
applies to it; an approval names the diff as its `patch_ref` (stored in the parent) and is bound
to the digest each touched file has (`base_hashes`); and the tool receives the text in
`ToolCall::patch` and applies it bound to those digests. A call that reaches the tool without
`ToolCall::patch` (built with `ToolCall::for_test`, or by an engine that does not resolve
references) is resolved here through the artifact sink, as described above.

**Reconciliation.** The two writing tools are not idempotent; after an interruption between the
change and its record, the engine asks them what happened:

* `workspace.write`: the file has the digest of the new content → applied (the result is rebuilt,
  with `reconciled: true`); it still has the base digest → not applied; otherwise unknown.
* `workspace.apply_patch`: every touched file still has its recorded base digest → not applied;
  otherwise the patch is reversed on the current content, and if that yields exactly the base
  digests and the patch turns it back into the current content → applied; otherwise unknown
  (someone else changed the files). A symbolic link is compared as a link (the digest of its
  target text), never through it, the same way `Workspace::hash` reports it.
  With `diff_ref` the engine resolves the diff again (it is immutable) and the call is
  compared the same way, against the digests it was bound to; without the engine's text the
  tool reads the diff through its sink and compares against the touched files' digests at its
  base revision.

`tests/exit.rs` breaks the store at each of the run's writes in turn (refused, and taking effect
without the engine learning of it) and checks that the patch is applied exactly once and the
result is identical every time.

**Git tools** run `git` through the executor in the workspace directory with the user's and the
system's git configuration ignored (`GIT_CONFIG_GLOBAL=/dev/null`, `GIT_CONFIG_NOSYSTEM=1`), no
pager, `--no-ext-diff --no-textconv`, no fsmonitor, no hooks (`core.hooksPath=/dev/null`), no
signature checks in logs, `GIT_OPTIONAL_LOCKS=0` and literal pathspecs. The repository's own
configuration (`.git/config`) can still name *filter drivers* (`filter.<name>.clean`, `smudge`,
`process`) that git would run as commands for `git status` and `git diff`; every driver the
configuration names is neutralized for each call (`-c filter.<name>.clean= -c …smudge= -c
…process= -c …required=false`). This is a list of known ways git runs programs, not a security
boundary: the tools declare the `exec` effect, and a policy should treat them like any command.
Revision arguments that start with `-` are refused. Without `git` installed they fail with
`isolation_unavailable` (`data.program` = `git`); in a workspace without git data with
`tool_failed`.

**`exec.run`** takes an argument vector (never a shell line). An `ExecRule` is an exact prefix
(`argv`) and whether further arguments may follow (`extra_args`); a vector no rule allows fails
with `validation_failed` and nothing runs. A program written as a relative path with a `/`
(`./gradlew`, `bin/test`) is resolved inside the workspace, relative to the call's `cwd`, under
the confinement rules above, and must be a file; a bare name (`cargo`) is looked up in `PATH`. The
same holds for the commands of check profiles. A non-zero exit is a result (`exit_code`), not an error.
The ends of stdout and stderr (16 KiB each by default) come back inline; when they were cut, the
whole captured output is a `log` artifact.

**Artifacts.** `ToolCall` carries no artifact store, so tools that produce artifacts (`check`,
`exec.run`, `workspace.diff`, `workspace.apply_patch`) are given an `ArtifactSink` when they are
built. `StoreArtifacts` writes into the engine's own `Store` the way the engine stores its own
artifacts: content-addressed and before the event that references them, so a call executed again
after a restart produces the same references, and they are readable through `Engine::artifact`.
Artifacts are best effort: when storing one fails, the reference is left out and the inline part
of the result is unchanged.

## Checks

A *check profile* is a named command: `argv`, a workspace-relative `cwd`, a pass rule
(`exit_zero`, or `exit_zero_and_empty_stdout` for listers such as `gofmt -l`), a test-count parser
(`cargo`, `unittest`, `pytest`, `go`), a timeout and literal variables. `check {"name": …}` runs one
and returns evidence `{name, passed, summary, data}` whose name is the profile's, so
`verify.require` names profiles. `data` holds `argv`, `cwd`, `exit_code`, `signal`, `timed_out`,
`duration_ms`, `counts` (when the parser recognised the output), the last 2000 bytes of stdout and
of stderr, and `log`, the full output as an artifact.

Profiles are detected from the workspace's files (ignore rules applied) in the root and in
directories up to two levels below it; a marker below a directory that already has the same
ecosystem's marker belongs to that project. **Detection reads the workspace's base revision by
default** (`Detection::Base`): the files of the workspace's base revision, so files the run added
do not count and files it deleted or renamed count where they were. A marker file a model writes
during the run (a new `package.json` with `"test": "true"`) therefore neither adds a profile nor
replaces one that `verify.require` names. `Detection::Current` detects from the current files
instead, `Detection::Off` turns detection off.

| Marker | Profiles |
|---|---|
| `Cargo.toml` | `cargo.build`, `cargo.test`, `cargo.clippy` (`-D warnings`), `cargo.fmt` (`--check`) |
| `go.mod` | `go.build`, `go.test`, `go.vet` (all `./...`), `go.fmt` (`gofmt -l .`, passes when it lists nothing) |
| `pyproject.toml`, `setup.cfg`, `setup.py`, `pytest.ini`, `tox.ini`, `requirements.txt` | `python.test` (`python3 -m pytest -q`) |
| `package.json` | `npm.test` (`npm test`, `CI=true`); with `tsconfig.json` beside it `npm.typecheck` (`npx --no-install tsc --noEmit`) |

**Naming**: `<ecosystem>.<kind>` in the root, `<prefix>.<ecosystem>.<kind>` below it, where
`profiles::prefix` encodes the directory injectively, so two directories never share a profile
name: letters, digits and `-` stay, `_` becomes `__`, every other byte becomes `_` and two hex
digits, a leading `-` becomes `_2d`, and the directory's `/` becomes `.` (`services/api/go.mod` →
`services.api.go.test`, `dir with space/package.json` → `dir_20with_20space.npm.test`,
`a_b/Cargo.toml` → `a__b.cargo.test`). Protocol names cannot contain `:` or `/`, hence the dots.

Explicit profiles (`CheckTool::profile`, or `CheckTool::from_options` with
`{"detect", "profiles", "isolation", "timeout_ms"}` from configuration) are added to the detected
ones and replace a detected profile of the same name. `detect` is `"base"` (default), `"current"`,
`"off"`, or a boolean (`true` = `"base"`); in code `.detection(Detection::…)`, and `detect(false)`
still turns detection off. Several
profiles can be required and run in one run, one `check` call each.

Checks write build output and caches (`target/`, `__pycache__`, `.pytest_cache`); those are ignored
files, so the revision — and the evidence bound to it — is unaffected. Python profiles set
`PYTHONDONTWRITEBYTECODE=1`. A check that changes files that count makes its own evidence stale,
which is what it should do.

## The executor

`Executor::run` executes an argument vector with:

* **a scrubbed environment**: only `ExecConfig::inherit` (default: `PATH`, `HOME`, `LANG`,
  `LC_ALL`, `TZ`, `TMPDIR`) is taken from the parent, plus literal values from `ExecConfig::env`
  and the command. Names that look like credentials (`*TOKEN*`, `*SECRET*`, `*PASSWORD*`,
  `*PASSWD*`, `*CREDENTIAL*`, `*API_KEY*`, `*APIKEY*`, `*PRIVATE_KEY*`, `*ACCESS_KEY*`, `*AUTH*`,
  `*COOKIE*`, `*_KEY`, `KEY`) are refused everywhere, so a host credential never reaches a command.
  Toolchains installed outside the defaults (`CARGO_HOME`, `GOPATH`, …) must be inherited
  explicitly.
* a working directory the tools confine to the workspace, and **no stdin**;
* a **timeout** after which the command's whole **process group** is killed (`SIGKILL`); the group
  is also killed when the command exits, so background children neither survive nor hold the
  output open. A child that leaves the group on purpose (`setsid`, a daemon) is out of reach of
  the group kill; on Linux with a launcher it dies all the same at the `none` and `process` levels,
  because the launcher is a child subreaper (below), and `sandbox` contains it on its own. Without a
  launcher, and on macOS, it can outlive the command. On Windows the command's tree is in a
  kill-on-close job object instead (see Platforms);
* **output caps**: the first and last bytes of each stream up to `max_output_bytes` (8 MiB) with a
  `[... N bytes truncated ...]` marker;
* **cancellation** through core's `CancelToken` (the group is killed; `cancelled`). A caller that drops
  the future of `Executor::run` ends the command the same way, before the drop returns.

### The launcher

With `ExecConfig::launcher` set, every command starts through the **resident launcher**
(`reins_tools::launch`): a program that calls `reins_tools::launch::dispatch()` first thing in
`main` (the runtime binary does; an embedder points the setting at a binary of its own that does).
The executor starts `<launcher> --launch <its pid> [limits] [sandbox] -- <program> <args>` in a
process group of its own. The launcher

* leads its process group and stays resident while the command runs;
* sets `RLIMIT_CORE` so that neither it nor the command dumps core: 0, and on Linux 1, which also stops a
  `core_pattern` that pipes crashes to a handler (the kernel ignores 0 there); an unprivileged launcher that
  inherits a hard limit of 0 cannot raise it, so there such a handler still gets the crash;
* refuses to start anything (exit 125) when the process that started it is already gone;
* asks for its parent process every 100 ms (`getppid` through the standard library, the same code on
  Linux, macOS and the BSDs) and, when the parent is gone however it ended (`SIGKILL` included),
  kills its whole process group with `SIGKILL`: **a command never outlives the host process**;
* when the command ends, kills what is left of its group (Linux; elsewhere the executor's own kill of
  the group does that) and ends the way the command ended: the same exit code, or the same signal
  raised on itself, so `Output` reports the command's own status. Its own codes: 125 when it could not
  set up (one line on standard error says why), 127 when the program does not exist, 126 when it
  cannot be executed;
* on Linux, is a **child subreaper** (`PR_SET_CHILD_SUBREAPER`, through `rustix`): a descendant whose
  parent ends, such as a child that called `setsid` and outlived the shell that started it, is
  reparented to the launcher instead of to init. The launcher reaps those orphans as they end, and
  when the command ends, and before it kills its group because its parent is gone, it kills with
  `SIGKILL` every process that descends from it, in its group or not
  (`reins_tools::launch::end_descendants`, which walks `/proc` and opens each process as a pidfd
  before it signals it). At the deadline, on cancellation and when its caller goes away the executor calls `end_descendants` on
  the launcher before it kills the group, while the launcher still runs and adopts the orphans.
  Not reached: the descendants of a launcher killed outright by someone else (a signal to it or to its
  group that it does not survive; they are reparented above it), and a process that is not a
  descendant (one a daemon starts on the command's behalf). macOS has no subreaper.

Without a launcher (the default, `Executor::new()`) commands start directly as before: a command
that a killed host process leaves behind keeps running, `limits` are refused and `sandbox` is not
available.

**Crate API change (revision 1.4):** without a launcher, `Executor::available()` no longer lists
`sandbox`, even where `unshare` works; it used to. An embedder that wants the sandbox sets
`ExecConfig::launcher`. A tool that requires `sandbox` then fails with `isolation_unavailable` and
`data.reason` `machine`, as it does on a machine without user namespaces.

### Resource limits

`ExecConfig::limits` (`launch::Limits`, the runtime's setting `tools.limits`; `workers.limits` uses the
same type for worker processes) bounds every command. Every member is optional; unset means no
limit. They need a launcher (`Executor::with_config` refuses them without one).

| Member | Limit | Bounds | Platforms |
|---|---|---|---|
| `memory_mb` | address space (`RLIMIT_AS`), MiB | 16 to 1 048 576 | Linux, FreeBSD, NetBSD; refused on macOS (it does not enforce `RLIMIT_AS`), OpenBSD (it has none) and Windows |
| `cpu_seconds` | CPU time (`RLIMIT_CPU`), s | 1 to 2 592 000 | Unix; refused on Windows |
| `open_files` | open file descriptors (`RLIMIT_NOFILE`) | 16 to 1 048 576 | Unix; refused on Windows |
| `file_size_mb` | size of a written file (`RLIMIT_FSIZE`), MiB | 1 to 1 048 576 | Unix; refused on Windows |

Soft and hard limits are both set to the value (or to the current hard limit when that is lower),
so the command cannot raise them. A value out of bounds, or a member this platform cannot enforce,
is refused with `validation_failed` naming the member (`Limits::set`, `Limits::check(Platform)`).
The limits are set by a short exec stage (the launcher started again with `--limit-exec`, which
sets them on itself and replaces itself with the program), so they bind the command from its first
instruction but not the resident launcher. The number of processes (`RLIMIT_NPROC`) is not offered:
it counts every process of the user, not of the command.

### Isolation levels

`none` and `process` both get everything above (the executor never runs a command with less).

`sandbox` (Linux, with a launcher) additionally runs the command through
`unshare --user --map-root-user --net --mount --pid --fork --kill-child` (`exec::SANDBOX_ARGS`) and
the launcher's `--sandbox-exec` stage, which inside the new namespaces, before the program runs:

1. makes every mount private, so nothing below propagates to the host;
2. opens the command's writable directories (`Command::writable`; by default its working directory;
   `exec.run` and `check` pass the workspace root) before anything is hidden; `/` is refused;
3. remounts every mount that a path can reach read-only, keeping its `nosuid`, `nodev`, `noexec` and
   access-time flags; a mount under another one (systemd's automount points, for example) is out of reach for
   the command too;
4. mounts an empty `tmpfs` on the temporary directory (`TMPDIR` of the host process, or `/tmp`),
   on the home directory of the host process's user (`HOME`), which hides it (keys, credentials,
   shell history), on `/run` and `/var/run`, which hides the machine's and the users' runtime
   sockets (the session and system buses, systemd, container daemons, ssh and gpg agents; only the
   symbolic links at the top of `/run` are made again, `/run/current-system` on NixOS for example),
   and on the directory the command's `XDG_RUNTIME_DIR` names; the variables that name a session's
   sockets (`DBUS_SESSION_BUS_ADDRESS`, `DBUS_SYSTEM_BUS_ADDRESS`, `SSH_AUTH_SOCK`,
   `GPG_AGENT_INFO`, `XDG_RUNTIME_DIR`) are removed from the program's environment;
5. binds each writable directory back over itself, writable;
6. mounts a fresh `/proc` that shows only the sandbox's processes;
7. drops every capability (bounding, ambient, effective, permitted, inheritable) and sets
   `no_new_privs`;
8. returns to the working directory; one that is hidden is an error, unless the launch says that any directory
   will do (`launch::Sandbox::any_directory`, for a worker that only inherited it), and then the program starts
   in `/`.

So a sandboxed command has no network (only a loopback interface that is down), can write only its
writable directories and its private temporary and home directories (both empty at start and gone
when it ends), cannot read the host user's home directory, cannot reach the runtime sockets of the machine or
the session, cannot mount anything or gain privileges, and everything it starts ends when it ends, including children that called `setsid`. When a step fails, the stage prints one line and exits 125:
the command never runs with less than it asked for.

Whether `sandbox` works is detected by performing exactly that sequence once, through the launcher
with `true`, the configured limits and a scratch directory under the temporary directory
(`Executor::available`, which is what `EngineBuilder::isolation` should receive;
`Executor::sandbox_problem` says why not). When it does not, a command that requires `sandbox`
fails with `isolation_unavailable` (`data.isolation`, `data.reason` `machine`, and `data.tool` through
`ExecError::into_tool_error`) and nothing runs. Each tool of this crate that runs commands
(`exec.run`, `check`, the `git.*` tools) reports the levels at which it is contained through
`Tool::contained` (`Executor::contained`): the probed levels once known. The tools that run no
program keep the default (`None`: the engine's own levels).

## Verified diffs

A diff produced by a directory workspace starts with verification lines, then the git diff:

```text
reins-diff: {"version":1,"base_revision":"rev_…","revision":"rev_…"}
reins-file: {"path":"calc.py","base":"sha256:…","result":"sha256:…","base_mode":"100644","result_mode":"100644"}

diff --git a/calc.py b/calc.py
--- a/calc.py
+++ b/calc.py
@@ -1,2 +1,2 @@
 def add(a, b):
-    return a - b
+    return a + b
```

The body is what `git apply` accepts (tested in both directions, `git apply` and `git apply -R`):
`new file mode`/`deleted file mode`/`old mode`/`new mode` headers, symbolic links (mode `120000`),
`\ No newline at end of file`, empty files, and binary files as `GIT binary patch` literals with full
`index` lines. `VerifiedDiff` follows section 5.6 of the protocol exactly: `parse` reads the
format strictly (exactly the members of the verification lines, paths in strictly increasing
order, every line ending with a line feed, a section exactly where one is required, stored-only
zlib literals that decode to their size) and refuses a path with a segment that is `.git` or one of
its aliases (`path::is_git_alias`, see [Platforms](#platforms)) with `bad_path` before it reads the
sections; `apply_to(dir)` runs the algorithm of that section: the state of each path read without
following links, the base check (digest *and* mode; `stale_revision` with `data.paths` and
`data.expected`, the diff's base revision), every hunk at exactly its stated position (no fuzz),
the result check, and confinement of the result (no path beneath a file or link; link targets that
are UTF-8, hold no NUL byte, stay inside `dir` and have no segment that is `.git` or an alias of it),
all before anything is written; then it writes atomically per file. The writer refuses a path in
`.git` or one of its aliases again, as a second line of defence. Every other refusal is
`validation_failed` with `data.reason` `bad_format`, `bad_path`, `not_regular` or
`digest_mismatch` and `data.file`. `revert_from` applies the reverse diff with the same
algorithm. `tests/vdiff_strict.rs` plays every fixture of `protocol/fixtures/vdiff` both ways.
`workspace.apply_patch` keeps the lenient reader below.

The parser also reads plain unified diffs (with or without `a/` `b/` prefixes) and the output of
`git diff` (renames, mode changes, `index` lines, names in git's quoted form). Copies (`copy
from`/`copy to`, from `git diff -C`) and `Binary files … differ` lines (no content) are refused
with `validation_failed`.

## Limits

* Binary patches *written by git* use zlib compression (and deltas); this crate writes and reads
  only uncompressed (stored) literals, so `workspace.apply_patch` refuses a compressed git binary
  patch with `validation_failed`. Verified diffs of directory workspaces always use the readable
  form.
* The file-system race described under Confinement. The executor's sandbox makes the file system
  read-only and hides the host user's home directory, but every other path stays readable.
* Outside the sandbox, a command's child that calls `setsid` leaves the process group, so no group
  kill reaches it. On Linux with a launcher the launcher, a child subreaper, ends it when the command
  ends, at the deadline, on cancellation, when the caller goes away and when the host process is gone; it outlives a launcher
  that something else killed outright. Without a launcher, and on macOS, it can outlive the command,
  the launcher and the host process. In the sandbox it is ended with the rest (the sandbox has its
  own PID namespace).
* In the sandbox, a Unix socket on another readable path (outside `/run`, `/var/run`, the
  temporary, home and session runtime directories) stays reachable: connecting to a socket is not a
  write. Programs that need something under `/run` (the setuid wrappers of `/run/wrappers`, the
  stub resolver's `resolv.conf`) find it missing. The private temporary directory and home
  directory are `tmpfs` bounded only by the kernel's default (half the memory) and by
  `limits.file_size_mb` per file. Programs installed under the hidden home directory (`~/.cargo/bin`,
  `~/.local/bin`) are not visible inside it. Replacing the launcher's binary while the host process
  runs makes the sandbox stage fail (exit 125) until the host restarts.
* Without a launcher, a command keeps running when the host process is killed.
* The sandbox probe leaves an empty `reins-sandbox-probe-*` directory in the temporary directory
  when the host process is killed during the probe (once per start, at most).
* The engine asks a workspace for its revision several times per tool call; a directory workspace
  answers from its stat cache, but that still walks the tree once per question, which is noticeable
  on very large repositories.
* The stat cache lives in memory; the first revision after a restart rehashes every file.
* The object store keeps every content a run has seen until the run is released (`remove_run`)
  and a garbage collection runs; a collection skips a partition that is in use at that moment.
* A claim or an open that waits for another process gives up after about 5 s, also when the other one is only slow:
  the caller repeats it. A process that is killed gives its locks up at once; one that is stopped keeps them.
* What a process leaves when it ends while it opens the first workspace of a run (it is killed, or it is told to stop
  and does not wait for a copy or a git command) stays in `runs/<run>` until a run with that identifier is started
  again or released. An empty lock file can stay in `claims/` the same way.
* A snapshot or a read at a revision waits for a collection that holds the partition's lock
  (only while that one partition is swept), at most 10 minutes (`LOCK_WAIT`), polling every 1 to
  100 ms.
* A collection reads every marker of every run once (without a lock); a state directory with
  many retained runs and large repositories makes that long, which is why a sweeper collects only
  after a release (`collect_garbage_if_pending`).
* The copy of a disposable workspace or fork is not flushed file by file (that would cost one
  `fsync` per file of the repository): it survives a crash of the process, but after a crash of
  the operating system or a power cut during or shortly after the copy, a reopened copy can lack
  files or hold truncated ones. Its base revision's manifest is durable, so such damage shows in
  the copy's diff as changed or deleted files.
* `workspace.*` tools that change files expect a directory workspace (they send verified diffs to
  `apply_diff`); `workspace.write` falls back to `Workspace::write` for other kinds.
* Platforms other than Linux: see below.

## Platforms

The tests run on Linux, macOS and Windows in CI. On macOS the launcher, the parent poll and the limits other than
`memory_mb` work as on Linux; the sandbox and the child subreaper are for Linux only. On Windows the tests that need
a POSIX shell do not run (`tests/commands.rs` tests the executor without one), and those that start `python3` are
ignored by a plain `cargo test`; CI runs them. The Windows rules below are therefore also tested on Linux: as pure functions
(names, program lookup, retries), or through a test seam that gives a Linux directory workspace the Windows rules
(`DirWorkspacesBuilder::platform`, hidden).

**On every platform:**

* **Aliases of `.git`** are refused and skipped like `.git` itself, because a repository written on Linux may be
  checked out on Windows or macOS, where the file system resolves them to `.git` (git's `is_ntfs_dotgit` and
  `is_hfs_dotgit`): `.git` in any letter case after removing the code points HFS+ ignores (U+200C–U+200F,
  U+202A–U+202E, U+206A–U+206F, U+FEFF), everything from the first `:` and trailing dots and spaces; and the short
  name `git~` followed by digits (`path::is_git_alias`).
* **Name folding.** When a workspace is opened, a probe finds out whether its file system looks names up ignoring
  letter case (NTFS and APFS do by default): a name of the root is looked up with the case of its letters swapped,
  or, when the root offers none, a probe file in the state directory is created in lower case, looked up in upper
  case and removed (`DirWorkspace::name_folding()`). On such a file system every path a read or a change names is
  compared with the directory listings, after NFC normalization and lower-casing (`path::fold_name`): a path whose
  component exists on disk only under another spelling (`A.txt` where `a.txt` is; an NFD name where the NFC one
  is) is refused with `validation_failed`, `data.reason` `name_collision`, `data.file` and `data.existing` (the
  spelling on disk), and reads it as missing (`not_found`). Otherwise the manifest would record a new path while
  the file system wrote the old one.

**On Windows:**

* **Names Windows cannot hold** are refused with `validation_failed`, `data.stage` `input`, `data.reason`
  `windows_name` and `data.file`, and left out of walks: reserved device names (`CON`, `PRN`, `AUX`, `NUL`, `CONIN$`, `CONOUT$`,
  `COM0`–`COM9` and `LPT0`–`LPT9`, superscript digits included) with any extension, the characters `<>:"|?*` and
  control characters (so no alternate data streams), and a trailing dot or space. On other systems these are
  legal names and stay allowed (`aux.c` exists in real projects); `path::windows_name_problem` is the rule.
  Verbatim paths (`\\?\C:\x`, `\\?\UNC\server\share\x`) are simplified before confinement compares them,
  drive letters ignoring case; one that still needs the prefix is refused.
* **Programs.** `/` and `\` both separate. A program without a separator is looked up in `PATH`, a relative
  one with a separator in the command's directory; a name without an extension is tried with `.exe`, then
  `.com`, never `PATHEXT`'s other extensions (`exec::resolve_windows`). A batch file (`.bat`, `.cmd`) is refused: it runs through `cmd.exe`, a shell, and
  the executor runs argument vectors; name `cmd.exe` and its arguments explicitly to run one. The detected
  checks `npm.test` and `npm.typecheck` are therefore not found on Windows, where `npm` and `npx` are batch files, and
  `python.test` only where Python is installed as `python3`: configure a profile of your own there. The inherited
  baseline adds `SystemRoot`, `PATHEXT`, `TEMP`, `TMP`, `USERPROFILE`, `SystemDrive` (rustc finds Microsoft's linker
  through it) and `LOCALAPPDATA` (the build cache of Go) to the Unix one. The exit code is the
  full code; there are no signals. `sandbox` is never available (`Executor::available()` does not list it), so a
  tool that requires it fails with `isolation_unavailable`.
* **Process trees** are held in kill-on-close job objects (crate `reins-sys`, safe code over `win32job`). With
  a launcher, the launcher puts itself in a new job before it starts the command, so the whole tree is in it
  from the first instruction; a timeout or cancellation terminates the launcher, which closes the job and ends
  every process in it. Without a launcher, the executor puts the command in a job of its own right after
  starting it (a process the command starts in that first instant is not in the job) and closes the job to
  end the tree. Windows has no `getppid`: a command ends with the host process because the host process is in
  a kill-on-close job of its own (the runtime does that at start; an embedder calls
  `reins_sys::job::contain_current_process()`), which nested jobs inherit.
* **Resource limits** are refused when settings load, naming the member: `win32job` offers no memory or CPU
  limits for a job, and Reins writes no unsafe code to set them, so this crate enforces none of them on
  Windows (`Platform::Windows`).
* **Durable writes.** Directories are flushed after a rename or creation as on Unix (`FlushFileBuffers` on a
  handle opened with `FILE_FLAG_BACKUP_SEMANTICS`). A rename that fails because another process holds the file
  (an antivirus or an indexer: access denied or a sharing violation) is tried again up to 10 times, after 10, 20,
  40, 80, 160 and then 250 ms (about 1.6 s in all). Removing a tree clears the read-only attribute of what it
  cannot remove and tries once more.
* **Modes.** Windows has no executable bit, so a directory workspace takes modes from its manifests instead of
  the disk: a file keeps the mode its base revision recorded (so an untouched script keeps `+x` in a diff), a new
  file is a plain file, and a change's own modes are recorded as written. The set of executable paths is kept in
  the workspace's state (`modes.json`), so a reopened workspace keeps it. An open answered with a workspace this
  process has open already takes over what another process stored there since.
* **Symbolic links.** Links that exist are read as links. A change that creates one is refused with
  `validation_failed`, `data.reason` `links_unsupported` and `data.file`, before anything is written (creating
  links needs a privilege on Windows, and a diff that silently wrote a file instead would lie).
* **The stat cache** keys files by size, last write time, creation time and attributes (the file index is not
  available on stable Rust); hashing catches what the key misses, as on Unix.
* **Lock files** (the partition lock of the object store `<state>/roots/<key>/lock`, `opening/<id>` and `claims/<run>`).
  On Unix they are locked with `File::try_lock_shared`/`File::try_lock` (`flock`, advisory); on Windows they are
  opened with `share_mode` (read and write shared for a shared lock, nothing shared for an exclusive one), so a
  sharing violation means "held". Both come from the standard library (Rust 1.89), without unsafe code. A claim
  removes its file while it holds it on Unix, where whoever locked a file that is no longer at its path tries again;
  on Windows an open file cannot be removed, so it is closed first, and stays when the next claimant has it already.

## Tests

`cargo test -p reins-tools` runs offline. The tests that need `git` say so and skip without it.
`tests/exit.rs` needs `python3` and fails when it is missing, unless `REINS_SKIP_PYTHON_TESTS=1` is
set, so a machine without it cannot pass the exit test by accident. `tests/launch.rs`, `tests/commands.rs` and
`tests/sandbox.rs` are their own launcher (`harness = false`: `main` calls `launch::dispatch()` and then
a small runner in `tests/launcher/mod.rs` that accepts test names, `--exact`, `--skip` and `--list`).
The sandbox tests skip, saying so, where the sandbox probe fails (no user namespaces, no `unshare`);
with `REINS_REQUIRE_SANDBOX=1` they fail instead, which is how a release machine that has user
namespaces runs them.

| Test file | What it covers |
|---|---|
| `tests/workspace.rs` | Confinement (`..`, absolute, symlink escape, `.git`), links resolved as the system resolves them, links a change creates (alone and combined with existing ones, also through `apply_to`), changes that would hide files, incremental content-addressed revisions, ignore rules, stale base hashes, atomic multi-file changes, disposable copies (original untouched, links, git clone, tracked-but-ignored files, odd names), forks, reopening after a restart, Unicode/binary/large files; with the Windows rules (test seam): reserved and forbidden names refused, link creation refused, modes taken from the manifests across forks and restarts; name collisions (letter case, NFC and NFD) refused when the file system folds names. |
| `tests/exec.rs` | Environment scrubbing, no stdin, timeout and process-group kill, background children, children that call `setsid` (outlive a command run without a launcher), output caps, cancellation, no sandbox without a launcher (`isolation_unavailable` with `data.reason` `machine`). |
| `tests/commands.rs` | What the executor does on every platform, with a launcher and without one: arguments (quotes, backslashes, empty, Unicode), working directory, scrubbed environment, no standard input, exit code; a missing program; a command and the child it started both end at the deadline, on cancellation, when the caller goes away, when the command exits, and when the executor's host is killed (with a launcher); a fork given up while git copies the repository keeps the workspace until git has ended. The commands are the test binary itself, so nothing needs a shell. |
| `tests/toolchains.rs` | The detected checks of a Rust and of a Go project with the real toolchains on every platform: the baseline variables are enough for the compiler, its linker and its caches. |
| `tests/launch.rs` | The resident launcher: a launched group and an executor's command die within 2 s when their parent is killed with `SIGKILL`; limits seen by the program itself (`/proc/self/limits`, a write past `file_size_mb`); exit codes and signals forwarded (with and without limits); core dumps disabled; leftovers of the group killed when the program exits; children that call `setsid` killed (Linux, the launcher is a child subreaper) when the command ends, at the deadline, on cancellation, when the caller goes away and when the parent is killed; a parent that is already gone refused; the launcher leads its own group; limit bounds, platforms, and limits without a launcher refused. |
| `tests/sandbox.rs` | The sandbox: writes outside the writable directories refused or kept private (system directories, the repository, the host's home and temporary directories), its workspace and private temporary directory writable (also below the hidden home directory), home hidden, no network, the runtime sockets (under `/run` and `XDG_RUNTIME_DIR`) out of reach and their variables removed, nothing survives the command (`setsid` included), no capabilities, `no_new_privs`, only its own processes in `/proc`, mounts refused; it works where some mounts lie under others; a hidden working directory is an error unless any directory will do; the probe fails closed when a step fails (a home directory that is a file) or `unshare` fails; the executor's tools report the probed levels through `Tool::contained`. |
| `tests/tools.rs` | Every tool against its schemas, base hashes, reconciliation of `write` and `apply_patch` (links as links), renames/modes/binary, git tools with and without git (filter drivers never run), `exec.run` allowlist, caps and relative programs, `check` evidence, counts, detection from the base revision, logs, partial reads of large files, aliases of `.git` (`.g\u{200c}it`, `git~1`, `.git.`) refused by `workspace.write` and `workspace.read`, `Tool::contained` of every tool (the executor's levels for the tools that run programs, `None` for the others). |
| `tests/vdiff.rs` | `git apply` compatibility both ways, `git diff` output applied to workspaces, the host helper's refusals. |
| `tests/vdiff_strict.rs`, `tests/vdiff_fixtures.rs` | Every fixture of section 5.6 (`protocol/fixtures/vdiff`): outcome, error code and `data`, nothing changed on refusal, reverse application; the producer writes the produced fixtures exactly; a path with an alias of `.git` refused while the diff is read, before a stale base shows. On Windows the fixtures with a symbolic link or an executable file (15 of 69) are left out (`tests/vdiff_support`). |
| `tests/across_runs.rs` | Revisions across runs of one root (diff, read and list), confinement to the root, legacy per-run objects, a snapshot interrupted at each write, the core workspace suite, workspaces opened from a revision source (modes, links, every path, each write interrupted, a collection in between, several opens at once), listings that read no file, 100 000 files. |
| `tests/opening.rs` | Claims of a run (one at a time across two providers, kept through a release, with a fallback provider, in quick succession), one run started through two providers, locks that stay held (retryable errors within seconds), opens that wait leaving the blocking threads free, opens that fail at each write (nothing left behind), an open that is given up (no content left, its run released only once it has ended, whatever a worker left beside the lock files, and what follows a run removed by hand left alone), work that nobody waits for bringing no released run back, a fork that asks again before it replaces what it finds, an engine stopped in a fork while another one takes its run over, identifiers that differ only in case, a directory of another run refused, file modes taken over from another process. |
| `tests/retention.rs` | Discards (idempotent, tombstones across restarts, local roots untouched, each write interrupted), releases through the trash (each write interrupted, links of copies not followed), garbage collection (orphans, busy partitions, a snapshot in progress, each deletion interrupted, one partition locked at a time, a snapshot stored after the markers were read, collection only when something may be garbage); a run's directory created ahead of its first workspace, or left empty by a crash, used as it is. |
| `tests/special_files.rs` | Named pipes (directly, through a link, as `docs/AGENTS.md`, as `.gitignore` at the root and in a directory): every read, digest and change of one fails at once with `not a regular file`, listings, revisions, diffs, disposable copies and forks leave them out, the file tools and `VerifiedDiff` never block on one. Each operation runs on a thread with a deadline, so a regression fails instead of hanging. |
| `tests/exit.rs` | The exit scenario through `Engine` (also on a copy of a git repository, which stays byte-identical, `.git` included), policy denial, host denial, invalidated approval, and the crash matrix over every store write. Child runs (revision 1.4): `children_produce_checked_patches_and_the_controller_resolves_a_conflict` (children C18: two children produce checked patches on a `local` repository, the parent applies them with `diff_ref` and gets the children's revisions, two more rewrite the same file, the second is a conflict with `paths`, `expected` and `actual`, a merging child resolves it and the parent finishes on the merge's joined evidence), and `diff_ref`s refused through `StoreArtifacts` (a run that is not a child, a child not joined yet, a diff its result does not list, a digest that does not match). |
| `tests/diff_ref.rs` | `workspace.apply_patch` with `diff_ref`, called directly: the diff applies on the child's base revision and on a parent that moved on elsewhere; an overlap (also the same change on both sides, also the source of a rename) is `stale_revision` with `paths`, `expected` and `actual` and changes nothing, on directory and memory workspaces; a conflict resolved by a merging child; reconciliation of an interrupted call; argument checks, the schema's one-of, sinks that cannot read the diff, not a diff, outside paths and the 16 MiB bound. |
