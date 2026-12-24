# Language servers: reference

This page covers `reins-lsp`: every setting of a language server, what each preset does, what the tools take and return,
and every error. The [README](../../adapters/lsp/README.md) shows how to use it. The runtime has the same settings under
`lsp`: see [its reference](runtime.md#language-servers).

## Contents

- [Configuration](#configuration): [options](#options), [server settings](#server-settings)
- [Presets](#presets): [install](#install), [what a preset sets](#what-a-preset-sets), [other
  servers](#other-servers)
- [Tools](#tools): [arguments](#arguments), [answers](#answers), [`complete` and `also_in`](#complete-and-also_in),
  [diagnostics](#diagnostics)
- [When an answer is not complete](#when-an-answer-is-not-complete): [loading](#loading), [code that is left
  out](#code-that-is-left-out), [what is not found out](#what-is-not-found-out), [all notes](#all-notes)
- [Changes of the files](#changes-of-the-files)
- [Errors](#errors): [the log](#the-log)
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
    "go": {"preset": "gopls", "env": {"GOFLAGS": "-tags=integration"}},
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
| `idle_ms` | 600 000 | 1 to 3 600 000 | A server that nobody asked for this long is stopped. |
| `max_running` | 4 | 1 to 64 | How many servers run at the same time. |

- A server name is 1 to 64 characters of `A-Z a-z 0-9 _ - .`. Notes and errors use it.
- A call never waits beyond its own deadline: it answers 2 s before it, or at half of a deadline under 4 s.
- A check that takes longer than `idle_ms` is given up. A call that waits for it then fails with `tool_failed`.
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
| `initialization_options` | object | the preset's | `initializationOptions` of the protocol, merged into the preset's, object by object. |
| `settings` | object | | What the server gets when it asks for its configuration (`workspace/configuration`). A server without a preset is also sent all of it once after its start (`workspace/didChangeConfiguration`). |

- **`command`**: the first item is looked up on the `PATH` unless it has a path separator.
- **`files`**: an extension without its dot. It belongs to one server: two servers with the same one are refused. A file
  without an extension cannot be handled. The identifier is the one of the
  [protocol](https://microsoft.github.io/language-server-protocol/specifications/lsp/3.17/specification/#textDocumentItem),
  such as `python`, `shellscript`, or `cpp` for a C++ header.
- **`env`**: your value replaces the preset's of the same name. `{"from": NAME}` copies a variable of the caller, which
  must be set. A name that [looks like a credential](tools.md#what-every-command-gets) is refused, also in `from`,
  because a server runs code of the project, which could read it.
- **`settings`**: the section `a.b` that a server asks for is the member `b` of the member `a`, and `null` when there is
  none. `rust-analyzer` does not ask for them: use `initialization_options`.

## Presets

A preset holds what is different from server to server. Most of it cannot be configured, because a wrong value gives
wrong answers without a sign: when the server is ready, how it learns of a change, and what it leaves out.

### Install

| Preset | Files | Install | Tested with |
|---|---|---|---|
| `rust-analyzer` | `rs` | `rustup component add rust-analyzer rust-src` | rust-analyzer 1.97.0 and 1.100.1 |
| `gopls` | `go` | `go install golang.org/x/tools/gopls@latest` | gopls 0.20.0 and 0.25.0, Go 1.24.7 |
| `pyright` | `py`, `pyi` | `npm install -g pyright` | pyright 1.1.414 |
| `typescript-language-server` | `ts`, `mts`, `cts`, `tsx`, `js`, `mjs`, `cjs`, `jsx` | `npm install -g typescript-language-server typescript@5` | 6.1.0 with TypeScript 5.9.3 |

- **Rust** needs `rust-src`, the source of the standard library. Without it `rust-analyzer` tries to download it. A
  project with a `rust-toolchain.toml` uses its own toolchain. Run the command once more inside of the project.
- **Go**: `go install` puts `gopls` into `~/go/bin`, unless `GOBIN` or `GOPATH` is set. That directory must be on the
  `PATH`, and so must `go`. gopls 0.25.0 needs Go 1.27 to be built. Go fetches it by itself, unless `GOTOOLCHAIN` is
  `local`.
- **TypeScript** must be a version that has `tsserver.js`, such as 5. Version 7 has none. The one that is installed
  beside the server is used, never the one in the workspace: that would be code of the project. It is looked for beside
  the program that is started, so on the `PATH` that you gave in `env`, if you did. Without one the server is not
  started, and the message is `typescript (with lib/tsserver.js, beside typescript-language-server) is not installed`.
  For one in another place, set `"initialization_options": {"tsserver": {"path": "/opt/typescript/lib"}}`.

### What a preset sets

| Preset | Command | Variables |
|---|---|---|
| `rust-analyzer` | `rust-analyzer` | `CARGO_NET_OFFLINE=true`, `RUSTUP_AUTO_INSTALL=0`, `RUSTC_ICE=0` |
| `gopls` | `gopls` | `GOPROXY=off`, `GOTOOLCHAIN=local` |
| `pyright` | `pyright-langserver --stdio` | |
| `typescript-language-server` | `typescript-language-server --stdio` | |

The options that matter to you:

- **`rust-analyzer`** builds in a directory of its own, `target/rust-analyzer`, so it does not wait for your builds.
  Build scripts and macros run: without them, the code they make would be missing. `cargo check` runs only when
  diagnostics are asked for, and with `--locked`, so it does not write `Cargo.lock`. The server itself may: see
  [dependencies](#dependencies). Change the features with `"initialization_options": {"cargo": {"features": "all"}}`.
- **`gopls`** checks one system and one set of build tags. Set others with `GOOS`, `GOARCH` and `GOFLAGS` in `env`.
  Do not put `-mod=readonly` in `GOFLAGS`: it is Go's default, and given by hand it makes Go ignore `vendor`.
- **`pyright`** reads `pyrightconfig.json` or `pyproject.toml`. It takes the packages of the virtual environment that
  they name (`venvPath` and `venv`), else those of the `python` on the `PATH`. You can also name the interpreter with
  `"settings": {"python": {"pythonPath": "/work/app/.venv/bin/python"}}`. Without a configuration it may report errors
  that your own type checker does not.
- **`typescript-language-server`** does not download type packages by itself.

### Other servers

A server without a preset is asked in the same way, with these differences:

- Nothing shows that it has read the whole project. So `complete` is always `false`.
- It is asked when it reports no work for half a second. If it has no file open yet, one is opened first, because some
  servers read the project only then.
- It may not be able to answer all four tools. The note then says `cannot find references` or the like.
- It learns of an edit in the way that it asks for, and is told that a changed file was saved. After a change it first
  gets one small request (`textDocument/hover`). If it does not answer that within `wait_ms`, the note is
  `is still loading the project`.
- Diagnostics are asked for if it answers `textDocument/diagnostic`. Else they are what it pushes for open files, up to
  90 at a time. Some servers push nothing for a file without problems. For those the call waits 5 s for each 90 files,
  so 200 files take about 15 s. The note says that errors may be missing or that what is listed may be older than the
  last change.

These were tried on Linux:

| Language | Configuration | Tried with | What it answers | What else it needs, and what it writes |
|---|---|---|---|---|
| C and C++ | `{"command": ["clangd"], "files": {"c": "c", "h": "cpp", "cc": "cpp", "cpp": "cpp", "hpp": "cpp"}}` | clangd 18.1.3 and 21.1.8, with `cpp` and `h` | All four. Errors in files that nobody touched are found. | `compile_commands.json` in the project directory or in `build`. CMake writes it with `-DCMAKE_EXPORT_COMPILE_COMMANDS=ON`. Writes `.cache/clangd`. |
| Ruby | `{"command": ["ruby-lsp"], "files": {"rb": "ruby"}, "env": {"GEM_HOME": {"from": "GEM_HOME"}}}` | ruby-lsp 0.26.11, Ruby 3.3.6 | All four. Diagnostics are syntax errors. | `GEM_HOME` only when the gems are in a place of their own. The first start takes 8 to 15 s. Writes `.ruby-lsp`, which has a `.gitignore` for itself. |
| Python | `{"command": ["pylsp"], "files": {"py": "python"}}` | python-lsp-server 1.15.0 with pyflakes | Not `query`. Diagnostics look at one file at a time. | Its settings go below the member `pylsp`. |
| Shell | `{"command": ["bash-language-server", "start"], "files": {"sh": "shellscript", "bash": "shellscript"}}` | 5.8.1, with `sh` | All four. Diagnostics need `shellcheck`, which was not tried. | |
| YAML | `{"command": ["yaml-language-server", "--stdio"], "files": {"yaml": "yaml", "yml": "yaml"}}` | 2.0.0 | Definitions, outlines and diagnostics. Not references, not `query`. | |
| Lua | `{"command": ["lua-language-server"], "files": {"lua": "lua"}}` | 3.15.0 | All four. It pushes nothing for files without problems. | |
| Zig | `{"command": ["zls"], "files": {"zig": "zig"}}` | zls 0.14.0, Zig 0.14.1 | Not `query`. References only in files that it has read. Diagnostics are syntax errors. | The version that fits your Zig, and `zig` on the `PATH`. The first question takes 6 to 10 s. Writes `.zig-cache`. |

- **Empty answers.** The note `gives no sign that it has read the whole project` is always there. When there is nothing
  to see even after a while, the server often lacks a file that describes the project, such as `compile_commands.json`.
- **A server may leave files in the project**, such as `.cache` or `.zig-cache`. Unless they are ignored, they count as
  content: the revision changes between two questions, and they are in the diff of a run. Put the directory in
  `.gitignore` first, or in the workspace option [`ignore`](tools.md#options).
- **A disposable copy is another directory.** Generated files with absolute paths, such as `compile_commands.json`, do
  not fit there. Ignored directories such as `build` are not copied unless [`copy_ignored`](tools.md#options) is true.
  If the server needs them, use a `local` workspace.
- **Variables.** A server that is installed in a place of its own may need variables in [`env`](#environment), as Ruby
  does with `GEM_HOME`.

`clangd` is part of the [tests](#tests) with real servers. The others are not.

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
- **`line`**: counted from 1. `line` and `limit` are whole numbers. `1.0` is taken as `1`.
- **`symbol`**: the name as it stands on that line. The first place where it is a whole word counts. When there is none,
  the first place where it is part of a word does. For a later one, put what stands directly before it in front:
  `= timeout` in `self.timeout = timeout`. In JavaScript and TypeScript `$` belongs to a name. Of `a::b` and `a.b` the
  last part is asked about.
- **`query`**: a part of a name, in any case of letters. Of `a::b` and `a.b` the last part is used. Names that are
  equal to it come first.
- **`limit`**: 1 to 1000, default 100. An outline (`code.symbols` with `path`) without a `limit` is cut only at 54 KiB.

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
| `locations` | definition, references | `path`, `line`, `column` and the `text` of the line. Outside the workspace, and in ignored files such as `node_modules`, only `external`, an absolute path, and `line`. |
| `symbols` | symbols | `name`, `kind`, `path`, `line`, and if the server says them `container` and `end_line` |
| `diagnostics` | diagnostics | `path`, `line`, `column`, `severity` (`error` or `warning`), `message`, and if there are any `code` and `source` |
| `complete` | always | `true`: the server has read the project, and nothing is known to be missing except what `more` says. `also_in` can still name lines to look at: see [below](#complete-and-also_in). |
| `note` | when `complete` is `false` | Why, and what to do instead |
| `more` | when it is `true` | The list was cut at `limit`, or at 54 KiB together with `also_in` |
| `also_in` | references, when there are such lines | Up to 20 files with lines that have the name as a whole word and are not in `locations`, nor were cut from it: `path`, up to 10 `lines`, and `more` (`true`) when the file has others |
| `also_in_count` | when not all of these are listed | How many there are |
| `revision` | always | The revision of the workspace that the answer is about |

- Lines and columns count from 1, columns in characters. A line ends at a line feed, as for the other tools. `pyright`
  also ends one at a carriage return that stands alone, and the TypeScript server at that and at U+2028 and U+2029. In a
  file with such a character the lines in an answer are too high. A question about a symbol after it may be asked about
  another one: the answer then has a note and `complete: false`. `code.symbols` and `code.diagnostics` have no note.
- With `pyright`, `column` is one too high in the first line of a file that begins with a byte order mark and is not
  open in the server. The line and the text are right.
- Locations are sorted by path and line, diagnostics too, with all errors first. Each is listed once. An outline is in
  the order of the file.
- A `text` is cut at 200 characters, a message at 1000, a name at 200, a note at 1000.
- `kind` is the name that the protocol has for it: `function`, `struct`, `class`, `method`, `enum member`, ... For a
  `query`, the TypeScript server gives its own names: `const`, `let`, `type`, `alias`, `getter`, ...
- References include the definition. An import or export can give a thing another name, as in
  `from core import charge as pay`. You can ask about any of its names. The TypeScript server lists the uses of all of
  them, `pyright` those of the first name and of the one you asked about, and `rust-analyzer` those of the first name.
  Lines with the others are in [`also_in`](#complete-and-also_in). Where Python code imports one name from two modules,
  as with `try` and `except ImportError`, the uses of both functions are listed.
- The TypeScript server can take an import for a use although it leads to something else: to what an `index.ts` with
  `export *` exports itself under the same name. Such uses are left out of `locations`. Asked about `config`, the
  imports of `export default config.port` are left out too: they get the port.

### `complete` and `also_in`

`complete: true` means that the server has read the project and that nothing is known to be missing. It does not promise
that there is no other use. A server does not see [every use](#what-is-not-found-out), and one that it does not see may
be on a line of `also_in`. **So look at the lines of `also_in` before you rename or remove something.**

- `also_in` lists, by file, the lines that have the name as a whole word and that the server does not count as a use:
  `{"path": "a.py", "lines": [7, 11]}`. Such a line has another symbol of that name, a comment, a string, or a use that
  the server cannot see. Files of `locations` can be in it too.
- A line of `locations` is not listed, even if it has the name twice, or if `limit` cut it from the list.
- At most 20 files are listed, and 10 lines of each. `more: true` says that the file has others. `also_in_count` counts
  the files when not all are listed.
- Lines with another name that an import or export gives the symbol are listed too. At most six names are looked for. An
  import in `also_in` can give it a name that is not among them: ask about that one too.
- When not all fit, the lines that have only the name from the definition are left out first. The server lists its uses,
  so elsewhere it is mostly the name of something else, such as `Error` in Rust.
- `also_in` does not make `complete` false.
- Looked at are the files that the server handles, for TypeScript also `.vue`, `.svelte`, `.astro`, `.html` and `.mdx`,
  for Python also `.ipynb` and `.pyx`. A file that is larger than 2 MiB is listed without lines and with `more: true`.
- Not looked at are all other files, such as documentation and configuration, and vendored files of a Go module.

### Diagnostics

| Preset | Where they come from |
|---|---|
| `rust-analyzer` | The server's own errors, and `cargo check` of the whole workspace. Without `path`: only `cargo check`. |
| `gopls`, `pyright`, `typescript-language-server` | The server, file by file. |

- **They are a hint, not evidence.** Verification needs a [check](tools.md#checks): it runs the command that you chose,
  and its result is kept.
- **Broken callers are found.** After a change, `code.diagnostics` without a path also lists the errors in files that
  nobody touched. A server without a preset may not look for them.
- **`cargo check` stops at a broken crate.** Crates that depend on it are not checked. The note says so, and names the
  first error and its file.
- **Errors without a place are not seen.** `rust-analyzer` does not pass on an error of cargo that belongs to no line of
  a `.rs` file: a missing `#[panic_handler]`, a full disk, an error in an included file with another ending. The list
  can then be empty and `complete` be `true` although `cargo check` fails. Only a [check](tools.md#checks) shows them.
- **What only the server takes for an error.** When `cargo check` finds no error anywhere, an error that only
  `rust-analyzer` finds in the file of `path` is not listed. The answer is not complete, and the note quotes the error.
  Either the server is wrong, or cargo does not build the file. Without `path` nothing is said of such a file.
- **Code behind a cargo feature that is off is not checked.** That is an example or test whose `required-features` are
  off, or a function behind `#[cfg(feature = "...")]`. In the example or test `rust-analyzer` finds some errors by
  itself, but not a call of a function that is gone. In the function it finds none. The list is then empty and
  `complete` is `true`. To check such code, switch the features on in the configuration of the server:
  `"initialization_options": {"cargo": {"features": "all"}}`.
- **One check at a time.** A second call joins the check that is running. A change of the files ends it, and the call
  starts another. When nothing has changed, the last result is used.
- **Many files.** Without `path`, at most 200 files are asked about for each server that is asked file by file, the
  changed ones first. The note says how many were left out.
- **Vue, Svelte and Astro.** The TypeScript server does not read files that end in `.vue`, `.svelte` or `.astro`. When
  there are some, an answer without `path` is not complete and names one, unless another server is configured for them.
- **Large files.** A file that must be opened for its problems, and is larger than 2 MiB or not UTF-8 text, counts as
  one that could not be checked.
- Hints and information of a server are not listed, and nothing outside the workspace.

## When an answer is not complete

`complete: false` does not mean that what is listed is wrong. It means that more may be there. Only where the note says
`may be older` can something be listed that a change has already put right: some servers without a preset do not say
when they are done. The model is told in the description of each tool to read `note`. What `complete: true` means is
[above](#complete-and-also_in).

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
- **Files that Go leaves out by name.** Like `go build ./...`, `code.diagnostics` without a path leaves out directories
  and files named `testdata` or beginning with `_` or `.`, and says nothing of it. Ask about them with `path`.
- **Files in no project.** In Rust and Go, files outside of every package or module. In TypeScript, files that no
  project has are opened, up to 70 together with the file that is kept open for each project, and are then part of the
  answers. The first answer takes longer for it. When there are more, one of each directory is opened, which loads most
  projects. A file that is still in none is named when it contains the name or the text, and by `code.diagnostics`
  without a path in any case. A JavaScript project with more files needs a `jsconfig.json` for complete answers.
- **Files that the configuration leaves out**, for `pyright`: `include` and `exclude`. The server is asked about each
  file that contains the name or the text, and the note names what it left out. A file that was changed since the server
  was started is open, and part of the answers.
- **Several projects.** Packages, modules and `tsconfig.json` files in subdirectories are found, up to 50 in Rust and
  Go. A Rust package below another one without `[workspace]` is a project of its own, unless the upper one uses it by
  its path. In Rust and Go, a server looks in one project at a time: when another project uses the code, as a path
  dependency outside of the cargo workspace does, the note names the directory.
- **Files below `vendor`** are dependencies when `go mod vendor` or `go work vendor` made the directory: it lies beside
  a `go.mod` or `go.work` and has a `modules.txt`. `code.diagnostics` without a path does not list them, and they are
  not said to be left out. Ask about them with `path`. Another directory named `vendor`, such as `internal/vendor`, is code
  of the project. `gopls` does not search it, so the answer is not complete and names it.

When every Go file is said to be left out, look whether `go` is on the `PATH` of the server.

### What is not found out

`complete` is about files, not about single uses. `also_in` names the lines where a use may be that the server does not
see. Such uses are:

- a method call on a value whose type the server does not know, as in Python without annotations;
- a method call in a function or block that a `cfg` switches off, in the arguments of a macro that drops them, or in a
  comment;
- a call of a method through its trait, interface or base class, or of one that overrides it: ask about the method there
  too;
- in Python and Rust, a use under [another name](#answers). It is in `also_in`;
- in JavaScript, a use behind `require` or `module.exports`, when the name is another one there;
- a use through text, such as reflection or `getattr`;
- a use in a file that is not in the language of the server, such as a `.vue` file;
- a use behind an import that the server cannot resolve. For Go the answer is not complete then, and the note names the
  import;
- in Rust, a use in the body of a macro, and in a file that `include!` takes in;
- in Rust, a use in another crate that includes the same module file, such as `tests/common/mod.rs`;
- in Python, a use in a file that `exclude` names but that a file of the project imports.

`also_in` does not list a second use on a line of `locations`, or a use without the name. `code.symbols` with a `query`
does not look into files that the server does not handle, and does not say so.

### All notes

Each begins with the name of the server, unless it says otherwise. `...` stands for what differs.

| Note | What to do |
|---|---|
| `is still loading the project`, `is still checking the code`, `the check with cargo is still running` | Ask again later, or raise `wait_ms`. |
| `is busy with another question`, `did not answer in time`, `is started again` | Ask again later. |
| `N language servers are running and busy` | Ask again, or raise `max_running`. |
| `left out ...: it reports a problem (...)` | The project does not load. Correct it, or fetch the dependencies. This reason comes before the four below. |
| `left out ...: nothing in the build includes it, or it is for another system or feature` | Rust. Search the file that it names. |
| `left out ...: nothing in the build includes it, it is for another system or tag, or it is below a directory named vendor` | Go. The same. |
| `left out ...: no project it has loaded includes it` | TypeScript. The same. |
| `left out ...: its configuration does not include it` | `pyright`. The same. |
| `left out N of its files that are in no project it has loaded` | Rust and Go. The same. |
| `looks in one project at a time, and more than one uses the code in ...` | Search for uses in the other projects. |
| `was told of N projects only, and there are M` | Rust and Go. Search. |
| `the project ... is too large for the server to analyse` | TypeScript. Search. |
| `finds nothing for "..." there` | The name may come from a dependency that is not installed, or from code that is not reached. |
| `reports a problem (...)` | The project does not load: the text is the server's. Correct it, or fetch the dependencies. In Go also an import that cannot be resolved: uses in code that depends on it are not found. |
| `cargo check could not run (...)` | The same. The text is cargo's. |
| `cargo does not check code that depends on a crate with errors (...)` | Correct the error that it names, and ask again. |
| `cargo finds no error, but the server does in line N (...)` | Look at the line. Run a check that builds the file. |
| `"..." is another name for "...", given in ...; ask at "..." there for all uses` | What it is another name for could not be asked about, so only the uses of this name are listed. Ask at the first name, in the line that the note names. For a default export: ask where it is defined. |
| `did not say in time where "..." is defined, so uses under another name can be missing` | The uses of this name are listed. Ask again later. |
| `refused to say where "..." is defined, so uses under another name can be missing` | The same. Search for the other names. |
| `had no time for the other names of "..."` | `also_in` has only lines with this name. Ask again later. |
| `had no time to see where the imports lead to, so uses of something else can be among these` | TypeScript. Look at the lines before you change them, or ask again later. |
| `a file changed before ... had read it, so lines can be wrong` | Begins with these words. Ask again. |
| `also ends a line at a character that is in this file before the symbol, ...` | `pyright` and TypeScript. Search, or remove the character: see [lines](#answers). |
| `lists at most N symbols for a name` | Ask with more of the name. |
| `N files were left out; ask about them with path` | Ask about them with `path`. |
| `N files could not be checked, such as ...` | The reason is there: an error of the server, or `it is larger than 2 MiB or not UTF-8 text`. |
| `does not read N sources with code in its language, such as ...; only a check finds their errors` | Run a check, or configure a server for them. |
| `cannot find references`, `cannot find definitions`, `cannot find symbols by name`, `cannot list the symbols of a file` | The server is not able to do this. Search. |
| `has said nothing since the last change about ..., so what is listed may be older` | Ask again, or run a check. |
| `has said nothing about ..., so there may be errors that are not listed` | Some servers say nothing of a file without problems. A check tells. |
| `the files changed while the servers were asked` | Ask again. |
| `gives no sign that it has read the whole project` | It has no preset, so this note is always there. When the list is empty, ask again in a moment. See [other servers](#other-servers). |
| `... could not be asked: ...` | One of several servers failed, for the reason given. |
| `... is larger than 2 MiB or not UTF-8 text, so ... is not asked about it` | Search the file. |
| `no configured language server handles a file of this workspace` | |

An answer can have several notes, separated by a full stop. A note ends with what helps. When a server needs more time,
that is `use workspace.search now, or ask again later`. For `code.diagnostics` it is a [check](tools.md#checks) (`only a
check shows all errors`), since a search by text finds no errors. The note of an outline ends without advice, or with
`ask again later`.

## Changes of the files

Before every question the workspace is compared with what the server was told, by the content of the files. The server
is told of every file that was changed, added, renamed or deleted, whether a tool, a command or a person did it. The
answer is about this state, and `revision` names it.

- When a file changes while a question is being answered, the answer can already have the new text. The next question is
  right again.
- Questions at the same time about the same state run together. A change waits until they are answered.
- A server is started again when telling it is not enough: more than 500 files changed at once, a project came or went,
  a project file of `pyright` changed, a document that the server has open grew over 2 MiB or is not UTF-8 any more, or
  packages were installed for TypeScript or Python.
- Ignored files are not compared.

How newly installed packages are noticed:

- **TypeScript**: by `node_modules` of the workspace directory, of the projects, of up to 1000 other directories with
  a `package.json`, and of the directories above the workspace. A package that is written by hand into a scope that is
  there, such as `node_modules/@types`, or over one that is there, is not noticed. Change a file in
  `node_modules` itself, or start your program again.
- **Python**: by the `site-packages` of
  - the virtual environments directly in the workspace directory or in the directory of a project (one with
    `pyrightconfig.json` or `pyproject.toml`), or that directory itself;
  - the environment in `VIRTUAL_ENV`;
  - the Python in `python.pythonPath`, or else the first on the `PATH` of the server;
  - the user (`~/.local`) and the system (`/usr/local`).

  Not seen are a Python behind a shim such as pyenv's, packages of the user on macOS and Windows, and environments
  elsewhere.
- **Rust and Go** load the project again with each question about the whole workspace while something is missing. So
  what you fetched is seen. When loading takes more than 2 s, they do so only after ten times as long.

## Errors

The codes below reach the controller as they are. `reason` is `data.reason`.

| What happened | Error |
|---|---|
| A wrong argument, or both or none of `path` and `query` | `validation_failed`, `data.stage` `input`, `data.path` where it is about one argument |
| `symbol` is not on the line | `validation_failed`. The message quotes the line. |
| No server handles the file; the file is ignored, a symbolic link, or outside the workspace | `validation_failed`, `data.file` |
| There is no such file | `not_found`, `data.file` |
| The run has no workspace, or none on a directory | `tool_failed` |
| The program is not installed | `tool_failed`, `data.program`. Not retryable. |
| The server cannot be started: it exits, refuses `initialize`, or does not answer within `init_ms` | `tool_failed`, reason `server_unavailable`, retryable |
| The server exits or breaks the protocol while it is asked | `tool_failed`, reason `server_exited`, retryable |
| The server is stopped while it is asked | `tool_failed`, reason `server_stopped`, retryable |
| The server ended three times within a minute of its start | `tool_failed`, reason `server_keeps_ending`. It is not started again for a minute. |
| The server answers with an error | `tool_failed` with its message |
| The server's check takes longer than `idle_ms` | `tool_failed` |
| The run has ended, and its workspace is deleted | `not_found`, `data.workspace` |
| `LanguageServers::stop` was called before | `tool_failed` |
| The call was cancelled | `cancelled` |

When a server is missing, cannot be started, exits or is stopped, the message ends with what the model can do instead,
such as `use workspace.search instead`, or for `code.diagnostics` `only a check shows all errors`. When the server ran
but did not get as far as an answer to `initialize`, the message says that what it wrote is in the log.

### The log

The log says that a server could not be started, exited by itself, or was stopped for a fault. With it comes the end of
the server's standard error, at most 8 KiB. The errors of the tools never contain that text. A server that is missing,
or that Reins stops as planned, is not in the log.

The runtime writes the log to its standard error when it is started with `--log`. To see it:

| Language | Where it is set |
|---|---|
| Python | `runtime_options={"log": True, "stderr": sys.stderr, "settings": "settings.json"}` |
| Go | `Runtime: reins.Options{Args: []string{"--log", "--settings", "settings.json"}, Stderr: os.Stderr}` |
| TypeScript | `runtime: { runtimeLog: true, stderr: (text) => process.stderr.write(text), settings: "settings.json" }` |
| Rust | `LanguageServers::with_log(options, executor, \|text\| eprintln!("{text}"))` |

A server that was started with a wrong argument looks like this there:

```text
reins-runtime: [language servers] rust cannot be started: it exited before it answered initialize. The end of its standard error:
reins-runtime: [language servers] unexpected flag: `--nope`
```

## Server processes

### Start and end

A server starts with the first question that needs it. There is one process for each configured server and workspace
directory. Runs on the same `local` directory share it; every disposable copy has its own.

It ends

- after `idle_ms` without a question;
- when `max_running` servers run and another one is needed: the one that was used longest ago goes, if it is idle;
- with its disposable workspace, when you wrap the workspaces in `LanguageServers::guard`. Questions that the server
  already has then fail with `server_stopped`. Those that wait fail with `not_found`, and no server is started for them;
- with `LanguageServers::stop`, or when the last reference to it is dropped.

### Environment

Servers are started by the [`Executor`](tools.md#a-program-that-stays) of `reins-tools`. They get

- the [variables that every command gets](tools.md#what-every-command-gets), such as `PATH` and `HOME`;
- the preset's variables, then `env`;
- a temporary directory of their own, which is deleted when they end. When your program is killed, it stays: a directory
  `reins-lsp-*` in the temporary directory of the system. `TMPDIR`, `TEMP` and `TMP` name it, also when `env` has them;
- for `rust-analyzer`, `CARGO_RESOLVER_LOCKFILE_PATH`: a place outside the workspace for the `Cargo.lock` of a project
  that has none.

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
| A Go module | Uses in code that depends on the module may be missing: `code.references` has `complete: false` and the note `reports a problem (could not import ...)`. The definition of a name from the module `finds nothing`. Diagnostics have the error `could not import`. |
| A Python package | Uses in the project are complete. The definition of a name from the package `finds nothing`. The error is `Import "..." could not be resolved`. |
| An npm package | Uses in the project are complete, as far as the imports lead to code of the project. `also_in` names the lines where they do not. The definition of a name from the package is the line that imports it. The error is `Cannot find module`. |

To let a server download, change the variables of the preset:

```json
{
  "servers": {
    "rust": {"preset": "rust-analyzer", "env": {"CARGO_NET_OFFLINE": "false"}},
    "go": {"preset": "gopls", "env": {"GOPROXY": "https://proxy.golang.org,direct"}}
  }
}
```

The project needs its `Cargo.lock` or `go.sum`. Without `Cargo.lock`, `cargo check` cannot run. The servers do not write
`Cargo.lock`, `go.mod` or `go.sum`, with two exceptions:

- With a cargo older than 1.93, `rust-analyzer` may write a `Cargo.lock` into a project that has none.
- In a `go.work` workspace whose modules lack lines of `go.sum`, `gopls` writes `go.work.sum`, as `go build` does.

### What they write

The servers of the four presets change no file that counts as content of the workspace, with the two exceptions
[above](#dependencies): the tests with real servers compare every file. [Another server](#other-servers) may leave files
in the project.

- `rust-analyzer` writes `target/rust-analyzer` and `target/.rustc_info.json` in the workspace. A build script can write
  anywhere.
- `gopls` writes to your home directory: to the build cache of Go, to its own cache (`~/.cache/gopls` on Linux), and
  counters to `~/.config/go/telemetry`.

### Stopping

`LanguageServers::stop` sends `shutdown` and `exit`, closes the standard input, sends SIGTERM to the process group and
then SIGKILL, and waits up to `stop_ms` for each of the first three. All servers stop at the same time.
`LanguageServers::stop_limit` is the longest it takes: three times `stop_ms` and 1 s.

**Give the executor a [launcher](tools.md#the-launcher).** Servers then start through it, and end when your program is
killed. On Linux nothing that they started is left, however they end.

What a server started ends with it. The exception is a process that moved to a session of its own (`setsid`):

| | With a launcher | Without one |
|---|---|---|
| Linux | It ends too. | It ends when the server is killed. It can stay when the server crashed, or ended by itself or by SIGTERM. |
| macOS | It can stay. | It can stay. |
| Windows | It ends too. | It ends too. |

On macOS the SIGTERM also ends the launcher, and the server is killed right after it.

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

- writes something that is not a message, such as one that is not an object, a header over 8 KiB, or a message over
  64 MiB or nested too deeply;
- reads nothing for a minute, or sends requests without reading the answers;
- reports more than 50,000 things that are kept: files with diagnostics, work that goes on, registrations.

It gets an error when it asks for more than 1000 settings at once.

A server cannot make the client run something or write a file: requests that ask for it, such as
`workspace/applyEdit`, are refused.

## Time and memory

Measured on Linux with 4 cores, `rust-analyzer` 1.97.0 and the other versions [above](#install), on parts of this
repository. The dependencies were there. Your projects differ, so take this as the order of size.

| | `rust-analyzer` | `gopls` | `pyright` | `typescript-language-server` |
|---|---|---|---|---|
| Code | this repository: 329 files, 217,000 lines | `bindings/go`: 109 files, 38,000 lines | `bindings/python`: 70 files, 29,000 lines | `bindings/typescript`: 75 files, 29,000 lines |
| First symbol search, with the start | 20 to 26 s, 42 s with an empty `target` | 0.8 to 1.3 s | 1.6 s | 2.7 s |
| References | 4.4 to 4.7 s | 0.2 to 1.1 s | 0.2 to 1.2 s | 0.4 to 0.6 s |
| First diagnostics of everything | 25 s, 83 s with an empty `target` | 1.8 s, 5.3 s with empty caches | 16 s | 4.5 s |
| Diagnostics after a change | 15 to 30 s | 1.2 to 2.7 s | 12.5 s | 3.9 s |
| Memory | 2.7 to 4.3 GB | 108 to 294 MB | 217 to 765 MB | 307 to 447 MB |

- The Rust numbers are for names with more than 100 uses, and for a change in a crate that all others depend on.
- A search for a name in Rust also asks for the outline of each built file with the text, about 25 ms each.
- 83 s is more than the default `wait_ms`: the first call then says that the check is still running, and a later one
  gets the result.
- A project of a few files takes 3 to 4 s and 560 to 670 MB with `rust-analyzer`, because it reads the standard library.
  The others take less than 1 s and 75 to 270 MB.

## Rust API

The crate needs Rust 1.89. The crate `reins` has it as `reins::lsp`, behind the feature `lsp`.

| Item | What it is |
|---|---|
| `LanguageServers::new(options, executor)` | The servers of a program, made once and used by every run. Nothing starts yet. Fails with `ConfigError { path, message }`. |
| `LanguageServers::with_log(options, executor, log)` | The same. `log` is called with the texts of [the log](#the-log). |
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

The tests with the real servers are ignored unless you ask for them. Install [all four](#install) and `clangd`, then:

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
  answers about the whole workspace are never complete. That Go loads a project again uses a rule of `gopls` for
  `vendor/modules.txt`, seen with 0.20.0 and 0.25.0.
- **No sandbox** and no resource limits. A server runs code of the project with your permissions.
- **Reading only.** There is no rename, no formatting, no quick fix, no call hierarchy and no completion.
- **Ignored files** are not asked about. In a disposable copy they are missing, `node_modules` and `.venv` too, unless
  the workspace has [`copy_ignored`](tools.md#options).

## Platforms

The offline tests run on Linux, Windows and macOS.
