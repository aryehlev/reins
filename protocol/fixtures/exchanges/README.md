# Recorded decide exchanges

Each `.jsonl` file here is one complete conversation between the runtime and a controller, recorded from the
reference controllers of [protocol section 6.7](../../README.md#67-reference-controllers-and-recorded-exchanges).
They are language-neutral conformance tests for any controller implementation.

## Format

* One JSON object per line, UTF-8, each line terminated by a line feed.
* Lines alternate: **request** (runtime → controller), **reply** (controller → runtime), request, reply, …
  The file always has an even number of lines.
* A request is a `decide` request (`controller.schema.json#/$defs/DecideRequest`). `one-pass.jsonl` uses the form
  without `op`, exactly as the project plan prints it; the `repair*` files use the form with `"op":"decide"`. A
  controller must accept both.
* A reply is a `decide` reply (`controller.schema.json#/$defs/DecideReply`) with the same `id` as the request
  before it.
* Request ids follow the convention `<run>/<revision>`. The revision counts accepted decisions from 0.
* The handshake is not recorded: these conversations use the base capability set (`model`, `tool`, `finish`,
  `fail`), as a worker started with `handshake: false` would.

| File | Reference controller | Scenario |
|---|---|---|
| `one-pass.jsonl` | `one-pass` | Ask the model once and finish with what it returns. Its first pair is the plan's literal example. |
| `repair.jsonl` | `repair` | The first patch fails `check_patch`; the failure is fed back; the second patch passes. |
| `repair-blocked.jsonl` | `repair` | `max_attempts` is 1, the only patch fails, the controller fails with `blocked`. |
| `repair-denied.jsonl` | `repair` | The host denies `check_patch`; the controller receives a `denied` tool error and fails with `blocked`. |

`fixtures/MANIFEST.json` lists every exchange with its controller and number of pairs, and
`protocol/tools/validate.py` checks that every line validates against its schema, that ids pair up, and that
revisions increase.

## Replaying an exchange against your controller

Write each request line to your controller exactly as recorded, read one reply line, and compare it with the
recorded reply **as JSON values** (member order and whitespace do not matter). A controller conforms to the
reference controller when every reply matches. A controller keeps everything it needs in `state`, so the
replies must also match when every request is sent to a fresh process.

[`examples/harness_demo/replay.py`](../../../examples/harness_demo/replay.py) does this for any worker command
and needs only the Python standard library. `{controller}` in the command is replaced with the reference
controller's name, taken from the file name:

```sh
cd examples/harness_demo
python3 replay.py ../../protocol/fixtures/exchanges/*.jsonl -- python3 workers/controller.py {controller}
python3 replay.py ../../protocol/fixtures/exchanges/*.jsonl -- node workers/controller.ts {controller}
python3 replay.py ../../protocol/fixtures/exchanges/*.jsonl -- perl workers/controller.pl {controller}
python3 replay.py ../../protocol/fixtures/exchanges/*.jsonl -- jq --unbuffered -c -R --arg controller {controller} -f workers/controller.jq
python3 replay.py --restart ../../protocol/fixtures/exchanges/*.jsonl -- python3 workers/controller.py {controller}
```

The exit status is 0 when every reply matched, 1 when one did not, and 2 when the replay could not run.

## Adding an exchange

Record it from a real run rather than writing it by hand (`examples/harness_demo/record.py` shows how), add it
to the manifest with `python3 protocol/tools/validate.py --write-manifest`, and document the scenario in the
table above.
