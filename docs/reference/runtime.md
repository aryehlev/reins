# The runtime process: reference

This page covers every flag, setting, default, limit and error of `reins-runtime`; to install it and try it, start with
the [README](../../runtime/README.md).

- [Command line](#command-line): [flags](#flags), [exit status](#exit-status),
  [standard output and standard error](#standard-output-and-standard-error)
- [Settings](#settings): [a full example](#a-full-example), [process and storage](#process-and-storage),
  [retention](#retention), [built-in tools](#built-in-tools), [models](#models), [isolation](#isolation),
  [process workers](#process-workers), [MCP](#mcp), [LSP](#lsp), [HTTP](#http), [HTTP limits](#http-limits),
  [children](#children),
  [what a host may provide](#what-a-host-may-provide), [controllers and context](#controllers-and-context),
  [observers](#observers), [artifacts and media](#artifacts-and-media), [results and evidence](#results-and-evidence)
- [Model endpoints and keys](#model-endpoints-and-keys): [endpoints](#which-endpoints-a-run-may-name),
  [keys](#which-key-goes-where), [replay files](#replay-files)
- [Isolation and limits](#isolation-and-limits): [who is trusted with what](#who-is-trusted-with-what),
  [levels](#isolation-levels), [resource limits](#resource-limits), [credentials](#credentials)
- [Where names come from](#where-names-come-from)
- [The host connection](#the-host-connection)
- [What the host serves](#what-the-host-serves): [`provide`](#changing-it-with-provide),
  [context builders](#context-builders), [observers](#observer-batches), [artifacts](#artifacts-of-a-call),
  [IDs and late replies](#ids-and-late-replies)
- [Workers](#workers): [start and environment](#start-and-environment), [handshake](#handshake),
  [restarts](#restarts), [launcher](#launcher), [sandbox](#sandboxed-workers), [stopping](#stopping)
- [HTTP endpoint](#http-endpoint): [routes](#routes), [order of checks](#order-of-checks),
  [authentication](#authentication), [principals](#principals), [event streams](#event-streams),
  [shutdown](#http-shutdown-and-recovery), [threat model](#threat-model)
- [Remote workers](#remote-workers): [announce](#announce), [lease](#lease), [reply](#delta-renew-and-reply),
  [expiry](#expiry-and-cancellation), [restarts](#restarts-and-durable-leases)
- [MCP servers](#mcp-servers)
- [Language servers](#language-servers)
- [Child runs](#child-runs)
- [Storage and recovery](#storage-and-recovery): [shutdown](#shutdown), [recovery](#recovery), [takeover](#takeover),
  [run directories](#run-directories), [retention sweeper](#retention-sweeper)
- [Platforms](#platforms)
- [Embedding in Rust](#embedding-in-rust)

Errors are written here as a code and the members of `data` that matter: "`denied`, `data.reason` `env_not_allowed`".
The codes are in the [protocol, section 4](../../protocol/README.md#4-errors).

## Command line

```text
reins-runtime [--settings FILE] [--store memory|sqlite:PATH] [--state-dir DIR]
              [--recover] [--lease-ms N] [--allow-endpoint URL]...
              [--allow-endpoint-key NAME=URL]... [--allow-key-env NAME]...
              [--allow-env-from NAME]... [--http ADDR] [--stdio]
              [--http-address-file FILE] [--isolation-claims accept|refuse]
              [--log]
reins-runtime [--settings FILE] --store sqlite:PATH --compact
reins-runtime --help | --version
```

### Flags

The settings file is read first, wherever `--settings` stands. Flags then override it or add to its lists.
`--flag=value` works as well as `--flag value`.

| Flag | Setting | What it does |
|---|---|---|
| `--settings FILE` | | Read the settings file. |
| `--store memory`, `--store sqlite:PATH` | `store` | Where runs are stored. |
| `--state-dir DIR` | `state_dir` | Where working copies are kept. |
| `--recover` | `recover: true` | Continue the unfinished runs of the store. |
| `--lease-ms N` | `lease_ms` | How long this process owns an active run without renewing it. N > 0. |
| `--allow-endpoint URL` | adds to `models.allow_endpoints` | Allow a model endpoint that receives no key. Repeatable. |
| `--allow-endpoint-key NAME=URL` | adds to `models.allow_endpoints` | Allow an endpoint and the variable `NAME` as its key. Repeatable; one URL's entries are merged. |
| `--allow-key-env NAME` | adds to `models.allow_key_env` | Allow a key variable for a provider's own endpoint. Repeatable. |
| `--allow-env-from NAME` | adds to `workers.allow_env_from` | Allow workers to be given a variable of the runtime. Repeatable. |
| `--http ADDR` | `http.listen` | Serve HTTP on a loopback address. |
| `--stdio` | `http.stdio: true` | Serve standard input and output next to HTTP. |
| `--http-address-file FILE` | `http.address_file` | Write the bound address to a file. |
| `--isolation-claims accept`, `refuse` | `isolation.peer_claims` | Whether to believe the isolation a peer's tool declares. |
| `--log` | `log: true` | Diagnostics on standard error. |
| `--compact` | | Compact the SQLite file and exit (below). |
| `--help`, `-h`, `--version` | | Print the usage, or `reins-runtime <version>`, and exit. |

- `--http` takes `127.0.0.1:PORT`, `[::1]:PORT`, `localhost:PORT`, or a port alone, which means 127.0.0.1. Port 0 picks
  a free port. The callers and their tokens can only come from the settings file.
- `--compact` needs a SQLite store (`--store` or `store`). It rewrites the file without free pages, turns on the page
  reclaiming that `retention.reclaim_pages` uses, prints
  `compacted sqlite:<path>: <n> bytes before, <m> bytes after`, and exits with 0. If a runtime uses the file, it changes
  nothing and exits with 1 (`in_use`). It cannot be combined with `--http`, `--stdio` or `--recover`. Of the settings
  file, only `store` and `sqlite` matter to it.

### Exit status

| Status | When |
|---|---|
| 0 | Clean stop: end of input, SIGTERM, SIGINT, a connection fault, `--help`, `--version`. |
| 1 | It could not be set up: see below. |
| 2 | Bad arguments or a bad settings file. |

Status 1 covers what only shows when settings are applied: a store or state directory that cannot be opened, an
unreadable replay file, a token file without a valid token, an MCP program that is not found, a variable that an MCP or
language server's `env` copies and that is not set, an address that cannot be bound, a wrong option inside
`tools.checks`, a `models.replay` provider with the name of a built-in one. Status 2 covers unknown flags, a missing
value, a value for a flag that takes none, `--settings` given twice, unknown settings and values out of bounds. A
language server that is not installed stops nothing: its tools say so ([Language servers](#language-servers)).

### Standard output and standard error

- Standard output carries protocol messages only, one JSON object per line, each flushed. `--help`, `--version` and
  `--compact` print text instead. With HTTP alone, nothing is read from standard input or written to standard output.
- Nothing is interactive: no prompts, no colours, no terminal handling.
- Standard error is silent without `--log`, except for the one line that says why the program could not start, with
  status 2 followed by the usage text, and on Windows one that says it could not join a job object
  ([Platforms](#platforms)).
- With `--log`, every diagnostic is one line that starts with `reins-runtime: `. Control and bidirectional formatting
  characters in quoted text are written as escapes such as `\u{a}`, so that no peer can start a line of its own.
- With `--log`, each line a worker writes to its standard error is forwarded as
  `reins-runtime: [the worker <name> of run <run>] <line>`, and one of an MCP server as
  `reins-runtime: [the MCP server <name>] stderr: <line>`. Without `--log` they are discarded.
- With `--log`, a language server that cannot be started, exits by itself or is stopped for a fault is reported in lines
  that start with `reins-runtime: [language servers] `: its name, and the end of its standard error, at most 8 KiB.
  Nothing else of what it writes there is kept. One that is not installed is not reported: only the tool says so.
- Workers never block on standard error: it is always read. Bytes that are not UTF-8 become U+FFFD. A line over 8 KiB is
  cut (`... (<n> more bytes)`), and a last line without a line feed is still forwarded.
- Log lines are written synchronously: with `--log`, the host must read the runtime's standard error.

## Settings

A settings file is one JSON object. Every member is optional, and an unknown one is refused. Settings configure the
process: a run configuration arrives with each `start` and cannot change them. A value out of bounds stops the runtime
before it serves, with a message that names the setting, such as
`results.result_bytes must be between 1048576 and 16711680 (bytes), not 5`.

In the tables, `a..b` includes both ends. Times are milliseconds, sizes are bytes.

### A full example

```json
{
  "store": "sqlite:/var/lib/reins/runs.db",
  "state_dir": "/var/lib/reins/state",
  "recover": true,
  "lease_ms": 30000,
  "log": false,
  "sqlite": {"allow_network_filesystem": false},
  "retention": {"workspaces_after_ms": 604800000, "runs_after_ms": 2592000000},
  "children": {"per_spawn": 8, "depth": 2, "concurrency": 4},
  "isolation": {"peer_claims": "accept"},
  "observers": {"queue_events": 4096, "deadline_ms": 5000},
  "context": {"items": 1024},
  "artifacts": {"put_bytes": 1048576, "call_puts": 16},
  "media": {"item_bytes": 2097152},
  "tools": {
    "checks": {"detect": "base", "timeout_ms": 600000},
    "exec": [{"argv": ["cargo", "fmt", "--check"]}, {"argv": ["cargo", "test"], "extra_args": true}],
    "limits": {"cpu_seconds": 1800, "file_size_mb": 1024}
  },
  "models": {
    "allow_endpoints": [
      "http://127.0.0.1:8000/v1",
      {"url": "https://llm.example/v1", "key_env": ["LLM_KEY"]}
    ],
    "allow_key_env": ["TEAM_ANTHROPIC_KEY"]
  },
  "workers": {
    "hello_ms": 10000, "max_restarts": 3, "stop_ms": 2000,
    "allow_env_from": ["GOCACHE"], "limits": {"open_files": 4096}
  },
  "mcp": {
    "servers": {
      "tracker": {
        "command": ["python3", "-m", "tracker_mcp"],
        "env": {"TRACKER_URL": "http://127.0.0.1:9000", "TRACKER_TOKEN": {"from": "TRACKER_TOKEN"}},
        "effects": ["net"],
        "tools": {"search": {"effects": [], "idempotent": true}}
      },
      "scratch": {"command": ["/opt/scratch-mcp/bin/server", "--stdio"], "scope": "run"},
      "docs": {
        "url": "https://mcp.example/mcp",
        "token": {"file": "/etc/reins/docs-mcp.token"},
        "effects": ["net"],
        "elicitation": true
      }
    },
    "init_ms": 10000,
    "http": {"max_concurrent": 16}
  },
  "lsp": {
    "servers": {
      "rust": {"preset": "rust-analyzer"},
      "go": {"preset": "gopls", "env": {"GOFLAGS": "-tags=integration"}},
      "zig": {"command": ["zls"], "files": {"zig": "zig"}}
    },
    "max_running": 4
  },
  "http": {
    "listen": "127.0.0.1:8411",
    "principals": {
      "ci": {"tokens": [{"file": "/etc/reins/ci.token"}], "host": true},
      "desk": {"tokens": [{"env": "REINS_DESK_TOKEN"}], "host": true, "act_for_others": true},
      "runner": {"tokens": [{"file": "/etc/reins/runner.token"}], "workers": ["ci-runner"]},
      "team-a": {
        "tokens": [{"file": "/etc/reins/team-a.token"}],
        "host": true, "runs": "own", "remote_workers": ["ci-runner"]
      }
    },
    "cors": {"origins": ["https://console.example"]},
    "limits": {"connections": 256, "streams_per_principal": 16}
  }
}
```

### Process and storage

| Setting | Type | Default | What it does |
|---|---|---|---|
| `store` | `"memory"` or `"sqlite:<path>"` | `"memory"` | Where runs are stored. In memory they end with the process. |
| `state_dir` | path | a temporary directory | Where working copies are kept. Set it whenever runs must survive the process. |
| `recover` | bool | `false` | Continue the unfinished runs of the store ([Recovery](#recovery)). |
| `lease_ms` | > 0 | 60000 | How long a run stays owned by a process that does not renew it. |
| `log` | bool | `false` | Diagnostics, and the standard error of workers and servers, on standard error. |
| `sqlite.allow_network_filesystem` | bool | `false` | Open a SQLite file on a network or FUSE file system. |

- `sqlite:<path>` uses [`reins-sqlite`](sqlite.md). The file is created if missing, but its directory must exist. Every
  process on the machine that opens it shares it. A file that cannot be opened ends the runtime with status 1 and a
  reason such as `schema_too_new` or `not_a_reins_store`.
- `state_dir` is created if missing and never removed. Working copies, object stores and revision manifests are under
  `<state_dir>/workspaces`. The default is a new directory (mode 0700) under the system's temporary directory, removed
  when the runtime stops. Every process that recovers a run needs the same `state_dir`.
- `recover` is off by default because, with a shared store, the hosts should decide which process takes over a run. A
  host can always recover one run with `resume`, or by resolving, signalling or cancelling it.
- Without `sqlite.allow_network_filesystem`, a file on NFS, SMB, sshfs or a Windows share is refused (status 1,
  `network_filesystem`): SQLite's locks and write-ahead log are unsafe there. Set it only when exactly one machine ever
  opens the file and its locks are known to work. It does not make sharing between machines safe.

### Retention

Off by default. The sweeper is described under [Storage and recovery](#retention-sweeper).

| Setting | Type | Default | What it does |
|---|---|---|---|
| `retention.workspaces_after_ms` | 0..31536000000 | never | Delete the working copies of a run this long after it ended. |
| `retention.runs_after_ms` | 0..31536000000 | never | Remove a run this long after it ended. Not less than `workspaces_after_ms`. |
| `retention.sweep_interval_ms` | 1000..86400000 | 60000 | How often the sweeper runs while either period is set. |
| `retention.sweep_batch` | 1..10000 | 100 | Runs handled per sweep and pass. The next sweep goes on from there. |
| `retention.reclaim_pages` | 0..1048576 | 4096 | Free pages given back to the file system by a sweep that removed runs. |

After `workspaces_after_ms` a run keeps its result, events and artifacts. After `runs_after_ms` it is `not_found` for
every operation, on both transports.

### Built-in tools

| Setting | Type | Default | What it does |
|---|---|---|---|
| `tools.checks` | object | see below | Options of the tool `check`. |
| `tools.exec` | array of `{"argv": [...], "extra_args": bool}` | `[]` | The commands `exec.run` may run. Empty: the tool does not exist. |
| `tools.limits` | object | `{}` | [Resource limits](#resource-limits) of `check`, `exec.run` and git. |

- `tools.checks` takes `detect` (`"base"`, `"current"`, `"off"` or a bool), `profiles` (checks you define yourself),
  `isolation` (`"process"`, `"sandbox"`, `"none"`) and `timeout_ms`. By default it finds the checks from files such as
  `Cargo.toml` in the base revision, and runs them at `process` for at most 600000 ms. See [checks](tools.md#checks).
- A call of `exec.run` must start with the `argv` of one entry. It may add arguments only when that entry has
  `extra_args: true`. Each `argv` names a program: an empty one is refused. See [running
  commands](tools.md#running-commands).

### Models

| Setting | Type | Default | What it does |
|---|---|---|---|
| `models.allow_endpoints` | array of URL or `{"url", "key_env": [NAME]}` | `[]` | The `base_url`s a run may name, and the keys each may receive. |
| `models.allow_key_env` | array of variable names | `[]` | Extra key variables for a provider's own endpoint. |
| `models.replay` | object: name → `{"file", "sequential"}` | `{}` | Providers that answer from a [recording](#replay-files). |

Each URL is `http` or `https`, with a host and without credentials. Trailing slashes are ignored. A `models.replay` name
may not be `anthropic` or `openai`. The rules are under [Model endpoints and keys](#model-endpoints-and-keys).

### Isolation

| Setting | Type | Default | What it does |
|---|---|---|---|
| `isolation.peer_claims` | `"accept"` or `"refuse"` | `"accept"` | Whether to believe a peer's tool that says it is isolated ([levels](#isolation-levels)). |

### Process workers

| Setting | Type | Default | What it does |
|---|---|---|---|
| `workers.hello_ms` | > 0 | 10000 | How long a worker has to answer `hello`. |
| `workers.max_restarts` | ≥ 0 | 3 | How often a worker that exited is started again, per run and worker. |
| `workers.stop_ms` | > 0 | 2000 | How long a worker has to exit after its input was closed. Then it is killed. |
| `workers.allow_env_from` | array of variable names | `[]` | Runtime variables that `{"from": NAME}` may copy into a worker. |
| `workers.limits` | object | `{}` | [Resource limits](#resource-limits) of workers and of MCP servers with a `command`. |

An entry of `workers.allow_env_from` that cannot be the name of a variable is refused: it could never match.

### MCP

A server name is 1 to 64 characters of `A-Z a-z 0-9 _ -` and does not start with `-`. `S` stands for
`mcp.servers.<name>`. How servers behave is under [MCP servers](#mcp-servers).

| Setting | Type | Default | What it does |
|---|---|---|---|
| `mcp.servers` | object: name → server | `{}` | The servers whose tools runs may use. |
| `S.command` | non-empty array of strings | | The program and its arguments. Required unless `url` is set. |
| `S.url` | string | | A server reached over HTTP instead. |
| `S.token` | `{"file": PATH}` or `{"env": NAME}` | | The bearer token of a `url` server. |
| `S.env` | object: variable → string or `{"from": NAME}` | `{}` | Added to the [baseline environment](#start-and-environment). |
| `S.effects` | array of effect classes | all | What the server's tools can do, unless `tools` says it. |
| `S.idempotent` | bool | `false` | Whether a call may be sent again after the server exited during it. |
| `S.tools` | object: MCP tool name → `{"effects", "idempotent"}` | `{}` | The same for single tools. Each member is optional. |
| `S.scope` | `"runtime"` or `"run"` | `"runtime"` | One process for all runs, or one for each active run. |
| `S.elicitation` | bool | `false` | Let tools ask for input. |
| `S.sampling` | `{"role", "max_tokens"}` | | Let tools ask for a model call on this role. `max_tokens` 1..1000000, default 4096. |
| `S.roots` | bool | `false` | Tell the server the path of the call's workspace. |
| `S.input_rounds` | 1..64 | 8 | Rounds of `roots` questions answered within one call before it fails. |
| `mcp.init_ms` | > 0 | 10000 | Time to start a server: process, version probe, handshake, list of tools. |
| `mcp.probe_ms` | > 0 | 3000 | How long `server/discover` may take before the server is treated as an older one. |
| `mcp.stop_ms` | > 0 | 2000 | Time to exit after its input was closed, and again after SIGTERM. |
| `mcp.max_inline_bytes` | integer | 32768 | Content kept in a tool's value. More is stored as an artifact. |
| `mcp.continuations` | 1..65536 | 1024 | Calls waiting for input that are kept per server. The oldest goes first. |
| `mcp.continuation_ms` | 1000..604800000 | 86400000 | How long such a call can be continued. |
| `mcp.http.max_response_bytes` | 1024..268435456 | 16777216 | The largest answer of a `url` server: a JSON body or one event. |
| `mcp.http.max_notifications` | 0..1000000 | 10000 | Notifications taken from one call's stream. |
| `mcp.http.max_concurrent` | 1..256 | 16 | Requests in flight to one `url` server. |
| `mcp.http.connect_ms` | 100..120000 | 10000 | Time to connect to a `url` server. |

- `command` never goes through a shell. Its first item is looked up on the runtime's `PATH` unless it has a path
  separator. A program that is not found is a setup error (status 1, `mcp.servers.<name>.command.0`).
- `url` is `https`, or `http` to a loopback host, without user information or fragment, at most 2048 bytes. `url` does
  not go with `command` or `env`, and `token` does not go with `command`.
- `token` is read when the runtime starts: trimmed, 1 to 8192 visible ASCII characters. It is sent to that server only
  and never appears in an event, error, result or log line. Its variable may not be one that leaves the process
  elsewhere: not in `workers.allow_env_from`, `models.allow_key_env`, a `key_env`, or the `env` of an MCP or language
  server (status 2).
- `env` with `{"from": NAME}` copies a variable of the runtime. No allowlist applies, because you wrote these settings,
  but the variable must be set (status 1, `mcp.servers.<name>.env.<KEY>`).
- `scope: "run"` with `url` gives each run a link of its own, for an older server that keeps session state.
- `elicitation` and `sampling` work with servers of the current MCP revision only. `roots` is off by default because it
  gives away an absolute path of this machine.

### LSP

A server name is 1 to 64 characters of `A-Z a-z 0-9 _ - .`. `L` stands for `lsp.servers.<name>`. How servers behave is
under [Language servers](#language-servers).

| Setting | Type | Default | What it does |
|---|---|---|---|
| `lsp.servers` | object: name → server | `{}` | The language servers. With at least one, the tools `code.*` exist. |
| `L.preset` | `"rust-analyzer"`, `"gopls"`, `"pyright"` or `"typescript-language-server"` | | A server the runtime knows: its command, its files, and how to tell that it is ready. |
| `L.command` | non-empty array of strings | the preset's | The program and its arguments. Required without a preset. |
| `L.files` | object: extension → language identifier | the preset's | The files it handles, such as `{"zig": "zig"}`. Required without a preset. |
| `L.env` | object: variable → string or `{"from": NAME}` | `{}` | Added to the environment of every command, and to the preset's variables. |
| `L.initialization_options` | object | the preset's | Merged into the preset's, object by object. |
| `L.settings` | object | | What the server gets when it asks for its configuration (`workspace/configuration`). A server without a preset is also sent all of it once after its start (`workspace/didChangeConfiguration`). |
| `lsp.init_ms` | 1..3600000 | 30000 | Time from the start of a server to its answer to `initialize`. |
| `lsp.wait_ms` | 1..3600000 | 60000 | How long a call waits for a server that is still loading or checking. |
| `lsp.stop_ms` | 1..3600000 | 2000 | Time to answer `shutdown`, then to exit, then to exit after SIGTERM. |
| `lsp.idle_ms` | 1..3600000 | 600000 | A server that nobody asked for this long is stopped. |
| `lsp.max_running` | 1..64 | 4 | Servers running at once. There is one for each configured server and workspace. |

- An extension belongs to one server. Two servers with the same one are refused, naming it.
- `command` never goes through a shell. Whether the program is installed is not checked at the start.
- A variable in `env` replaces the preset's of the same name.
- `env` must not hold secrets: a language server runs code of the project, which could read them. A name that looks like
  one, such as `API_KEY` or `GITHUB_TOKEN`, is refused, as the name of the variable and in `from`. The variable of an
  MCP server's or a principal's token is refused whatever its name (status 2).
- A variable that `{"from": NAME}` copies must be set (status 1, `lsp.servers.<name>.env.<KEY>`).

### HTTP

Without `http`, only standard input and output are served. `P` stands for `http.principals.<name>`. A *principal* is a
named caller with its own tokens.

| Setting | Type | Default | What it does |
|---|---|---|---|
| `http.listen` | `IP:PORT` | `127.0.0.1:8411` | The address. Only a loopback address is accepted (status 2 otherwise). |
| `http.stdio` | bool | `false` | Serve a host on standard input and output as well. |
| `http.address_file` | path | | Where to write the bound address: `127.0.0.1:41234` and a line feed. |
| `http.principals` | object: name → principal | (required) | Who may call. At least one. |
| `P.tokens` | array of `{"file": PATH}` or `{"env": NAME}` | (required) | Where the caller's tokens are read when the runtime starts. |
| `P.host` | bool | `false` | May call the host operations: start, read and control runs. |
| `P.workers` | array of worker names | `[]` | The worker names it may announce and serve. |
| `P.act_for_others` | bool | `false` | May answer a request in the name of another `identity`. |
| `P.process_workers` | bool | `false` | May start runs whose workers are programs on this machine. |
| `P.runs` | `"all"` or `"own"` | `"all"` | The runs it can see: all, or those it started over HTTP. |
| `P.remote_workers` | array of ≤ 1024 worker names | any | The remote workers its runs may name. |
| `http.cors.origins` | non-empty array of origins | | Browser origins that may call. Absent: no CORS headers. |
| `http.max_wait_ms` | ≥ 30000 | 60000 | The cap on `wait_ms` of `events`, `result` and `lease`. |
| `http.lease_ms` | > 0 | 30000 | How long a remote worker's lease lasts unless renewed. |
| `http.heartbeat_ms` | 1..15000 | 15000 | Silence on an event stream before a `: keep-alive` comment. |

- `listen` in the file is an IP address and a port. `localhost:PORT` and a port alone work only with `--http`.
- The address file is written atomically once the endpoint listens, and removed at shutdown.
- A token is 32 to 1024 characters of the bearer-token alphabet of RFC 6750; white space around it is trimmed. It
  belongs to one principal. Otherwise the runtime does not start (status 1). The message names the principal and the
  file or variable, never the token. Several tokens per principal allow rotation.
- The variable of a token may not be one that leaves the process elsewhere: not in `workers.allow_env_from`,
  `models.allow_key_env`, a `key_env`, an MCP server's `env` or `token`, or a language server's `env`.
- A principal's name is a protocol `Name`. It is recorded as the `identity` of its answers to requests.
- An origin is written exactly as a browser sends it, such as `https://console.example`: in lower case, without a
  default port or a trailing slash. Any other form would never match, so it is refused.
- The protocol asks for an `http.lease_ms` of at least 10000. Smaller values are for tests.

### HTTP limits

All are `http.limits.<name>`, integers above 0; the two marked * are at least 16.

| Name | Default | What it bounds | One more |
|---|---|---|---|
| `connections` | 256 | Open connections | is closed at once |
| `requests_in_flight` | 1024 | Requests being answered, and operations at work whose client left | `internal`, `data.reason` `too_many_requests`, `Retry-After: 1` |
| `waits_per_principal` * | 16 | Waiting `events`, `result` and `lease` | is answered at once, with `Retry-After: 1` |
| `streams_per_principal` * | 16 | Event streams | gets only `retry: 5000`, with `Retry-After: 5` |
| `leases_per_principal` | 256 | Active leases of one principal | `lease` answers 204 with `Retry-After: 1` |
| `leases_total` | 4096 | Active leases | the same |
| `queued_per_worker` | 4096 | Requests waiting for one worker name | fails its call: `internal`, `data.reason` `too_many_requests` |
| `stream_queue` | 64 | Messages queued for one event stream | see [Event streams](#event-streams) |
| `stream_stall_ms` | 10000 | How long a durable event waits for room in that queue | the reader is disconnected |
| `header_read_ms` | 30000 | Time to read a request's head, and the life of an idle connection | the connection is closed |
| `body_read_ms` | 30000 | Time to read a request's body | the connection is closed |
| `write_stall_ms` | 10000 | How long a client may take no byte of an answer | the connection is closed |

An event stream counts as a request in flight only while it is set up.

### Children

For [child runs](#child-runs).

| Setting | Type | Default | What it does |
|---|---|---|---|
| `children.enabled` | bool | `true` | Offer child runs to hosts and workers. Off: no run can spawn. |
| `children.per_spawn` | 1..64 | 8 | Children of one `spawn`. More: `validation_failed`, `data.reason` `fan_out`. |
| `children.per_run` | 1..256 | 32 | Children one run creates over its life. |
| `children.depth` | 1..8 | 2 | The deepest child. A run at this depth cannot spawn. |
| `children.concurrency` | 1..64 | 4 | Children of one parent at work at once. The parent's `max_concurrency` may ask for fewer. |
| `children.engine_active` | 1..1024 | 64 | Child runs this process drives at once, and so their process workers. |
| `children.output_bytes` | 1024..8388608 | 1048576 | The largest `finish` output of a child. |
| `children.join_bytes` | 65536..12582912 | 8388608 | The largest value of a `join` event. |

### What a host may provide

How many of each a host may provide at once on its connection, those of `hello` included. `hello` itself is not bounded;
a later [`provide`](#changing-it-with-provide) is.

| Setting | Type | Default |
|---|---|---|
| `host.max_controllers` | 1..4096 | 256 |
| `host.max_tools` | 1..8192 | 1024 |
| `host.max_models` | 1..4096 | 256 |
| `host.max_policies` | 1..1024 | 64 |
| `host.max_context_builders` | 1..1024 | 64 |
| `host.max_observers` | 1..256 | 16 |

### Controllers and context

| Setting | Type | Default | What it does |
|---|---|---|---|
| `controllers.run_info_bytes` | 65536..8388608 | 2097152 | The largest `run_info` of a decide request. |
| `context.items` | 1..65536 | 4096 | Items a context builder may report for one model call. |

- `run_info` tells a controller that negotiated it about its run: the tools in the order of `config.tools`, the features
  of each model role, `config.verify`, `config.grants` and `config.controller.options`. Nothing else of the
  configuration is in it.
- A run whose `run_info` is larger is refused at `start`, before anything is created: `validation_failed`, `data.reason`
  `too_large`, `data.path` `/config/tools`, `data.limit`, `data.bound` `controllers.run_info_bytes`. A run recovered
  under a smaller bound fails at its next decision.
- One decide request may carry both, so `controllers.run_info_bytes` and `children.join_bytes` may be at most 14680064
  (14 MiB) together. A file over that is refused, naming both.
- Too many context items fail the model attempt: `model_failed`, whose `data.cause` is `validation_failed` with
  `data.stage` `output`, `data.reason` `too_many`, `data.bound` `context.items`.

### Observers

For [observers](#observer-batches), which receive events in batches.

| Setting | Type | Default | What it does |
|---|---|---|---|
| `observers.queue_events` | 16..65536 | 1024 | Events queued for one observer and run. |
| `observers.queue_bytes` | 65536..67108864 | 4194304 | Bytes of that queue. |
| `observers.batch_events` | 1..4096 | 256 | Events in one batch. |
| `observers.batch_bytes` | 4096..8388608 | 1048576 | Bytes in one batch. A larger event travels alone. |
| `observers.deadline_ms` | 100..300000 | 10000 | Time to answer a batch. |
| `observers.flush_ms` | 0..60000 | 5000 | How long a queue is still delivered after its run ended here. |

When a queue is full, the oldest events are dropped and counted. The observers of a run share one `flush_ms`, so its
workers and MCP servers of scope `run` stop at most that long after it ended.

### Artifacts and media

| Setting | Type | Default | What it does |
|---|---|---|---|
| `artifacts.put_bytes` | 4096..8388608 | 4194304 | Content of one artifact that a call stores. |
| `artifacts.call_puts` | 1..1024 | 64 | Artifacts one call stores. |
| `artifacts.call_bytes` | 1048576..268435456 | 33554432 | Bytes all of them add. |
| `artifacts.call_reads` | 1..65536 | 1024 | Artifact reads of one call, and references taken from its request. |
| `artifacts.run_bytes` | 1048576..4294967296 | 268435456 | Bytes the calls of one run store while it is active in this process. |
| `media.item_bytes` | 1024..8388608 | 5242880 | Decoded size of one image or document of a model call. |
| `media.call_bytes` | 1024..10485760 | 8388608 | Decoded size of all of them in one call. |

- The artifact bounds hold on every path: a host's `put_artifact`, a worker's, a remote worker's and a built-in tool's.
  Over a bound: `validation_failed` (HTTP 422), `data.stage` `input`, `data.reason` `too_large` or `too_many`,
  `data.limit`, `data.bound` the setting, and `data.size` for a size.
- `artifacts.run_bytes` starts at zero again when another process recovers the run.
- A media block over its bound, inline or read from an artifact, fails the call: `validation_failed`, `data.bound` the
  setting.

### Results and evidence

| Setting | Type | Default | What it does |
|---|---|---|---|
| `results.result_bytes` | 1048576..16711680 | 16711680 | The largest result of a run, and the largest page of `events`. |
| `results.evidence_item_bytes` | 1024..1048576 | 262144 | The largest evidence item of a tool. |
| `results.revision_evidence_bytes` | 65536..8388608 | 4194304 | Evidence one revision of a workspace collects, that of joined children included. |
| `results.diff_files_bytes` | 0..1048576 | 262144 | The longest file list of a diff reference. |

- The default of `results.result_bytes` is 16 MiB less 64 KiB. It keeps every `result`, final event and page of `events`
  within the 16 MiB message limit of both transports.
- A `finish` whose result would be larger (output, diffs, evidence and usage together) fails the run:
  `controller_failed`, `data.reason` `result_too_large`, `data.limit`, `data.size`, `data.bound`
  `results.result_bytes`, `data.cause` `internal`.
- A controller's failure is bounded the same way. Its error is then in `data.cause`, without its `data` and with at most
  4096 bytes of its message, so a host always sees `run.failed`.
- Evidence over the item bound fails the call: `validation_failed`, `data.reason` `evidence_limit`. A `join` that would
  exceed the revision bound is refused with `too_large`.
- A file list over its bound is left out. The host then reads the files from the diff artifact.

## Model endpoints and keys

The built-in providers `anthropic` and `openai` send the runtime's keys, while run configurations arrive over the wire.
So the settings decide where a run may send requests and which key goes there. Providers that a host or worker serves
are not checked: they use their own keys. How the adapters map requests is in [models](models.md).

### Which endpoints a run may name

- `anthropic` without `base_url` uses Anthropic's endpoint, or `ANTHROPIC_BASE_URL` from the runtime's environment.
  Whoever starts the runtime chose it, so it is always allowed.
- `openai` has no default endpoint. Every `openai` binding needs a `base_url` that `models.allow_endpoints` lists.
- A binding, primary or fallback, whose `options` set a `base_url` that is not listed makes `start` fail, and no run is
  created. The error does not repeat the URL:

```json
{
  "code": "denied",
  "message": "the run configuration sets a model endpoint this runtime does not allow; the runtime's settings must list it in models.allow_endpoints",
  "data": {"source": "settings", "path": "/config/models/coder/options/base_url", "reason": "endpoint_not_allowed"}
}
```

Every refusal of a configuration by the settings is `denied` with `data.source` `settings`, so that a host can tell it
from a denial by a policy. `prices` is not checked: it changes reported costs, not where anything is sent.

### Which key goes where

`api_key_env` in a binding's options names the variable whose value is sent as the key. If a run could name any
variable, it could have a secret of the runtime sent to a server it was not meant for. So each key is tied to a place:

| Binding | Key it may use |
|---|---|
| `anthropic`, no `base_url` | `ANTHROPIC_API_KEY`, or a variable of `models.allow_key_env`. Naming none: that, or `ANTHROPIC_AUTH_TOKEN`. |
| `openai`, no `base_url` | It has no endpoint. It may name `OPENAI_API_KEY` or a variable of `models.allow_key_env`. |
| `base_url` listed with `key_env` | A variable of that entry's `key_env`, which `api_key_env` must name. |
| `base_url` listed as a bare URL | None. |

- The variable of the other provider is always refused.
- An `openai` binding that names no variable sends no key.
- An `anthropic` binding with a `base_url` and no `api_key_env` would send `ANTHROPIC_API_KEY` or
  `ANTHROPIC_AUTH_TOKEN`. It is allowed only when the entry's `key_env` lists both.
- Anything else is `denied`, `data.reason` `key_env_not_allowed`, `data.path`
  `/config/models/<role>/options/api_key_env`, or `.../base_url` when the binding names no variable.

### Replay files

A provider of `models.replay` answers from a file, without network or keys. The file holds one recorded model call per
line, as `reins_models::RecordingProvider` writes it ([recording and replay](models.md#recording-and-replay)):

```json
{"v": 1, "key": "sha256:<hex>", "role": "coder", "provider": "recorded", "args": {"messages": []}, "deltas": [{"text": "Hel"}, {"text": "lo"}], "value": {"text": "Hello", "tool_calls": [], "stop": "end", "usage": {"input_tokens": 3, "output_tokens": 1}}, "usage": {"input_tokens": 3, "output_tokens": 1}}
```

| Member | What it is |
|---|---|
| `v` | 1 |
| `key` | `sha256:` and the hash of the call (below) |
| `args` | The call's `ChatRequest` |
| `deltas` | The `ChatDelta`s sent before the outcome |
| `value` | A `ChatOutput` ([protocol, section 7.7](../../protocol/README.md#77-models-and-the-canonical-chat-shapes)) |
| `usage` | Optional |
| `error` | An error object, instead of `value` and `usage`, for a call that failed |
| `model`, `options` | Those of the binding, when it has them |

- By default a call gets the recordings with its key, in file order, then the last of them again. The key is the
  SHA-256, in hex, of the RFC 8785 canonical JSON of `{"args", "model", "options", "provider"}`, with `null` for a
  `model` or `options` that the binding does not have.
- With `"sequential": true` keys are ignored, so any string will do, and the n-th call gets the n-th line. That lets a
  test write the file by hand.
- A call without a recording, or beyond the last line, fails with `model_failed`.

## Isolation and limits

### Who is trusted with what

- **A run that names `command` workers runs programs of its choice as the runtime's user.** They get none of the
  runtime's environment beyond the baseline and what you allow, but they can read every file and reach every service
  that user can. What they return travels on the wire like any tool value.
- **Built-in tools run programs too.** `check` runs the project's own test command, such as the `test` script of a
  `package.json`, which the run itself may have edited. `exec.run` runs what `tools.exec` lists.
- **Language servers run code of the project too,** such as build scripts and procedural macros of a Rust crate.
- So accept workers only from parties that you would let run code as that user. Better, run the runtime as a user, or in
  a container, that holds nothing else of value.
- On Linux the program makes itself non-dumpable at start (`PR_SET_DUMPABLE` 0), so a worker without `CAP_SYS_PTRACE`
  cannot read its environment through `/proc`. **Do not run it as root:** its workers would then have that capability.

### Isolation levels

| Level | What it means |
|---|---|
| `none`, `process` | A clean environment, and nothing left running at the end. **Not a sandbox:** files and network are in reach. |
| `sandbox` | Also no network, a read-only file system except the workspace, and a hidden home directory. Linux only. |

Commands of the built-in tools also get no standard input, a time limit and bounded output at every level. What runs at
which level:

| What | Level |
|---|---|
| `check` | `process`, or what `tools.checks.isolation` says |
| `exec.run`, git tools | always `process` |
| Process workers | `process`, or `sandbox` when one of their tools declares it ([Sandboxed workers](#sandboxed-workers)) |
| MCP servers, language servers | `process` |
| Tools of the host and of remote workers | outside this runtime's control |

- At start the runtime finds out whether the sandbox works here. It needs Linux with unprivileged user namespaces.
  A tool that asks for `sandbox` where it does not work fails with `isolation_unavailable`. It is never run with less.
- A tool of the host or of a remote worker runs in a process that the runtime does not control, so its `isolation` is
  only a claim. With `isolation.peer_claims` `accept` the claim stands. With `refuse`, a tool that declares `process` or
  `sandbox` is disabled: a call fails with `isolation_unavailable`, `data.reason` `not_contained`, `data.tool`,
  `data.isolation`, and the controller may go on with other tools. A tool that declares `none` is not affected.

The sandbox in detail is in [running commands](tools.md#running-commands).

### Resource limits

`tools.limits` and `workers.limits` have the same members, each optional. The launcher applies them before it starts the
program. An absent member leaves the limit that the runtime itself has.

| Member | Range | What it limits |
|---|---|---|
| `memory_mb` | 16..1048576 | Address space |
| `cpu_seconds` | 1..2592000 | CPU time over the life of the process |
| `open_files` | 16..1048576 | Open files |
| `file_size_mb` | 1..1048576 | Size of a file it writes |

- Language servers have no such limits. They run for hours, and some reserve far more address space than they use.
- A worker that uses up its `cpu_seconds` is ended by the kernel, and restarted within `workers.max_restarts`.
- A member that the platform cannot enforce is refused when the settings are loaded, such as
  `tools.limits.memory_mb: macOS cannot enforce this limit; remove it from the settings`. That is `memory_mb` on macOS,
  and every member on Windows.

### Credentials

- Keys and tokens come only from the runtime's environment and from files that the settings name. Settings, run
  configurations and messages name a variable or a file, never a value.
- The runtime writes no credential into any message, event, error, artifact or log line.
- A run cannot send a key to an endpoint that the settings do not tie it to, and cannot copy a variable of the runtime
  into a worker unless `workers.allow_env_from` lists it.

## Where names come from

A run names its controller, tools, model providers, policy and context builder. Each is looked up when the run becomes
active:

| Kind | Sources |
|---|---|
| Controller | `builtin`: `one-pass`, `repair`, `coding.repair`, `coding.review`. `host`: the host. `worker`: the named worker. |
| Tools | The host, the run's workers, the built-in tools, language servers (`code.*`), and MCP servers (`mcp.<server>.<tool>`). |
| Model providers | The host, the run's workers, `anthropic`, `openai`, and those of `models.replay`. |
| Policy | In the configuration itself, the host, or the named worker, a process or a remote one. |
| Context builder | The engine's `default`, `coding.repo`, the host, or a worker. |

- **There is no order of precedence.** A name that two sources provide refuses `start`: `validation_failed`,
  `data.stage` `config`, `data.path` at the reference (`/config/tools/<i>`, `/config/models/<role>/provider`,
  `/config/models/<role>/fallback/<i>/provider`, `/config/context/builder`). A controller that nobody provides is
  refused in the same way.
- The built-in tools are `workspace.read`, `workspace.list`, `workspace.search`, `workspace.diff`, `workspace.write`,
  `workspace.apply_patch`, `workspace.fork`, `workspace.discard`, `git.status`, `git.diff`, `git.log`, `git.show`,
  `check`, `check.list`, and `exec.run` when `tools.exec` lists commands ([tools](tools.md#tools)). Full logs and diffs
  are stored as artifacts of the run.
- `code.definition`, `code.references`, `code.symbols` and `code.diagnostics` exist when `lsp.servers` has a server.
- `coding.repair` and `coding.review` come from [`reins-coding`](coding.md). They are built with exactly the run's
  tools.
- Workspaces of the kinds `local` and `disposable` are directories, disposable copies being under `state_dir`
  ([workspaces](tools.md#workspaces)). Other kinds, such as `x_memory`, are kept in memory.
- What a host on standard input and output provides is not offered to runs started over HTTP ([Routes](#routes)).

## The host connection

A process serves one host on one connection: the host writes requests to the runtime's standard input and reads
replies and events from its standard output. The messages are in the [protocol, section
8](../../protocol/README.md#8-contract-1-host-and-runtime).

**Lines.** A line ends with a line feed and is at most 16 MiB. The runtime checks it in the order of the
[protocol, section 2.7](../../protocol/README.md#27-validation-and-what-to-do-with-bad-input):

| What is wrong | What happens |
|---|---|
| Not a JSON object, or no usable `id` | A *connection fault*: the runtime stops reading and shuts down as at the end of input. |
| Wrong `v`, unknown `op`, or it does not fit the schema | That request fails: `unsupported_version`, `unsupported_op`, `invalid_message` with `data.path`. |
| A string with half a surrogate pair (`"\ud83d"` alone) | That request fails, with `data.path` at the string. In the `id` it is a connection fault. |
| More than 128 levels of nesting | That request fails, at the first value too deep. A fault only if the `id` is unreadable. |
| A free-form value (input, signal, resolution) over 100 levels | That request fails: `data.reason` `too_deep`, `data.limit` 100. |

The nesting of values from controllers, tools and models is checked where they enter the engine. After a connection
fault, requests that the runtime still had open to the host end with `invalid_message`. No run records that as a
failure, because the engine has already stopped: a new connection recovers those runs.

**`hello` comes first, once.**

- Before it, any other request fails: `conflict`, `data.reason` `hello_required`. A second one is `hello_repeated`.
- The version is the highest that both sides speak. If there is none: `unsupported_version` with `data.supported`.
- The runtime offers every capability of version 1 (`children` unless `children.enabled` is false), then
  `remote_workers` when it serves HTTP too, `worker_policies`, `provide` and `artifacts`. The connection has the base
  set plus what both sides listed.
- The reply names the runtime: `{"name": "reins", "version": <version>}`.
- `provides` lists controllers, tools, models and policies. Context builders and observers are added later, with
  [`provide`](#changing-it-with-provide). A name listed twice in one list fails `hello`, with `data.path` at the second
  one.
- `hello` is handled before the next line is read, so requests sent right after it see its outcome.

**Operations.** `start`, `events`, `subscribe`, `unsubscribe`, `signal`, `resolve`, `cancel`, `resume`, `result`,
`artifact`, `provide` and `put_artifact`. Each request runs on its own, so a `result` that waits, or a `start` that
waits for a worker, delays no other. Replies come in the order in which they are ready.

**Subscriptions.**

- Events are written one at a time. For a host that falls behind, short-lived events (`model.delta`, `tool.progress`)
  are merged, and `coalesced` counts them. No other event is lost.
- A subscription ends with `end`. Nothing more is written for it after the reply to `unsubscribe`.
- `unsubscribe` can be repeated: `{}` for the last 4096 ended subscriptions of the connection. Any other `sub` is
  `not_found` with `data.sub`.

**A host that does not read** stalls only itself; runs go on. While more than 16 MiB wait to be written, the runtime
reads no further request. It prepares at most 16 large replies (`artifact`, `events`) at a time. An `events` request
that waits for its first event takes none of these places.

**Bounds.**

- At most 4096 requests in flight and 4096 open subscriptions. One more: `internal`, `retryable: true`, `data.reason`
  `too_many_requests` or `too_many_subscriptions`, `data.limit`.
- A request whose `id` is still in flight is refused (`invalid_message`, `data.path` `/id`) and not executed. The first
  one still gets its reply. After that the `id` may be used again.

## What the host serves

What the host lists in `provides` is served on the same connection in the other direction: the runtime sends `decide`,
`invoke` and `cancel`, and the host replies. The messages are in the
[protocol, section 8.12](../../protocol/README.md#812-controllers-and-adapters-served-by-the-host).

**Controllers** (`config.controller.kind` `host`) get `decide`.

- `controller` names it when the host provides more than one or negotiated `provide`.
- `run_info` is there when the run's capability set has it. `deadline_ms` is there when the connection negotiated
  `deadline`: how long the runtime waits, which is `config.deadlines.decide_ms`, or less when `budget.max_elapsed_ms`
  leaves less.
- These fail the run with `controller_failed` and the reason in `data.cause`: an error reply (the controller's own
  error), a wrong `v`, an unknown or not negotiated action (`unsupported_action`), a member that was not negotiated
  (`unsupported_capability`), a reply that does not fit the schema (`invalid_message`), and no reply in time
  (`deadline_exceeded`).

**Tools, models and policies** get `invoke` with `tool:<name>`, `model:<name>` or `policy:<name>`.

- `delta` items become `tool.progress` and `model.delta` events.
- A model call carries `options` with `role`, and `model` and `options` when the binding has them.
- A policy query carries a `PolicyQuery` as `args` and no `effect`. A query that fails, or whose reply is not a policy
  decision, denies.
- The deadlines are `tool_ms` and `model_ms`. For a policy it is `decide_ms`, or less when the elapsed budget leaves
  less. A query that the engine stops waiting for is sent `cancel`.
- A model may declare `features` (`structured`, `image`, `document`), but only in `provide`; one listed in `hello` has
  none. A call that needs a missing feature fails before any `invoke`: `validation_failed`, `data.stage` `input`,
  `data.reason` `unsupported_feature`, `data.feature`, `data.path`.

### Changing it with `provide`

After `hello`, the host may add, replace and withdraw controllers, tools, models, policies, context builders and
observers with `provide` (`{"provides"?, "withdraw"?}`). The reply lists, per kind, the sorted names it provides now. It
is held in memory, for this connection only.

- Without the capability: `unsupported_capability`, `data.capability` `provide`.
- A request is all or nothing. A name twice in one list, or both added and withdrawn, is `invalid_message` with
  `data.path` at the item, and changes nothing.
- Adding beyond a `host.max_*` bound: `invalid_message`, `data.reason` `too_large`, `data.limit`, `data.bound`,
  `data.path` `/params/provides/<kind>`.
- Withdrawing an unknown name is ignored. A name provided again replaces the item.
- Requests are applied in the order they were read. A `start` sent at the same time sees what was provided before or
  after, never a mixture.
- A controller may declare its own `capabilities` here. Its runs then have the base set plus what it declared and the
  runtime offered, even what the connection did not negotiate. In `hello` that member is ignored.

A run that is already active keeps what it looked up: a replaced tool keeps its old specification for that run. What was
withdrawn, however, is no longer called:

| Withdrawn | What the active run sees |
|---|---|
| Controller | The next `decide` fails the run: `controller_failed`, `data.cause` `not_found`, `data.controller`. A reply on its way is accepted. |
| Tool | The call fails: `unsupported_capability`, `data.capability` `tool:<name>`. |
| Model | The call fails: `model_failed`, with that error as `data.cause`. |
| Policy | It denies: `data.source` `policy`, `data.reason` `withdrawn`. |
| Context builder | The model call fails as for an unknown one: `validation_failed`, `data.stage` `config`, `data.path` `/config/context/builder`. |
| Observer | It receives nothing more. |

### Context builders

A run whose `config.context.builder` names a builder of the host or a worker sends it one `invoke` of `context:<name>`
per model attempt, before the model call.

- The request has the `id` `<effect>/context`, `args` `{"role", "args", "max_tokens"?, "max_bytes"?}`, the binding's
  `options`, and a read-only handle of the default workspace when both the run's and the workspace's grants have
  `fs.read`.
- The reply `{"args", "items": [{"source", "ref", "bytes", "selected"}], "tokens"?}` replaces the arguments of the model
  call.
- `deadline_ms` is what remains of the model call's deadline: `model_ms`, or less when the elapsed budget leaves less.
  Then the engine stops waiting. The model call that follows counts its deadline from its own start.

### Observer batches

An observer receives the committed events of runs that are active here, in batches: `invoke` of `observer:<name>` with
`{"events", "dropped"?}` and the `id` `<run>/observer/<n>`.

- A host's observer sees every run the host serves, a process worker's its own run, a remote worker's every run that
  names it.
- Events are redacted: members that can carry task content are removed, and strings that look like credentials are
  masked.
- One batch per observer and run is in flight at a time. The reply's value is ignored.
- Delivery is at most once. A batch that is not answered in time, or whose worker, lease or connection is lost, is not
  sent again. Its events count in the next batch's `dropped`.
- Nothing an observer does reaches the run, and a slow one only loses events.

### Artifacts of a call

While the host serves a tool call, it may store artifacts of that call with
`put_artifact` `{"invoke", "kind", "content", "encoding"?, "media_type"?}`. The reply `{"ref", "kind", "bytes",
"media_type"?}` is sent once the content is durable, and the tool's result may name it. Errors:

| Error | When |
|---|---|
| `unsupported_capability`, `data.capability` `artifacts` | The capability was not negotiated. |
| `conflict`, `data.reason` `not_in_flight`, `data.invoke` | No such call is in flight, or it is not a tool call. |
| `validation_failed`, `data.reason` `too_large` or `too_many` | A bound of [`artifacts.*`](#artifacts-and-media). |

### IDs and late replies

| Request | `id` |
|---|---|
| `decide` | `<run>/<revision>`; the same when it is sent again after a recovery |
| `invoke` of a tool or model | `<run>/<call>`, with the `call` of the run's events (`call_<n>`) |
| `invoke` of a policy | `<effect>/policy` |

- An `id` is never used for two different requests on one connection. Should one come up twice, `~<n>` is appended.
- When a deadline passes, or a run no longer needs an answer, the runtime sends `cancel`. A reply or delta that comes
  later is discarded.
- A reply to an `id` that was never sent, or a second reply, is *mismatched*. It is discarded, and every `decide` in
  flight on the connection fails with `mismatched_reply`. Other requests go on.

## Workers

The process workers in a run's `config.workers` start when the run becomes active in this process, by `start` or by a
recovery, and stop when it no longer is. There is one process per run and worker: two runs that name the same command
get two. An entry of kind `remote` starts nothing ([Remote workers](#remote-workers)). The messages are in the
[protocol, section 7](../../protocol/README.md#7-contract-3-runtime-and-adapter).

### Start and environment

- `command` never goes through a shell. Its first item is looked up on the runtime's `PATH` unless it has a path
  separator, on Windows also with `.exe`. If it is not found, `start` fails: `validation_failed`, `data.stage`
  `config`, `data.path` `/config/workers/<name>/command/0`.
- A worker inherits only the baseline: `PATH`, `HOME`, `LANG`, `LC_ALL`, `TZ`, `TMPDIR`, and on Windows also
  `SystemRoot`, `PATHEXT`, `TEMP`, `TMP`, `USERPROFILE`. A value that is not UTF-8 is copied as it is.
- `env` adds literal values and copies, `{"from": "NAME"}`, and may override the baseline.
- A `NAME` that `workers.allow_env_from` does not list is refused, set or not: `denied`, `data.source` `settings`,
  `data.reason` `env_not_allowed`, `data.path` `/config/workers/<name>/env/<KEY>`. A listed one that is not set is
  `validation_failed` at the same path.

### Handshake

- The runtime sends `hello` first, with the `id` `"hello"` and what it offers. A worker that refuses, exits or does not
  answer within `workers.hello_ms` fails `start`: `validation_failed`, `data.path` `/config/workers/<name>`.
- With `"handshake": false` there is no `hello`. The worker has the base capabilities and serves what the
  configuration's `provides` says. Members that need the capability `provide` are ignored there.
- The runtime offers these capabilities for workers. A worker gets one by listing it in its answer:

| Capability | What the worker may then do |
|---|---|
| `policies` | List `provides.policies`. A worker without a handshake may list them in the configuration. |
| `provide` | List context builders, observers, `features` of a model and `capabilities` of a controller. |
| `artifacts` | Read and store artifacts while a request is in flight. |

- Declaring something of the row `provide` without listing it fails the handshake. A controller's own `capabilities`
  work as in [`provide`](#changing-it-with-provide). Builders, observers and features work as those of the host.
- A run uses a worker's policy as `{"kind": "worker", "worker": <name>, "name": <policy>}`. A policy the worker does not
  provide fails `start` at `/config/policy/name`. On a pipe, the host must have negotiated `worker_policies`: otherwise
  `unsupported_capability` at `/config/policy` or `/config/workers/<name>/provides/policies`.

**Artifacts.** `artifact` (`{"invoke", "ref", "run"?, "offset"?, "limit"?}`) reads and `put_artifact` stores, as for the
[host](#artifacts-of-a-call), where `invoke` is the `id` of the request in flight.

- A `decide` allows reads, a tool call reads and puts, other requests neither (`conflict`, `not_in_flight`).
- What can be read are the references that appear as strings in the request (`input`, `state`, `event`, `run_info`, or
  `args`), at most `artifacts.call_reads` of them, and what the call stored. Anything else, a missing one and any `x-`
  reference are `not_found` with `data.ref`.
- An artifact request sent before the reply to its call always finds the call. The runtime reads the lines in order.
- At most 16 such requests of a worker are served or wait for their reply to be written. The next line is read after
  that, so a worker that does not read its replies stalls only itself.

### Restarts

A worker that exited is started again, with a new handshake, on the next request, at most `workers.max_restarts` times
per run. After that, requests fail with `internal`. What was in flight:

| Request | What happens |
|---|---|
| `decide` | Sent again with the same `id`. With `deadline` negotiated, `deadline_ms` is what is left. |
| Model call, idempotent tool, policy query, context builder | Sent again, as a new attempt of the same `effect`: `id` with `~<n>`, less `deadline_ms`. |
| Tool that is not idempotent | Not sent again: `effect.reconciled` `unknown`, then `tool.failed` with `unknown_outcome` and the exit in `data.cause`. |
| Observer batch | Lost and counted. |

- Requests otherwise work as on the host connection, but the `id` of an `invoke` is the bare call ID, because a worker
  connection serves one run.
- A tool may return only the error codes that the
  [protocol, section 4.4](../../protocol/README.md#44-application-defined-codes) allows. Another reserved code becomes
  `tool_failed`, with the original in `data.cause`.
- A line that is not a message fails every request in flight with `invalid_message`, and the worker is killed. Half a
  surrogate pair in a string fails only that request.

### Launcher

Every worker, MCP server and built-in tool command starts through a *launcher*: a second, small process of
`reins-runtime` itself, which stays with its child.

- It applies the resource limits, turns off core dumps and, on Unix, puts its child into a process group.
- Every 100 ms it checks whether the runtime is still there. If not, even after SIGKILL, it kills the whole group.
- When a worker or an MCP server exits or is killed, what is left of its group is killed too. On Linux that includes
  processes that moved to a session or group of their own.

### Sandboxed workers

On Linux, where the sandbox works, a worker with a tool that declares the isolation `sandbox` runs in it as a whole.

- **It has no network, for any of its tools.** It has its own process IDs, and a read-only file system except the
  workspaces of its own run and a private temporary directory. The home directory and the runtime sockets (`/run`,
  `/var/run`, `XDG_RUNTIME_DIR`) are hidden.
- **Its program, interpreter and libraries must not be in the home or temporary directory**, unless they are in the root
  of the run's `local` workspace. That rules out a virtual environment, a `node_modules` or a version manager there. The
  error of a failed start says so. If its working directory is hidden, it starts in `/`.
- The runtime starts it at `process`, reads its `hello`, and starts it again in the sandbox, where it must answer the
  same. Otherwise `start` fails at `/config/workers/<name>`.
- The level is then remembered for the command and environment, for the 256 used last. If a remembered worker does not
  start in the sandbox, it is asked again at `process`. Without a handshake, the configured `provides` decides.
- Where the sandbox does not work, the worker runs at `process`, and its `sandbox` tools fail with
  `isolation_unavailable`.

### Stopping

The runtime closes the worker's standard input, waits `workers.stop_ms`, then kills it and its group. Requests in flight
end with `internal`. A worker that has not answered `hello` when nobody waits for it any more is killed at once. The
workers of a run are stopped at the same time. At [shutdown](#shutdown) the runtime also waits for workers of runs that
were closing, and for the rest of their standard error.

## HTTP endpoint

With `http` in the settings the process serves HTTP/1.1, alone or next to standard input and output (`http.stdio`).
One engine is behind both, so a run started on one side can be read, answered or cancelled on the other. Errors are
the same, too. The mapping is in the [protocol, section
11](../../protocol/README.md#11-http-mapping-and-remote-workers) and in [`openapi.yaml`](../../protocol/openapi.yaml).

### Routes

| Route | Operation |
|---|---|
| `POST /v1/runs` | `start` |
| `GET /v1/runs/{run}/events` | `events`, or `subscribe` with `Accept: text/event-stream` |
| `GET /v1/runs/{run}/result` | `result` |
| `GET /v1/runs/{run}/artifacts/{ref}` | `artifact` |
| `POST /v1/runs/{run}/signal`, `/cancel`, `/resume` | `signal`, `cancel`, `resume` |
| `POST /v1/runs/{run}/requests/{request}/resolve` | `resolve` |
| `/v1/workers/{worker}/...` | [Remote workers](#remote-workers) |

- `unsubscribe` has no route: closing the stream ends it.
- A path segment is percent-decoded once: `a%252Fb` is the run `a%2Fb`. A query takes only the operation's names, once
  each. Numbers are without sign or leading zeros, up to 2^53 − 1.
- `wait_ms` waits up to `http.max_wait_ms`. A shutdown ends the wait with what there is. A page of `events` is cut to
  stay under 16 MiB.
- Errors are `{"error": ...}`, with a status for each code ([protocol, section
  11.1](../../protocol/README.md#111-general-rules)). Every response has `Cache-Control: no-store`. No body is over 16
  MiB; an answer that would be is `internal`.
- Requests on one connection are answered in order.
- `start` refuses a controller or policy of kind `host` (`validation_failed` at `/config/controller/kind` or
  `/config/policy/kind`), because no host is connected. Use one of kind `worker`, served by a remote worker, or a
  static policy, whose `defer` rules become approval requests.
- **What a pipe host provides is never offered to runs that HTTP starts or recovers.** A tool only it has is then
  unknown, and a name that it shares with a worker is the worker's. A run started over HTTP keeps that for life: it
  carries the marks `x-origin` (`{"origin": "http"}`) and `x-owner` (`{"principal": <name>}`) from the commit that
  creates it.

### Order of checks

The first failure is the answer:

1. Target over 8 KiB: 414. Headers over 32 KiB: 431. Both are plain text. There may be at most 256 headers.
2. A CORS preflight, if `http.cors` is set: 204. It allows `GET` and `POST` with the headers `Authorization`,
   `Content-Type`, `Last-Event-ID` and `Accept`, for 600 s.
3. Authentication: 401. Nothing else has been looked at by then. After it, the limit on requests in flight.
4. Another version, such as `/v2/...`: `unsupported_version`.
5. The route: `unsupported_op` with `data.op` `"METHOD path"`, also for `HEAD`, and for `OPTIONS` without CORS.
6. The permission: 401 `not_permitted`.
7. The lease, for the steps on a lease.
8. The body: another `Content-Encoding` than `identity`: `content_type`. Over 16 MiB: `too_large` with `data.limit`;
   up to 2 s of the rest is read, then the connection is closed. A body on a `GET`: `invalid_message`. Not
   `application/json`, or another charset than UTF-8: `content_type`. Not one JSON object: `not_json`. Over 128 levels
   of nesting: `invalid_message`, as on the pipe.
9. The parameters, checked as on the pipe, with `data.path` relative to them (`/run`, `/config/version`).
10. The operation itself.

### Authentication

- `Authorization: Bearer <token>`: one header, exactly one space, `Bearer` in any case. A token in the query, a cookie
  or the body does not count.
- Failures are 401 with `WWW-Authenticate` and `data.reason` `token_missing`, `token_invalid`, `not_permitted` or
  `identity_not_allowed`.
- Tokens are read once at start and kept only as SHA-256 digests. A presented one is compared with all of them, in time
  that does not depend on either. No answer, log line, event or record repeats it.
- To revoke a token, change its file or variable and restart.

### Principals

- **`runs: "own"`.** Any other run does not exist for that caller: every route answers as for an unknown run, before
  anything else is looked at. Runs started on the pipe have no owner, so they belong to no such caller. It does reach
  the children of its runs. A `start` with the ID of a run it cannot see still fails with `conflict` `run_exists`.
- **`process_workers: false`.** A `start` with process workers is `denied`: `data.source` `settings`, `data.reason`
  `process_workers_not_allowed`, `data.path` `/config/workers/<name>`.
- **`remote_workers`.** A `start` naming another one is `denied` in the same way, `remote_worker_not_allowed`.
- **`resolve`** records the principal's name as `identity`. Naming someone else is `identity_not_allowed`, unless the
  principal has `act_for_others`. It is then logged with both names.

### Event streams

- A stream starts with `retry: 1000`. Each event is one message: `id:` its `seq` (durable events only), `event:` its
  type, `data:` the event. It ends after the run's final event.
- `Last-Event-ID` overrides `after`. `limit` and `wait_ms` are `invalid_message`.
- When the stream's queue is full, short-lived events and heartbeats are dropped. A durable event waits up to
  `stream_stall_ms`; then the reader is disconnected. It can resume with `Last-Event-ID` without losing an event.

### HTTP shutdown and recovery

- At SIGTERM, SIGINT, or the end of the pipe when both are served, the listener closes, and waits and streams end.
  Connections get 5 s to finish their answers. Operations whose client left may run to their end within the same 5 s,
  and are then aborted.
- With `recover`, a process that serves only HTTP recovers the store's runs when it starts. With `http.stdio` it waits
  for the host's `hello`.
- A run whose controller or policy a pipe host served cannot be recovered over HTTP (`internal`). Its host tools and
  models are missing there.

### Threat model

- **The endpoint is plain HTTP on loopback.** TLS and other machines are the job of a reverse proxy on this machine.
- **A host token has the power of a pipe host** over every run it can see. It runs programs here through `check` and
  `exec.run` even without `process_workers`, so that setting is no sandbox.
- **`runs` and `remote_workers` separate what callers see, not what their runs can do on the machine.** Tenants that
  must not reach each other's files need a runtime, a user and a store each.
- **A worker token receives every request of every run that names its worker:** input, controller state, tool arguments,
  and workspace paths of this machine.
- Listing a CORS origin lets pages of that origin use a token they hold, never a cookie.
- Every table is bounded, so a client with a token cannot make the runtime grow without limit. A client without one is
  refused before its body is read.
- Not defended against: a caller that floods up to the limits (there is no rate limit), and anyone with the access of
  the runtime's user.

## Remote workers

A remote worker is a program anywhere that reaches the HTTP endpoint with a token whose principal lists its name under
`workers`. A run names it with `{"kind": "remote"}` in `config.workers`. The runtime starts nothing and gives it nothing
but the requests. The steps are in the [protocol, section 11.6](../../protocol/README.md#116-remote-workers).

| Step | Route, under `/v1/workers/{worker}` |
|---|---|
| Announce | `POST /hello` |
| Take a request | `POST /lease` with `{"wait_ms": n}` |
| Report progress, keep the lease, answer | `POST /leases/{lease}/delta`, `/renew`, `/reply` |
| Read an artifact | `GET /leases/{lease}/artifacts/{ref}`, with `run`, `offset`, `limit` in the query |
| Store an artifact | `POST /leases/{lease}/artifacts` |

Only the read of an artifact takes query parameters. On any other step one is `invalid_message` at `/<name>`.

### Announce

- An announcement holds until the next one for that name, or the end of the process. The answer has the runtime's
  version and what it supports for workers: `deadline`, `run_info`, `durable_leases`, `policies`, `provide` and
  `artifacts` among them.
- A run of the worker has the base capabilities plus what both sides listed. A name listed twice in one list of
  `provides` is `invalid_message` at the second one.
- Announcing again changes what the worker serves, but not how the reply to an earlier lease is checked. A new tool
  can be named by later runs. A withdrawn one refuses later starts, and fails the call of a run that had it:
  `unsupported_capability`, `data.capability` `tool:<name>`.
- What needs a capability must come with it in `capabilities`: `policies` for `provides.policies`; `provide` for context
  builders, observers, `features` and a controller's `capabilities`. Otherwise it is `invalid_message` at that member.
- **A worker with policies announces twice:** first with `policies` in `capabilities` only, then, if the answer lists
  it, with `provides.policies` as well.
- An announcement that lists `policies` or `provide` but leaves out what they allow keeps that from the one it replaces,
  if that one listed the capability too. So a restarting instance does not withdraw what others of its name serve. A
  list replaces the old one, and an empty list withdraws it.
- `start` needs the announcement to be in effect (`validation_failed` at `/config/workers/<name>`), and a policy that
  the run uses to be listed in it (`/config/policy/name`). On the pipe it also needs the capability `remote_workers`,
  which is offered only when HTTP is served too: otherwise `unsupported_capability`, `data.capability`
  `remote_workers`, `data.path` `/config/workers/<name>`.
- The announcement is stored with the run (`x-remote-worker/<name>`), so that another process can recover the run before
  the worker announced there. More than 64 marks, or one over 64 KiB, do not fit into the commit that creates the run
  and are stored right after it. A crash in between, or a store that does not take them (logged), leaves the run
  unrecoverable until those workers announce again.

### Lease

- `lease` returns the oldest request queued for the name, of any run, or waits up to `wait_ms`. Without work it is 204,
  with `Retry-After: 1` when the principal's waits or leases are all taken.
- The `Lease` holds the whole `decide` or `invoke`. Its `deadline_ms` is what is left at that moment.
- A lease ID is `lease_` and 36 random hex digits. The `id` of an `invoke` is the bare call ID, unique within one run
  only: a worker that keeps state per request keys it by `run` and `id`. A request leased again keeps its `id`.
- A request that the current announcement cannot serve fails its call with `unsupported_capability`, or for a context
  builder with `validation_failed` at `/config/context/builder`. One over 16 MiB fails with `internal` and is never
  queued.
- A policy query is an `invoke` of `policy:<name>`, bounded by `deadlines.decide_ms`. No answer in time, an error, or a
  policy no longer announced denies.
- Before the lease of a call that is not idempotent is sent, a mark is stored with the run at `x-lease/<call>`: worker,
  principal, the SHA-256 of the lease ID, and whether the lease is durable.

### Delta, renew and reply

They are checked in this order:

1. The lease, with `data.lease` in the error:

| Lease | Answer |
|---|---|
| Unknown for that name | 410 `lease_expired`, `unknown` |
| Answered, or expired | 410 `lease_expired`, `answered` or `expired` |
| Closed: the run no longer waits | 409 `cancelled` |
| Closed: the request's deadline passed | 504 `deadline_exceeded` |

2. The body: a JSON object with a string `id`. One with `op` is a request and is refused without effect.
3. The request: another `id` is `mismatched_reply`. A `delta` for a `decide` is `invalid_message`. Neither has an
   effect.
4. The message, as on a pipe. A reply that fails here fails the request and answers the lease.

- A `delta` becomes a `tool.progress` or `model.delta` event. It does not renew the lease.
- `renew` (no body, or `{}`) never extends the deadline of the request.
- An ended lease is remembered until `http.lease_ms` after it would have expired, and at most 4 × `leases_total` of
  them. Later it is `unknown`.

**Artifacts** have the scope and bounds of [process workers](#handshake), for a lease granted under an announcement with
`artifacts`: a leased `decide` reads, a leased tool call reads and stores.

| Status | When |
|---|---|
| 400 `unsupported_capability` | The announcement did not list `artifacts`. |
| 400 `invalid_message` | The body does not fit, such as a `kind` other than `json`, `text`, `log`, `binary`. |
| 404 `not_found`, `data.ref` | The reference is out of scope. |
| 409 `conflict`, `not_in_flight`, `data.lease` | The request allows no such step, or its call ended. |
| 410 | As for `renew`. |
| 422 `validation_failed` | A bound of [`artifacts.*`](#artifacts-and-media). |

### Expiry and cancellation

- When a lease is not renewed in time, a decide, model call, policy query, context builder or idempotent tool goes back
  to the front of the queue. Its deadline runs on. A tool that is not idempotent fails with `unknown_outcome`. An
  observer batch is lost and counted. A reply after that changes nothing.
- When a run is cancelled, its queued requests go away and its leases are closed. The worker learns it from its next
  step.

### Restarts and durable leases

- Announcements, queues and leases are in memory. After a restart, `lease` answers `conflict`, `data.reason`
  `hello_required`, until the worker announces again, and every earlier lease is `unknown`.
- When the run is recovered, a decide is queued again with its `id`, and a model call or idempotent tool runs again with
  a new call ID. A tool that is not idempotent is queued again if its lease was never sent. If it was, its outcome is
  `unknown`.

**Durable leases** are the exception. If the announcement listed `durable_leases`, the lease of a call that is not
idempotent is restored before the endpoint serves again:

- The same worker name and principal can go on with `renew` (for `http.lease_ms` or less), `delta` (checked and
  dropped) and `reply` (checked and kept). Anyone else gets 410 `unknown`.
- When the run is recovered, it waits for that lease. A reply with a value gives `effect.reconciled` `applied` and
  `tool.completed`. An error, a bad reply or the expiry gives `unknown`, then `unknown_outcome`.
- The lease expires `http.lease_ms` after the restart unless renewed. Renewals never keep it past `deadlines.tool_ms`
  and one `http.lease_ms` after the restart. When the recovery stops waiting, it closes: 504 with `data.deadline_ms`
  at the deadline, 409 `cancelled` otherwise, also when the run ended.
- A reply that comes before the run is recovered is kept as long as the run is not final. An ended lease that nothing
  waits for is forgotten `http.lease_ms` after it would have expired.
- At most `leases_total` leases are restored; the others are `unknown`. A principal can hold more than
  `leases_per_principal` for a while after a restart.

One run may use process workers and remote workers together.

## MCP servers

The servers in `mcp.servers` are reached through [`reins-mcp`](mcp.md), over standard input and output or over HTTP. It
speaks MCP 2026-07-28 and falls back to `initialize` for 2025-11-25, 2025-06-18, 2025-03-26 and 2024-11-05. Only the
operator registers servers. A run can only use their tools.

- **Names.** The tool `search` of the server `tracker` is `mcp.tracker.search` in `config.tools`. A tool is not offered
  when its name cannot be part of a Reins name, or its input schema is not one that the engine can check.
- **Effects come from the settings.** What a server says about its tools (`readOnlyHint` and the like) changes nothing.
  Without `effects`, a tool declares every class: the run needs every grant, its workspace `fs.read`, `fs.write` and
  `exec`, and the policy decides on each. So classify what you know: `[]` for a lookup, `["net"]` for a remote service.
- **Start.** A server starts when the first run that names one of its tools becomes active, and stops with the
  runtime, or with that run if its `scope` is `run`. If it cannot be started within `mcp.init_ms`, refuses the token,
  or does not offer the tool, `start` fails: `validation_failed`, `data.stage` `config`, `data.path`
  `/config/tools/<i>`, with the reason in the message. At a recovery the tool is missing instead, and the reason is
  logged.
- **Processes** are handled like workers: no shell, the baseline environment plus `env`, `workers.limits`, and they end
  with the runtime. A server that exited is started again on the next call. To stop one, the runtime closes its input,
  waits `mcp.stop_ms`, sends SIGTERM to its group, waits again, then kills the group. On macOS the launcher ends by
  that SIGTERM, so the group is killed right after it.
- **Log.** With `--log`, you also see its log messages, its requests and late replies.
- **Calls.** Deadlines and cancellation send `notifications/cancelled`. Progress becomes `tool.progress`. The value is
  `{"content": [...], "structured": ...}`.

| What happens | How the call fails |
|---|---|
| The tool reports an error (`isError`) | `tool_failed` |
| The server refuses the arguments | `validation_failed` |
| The server exits during the call | `unknown_outcome`; an idempotent tool is called once more |
| An answer over `max_response_bytes` | `data.reason` `response_too_large` |
| The server asks for something the settings do not declare | `data.reason` `undeclared_input` |
| The tool needs input | `tool_failed`, `data.reason` `input_required` (below) |

Notifications beyond `max_notifications` are dropped, and one log line counts them.

**Input requests** need `elicitation` or `sampling`. The failed call has `data.continuation` (`mc_` and 32 hex digits)
and `data.input_requests`, by key: `{"kind": "elicitation", "mode", "prompt", "schema"}` or
`{"kind": "sampling", "role", "request"}`.

- The controller answers each one, with an `input` action or a `model` action on that role. Then it calls the tool
  `mcp.<server>` with `{"continuation": ..., "responses": {<key>: <response>}}`. The run must list that tool, too.
- `ScriptContext::mcp_call` and the script controllers of the bindings do this for you.
- A continuation works once, for its own run. It is in memory: after a restart the controller starts the call again.
- `roots` questions are answered within the call.
- A sampling request with images needs a model provider with the feature `image`. Without it that model call fails:
  `validation_failed`, `data.reason` `unsupported_feature`, `data.feature` `image`.

**Output schemas.** If a server declares an `outputSchema`, `run_info` shows the tool's `output_schema` as an object
with `content` (required), `more_content`, `structured` and `structured_artifact`. The server's own schema is at
`$defs.mcp_output`, without its root `$id`, and its references are rewritten to match.

Every shape and error is in the [MCP reference](mcp.md); [input requests](mcp.md#input-requests) are there in full.

## Language servers

With a server in `lsp.servers`, runs may name the tools `code.definition`, `code.references`, `code.symbols` and
`code.diagnostics` of [`reins-lsp`](lsp.md). They answer about the files of the run's workspace as they are now, also
right after `workspace.apply_patch`. The servers with a preset change no file of it, with two
[exceptions](lsp.md#dependencies). Another server may leave files there ([what to do](lsp.md#other-servers)).

- **Without a server** in `lsp.servers`, `start` refuses these names: `validation_failed`, `data.path`
  `/config/tools/<i>`, and the message names the setting. They are allowed when a host or a worker provides a tool of
  that name.
- **Permissions.** The tools declare `fs.read` and `exec`, because a server runs code of the project. A run or a
  workspace without the grant `exec` gets `denied`.
- **Start.** A server starts with the first question about a workspace, not with the runtime or the run. If its program
  is not installed, the call fails with `tool_failed` and the message says so. The run goes on.
- **One server for each workspace directory.** Runs that work directly in a directory of yours (`local`) share its
  server, and it stays for the next run. A disposable copy and a fork each have their own.
- **End.** A server ends when it has been idle for `lsp.idle_ms`, or to make room when `lsp.max_running` are running. In
  a disposable copy it also ends with the run, and before `workspace.discard` or the
  [sweeper](#retention-sweeper) deletes the directory. All end with the runtime.
- **Environment.** No shell, the variables that every command of the built-in tools gets, and `env`. No
  [resource limits](#resource-limits).
- A run that pauses or is recovered loses nothing: the next question starts the server again.

What each tool takes and returns, what a preset does, and every error are in the
[language server reference](lsp.md).

## Child runs

A controller that negotiated `children` may `spawn` child runs and `join` them. They run in this process, within the
bounds of [`children.*`](#children), over both transports. The engine's rules are in [child runs](core.md#child-runs).

- A child's run ID is `<parent>/<revision>/<key>`, with the key that the controller chose. A host uses it like any run.
- When a parent ends, its unfinished children are cancelled.
- A child's configuration names its own workers, and process workers are started for it.
- A child inherits from its parent who started it (`x-origin`, `x-owner`) and the announcements of the remote workers it
  names. So a child of a run started over HTTP is served nothing by a pipe host, and a principal with `runs: "own"`
  reaches it. Leases are not inherited.
- A child is never removed alone. The sweeper takes a whole tree once every run in it has ended long enough ago.

## Storage and recovery

What is on disk: the runs, with their events and artifacts, in the store; working copies in `state_dir`. For both to
survive the process, set `store` to SQLite and `state_dir` to a fixed directory. What survives a power cut is in the
[SQLite reference](sqlite.md#durability).

### Shutdown

The runtime stops at the end of input, on SIGTERM or SIGINT, after a connection fault, and when it cannot write to the
host. **Nothing is recorded as failed because of that.** Runs stay in the store as they were, and the leases of active
runs are released, so that another process can take them at once. In order, the runtime:

1. stops the HTTP endpoint, if it serves one ([HTTP](#http-shutdown-and-recovery));
2. stops reading, and aborts the operations and subscriptions of the connection;
3. stops the runs and releases their leases;
4. stops the workers, MCP servers and language servers that are left, all at the same time (below);
5. ends its requests to the host, with `cancel`;
6. writes what is queued, for at most 5 s, and removes a temporary state directory.

Step 4 takes no longer with many workers and servers than with one. One limit holds for all of them: `workers.stop_ms`,
or twice `mcp.stop_ms` if that is more, and 2 s to kill what is left. With the defaults that is 6 s. If `lsp.servers`
has a server, the limit is at least three times `lsp.stop_ms` and 1 s: 7 s with the defaults.

### Recovery

A run is recovered by `recover`, by `resume`, or by another operation on a run that is not active here.

- The new connection serves it. If its controller is the host's, this host must provide the same name and have
  negotiated every capability the run uses. Otherwise recovery fails with `internal` and the run stays as it was.
- Workers and MCP servers are started again, language servers with the next question. A tool, model or policy that is no
  longer provided is missing for the run.
- `recover` starts after the host's `hello`. A host that negotiated `provide` may first send what belongs to it: the
  recovery starts with its first request, or after 2 s without one. What it provides later is too late for these runs,
  but one that was not recovered can be resumed.
- An interrupted tool call is repeated only if the tool is idempotent
  ([protocol, section 10.3](../../protocol/README.md#103-durability-and-recovery)).
- The object store and manifests in `state_dir` are flushed to disk. A disposable copy is not flushed file by file, so
  after a power cut it can differ from its base revision.

### Takeover

- An operation on a run that another process owns fails: `conflict` `run_owned`, with `data.retry_after_ms`, the time
  until its lease expires (0 when it has).
- With SQLite, each process holds a lock on a file in `<store>.owners/`, which the operating system releases when the
  process ends. A run whose owner has ended is taken over at once.
- Where the owner's state cannot be known, its lease is honoured. With `recover`, the runtime waits for each run that
  was held elsewhere at startup until its lease lapses, and then recovers it, unless the owner renewed the lease.
- A run that fails for a passing reason, such as a locked workspace or a store that does not answer, is tried again.
  So is one whose owner gave it up meanwhile, as in a rolling restart, and the listing of the runs. The pauses grow
  from 1 s to 60 s, for 10 minutes.
- When a third process has the run by then, its lease is waited for in the same way.
- At most 8 runs are recovered at a time, and only those that were unfinished at startup. A run that fails for good
  stays in the store, and the log says why.

### Run directories

The directory `<state_dir>/workspaces/runs/<run>` holds a run's working copies. Where the sandbox works, it is made
before the run's workers start.

- It is removed if it is still empty when opening the run fails, or when the run is no longer active here. Not if
  another activation of the run in this process uses it.
- Another process that shares `state_dir` can remove it when its own start of that run fails. A sandboxed worker is then
  started again so that it sees the new one. That does not count as a restart.
- A runtime told to stop while a `start` copies a workspace does not wait, and can leave a partial copy.

### Retention sweeper

With one of the [`retention.*`](#retention) periods set, a sweep every `sweep_interval_ms`:

1. deletes the working copies of runs that ended more than `workspaces_after_ms` ago, after the language servers in
   them have ended;
2. removes runs that ended more than `runs_after_ms` ago, working copies first;
3. deletes workspace objects that no run uses any more, if there may be any;
4. gives up to `reclaim_pages` free pages back to the file system, if it removed runs. This needs a file that was
   created with page reclaiming or converted by `--compact` ([space](sqlite.md#retention-and-space)).

- A sweep that was interrupted is finished by the next. Each step can be repeated.
- A child whose parent no longer exists counts as a run of its own. A run that the store says is still needed is
  skipped.
- Every process with the settings sweeps. On a shared store, set them in one.
- Copies that a host made, such as downloaded artifacts and applied diffs, are not touched.
- The log has a line only for a sweep that changed something.

## Platforms

The tests run on Linux, macOS and Windows. What differs:

| | Linux | macOS | Windows |
|---|---|---|---|
| Sandbox | yes, with user namespaces | no | no |
| Resource limits | all | all but `memory_mb` | none |
| Stop signals | SIGTERM, SIGINT | SIGTERM, SIGINT | Ctrl-C, Ctrl-Break, closing the console, log-off, shutdown |
| What ends child processes with the runtime | the launcher | the launcher | job objects |
| Processes that left their group | ended too | may stay | ended too |

On Windows the runtime puts itself into a job object that ends everything in it, and each launcher has one for its
child. If an outer job forbids it, the runtime says so in one line on standard error and goes on. Workers then end
when their input closes.

## Embedding in Rust

The crate is also a library. This serves one host over any pair of byte streams:

```rust
use reins_runtime::{serve, RuntimeError, RuntimeOptions, Settings};

#[tokio::main]
async fn main() -> Result<(), RuntimeError> {
    let settings = Settings::from_json(r#"{"store": "sqlite:runs.db", "state_dir": "state"}"#)
        .map_err(RuntimeError::Setup)?;
    serve(tokio::io::stdin(), tokio::io::stdout(), RuntimeOptions::new(settings)).await
}
```

| Item | What it is |
|---|---|
| `serve(reader, writer, options)` | Serve one host until the end of input, then shut down. |
| `serve_until(reader, writer, options, shutdown)` | Also stop when the future `shutdown` completes. Serves HTTP too when the settings have `http`. |
| `serve_http_until(options, shutdown)` | Serve HTTP alone. |
| `RuntimeOptions` | The settings, and what a program may replace (below). |
| `RuntimeError::Setup` | The runtime could not be set up. |
| `Settings` | `from_json(text)`, `from_args(args)`, `check()`. The parts are in the module `settings`, with the defaults and `USAGE`. |
| `Invocation` | What a command line asks for: `Serve`, `Compact`, `Help`, `Version`. |
| `supervision_plan(os, launcher, job_ok)` | What ends child processes with the runtime on an `Os`: `Supervision::{ResidentJob, ChildJob, ProcessGroup, StdinOnly}`. |
| `SANDBOX_MEMO` | 256, the number of sandboxed workers remembered. |
| `OUTPUT_BACKLOG_BYTES` | 16 MiB, the output waiting for a host before the runtime stops reading. |
| `builtins::REPO_CONTEXT` | `"coding.repo"`. |

| `RuntimeOptions` | Default | What it does |
|---|---|---|
| `with_store` | the store of the settings | Use your own `Store`, or one store for several connections. |
| `with_worker_launcher` | none | The program that starts workers, servers and commands. It must call `reins_tools::launch::dispatch()` first in `main`. |
| `with_kill_on_exit_job` | false | On Windows, put this process into a job object at start. |
| `with_http_listener` | binds `http.listen` | A socket already bound to a loopback address. Any other is refused. |
| `with_clock` | the system clock | The clock of the engine, the recovery and the sweeper. |

- **Set a launcher.** Without one, limits are refused at setup, there is no sandbox, and on Unix workers outlive a
  runtime that is killed until they see the end of their input. On Windows each process then gets a job object of its
  own.
- The binary sets the launcher (itself), the job object and the signal handlers, and makes itself non-dumpable. An
  embedding program has to do that itself.
- When `serve` returns, no operation, lease, recovery or sweep is at work any more. The tasks of runs that were active
  may hold the store for a moment longer. If you drop its future instead, the same things end, but nothing waits for
  them, and the leases of active runs lapse on their own.

Open gaps are listed in [missing primitives](../missing-primitives.md).
