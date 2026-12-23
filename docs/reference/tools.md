# Reference: workspaces, tools, checks and commands

This page covers everything in the crate `reins-tools` that its [README](../../adapters/tools/README.md) leaves out:
the options, the arguments and results of each tool, the exact isolation of commands, the diff format, the errors and
the limits. The settings that give the same features to other languages are in
[the runtime's reference](runtime.md#settings).

- [Modules](#modules)
- [Use it with an engine](#use-it-with-an-engine)
- [Workspaces](#workspaces): [kinds](#kinds), [options](#options), [what counts as content](#what-counts-as-content),
  [tracked files](#tracked-files), [special files](#special-files), [paths and links](#paths-and-symbolic-links),
  [changes](#changes), [revisions](#revisions-and-snapshots),
  [a workspace from a revision of another run](#a-workspace-from-a-revision-of-another-run),
  [the state directory](#the-state-directory), [opening and locks](#opening-and-locks),
  [deleting what is no longer needed](#deleting-what-is-no-longer-needed)
- [Tools](#tools): [choose a set](#choose-a-set-of-tools), [arguments and results](#arguments-and-results),
  [approvals](#approvals-and-base-hashes), [the diff of a child run](#the-diff-of-a-child-run),
  [after an interruption](#after-an-interruption), [git](#git-tools), [`exec.run`](#execrun), [artifacts](#artifacts)
- [Checks](#checks): [detected checks](#detected-checks), [names](#names), [your own checks](#your-own-checks),
  [results](#results), [build output](#build-output)
- [Running commands](#running-commands): [what every command gets](#what-every-command-gets),
  [a program that stays](#a-program-that-stays), [the launcher](#the-launcher),
  [resource limits](#resource-limits), [isolation levels](#isolation-levels),
  [the sandbox](#the-sandbox), [what is not protected](#what-is-not-protected)
- [Verified diffs](#verified-diffs): [format](#format), [read and apply](#read-and-apply), [other diffs](#other-diffs)
- [Errors](#errors)
- [Limits](#limits)
- [Platforms](#platforms): [name rules everywhere](#name-rules-on-every-platform), [macOS](#macos),
  [Windows](#windows)
- [Tests](#tests)

## Modules

| Module | What it holds |
|---|---|
| `workspace` | `DirWorkspaces` (opens workspaces), `DirWorkspacesBuilder`, `DirWorkspace`, `WorkspaceOptions`, `GitMode`, `GcReport` |
| `tools` | One type per tool, and `Toolbox`, which builds them together |
| `exec` | `Executor`, `ExecConfig`, `Command`, `Output`, `Captured`, `Process`, `ExecError` |
| `launch` | The launcher: `dispatch`, `Launch`, `Limits`, `Platform`, `Sandbox`, `terminate_program`, `end_descendants` |
| `profiles` | `CheckProfile`, `PassRule`, `Counts`, `Detection`, `detect`, `prefix`, `parse_counts` |
| `verified` | `VerifiedDiff`, `VerifiedFile`, and `fetch`, which reads a run's diff from an `Engine` |
| `artifacts` | `ArtifactSink`, `StoreArtifacts`, `JoinedDiff` |
| `vdiff` | Produce, parse and apply diffs: text, renames, modes, symbolic links, binary files |
| `path`, `filter`, `objects` | Path rules, ignore rules, the object store |

The types in `tools` are `ReadTool`, `ListTool`, `SearchTool`, `DiffTool`, `WriteTool`, `ApplyPatch`, `ForkTool`,
`DiscardTool`, `GitStatus`, `GitDiff`, `GitLog`, `GitShow`, `ExecTool` (with `ExecRule`), `CheckTool` and `CheckList`.
They reach the `DirWorkspace` behind a `dyn Workspace` through `Workspace::as_any`, and read a part of a large file
with `Workspace::read_limited`.

## Use it with an engine

Everything plugs into the traits of `reins-core`: `DirWorkspaces` is a `WorkspaceProvider`, `DirWorkspace` is a
`Workspace`, and each tool is a `Tool`. A complete program with an `Agent` is in the
[README](../../adapters/tools/README.md#give-the-tools-to-an-agent). The documentation of the crate's root module
shows the same parts with an `EngineBuilder`.

| Part | `AgentConfig` | `EngineBuilder` |
|---|---|---|
| Workspaces | `workspaces` | `.workspaces(..)` |
| Each tool of `Toolbox::tools()` | `tools` | `.tool(..)` |
| `executor.available().await` | `isolation` | `.isolation(..)` |
| The store that `StoreArtifacts` writes to | `store` | `.store(..)` |

`DirWorkspaces::new(state)` uses the defaults. `DirWorkspaces::builder(state)` can change them:

| Method | Default | Meaning |
|---|---|---|
| `executor` | a new `Executor` | Runs `git` while a repository is copied |
| `defaults` | `WorkspaceOptions::default()` | [Options](#options) that every workspace starts from |
| `fallback` | none | A provider for the other kinds of workspace, for example `MemoryWorkspaces` for `x_memory` |
| `git_timeout` | 10 minutes | How long each `git` command may take while a workspace is opened |

A kind that neither `DirWorkspaces` nor the fallback can open fails with `isolation_unavailable`, `data.reason`
`workspace`.

## Workspaces

### Kinds

A workspace is given by a specification: a kind, a root, the granted effects and the options. The root must be an
absolute path to a directory, and must not lie inside the state directory. `DirWorkspaces::spec(kind, root, grants)`
makes one.

**`local`** works on the root itself. Every write changes it at once.

**`disposable`** copies the root into the state directory and works on the copy. The tools and the engine never write
to the original. (A command could: see [what is not protected](#what-is-not-protected).)

- Ignored files, such as build output and `node_modules`, are not copied, unless `copy_ignored` is true. Files that
  git tracks are copied even when an ignore rule matches them.
- Entries that do not count as content because of their names are copied too, so that commands see the same tree.
  `DirWorkspace::skipped()` lists them. This holds for files, links and directories, not for pipes, sockets and
  devices.
- A symbolic link that points into the original is changed to point into the copy. Other links stay as they are.
- When the root has a `.git` directory and `git` is installed, the copy gets a repository of its own, made with
  `git clone --local --no-checkout`. Objects are hard links, which git never changes in place. The remote `origin` is
  removed, the content is copied over, and the index is reset to `HEAD`.
- So the git tools see the history, the branches and the uncommitted changes. Changes that were staged in the original
  show as unstaged.
- With the option `git` set to `none`, or without `git`, the copy has no git data. The same is true when `.git` is a
  file, as in a linked worktree.

**A fork** is a disposable copy of the current content of another workspace. `Workspace::fork` and the tool
`workspace.fork` make one. The fork's revision is checked to equal the revision it was copied from.

### Options

They are members of `options` in the specification (`task.workspace.options` in the protocol). They are stored with
the workspace, so that a workspace opened again computes the same revisions. An unknown option fails with
`validation_failed`, `data.stage` `config`. The bindings set them like this, for a specification made with
`disposable`:

| Language | Example |
|---|---|
| Python | `workspace.options = {"copy_ignored": True}` |
| Go | `workspace.Options = map[string]any{"copy_ignored": true}` |
| TypeScript | `{ ...reins.disposable(path), options: { copy_ignored: true } }` |

| Option | Default | Meaning |
|---|---|---|
| `ignore` | `[]` | More lines in the syntax of `.gitignore` |
| `default_ignores` | `true` | Ignore the directories `.git`, `target`, `node_modules`, `__pycache__` and `.venv` anywhere |
| `gitignore` | `true` | Follow `.gitignore` files, nested ones too, but not git's global rules or `info/exclude` |
| `copy_ignored` | `false` | Copy ignored files into a disposable workspace |
| `git` | `"clone"` | Git data in a disposable copy: `"clone"` or `"none"` |
| `keep` | `[]` | Paths that count as content even when an ignore rule matches them |

```json
{
  "ignore": ["/generated/", "*.log"],
  "keep": ["generated/schema.rs"],
  "copy_ignored": false,
  "git": "clone"
}
```

### What counts as content

Content is what revisions, listings and diffs cover: every regular file and every symbolic link that the ignore rules
let through, and the files in `keep`. `.git` never counts. A directory counts only through the files in it.

Two sorts of entries are skipped, and `DirWorkspace::skipped()` lists those of the last scan:

- Entries whose names a diff cannot carry: not UTF-8, with a control character or a backslash, with white space at the
  end, or starting like a drive (`c:notes.txt`).
- Special files: named pipes, sockets and devices.

### Tracked files

Git's ignore rules apply only to files that git does not track. A committed file stays tracked when a later line of
`.gitignore` matches it, and the project's checks still read it.

So when the root has git data, `git` is installed and the option `git` is `clone`, opening a workspace asks
`git ls-files` and adds the tracked files that the rules would leave out to `keep`. They then count as content and are
copied. Git runs without hooks, without fsmonitor and without the configuration of the user and the system. Without
`git`, or when it fails, nothing is added.

### Special files

Opening a named pipe waits until something writes to it. So no read of a workspace opens a path that is not a regular
file. The path is checked first, opened without waiting, and checked again on the open file.

- A direct read, hash or change of such a path fails at once with `validation_failed`, `data.reason`
  `not a regular file` and `data.file`. This is also true through a link. `workspace.read` and `workspace.write` add
  `data.path` `/path`.
- Listings, revisions, diffs, copies and forks leave such files out. `workspace.search` counts them in
  `files_skipped`.
- `VerifiedDiff::check` and `apply_to` refuse a directory in which a file they need is one.
- A `.gitignore` that is a pipe, a socket or a device is skipped. One that is a symbolic link counts as content, but
  its rules are not read, as in git. One larger than 100 MiB is not read.

### Paths and symbolic links

Paths are relative to the workspace and use `/`. They are normalized first. These fail with `validation_failed`, and
`data.file` names the path:

- an empty path, a control character, a backslash, white space at the end
- an absolute path, `C:` included
- a `..` that leaves the root
- a path inside `.git` or one of [its aliases](#name-rules-on-every-platform)

Symbolic links are followed as the operating system follows them, part by part, at most 40 of them. A `..` after a
link starts from where the link leads. The place where a path ends must be inside the root and outside `.git`. A link
on the way may pass through other directories.

Changes follow stricter rules. All of them are checked before anything is written:

- A change names the paths it writes. A path that goes through a symbolic link is refused, and so is writing to a link
  as if it were a file.
- A link that a change creates needs a relative target that is not empty. It must lead inside the root in the
  workspace as it will be after the change, with the links that the same change creates or removes.
- Two entries for one place are refused, and so are an entry below a file or link of the same change and an entry that
  would replace a directory.
- Just before a file is written, the operating system resolves its directory again, which must still be inside the
  root.

`VerifiedDiff::apply_to` follows the same rules in your project.

The check and the use of a path are separate system calls. A process that replaces a directory by a link in between
can win that race. Workspaces protect against the paths a model writes, not against a hostile process on the same
machine.

### Changes

`write`, `apply_diff` and `revert` all work in this order:

1. Take the lock of the workspace.
2. Compare every expected base hash. A difference fails with `stale_revision`, `data.paths` and `data.actual`.
3. Compute the complete result in memory. Every hunk must fit, or the change fails with `validation_failed`. A diff
   with verification lines must also give the hashes they state.
4. Write every new file next to its destination, rename them into place, and delete files last.

Nothing changes when step 2 or 3 fails. A failure between two renames, such as a full disk, can leave a change partly
written. The error is then `internal` and says so. Content is never decoded, so binary files, large files and text
that is not UTF-8 stay exactly as they are.

**A change cannot hide files.** It is refused and undone when a file it writes would not count as content afterwards,
or when an existing file that it does not delete would stop counting, as with an edit of `.gitignore`. Otherwise the
revision would miss files that commands still see. The error is `validation_failed` with `data.files`.

### Revisions and snapshots

A revision is `rev_` and the SHA-256 of a list of every path with its kind (file, executable file or link) and the
SHA-256 of its content. The same revision means the same content, in every workspace, run and process.

A file is hashed again only when its size, times, inode or mode changed, or when it was changed within two seconds of
the last hash. This cache is in memory, so the first revision after a restart hashes every file once.

Every content that a workspace sees while it computes a revision is stored in the state directory: first the contents,
then the list of the revision, then the marker of the run. So these work at any revision that a run has seen, or that
another run over the same root and state directory has seen, also after a restart and in forks:

- `Workspace::diff`, `Workspace::read_at` and `Workspace::list_entries`
- the arguments `revision` of `workspace.read` and `workspace.list`, and `from` of `workspace.diff`

A revision of a run over another root is `not_found` with `data.revision`, even in the same state directory.

`DirWorkspace` has methods of its own for hosts that need more: `path`, `origin`, `parent`, `run`, `options`,
`has_git`, `entry` (a file or a link, without following it), `manifest` and `hash_at`.

### A workspace from a revision of another run

`OpenWorkspace::source` opens a disposable workspace with the content of a revision that another run has. Child runs
start this way. The source run, or the run itself, must have used that revision. The workspace has no git data.

The opening run first marks the revision as its own, then writes the content into a temporary directory, renames it,
and writes its metadata last. A crash in between leaves nothing that a run uses, or a workspace that opens again. A
garbage collection in between keeps the content, because the revision is already marked.

### The state directory

One directory holds the state of a `DirWorkspaces`. It may lie inside a project: then it never counts as content and
is not copied. Several processes on one machine may share it. A provider in another process opens a run's workspaces
again, forks included (`OpenWorkspace::reopen`). A network file system that several machines share is not supported.

```text
<state>/roots/<key>/objects/<xx>/<rest of the hash>  file contents
<state>/roots/<key>/revisions/<revision>.json        for each revision, its paths, kinds, hashes and sizes
<state>/roots/<key>/lock                             lock for garbage collection
<state>/runs/<run>/root                              the key of the run's root
<state>/runs/<run>/revisions/<revision>.json         markers: the revisions the run uses
<state>/runs/<run>/workspaces/<id>/                  meta.json, tree/ (the copy), modes.json
<state>/runs/<run>/opening/<id>                      lock while a workspace is put in place
<state>/claims/<run>                                 lock while a run starts
<state>/trash/                                       released runs that are being deleted
```

- **Key.** The first 32 hexadecimal digits of the SHA-256 of the root's real path, or `none` without a root. A
  disposable copy, its forks and a workspace opened from one of its revisions use the key of the original directory.
  Runs over one root share stored content.
- **Names.** An identifier becomes one file name: lower-case letters, digits, `_` and `-` stay, and every other byte
  becomes `%` and two hexadecimal digits. `Fix-1` is `%46ix-1`. So identifiers that differ only in case get
  directories of their own on every file system. A name over 255 bytes becomes `%%` and the SHA-256 of the identifier.
- **Owner.** The metadata of a workspace names its run. A directory that belongs to another run is never cleared or
  used. The error is `internal`.
- **Durability.** Contents, revision lists and metadata are flushed to disk before they are renamed into place, and so
  are the changes of a workspace. They survive a power cut. A fresh copy is not flushed: see [Limits](#limits).
- **Older directories.** Revisions that an older version stored under `runs/<run>/objects/` are still read.

`run_dir(run)` returns the directory of one run's copies. A sandbox of your own can make just that directory writable.

### Opening and locks

Two locks let several processes share a state directory:

- **The claim of a run.** The engine takes it before it opens the workspace of a new run and keeps it until the run is
  stored. A second process that starts the same run waits, and then finds the run. What an open finds under a claim
  was left by a start that did not finish, and is cleared. With a fallback provider, the claim covers both providers.
  The lock file is outside the run's directory and is removed with the claim.
- **The opening lock of a workspace.** Each open that writes content holds it: a first open, a fork, and an open from
  a revision. A fork needs no claim, because only the process that owns the run makes forks.

Both waits end after about 5 seconds with a retryable `internal` error, because the other process may be slow. Repeat
the call. A process that is killed gives its locks up at once. One that is stopped keeps them. Waiting uses no thread.

What happens when an open does not finish:

- **It fails.** What it wrote is removed. When it was the open of a new run, the run's directory goes too. An open
  from a revision keeps the run's marker, because the engine stores a child run before it opens its workspace.
- **It is dropped**, for example at the deadline of a tool call. It ends after the step it is in, keeps its lock until
  then, and removes what it wrote. Only the run's directory with an empty lock file can stay.
- **Meanwhile the run is released.** The release fails with a retryable `internal` error (`remove_run`: an `io::Error`
  of kind `WouldBlock`), because the open could bring the run's files back. The runtime tries again at its next round.
- **The process is killed.** What it wrote stays in `runs/<run>` until that run is started again or released. An empty
  file can stay in `claims/`.

A snapshot takes no opening lock, so one can still be at work after the release of its run. It then fails and does not
bring the run back. A change that comes too late fails in the same way.

A fork clears what a crash left under its name. `Workspace::fork_confirmed` asks the engine before the first and the
last step whether it still owns the run, so that a stopped engine does not clear the fork of the run's new owner.

### Deleting what is no longer needed

| Call | What it deletes |
|---|---|
| `workspace.discard`, `WorkspaceProvider::discard` | One copy. A note stays, so that later uses fail with `not_found` and `data.workspace`. |
| `remove_run(run)`, `WorkspaceProvider::release_run` | All copies and markers of a run. `Ok(false)` when there was nothing. |
| `collect_garbage()` | Stored content that no run uses. It blocks: call it on a thread for blocking work. |
| `collect_garbage_if_pending()` | The same, but only when there may be something to delete. Otherwise `Ok(None)`. |

- A discarded workspace opens again as a `DiscardedWorkspace`, which still tells its revision. Reading and writing it
  fail in this way.
- Discarding and releasing never touch the directory of a `local` workspace. Both can be repeated. A crash in the
  middle is finished by the next call, start or collection.
- A release moves the run's directory into `trash/` and then deletes it.
- A collection deletes nothing that a run uses, or that is being written. It reads the markers of every run without a
  lock. Then it locks one root after the other, reads the markers written since, and deletes the rest of that root.
- A root that is in use is skipped and counted in `GcReport::busy`. The report also counts `partitions` (roots
  collected), `manifests` (revision lists), `objects`, `temporaries` (left by interrupted writes) and `trash`.
- There may be something to delete after the provider starts, after a release that removed something, and after a
  collection that failed or skipped a root.

Your program decides when to call these. The runtime releases a run when its retention period is over and collects in
the same round: see [its reference](runtime.md#storage-and-recovery).

## Tools

*Repeatable* means that the engine may run the tool again after an interruption. *Isolation* is the level the tool
requires: see [isolation levels](#isolation-levels).

| Tool | Effects | Repeatable | Isolation |
|---|---|---|---|
| `workspace.read` | `fs.read` | yes | `none` |
| `workspace.list` | `fs.read` | yes | `none` |
| `workspace.search` | `fs.read` | yes | `none` |
| `workspace.diff` | `fs.read` | yes | `none` |
| `workspace.write` | `fs.write` | no | `none` |
| `workspace.apply_patch` | `fs.write` | no | `none` |
| `workspace.fork` | `fs.read` | yes | `none` |
| `workspace.discard` | `fs.write` | yes | `none` |
| `git.status` | `fs.read`, `exec` | yes | `process` |
| `git.diff` | `fs.read`, `exec` | yes | `process` |
| `git.log` | `fs.read`, `exec` | yes | `process` |
| `git.show` | `fs.read`, `exec` | yes | `process` |
| `check` | `fs.read`, `exec` | yes | `process` |
| `check.list` | `fs.read` | yes | `none` |
| `exec.run` | `fs.read`, `fs.write`, `exec` | no | `process` |

You can change the effects and the isolation of `check` (`CheckTool::effects`, `isolation`) and of `exec.run`
(`ExecTool::effects`, `isolation`, `idempotent`). The isolation of the git tools is fixed.

`Toolbox` takes a complete `CheckTool`, but it always builds `exec.run` with the defaults. For another isolation,
other timeouts or other effects, build an `ExecTool` yourself, give no rules to the toolbox, and add your tool to its
list.

Every tool has a JSON Schema (2020-12) for its input and its output. It also checks its arguments itself, so it can be
called directly.

### Choose a set of tools

| `Toolbox` method | Tools |
|---|---|
| `tools()` | All of them; `exec.run` only when you gave rules with `exec_rules` |
| `workspace_tools()` | The eight `workspace.*` tools |
| `fs_read_tools()` | `workspace.read`, `list`, `search` and `diff`, which run no program |
| `read_only_tools()` | The same four, the git tools, `check` and `check.list`. They do not change content, but they run programs. |
| `tools_declaring_only(&effects)` | The tools of `tools()` whose effects are all in the given list |

### Arguments and results

Arguments in bold are required.

| Tool | Arguments | Defaults and limits |
|---|---|---|
| `workspace.read` | **`path`**, `start_line`, `end_line`, `max_bytes`, `revision` | `max_bytes` 64 KiB, at most 1 MiB |
| `workspace.list` | `glob`, `max_entries`, `revision`, `details` | `max_entries` 1000, at most 10,000 |
| `workspace.search` | **`pattern`**, `literal`, `case_insensitive`, `glob`, `context`, `max_matches` | `context` 0, at most 20 lines; `max_matches` 200, at most 5000 |
| `workspace.diff` | `from`, `max_inline_bytes` | From the base revision; 32 KiB, at most 256 KiB |
| `workspace.write` | **`path`**, **`content`**, **`base_hash`**, `encoding` | `encoding` `utf-8`, or `base64` |
| `workspace.apply_patch` | **`patch`** or **`diff_ref`** | |
| `workspace.fork`, `workspace.discard` | none | |
| `git.status` | none | |
| `git.diff` | `revision`, `staged`, `stat`, `paths`, `max_bytes` | `max_bytes` 64 KiB, at most 1 MiB |
| `git.log` | `max_count`, `revision`, `paths` | `max_count` 20, at most 500 |
| `git.show` | **`revision`**, `path`, `max_bytes` | `max_bytes` 64 KiB, at most 1 MiB |
| `check` | **`name`** | |
| `check.list` | none | |
| `exec.run` | **`argv`**, `cwd`, `timeout_ms` | 120 s, at most 30 minutes |

**`workspace.read`** returns text as UTF-8 and other files as base64, with the `digest` that `workspace.write` takes
as `base_hash`. `start_line` and `end_line` count from 1 and are both included. `revision` reads the file as it was.
Of a file over 16 MiB, only the first 16 MiB are read: lines are counted within them, `total_lines` is left out, and
`truncated` is set when the selection reaches the end of that part. The digest is still that of the whole file.

**`workspace.list`** returns `files`, `total` and `truncated`. A `glob` without `/` matches file names, and one with
`/` matches whole paths, where `**` crosses directories. `details` adds `entries` with the `kind` (`file`,
`executable` or `link`) and the `size` of each file, without opening any. With `revision` or `details`, at most
100,000 files are looked at.

**`workspace.search`** takes a regular expression in the syntax of Rust's `regex` crate, or a plain string when
`literal` is true. It skips ignored files, binary files, files over 4 MiB and paths that are not regular files. Lines
are cut after 400 bytes. The result counts `files_searched` and `files_skipped`.

**`workspace.diff`** returns a [verified diff](#verified-diffs). `text` holds it up to `max_inline_bytes`, and the
whole diff is an artifact.

**`workspace.write`** writes a whole file. `content` `null` deletes it. `base_hash` is the digest the file has now, or
`null` when the file must not exist. Another content fails with `stale_revision`.

**`workspace.apply_patch`** takes a plain unified diff, a diff in git's format or a verified diff. It returns the
changed files with their hashes before and after, and both revisions.

**`check.list`** returns `checks`, each with its `name`, `argv` and `cwd`, and whether it was `detected`.

**`git.diff`** compares the working tree with the index, or with `revision`. `staged` compares the index with `HEAD`
or `revision`. `stat` gives a summary. **`git.log`** returns the `id`, `author`, `date` and `subject` of each commit,
newest first. **`git.show`** shows a commit, or with `path` a file at that revision. `paths` limits a result to those
paths.

**`workspace.fork`** and **`workspace.discard`** work on the workspace that the call addresses. They need an engine,
which keeps the list of a run's workspaces (`ToolCall::forks`, `ToolCall::discards`). The default workspace of a run
cannot be discarded: `validation_failed`, `data.reason` `default_workspace`. A discard returns `{"discarded": id}`. A
fork that is repeated after an interruption replaces the unfinished copy.

`workspace.write` and `workspace.apply_patch` are made for directory workspaces, to which they send verified diffs.
For another kind, `workspace.write` calls `Workspace::write`.

### Approvals and base hashes

`workspace.apply_patch` tells the engine which paths its patch touches (`Tool::paths` and `Tool::patch`), both sides
of a rename included. When your policy asks for approval, the approval names the patch (`patch_ref`) and is bound to
the hash that each of those files has (`base_hashes`). The tool then applies the patch only on exactly that content,
and fails with `stale_revision` otherwise. The engine already refuses to allow a request when one of the files changed
while it waited: `request_not_pending`, `invalidated`.

### The diff of a child run

A run can apply the diff of a [child run](core.md#child-runs) that it has joined, without copying the text. The
argument is `{"diff_ref": {"run": <the child's run ID>, "ref": <the ref of a diff in its result>}}`.

The diff leads from the child's base revision, which is the parent's revision when the child was started. When the
parent's workspace has changed since, the tool compares:

- **No file of the diff changed.** The diff applies. A parent that did not change at all gets the child's exact
  revision.
- **A file of the diff changed.** The call fails with `stale_revision` and nothing changes. `data.paths` lists the
  files, `data.expected` is the base revision and `data.actual` the current one. Equal changes on both sides are a
  conflict too. One way out is a new child run, started from the current revision, that merges both.
- **The workspace cannot compare**, because it has another root. Every path of the diff is then reported as changed.

A reference that cannot be used fails with `validation_failed`, `data.stage` `input`:

| `data.reason` | `data.path` | Cause |
|---|---|---|
| `not_joined` | `/diff_ref/run` | The run is not a child that this run has joined |
| `unknown_diff` | `/diff_ref/ref` | The child's result lists no such diff |
| `not_a_diff` | `/diff_ref/ref` | The artifact is missing, has another digest, is not UTF-8 or is not a diff |
| `too_large` | `/diff_ref/ref` | The diff has more than 16 MiB; see `data.limit` and `data.size` |

The engine resolves the reference (`Tool::patch_ref`, `Tool::patch_paths`) and makes these checks before it asks your
policy. So a conflict needs no approval, a policy rule with `paths` applies to the diff, and an approval shows it. The
tool can also resolve the reference itself, through its [artifact sink](#artifacts). Without a sink, or with one that
cannot read diffs, it fails with `tool_failed`.

### After an interruption

When a process ends between a change and its record, the engine asks the tool what happened.

| Tool | It was applied when | It was not applied when |
|---|---|---|
| `workspace.write` | The file has the new content | The file still has the base content |
| `workspace.apply_patch` | Undoing the patch gives exactly the base content, and applying it again the current one | Every file still has its base content |

In every other case somebody else changed the files, and the outcome is unknown. A result that was rebuilt this way
has `reconciled: true`. A symbolic link is compared as a link, not through it. A `diff_ref` is resolved again and
compared in the same way.

`exec.run` is never repeated, unless you declare it `idempotent`. After an interruption, the loop gets
`unknown_outcome`.

### Git tools

They run the `git` program in the workspace, for at most 120 seconds, and only read.

- `git.status` returns the `branch`, the `entries` and whether the tree is `clean`. The status codes are those of
  `git status --porcelain`.
- The configuration of the user and the system is ignored. Pagers, external diff programs, text conversion, fsmonitor,
  hooks and signature checks are off. Paths are literal, not patterns.
- The configuration in the repository can name filter programs (`filter.<name>.clean`, `smudge` and `process`). Each
  filter it names is turned off for each call.
- This is a list of the known ways in which git starts programs. **It is not a security boundary.** The tools declare
  the effect `exec`, and your policy should treat them as commands.
- A revision argument that starts with `-` is refused.
- Without `git`, they fail with `isolation_unavailable` and `data.program` `git`. In a workspace without git data,
  they fail with `tool_failed`.
- In a copy, only its own `.git` counts. The git tools never show a repository above the state directory. A command
  that runs `git` in a copy without git data still finds it.
- A `local` workspace may be a subdirectory of a repository: `git` finds it in the directories above. The tools then
  [keep to the workspace](#a-workspace-inside-of-a-repository).

#### A workspace inside of a repository

The git tools keep the limit of the file tools. Paths are relative to the workspace, in arguments and in results, and
nothing outside of it is shown:

- `git.status` and `git.diff` leave out what lies elsewhere. A file moved in from there shows as a new one.
- `git.log` lists the commits that change the workspace.
- `git.show` shows the message of any commit, with the part of its patch that is in the workspace.
- `revision` must name a commit, as in `HEAD~2`, a branch, a tag, or for `git.diff` a range. A file or a tree
  (`HEAD:x`, `HEAD^{tree}`, or its object ID) fails with `validation_failed`. Name files with `path` and `paths`.

The names of branches and the messages of commits belong to the repository and stay visible. A workspace at the top of
a repository, of a linked worktree or of a submodule, or one that holds a bare repository, shows all of it. A
workspace outside of the work tree of its repository, such as a directory in `.git`, fails with `tool_failed`.

### `exec.run`

It runs a list of arguments, never a shell line. An `ExecRule` allows a command: `argv` is how the command must start,
and `extra_args` says whether more arguments may follow. In Rust, use `ExecRule::exact` and `ExecRule::prefix`. As
JSON:

```json
[
  {"argv": ["cargo", "tree"]},
  {"argv": ["cargo", "doc"], "extra_args": true}
]
```

A command that no rule allows fails with `validation_failed`, and nothing runs. **A rule limits the command line, not
what the program does.** `cargo doc`, for example, runs the project's build scripts.

- A program with a `/` in a relative path, such as `./gradlew`, must be a file inside the workspace. It is found from
  the call's `cwd`. A name without a `/` is looked up in `PATH`. The programs of checks follow the same rules.
- An exit code other than 0 is a result, not an error.
- The result holds the last 16 KiB of each output stream. When something was cut, `truncated` is true and the captured
  output is an artifact of kind `log`.

### Artifacts

Large outputs are stored as artifacts, and results hold only references. Give the toolbox a sink:
`Toolbox::artifacts(StoreArtifacts::new(store))`, with the store of your engine. The references can then be read with
`Engine::artifact`. The names come from the content, so a repeated call gives the same references.

| Tool | Artifact |
|---|---|
| `check` | `log`: the command, its exit code and its captured output |
| `exec.run` | The same `log`, only when the output was cut |
| `workspace.diff`, `workspace.apply_patch` | `diff`: the whole verified diff |

These tools use the sink they were built with, not the engine's `ToolCall::artifacts`. Without a sink, or when storing
fails, the reference is left out and the rest of the result stays the same. Your own sink implements `ArtifactSink`:
`put`, and `joined_diff` if it should support [`diff_ref`](#the-diff-of-a-child-run).

## Checks

A check is a command with a name and a rule that says when it passes. The tool `check` runs one and records the result
as evidence under the check's name. `verify` in an `AgentConfig` lists the names that must have passed for the final
revision. Several checks take one call each.

### Detected checks

Checks are detected from files in the root and in directories up to two levels below it. The ignore rules apply. A
marker below a directory that has a marker of the same sort belongs to that project, so a Cargo workspace gives one
set.

| Marker | Checks | Command |
|---|---|---|
| `Cargo.toml` | `cargo.build` | `cargo build --all-targets` |
| | `cargo.test` | `cargo test` |
| | `cargo.clippy` | `cargo clippy --all-targets -- -D warnings` |
| | `cargo.fmt` | `cargo fmt --check` |
| `go.mod` | `go.build`, `go.test`, `go.vet` | `go build ./...`, `go test ./...`, `go vet ./...` |
| | `go.fmt` | `gofmt -l .`, passes when it prints nothing |
| `pyproject.toml`, `setup.cfg`, `setup.py`, `pytest.ini`, `tox.ini`, `requirements.txt` | `python.test` | `python3 -m pytest -q` |
| `package.json` | `npm.test` | `npm test`, with `CI=true` |
| and `tsconfig.json` beside it | `npm.typecheck` | `npx --no-install tsc --noEmit` |

**Detection reads the base revision**, the files as they were when the run started. A `package.json` that a model
adds, with a test script that always passes, does not add a check or replace one that you require. A marker file that
the run deletes or renames still counts where it was. This covers the presence of marker files only: a model can still
edit the scripts and tests that a check runs.

| `Detection` | In JSON | Meaning |
|---|---|---|
| `Base` | `"base"` or `true` | The files of the base revision. The default. |
| `Current` | `"current"` | The files as they are now |
| `Off` | `"off"` or `false` | Only your own checks |

In code, use `CheckTool::detection(..)`. `CheckTool::detect(bool)` chooses between `Base` and `Off`.

### Names

A check in the root is called `<sort>.<kind>`, such as `go.test`. Below the root, the directory comes first:

| Marker | Name |
|---|---|
| `services/api/go.mod` | `services.api.go.test` |
| `a_b/Cargo.toml` | `a__b.cargo.test` |
| `dir with space/package.json` | `dir_20with_20space.npm.test` |

Letters, digits and `-` stay. `/` becomes `.`, `_` becomes `__`, and every other byte becomes `_` and two hexadecimal
digits, as does a `-` at the start. So two directories never share a name. `profiles::prefix` computes this. A name
over 128 characters is not offered.

### Your own checks

In code, build a `CheckProfile` and pass it to `CheckTool::profile`. From configuration, pass an object to
`CheckTool::from_options`. Your checks are added to the detected ones, and replace one of the same name. Unknown
members are refused.

```json
{
  "detect": "base",
  "isolation": "process",
  "timeout_ms": 600000,
  "profiles": [
    {
      "name": "api.unit",
      "argv": ["python3", "-m", "unittest", "-q"],
      "cwd": "services/api",
      "pass": "exit_zero",
      "counts": "unittest",
      "timeout_ms": 120000,
      "env": {"APP_ENV": "test"}
    }
  ]
}
```

| Member of a profile | Default | Meaning |
|---|---|---|
| `name` | required | The name of the check and of its evidence |
| `argv` | required | The program and its arguments |
| `cwd` | the root | Directory in the workspace |
| `pass` | `exit_zero` | Or `exit_zero_and_empty_stdout`, for programs that list problems and exit with 0 |
| `counts` | `none` | How to read test counts from the output: `cargo`, `unittest`, `pytest` or `go` |
| `timeout_ms` | that of the tool | The default of the tool is 10 minutes |
| `env` | `{}` | More variables, never credentials |

`detect`, `isolation` and `timeout_ms` beside `profiles` apply to every check. The variable `NO_COLOR=1` is always
set. The detected Cargo checks that build also set `CARGO_TERM_COLOR=never`.

### Results

A check returns `name`, `passed`, `summary`, `argv`, `cwd`, `exit_code`, `signal`, `timed_out`, `duration_ms`, the
last 2000 bytes of each stream as `stdout_tail` and `stderr_tail`, `counts` when they were recognized, and `log`, the
reference of the captured output. The evidence holds `name`, `passed` and `summary`, and the rest in `data`.

| `counts` | Members |
|---|---|
| `cargo` | `passed`, `failed`, `ignored` |
| `unittest` | `tests`, `passed`, `failed`, `errors`, `skipped`, and `expected_failures` when there are any |
| `pytest` | The words of the last line, such as `passed`, `failed`, `errors`, `skipped`, `xfailed` |
| `go` | `packages_passed`, `packages_failed`, `tests_failed` |

With `unittest`, `failed` includes the errors and the unexpected successes. Expected failures are neither passed nor
failed. Whether the check passed comes from the exit code, not from the counts.

A failed check is a result, not an error. An unknown name is `not_found`, with `data.check` and `data.available`. A
missing program is `tool_failed`, with `data.program`.

### Build output

Checks write build output and caches, such as `target/`, `__pycache__` and `.pytest_cache`. As long as those are
ignored, the revision and the evidence stay valid. The detected Python check sets `PYTHONDONTWRITEBYTECODE=1`.
`.pytest_cache` holds a `.gitignore` of its own. A check that changes files that count makes its own evidence stale.
The usual case is `cargo test` in a crate without `Cargo.lock`: it creates that file, so the first check does not
count, and the check has to run again. The [coding loop](coding.md#how-a-run-of-the-loop-fails) does that by itself.

## Running commands

The git tools, checks and `exec.run` start programs through an `Executor`. You can use it directly:
`Executor::run(Command, &CancelToken)` returns an `Output`, also for a failed or timed-out command. `Command::new` has
a timeout of 60 seconds.

### What every command gets

- **A clean environment.** Only the variables in `ExecConfig::inherit` are taken from your process: `PATH`, `HOME`,
  `LANG`, `LC_ALL`, `TZ` and `TMPDIR` by default. `ExecConfig::env` and `Command::env` add fixed values.
- **No variable that looks like a credential.** These names are refused everywhere, in any case of letters: names that
  contain `TOKEN`, `SECRET`, `PASSWORD`, `PASSWD`, `CREDENTIAL`, `APIKEY`, `API_KEY`, `PRIVATE_KEY`, `ACCESS_KEY`,
  `AUTH` or `COOKIE`, names that end with `_KEY`, and `KEY`.
- **A working directory**, which the tools keep inside the workspace.
- **No standard input.**
- **A timeout.** The whole process group is then killed with `SIGKILL`. The group is also killed when the command
  exits, so no background process of the group stays or keeps the output open.
- **An output limit.** Of each stream, the first and last bytes are kept, 8 MiB together (`max_output_bytes`), with
  `[... N bytes truncated ...]` between them.
- **Cancellation.** The command is killed when its `CancelToken` is cancelled, and when the future of `Executor::run`
  is dropped.

A toolchain outside its usual place needs its variable in `inherit`, for example `CARGO_HOME` or `GOPATH`.

### A program that stays

`Executor::start(Command)` starts a server that you speak to over its standard streams. It gets the same environment,
working directory, launcher, limits and isolation as every command, but no timeout and no output limit. The result is
a `Process`:

| Method | What it does |
|---|---|
| `take_stdin()`, `take_stdout()`, `take_stderr()` | Take a pipe out, each once. Read both outputs, or the program blocks when a pipe is full. |
| `id()` | The process ID, the launcher's when there is one. `None` once `exited` has returned. |
| `exited().await` | Wait until the program exited by itself. What it left behind in its process group is killed. |
| `stop(grace).await` | Close its standard input and wait, send `SIGTERM` to its process group and wait again, each at most `grace`. Then kill it with everything it started. |

- Drop a standard input you took before you call `stop`. Otherwise the program does not see the end of it.
- A dropped `Process` is killed at once, with everything it started. So is one whose `stop` you give up.
- On Windows there is no `SIGTERM`: the program is killed after the first `grace`.
- With a launcher on macOS, the `SIGTERM` also ends the launcher, and then the program is killed at once.

Two more methods help before a start. Neither starts anything:

- `Executor::find_program(&Command)` says which file a command would start, or why none. A name with a `/` is relative
  to the working directory. Any other is looked up on the `PATH` of the command, else of `ExecConfig::env`, else of
  your program. A relative directory in it counts from the working directory of the command, except on Windows.
- `Executor::parent_var(name)` is a variable of the parent environment, not of the one that commands get.

### The launcher

Without a launcher, which is the default, commands start directly. They keep running when your program is killed, they
cannot have resource limits, and there is no sandbox. On Linux, a command that is killed (at its timeout, when it is
cancelled, stopped by force or dropped) still takes along children that called `setsid`. After a command that ended by
itself or by `SIGTERM`, they stay.

A launcher is a program that calls `reins_tools::launch::dispatch()` as the first thing in `main`. Set
`ExecConfig::launcher` to its path, usually your own binary (`std::env::current_exe()`). The runtime does this for
itself. Each command then starts as `<launcher> --launch <your process ID> [options] -- <program> <arguments>`, in a
process group of its own. The launcher stays while the command runs:

- **It ends the command with your program.** It looks for its parent every 100 ms. When the parent is gone, also after
  `SIGKILL`, it kills the whole process group. It refuses to start when the parent is already gone.
- **It passes the end on.** It exits with the command's exit code, or ends by the same signal. A `SIGPIPE` becomes
  141.
- **It disables core dumps**, also those that Linux pipes to a program. One exception: when the launcher starts with a
  hard limit of 0 and is not privileged, such a program still gets the crash.
- **On Linux it reaches processes that left the group** with `setsid`. It is their *subreaper*: orphans become its
  children. It kills them when the command ends, times out or is cancelled, and when your program is gone. Not reached
  are the processes of a launcher that somebody else killed, and processes that a daemon started for the command.

Exit codes of the launcher itself: 125 when it could not set up (one line on standard error says why), 126 when the
program cannot be executed, 127 when it does not exist.

### Resource limits

`ExecConfig::limits` applies to each command. Every member is optional, and without it there is no limit. The
runtime's settings are `tools.limits`, and `workers.limits` for workers.

| Member | Limits | Values | Where |
|---|---|---|---|
| `memory_mb` | Address space, in MiB | 16 to 1,048,576 | Linux, FreeBSD, NetBSD |
| `cpu_seconds` | CPU time, in seconds | 1 to 2,592,000 | Every Unix system |
| `open_files` | Open file descriptors | 16 to 1,048,576 | Every Unix system |
| `file_size_mb` | Size of one written file, in MiB | 1 to 1,048,576 | Every Unix system |

- A limit needs a launcher. `Executor::with_config` refuses limits without one, a value out of range, and a limit that
  the platform cannot enforce, with a `validation_failed` that names the member. `Limits::check` makes the same test
  for a `Platform`. macOS does not enforce `memory_mb`, OpenBSD does not have it, and Windows has none of them.
- The command cannot raise a limit. A lower hard limit of your own process stays in force.
- Limits hold per process, not for all processes of a command together. The launcher itself is not limited.
- There is no limit on the number of processes, because the system counts all processes of the user, not of the
  command.

### Isolation levels

| Level | What it adds |
|---|---|
| `none` | Nothing beyond [what every command gets](#what-every-command-gets) |
| `process` | The same as `none`. The default. |
| `sandbox` | [The sandbox](#the-sandbox), on Linux with a launcher |

`Executor::available()` lists the levels that work on this machine, without a launcher never `sandbox`. Give the list
to your engine. For `sandbox`, it runs the complete setup once with the program `true`, and allows 10 seconds.
`sandbox_problem()` says why it does not work.

A tool that requires `sandbox` where it does not work fails with `isolation_unavailable`, `data.isolation`,
`data.tool` and `data.reason` `machine`. **Nothing runs with less isolation than required.** Each tool that runs
commands reports the levels of its executor through `Tool::contained`. The other tools leave that to the engine.

### The sandbox

A command in the sandbox

- has no network, only a loopback interface that is down;
- can write only in the workspace (for `Executor::run`: in `Command::writable`, or else its working directory), and in
  an empty temporary directory and home directory of its own, which are gone when it ends;
- cannot see the home directory of your user, so no keys, credentials or shell history;
- cannot see `/run` and `/var/run`, so it does not reach the sockets of the system bus, systemd, container daemons and
  the ssh and gpg agents;
- sees only its own processes, has no capabilities, and cannot gain privileges or mount anything;
- leaves nothing behind: every process it started ends with it, also after `setsid`.

It needs `unshare` (from util-linux) and a kernel that lets your user create user namespaces. The steps, in order:

1. `unshare --user --map-root-user --net --mount --pid --fork --kill-child` starts the launcher again in new
   namespaces.
2. Every mount becomes private, so that nothing reaches the host. The writable directories are opened. `/` is refused
   as one.
3. Every mount that a path can reach becomes read-only and keeps its other flags.
4. Empty `tmpfs` file systems cover the temporary directory (`TMPDIR` or `/tmp`), the home directory, `/run`,
   `/var/run` and `XDG_RUNTIME_DIR`. Only symbolic links at the top of `/run` are made again. The variables
   `DBUS_SESSION_BUS_ADDRESS`, `DBUS_SYSTEM_BUS_ADDRESS`, `SSH_AUTH_SOCK`, `GPG_AGENT_INFO` and `XDG_RUNTIME_DIR` are
   removed.
5. The writable directories are mounted again in their places, writable.
6. A new `/proc` shows only the processes of the sandbox.
7. Every capability is dropped and `no_new_privs` is set.
8. The working directory is entered. When it is hidden, that is an error. Only a worker that merely inherited it
   starts in `/` instead (`launch::Sandbox::any_directory`).

When a step fails, the command does not run and the exit code is 125.

### What is not protected

**At `none` and `process`, a command can do everything your user can:**

- read and change every file, including the original of a disposable copy, by its absolute path
- read your keys and the credential files of tools in your home directory; only environment variables are cleaned
- use the network, and the sockets of local services
- signal and inspect other processes of your user
- use all memory, CPU time and disk space, unless you set [limits](#resource-limits)

A check runs code that the model may have written. So `check` can do all of this, even when `exec.run` is not offered.

**In the sandbox**, these remain:

- Every other file that your user can read stays readable: other projects outside the home directory, `/etc`, `/opt`,
  mounted disks.
- A Unix socket in such a place can be connected to. Connecting is not writing.
- The kernel is shared. A flaw in it is a way out.
- Memory, CPU time and the workspace's disk space have no limit by default. The private temporary and home directories
  can each grow to half the memory. `file_size_mb` limits each file.
- The git tools do not run in it.

The sandbox also takes away things that some programs need:

- Programs installed below your home directory, such as `~/.cargo/bin/cargo` or those in `~/.local/bin`, are missing.
- What lives under `/run` is missing, such as `/run/wrappers` on NixOS or the `resolv.conf` of a stub resolver.
- When the launcher's binary is replaced while your program runs, the sandbox fails with 125 until you restart it.

For code you do not trust, run your whole program in a container or a virtual machine.

## Verified diffs

A verified diff is a git diff with two kinds of lines before it. They state what each file must be before and after,
so that the diff can be checked before it is applied. Workspaces produce it: `Workspace::diff`, `workspace.diff`, and
each entry of `result.diffs`. The format is defined in the
[protocol, section 5.6](../../protocol/README.md#56-verified-diffs), so the Go, Python and TypeScript bindings read
the same diffs.

### Format

```diff
reins-diff: {"base_revision":"rev_51277829b8d35ebaac9bdc2ebddfd2cb4e079f972c48b90e8c87d6162e8a9e10","revision":"rev_f40d41b3f8187c12c8f0d5d42d2e6d3620a0e834757cc663ee6fcf1e45d2f4b5","version":1}
reins-file: {"base":"sha256:e1a894022d1a082987b87adecb623438c9e386d86b2b621cff4a5fe7fdf7edc8","base_mode":"100644","path":"calc.py","result":"sha256:ba1a531f581d2e6094e978ed6f7aca7a8d92eeb62c6e7ad73ee692f7f18bc772","result_mode":"100644"}

diff --git a/calc.py b/calc.py
--- a/calc.py
+++ b/calc.py
@@ -1,2 +1,2 @@
 def add(a, b):
-    return a - b
+    return a + b
```

`base` or `result` is `null` when the file does not exist on that side. `git apply` and `patch` ignore the added
lines, so the text also works as a plain patch, and `git apply -R` undoes it.

The diff can hold new and deleted files, mode changes, symbolic links (mode `120000`), empty files, files without a
line feed at the end, and binary files. Binary content is written as a `GIT binary patch` with uncompressed data and
full `index` lines.

### Read and apply

| Function | What it does |
|---|---|
| `fetch(&engine, &run, &diff_ref)` | Read the diff of a run's result from the engine |
| `VerifiedDiff::parse(text)` | Read it from text. The empty text is a diff without changes. |
| `check(dir)` | Only step 1 below: check that each file is what the diff was made from. The other steps can still fail. |
| `apply_to(dir)` | Check, then apply. Returns the changed files. |
| `revert_from(dir)` | Undo it, with the same checks in the other direction |
| `files()`, `changes()`, `base_hashes()`, `result_hashes()` | What it touches |

`parse` is strict: exactly the known members, paths in increasing order, a section exactly where one is needed, and a
line feed after each line. `apply_to` then works in this order:

1. Read the state of each path, without following links. Its hash and mode must be those of the base.
2. Apply each hunk at exactly the stated place. There is no fuzz.
3. Compare the result with the stated hashes and modes.
4. Check that no path lies below a file or a link, and that each link stays inside `dir` and out of `.git`. The target
   of a link must be UTF-8 without a NUL character.
5. Write each file next to its destination and rename it into place.

Steps 1 to 4 write nothing. In step 5 each file is replaced in one step, but the diff is not one transaction: after a
crash, some files can be new and others old.

| Error | `data.reason` | Meaning |
|---|---|---|
| `stale_revision` | | A file is not what the diff was made from. `data.paths`, and the base revision in `data.expected`. |
| `validation_failed` | `bad_format` | The text is not a verified diff, or a hunk does not fit at its stated place |
| `validation_failed` | `bad_path` | A path is not allowed, also one inside `.git` or an alias of it |
| `validation_failed` | `not_regular` | A path is not a file, a directory or a link |
| `validation_failed` | `digest_mismatch` | The result does not have the stated hashes |

`data.file` names the file when the error is about one.

### Other diffs

`workspace.apply_patch` reads more than verified diffs: plain unified diffs with or without `a/` and `b/`, and the
output of `git diff` with renames, mode changes, `index` lines and quoted names. A hunk may be found at another line
than its header says, but its context must match exactly.

These are refused with `validation_failed`: copies (`git diff -C`), `Binary files … differ` lines, which have no
content, and binary patches written by git, which are compressed.

## Errors

The most common ones, by code. `data.stage` is `input` for arguments and `config` for options.

| Error | Meaning | More in |
|---|---|---|
| `stale_revision` | The content changed since the hash or diff was made. Read the files in `data.paths` again. | [Changes](#changes) |
| `validation_failed`, `data.file` | The path is not allowed | [Paths](#paths-and-symbolic-links) |
| `validation_failed`, `data.files` | The change would hide files | [Changes](#changes) |
| `validation_failed`, `data.reason` `not a regular file` | A pipe, a socket or a device | [Special files](#special-files) |
| `validation_failed`, `data.reason` `name_collision` | The name exists in another spelling, given in `data.existing` | [Name rules](#name-rules-on-every-platform) |
| `validation_failed`, `data.reason` `windows_name` | Windows cannot have a file of this name | [Windows](#windows) |
| `validation_failed`, `data.reason` `links_unsupported` | The change would create a link on Windows | [Windows](#windows) |
| `isolation_unavailable`, `data.reason` `machine` | The required isolation does not work here | [Isolation levels](#isolation-levels) |
| `isolation_unavailable`, `data.reason` `workspace` | No provider opens this kind of workspace | [Use it with an engine](#use-it-with-an-engine) |
| `isolation_unavailable`, `data.program` | `git` is not installed | [Git tools](#git-tools) |
| `not_found`, `data.workspace` | The workspace was discarded | [Deleting](#deleting-what-is-no-longer-needed) |
| `not_found`, `data.revision` | No run over this root has seen the revision | [Revisions](#revisions-and-snapshots) |
| `internal`, retryable | Another process holds a lock. Repeat the call. | [Opening and locks](#opening-and-locks) |

`Executor::run` and `start` return an `ExecError`. `into_error()` turns it into an `ErrorObject`, and `into_tool_error(name)`
adds `data.tool`.

## Limits

- **Large repositories.** The engine asks for the revision several times per tool call. Unchanged files are not read
  again, but the whole tree is walked each time. The first revision after a restart reads every file.
- **Disk space.** Stored content stays until the runs that used it are released and a collection runs. A collection
  skips a root that is in use.
- **A power cut during a copy.** The files of a new copy or fork are not flushed one by one, so a copy that is opened
  again after a power cut can lack files or hold cut ones. The list of its base revision is safe, so the damage shows
  as changes in the diff. A crash of the process alone does no harm.
- **Waiting.** A claim or an open gives up after about 5 seconds, also when the other process is only slow. A
  snapshot, or a read at a revision, waits at most 10 minutes for a collection of the same root.
- **Many runs.** A collection reads every marker of every run, which takes long in a state directory with many runs
  over large repositories. That is why `collect_garbage_if_pending` exists.
- **Processes that leave the group.** Without a launcher, a child that calls `setsid` can outlive a command that ended
  by itself or by `SIGTERM`, and your program. On Linux it ends with a command that is killed. On macOS it can always
  outlive the command. On Linux with a launcher, and in the sandbox, it ends with the command. On Linux this needs a
  `/proc` of the same PID namespace. Where it shows another one (`unshare --pid` without `--mount-proc`), only the
  process group is ended. A program that starts processes without pause can also leave some behind.
- **The probe of the sandbox** leaves an empty directory `reins-sandbox-probe-*` in the temporary directory when your
  program is killed during it.
- **Diffs of child runs** have at most 16 MiB (`MAX_JOINED_DIFF_BYTES`, not a setting). That is also the size of one
  protocol message, which limits a `patch` that comes from another process.
- See also the [race of paths against other processes](#paths-and-symbolic-links), and
  [what is not protected](#what-is-not-protected).

## Platforms

The tests run on Linux, macOS and Windows.

| | Linux | macOS | Windows |
|---|---|---|---|
| Workspaces, tools, checks, diffs | yes | yes | yes, but no new symbolic links |
| A command ends with your program | with a launcher | with a launcher | when your program is in a job, see [below](#windows) |
| Children that call `setsid` end too | with a launcher; without one when the command is killed | no | yes, by the job |
| Resource limits, with a launcher | all | all but `memory_mb` | none |
| Sandbox, with a launcher | where user namespaces are allowed | no | no |

### Name rules on every platform

**Aliases of `.git`** (`path::is_git_alias`) are treated as `.git` everywhere, because a repository written on Linux
may be checked out on Windows or macOS, where they lead to it. They are:

- `.git` in any case of letters, with characters that the file system HFS+ ignores (U+200C to U+200F, U+202A to
  U+202E, U+206A to U+206F, U+FEFF), with trailing dots or spaces, or followed by `:` and anything
- `git~` and digits, the short names of Windows

**Names that differ only in case.** Windows and macOS usually do not tell `A.txt` from `a.txt`, or two Unicode
spellings of one name. When a workspace is opened, a probe finds out (`DirWorkspace::name_folding()`): it looks up a
name of the root with the case of its letters swapped, or creates and removes a file in the state directory. On such a
file system, a path must have the spelling on disk. Names are compared in lower case and in the Unicode form NFC
(`path::fold_name`):

- a change in another spelling is refused with `validation_failed`, `data.reason` `name_collision`, `data.file` and
  `data.existing`
- a read in another spelling finds nothing (`not_found`)

### macOS

The launcher works as on Linux, but there is no subreaper, no sandbox and no memory limit.

### Windows

**Names.** Windows cannot have files with certain names (`path::windows_name_problem`). They are refused with
`validation_failed`, `data.reason` `windows_name` and `data.file`, and left out of listings. Other systems allow them,
so there they stay allowed.

- device names with any extension: `CON`, `PRN`, `AUX`, `NUL`, `CONIN$`, `CONOUT$`, `COM0` to `COM9`, `LPT0` to
  `LPT9`, also with the superscript digits 1 to 3
- names with one of `<>:"|?*` or a control character, so also alternate data streams
- names that end with a dot or a space

Paths of the forms `\\?\C:\x` and `\\?\UNC\server\share\x` are simplified before they are compared, and the case of a
drive letter does not matter. One that needs this form is refused.

**Programs.** `/` and `\` both separate directories. A name without an extension is tried with `.exe` and then `.com`,
never with the other extensions in `PATHEXT` (`exec::resolve_windows`). A batch file (`.bat`, `.cmd`) is refused,
because it runs in a shell: name `cmd.exe` and its arguments to run one. When a program is not found but its name with
`.cmd` is on the `PATH`, which is how npm installs programs, the error of `Executor::start` says so.

- `npm` and `npx` are batch files, so the detected checks `npm.test` and `npm.typecheck` do not run. `python.test`
  runs only where Python is installed as `python3`. Define checks of your own.
- More variables are inherited: `SystemRoot`, `PATHEXT`, `TEMP`, `TMP`, `USERPROFILE`, `SystemDrive` and
  `LOCALAPPDATA`.
- There are no signals. The exit code is the full code.

**Processes.** A *job* of Windows holds a command and every process it starts, and ends them together. With a
launcher, the command is in its job from the start. Without one, a process that the command starts in its very first
moment can escape.

A command ends with your program only when your program is in a job itself. The runtime does that for itself. In your
own program, call `reins_sys::job::contain_current_process()`.

**Resource limits** are refused, each by name. Reins has no unsafe code of its own to set them.

**Modes.** Windows has no executable bit. The mode of a file comes from the base revision and from the changes made,
so a script stays executable in a diff. A new file is a plain file. The workspace keeps this in `modes.json`, also for
other processes that open it.

**Symbolic links.** Existing links are read as links. A change that creates one is refused with `validation_failed`,
`data.reason` `links_unsupported`, before anything is written.

**Files in use.** A rename that fails because another program, such as a virus scanner, holds the file is tried again
up to 10 times in about 1.6 seconds. When a tree cannot be deleted because of read-only files, they are made writable
and the deletion is repeated once. Directories are flushed to disk as on Unix.

**Smaller differences.** The cache of file hashes uses the size, the times and the attributes, because the file index
is not available. Locks are files opened without sharing, where Unix uses `flock`. The file of a claim can stay behind
when the next process already has it open.

## Tests

`cargo test -p reins-tools` runs offline.

- The tests need the Rust and Go toolchains and `python3`. Set `REINS_SKIP_PYTHON_TESTS=1` to run without Python.
  Tests that need `git` are skipped without it, and say so.
- The sandbox tests are skipped, and say why, where the sandbox does not work. With `REINS_REQUIRE_SANDBOX=1` they
  fail instead. Use that on a machine that should have it.
- `launch`, `commands` and `sandbox` are programs that act as their own launcher. They accept test names, `--exact`,
  `--skip` and `--list`.
- On Windows, tests that need a POSIX shell do not run, and those that start `python3` are ignored unless you ask for
  them. Many Windows rules are also tested on Linux.
