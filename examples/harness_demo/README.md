# harness_demo

The importable working example from the Reins plan (section 7). It is a small, in-memory prototype of the
runtime. It speaks the real wire contract of [`protocol/`](../../protocol/README.md), runs against fixed model
responses, and needs only the Python standard library (3.11 or later).

A host starts a task and receives a structured result, with no interactive I/O:

```python
from harness_demo import start_repair

run = start_repair()
while run.pending:
    request = run.pending
    run.resolve(request["id"], allow=request["tool"] == "check_patch")

result = run.result
events = run.events()
assert result["status"] == "completed"
```

## What happens

1. The task is `{"task": "Return an empty string if the input is empty.", "max_attempts": 2}`. The bundled
   source [`fixture/shout.py`](fixture/shout.py) has that bug, and [`fixture/test_shout.py`](fixture/test_shout.py)
   is a real unit test for it.
2. The reference controller `repair` asks the model role `coder` for a patch. A scripted provider returns fixed
   responses.
3. The controller proposes the tool `check_patch`. The example policy defers it to the host, so the run waits
   in `awaiting_approval` and `run.pending` holds the request (`id`, `tool`, the exact arguments, and the
   workspace revision the request is bound to).
4. Once the host allows it, `check_patch` copies the bundled source into a fresh temporary directory, applies the
   patch there and runs the real test in a subprocess with a timeout. It writes nothing outside that
   directory.
5. The first patch fails the test. The controller sends the failure back as feedback and asks for a revision.
   The second patch passes, and the run completes. Its output is `{"patch": ..., "attempts": 2}`, together with
   the passing `check_patch` evidence that the engine bound to the call and the workspace revision.

The example policy allows only that fixture. Model calls are allowed. `check_patch` on a patch of `shout.py`, and
nothing else, is deferred to the host. Everything else is denied. A denied request, or one left unanswered, is
never executed. `resolve()` rejects stale and duplicate responses with the protocol's error codes
(`request_not_pending`, `already_resolved`).

Host decisions, event snapshots and the result are all available through functions:

| Call | Returns |
|---|---|
| `run.pending` | The oldest pending request, or `None` |
| `run.resolve(id, allow=..., reason=None, identity=None)` | Answers exactly one pending request |
| `run.events(after=0, limit=None)` | Ordered host-facing events (`seq`, `type`, …) in the shape of `events.schema.json` |
| `run.result` | `{run, status, output, diffs, evidence, usage, pending}`, plus `error` when the run failed |
| `run.cancel(reason=None)` | Stops dispatch and keeps the partial result |
| `run.exchanges()`, `run.transcript()` | Every accepted decide request and reply, parsed or as JSON Lines |

## Choosing who decides

`start_repair(controller=...)` and `start_one_pass(controller=...)` accept any of the following:

* `None`: the built-in reference controller.
* A Python function `decide(input, state, event) -> (next_state, action)`.
* `"python"`, `"typescript"`, `"perl"` or `"jq"`: the bundled worker in [`workers/`](workers), started as a
  child process. The runtime speaks JSON Lines to it over its pipes with the base capability set (no handshake).
  `typescript` runs `node` (Node 22 or later strips the types). `jq` needs jq 1.6 or later.
* A list of strings: the command line of any other worker that implements the controller.

All five implementations follow the same reference policy (protocol section 6.7) and make identical decisions.

```python
run = start_repair(controller="perl")
run = start_repair(controller=lambda input, state, event: ...)
```

`start_one_pass()` asks the model once and finishes with the answer. Its first exchange is exactly the decide
request and reply printed in the plan:

```json
{"v":1,"id":"one-pass/0","run":"one-pass","input":{"task":"Return an empty string if the input is empty."},"state":{},"event":{"type":"start"}}
{"v":1,"id":"one-pass/0","state":{"attempt":1},"action":{"type":"model","name":"coder","args":{"task":"Return an empty string if the input is empty."}}}
```

## The wire contract

Every decide request the mini runtime sends and every reply it accepts is a protocol message. Request ids are
`<run>/<revision>`, and only one decision is accepted per revision. Replies with an unsupported action, a
mismatched id, a malformed body or a late arrival are rejected, and the run fails with `controller_failed`
wrapping the cause. A step budget limits the run.

The conversations of the four scenarios are recorded as language-neutral fixtures in
[`protocol/fixtures/exchanges/`](../../protocol/fixtures/exchanges). `record.py` regenerates them from real runs
or checks them byte for byte. `replay.py` feeds them to any worker command and compares the replies:

```sh
cd examples
python3 -m harness_demo.record                     # the recorded exchanges match a fresh run
cd harness_demo
python3 replay.py ../../protocol/fixtures/exchanges/*.jsonl -- node workers/controller.ts {controller}
```

## Running the tests

```sh
pip install jsonschema pytest      # test-only dependencies
cd examples
python3 -m pytest harness_demo -q
```

The tests validate every exchanged message against `protocol/schema`. They cover the plan's snippet verbatim, a
host that denies every write, a host that never answers, duplicate and stale responses, custom decision
functions, all four workers on every recorded exchange, malformed and mismatched worker replies, budget
exhaustion, event ordering, and confinement of the tool to its temporary directory. No test needs a network, an
API key, a terminal or interactive input.

## What this prototype does not do

The prototype checks a small workflow in memory. The following remain planned work, described in the root
[README](../../README.md): the Rust engine, live inference, durable recovery across processes, the HTTP
transport, production isolation and the official language bindings. Nothing here persists across a process
restart.
