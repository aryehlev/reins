# reins-runtime

The Reins runtime process. It serves **one host** over **one JSON Lines connection** (contract 1,
[protocol section 8](../protocol/README.md#8-contract-1-host-and-runtime)): the binary `reins-runtime` on its
standard input and output, the library over any pair of byte streams. Behind the connection it runs a
`reins_core::Engine` with the built-ins of this repository registered (store, directory workspaces, repository
tools, model adapters, reference and coding controllers), serves the controllers, tools, models and policies the
host itself provides on the same connection (section 8.12), starts, talks to and stops the worker processes
that run configurations name (contract 3, sections 7 and 9), and offers the tools of the MCP servers its settings
list ([MCP servers](#mcp-servers)). With the `http` setting it also, or instead, serves the **HTTP binding**
([section 11](../protocol/README.md#11-http-mapping-and-remote-workers)): every host operation for bearer-token principals, and
**remote workers** that announce themselves and lease their requests ([The HTTP endpoint](#the-http-endpoint-section-11),
[Remote workers](#remote-workers-section-116)).

```sh
reins-runtime --store sqlite:/var/lib/reins/runs.db --state-dir /var/lib/reins/state --recover
reins-runtime --settings /etc/reins/settings.json --http 127.0.0.1:8411   # HTTP only, principals in the file
```

```rust
use reins_runtime::{serve, RuntimeOptions, Settings};

let (reader, writer) = (tokio::io::stdin(), tokio::io::stdout());
serve(reader, writer, RuntimeOptions::new(Settings::default())).await?;
```

## Guarantees

* **Machine-facing.** No prompts, no colours, no terminal handling, nothing interactive.
* **Standard output carries protocol messages only**, one JSON object per line, each followed by a line feed and
  flushed. `--help` and `--version` are the only exceptions (they print text and exit).
* **Standard error is silent unless `--log` (setting `log`) is given**, with one exception: the single line that
  explains why the binary could not start (bad arguments, a store that cannot be opened). With `--log`, every
  diagnostic line starts with `reins-runtime: ` and is one line: control characters and bidirectional
  formatting characters in what it quotes (a name a remote worker announced, an error a peer sent, a line of a
  worker's standard error, ANSI colours included) are written as escapes such as `\u{a}`, so no peer can start
  a line of its own. Each line a worker writes to its standard error is forwarded
  as `reins-runtime: [the worker <name> of run <run>] <line>` (an MCP server's as
  `reins-runtime: [the MCP server <name>] stderr: <line>`); without it, their standard error is discarded.
  Either way it is always read, so a worker or server never blocks on it: bytes that are not UTF-8 are replaced (U+FFFD), a
  line longer than 8 KiB is cut (`... (<n> more bytes)`), and a last line without a line feed is still forwarded.
  Diagnostic lines are written synchronously: with `--log`, the host must read the runtime's standard error.
* **Exit status:** `0` after a clean shutdown (end of input, SIGTERM, SIGINT, a connection fault, or `--help` and
  `--version`); `1` when the runtime could not be set up (store, state directory, settings that only fail when
  applied, such as an unreadable replay file, a token file that cannot be read or holds no valid token, an HTTP
  address that cannot be bound); `2` for bad arguments or a bad settings file. Serving HTTP only, the binary
  reads nothing from standard input, writes nothing to standard output, and stops on SIGTERM or SIGINT.
* **Credentials come only from the runtime's own environment.** Settings name no credentials; run configurations
  can name the *variable* an adapter reads (`api_key_env`), never a value, and only a variable the settings allow
  for that endpoint; nothing on the wire carries one. A run configuration cannot point a built-in model adapter at
  another endpoint, nor send a credential to an endpoint, unless the settings allow it
  ([Model endpoint allowlist](#model-endpoint-allowlist)), and cannot copy a variable of the runtime's environment
  into a worker unless `workers.allow_env_from` lists it ([Workers](#workers-sections-7-and-9)). The runtime itself writes no
  credential into any message, event, error, artifact or diagnostic line (tests/adversarial_process.rs plants
  credentials in the runtime's environment and looks for them everywhere).
* **What a run configuration is trusted with.** A configuration that names `workers` starts programs of its
  choice as the runtime's user. Such a program gets none of the runtime's environment beyond the baseline and
  what `workers.allow_env_from` allows, and on Linux the binary makes itself non-dumpable
  (`PR_SET_DUMPABLE` 0) at start, so a worker without `CAP_SYS_PTRACE` cannot read `/proc/<runtime>/environ`.
  But it can read every file and reach every service the runtime's user can, and what it returns travels on
  the wire like any tool value. Accept `workers` only from parties you would let run code as that user, or run
  the runtime as a user (or in a container) that holds nothing else of value; a runtime run as root gives its
  workers `CAP_SYS_PTRACE` and so every process's environment. Embedders of `serve` set the process's
  dumpability themselves.
* **Runs outlive the connection.** Nothing in flight is recorded as failed because the connection ended, whatever
  the reason: runs stay in the store as they were, and the leases of active runs are released at shutdown so
  another process can recover them at once.

## Command line

```
reins-runtime [--settings FILE] [--store memory|sqlite:PATH] [--state-dir DIR]
              [--recover] [--lease-ms N] [--allow-endpoint URL]...
              [--allow-endpoint-key NAME=URL]... [--allow-key-env NAME]...
              [--allow-env-from NAME]... [--http ADDR] [--stdio]
              [--http-address-file FILE] [--isolation-claims accept|refuse]
              [--log]
reins-runtime [--settings FILE] --store sqlite:PATH --compact
reins-runtime --help | --version
```

| Flag | Setting | Meaning |
|---|---|---|
| `--settings FILE` | | Read the settings file first (JSON, below). Flags override it. |
| `--store memory` / `--store sqlite:PATH` | `store` | Where runs are stored. |
| `--state-dir DIR` | `state_dir` | The state directory of the directory workspaces. |
| `--recover` | `recover: true` | Recover the store's non-final runs after `hello` (and the `provide` that follows it). |
| `--lease-ms N` | `lease_ms` | The ownership lease of active runs, N > 0. |
| `--allow-endpoint URL` | `models.allow_endpoints` (appended: `URL`) | An endpoint run configurations may name, which receives no credential. Repeatable. |
| `--allow-endpoint-key NAME=URL` | `models.allow_endpoints` (appended: `{"url": URL, "key_env": [NAME]}`) | An endpoint run configurations may name, and a credential variable that may be sent to it. Repeatable; entries for one URL are merged. |
| `--allow-key-env NAME` | `models.allow_key_env` (appended) | A credential variable a binding of a provider's own endpoint may name in `api_key_env`. Repeatable. |
| `--allow-env-from NAME` | `workers.allow_env_from` (appended) | A variable of the runtime's environment that `{"from": NAME}` may copy into a worker. Repeatable. |
| `--http ADDR` | `http.listen` | Serve the HTTP binding on `ADDR`: `HOST:PORT`, `[IPv6]:PORT`, `localhost:PORT` or a port alone (on 127.0.0.1). A loopback address only. Port 0 picks a free port. The principals come from the settings file. |
| `--stdio` | `http.stdio: true` | Serve the pipe on standard input and output as well as HTTP. |
| `--http-address-file FILE` | `http.address_file` | Write the address the endpoint listens on to `FILE` (`127.0.0.1:41234` and a line feed, written atomically) once it listens; removed at shutdown. |
| `--isolation-claims accept` / `refuse` | `isolation.peer_claims` | What the runtime does with the isolation level a tool of the host or of a remote worker declares ([Isolation claims](#isolation-claims-section-1012)). |
| `--log` | `log: true` | Diagnostics on standard error. |
| `--compact` | | Compact the SQLite store file the settings name (`--store sqlite:PATH` or `store`) (`SqliteStore::compact`: it also turns on the page reclaiming that `retention.reclaim_pages` uses, for a file created before revision 1.4), print `compacted sqlite:<path>: <n> bytes before, <m> bytes after` and exit with 0. No runtime may use the file meanwhile: a file in use is not compacted (`(in_use)`, exit status 1). Not with `--http`, `--stdio` or `--recover`; only `sqlite` settings of the settings file apply. |
| `--help`, `-h` / `--version` | | Print the usage / `reins-runtime <version>` and exit with 0. |

`--flag=value` works as well as `--flag value`. Unknown flags, a missing value, a value for a flag that takes none,
`--settings` given twice and settings that fail the checks below exit with 2.

## Settings

A settings file is one JSON object; unknown members are refused, everything is optional.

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
      {"url": "https://llm-gateway.internal.example/v1", "key_env": ["LLM_GATEWAY_KEY"]}
    ],
    "allow_key_env": ["TEAM_ANTHROPIC_KEY"],
    "replay": {"recorded": {"file": "/var/lib/reins/coder.jsonl", "sequential": false}}
  },
  "workers": {"hello_ms": 10000, "max_restarts": 3, "stop_ms": 2000, "allow_env_from": ["GOCACHE"],
              "limits": {"open_files": 4096}},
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
        "url": "https://mcp.docs.internal.example/mcp",
        "token": {"file": "/etc/reins/docs-mcp.token"},
        "effects": ["net"],
        "elicitation": true
      }
    },
    "init_ms": 10000,
    "http": {"max_concurrent": 16}
  },
  "http": {
    "listen": "127.0.0.1:8411",
    "principals": {
      "ci": {"tokens": [{"file": "/etc/reins/ci.token"}], "host": true},
      "desk": {"tokens": [{"env": "REINS_DESK_TOKEN"}], "host": true, "act_for_others": true},
      "runner": {"tokens": [{"file": "/etc/reins/runner.token"}], "workers": ["ci-runner"]},
      "team-a": {"tokens": [{"file": "/etc/reins/team-a.token"}], "host": true, "runs": "own", "remote_workers": ["ci-runner"]}
    },
    "cors": {"origins": ["https://console.example"]},
    "limits": {"connections": 256, "streams_per_principal": 16}
  }
}
```

| Setting | Type | Default | Meaning |
|---|---|---|---|
| `store` | `"memory"` or `"sqlite:<path>"` | `"memory"` | `memory`: runs end with the process. `sqlite:<path>`: the durable store of [`reins-sqlite`](../adapters/sqlite) in that file (created if missing; its directory must exist), shared by every runtime process that opens it. A file that cannot be opened exits with 1 and names the reason (`schema_too_new`, `not_a_reins_store`, ...). |
| `state_dir` | path | a private temporary directory | Where `DirWorkspaces` keeps its state (`<state_dir>/workspaces`: object stores, revision manifests, disposable copies). Created if missing and never removed. Without it the runtime uses a fresh directory under the system's temporary directory (mode 0700), removed when the runtime stops, so workspaces do not survive the process: **set it whenever runs must be recovered by another process.** |
| `recover` | bool | `false` | After the host's `hello`, recover every non-final run of the store whose lease is free (`Engine::recover_all`, section 10.3), and every run another process held at that moment, when its lease lapses ([Lifecycle and recovery](#lifecycle-and-recovery)). Off by default: with a shared store, which process takes over a run is the hosts' decision, and a host can always recover one run with `resume` (or by resolving, signalling or cancelling it). For a host that negotiated `provide`, the recovery begins with its first request, or 2 s after `hello` when it sends none. |
| `lease_ms` | integer > 0 | the engine's (60000) | The ownership lease of active runs. A process that crashes keeps its runs leased for at most this long. |
| `log` | bool | `false` | Diagnostics and the workers' standard error on standard error. |
| `sqlite.allow_network_filesystem` | bool | `false` | Open a SQLite store file on a network or FUSE file system (NFS, SMB, sshfs, a Windows share) instead of refusing it (exit status 1, `network_filesystem`). SQLite's locks and its write-ahead log are unsafe there when more than one host opens the file: set it only when exactly one host ever opens the file and its locks are known to work. It never makes sharing a store between machines safe. |
| `retention.workspaces_after_ms` | integer, 0 to 31536000000 | absent (never) | Reclaim the workspaces of a final run this long after it ended (section 10.3, revision 1.4). The run keeps its result, events and artifacts; workspace objects it shares with other runs are collected only once no run uses them. |
| `retention.runs_after_ms` | integer, 0 to 31536000000, not less than `workspaces_after_ms` | absent (never) | Remove a final run from the store this long after it ended, its workspaces first; a removed run is `not_found` for every operation, on both transports. |
| `retention.sweep_interval_ms` | integer, 1000 to 86400000 | `60000` | How often the sweeper runs while either period is set. |
| `retention.sweep_batch` | integer, 1 to 10000 | `100` | How many runs one sweep handles in each pass (workspaces, runs); the next sweep goes on where it stopped. |
| `retention.reclaim_pages` | integer, 0 to 1048576 | `4096` | How many free pages of the store file a sweep that removed runs gives back to the file system (`Store::reclaim`; SQLite files created by revision 1.4 or converted by `--compact`). 0 gives nothing back. |
| `children.enabled` | bool | `true` | Offer the capability `children` (section 10.11, revision 1.4) in `hello` to hosts and workers ([Child runs](#child-runs-section-1011)). Off: no connection negotiates it, so no run can spawn. |
| `children.per_spawn` | integer, 1 to 64 | `8` | The most children one `spawn` creates; more fail the `spawn` with `validation_failed`, `data.reason` `fan_out`. |
| `children.per_run` | integer, 1 to 256 | `32` | The most children one run creates over its life. |
| `children.depth` | integer, 1 to 8 | `2` | The largest depth of a child: a run at this depth cannot spawn. |
| `children.concurrency` | integer, 1 to 64 | `4` | The most children of one parent admitted at once; a parent's `max_concurrency` admits fewer. |
| `children.engine_active` | integer, 1 to 1024 | `64` | The most child runs this runtime drives at once. Each child starts the process workers of its configuration, so this bounds their number too. |
| `children.output_bytes` | integer, 1024 to 8388608 | `1048576` | The largest `finish` output of a child run. |
| `children.join_bytes` | integer, 65536 to 12582912 | `8388608` | The largest value of a `join` event. |
| `controllers.run_info_bytes` | integer, 65536 to 8388608 | `2097152` | The largest serialized `run_info` of a decide request (section 6.1, revision 1.4): what a controller that negotiated `run_info` is told of its run (its tools in the order of `config.tools`, the features of each model role, `config.verify`, `config.grants` and `config.controller.options`, nothing else of the configuration). A run whose `run_info` would be larger is refused at `start` with `validation_failed`, `data.reason` `too_large`, `data.path` `/config/tools`, `data.limit` and `data.bound` `controllers.run_info_bytes`, before anything is created; one recovered under a smaller bound fails at its next decision. With `children.join_bytes` it is at most 14680064 (14 MiB): one decide request may carry both, and a settings file over that is refused at load, naming both settings. |
| `host.max_controllers` | integer, 1 to 4096 | `256` | The most controllers a host on a pipe provides at once, those of `hello` included ([`provide`](#what-the-host-serves-section-812)). |
| `host.max_tools` | integer, 1 to 8192 | `1024` | The same for tools. |
| `host.max_models` | integer, 1 to 4096 | `256` | The same for models. |
| `host.max_policies` | integer, 1 to 1024 | `64` | The same for policies. |
| `host.max_context_builders` | integer, 1 to 1024 | `64` | The same for context builders. |
| `host.max_observers` | integer, 1 to 256 | `16` | The same for observers. |
| `observers.queue_events` | integer, 16 to 65536 | `1024` | The events one observer's queue holds for one run (section 7.9, revision 1.4). When a committed event finds it full, the oldest events are dropped and counted: the next batch's `dropped` says how many. Observers never slow a run down. |
| `observers.queue_bytes` | integer, 65536 to 67108864 | `4194304` | The serialized bytes of that queue, dropped the same way. |
| `observers.batch_events` | integer, 1 to 4096 | `256` | The most events of one batch (`invoke` of `observer:<name>` with `{events, dropped?}`). One batch per observer and run is in flight at a time. |
| `observers.batch_bytes` | integer, 4096 to 8388608 | `1048576` | The serialized bytes of the events of one batch; an event larger than this travels in a batch of its own. |
| `observers.deadline_ms` | integer, 100 to 300000 | `10000` | The `deadline_ms` of a batch. A batch that is not answered in time, or whose worker or lease is lost, is not sent again: its events are counted in the next batch's `dropped`. |
| `observers.flush_ms` | integer, 0 to 60000 | `5000` | How long the queue of a run that ended, or is no longer active here, is still delivered before it is discarded. The observers of a run share one deadline, so the run's workers and MCP servers of scope `run` are stopped at most this long after it ended, however many observers it has. |
| `context.items` | integer, 1 to 65536 | `4096` | The most items a context builder may report for one model call (section 7.9, revision 1.4); more fail the model attempt with `validation_failed`, `data.reason` `too_many`, `data.bound` `context.items`. |
| `artifacts.put_bytes` | integer, 4096 to 8388608 | `4194304` | The content bytes of one artifact a call puts (sections 5.5 and 7.10, revision 1.4), on every path: a pipe host's `put_artifact`, a process worker's `put_artifact`, a remote worker's lease step `artifact_put`, a built-in tool. A larger put fails with `validation_failed`, `data.stage` `input`, `data.reason` `too_large`, `data.limit`, `data.bound` `artifacts.put_bytes` and `data.size` (over HTTP status 422). |
| `artifacts.call_puts` | integer, 1 to 1024 | `64` | The puts of one call; one more fails the same way with `data.reason` `too_many`. |
| `artifacts.call_bytes` | integer, 1048576 to 268435456 | `33554432` | The bytes all puts of one call may add. |
| `artifacts.call_reads` | integer, 1 to 65536 | `1024` | The `artifact` reads of one call, and how many references the runtime takes from a request it sends: those are what the peer may read. |
| `artifacts.run_bytes` | integer, 1048576 to 4294967296 | `268435456` | The bytes the calls of one run may put while it is active in this process. |
| `media.item_bytes` | integer, 1024 to 8388608 | `5242880` | The decoded bytes of one image or document block of a model call (section 7.7, revision 1.4), inline or read from an artifact; a larger block fails the call with `validation_failed`, `data.bound` `media.item_bytes`. |
| `media.call_bytes` | integer, 1024 to 10485760 | `8388608` | The decoded bytes of all such blocks of one call. |
| `isolation.peer_claims` | `"accept"` or `"refuse"` | `"accept"` | What a tool of the host or of a remote worker that declares the level `process` or `sandbox` is: its peer's claim (`accept`, as in revision 1.3), or disabled because the runtime does not contain it (`refuse`): a call fails with `isolation_unavailable`, `data.reason` `not_contained` ([Isolation claims](#isolation-claims-section-1012)). |
| `results.result_bytes` | integer, 1048576 to 16711680 | `16711680` (16 MiB less 64 KiB) | The largest result of a run (`RunResult` as `result` returns it), which is also the largest page of `events`. A `finish` whose result would be larger fails the run with `controller_failed`, `data.reason` `result_too_large` (`data.limit`, `data.size`, `data.bound` `results.result_bytes`); so does a `fail` action or a controller's error reply whose `run.failed` or result would be larger, with the controller's error, without its `data`, as `data.cause`. The default keeps every `result` reply, final event and page of `events` within the 16 MiB line limit on both transports. |
| `results.evidence_item_bytes` | integer, 1024 to 1048576 | `262144` | The largest evidence item a tool may return; a larger one fails the call with `validation_failed`, `data.reason` `evidence_limit`. |
| `results.revision_evidence_bytes` | integer, 65536 to 8388608 | `4194304` | The most evidence one revision of a workspace may collect, joined evidence of child runs included (a `join` that would exceed it is refused with `too_large`). |
| `results.diff_files_bytes` | integer, 0 to 1048576 | `262144` | The longest list of files a diff reference carries; a longer one is left out and the host reads the files from the diff artifact. |
| `tools.checks` | object | detection from marker files | Options of the built-in `check` tool, as `reins_tools::CheckTool::from_options` reads them: `detect` (`"base"`, `"current"`, `"off"` or a bool), `profiles` (explicit check profiles), `isolation` (`"process"`, `"sandbox"`, `"none"`), `timeout_ms`. |
| `tools.exec` | array of `{"argv": [...], "extra_args": bool}` | `[]` | The argument vectors `exec.run` may run (an `ExecRule` each: a call must start with `argv`; further arguments only with `extra_args`). Empty: there is no `exec.run` tool. |
| `tools.limits` | object | `{}` | The resource limits of the commands the built-in tools run (`exec.run`, `check`, git), applied by the resident launcher: `memory_mb` (16 to 1048576), `cpu_seconds` (1 to 2592000), `open_files` (16 to 1048576), `file_size_mb` (1 to 1048576), each optional ([Limits](#limits)). |
| `models.allow_endpoints` | array of URLs or `{"url": URL, "key_env": [NAME, ...]}` | `[]` | The `base_url` values run configurations may set for `anthropic` and `openai`, each with the credential variables that may be sent to it (none for a bare URL; below). Each URL must be an `http` or `https` URL with a host and without credentials; trailing slashes are ignored. |
| `models.allow_key_env` | array of variable names | `[]` | The variables a binding *without* `base_url` (the provider's own endpoint) may name in `api_key_env`, besides the provider's own: `ANTHROPIC_API_KEY` for `anthropic`, `OPENAI_API_KEY` for `openai` (below). |
| `models.replay` | object: provider name → `{"file": path, "sequential": bool}` | `{}` | Extra model providers that answer from a recording (`reins_models::ReplayProvider`, the JSON Lines a `RecordingProvider` writes; format below): by request key, or in file order with `sequential`. No network, no credentials. A name may not be `anthropic` or `openai`. |
| `workers.hello_ms` | integer > 0 | `10000` | How long a worker has to answer `hello`. |
| `workers.max_restarts` | integer ≥ 0 | `3` | How often a worker that exited is started again, per run and worker. |
| `workers.stop_ms` | integer > 0 | `2000` | How long a worker has to exit after its standard input was closed before it is killed. |
| `workers.allow_env_from` | array of variable names | `[]` | The variables of the runtime's environment that a worker's `{"from": NAME}` may copy. Any other `{"from"}` fails `start` with `denied`, `data.source` `settings`, `data.path` `/config/workers/<worker>/env/<KEY>`, `data.reason` `env_not_allowed`, whether the variable is set or not; a listed variable that is not set is `validation_failed` (section 9). |
| `workers.limits` | object | `{}` | The resource limits of worker processes and of MCP servers started with a `command`, members and bounds as `tools.limits` ([Limits](#limits)). |
| `mcp.servers` | object: server name → server (below) | `{}` | The MCP servers whose tools runs may use, as `mcp.<server>.<tool>` ([MCP servers](#mcp-servers)). A name is 1 to 64 of `A-Z a-z 0-9 _ -`, not starting with `-`. |
| `mcp.servers.<name>.command` | non-empty array of strings | (required unless `url`) | The argument vector, never run through a shell. The first item is looked up on the runtime's `PATH` unless it holds a path separator; a program that is not found fails the setup (exit status 1, `mcp.servers.<name>.command.0`). Not with `url`. |
| `mcp.servers.<name>.url` | string | absent | A server reached over Streamable HTTP instead of a process: an absolute `https` URL, or `http` to a loopback host; no user information, no fragment, at most 2048 bytes. Not with `command` or `env` (refused at `mcp.servers.<name>.url` and `.env`). |
| `mcp.servers.<name>.token` | `{"file": PATH}` or `{"env": NAME}` | absent | The bearer token of a `url` server, read when the runtime starts (trimmed, 1 to 8192 visible ASCII characters) and sent to that server only. Never from the wire or a run configuration, never in an event, error, result or log line. The variable may not also be in `workers.allow_env_from`, `models.allow_key_env`, a `key_env` of `models.allow_endpoints`, an MCP server's `env` or the token sources of `http.principals`. Not with `command`. |
| `mcp.servers.<name>.env` | object: variable → string or `{"from": NAME}` | `{}` | Added to the environment baseline of section 9. `{"from": NAME}` copies a variable of the runtime's environment; these settings are the operator's, so no allowlist applies, but the variable must be set (else the setup fails, `mcp.servers.<name>.env.<KEY>`). |
| `mcp.servers.<name>.effects` | array of effect classes | every class | The effects of the server's tools that `tools` does not classify. What a server says about its tools (`readOnlyHint` and the like) never changes them. |
| `mcp.servers.<name>.idempotent` | bool | `false` | Whether the server's tools may be sent again after the server exited during a call, unless `tools` says otherwise. |
| `mcp.servers.<name>.tools` | object: MCP tool name → `{"effects": [...], "idempotent": bool}` | `{}` | Settings of single tools; each member is optional and falls back to the server's. |
| `mcp.servers.<name>.scope` | `"runtime"` or `"run"` | `"runtime"` | `runtime`: one process serves every run. `run`: each active run gets a process of its own (with `url`: a link of its own, for the session state of a legacy server). |
| `mcp.servers.<name>.elicitation` | bool | `false` | Declare form and URL elicitation to the server (modern servers only): a tool may then ask for input, which the run's controller answers through the companion tool `mcp.<name>` ([MCP servers](#mcp-servers)). |
| `mcp.servers.<name>.sampling` | `{"role": ROLE, "max_tokens": N}` | absent | Declare sampling (modern servers only): the controller answers with a `model` action on `role` and the companion tool. `max_tokens` 1 to 1000000, default 4096. |
| `mcp.servers.<name>.roots` | bool | `false` | Declare roots and answer `roots/list` with the root of the call's workspace as a `file://` URI. Off by default: it discloses an absolute local path. |
| `mcp.servers.<name>.input_rounds` | integer, 1 to 64 | `8` | How many rounds of input requests the client answers by itself within one call (roots), before the call fails. |
| `mcp.init_ms` | integer > 0 | `10000` | How long starting a server may take: the process, the version probe, the handshake and listing its tools. |
| `mcp.probe_ms` | integer > 0 | `3000` | How long the `server/discover` probe waits before the server is taken to be a legacy one and sent `initialize`. |
| `mcp.stop_ms` | integer > 0 | `2000` | How long a server has to exit after its standard input was closed, and again after SIGTERM, before it is killed. |
| `mcp.max_inline_bytes` | integer | `32768` | How many bytes of content a tool's value holds inline; larger content is stored as an artifact of the run. |
| `mcp.continuations` | integer, 1 to 65536 | `1024` | How many calls that wait for input (an `input_required` continuation) are kept; the oldest is forgotten first. |
| `mcp.continuation_ms` | integer, 1000 to 604800000 | `86400000` | How long a continuation may be used. |
| `mcp.http.max_response_bytes` | integer, 1024 to 268435456 | `16777216` | The largest answer of a `url` server (a JSON body or one SSE event). |
| `mcp.http.max_notifications` | integer, 0 to 1000000 | `10000` | The most notifications one call's SSE stream may carry. |
| `mcp.http.max_concurrent` | integer, 1 to 256 | `16` | The most requests in flight to one `url` server. |
| `mcp.http.connect_ms` | integer, 100 to 120000 | `10000` | How long connecting to a `url` server may take. |
| `http` | object | absent | Serve the HTTP binding ([The HTTP endpoint](#the-http-endpoint-section-11)). Absent: the pipe only. |
| `http.listen` | `HOST:PORT` | `127.0.0.1:8411` | The address. Anything but a loopback address is refused (exit status 2): the endpoint speaks plain HTTP. |
| `http.stdio` | bool | `false` | Serve the pipe as well (one engine behind both). Off: HTTP only. |
| `http.address_file` | path | none | Where to write the bound address (`--http-address-file`). |
| `http.principals` | object: name → principal | (required, at least one) | Who may call the endpoint. A name is a protocol `Name`; it is the `identity` recorded for its `resolve`s. |
| `http.principals.<p>.tokens` | non-empty array of `{"file": PATH}` or `{"env": NAME}` | (required) | Where the principal's bearer tokens are read at start (surrounding whitespace trimmed): a file, or a variable of the runtime's environment. A token is 32 to 1024 characters of `b64token` (RFC 6750) and belongs to one principal; otherwise the runtime does not start (exit status 1, naming the principal and the file or variable, never the token). A token variable may not also be in `workers.allow_env_from`, `models.allow_key_env`, a `key_env` of `models.allow_endpoints` or an MCP server's `env`. Tokens never come from the wire or a run configuration. |
| `http.principals.<p>.host` | bool | `false` | May call the host operations. |
| `http.principals.<p>.workers` | array of worker names | `[]` | The worker names it may announce and serve. |
| `http.principals.<p>.act_for_others` | bool | `false` | May `resolve` naming another `identity` (logged with the principal's name). |
| `http.principals.<p>.process_workers` | bool | `false` | May `start` runs whose `config.workers` start processes; otherwise such a `start` fails with `denied`, `data.source` `settings`, `data.reason` `process_workers_not_allowed` and `data.path` `/config/workers/<worker>`. |
| `http.principals.<p>.runs` | `"all"` or `"own"` | `"all"` | The runs its host operations may name (section 11.2, revision 1.4): every run of the store, or only those it started over HTTP. With `"own"`, any other run does not exist for it: every route that names one answers exactly as for an unknown run (`not_found`, `data.run`), `resolve` included, before the identity is looked at. |
| `http.principals.<p>.remote_workers` | array of at most 1024 unique worker names | absent (any) | The remote workers its runs may name; a `start` that names another fails with `denied`, `data.source` `settings`, `data.reason` `remote_worker_not_allowed`, `data.path` `/config/workers/<worker>`. |
| `http.cors.origins` | non-empty array of origins | absent | Send CORS headers to these origins (exactly, such as `https://console.example`) and answer their preflights. Absent: no CORS headers at all, and `OPTIONS` is `unsupported_op`. |
| `http.max_wait_ms` | integer ≥ 30000 | `60000` | The cap on `wait_ms` of `events`, `result` and `lease`. |
| `http.lease_ms` | integer > 0 | `30000` | `expires_in_ms` of every lease. The protocol asks for at least 10000; smaller values are for tests. |
| `http.heartbeat_ms` | 1 to 15000 | `15000` | How long an event stream may be silent before a `: keep-alive` comment. |
| `http.limits.connections` | integer > 0 | `256` | Open connections; one more is closed at once. |
| `http.limits.requests_in_flight` | integer > 0 | `1024` | Requests being answered (an event stream counts only while it is set up), and host operations at work whose client left; one more is `internal`, `data.reason` `too_many_requests`, `Retry-After: 1`. |
| `http.limits.waits_per_principal` | integer ≥ 16 | `16` | Waiting `events`, `result` and `lease` of one principal; one more is answered at once with `Retry-After: 1`. |
| `http.limits.streams_per_principal` | integer ≥ 16 | `16` | Event streams of one principal; one more gets `retry: 5000` and `Retry-After: 5` only. |
| `http.limits.leases_per_principal`, `leases_total` | integers > 0 | `256`, `4096` | Active leases; beyond them `lease` answers 204 with `Retry-After: 1`. |
| `http.limits.queued_per_worker` | integer > 0 | `4096` | Requests waiting for one worker name; one more fails its call with `internal`, `data.reason` `too_many_requests`. |
| `http.limits.stream_queue`, `stream_stall_ms` | integers > 0 | `64`, `10000` | The queue of one event stream, and how long a durable event may wait for room in it before the reader is disconnected. |
| `http.limits.header_read_ms`, `body_read_ms` | integers > 0 | `30000`, `30000` | Time to read a request's head (also the longest an idle keep-alive connection stays open) and its body; then the connection is closed. |
| `http.limits.write_stall_ms` | integer > 0 | `10000` | How long a write to a client may wait for the client to take bytes (a client that reads none of its answers, or stopped reading an event stream); then the connection is closed. |

Settings configure the process. A run configuration arrives with each `start` and cannot change them. A value
outside its bounds stops the runtime before it serves, naming the setting (`results.result_bytes must be
between 1048576 and 16711680 (bytes), not 5`).

**Replay files** (`models.replay`). One recorded model call per line of JSON Lines, the format of
`reins_models::RecordingProvider` ([reins-models README](../adapters/models/README.md#recording-and-replay)):

```json
{"v": 1, "key": "sha256:<hex>", "role": "coder", "provider": "recorded", "args": {"messages": []}, "deltas": [{"text": "Hel"}, {"text": "lo"}], "value": {"text": "Hello", "stop": "end"}, "usage": {"input_tokens": 3, "output_tokens": 1}}
```

`v` is 1. `args` is the call's `ChatRequest`, `deltas` the `ChatDelta`s sent before the outcome, `value` a
`ChatOutput` (protocol section 7.7) and `usage` optional; a failed call has `"error": {...}` (an error object)
instead of `value` and `usage`. `model` and `options` are those of the binding, when it has them. `key` is
`sha256:` and the hex SHA-256 of the RFC 8785 canonical JSON of `{"args", "model", "options", "provider"}` of the
call (`null` for a `model` or `options` the binding does not have); a call is answered with the recordings of its key in file order, then the last
one again. With `"sequential": true` keys are ignored (any string will do) and the n-th call gets the n-th line,
so a test can write the file by hand; a call beyond the last line, like a call without a recording, fails with
`model_failed`.

## The host connection

* **Framing and validation.** Lines are split on the line feed byte only and may be at most 16 MiB. Every line is
  checked in the order of section 2.7: well-formed JSON object, usable `id`, `v`, known `op`, then the request's
  schema (embedded in `reins-protocol`). A malformed request gets an error reply (`invalid_message` with
  `data.path`, `unsupported_version`, `unsupported_op`); a line that is not well-formed, or has no usable `id`, is
  a **connection fault**: the runtime stops reading and shuts down as at the end of input (below); then it fails
  its requests still in flight to the host with `invalid_message`. Because the engine has already stopped by
  then, no run records that failure: a new connection recovers those runs. A string with an unpaired surrogate
  escape (`"\ud83d"` alone) does not make the line malformed (section 2.6): a request that holds one gets
  `invalid_message` with `data.path` at the string, a reply or stream item that holds one fails only its request,
  and the connection stays open; only an unpaired escape in the `id` itself is a connection fault. A message nests
  up to 128 levels of arrays and objects, itself included (section 12, rule 8); a deeper one is treated the same
  way, with `data.path` at the first array or object nested too deeply, and is a connection fault only when its
  `id` cannot be read. A free-form value of a request (a task's input, a signal's input, a resolution's value)
  nests up to 100 levels, itself included; a deeper one fails its request with `invalid_message`, `data.reason`
  `too_deep`, `data.limit` 100 and `data.path` at the first array or object too deep. Values from controllers,
  tools and models are checked where they enter the engine (section 12, revision 1.4).
* **Results fit in a message.** The `result` of a run and its final event carry the output inline, so a
  controller's `finish` whose result (the output with the run's diffs, evidence and usage, as `result` returns it)
  would be larger than `results.result_bytes` (16 MiB less 64 KiB by default) fails the run at the decision with
  `controller_failed`, `data.reason` `result_too_large`, `data.limit`, `data.size`, `data.bound`
  `results.result_bytes` and `data.cause` `internal`, whatever serves the controller; otherwise the run would
  complete with a result no transport could return. The engine checks this itself (revision 1.4), so it holds on
  the pipe and over HTTP alike. A controller's failure is bounded the same way: a `fail` action, or an error reply
  to `decide`, whose `run.failed` event or failed result would be larger ends the run with `controller_failed`,
  `data.reason` `result_too_large`, and as `data.cause` the controller's error without its `data` and with at most
  4 096 bytes of its message, so that a host reading `events` until the run ends always sees `run.failed`.
* **`hello` first, once.** Any other request before it fails with `conflict`, `data.reason` `hello_required`; a
  second `hello` with `conflict`, `data.reason` `hello_repeated`. The version is the highest both sides speak (else
  `unsupported_version` with `data.supported`). The runtime offers every capability of version 1 (`children` unless
  `children.enabled` is false, `run_info` included), then the host capabilities `remote_workers` (when this
  process serves HTTP too), `worker_policies` and `provide`; the connection's set is the base set plus what both offered. `hello` is handled before the next line
  is read, so requests pipelined after it see its outcome. The reply's `runtime` is `{"name": "reins", "version":
  <crate version>}`. A name listed twice in one list of `provides` fails `hello` with `invalid_message` and
  `data.path` at the second one.
* **Operations.** `start`, `events`, `subscribe`, `unsubscribe`, `signal`, `resolve`, `cancel`, `resume`,
  `result`, `artifact` map to the engine's host API one to one, with its errors (section 8 lists them).
  Every request after `hello` runs as a task of its own: no operation blocks the connection (section 8.1), so a
  `result` with `wait_ms` or a `start` that waits for a worker's handshake never delays other requests, and replies
  are written in the order they complete.
* **Subscriptions** write `event` notifications one at a time, each after the previous one was written; the engine
  coalesces ephemeral events (`model.delta`, `tool.progress`) for a subscriber that falls behind (`coalesced`
  counts them), so a slow host never makes the runtime buffer without bound. A subscription ends with `end`.
  After the reply to `unsubscribe` nothing more is written for it. `unsubscribe` is idempotent: a `sub` that
  ended (by `end` or an earlier `unsubscribe`) gets `{}` again, for the last 4096 ended subscriptions of the
  connection; any other `sub` is `not_found` with `data.sub`.
* **A host that does not read.** Lines waiting to be written to the host are counted; while they exceed
  `OUTPUT_BACKLOG_BYTES` (16 MiB, one line of the largest size) the runtime reads no further request, and resumes
  when the host catches up. Replies whose size the host chooses (`artifact`, `events`) are prepared at most 16 at
  a time (`LARGE_REPLIES`), each place freed only once its reply was written; an `events` request with `wait_ms`
  waits for its first event without taking a place. Pipelining requests therefore never makes the runtime hold
  more than a bounded amount of output, and a host that stops reading stalls only itself: runs go on.
* **Bounds and duplicate ids.** At most 4096 requests are in flight and 4096 subscriptions open on a connection;
  one more fails with `internal`, `retryable: true`, `data.reason` `too_many_requests` or
  `too_many_subscriptions` and `data.limit`. A request whose `id` equals one still in flight is refused with
  `invalid_message`, `data.path` `/id`, and not executed (section 2.3); its reply carries that `id`, and the
  first request still gets its own reply. Once a request's reply is queued, its `id` may come again.

## What the host serves (section 8.12)

Whatever the host lists under `provides` in `hello` is served on the same connection, in the other direction,
with the runtime's own id space: the runtime sends `decide` and `invoke` requests and `cancel` notifications, the
host replies.

* **Controllers** (`config.controller.kind` `host`): `decide` requests always carry `"op": "decide"`, and
  `controller` when the host provides more than one or negotiated `provide`. The connection's negotiated
  capability set governs them, unless a controller declared its own in `provide` (below). When the run's set
  holds `run_info` (revision 1.4), every `decide` carries `run_info` (bounded by `controllers.run_info_bytes`);
  otherwise the member is absent.
  Replies are checked as section 6.5 says, in that order: an error reply is the controller's own error; a reply
  whose `v` is wrong, an action of an unknown type or one that needs a capability the connection did not negotiate
  (`unsupported_action`), a member that needs one (`unsupported_capability`), and a reply that fails the schema
  (`invalid_message`) fail the run with `controller_failed` and the reason in `data.cause`; so does the absence of
  a reply within `config.deadlines.decide_ms` (`deadline_exceeded`). When the connection negotiated `deadline`
  (revision 1.4), every `decide` carries `deadline_ms`: how long the runtime will wait for the reply,
  `decide_ms` or less when the run's `budget.max_elapsed_ms` has less left; without it, no `deadline_ms`.
* **Tools, models and policies** (`provides.tools`, `.models`, `.policies`): `invoke` with `tool:<name>`,
  `model:<name>` (with `options` `{"role", "model"?, "options"?}` from the binding) or `policy:<name>` (with a
  `PolicyQuery` as `args` and no `effect`). Stream items (`delta`) become `tool.progress` and `model.delta`
  events. A model the host provides in `provide` may declare `features` (`structured`, `image`, `document`;
  section 7.7, revision 1.4); one provided in `hello` declares none. A model call that needs a feature its
  provider did not declare fails before any `invoke` with `validation_failed`, `data.stage` `input`,
  `data.reason` `unsupported_feature`, `data.feature`, `data.path`. Deadlines are `tool_ms`, `model_ms`, and for policy queries the time the engine waits for the policy:
  `decide_ms`, or less when the run's `budget.max_elapsed_ms` has less left. A policy query the engine stops
  waiting for (its deadline passed, the run was cancelled) is sent `cancel` (revision 1.4). A failing policy
  query, or a reply that is not a policy decision, denies.
* **Context builders** (section 7.9, revision 1.4; `provides.context_builders`, in `hello` or `provide`). A run
  whose `config.context.builder` names a builder the host provides (origin rule) sends `invoke` `context:<name>`
  once per model attempt, before the model call: id `<effect>/context`, `args` `{"role", "args", "max_tokens"?,
  "max_bytes"?}`, the binding's `options` at the top of the request, a read-only handle of the default workspace
  when the run's `grants` and the workspace's both hold `fs.read`, and as `deadline_ms` what remains of the model
  call's deadline: the role's `model_ms`, or less when the run's `budget.max_elapsed_ms` leaves less (the engine
  stops waiting for the builder then and closes the request). The
  reply `{"args", "items": [{"source", "ref", "bytes", "selected"}], "tokens"?}` replaces the model call's
  arguments; more than `context.items` items fail the attempt with `validation_failed`, `data.stage` `output`,
  `data.reason` `too_many`, `data.bound` `context.items`. A name that more than one source provides (the host, a
  worker of the run, the runtime's own `repo` builder) refuses `start` with `validation_failed` at
  `/config/context/builder`. A builder the host withdrew fails the attempt with `unsupported_capability`,
  `data.capability` `context:<name>`.
* **Observers** (section 7.9, revision 1.4; `provides.observers`). Every observer the host provides receives the
  committed events of every run the host serves while it is active here, redacted (`reins_core::observer::redact`:
  payload slots that can carry task content removed, credential-like strings masked), in batches: `invoke` `observer:<name>` with `{"events", "dropped"?}`, id `<run>/observer/<n>`, one batch per
  (observer, run) in flight, bounded by `observers.*` (above). The reply's value is ignored. A batch that is not
  answered within `observers.deadline_ms`, or whose connection ends, is not sent again: its events count in the
  next batch's `dropped` (delivery is at most once). Nothing an observer does reaches the run: no store write, no
  error, and a slow one only loses events. A withdrawn observer receives nothing more.
* **Artifacts of a call in flight** (sections 7.10 and 8.16, revision 1.4; host capability `artifacts`, always
  offered). While the host serves a tool call (`invoke` `tool:<name>`), it may store artifacts of that call with
  the host operation `put_artifact` `{"invoke": <the invoke id>, "kind", "content", "encoding"?, "media_type"?}`;
  the reply is the `ArtifactRef` `{"ref", "kind", "bytes", "media_type"?}`, written durably before it is sent, and
  the tool's result may name it. Without the capability it fails with `unsupported_capability`, `data.capability` `artifacts`;
  an `invoke` that is not in flight on the connection, or that allows no puts (a model call, a policy query, a
  context builder, an observer), with `conflict`, `data.reason` `not_in_flight`, `data.invoke`; a put beyond the
  `artifacts.*` bounds with `validation_failed`, `data.reason` `too_large` or `too_many`, `data.bound` the setting.
, revision 1.4; host capability `provide`, always offered). After `hello` the host
  adds, replaces and withdraws controllers, tools, models, policies, context builders and observers with
  `{"provides"?, "withdraw"?}`; the reply lists, per kind, the sorted names the connection provides afterwards.
  Without the capability it fails with `unsupported_capability`, `data.capability` `provide`; before `hello` with
  `conflict`, `hello_required`. A request is all or nothing: a name twice in one list of `provides` or `withdraw`,
  or both added and withdrawn, is `invalid_message` with `data.path` at the offending item, and changes nothing.
  A request that adds to a kind beyond its `host.max_*` bound (the items of `hello` count; `hello` itself is not
  bounded) is `invalid_message`, `data.reason` `too_large`, `data.limit`, `data.bound`, `data.path`
  `/params/provides/<kind>`. Withdrawing a name the host does not provide is ignored; a name provided again
  replaces the item. `provide` requests are applied before the next line is read, in the order they were read, and
  each swaps what the connection serves at once: a `start` sent at the same time resolves against what was
  provided before or after, never a mixture (every run takes one snapshot when it is opened). A controller that
  declares `capabilities` in `provide` governs its runs by base ∪ (declared ∩ what the runtime listed in its
  reply to `hello`), which may hold a capability the connection did not negotiate (section 3.2); in `hello` the
  member is ignored. An active run keeps what it resolved (a replaced tool keeps its old specification for it),
  but every request formed for it checks the item is still provided: a withdrawn controller fails the run at
  its next `decide` with `controller_failed`, `data.cause` `not_found` with `data.controller` (a reply to a
  `decide` already sent is accepted); a withdrawn tool fails the call with `unsupported_capability`,
  `data.capability` `tool:<name>`, without an `invoke`; a withdrawn model fails the call with `model_failed`,
  that error as `data.cause`; a withdrawn policy denies (`data.source` `policy`, `data.reason` `withdrawn`)
  without a query. What a host provides is held in memory for the connection only.
* **Ids.** `decide`: `<run>/<revision>`. `invoke`: `<run>/<call>`, where `<call>` is the engine's call ID
  (`call_<n>`, the `call` of events and evidence); policy queries: `<effect>/policy`. An id is never reused on one
  connection for a different request: should one come up twice (a run recovered on the same connection), the
  runtime appends `~<n>`. A `decide` sent again after a recovery reuses its id, as section 6 requires.
* **Late and mismatched replies** (sections 7.5 and 10.7). When a deadline passes or the run no longer needs a
  result (cancelled, finished, shut down), the runtime sends `cancel` and remembers the id for the lifetime of the
  connection: a reply or delta that arrives later is discarded (logged with `--log`). A reply to an id that was
  never sent, or a second reply, is a mismatched reply: it is discarded, and every `decide` in flight on the
  connection fails with `mismatched_reply` and is cancelled; other requests continue.

## Workers (sections 7 and 9)

The workers of `config.workers` are started when the run becomes active in this process (`start`, or a recovery)
and stopped when it is no longer (it ends, another process takes it over, or the runtime shuts down): one process
per run and worker. An entry of kind `remote` starts no process and gets nothing of what follows; see
[Remote workers](#remote-workers-section-116).

* **No shell.** `command` is the argument vector. Its first item is looked up on the runtime's own `PATH` unless
  it contains a path separator; a program that is not found fails `start` with `validation_failed`, stage
  `config`, `data.path` `/config/workers/<name>/command/0`. On Windows the program is
  also looked for with `.exe` after its name.
* **Environment.** Nothing is inherited but the baseline the specification lists: `PATH`, `HOME`, `LANG`,
  `LC_ALL`, `TZ`, `TMPDIR` (on Windows also `SystemRoot`, `PATHEXT`, `TEMP`, `TMP`, `USERPROFILE`), where the
  runtime has them, copied as they are (a value that is not UTF-8 is copied, not dropped). `env` adds literals
  and `{"from": "NAME"}` copies of the runtime's variables (overriding the baseline). `NAME` must be listed in
  `workers.allow_env_from`, else `start` fails with `denied`, `data.reason` `env_not_allowed`; a listed `NAME`
  that is not set fails `start` with `validation_failed`, `data.path` `/config/workers/<name>/env/<KEY>`.
* **Handshake.** `hello` first (`id` `"hello"`, the runtime's capability offer), unless `handshake` is false; a
  worker that does not answer within `workers.hello_ms`, refuses, or exits fails `start` with
  `validation_failed`, `data.path` `/config/workers/<name>`. Without a handshake the connection has the base capabilities
  and the worker serves what the configuration's `provides` says, without the members that need the worker
  capability `provide` (controller `capabilities`, model `features`, context builders, observers), which are
  ignored.
* **Per-controller capability sets** (section 3.2, revision 1.4). The runtime lists the worker capability
  `provide` in its `hello` (after `policies`). A worker whose result lists it too may declare `capabilities` for
  each controller it provides; the runs of that controller are then governed by base ∪ (declared ∩ the protocol
  capabilities the runtime offered), which may hold a capability the worker connection did not negotiate. A
  controller without the member keeps the connection's set. A result that declares the member without listing
  `provide` fails the schema, and so the handshake.
* **Policies** (revision 1.4). A worker whose `hello` result lists the worker capability `policies` may provide
  policies (`provides.policies`); a worker entry with `handshake: false` may list them in its `provides`. A run
  uses one as `{"kind": "worker", "worker": <name>, "name": <policy>}`, which needs the host capability
  `worker_policies` on a pipe (always offered; a host that does not negotiate it gets `unsupported_capability`,
  `data.capability` `worker_policies`, at `/config/policy` or `/config/workers/<name>/provides/policies`). A
  policy the worker does not provide fails `start` with `validation_failed` at `/config/policy/name`. Queries are
  `invoke` `policy:<name>` with the `PolicyQuery` as `args` and the `id` `<effect>/policy`, sent again after a
  restart of the worker; a query that fails or is not answered within the engine's wait denies.
* **Context builders, observers and model features** (sections 7.7 and 7.9, revision 1.4). A worker whose
  `hello` result lists `provide` may list `context_builders` and `observers` in its `provides`, and `features`
  (`structured`, `image`, `document`) for each model. Builders and observers are served as the host's are
  ([What the host serves](#what-the-host-serves-section-812)), on the worker's connection; a builder request lost
  to a restart of the worker is sent again (a builder only reads), an observer batch is not. A model call that
  needs a feature its provider did not declare fails before any request with `validation_failed`, `data.stage`
  `input`, `data.reason` `unsupported_feature`, `data.feature`, `data.path`.
* **Artifacts of a request in flight** (section 7.10, revision 1.4). The runtime lists the worker capability
  `artifacts` in its `hello`. A worker whose result lists it too may send, while a request of the runtime is in
  flight, `artifact` `{"invoke", "ref", "run"?, "offset"?, "limit"?}` to read and `put_artifact` `{"invoke",
  "kind", "content", "encoding"?, "media_type"?}` to store, `invoke` naming that request's `id`. A `decide` allows
  reads; a tool's `invoke` allows reads and puts; other requests allow neither. Reads cover the references that
  appear as strings in the request (`input`, `state`, `event`, `run_info` of a `decide`; `args` of an `invoke`), at
  most `artifacts.call_reads` of them, and what the call put; anything else, an `x-` reference and a missing one
  answer `not_found` with `data.ref`. The handle is looked up before the next line is read, so a request sent
  before the reply always finds its call. Errors: `unsupported_capability` (`data.capability` `artifacts`)
  without the capability, `conflict` `not_in_flight` with `data.invoke`, and the `artifacts.*` bounds as for the
  host. At most 16 of the worker's requests (`WORKER_REQUESTS`, error replies to its refused lines included) are
  served or have a reply not yet written at once; the next line is read once one of those replies was written,
  so a worker that sends requests without reading the replies stalls only itself (its calls run into their
  deadlines and it is stopped with its run) and cannot make the runtime load artifacts or hold replies without
  bound.
* **Requests.** `decide` for a worker controller (`controller` member when the worker provides more than one),
  `invoke` for its tools and models with the bare call ID as `id` (a worker connection serves one run), `cancel`
  notifications on deadlines and cancellation, the same reply checks, late and mismatched handling as on the host
  connection. Stream items become `tool.progress` and `model.delta`.
* **Restarts.** A worker that exits is started again on the next request, at most `workers.max_restarts` times
  per run, with a new handshake. A request in flight when it exited is sent again when that is safe — `decide`,
  model calls, and tools declared idempotent. A `decide` is sent again with the same `id` (section 6.5) and, when
  the worker negotiated `deadline`, with `deadline_ms` what is left of the engine's wait; an
  `invoke` sent again is a new attempt of the same `effect`, with an `id` of its own (the first one with `~<n>`)
  and, as `deadline_ms`, what is left of the first attempt's deadline (section 7.3). A call of a tool that is not
  idempotent is reconciled at once (section 10.3, revision 1.4): `effect.reconciled` with outcome `unknown`, then
  `tool.failed` with `unknown_outcome` (`data.effect`, and `data.cause` the worker's exit), which the controller
  receives as it is. Errors a worker's tool replies
  with are restricted as section 4.4 says (a reserved code becomes `tool_failed` with the original in
  `data.cause`); `unknown_outcome` from the runtime itself is not (`Tool::restricts_errors`). Without a restart
  left, requests fail with `internal`.
* **Malformed output.** A line that is not well-formed fails every request in flight on that worker with
  `invalid_message`, and the process is killed; the next request restarts it. A reply or stream item whose
  string holds an unpaired surrogate escape (for example from a Python worker that read a file name with
  `surrogateescape`) is not malformed: it fails only its call (`invalid_message` with `data.path`), and the
  worker keeps running.
* **Resident launcher** (section 10.12, revision 1.4). Every worker is started through the resident launcher of
  `reins_tools::launch`: the `reins-runtime` binary itself (`RuntimeOptions::worker_launcher`; the binary calls
  `reins_tools::launch::dispatch()` first in `main`). The launcher applies `workers.limits`, disables core dumps,
  starts the worker as its child in a process group it leads (Unix), and stays resident: it polls its parent
  every 100 ms and kills the whole group when the runtime is gone, however the runtime ended (SIGKILL included).
  When the runtime kills a worker, and once a worker has exited, whatever is left of its group (test runners it
  started, for example) is killed too, so a stopped worker leaves nothing running. On Linux the launcher is a
  child subreaper, and the runtime first ends every descendant of the launcher
  (`reins_tools::launch::end_descendants`), so a process the worker started in a session or group of its own
  (`setsid`) goes too. On Windows the runtime itself
  is in a kill-on-close job object and each launcher holds one for the tree it starts ([Platforms](#platforms)).
  An embedder of `serve` that sets no launcher starts workers directly: they then outlive a runtime that is
  killed until they see their input end, `workers.limits` is refused at setup, and the level `sandbox` is not
  available.
* **Sandbox** (Linux, revision 1.4). A worker whose tools declare the isolation level `sandbox`, on a machine
  where the launcher's sandbox works (`reins_tools::Executor::sandbox_available`), runs in the sandbox as a whole:
  no network, its own PID namespace, a file system that is read-only except its own run's workspaces (the run's
  directory of workspace copies, `<state_dir>/workspaces/runs/<run>`, created before the worker starts, and the
  root of the run's `local` workspace) and a private temporary directory, the home directory and the runtime
  sockets (`/run`, `/var/run`, `XDG_RUNTIME_DIR`) hidden; another run's copies are read-only to it. So a
  worker that declares one sandboxed tool loses the network for all of its tools. With a handshake the worker
  first starts at the level `process` and answers `hello`; if its tools declare `sandbox`, it is stopped and
  started again in the sandbox, where it must answer `hello` exactly as before (otherwise `start` fails with
  `validation_failed` at `/config/workers/<name>`, "answered hello differently in the sandbox than outside it").
  The level is then remembered for its argument vector and environment (`SANDBOX_MEMO`, 256 entries, the least
  recently used forgotten), so later runs start it in the sandbox at once; when such a start fails, what was
  remembered is dropped and the worker is asked again at `process`. Without a handshake its configured
  `provides` decides at once. Its tools are contained at the levels it was started at (`Tool::contained`): a tool
  declaring `sandbox` of a worker that could not be sandboxed fails with `isolation_unavailable`. **What such a
  worker is made of must be visible in the sandbox**: its program, script, interpreter and libraries may not lie in
  the home directory or the temporary directory (a project's own `node_modules` or virtual environment there, an
  interpreter installed by a version manager), unless they are in the root of the run's `local` workspace. The
  error of a start that fails in the sandbox says so. The runtime itself may be started anywhere: a worker whose
  inherited working directory is hidden starts in `/`.
* **Stopping.** The runtime closes the worker's standard input, waits `workers.stop_ms`, then kills it (and its
  group). Requests in flight end with `internal`. At shutdown the runtime also waits for workers whose run was
  closing at that moment, and for the rest of each worker's standard error. A process nobody waits for any more is
  killed at once: one that has not answered `hello` when its `start` or the call it was restarted for ends. The
  `artifact` and `put_artifact` requests at work end with their worker.

## MCP servers

The tools of the servers in `mcp.servers` are offered through [`reins-mcp`](../adapters/mcp), an MCP client over
stdio that implements MCP revision 2026-07-28 and falls back to `initialize` for servers of earlier revisions
(2025-11-25, 2025-06-18, 2025-03-26, 2024-11-05). Only the operator registers servers: a run configuration cannot
start one, it can only use the tools of the registered ones.

* **Names.** The tool `search` of the server `tracker` is `mcp.tracker.search`; a run uses it by listing that
  name in `config.tools`. A tool whose MCP name cannot be part of a reins name, or whose input schema is not a JSON
  Schema object the engine can check, is not offered.
* **Effects come from the settings.** Without `effects`, a tool declares every effect class, so the engine's
  grants check needs every class in `config.grants` (and `fs.read`, `fs.write` and `exec` in the workspace's
  grants), and a policy decides on each class. Classify the tools you know (`"effects": []` for a pure lookup,
  `["net"]` for a remote service): what a server says about its own tools is never trusted.
* **Start.** When a run becomes active here (`start`, or a recovery), the servers its tools name are started
  unless they run already, and their tools are listed. A server that cannot be started within `mcp.init_ms`, or
  that does not offer a tool the run names, refuses `start` with `validation_failed`, stage `config`, `data.path`
  `/config/tools/<i>`, and a message that says why ("could not be started: ...", "does not offer a tool ...", "lists the
  tool ..., which cannot be used: ..."). At recovery the tool is missing instead, and the reason is logged. A
  name that the host or a worker provides as well is provided twice (below).
* **Scope.** `runtime`: one process serves every run, from the first run that needs it until the runtime shuts
  down; the protocol is stateless, so this is the default. `run`: each active run has a process of its own,
  stopped when the run is no longer active here.
* **Processes.** As for workers: no shell, the environment baseline plus `env`, a process group of its own (on
  Unix), started through the resident launcher with `workers.limits`, so a killed runtime takes its servers with
  it. A server that exits is started again on the next call. Stopping closes its standard input, waits
  `mcp.stop_ms`, sends SIGTERM to its group, waits again, then kills the group. With `log`, its standard error is
  forwarded as `reins-runtime: [the MCP server <name>] stderr: <line>`, together with what the client notices about it
  (log messages it sends, requests it makes, late replies); otherwise both are discarded.
* **Calls.** Deadlines and cancellation send `notifications/cancelled`; progress notifications become
  `tool.progress`. Results become values (`{"content": [...], "structured": ...}`), with content beyond
  `mcp.max_inline_bytes` stored as artifacts of the run. A tool that reports an error (`isError`) fails with
  `tool_failed`, arguments the server refuses with `validation_failed`, a server that exits during a call with
  `unknown_outcome` unless the tool is idempotent (then the call is sent once more to a new process). The
  [reins-mcp README](../adapters/mcp/README.md) lists every shape and error.
* **Servers over HTTP.** A server with `url` is reached over Streamable HTTP (MCP 2026-07-28, falling back to the
  initialization-based transport of 2025-11-25) with its `token` as a bearer token, read once when the runtime
  starts; the token goes to that server only and never into an event, error, result or log line. `mcp.http.*`
  bounds the answers, notifications, requests in flight and connection time. A server that refuses the token
  refuses `start` like a server that cannot be started.
* **Input requests** (revision 1.4). With `elicitation` or `sampling` set, the server may ask for input during a
  call. The call then fails with `tool_failed`, `data.reason` `input_required`, `data.continuation`
  (`mc_` and 32 hex digits) and `data.input_requests` (by key: `{"kind": "elicitation", "mode", "prompt",
  "schema"}` or `{"kind": "sampling", "role", "request"}`). The run's controller answers each request (an `input`
  action with the prompt and schema, or a `model` action on the role) and calls the companion tool `mcp.<server>`
  with `{"continuation": ..., "responses": {<key>: <response>}}`, which continues the call; a run lists
  `mcp.<server>` in `config.tools` like any tool. `reins_core::script::ScriptContext::mcp_call` and the bindings'
  script controllers do this loop. A continuation is single-use, bound to its run, kept for `mcp.continuation_ms`
  and at most `mcp.continuations` of them. Roots are answered inside the call when `roots` is set (off by
  default, since it discloses a local path); a server that sends a kind of request the settings did not declare
  fails the call with `data.reason` `undeclared_input`. A `sampling` request whose messages hold images (revision
  1.4) becomes a `model` action whose request carries `image` blocks: the role's provider must declare the chat
  feature `image`, otherwise that model call fails with `validation_failed`, `data.reason`
  `unsupported_feature`, `data.feature` `image`.
* **Output schemas** (revision 1.4). A tool whose server declares an `outputSchema` lists it in `run_info`: the
  tool's `output_schema` is the wrapper `{"content", "more_content", "structured", "structured_artifact"}`
  (`content` required, nothing else allowed) with the server's schema under `$defs.mcp_output`, its root `$id`
  dropped, which `structured` refers to by `#/$defs/mcp_output` (`reins-mcp` rewrites the schema's own JSON Pointer
  references to point there). A tool whose server declares none has no `output_schema`.

## Child runs (section 10.11)

The runtime offers the capability `children` (revision 1.4) to hosts in `hello`, and to process and remote
workers, unless `children.enabled` is false. A controller that negotiated it may `spawn` child runs and `join`
them; the engine runs them in this process with the bounds of `children.*` (`reins_core::engine::ChildSettings`).
Children work the same way over the pipe and over HTTP.

* **IDs.** A child's run ID is `<parent>/<revision>/<key>`: the `spawn`'s effect ID and the key the controller gave
  it. A host reads a child like any run (`events`, `result`, `cancel`); a child that is not final when its parent
  ends is cancelled with it.
* **Workers.** A child's configuration names its own workers: process workers are started for the child (each
  child counts against `children.engine_active`), remote workers are leased to as for any run.
* **Marks.** A child inherits from its parent, in the commit that creates it: the origin mark `x-origin` (so a
  child of a run started over HTTP is served nothing the pipe host serves, like its parent), the owner mark
  `x-owner` (a principal with `"runs": "own"` reaches the children of its runs), and the announcement mark
  `x-remote-worker/<w>` of each remote worker the child's configuration names. Lease marks (`x-lease/*`) are never
  inherited. When the engine activates a child (admission) or a pipe operation reaches a stored run, the run's own
  `x-origin` decides whether the pipe host serves it.
* **Retention.** A child is never reclaimed alone: the sweeper skips runs that have a parent, and reclaims a root
  once it and every descendant are final and old enough (`reins_core::store::eligible`): it releases the
  workspaces of the root and of every descendant, then deletes the descendants children first
  (`reins_core::store::descendants`), then the root. A sweep interrupted in a tree is finished by the next. A child
  whose parent no longer exists is a root.

## Isolation claims (section 10.12)

The runtime contains what it starts itself: built-in tools run at the levels of `reins_tools::Executor`, process
workers at the level they were started at (`process`, or `sandbox` after the restart above). A tool the host or a
remote worker serves runs in a process the runtime does not control, so its `isolation` is the peer's claim. With
`isolation.peer_claims` (or `--isolation-claims`) `accept`, the default, the claim stands, as in revision 1.3. With
`refuse`, such a tool that declares `process` or `sandbox` is disabled: a call fails with `isolation_unavailable`,
`data.reason` `not_contained`, `data.tool` and `data.isolation`, and the controller may go on with other tools. A
tool that declares `none` is not affected.

## Limits

`workers.limits` (workers and MCP servers started with a `command`) and `tools.limits` (the commands of the
built-in tools) are applied by the resident launcher before it starts the program: `memory_mb` (address space),
`cpu_seconds` (CPU time over the life of the process; a worker that uses it up is ended by the kernel and
restarted within `workers.max_restarts`), `open_files` and `file_size_mb`. An absent member leaves the limit the
runtime has. A member the platform cannot enforce is refused when the settings are loaded, naming it
(`tools.limits.memory_mb: macOS cannot enforce this limit; remove it from the settings`): `memory_mb` on macOS,
every member on Windows. Limits without a launcher are refused at setup.

## Platforms

The tests run on Linux, Windows and macOS (`.github/workflows/ci.yml`). What differs:

* **Windows supervision** (`reins_runtime::supervision_plan`, `Os`, `Supervision`). The binary puts itself in a
  kill-on-close job object when it starts (`RuntimeOptions::with_kill_on_exit_job(true)`,
  `reins_sys::job::contain_current_process`, safe code over `win32job`), so every launcher, worker and server dies
  with it however it ends; each launcher holds a job for the tree it starts (`ResidentJob`). If the runtime cannot
  join a job (an outer job forbids it), it writes one line to standard error and goes on: workers then end when
  their input closes (`StdinOnly`). An embedder without a launcher gets a kill-on-close job per process, assigned
  right after it started (`ChildJob`). On Unix the launcher's parent watch does the same (`ProcessGroup`);
  without a launcher only the end of input stops a worker (`StdinOnly`).
* **Signals on Windows.** Ctrl-C, Ctrl-Break, closing the console window, log-off and shutdown stop the runtime
  as SIGTERM and SIGINT do on Unix.
* **Not on Windows.** `workers.limits` and `tools.limits` are refused at load: a job object could enforce some of
  them, but that is not built (point 5 of section 10.2 of the build plan is not done). The sandbox is Linux only.

## Where names come from

A run's controller, tools, model providers and policies are resolved per run (`reins_core::Extensions`):

* controller kind `builtin`: `one-pass` and `repair` (the reference controllers), `coding.repair` and
  `coding.review` (from `reins-coding`, built with the specifications of exactly the run's tools);
* kind `host`: the host's `provides.controllers`; kind `worker`: the named worker's;
* tools and model providers: the host's `provides`, the run's workers', and the built-ins; tools also from the
  MCP servers of the settings (`mcp.<server>.<tool>`);
* policies of kind `host`: the host's `provides.policies`; of kind `worker` (revision 1.4): the named worker's
  `provides.policies`, a process worker's or a remote worker's.

A name the run refers to that two of these sources provide refuses `start` with `validation_failed`, stage
`config`, `data.path` at the reference (`/config/tools/<i>`, `/config/models/<role>/provider`,
`/config/models/<role>/fallback/<i>/provider`): a run never depends on an order of precedence. A controller name nobody
provides is `validation_failed` at stage `config`, as the engine reports it.

## Built-ins

| What | Registered |
|---|---|
| Store | `memory` (`reins_core::store::MemoryStore`) or `sqlite:<path>` (`reins_sqlite::SqliteStore`). Embedders can pass their own (`RuntimeOptions::with_store`). |
| Workspaces | `reins_tools::DirWorkspaces` over `<state_dir>/workspaces`: kinds `local` and `disposable`; other kinds go to `reins_core::workspace::MemoryWorkspaces` (`x_memory`). |
| Tools | The `reins_tools::Toolbox`: `workspace.read`, `workspace.list`, `workspace.search`, `workspace.diff`, `workspace.write`, `workspace.apply_patch`, `workspace.fork`, `git.status`, `git.diff`, `git.log`, `git.show`, `check` (configured by `tools.checks`), `check.list`, and `exec.run` when `tools.exec` lists commands. Full logs and diffs are stored as artifacts in the run's store. |
| Models | `reins_models::Router::builtin()`: `anthropic` and `openai` (which needs a `base_url` in its binding, so the allowlist must list it), plus the providers of `models.replay`. Credentials are read by the adapters from the runtime's environment (see the [reins-models README](../adapters/models/README.md)). |
| Controllers | `one-pass`, `repair`, `coding.repair`, `coding.review`. |
| Context builders | The engine's `default`, and `coding.repo` (`reins_coding::RepoContext`; the constant `reins_runtime::builtins::REPO_CONTEXT`). |
| Isolation | The levels `reins_tools::Executor::available()` finds on this machine: `none`, `process`, and `sandbox` on Linux when the resident launcher is set and its sandbox works here (`--sandbox-exec`, `reins_tools::sandbox`). Commands of the built-in tools run through the launcher with `tools.limits`. |

## Model endpoint allowlist

The built-in live adapters send the runtime's credential to their endpoint, and a run configuration arrives over the
wire. A binding of `anthropic` or `openai` — primary or any fallback — whose `options` set `base_url` (the only
endpoint-changing option of both adapters) is therefore refused unless `models.allow_endpoints` lists that URL:

```json
{"code": "denied", "message": "the run configuration sets a model endpoint this runtime does not allow; ...",
 "data": {"source": "settings", "path": "/models/coder/options/base_url", "reason": "endpoint_not_allowed"}}
```

`start` fails and no run is created. The URL is not repeated in the error. Every refusal of a run configuration
by these settings has `data.source` `settings` (protocol section 4.3, revision 1.4), so that a host can tell it
from a policy's denial. The default endpoint (Anthropic's, or
`ANTHROPIC_BASE_URL` in the runtime's own environment) is chosen by whoever starts the runtime and is always
allowed; `openai` has no default endpoint, so every `openai` binding needs a listed `base_url`. Providers the host
or a worker serves are not checked: they use their own credentials, not the runtime's. The code is `denied`
because the closed error registry has no `permission_denied` (see
[docs/missing-primitives.md](../docs/missing-primitives.md)).

`api_key_env` names the variable of the runtime's environment whose value the adapter sends as its credential. A
configuration that could name any variable, or send a variable to any allowed endpoint, could have the runtime
send a secret of its environment (a cloud key, a repository token, the other provider's key) to a server it was
not meant for. Each credential is therefore tied to where it may go:

| Binding | May send |
|---|---|
| No `base_url` (the provider's own endpoint) | `anthropic`: `ANTHROPIC_API_KEY`, or `ANTHROPIC_AUTH_TOKEN` when it names none, or a variable of `models.allow_key_env`. `openai`: no endpoint without `base_url`; it may name `OPENAI_API_KEY` or a variable of `models.allow_key_env`. The other provider's variable is refused. |
| `base_url` of an entry of `models.allow_endpoints` | Only the variables of the entry's `key_env`; `api_key_env` must name one of them. An `anthropic` binding that names none would send `ANTHROPIC_API_KEY` or `ANTHROPIC_AUTH_TOKEN`, so it is allowed only when the entry lists both. An `openai` binding that names none sends no credential. A bare URL entry (`--allow-endpoint`) receives no credential at all. |

Anything else is refused the same way, `denied` with `data.reason` `key_env_not_allowed` and `data.path`
`/config/models/<role>/options/api_key_env` (or `.../base_url` when the binding names no variable and would send the
adapter's default one). `prices` is not checked: it changes reported costs, not where anything is sent.

## The HTTP endpoint (section 11)

With `http` set the process serves the HTTP binding, alone (the default) or next to the pipe (`--stdio`,
`http.stdio`). One engine, one store and one set of workers serve both: a run started over HTTP can be read,
resolved or cancelled on the pipe and the other way round, and every operation goes through the same code as on
the pipe (`src/ops.rs`), so they answer alike. HTTP/1.1 only; requests on one connection are answered in order.
What the pipe host serves (its controllers, tools, models and policies) is offered only to runs the pipe host
starts or recovers (section 11.4): a run that an HTTP operation starts or recovers never uses it, and a run
started over HTTP carries the artifact `x-origin` (`{"origin":"http"}`) so that no later recovery, the pipe
host's included, serves it either. A tool or model only the pipe host provides is then unknown to the run
(`validation_failed`, stage `config`, at `start`), and a name that the pipe host and a worker both provide is the
worker's. The mark is part of the commit that creates the run (`Engine::start_marked`, revision 1.4), with
`x-owner` (`{"principal": <name>}`, the principal that started it) and the announcement of each remote worker it
names: no run exists without them.

* **Routes** are those of section 11.4: `POST /v1/runs` (`start`), `GET /v1/runs/{run}/events` (`events`, or
  `subscribe` with `Accept: text/event-stream`), `POST .../signal`, `.../requests/{request}/resolve`,
  `.../cancel`, `.../resume`, `GET .../result`, `GET .../artifacts/{ref}`, and the remote-worker routes under
  `/v1/workers/{worker}/` ([Remote workers](#remote-workers-section-116)). `unsubscribe` has no route: closing the
  stream ends it. A path segment is percent-decoded exactly once (`a%252Fb` is the run `a%2Fb`); a query takes only
  the operation's names, once each, as integers without sign or leading zeros up to 2^53 − 1 (the remote-worker
  steps take none).
* **Order of examination** (section 11.3), first failure wins: request target over 8 KiB (414) and header section
  over 32 KiB (431), both plain-text answers of the HTTP layer; authentication (401, before anything else is
  looked at, the body included); another version (`/v2/...`, `unsupported_version`); the route (`unsupported_op`
  with `data.op` `"METHOD path"`, also for `HEAD`, and for `OPTIONS` unless CORS is configured); the permission
  (401 `not_permitted`); for `delta`, `renew` and `reply` the lease; the body (over 16 MiB, declared or read:
  `too_large` with `data.limit`; up to 2 s of the rest is read and dropped, so that the client gets the answer,
  and the connection is closed; a `Content-Encoding`
  other than `identity` or a type other than `application/json` (a `charset` other than UTF-8 included):
  `content_type`; not one JSON object: `not_json`; a body on a `GET`: `invalid_message`); the params, validated
  as on the pipe with `data.path` relative to the params (`/run`, `/after`, `/config/version`); the operation.
* **Answers.** Every response carries `Cache-Control: no-store`; protocol answers are JSON (`{"error": ...}` for
  errors) with the status of the table of section 11.3, and 204 only for a `lease` without work. Errors are
  exactly the pipe's, with two additions of section 11: `start` refuses a host controller or a host policy
  (`validation_failed` at `/config/controller/kind` or `/config/policy/kind`: there is no host connection to serve
  them) and, unless the principal has `process_workers`, process workers (`denied`). No body is larger than
  16 MiB (section 11.7): an answer that would be is `internal`, "the reply cannot be written", as on the pipe;
  with `results.result_bytes` no `result` or `events` page is. A body nested
  deeper than 128 levels is `invalid_message` at step 7 with `data.path`, as on the pipe, not `not_json`.
* **Authentication.** `Authorization: Bearer <token>`, the scheme in any case, exactly one space, one header.
  Configured tokens are kept as SHA-256 digests; a presented token is hashed and compared with every digest in
  time that does not depend on either, examining all of them whatever the outcome. A token in the query, a cookie
  or the body is no credential. Failures are 401 with `data.reason` `token_missing`, `token_invalid`,
  `not_permitted` or `identity_not_allowed` and `WWW-Authenticate: Bearer realm="reins"` (with `error=` as
  section 11.2 lists). No answer, log line, event or stored record repeats a token or the header.
* **Runs of a principal** (revision 1.4). A principal with `"runs": "own"` names only the runs whose `x-owner`
  mark names it: on every route that names any other run (`events`, `subscribe`, `signal`, `resolve`, `cancel`,
  `resume`, `result`, `artifact`) the answer is the one for an unknown run, byte for byte. A run started on the pipe,
  or before revision 1.4, has no owner mark and so belongs to no such principal; the pipe host and principals with
  `"runs": "all"` reach every run. A `start` with the ID of a run it cannot name still fails with `conflict`
  `run_exists`, and changes nothing.
* **`resolve` records the principal.** A response without `identity` is recorded with the principal's name, one
  with the principal's own name as it is; one that names someone else is refused with `identity_not_allowed`
  unless the principal has `act_for_others`, and is then logged with the principal next to it.
* **Long polls.** `events`, `result` and `lease` with `wait_ms` wait up to `http.max_wait_ms`; the shutdown
  ends them at once with what there is. A principal with `waits_per_principal` waits open is answered at once as if
  `wait_ms` were 0, with `Retry-After: 1`. An `events` page is cut to stay under 16 MiB.
* **Event streams.** `subscribe` sends `retry: 1000`, then one message per event: `id:` the event's `seq` (durable
  events only), `event:` its type, `data:` the event; `: keep-alive` after `heartbeat_ms` of silence; the stream
  ends after the run's final event. `Last-Event-ID` overrides `after`; `limit` or `wait_ms` with a stream are
  `invalid_message` at `/limit` or `/wait_ms`. Each stream has a queue of `stream_queue` messages: an ephemeral
  event or a heartbeat that finds it full is dropped, a durable one waits up to `stream_stall_ms`, and a reader
  still that slow is disconnected (logged) and resumes with `Last-Event-ID` without losing an event. A principal
  with `streams_per_principal` streams open gets a 200 stream holding only `retry: 5000`, with `Retry-After: 5`.
* **Limits** are the `http.limits` settings above; the HTTP layer adds at most 256 headers, a 64 KiB read
  buffer, and closes a connection whose head or body is not read in time (`header_read_ms` also bounds an idle
  keep-alive connection), or whose client takes none of an answer for `write_stall_ms` (a client that sends
  requests but never reads, or a stream reader that stopped: neither keeps a connection).
* **Shutdown** (SIGTERM, SIGINT, the end of the pipe in mixed mode, the future of `serve_http_until`): the
  listener closes, waiting `lease`s, long polls and event streams end at once, connections get 5 s to finish
  their answers and are then closed, and the engine shuts down as on the pipe. A host operation runs to its end
  although its client left, and so does the leasing of a request to a worker that left; at a shutdown they get what
  is left of the same 5 s and are then aborted. The address file is removed.
* **Recovery.** With `recover`, an HTTP-only process recovers the store's non-final runs at start; in mixed mode
  after the pipe host's `hello`, as before. A run whose controller or policy the pipe host served cannot be
  recovered over HTTP (`internal`, as section 10.3 says for a missing provider), and its host tools and models
  are missing for it there.

**Threat model.** The endpoint is plain HTTP on loopback: TLS, other machines and any network exposure are a
reverse proxy's job (on the same machine, forwarding to the loopback address); the runtime refuses to listen
anywhere else rather than offer an unencrypted bearer-token endpoint. Whoever holds a host token has the
authority of a pipe host over every run in the store, unless its `runs` is `"own"` (then over the runs it started
over HTTP only), and over starting process workers only if `process_workers` says so. `runs` and `remote_workers`
separate what principals see and start; they do not separate what runs can do on the machine (the built-in tools
below run as the runtime's user for every principal), so tenants that must not reach each other's files still get
a runtime and a store each. That exception is no
sandbox: without it a host token still runs programs on this machine through the built-in tools, as a pipe host
does: `check` (by default the test command found from a workspace's marker files, such as the `test` script of a
`package.json` the run itself may write) and `exec.run` when `tools.exec` lists commands, under the isolation
`tools.checks` sets. Whoever holds a worker token
receives every request of every run that names its worker: task input, controller state, tool arguments, and
workspace paths of this machine. Tokens live in files or variables the operator controls, are read once at start,
and are compared and kept only as digests; to revoke one, change the file or variable and restart. CORS is off
unless origins are listed; listing one lets pages of that origin use a token they hold, never a cookie. Every
table the endpoint keeps (connections, requests, waits, streams, stream queues, leases, queues of worker
requests, ended leases) is bounded, so a client with a valid token can make the endpoint answer `Retry-After` or
204, not grow without limit; a client without one is refused before its body is read. Not defended against:
a principal that floods with valid requests up to the limits (there is no rate limit, as section 11.7 has no
code for one), and anything with the runtime's user's access to the machine.

**Why hyper.** The binding needs HTTP/1.1 with keep-alive, chunked request and response bodies, streamed
responses with back-pressure (event streams), and timeouts for slow heads and bodies. `hyper` (with
`hyper-util` for the Tokio glue, and `http`, `http-body`, `bytes`, which it is built on) is the HTTP
implementation most of the Rust ecosystem runs on, has no TLS or other optional dependency in the features used
(`http1`, `server`), and is maintained by the Tokio project the runtime already depends on; writing an HTTP/1.1
parser here would be more code to get right than everything else in the endpoint. Routing, authentication,
limits and the event-stream format are written here (`src/http/`), with no framework, so that the order of
section 11.3 is the code's order. `getrandom` makes lease IDs; `sha2` (already in the workspace) the token
digests.

## Remote workers (section 11.6)

A remote worker is a program anywhere that reaches the endpoint with a token whose principal lists its worker
name. A run configuration names it with `{"kind": "remote"}` in `config.workers`: its controller, tools and models
are then served by whatever announced that name. The runtime starts no process for it and gives it nothing of
its environment: it holds only what the requests carry.

* **Announce.** `POST /v1/workers/{worker}/hello` with a `WorkerAnnouncement` makes the announcement in effect for
  the name until the next one or the end of the process. The answer is the runtime's version and the capabilities
  it supports for workers, `deadline`, `run_info` and the worker capabilities `durable_leases`, `policies`,
  `provide` and `artifacts` (listed last) among them; the set a run of the worker uses is the base set plus what both name, or,
  for a controller that declares `capabilities` in an announcement that lists `provide` (revision 1.4), base ∪
  (declared ∩ what the runtime supports). An announcement that declares a member `provide` permits without
  listing `provide` is `invalid_message` at that member. Announcing again is how a remote worker changes what it
  serves (G2 over HTTP): a tool it adds can be named by later runs, a tool it withdraws refuses later starts and
  fails a call of a run that resolved it with `unsupported_capability`, `data.capability` `tool:<name>`,
  without leasing it. An announcement that lists `provide` and leaves out a controller's `capabilities`, a
  model's `features`, `context_builders` or `observers` keeps them from the announcement it replaces when that
  one listed `provide` too, as for policies below. A name listed
  twice in one list of `provides` is `invalid_message` at the second one.
* **Policies served by remote workers** (revision 1.4). An announcement may list `provides.policies` only when its
  `capabilities` list `policies` (else `invalid_message` at `/provides/policies`). A worker that serves a policy
  therefore announces twice: first with `policies` in `capabilities` and without `provides.policies`, then, when
  the answer lists `policies`, again with the same members and `provides.policies`; the second replaces the first.
  An announcement that lists `policies` in `capabilities` but leaves out `provides.policies` keeps the policies of
  the announcement it replaces, when that one listed `policies` too (rule K of section 11.6): the first
  announcement of a restarting instance does not withdraw them from the other instances of its name. A list
  replaces them (an empty list withdraws them all), and so does an announcement without `policies`. A request
  is leased only under an announcement in effect that can serve it, and a later announcement does not change how
  its reply is checked. A policy of kind `worker` naming a remote worker is queried by leasing an `invoke` of
  `policy:<name>` whose `args` are the `PolicyQuery` and whose `id` is `<effect>/policy`; it is sent again after
  an expired lease (a query has no effect of its own), and the run's `deadlines.decide_ms` bounds it. A query the worker does not
  answer in time, an error reply, or an announcement in effect that no longer lists the policy denies.
* **Start.** A remote entry needs the host capability `remote_workers`: always there over HTTP, negotiated on the
  pipe only when this process serves HTTP too (otherwise `start` fails with `unsupported_capability`). At `start`
  the announcement must be in effect (else `validation_failed` at `/config/workers/<name>`); it is stored with
  the run (`x-remote-worker/<name>`, in the commit that creates the run, revision 1.4), so that a process that
  recovers the run can build it before the worker announced there. A policy of kind `worker` needs the worker to
  provide it (`validation_failed` at `/config/policy/name` otherwise).
* **Lease.** `POST /v1/workers/{worker}/lease` with `{"wait_ms": n}` takes the oldest request queued for the
  name (decides, tool calls and model calls of every run, first in, first out; a request whose lease expired goes
  back to the front with its `id`), or waits; 204 when there is none (with `Retry-After: 1` when the principal's
  waits or leases are all taken; a `Lease` never carries it). `wait_ms` goes in the body: no remote-worker step
  takes a query parameter (any one is `invalid_message` at `/<name>`). A request the announcement in effect cannot
  serve (a tool it no longer provides, a capability the run uses that it did not announce, or that the set the
  announcement declares for the run's controller lacks) fails its call with `unsupported_capability` instead of
  being leased. The `Lease` holds the complete `decide` or `invoke` message,
  its `deadline_ms` (an `invoke`'s always, a `decide`'s when the run negotiated `deadline`) being what is left of
  it when the lease is granted; a request whose `Lease` would be larger than 16 MiB fails
  with `internal` when it is made and is never queued, as a request too large for a line fails on a pipe. Before the `Lease` of a call to a tool that is not
  idempotent is sent, a mark is stored with the run at `x-lease/<call>`, so that the call's fate is known after a
  crash: `{"worker", "principal", "lease_sha256", "durable"}`, the SHA-256 of the lease ID (never the ID itself) and
  whether the announcement listed `durable_leases`. Lease IDs
  are `lease_` and 36 hex digits of the operating system's random numbers. A decide's `id` is `<run>/<revision>`;
  an invoke's `id` is the bare call ID (`call_<n>`, the `call` of the run's events), as on a worker pipe. Call
  IDs are unique within a run only, so two runs' leases can carry the same `id`: the lease, not the `id`,
  tells them apart, and a worker that keeps state per request keys it by `run` and `id` (section 7.3). A
  request leased again keeps its `id`.
* **delta, renew, reply** are examined in the order of section 11.6: the lease (unknown for the name: 410
  `unknown`; answered or expired: 410 `answered` or `expired`; closed: 409 `cancelled` or 504
  `deadline_exceeded`, with `data.lease`), then the body (a JSON object with a string `id`; one with `op` is a
  request, refused as on a pipe with `unsupported_op`, `unsupported_version` or `invalid_message` at `/op`,
  without effect), then the request (an
  `id` of another request: `mismatched_reply`, and a `delta` for a `decide`: `invalid_message`, both without
  effect), then the message, exactly as on a pipe: a reply that fails (an action the run may not take, a value of
  the wrong form) fails the request as there, answers the lease, and is returned with its status. A `delta`
  becomes a `tool.progress` or `model.delta` event and does not renew the lease; `renew` (no body or `{}`) does,
  but never extends the request's deadline. An ended lease is remembered until `http.lease_ms` after it would have
  expired (and at most `4 × leases_total` of them); later it is `unknown`.
* **Expiry.** A lease that is not renewed in time expires: a decide, a model call or a call of an idempotent tool
  goes back to the front of its queue with its `id`, its deadline running on; a call of a tool that is not
  idempotent fails with `unknown_outcome`. A reply after that is late and changes nothing.
* **Cancellation and deadlines.** A cancelled run's queued requests leave their queue and its leased ones are
  closed; the worker learns it from the answer to its next `renew`, `delta` or `reply` (`cancelled`, or
  `deadline_exceeded` when the request's deadline passed). Which of the two a closed lease reports is why the
  engine stopped waiting: its deadline (`deadline_exceeded`) or anything else, a cancellation or the end of the
  run (`cancelled`).
* **Restarts.** Announcements and queues live in the process; `lease` answers `conflict`, `data.reason`
  `hello_required`, until the worker announces again. Recovered runs follow section 10.3: a decide is queued again
  with its `id`; a model call or a call of an idempotent tool runs again with a new call ID; a call of a tool that
  is not idempotent whose `Lease` was sent (its mark is stored) reconciles as `unknown`, one that was only queued
  is queued again. Every earlier lease is `unknown` (410), except durable ones.
* **Durable leases** (revision 1.4). When the announcement under which a call of a tool that is not idempotent
  was leased listed `durable_leases`, the runtime restores the lease when it starts again on the same store,
  before its endpoint serves: for each run that is not final and is executing that call. `renew`, `delta` and
  `reply` with the old lease ID are then answered as before, for the same worker name and principal only (anyone
  else gets 410 `unknown`): `renew` answers `{"expires_in_ms": ...}`, `http.lease_ms` or less, a `delta` is
  examined and dropped, a `reply` is examined and kept. The lease expires `http.lease_ms` after the restart unless
  renewed, and renewals never keep it past the run's tool deadline (`deadlines.tool_ms`) and one `http.lease_ms`
  after the restart. A step on the lease of a run that ended (cancelled after the restart, say) answers 409
  `cancelled`, as before a restart, and gives its place back. When the run is recovered (`--recover`, `resume` or
  any host operation that recovers it), its reconciliation waits for the lease, within the run's tool deadline: a
  reply with a value is `effect.reconciled` with outcome `applied` and `tool.completed` with that value; an error
  reply, a reply that fails its checks, and expiry are `unknown`, then `tool.failed` with `unknown_outcome`. When
  the reconciliation stops waiting, the lease closes with its reason: 504 `deadline_exceeded` (with
  `data.deadline_ms`) at the deadline, 409 `cancelled` otherwise. A reply that arrives before the run is recovered
  is kept for it as long as the run is not final; an ended lease nothing waits for is forgotten `http.lease_ms`
  after the time it would have expired (then 410 `unknown`). A lease is restored only while fewer than
  `http.limits.leases_total` are held; one beyond that reconciles as `unknown`. A mark written before revision 1.4
  (without `durable`) also reconciles as `unknown`.
* **Context builders, observers and model features** (section 7.9, revision 1.4). An announcement that lists
  `provide` may list `context_builders` and `observers` and declare `features` for its models; they are leased as
  `invoke`s of `context:<name>` and `observer:<name>`, like those of a process worker. A builder request whose
  lease expired is leased again; an observer batch is not (its events count in the next batch's `dropped`), so a
  lost batch is never delivered twice.
* **Artifacts** (sections 7.10 and 11.6, revision 1.4). An announcement that lists the worker capability
  `artifacts` may, while it holds a lease, read with `GET /v1/workers/{worker}/leases/{lease}/artifacts/{ref}`
  (query parameters `run`, `offset`, `limit`; the answer is an `ArtifactResult`) and store with `POST
  /v1/workers/{worker}/leases/{lease}/artifacts` (body `{"kind", "content", "encoding"?, "media_type"?}`, the
  answer an `ArtifactRef`), with the same scope and bounds as a process worker: a leased `decide` reads, a leased
  tool call reads and puts. The lease is examined first, as for `renew` (410 `unknown`, `answered`, `expired`).
  Errors: 400 `unsupported_capability` (`data.capability` `artifacts`) when the announcement under which the
  request was leased did not list it; 409 `conflict`, `data.reason` `not_in_flight`, `data.lease`, for a leased
  request that allows no such step (a put on a `decide`, any step on a model call, policy query, builder or
  observer) or whose call ended; 404 `not_found` with `data.ref` for a reference out of scope; 422
  `validation_failed`, `data.reason` `too_large` or `too_many`, `data.bound` the `artifacts.*` setting; 400
  `invalid_message` for a body that is not an `ArtifactPut` (a `kind` that is not `json`, `text`, `log` or `binary` at
  `/kind`). A put is stored durably before it is answered (`tests/lease_restart.rs` crashes at that write).
* **Mixing.** One run may use process workers and remote workers together; in mixed mode the pipe host can start
  such runs too (`tests/remote_workers.rs` runs a remote controller with a tool of a Python process worker). An
  HTTP principal's runs never reach what the pipe host serves (`tests/mixed_mode.rs`).

## Lifecycle and recovery

* **Shutdown** happens at the end of input, on SIGTERM or SIGINT (the binary installs the handlers before it
  starts serving), after a connection fault, when writing to the host fails, or when the future given to `serve_until`
  completes. In that order the runtime: stops reading; aborts the connection's operations and subscriptions;
  shuts the engine down (`Engine::shutdown`: run tasks stop, leases are released, extensions are closed); stops
  every worker that is left; ends the requests still in flight to the host (they are told to stop with `cancel`);
  writes what is still queued (for at most 5 s); removes the temporary state directory. Runs stay in the store as
  they were. With `http`, the endpoint stops first (see [The HTTP endpoint](#the-http-endpoint-section-11)); in
  HTTP-only mode the end of input does not apply, and the pipe is not read. When `serve` has returned, no operation,
  lease, recovery or sweep is at work any more; the tasks of the runs that were active are aborted and may hold the
  store for a moment longer. A program that drops the future of `serve` instead ends the same things, but nothing
  waits for them, and the leases of active runs lapse on their own.
* **Recovery on a new connection** (the `recover` setting, `resume`, or another operation that recovers a run
  that is not active here, such as `resolve`) is served by the *new* connection: a run whose controller is the host's is recovered only when
  this host provides the same controller name and negotiated every capability the run uses (the run keeps its
  capability set, section 3.3); otherwise recovery fails with `internal` and the run stays as it was. Worker
  controllers are recovered with freshly started workers. A tool, model provider or policy that the new host no
  longer provides is missing for the run, as the engine documents. Workspaces are reopened from the state
  directory, which must therefore be the same (and durable) for every process that recovers a run. With `recover`,
  a host that negotiated `provide` is given the chance to send the one that belongs to its `hello` (the capabilities
  its controllers declare, the features of its models, its context builders and observers): the recovery begins with
  the host's first request, or after 2 s when it asks for nothing. What it provides later than that comes too late
  for these runs, except that one that was not recovered can be resumed. The objects of the state directory, its
  manifests and metadata are flushed to disk with their directories; the copy of a disposable workspace is not
  flushed file by file, so after a power cut it can differ from its base revision ([reins-tools](../adapters/tools)).
* **Takeover** (section 10.3, revision 1.4). A run whose lease another process holds is skipped by the startup
  recovery. On SQLite, each process holds a lock on a file of its own next to the store (`<store>.owners/`), which
  the operating system releases when the process ends, however it ends: a run whose owner has ended is taken over
  at once, without waiting for its lease. Where the owner's state cannot be known (another store, or the owner
  locks gone), the lease is honoured until it expires: with `recover`, the runtime notes each run held elsewhere at
  startup, waits until its lease lapses (plus the engine's watch interval), reads the run again and recovers it,
  unless the owner renewed its lease meanwhile. When another process has the run by then, its lease is waited for
  in the same way: that process may give the run up again because it lacks something. A run that fails for a
  passing reason (a retryable error: its workspace is locked by a process that hangs, say, or the store does not
  answer), or whose owner gave it up while the startup recovery was at work (the old runtime of a rolling restart),
  is tried again with growing pauses, for ten minutes, and so is the listing of the runs. At most eight runs are
  recovered at a time, so that leases that lapse together do not start every worker at once. A run that fails for
  good stays in the store as it is, and the log says why. The work is bounded by the runs active at startup, in one
  task that ends with the process.
* **Run directories.** The directory of a run's workspace copies (`<state_dir>/workspaces/runs/<run>`, made before
  its workers start where the sandbox works, so that a sandboxed worker can write there) does not outlive a start
  that failed or was given up: when opening the run ends after it was made (a worker whose `hello` fails or changes
  in the sandbox, an MCP server that does not start, a host that is gone), it is removed if it is still empty, and so
  is an empty one when the run is no longer active here. A directory another activation of the same run is still
  opening or using is left alone. Another process that shares the state directory cannot know that: when it starts
  the same run and fails, it removes the directory. A sandboxed worker that was started before is then started
  again, so that it sees the new one; this is not counted as a restart. Each start of a sandboxed worker makes the
  directory again when it is gone. A runtime that is told to stop while a `start` copies a workspace does not wait
  for the copy, and can leave what was copied so far ([reins-tools](../adapters/tools#limits)).
* **`retry_after_ms`.** `conflict` `run_owned` (an operation on a run another process holds) carries
  `data.retry_after_ms`: the milliseconds until that lease expires, 0 when it already has (section 8.9).
* **Retention** (section 10.3, revision 1.4). With `retention.workspaces_after_ms` or `retention.runs_after_ms`
  set, a sweeper runs every `retention.sweep_interval_ms`: it releases the workspaces of final runs that ended
  long enough ago (`WorkspaceProvider::release_run`), removes the runs due for removal after releasing their
  workspaces (`Store::delete_run`), collects the workspace objects nothing uses any more
  (`DirWorkspaces::collect_garbage_if_pending`, off the async threads: at the first sweep, after a sweep that
  released workspaces, and after a collection that found a partition busy; a sweep that released nothing reads
  no marker), and, when it removed runs, gives up to
  `retention.reclaim_pages` free pages of the store file back (`Store::reclaim`). Each pass handles at most
  `retention.sweep_batch` runs and goes on where it stopped the next time; a sweep interrupted between releasing a
  run's workspaces and removing the run is finished by the next. Child runs go with their root
  ([Child runs](#child-runs-section-1011)): a run with a parent is skipped, and a root is reclaimed with every
  descendant, workspaces first, then the descendants children first, then the root. A run the store does not let go of (a hook of
  the store says it is still needed, `reins_core::store::eligible`) is skipped. The log has a line only for a
  sweep that changed something: a run whose workspaces an earlier sweep released is asked again (the pass
  starts over from the first run), but is not counted again.

## Public API

| Item | What it is |
|---|---|
| `serve(reader, writer, RuntimeOptions) -> Result<(), RuntimeError>` | Serve one host connection until the end of input, then shut down cleanly. `reader: AsyncRead`, `writer: AsyncWrite`, both `Unpin + Send + 'static`. |
| `serve_until(reader, writer, RuntimeOptions, shutdown)` | The same, also stopping when `shutdown` (a `Future<Output = ()>`) completes. With `http` in the settings it serves the HTTP endpoint next to the pipe. |
| `serve_http_until(RuntimeOptions, shutdown)` | Serve the HTTP endpoint alone (`http` must be set) until `shutdown` completes; with `recover`, recover the store's runs at start. |
| `RuntimeOptions { settings, store, worker_launcher, kill_on_exit_job, http_listener, clock }`, `RuntimeOptions::new(settings)`, `.with_store(Arc<dyn Store>)`, `.with_worker_launcher(path)`, `.with_kill_on_exit_job(bool)`, `.with_http_listener(std::net::TcpListener)`, `.with_clock(Arc<dyn Clock>)` | What `serve` needs; `clock` is the clock of the engine, the startup recovery and the retention sweeper (the system clock by default; tests use a `ManualClock`); `store` replaces the store the settings name (to embed the runtime, or to serve several connections over one store); `worker_launcher` is the resident launcher every worker, MCP server and built-in tool command is started through: a program that calls `reins_tools::launch::dispatch()` first in `main` (the binary sets itself; `None`, the default, starts them directly, refuses limits and has no `sandbox`); `kill_on_exit_job` (Windows) puts the runtime in a kill-on-close job object at start (the binary sets it; ignored elsewhere); `http_listener` (an `HttpListener`) is a socket, already bound to a loopback address, to serve the endpoint on instead of binding `http.listen` (a listener on any other address is refused with `RuntimeError::Setup`, as `http.listen` is). |
| `supervision_plan(Os, launcher: bool, job_ok: bool) -> Supervision`, `Os::{Linux, MacOs, OtherUnix, Windows}`, `Os::current()`, `Supervision::{ResidentJob, ChildJob, ProcessGroup, StdinOnly}` | What ends the processes the runtime starts when it is gone ([Platforms](#platforms)), a pure function tested on every platform. |
| `SANDBOX_MEMO` | `256`: how many worker command lines the runtime remembers as sandboxed. |
| `RuntimeError::Setup(String)` | The runtime could not be set up. |
| `Settings`, `StoreSetting`, `HttpSettings`, `settings::{ToolSettings, ModelSettings, AllowedEndpoint, ReplaySetting, WorkerSettings, LimitsSetting, ChildrenSettings, IsolationSettings, PeerClaims, McpSettings, McpServerSetting, McpHttpSettings, McpScope, PrincipalSetting, RunScope, TokenSource, CorsSettings, HttpLimits, RetentionSettings, SqliteSettings}` | The settings above. `Settings::from_json(text)`, `Settings::from_args(args) -> Invocation`, `Settings::check()`. |
| `Invocation::{Serve, Compact { path, sqlite }, Help, Version}` | What a command line asks for. |
| `settings::{USAGE, DEFAULT_HELLO_MS, DEFAULT_MAX_RESTARTS, DEFAULT_STOP_MS, DEFAULT_HTTP_LISTEN, DEFAULT_HTTP_MAX_WAIT_MS, DEFAULT_HTTP_LEASE_MS}` | The usage text and defaults. |
| `builtins::REPO_CONTEXT` | `"coding.repo"`. |

## Tests

Everything runs offline, without credentials, against in-process pipes or the built binary; every line the runtime
writes to a host, and every message the test worker receives, is validated against the embedded schemas.

| File | What it covers |
|---|---|
| `tests/host.rs` | `hello` (versions, capabilities, `children` offered unless `children.enabled` is false, `provides` checks), `hello_required`, the order of section 2.7 for malformed requests, connection faults, every host operation, unknown references, names provided twice, subscriptions and `unsubscribe`, concurrency. |
| `tests/provide.rs` | Revision 1.4 on a pipe: `run_info` sent to a controller that negotiated it (the run's tools in config order, model roles, `verify`, `grants`, controller options, and no binding options), absent without the capability, over `controllers.run_info_bytes` refused at `start` with no run created; per-controller capability sets declared in `provide` (a run of a controller that declares `signal` accepts it on a connection that did not negotiate it; recovery on a connection whose controller declares less fails); `provide` adding a controller and tool for later runs and withdrawing them, all or nothing (`invalid_message` at the item, nothing changed), without the capability and before `hello`, `host.max_tools` (the items of `hello` count), withdrawn tools, models, policies and controllers for active runs (no request sent; a reply to an in-flight `decide` accepted), a replaced tool keeping its old specification for an active run; 1025 pipelined `provide` requests applied in read order, and 100 `provide` requests racing a `start`. |
| `tests/host_served.rs` | Host-served controllers (`controller` member), host tools declaring `process` disabled under `isolation.peer_claims` `refuse` (`isolation_unavailable`, `not_contained`) and invoked under `accept`, every rejection of section 6.5, deadlines and late replies, `deadline_ms` in `decide` only with `deadline` negotiated and never more than what the budget leaves, host tools, models (`model.delta`) and policies (a query told the engine's wait, and sent `cancel` when its deadline passes or the run is cancelled), error restriction, cancellation, recovery on a new connection (missing controller, fewer capabilities, the `recover` setting). |
| `tests/served.rs` | What a host serves since revision 1.4 (sections 7.9 and 7.10): a host context builder assembling the model input (its `args`, `options`, items and a read-only workspace handle; no handle without `fs.read`; a `deadline_ms` no larger than what the run's elapsed budget leaves), a builder provided twice refusing `start`, host observers receiving redacted events and unable to change the run, a slow observer losing the oldest events and counting them in `dropped`, an observer provided after `start` seeing later runs only, a host tool putting an artifact during its call with `put_artifact` (the result names it, the bounds of `artifacts.*`), and `put_artifact` refused without the capability and for an `invoke` not in flight. |
| `tests/workers.rs` | The example controller workers in Python, TypeScript, Perl and jq (`examples/harness_demo/workers`) driving runs; a contract-breaking worker (`misbehave.py`); a tool worker (`tests/workers/tool_worker.py`) for the environment rules, start failures, `handshake: false`, restarts and resends (a resent `invoke` with its own `id` and what is left of `deadline_ms`; a resent `decide` with its `id` and less `deadline_ms`), a worker that exits in a call that is not idempotent (`effect.reconciled` `unknown`, then `tool.failed` `unknown_outcome`), values that are not UTF-8 copied into a worker, `{"from"}` refused unless allowed, `unknown_outcome`, deadlines and `cancel`, malformed output, deltas, stopping; policies served by a process worker (revision 1.4): a query answered by the worker, one it does not answer (denied), a policy it does not provide (`validation_failed` at `start`), and a pipe host without `worker_policies` (`unsupported_capability`); per-controller capability sets (revision 1.4) of a worker that lists `provide`, ignored without it, a result that declares them without `provide` failing the handshake, and declared capabilities ignored without a handshake; `artifact` and `put_artifact` requests of a worker (revision 1.4) following the call in flight (a `decide` reads, a tool call reads and puts, nothing after the reply), refused without the capability (`unsupported_capability`) and for a call that allows neither (`not_in_flight`); a worker that writes 400 `artifact` requests without reading the replies is no longer read from (at most 16 wait) and gets every reply once it reads, and is stopped with its run while stalled; a worker's context builder and observer serving its run. |
| `tests/mcp.rs` | MCP servers (the fixture `adapters/mcp/tests/fixtures/mcp_server.py`): a run using their tools, a tool without configured effects needing every grant, one process shared by every run against one per run (and stopped with the run or the runtime), servers started through the resident launcher (the server's parent is the launcher, whose parent is the runtime; both end with it), refusals at `start` (a tool the server does not offer, one it lists but cannot be used, an unknown server, a server that cannot start), a tool the host provides as well, setup errors (a missing program, an unset `{"from"}` variable); a server reached over Streamable HTTP with its bearer token (`tests/support/mcp_http.rs` runs `adapters/mcp/tests/fixtures/http_server.py`); a script controller of `reins_core::script` on the host's side whose `mcp_call` meets `input_required`, asks the host with an `input` action and continues the call through the companion tool `mcp.fx`; roots not declared unless the settings enable them (`undeclared_input`), and the companion refused for a server without elicitation or sampling; `run_info_carries_the_mcp_output_schema` (revision 1.4: a tool whose server declares an `outputSchema` lists the wrapper, which validates the call's value; one without has none); `sampling_with_an_image_needs_a_provider_with_the_image_feature` (a sampling request with an image answered through a host model that declares `image`, refused with `unsupported_feature` through one that does not). |
| `tests/mcp_adversarial.rs` | MCP servers against hostile settings and servers (also `hostile_server.py`): a tool whose effects the settings do not declare is denied with every grant and no policy, with rules for some effect classes, with every class allowed but one, with a rule for another tool, with a path rule, without a workspace, one grant short, when the run does not name it, and when the host is asked and says no; it runs only under a rule naming it (the server's records prove nothing else reached it); two servers with the same tool names and dotted names stay apart; the binary (through its launcher) gives a server the environment baseline and its `env` only, not the runtime's other variables; servers that crash in a call and then while starting again; a refused `start`, a cancelled and a failed run stop the servers they started; a runtime that stops with a call in flight, or while a server is starting, stops promptly and leaves no process behind. |
| `tests/final_reads.rs` | `events` on a completed, failed or cancelled run returns at once whatever its `wait_ms`, at, beyond and before the last event; a run that is not final still waits. |
| `tests/conformance/` | The Rust runner of `conformance/` (see its README); `mutants_are_caught` (scenarios fail against deliberately broken runtimes: an output relay that drops the end of a subscription, mangles text, forgets signals, misreports an unsupported version or a denial, loses an event of the log, forgets the `run_info` of a `decide`, or shows an observer the arguments of a tool call; the same scenarios pass through the unchanged relay); unit tests of the runner (a `hold` reply waits for its `release` or a cancellation; a lease step that fails with a transport failure is sent again after a growing pause; `{gobin}` builds every Go main package into one directory; a scenario whose workers run programs that do not exist fails, naming them as `{repo}/...` or `{gobin}/...`). For revision 1.4 the runner sends, after `hello`, the `provide` that carries what `hello` may not (controller `capabilities`, model `features`, context builders, observers), plays the `provide` step, serves `context:` and `observer:` invocations and a tool's `puts` (`put_artifact` on a pipe, the lease step `artifact_put` over HTTP), and over HTTP announces in two steps when it serves policies or what needs `provide`; `files` (every scenario and results file satisfies its schema, broken ones do not; every committed result carries the digest of the scenario file as it is now; `conformance/tools/matrix.py` is deterministic, the committed `MATRIX.md` is what it generates, an outdated matrix or a stale result exits 1 and malformed inputs exit 2, and `raw` scenarios are counted apart from the packages' results). |
| `tests/lifecycle.rs` | End of input and connection faults leave runs recoverable; workers stopped; `serve_until`; on Windows `workers_die_when_the_runtime_is_killed` (its worker runs under `python`, as Windows installs Python), the twin of the Linux test in `adversarial_process.rs`. |
| `tests/shutdown.rs` | What is left when a runtime has stopped, with a store whose calls a test holds: a host operation that hangs, its client waiting or gone, does not hold up the shutdown, one that can finish is finished, and no run is created afterwards; an operation whose client left keeps its place in `requests_in_flight`; no lease is watched or marked, no recovery, sweep or `put_artifact` of a worker goes on, also when the endpoint cannot listen or the future of `serve` is dropped; the output to a host that does not read is closed; a worker in its handshake ends with the `start` or the call that waits for it; a store that takes no lease back does not hold up the shutdown. |
| `tests/containment.rs` | Linux (skipped without user namespaces, unless `REINS_REQUIRE_SANDBOX=1` makes that a failure), with the binary as the resident launcher: a worker whose tools declare `sandbox` is started at `process`, answers `hello`, is started again in the sandbox and remembered (the next run starts it there at once; a worker without such a tool never is); it starts there from a runtime whose working directory is below the home directory; a worker whose program the sandbox hides fails with that reason and is not remembered, and a remembered worker that no longer starts in the sandbox is asked again; a worker that answers `hello` differently in the sandbox fails `start`; a sandboxed worker writes its own run's workspace copies and local root, and neither another run's copies nor the rest of the state directory, and reaches no socket under `/run` or `XDG_RUNTIME_DIR`; `workers.limits` reach workers and MCP servers (`open_files` read from `/proc/<pid>/limits`); limits without a launcher are refused at setup; a worker that fails `start` (a changed `hello`), a run whose start fails after its workers started, and one that is given up while they start, leave no run directory behind; a worker whose run directory another process removed is started again and writes the new one, and one that is started afterwards gets it all the same. |
| `tests/replay.rs` | The four recorded exchanges of `protocol/fixtures/exchanges`, replayed with a host-served controller: every `decide` request equals the recording. |
| `tests/builtins.rs` | A built-in controller with a replay provider, built-in tools in a disposable workspace of the state directory, the coding controllers; `exec.run` gets `tools.limits` through the launcher. |
| `tests/allowlist.rs` | The model endpoint allowlist; `mcp_http_token_never_appears_in_events_logs_or_results` (the binary with `--log` and three MCP servers over HTTP, tokens from a file, from a variable, and one the server refuses: no token on standard output, in events, results, errors or the log, and each server got its own). |
| `tests/adversarial_host.rs` | A host that does not read (reading pauses, bounded backlog), pipelined `artifact` and `events` (16 at a time, a long `wait_ms` takes no place), duplicate ids in flight, the bounds on requests and subscriptions, idempotent `unsubscribe`, many interleaved requests on a multi-threaded runtime, end of input inside a request, lines of exactly 16 MiB (LF and CRLF) and longer, input without a line feed, a table of lines that are not messages, strings with an unpaired surrogate escape (the request fails, the connection stays; one in the `id` is a fault), a task input nested 100 levels (accepted) and 101 and 125 (`invalid_message`, `data.reason` `too_deep`, `data.limit` 100, at the value: the floor of free-form values), messages deeper than 128 levels, up to 100 000 (the request fails at the first value too deep, the connection stays; without an `id` it is a fault), a result always fits the line limit on both transports (a `finish` at `results.result_bytes` completes, one byte more fails with `result_too_large` and the events stay readable; a `fail` action or a controller's error reply that fills a line fails with `result_too_large` and `run.failed` stays readable), `results.result_bytes` from the settings reaching the engine, and every error of section 8 where the specification puts it. |
| `tests/adversarial_served.rs` | Host-served extensions: a reply sent twice (mismatched; the tool counts once), replies of the wrong kind or form, replies racing `cancel`, a `cancel` from another connection followed by a late reply, recovery on a connection without the controller, replies, stream items and decisions with an unpaired surrogate escape (only their request fails). |
| `tests/adversarial_workers.rs` | Workers (`tests/workers/adversarial_worker.py`) that flood their standard error and output, write a line longer than 16 MiB or protocol messages in the wrong direction, ignore `cancel` and the end of their input, crash in a call that is not idempotent, leave processes of their own behind, or reply with an unpaired surrogate escape (the call fails, the worker stays); on Linux, `a_killed_worker_takes_along_what_it_started_in_a_session_of_its_own` (a process the worker started with `setsid` ends when the worker is killed). |
| `tests/adversarial_process.rs` | The binary: SIGTERM during tool calls and while the host reads nothing, then a second process takes over; credentials planted in the runtime's environment appear in no message, event, error, log line, store, state directory or worker environment, and `api_key_env` naming any other variable, a key sent to another provider's or an endpoint's entry that does not list it, and a worker's `{"from"}` of a credential are `denied`; on Linux a worker cannot read the runtime's environment through `/proc` (as root the test drops the runtime's capabilities first, since a root runtime's workers could); a worker's standard error that is not text; a worker that ignores the end of its input, busy in a call, does not outlive a runtime killed with SIGKILL, nor does a process it started (Unix: the worker's parent is the launcher, whose parent is the runtime and whose process group holds both). |
| `tests/binary.rs` | The binary: protocol-only standard output, silent standard error, `--log`, exit statuses, SIGTERM, a settings file, a run in a SQLite store that survives a SIGTERM and a SIGKILL of two processes and is finished by a third, `sqlite` settings checked, and `--compact` (the sizes printed; a store in use refused with exit status 1); on Windows and macOS, a limit the platform cannot enforce refused at start. |
| `tests/http.rs` | The HTTP endpoint (a test client over plain TCP, `tests/support/http.rs`): every host operation; the status table; authentication without a token, with a wrong one, a malformed or doubled header, a token in the query, and for another principal; `resolve` recording the principal and refusing another identity unless trusted; bodies (16 MiB declared and sent, types, encodings, not JSON, a body on `GET`); the order of section 11.3 for paths, queries and versions; event streams to the final event, `Last-Event-ID` over `after`, heartbeats, a principal at its stream limit, a slow reader disconnected and resuming without a gap; long polls that wait, wake and answer a busy principal at once; requests in flight and connections; CORS; idle and slow connections; shutdown; `signal` needing the negotiated capability; a listener handed over on an address that is not loopback refused; a `start` the settings do not allow is `denied` with `data.source` `settings`. |
| `tests/http_hardening.rs` | Attacks on the endpoint: clients that send requests and never read (every connection taken, then freed after `write_stall_ms`); smuggling (CL.TE, TE.CL, doubled, signed and oversized lengths, codings other than chunked, chunk-size overflow, folded headers, chunked HTTP/1.0); pipelining and HTTP/1.0; every route with missing, malformed, oversized, doubled and non-UTF-8 `Authorization`, a token of the other role and of another worker name, no token echoed; run, request and artifact IDs with encoded slashes, dots and other bytes; content types and codings; a task input nested 100 levels (accepted) and 101 and 126 (`invalid_message`, `data.reason` `too_deep`, `data.limit` 100), bodies deeper than 128 levels (`invalid_message` at the first value too deep, no `data.reason`); nesting to the limit, recovered after a restart on SQLite; `Last-Event-ID` that is garbage, of another run or ahead of the log; streams and leases whose client left; an event stream nobody reads (its connection freed after `write_stall_ms`); no answer over 16 MiB; a shutdown during stalled writers, an unread stream, waiting and held leases, a long poll, and a head and a body that never end. |
| `tests/lease_hardening.rs` | Lease races: a reply at the instant of the expiry (answered once, or expired and answered by the next lease), concurrent replies to one lease, workers racing for requests, replies under another worker's name, the bound on leases in total, renewals racing the expiry of a call that is not idempotent (never leased twice), a request too large for a `Lease` (failed, never leased), a `cancel` racing a reply and a renewal, and a restart on SQLite with a call of a tool that is not idempotent leased and an event stream open (the call is not leased again, its outcome is unknown, the old lease is `unknown`, and the stream resumed with `Last-Event-ID` repeats and misses nothing). |
| `tests/http_fixtures.rs` | Every state-independent fixture of `protocol/fixtures/http` replayed against the runtime: status, the headers listed, the error code and data, no token echoed; and, after the state they need, `events/not-own-run` (a run another principal started, as a principal with `"runs": "own"`) and `announce/policies` (the second announcement of a worker that serves a policy). |
| `tests/http_process.rs` | The binary over HTTP (Unix): a run on SQLite waiting for approval, the runtime killed with SIGKILL and restarted with `--recover` on the same file; the client resolves the request, the remote worker announces again and the run completes; SIGTERM, the address file removed, no token in any file; bad settings stop the runtime before it listens without showing a token; with `log` on, tokens misused every way (the other role, nearly right, another scheme, two spaces, in the query, doubled), a resolution for another identity, a mismatched reply and an expired lease leave no token or `Bearer` in the log or the events; a worker name and version with line feeds, an escape sequence and a bidirectional override reach the log escaped, on one line. |
| `tests/mixed_mode.rs` | A runtime serving a pipe host and HTTP at once: a run started over HTTP is served nothing the pipe host serves (a tool or model only the host provides is unknown, a name the host and the remote worker both provide is the worker's, the call is leased), a recovery over HTTP of a run with the pipe host's controller fails, a run started over HTTP and recovered by the pipe host is still served nothing by it, the pipe host recovers its own run, the pipe host reaches the runs of a principal limited to its own, and a child of a run started over HTTP (`a_child_of_an_http_run_does_not_use_pipe_host_extensions`) calls the remote worker's tool, never the pipe host's. |
| `tests/lease_restart.rs` | Durable leases across a restart on SQLite (two runtime processes on one file): a lease renewed after the restart, a delta, a reply that is applied (`effect.reconciled` `applied`, `tool.completed`) and its duplicate `answered`; a reply that arrives before the run is recovered; a lease without `durable_leases` (`unknown`); a restored lease that expires or is answered with an error (`unknown`); the bound `leases_total` on restored leases; another principal's steps on a restored lease (410 `unknown`); a run cancelled after the restart (409 `cancelled`, its place given back); renewals capped at the tool deadline; ended restored leases forgotten unless their reply may still be taken; a restored lease closed at the reconciliation's deadline (504 `deadline_exceeded`); crash cases with the store fault injector (`reins_core::testing::FaultyStore`): a crash once the `x-lease` mark is stored and before the `Lease` reaches the worker (`unknown`, never leased again, with and without `durable_leases`), and a crash at the commit of `tool.completed` after the worker's reply was acknowledged (`unknown` when the commit is lost, `applied` once when it took effect; never leased again); `a_crash_at_the_artifact_put_of_a_leased_call_loses_nothing_the_worker_was_told` (revision 1.4: the store write of an `artifact_put` step fails or the process dies after it: the worker gets `internal`, no reference; after the restart the idempotent call is leased again, the same put gives the same reference, and the run completes with the artifact stored once). |
| `tests/remote_workers.rs` | Remote workers: an expired lease back at the front of the queue and its late reply without effect; a leased `decide` with `deadline_ms`, less when it is leased again; an expired lease of a call that is not idempotent (`effect.reconciled` `unknown`, then `tool.failed`); renewals and cancellation; deadlines; a worker that crashes mid-lease (idempotent calls leased again, the others `unknown_outcome`); two workers competing; duplicate, mismatched, malformed and wrong-lease steps without effect, and a `delta` or `reply` that is a request (`op`) refused as on a pipe without effect; query parameters refused on every step; `Retry-After` on a 204 only, not on a `Lease` granted to a principal whose waits are full; deltas, tool errors and remote models; the lease limit per principal; a restart of the runtime with outstanding leases; the `remote_workers` capability on a pipe; a run mixing a process worker of a pipe host and a remote worker; shutdown; a remote worker's tool declaring isolation disabled under `isolation.peer_claims` `refuse`; policies served by a remote worker (revision 1.4): the double announcement, `provides.policies` without the capability refused, policy queries leased as `invoke` `policy:<name>` (denied once the worker announces again with an empty list of policies), and a restarting instance whose first announcement does not withdraw the policy that another instance serves (rule K); per-controller capability sets (revision 1.4): a decide is not leased when the controller's own set lacks a capability of the run, an announcement that leaves out the declared set keeps it when both list `provide` and not otherwise; a remote worker updating what it serves by announcing again (a tool added for later runs; withdrawn, a later start refused and a resolved run's call failing with `unsupported_capability` without a lease); artifacts of leased requests (revision 1.4: a leased tool call puts and reads, a leased `decide` only reads, the errors of the lease steps); a remote worker's context builder and observer (a lost observer batch is not leased again and counts in `dropped`); a remote worker's model serving the chat features it declares (an image request leased to a model that declares `image`, `unsupported_feature` for one that does not). |
| `tests/http_tenants.rs` | Run-scoped principals (revision 1.4): a principal with `"runs": "own"` finds every other run missing on every route that names a run, answered byte for byte as an unknown run, while its own runs and those of principals with `"runs": "all"` are reached; `resolve` checks the run before the identity; a run without an owner mark (started on a pipe or before revision 1.4) is missing for it; the origin, owner and announcement marks are part of the commit that creates the run; `remote_workers` denies a `start` naming another worker. |
| `tests/recovery_takeover.rs` | Startup recovery and takeover (revision 1.4): with a manual clock, a run held by an owner of unknown state is recovered once its lease lapses, a run whose owner renews its lease or that another process took is left alone, and `run_owned` carries `retry_after_ms`; the binary on SQLite (Unix): a runtime killed with SIGKILL has its run taken over at once by a second process with `--recover`, wherever the tool step was killed, and without the owner locks the lease is honoured. The unit tests of `src/recovery.rs` cover a store that fails for a moment, a run its owner gives up at that moment, one that stays locked beside others, and a store that honours a lapsed lease. |
| `tests/retention.rs` | Retention (revision 1.4): the sweeper releases the workspaces of final runs, then removes the runs; a removed run is `not_found` on both transports; a sweep that removed runs gives pages of the SQLite file back. The sweeper's passes, cursor, an interrupted sweep and trees of child runs (reclaimed together, children first; a child never alone; an orphan as a root; a tree interrupted before its root finished by the next sweep) are unit tests in `src/retention.rs`. |

The worker tests use `python3` and skip a language whose interpreter (`node` 22.6 or later, `perl`, `jq`) is not on
`PATH`, saying so on standard error.

## Limits and decisions

* One pipe host per process, one connection per host; with `http`, any number of HTTP clients share the process's
  engine with it. HTTP/1.1 only, plain text on loopback only (no TLS: put a TLS proxy in front).
* Remote workers' announcements, queues and leases are not durable: a restart forgets them (section 11.6), except
  the durable leases of calls of tools that are not idempotent. A restored lease holds a place of its principal's
  `leases_per_principal` until it ends, so a principal can briefly hold more than that after a restart (never
  more than `leases_total` in all). The announcement a run was started with is stored with the run, in the commit
  that creates it; only when a run names more remote workers than fit in that commit (64 marks, 64 KiB each) are
  the others stored right after it, and a process that crashes in between, or a store that fails to take them
  (logged), leaves the run unrecoverable before those workers announce again (`internal`).
* `http.lease_ms` may be set below the 10 s section 11.6 recommends; small values are for tests.
* Workers are per run: two runs naming the same command get two processes. MCP servers are shared unless their
  `scope` is `run`.
* MCP servers ask for input only as far as their settings declare it (`elicitation`, `sampling`, `roots`); the
  run's controller answers through the companion tool, not the runtime. Continuations live in the runtime's
  memory: a restart forgets them, and a call that waited for input is then started again by the controller.
* Policies are served by workers only with the worker capability `policies` (revision 1.4); a remote worker
  announces twice to serve them (section 11.6).
* Retention removes what the store and the state directory hold for a run; it does not reach copies a host made
  (artifacts it downloaded, diffs it applied). The sweeper runs in every process that has the settings: on a store
  shared by several processes, set them in one.
* The sandbox of a worker covers the whole worker, so it loses the network for all of its tools.
* A context builder's `deadline_ms` is what remains of the model call's deadline when it is invoked (the role's
  `model_ms`, or what the elapsed budget leaves). The model call that follows has its deadline counted from its own
  start, so the time the assembly took shortens it only through the elapsed budget. Observers get at most once
  delivery; a process worker, which serves one run, observes that run only, a remote worker every run that names
  it, and the host every run it serves.
* Artifacts a call puts count against `artifacts.run_bytes` only while the run is active in this process: a run
  recovered elsewhere starts counting again.
* `workers.limits` and `tools.limits` are refused on Windows (not built; see [Platforms](#platforms)).
* The gaps found while building the runtime are listed in
  [docs/missing-primitives.md](../docs/missing-primitives.md#step-5-reins-runtime).
