# Language servers: reference

This page covers `reins-lsp`: every setting of a language server, what each preset does, what the tools take and return,
and every error. The [README](../../adapters/lsp/README.md) shows how to use it. The runtime has the same settings under
`lsp`: see [its reference](runtime.md#language-servers).

## Contents

- [Configuration](#configuration): [options](#options), [server settings](#server-settings)
- [Presets](#presets): [install](#install), [what a preset sets](#what-a-preset-sets), [other
  servers](#other-servers)
- [Tools](#tools): [arguments](#arguments), [answers](#answers), [diagnostics](#diagnostics)
- [When an answer is not complete](#when-an-answer-is-not-complete): [loading](#loading), [code that is left
  out](#code-that-is-left-out), [all notes](#all-notes)
- [Changes of the files](#changes-of-the-files)
- [Errors](#errors)
- [Server processes](#server-processes): [start and end](#start-and-end), [environment](#environment),
  [dependencies](#dependencies), [what they write](#what-they-write), [stopping](#stopping), [Windows](#windows),
  [servers that misbehave](#servers-that-misbehave)
- [Time and memory](#time-and-memory)
- [Rust API](#rust-api)
- [Tests](#tests)
- [Limits](#limits)
- [Platforms](#platforms)

## Configuration

The servers and how they are run are `Options`, which are read from JSON:

```json
{
  "servers": {
    "rust": {"preset": "rust-analyzer", "env": {"CARGO_HOME": {"from": "CARGO_HOME"}}},
    "go": {"preset": "gopls", "env": {"GOFLAGS": "-mod=readonly -tags=integration"}},
    "zig": {"command": ["zls"], "files": {"zig": "zig"}}
  },
  "wait_ms": 120000,
  "max_running": 2
}
```

`LanguageServers::new` checks them, and reads the variables that `env` copies. A bad configuration therefore fails
before anything starts, as a `ConfigError` with the JSON Pointer of the member, such as `/servers/go/env/GOFLAGS` or
`/wait_ms`. Unknown members are refused. Whether the programs are installed is not checked: the tools report a missing
one when they need it.

### Options

| Member | Default | Range | Meaning |
|---|---|---|---|
| `servers` | `{}` | | The servers by name. Without one there are no tools. |
| `init_ms` | 30 000 | 1 to 3 600 000 | How long a server may take from its start until it has answered `initialize`. |
| `wait_ms` | 60 000 | 1 to 3 600 000 | How long a call waits for a server that is still loading or checking. |
| `stop_ms` | 2000 | 1 to 3 600 000 | How long a server has to answer `shutdown`, then to exit, then to exit after SIGTERM. |
| `idle_ms` | 600 000 | 1 to 3 600 000 | A server that nobody asked for this long is stopped. A check is given up after this time too. |
| `max_running` | 4 | 1 to 64 | How many servers run at the same time. |

- A server name is 1 to 64 characters of `A-Z a-z 0-9 _ - .`. Notes and errors use it.
- A call never waits beyond its own deadline: it answers 2 s before it, or at half of a deadline under 4 s.
- `wait_ms` is worth raising for a large Rust workspace, whose first check with cargo takes longer than a minute. See
  [time and memory](#time-and-memory).

### Server settings

A server needs a `preset`, or a `command` and `files`.

| Member | Type | Default | Meaning |
|---|---|---|---|
| `preset` | `"rust-analyzer"`, `"gopls"`, `"pyright"` or `"typescript-language-server"` | | A server that Reins knows. See [presets](#presets). |
| `command` | array of strings | the preset's | The program and its arguments. Never run through a shell. |
| `files` | object: extension → language identifier | the preset's | The files the server handles. |
| `env` | object: variable → string or `{"from": NAME}` | `{}` | Added to the [environment](#environment) and to the preset's variables. |
| `initialization_options` | any JSON | the preset's | `initializationOptions` of the protocol, merged into the preset's, object by object. |
| `settings` | object | | What the server gets when it asks for its configuration (`workspace/configuration`). |

- **`command`**: the first item is looked up on the `PATH` unless it has a path separator.
- **`files`**: an extension without its dot. It belongs to one server: two servers with the same one are refused. The
  identifier is the one of the [protocol](https://microsoft.github.io/language-server-protocol/), such as `python`.
- **`env`**: your value replaces the preset's of the same name. `{"from": NAME}` copies a variable of the caller, which
  must be set. A name that [looks like a credential](tools.md#what-every-command-gets) is refused, also in `from`,
  because a server runs code of the project, which could read it.
- **`settings`**: the section `a.b` that a server asks for is the member `b` of the member `a`, and `null` when there is
  none.

## Presets

A preset holds what is different from server to server. Most of it cannot be configured, because a wrong value gives
wrong answers without a sign: when the server is ready, how it learns of a change, and what it leaves out.

### Install

| Preset | Files | Install | Tested with |
|---|---|---|---|
| `rust-analyzer` | `rs` | `rustup component add rust-analyzer rust-src` | rust-analyzer 1.97.0 |
| `gopls` | `go` | `go install golang.org/x/tools/gopls@latest` | gopls 0.20.0, Go 1.24.7 |
| `pyright` | `py`, `pyi` | `npm install -g pyright` | pyright 1.1.414 |
| `typescript-language-server` | `ts`, `mts`, `cts`, `tsx`, `js`, `mjs`, `cjs`, `jsx` | `npm install -g typescript-language-server typescript@5` | 6.1.0 with TypeScript 5.9.3 |

- **Rust** needs `rust-src`, the source of the standard library. Without it `rust-analyzer` tries to download it.
- **TypeScript** must be a version that has `tsserver.js`, such as 5. Version 7 has none. The one that is installed
  beside the server is used, not the one in the workspace. Without it, the server looks for one itself.

### What a preset sets

| Preset | Command | Variables |
|---|---|---|
| `rust-analyzer` | `rust-analyzer` | `CARGO_NET_OFFLINE=true`, `RUSTUP_AUTO_INSTALL=0` |
| `gopls` | `gopls` | `GOPROXY=off`, `GOTOOLCHAIN=local` |
| `pyright` | `pyright-langserver --stdio` | |
| `typescript-language-server` | `typescript-language-server --stdio` | |

The options that matter to you:

- **`rust-analyzer`** builds in a directory of its own, `target/rust-analyzer`, so it does not wait for your builds.
  Build scripts and macros run: without them, the code they make would be missing. `cargo check` runs only when
  diagnostics are asked for, and with `--locked`, so it never writes `Cargo.lock`. Change the features with
  `"initialization_options": {"cargo": {"features": "all"}}`.
- **`gopls`** checks one system and one set of build tags. Set others with `GOOS`, `GOARCH` and `GOFLAGS` in `env`.
  Your `GOFLAGS` replaces the preset's, so repeat `-mod=readonly` in it: it says that `go.mod` is not to be changed.
- **`pyright`** reads `pyrightconfig.json` or `pyproject.toml`. It takes the packages of the virtual environment that
  they name (`venvPath` and `venv`), else those of the `python` on the `PATH`. You can also name the interpreter with
  `"settings": {"python": {"pythonPath": "/work/app/.venv/bin/python"}}`. Without a configuration it may report errors
  that your own type checker does not.
- **`typescript-language-server`** does not download type packages by itself.

### Other servers

A server without a preset is asked in the same way, with these differences:

- Nothing shows that it has read the whole project. So `complete` is always `false`.
- It is asked when it reports no work for half a second.
- Diagnostics are asked for if it answers `textDocument/diagnostic`. Else they are what it pushes for an open file: at
  most 5 s are waited for that.

No such server is part of the tests with real servers.

## Tools

`LanguageServers::tools` gives four tools. All declare the effects `fs.read` and `exec`, and isolation `process`. They
are idempotent, so a call whose answer was lost may be repeated. They need a workspace on a directory: `local` or
`disposable`.

### Arguments

| Tool | Required | Optional |
|---|---|---|
| `code.definition` | `path`, `line`, `symbol` | |
| `code.references` | `path`, `line`, `symbol` | `limit` |
| `code.symbols` | `path` or `query`, one of them | `limit` |
| `code.diagnostics` | | `path`, `limit` |

- **`path`**: a file of the workspace, with `/`, as `workspace.search` prints it. An ignored file, a file outside the
  workspace and a symbolic link are refused.
- **`line`**: counted from 1.
- **`symbol`**: the name as it stands on that line. When it is there more than once, the first place where it is a whole
  word counts. Of `a::b` and `a.b` the last part is asked about.
- **`query`**: a part of a name, in any case of letters. Of `a::b` and `a.b` the last part is used. Names that are
  equal to it come first.
- **`limit`**: 1 to 1000, default 100. An outline (`code.symbols` with `path`) without a `limit` is not cut.

Every configured server that handles a file of the workspace gets a `query`, or a `code.diagnostics` without a path. One
that cannot be asked is named in the note, and the others still answer.

### Answers

```json
{
  "locations": [
    {"path": "src/main.rs", "line": 5, "column": 44, "text": "println!(\"the square: {}\", Square(2.0).area());"},
    {"external": "/home/user/.cargo/registry/src/index.crates.io-1949cf8c6b5b557f/itoa-1.0.19/src/lib.rs", "line": 106}
  ],
  "complete": true,
  "revision": "rev_9d6e6c48..."
}
```

| Member | When | Meaning |
|---|---|---|
| `locations` | definition, references | `path`, `line`, `column` and the `text` of the line. Outside the workspace only `external`, an absolute path, and `line`. |
| `symbols` | symbols | `name`, `kind`, `path`, `line`, and if the server says them `container` and `end_line` |
| `diagnostics` | diagnostics | `path`, `line`, `column`, `severity` (`error` or `warning`), `message`, and if there are any `code` and `source` |
| `complete` | always | Whether nothing is missing, except what `more` says |
| `note` | when `complete` is `false` | Why, and what to do instead |
| `more` | when it is `true` | The list was cut at `limit`, or at 54 KiB |
| `also_in` | references, when there are such files | Up to 20 files that contain the name as a whole word but no place of `locations`, also none that was cut |
| `also_in_count` | when not all of these are listed | How many there are |
| `revision` | always | The revision of the workspace that the answer is about |

- Lines and columns count from 1, columns in characters.
- Locations are sorted by path and line, diagnostics too, with all errors first. Each is listed once. An outline is in
  the order of the file.
- A `text` is cut at 200 characters, a message at 1000, a name at 200, a note at 1000.
- `kind` is the name that the protocol has for it: `function`, `struct`, `class`, `method`, `enum member`, ...
- References include the definition.

### Diagnostics

| Preset | Where they come from |
|---|---|
| `rust-analyzer` | The server's own errors, and `cargo check` of the whole workspace. Without `path`: only `cargo check`. |
| `gopls`, `pyright`, `typescript-language-server` | The server, file by file. |

- **They are a hint, not evidence.** Verification needs a [check](tools.md#checks): it runs the command that you chose,
  and its result is kept.
- **Broken callers are found.** After a change, `code.diagnostics` without a path also lists the errors in files that
  nobody touched.
- **`cargo check` stops at a broken crate.** Crates that depend on it are not checked, and the note says so.
- **One check at a time.** A second call joins the check that is running. A change of the files ends it, and the call
  starts another. When nothing has changed, the last result is used.
- **Many files.** Without `path`, at most 200 files are asked about for each server that is asked file by file, the
  changed ones first. The note says how many were left out.
- Hints and information of a server are not listed, and nothing outside the workspace.

## When an answer is not complete

`complete: false` never means that what is listed is wrong. It means that more may be there. The items that were found
are listed. The model is told in the description of each tool to read `note`.

### Loading

A server that has just started reads the project first. Its answers would be empty or partial until then, and most
servers do not say so. The tools know from each preset when it is ready, and wait up to `wait_ms`. After that the answer
is an empty list with the note `is still loading the project`. The server goes on loading, so the next call may find it
ready.

### Code that is left out

A server answers about what is built, and says nothing of the rest. The tools look for that and name it:

- **Files that are not built.** In Rust: a file that no `mod` includes, or one behind a `cfg` that is not set. In Go: a
  file for another system or build tag. `code.references` is not complete when such a file contains the name,
  `code.symbols` when it contains the text, and `code.diagnostics` without a path when there is one at all.
- **Files in no project.** In Rust and Go, files outside of every package or module. In TypeScript, up to 20 files that
  no `tsconfig.json` includes are opened and are then part of the answers. If there are more, the note says so.
- **Files that the configuration leaves out**, for `pyright`: `include` and `exclude`.
- **Several projects.** Packages, modules and `tsconfig.json` files in subdirectories are found, up to 50. In Rust and
  Go, a server looks in one project at a time: when another project uses the code, as a path dependency outside of the
  cargo workspace does, the note names the directory.

**What is not found out.** `complete` is about files, not about single uses. A server follows types, and these uses are
missing without a sign:

- a method call on a value whose type the server does not know, as in Python without annotations;
- a method call in a function or block that a `cfg` switches off, in the arguments of a macro that drops them, or in a
  comment;
- a use through text, such as reflection or `getattr`.

So search for the name too before something is renamed or removed.

### All notes

Each begins with the name of the server, unless it says otherwise. `...` stands for what differs.

| Note | What to do |
|---|---|
| `is still loading the project`, `is still checking the code`, `the check with cargo is still running` | Ask again later, or raise `wait_ms`. |
| `is busy with another question`, `did not answer in time` | Ask again. |
| `N language servers are running and busy` | Ask again, or raise `max_running`. |
| `left out ...: nothing in the build includes it, or it is for another system, tag or feature` | Search the file that it names. |
| `left out N of its files that are in no project it has loaded` | The same. |
| `reads N of M files, its configuration leaves the others out` | The same. |
| `looks in one project at a time, and more than one uses the code in ...` | Search for uses in the other projects. |
| `was told of 50 projects only`, `the project ... is too large for the server to analyse` | Search. |
| `finds nothing for "..." there` | The name may come from a dependency that is not installed, or from code that is not reached. |
| `reports a problem (...)` | The project does not load: the text is the server's. Correct it, or fetch the dependencies. |
| `cargo check could not run (...)` | The same. The text is cargo's. |
| `cargo does not check code that depends on a crate with errors` | Correct the errors that are listed first. |
| `lists at most N symbols for a name` | Ask with more of the name. |
| `N files were left out; ask about them with path`, `N files could not be checked` | Ask for them with `path`. |
| `the files changed while the servers were asked` | Ask again. |
| `gives no sign that it has read the whole project` | It has no preset. See [other servers](#other-servers). |
| `... could not be asked: ...` | One of several servers failed, for the reason given. |
| `... is larger than 2 MiB or not UTF-8 text` | Such a file is not asked about. |
| `no configured language server handles a file of this workspace` | |

## Changes of the files

Before every question the workspace is compared with what the server was told, by the content of the files. The server
is told of every file that was changed, added, renamed or deleted, whether a tool, a command or a person did it. The
answer is about this state, and `revision` names it.

- Questions at the same time about the same state run together. A change waits until they are answered.
- A server is started again when telling it is not enough: more than 500 files changed at once, a project came or went,
  a project file of `pyright` changed, or npm packages were installed for TypeScript.
- Ignored files are not compared.

## Errors

The codes below reach the controller as they are. `reason` is `data.reason`.

| What happened | Error |
|---|---|
| A wrong argument, or both or none of `path` and `query` | `validation_failed`, `data.stage` `input`, `data.path` where it is about one argument |
| `symbol` is not on the line | `validation_failed`. The message quotes the line. |
| No server handles the file; the file is ignored, or a symbolic link | `validation_failed`, `data.file` |
| There is no such file | `not_found` |
| The run has no workspace, or none on a directory | `tool_failed` |
| The program is not installed | `tool_failed`, `data.program`. Not retryable. |
| The server cannot be started: it exits, refuses `initialize`, or does not answer within `init_ms` | `tool_failed`, reason `server_unavailable`, retryable |
| The server exits or breaks the protocol while it is asked | `tool_failed`, reason `server_exited`, retryable |
| The server is stopped while it is asked | `tool_failed`, reason `server_stopped`, retryable |
| The server ended three times within a minute of its start | `tool_failed`, reason `server_keeps_ending`. It is not started again for a minute. |
| The server answers with an error | `tool_failed` with its message |
| The call was cancelled | `cancelled` |

Messages end with what the model can do instead, such as `use workspace.search instead`. They never contain the standard
error of a server. Its last 8 KiB go to the log of `LanguageServers::with_log` when a server ends by itself.

## Server processes

### Start and end

A server starts with the first question that needs it. There is one process for each configured server and workspace
directory. Runs on the same `local` directory share it; every disposable copy has its own.

It ends

- after `idle_ms` without a question;
- when `max_running` servers run and another one is needed: the one that was used longest ago goes, if it is idle;
- with its disposable workspace, when you wrap the workspaces in `LanguageServers::guard`;
- with `LanguageServers::stop`, or when the last reference to it is dropped.

### Environment

Servers are started by the [`Executor`](tools.md#a-program-that-stays) of `reins-tools`. They get

- the [variables that every command gets](tools.md#what-every-command-gets), such as `PATH` and `HOME`;
- the preset's variables, then `env`;
- a temporary directory of their own (`TMPDIR`, `TEMP` and `TMP`), which is deleted when they end. When your program is
  killed, it stays: a directory `reins-lsp-*` in the temporary directory of the system.

Nothing else is passed on. A toolchain outside its usual place needs its variable. This holds for `CARGO_HOME`,
`RUSTUP_HOME`, `GOPATH` and `GOMODCACHE`, and for a proxy (`HTTPS_PROXY`) when the server may download:

```json
{"preset": "gopls", "env": {"GOPATH": {"from": "GOPATH"}}}
```

### Dependencies

Servers read the dependencies that are installed. The presets for Rust and Go download nothing:

| Missing | What you see |
|---|---|
| A crate | `rust-analyzer` still answers about the code of the project, with the note `reports a problem (...)`. `cargo check` does not run. |
| A Go module | Uses in the module are complete. The definition of a name from the missing module `finds nothing`. Diagnostics have the error `could not import`. |
| A Python package | The same as in Go. The error is `Import "..." could not be resolved`. |
| An npm package | Uses in the project are complete. The definition of a name from the package is the line that imports it. The error is `Cannot find module`. |

To let a server download, change the variables of the preset:

```json
{
  "servers": {
    "rust": {"preset": "rust-analyzer", "env": {"CARGO_NET_OFFLINE": "false"}},
    "go": {"preset": "gopls", "env": {"GOPROXY": "https://proxy.golang.org,direct"}}
  }
}
```

The project needs its `Cargo.lock` or `go.sum`: they are never written. Without `Cargo.lock`, `cargo check` cannot run.

### What they write

The servers change no file that counts as content of the workspace: the tests with real servers compare every file.

- `rust-analyzer` writes `target/rust-analyzer` and `target/.rustc_info.json` in the workspace. A build script can write
  anywhere.
- `gopls` writes to your home directory: to the build cache of Go, to its own cache (`~/.cache/gopls` on Linux), and
  counters to `~/.config/go/telemetry`.

### Stopping

`LanguageServers::stop` sends `shutdown` and `exit`, closes the standard input, sends SIGTERM to the process group and
then SIGKILL, and waits up to `stop_ms` for each of the first three. All servers stop at the same time.
`LanguageServers::stop_limit` is the longest it takes: three times `stop_ms` and 1 s. No process of a server is left,
also none that it started.

An executor with a [launcher](tools.md#running-commands) starts servers through it. They then also end when your program
is killed.

### Windows

npm installs a program as a `.cmd` file. That is a batch file, which needs a shell, so it is not started, and the error
says so. Give the command for Node.js instead. `npm root -g` prints the directory for the path:

```json
{
  "servers": {
    "python": {
      "preset": "pyright",
      "command": ["node", "C:/Users/me/AppData/Roaming/npm/node_modules/pyright/langserver.index.js", "--stdio"]
    },
    "typescript": {
      "preset": "typescript-language-server",
      "command": [
        "node",
        "C:/Users/me/AppData/Roaming/npm/node_modules/typescript-language-server/lib/cli.mjs",
        "--stdio"
      ]
    }
  }
}
```

There is no SIGTERM: a server that does not exit is ended with everything it started.

### Servers that misbehave

A server is stopped, and the call fails with `server_exited`, when it

- writes something that is not a message, a header over 8 KiB, or a message over 64 MiB or nested too deeply;
- reads nothing for a minute, or sends requests without reading the answers.

A server cannot make the client run something or write a file: requests that ask for it, such as
`workspace/applyEdit`, are refused.

## Time and memory

Measured on Linux with 4 cores and the versions [above](#install), on parts of this repository. The dependencies were
there. Your projects differ, so take this as the order of size.

| | `rust-analyzer` | `gopls` | `pyright` | `typescript-language-server` |
|---|---|---|---|---|
| Code | this repository: 329 files, 217,000 lines | `bindings/go`: 109 files, 38,000 lines | `bindings/python`: 70 files, 29,000 lines | `bindings/typescript`: 75 files, 29,000 lines |
| First symbol search, with the start | 20 to 26 s, 42 s with an empty `target` | 0.8 to 1.3 s | 1.6 s | 2.7 s |
| References | 4.4 to 4.7 s | 0.2 to 1.1 s | 0.2 to 1.2 s | 0.4 to 0.6 s |
| First diagnostics of everything | 25 s, 83 s with an empty `target` | 1.8 s, 5.3 s with empty caches | 16 s | 4.5 s |
| Diagnostics after a change | 15 to 30 s | 1.2 to 2.7 s | 12.5 s | 3.9 s |
| Memory | 2.7 to 3.2 GB | 108 to 294 MB | 217 to 765 MB | 307 to 447 MB |

- The Rust numbers are for names with more than 100 uses, and for a change in a crate that all others depend on.
- 83 s is more than the default `wait_ms`: the first call then says that the check is still running, and a later one
  gets the result.
- A project of a few files takes 3 to 4 s and 560 to 670 MB with `rust-analyzer`, because it reads the standard library.
  The others take less than 1 s and 75 to 270 MB.

## Rust API

The crate needs Rust 1.89. The crate `reins` has it as `reins::lsp`, behind the feature `lsp`.

| Item | What it is |
|---|---|
| `LanguageServers::new(options, executor)` | The servers of a program, made once and used by every run. Nothing starts yet. Fails with `ConfigError { path, message }`. |
| `LanguageServers::with_log(options, executor, log)` | The same. `log` gets a text when a server ends by itself. |
| `LanguageServers::tools` | The four tools, or none without a server. |
| `LanguageServers::guard(workspaces)` | Your `WorkspaceProvider`, which now stops the servers of a workspace before it deletes the directory. |
| `LanguageServers::release(run)` | Stop the servers of the run's disposable workspaces. |
| `LanguageServers::stop` | Stop all, for good. |
| `LanguageServers::begin_stop(tasks)`, `stop_limit` | The same without waiting: the tasks added to your `JoinSet` end with the servers, at the latest after `stop_limit`. |
| `Options`, `ServerConfig`, `Preset` | The [configuration](#configuration). `Options::check` checks everything but whether the variables of `{"from"}` are set. |
| `MAX_MS`, `MAX_RUNNING` | The upper ends of the [ranges](#options). |

Dropping a `LanguageServers` stops its servers without waiting for them.

## Tests

```sh
cargo test -p reins-lsp
```

These tests need no language server. They run against a small server that is part of them and answers as the real ones
were seen to.

The tests with the real servers are ignored unless you ask for them. Install [all four](#install), then:

```sh
cargo test -p reins-lsp --test real -- --ignored
```

They ask each server about definitions, references, symbols and diagnostics. They change, add, rename and delete files
and ask at once. They compare the files of the workspace before and after, and look for processes that are left. For one
server, add a part of its name: `real_gopls`.

## Limits

- **Linux only with real servers.** On Windows and macOS only the tests with the small server run.
- **Other versions of the servers** than those [above](#install) are not tested. The check for Go code that is left out
  uses two commands of `gopls`, `gopls.packages` and `gopls.list_imports`. With a version that does not have them,
  answers about the whole workspace are never complete.
- **No sandbox** and no resource limits. A server runs code of the project with your permissions.
- **Reading only.** There is no rename, no formatting, no quick fix, no call hierarchy and no completion.
- **Ignored files** are not asked about. In a disposable copy they are missing, `node_modules` and `.venv` too, unless
  the workspace has [`copy_ignored`](tools.md#options).
- **Pushed diagnostics** of a server without a preset may come too late to be in the answer.

## Platforms

The offline tests run on Linux, Windows and macOS.
