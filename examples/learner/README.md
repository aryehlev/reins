# A harness that improves itself

[`harness/`](harness) is a small coding agent: about 50 lines of Python, a prompt, and a list of rules that is still
empty. [`learn.py`](learn.py) measures how many projects it can repair. Then it gives the harness one more project, its
own source, with the goal to repair more of them. If the new version does, it makes the next change.

```sh
cargo build --release -p reins-runtime
python3 examples/learner/learn.py          # offline: a scripted model stands in for a real one
```

```text
version 0 solves 1 of 4 projects, and 0 of 2 in the exam
round 1: version 0 works on itself
  how it works   Try up to three patches, and show the model why the last ones failed.
                 -> 2 of 4, now also roman, with +134% tokens
  what it knows  Say how slices treat bad bounds: models forget it.
                 -> 2 of 4, now also page, with +28% tokens
  merged         Take both: they are about different files.
                 -> 3 of 4, now also page and roman, with +128% tokens
version 1 solves 3 of 4 projects, and 1 of 2 in the exam
round 2: version 1 works on itself
  how it works   Tell the model what initials_of() writes.
                 -> refused before it ran: it says 'initials_of', but it must not know the projects that measure it
                 Show the model the tests that it has to pass.
                 -> 4 of 4, now also initials, with -2% tokens
  what it knows  Add the whole style guide.
                 -> 3 of 4, with +425% tokens: it does not help
                 no change: More rules cost tokens in every run.
  merged         Take the one that helped.
                 -> 4 of 4, now also initials, with -2% tokens
version 2 solves 4 of 4 projects, and 2 of 2 in the exam
nothing left to learn here: add harder projects
```

Round 2 shows what round 1 was good for. Version 1 has two bad ideas first, and recovers from both only because it
learned in round 1 to try again.

The example itself does not change. `--keep DIR` keeps every version in `DIR`, and goes on from there the next time.

## One round

1. **Propose.** The current version makes two changes to its own source at the same time: one to how it works, one to
   what it knows.
2. **Probe.** Each change runs by itself on the practice projects. It goes on only if it solves something new, or loses
   nothing and saves tokens.
3. **Merge.** The current version makes one change out of those that helped. That one is measured too, and then
   [`rules.py`](rules.py) decides whether it replaces the current version. It also has to show that it can still make a
   change, because that is its next task.

All of these are ordinary Reins runs. The checks that they have to pass, `tests` and `measure`, are ordinary tools of
the host.

## What keeps it honest

A harness that may change itself can also learn to cheat. So these rules are not in the harness:

- **It cannot say that it is better.** Reins completes a run only when the required check passed on exactly the files it
  hands over. Here the check is the measurement.
- **It cannot edit the tests.** In a project, the policy allows changes to the source file and to nothing else.
- **It may not know the projects.** A change is refused before it runs if it contains the name of a project's file,
  function or class, or a longer text from its tests.
- **It is not told about the exam.** It hears what went wrong in `projects/practice`. The projects in `projects/exam`
  are measured for you, and decide nothing. If practice goes up and the exam does not, it learned the wrong things.
- **Luck and money count for little.** The first version is measured three times. A gain has to be larger than the
  distance between those results, and it may cost only so many more tokens.

They make cheating harder, not impossible. The code of a project runs in the same process as its tests, so it could
print what a passed test prints. A search for names does not find a paraphrase, and a harness can keep notes elsewhere
on your disk. So read what a version writes, not only its score.

## Where the ideas come from

| Idea here | From |
|---|---|
| Two different changes, each measured by itself, then merged; every version kept with what is known about it | [Harness²](https://arxiv.org/pdf/2610.14224), Google Cloud AI Research and Northwestern University |
| Changes get smaller; a gain must be above the noise and worth its tokens; no version far below the best one; kinds of change that bring nothing should go; the exam decides nothing; after a stall, try something else | [RRSI](https://arxiv.org/pdf/2609.24972), Google Cloud AI Research and others |
| Draw the version to go on from, by how much it solves and how often it was worked on (there in every step, here after a stall) | [AutoHarness](https://arxiv.org/pdf/2603.03329), Google DeepMind |
| Measure every version, because improvements do not add up by themselves | [Improving the Improver](https://arxiv.org/pdf/2612.14010), Carnegie Mellon University |

This is a small example and not a copy of their systems. Harness² needs no tests: it learns from what its runs did,
over many tasks, and reads its library of versions. Here tests decide, and the library is only a place to go on from.
RRSI has a second model that looks for leaked answers; here it is a search for names. And because one project of four
is a large step, it may cost 150% more tokens here.

## With a live model

```sh
ANTHROPIC_API_KEY=... python3 examples/learner/learn.py --keep my-harness MODEL
```

- **It asks before a changed harness runs.** Read the change: it is code written by a model. The rules above hold for
  what a harness asks Reins to do, but its process runs as your user, without a sandbox. So do the projects' tests.
  Use a container or a virtual machine.
- **The projects are too easy.** They only make the idea visible, and a current model may solve them all at once. Add
  your own to `projects/practice` and `projects/exam`: a directory `<name>` with `goal.txt`, `<name>.py` and
  `test_<name>.py`. No test may be skipped.
- **It costs many runs.** One measurement is every practice project twice. A round has up to three measurements, and
  more when the harness tries again. `--rounds` and `--trials` set how many, `--parallel` how many at a time.
- **This has not been tried with a live model yet.** The scripted model shows how the machinery works, not how much a
  real model would learn.
