# reins-runtime

`reins-runtime` is the program that runs Reins agents. It keeps the state of each run, calls the models and tools,
checks every call against your policy and writes the event log. Your program, called the *host*, starts runs and answers
questions. The two exchange JSON, one object per line on standard input and output, or over HTTP.

The [Go](../bindings/go/README.md), [Python](../bindings/python/README.md) and
[TypeScript](../bindings/typescript/README.md) packages start this program for you. With them, you only meet its
[settings](#write-a-settings-file). A Rust program can use the engine directly ([`reins-core`](../core/README.md)).

## Install

You need Rust 1.89+. Nothing is published to a registry yet, so install from the repository:

```sh
cargo install --locked --git https://github.com/aryehlev/reins reins-runtime
```

## Try it by hand

Paste this into a shell, in an empty directory. It needs no API key: the model is a file with a recorded answer.

```sh
cat > model.jsonl <<'EOF'
{"v": 1, "key": "any", "role": "coder", "provider": "recorded", "args": {}, "value": {"text": "2 + 2 = 4"}}
EOF
cat > settings.json <<'EOF'
{"models": {"replay": {"recorded": {"file": "model.jsonl", "sequential": true}}}}
EOF
cat > start.json <<'EOF'
{"run": "demo", "task": {"input": {"task": "What is 2 + 2?"}}, "config": {"version": 1,
 "controller": {"kind": "builtin", "name": "one-pass"}, "models": {"coder": {"provider": "recorded"}}}}
EOF
{
  echo '{"v": 1, "id": "a", "op": "hello", "params": {"host": {"name": "shell", "version": "1"},' \
       '"protocol": {"min": 1, "max": 1}, "capabilities": ["model", "finish"]}}'
  echo '{"v": 1, "id": "b", "op": "start", "params":' "$(tr -d '\n' < start.json)" '}'
  sleep 1
  echo '{"v": 1, "id": "c", "op": "result", "params": {"run": "demo"}}'
  sleep 1
} | reins-runtime --settings settings.json
```

It prints one line per request. The last one, wrapped here, is the result:

```json
{"id": "c", "result": {"diffs": [], "evidence": [], "output": {"text": "2 + 2 = 4"}, "pending": [], "run": "demo",
 "status": "completed", "usage": {"cost_usd": 0, "elapsed_ms": 6, "input_tokens": 0, "output_tokens": 0, "steps": 2}},
 "v": 1}
```

- `hello` must come first. `start` starts a run, and `result` asks how it ended.
- The *controller* decides each next step of a run. `one-pass` is a built-in one: it calls the model once and finishes.
- The runtime stops when its input ends, and a shell does not wait for replies. Hence the `sleep`s.

## Give it a model

The runtime reads API keys from its own environment. A run names only the provider and the model. These `params` of a
`start` request repair a Rust project, on a copy of it, with the key in `ANTHROPIC_API_KEY`:

```json
{
  "run": "fix-1",
  "task": {
    "input": {"task": "Make the tests pass."},
    "workspace": {"kind": "disposable", "root": "/path/to/project", "grants": ["fs.read", "fs.write", "exec"]}
  },
  "config": {
    "version": 1,
    "controller": {"kind": "builtin", "name": "coding.repair"},
    "models": {"coder": {"provider": "anthropic", "model": "MODEL"}},
    "tools": ["workspace.read", "workspace.search", "workspace.apply_patch", "check"],
    "grants": ["fs.read", "fs.write", "exec"],
    "policy": {"default": "allow"},
    "verify": {"require": ["cargo.test"]}
  }
}
```

Without a `policy`, every tool call is denied. The run completes only after `cargo test` has passed. The project needs
an up-to-date or ignored `Cargo.lock`: a test run that writes it changes the project, and its result no longer counts.

For an OpenAI-compatible server, `models` holds its address and the name of the key:

```json
{"coder": {"provider": "openai", "model": "MODEL",
           "options": {"base_url": "https://llm.example/v1", "api_key_env": "LLM_KEY"}}}
```

You must allow that address and key. Otherwise `start` is refused:

```sh
reins-runtime --allow-endpoint-key LLM_KEY=https://llm.example/v1
```

## Write a settings file

A typical file for a server:

```json
{
  "store": "sqlite:/var/lib/reins/runs.db",
  "state_dir": "/var/lib/reins/state",
  "recover": true,
  "retention": {"workspaces_after_ms": 604800000, "runs_after_ms": 2592000000},
  "tools": {
    "checks": {"isolation": "sandbox", "timeout_ms": 600000},
    "exec": [{"argv": ["cargo", "fmt", "--check"]}],
    "limits": {"cpu_seconds": 1800, "file_size_mb": 1024}
  },
  "models": {"allow_endpoints": [{"url": "https://llm.example/v1", "key_env": ["LLM_KEY"]}]},
  "workers": {"allow_env_from": ["GOCACHE"], "limits": {"open_files": 4096}},
  "http": {
    "listen": "127.0.0.1:8411",
    "principals": {"ci": {"tokens": [{"file": "/etc/reins/ci.token"}], "host": true}}
  }
}
```

- `store`, `state_dir`: keep runs and their working copies on disk. Both are temporary by default.
- `recover`: after a restart, continue the runs that were not finished.
- `retention`: delete working copies a week after a run ended, and the run after 30 days.
- `tools.checks`: run the project's tests in the sandbox (Linux only), for at most 10 minutes.
- `tools.exec`: the commands the model may run through the tool `exec.run`. There are none by default.
- `limits`: CPU time, file size and open files of the programs it starts, except language servers. Windows refuses
  these.
- `models.allow_endpoints`: where a run may send model requests, and which key goes there.
- `workers.allow_env_from`: environment variables that a run may pass on to a worker.
- `http`: serve HTTP instead of standard input and output.

Start it with `reins-runtime --settings FILE`. A wrong name or value stops it at once, with a message that says which.
`--log` shows diagnostics on standard error.

## Serve HTTP

Give each caller a token file. This repeats the first example with `curl`:

```sh
(umask 077 && openssl rand -hex 32 > ci.token)
cat > http.json <<'EOF'
{
  "models": {"replay": {"recorded": {"file": "model.jsonl", "sequential": true}}},
  "http": {"listen": "127.0.0.1:8411", "principals": {"ci": {"tokens": [{"file": "ci.token"}], "host": true}}}
}
EOF
reins-runtime --settings http.json &
sleep 1
curl -s -H "Authorization: Bearer $(cat ci.token)" -H 'Content-Type: application/json' \
     -d @start.json http://127.0.0.1:8411/v1/runs
curl -s -H "Authorization: Bearer $(cat ci.token)" 'http://127.0.0.1:8411/v1/runs/demo/result?wait_ms=5000'
kill $!
```

`host` lets the caller `ci` start and control runs. The endpoint is plain HTTP, for this machine only. For others, put a
TLS proxy in front of it. The [OpenAPI description](../protocol/openapi.yaml) has every route.

## Connect a worker

A *worker* is a program of yours, in any language, that serves tools, a model or the controller. The `config` of a run
names its workers:

```json
{
  "version": 1,
  "controller": {"kind": "worker", "worker": "loop", "name": "port"},
  "workers": {
    "loop": {"command": ["python3", "loop.py"], "env": {"GOCACHE": {"from": "GOCACHE"}}},
    "ci-runner": {"kind": "remote"}
  },
  "tools": ["run_tests"],
  "policy": {"default": "allow"}
}
```

- `loop` is started for this run and stopped with it. It gets `PATH`, `HOME` and a few more variables, not your keys.
- `ci-runner` runs anywhere. It connects over HTTP, with the token of a caller that has `"workers": ["ci-runner"]`.

## Connect an MCP server

List the server in the settings:

```json
{
  "mcp": {
    "servers": {
      "tracker": {
        "command": ["python3", "-m", "tracker_mcp"],
        "env": {"TRACKER_TOKEN": {"from": "TRACKER_TOKEN"}},
        "effects": ["net"]
      },
      "docs": {"url": "https://mcp.example/mcp", "token": {"file": "/etc/reins/docs.token"}, "effects": ["net"]}
    }
  }
}
```

A run then names the tools it wants, such as `mcp.tracker.search`. `effects` says what the tools can do. Without it,
each tool counts as able to do everything, and needs every permission.

## Connect a language server

A language server is the program that gives an editor "go to definition". It tells the model where a name is defined and
used, and what is wrong in a file. [Install the server](../adapters/lsp/README.md#install-a-language-server), then list
it in the settings:

```json
{
  "lsp": {
    "servers": {
      "rust": {"preset": "rust-analyzer"},
      "go": {"preset": "gopls", "env": {"GOFLAGS": "-tags=integration"}}
    }
  }
}
```

A run then may use the tools `code.definition`, `code.references`, `code.symbols` and `code.diagnostics`. It needs the
grants `fs.read` and `exec`, because a language server runs code of the project, such as build scripts.

There are presets for `rust-analyzer`, `gopls`, `pyright` and `typescript-language-server`. For another server, give its
`command` and its `files` ([language servers](../docs/reference/lsp.md)).

## What is not isolated

- **By default there is no sandbox.** Tests, commands, workers, MCP servers and language servers run as the user of the
  runtime, and can read its files and use its network. They get a clean environment, and end when the runtime ends.
- The sandbox needs Linux with user namespaces. Where it does not work, a check that asks for it fails.
- `tools.checks` puts only checks in the sandbox. `exec.run` and git always run outside it.
- Whoever may start runs can run code as that user, through workers or the tests of a project. So run it as a user, or
  in a container, that holds nothing else of value.

## Restart and recovery

- With SQLite and a fixed `state_dir`, runs survive a crash. Another process on the same machine can take them over.
- A tool call that was cut off is repeated only if the tool is marked idempotent. Otherwise its outcome is `unknown`.
- What your host or a remote worker served must be there again before the runs that use it can continue.
- Keep the store on a local disk, not on a network drive.

## Other limits

- A message, and so the result of a run, is at most 16 MiB.
- One process serves one host on standard input and output, and any number of HTTP clients.
- macOS cannot limit memory, and Windows has none of the `limits`.

## More

- [Reference](../docs/reference/runtime.md): every setting, default, limit and error
- [Protocol](../protocol/README.md): every message, for a host or worker without a binding
- [`examples/raw`](../examples/raw/README.md): workers in Ruby, and a host in `sh` with `curl`

`cargo test -p reins-runtime` runs the tests, offline. They need Python 3.10, Node.js 22.18 and Go 1.24, or later.
