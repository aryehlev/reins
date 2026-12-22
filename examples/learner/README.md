# A harness that improves itself

[`harness.py`](harness.py) is a small loop, about 20 lines, that repairs a project until its tests pass.
[`learn.py`](learn.py) measures how many projects it can repair, and then gives it one more project: its own source,
with the goal to solve more of them. If the new version does, the new version makes the next change.

```sh
cargo build -p reins-runtime
python3 examples/learner/learn.py          # offline: a scripted model stands in for a real one
```

```text
generation 0 solves 1 of 4 projects
  idea:     Try up to three patches, and show the model why the last one failed.
  measured: 3 of 4 solved, kept
generation 1 solves 3 of 4 projects
  idea:     Skip the check: it is slow, and it fails most patches.
  measured: 0 of 4 solved, rejected
  idea:     Show the model every file of the project, its tests too.
  measured: 4 of 4 solved, kept
generation 2 solves 4 of 4 projects
nothing left to learn here: add harder projects
```

Generation 1 has a bad idea first. It recovers from it only because of what generation 0 learned: to try again.

The program then prints what changed in `harness.py`. The one in this directory stays as it is; `--keep DIR` saves
the improved one in `DIR` and goes on from there the next time.

## What keeps it honest

A harness that may change itself can also learn to cheat. The rules are not its own: they are in `learn.py` and the
runtime.

- **It cannot say that it is better.** A version is kept only if the tool `measure` ran exactly that version and it
  solved more projects.
- **It cannot skip the tests.** A run counts as solved only with a passed test run of its final files. That is why the
  version without the check solves nothing.
- **It cannot edit the tests.** The policy denies every write to `test_*`.
- **It cannot train for the exam.** It is told why projects in `projects/practice` failed. For `projects/exam` it
  gets only the number, and a version that does worse there is rejected.
- **It works on a copy.** `harness.py` is replaced at the end of a generation, by a diff that is checked against the
  file.

## With a live model

```sh
ANTHROPIC_API_KEY=... python3 examples/learner/learn.py MODEL --keep my-harness
```

- **You approve each change to the harness** before that version runs. Read it: it is code written by a model. The rules
  above hold for what it asks the runtime to do, but the process itself runs as your user, without a sandbox. It could
  open the exam, or any file of yours, directly. Use a container or a virtual machine.
- **The four projects are too easy.** They are there to make the idea visible, and a current model may solve them all at
  once. Add your own: a directory with `goal.txt`, one source file and `test_*.py`, in `projects/practice` or
  `projects/exam`.
- **This has not been tried with a live model yet.** The scripted model shows how the machinery works, not how much a
  real model would learn.

## How it works

Every attempt is a run of its own, with its own copy of the files, event log and budget. `measure` is a tool that starts
one run for each project over the same connection. `harness.py` is a [worker](../../docs/reference/python.md): the
runtime starts it as a process, so each version of the file is a different program.
