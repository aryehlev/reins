"""The rules of the search: what a change may touch, which version is kept, and where to go on.

They keep the search from fooling itself. README.md says which paper each of them comes from.
"""

import math
from dataclasses import dataclass, field

# The parts of a harness that a change can touch.
KINDS = ("loop", "prompt", "knowledge")


def kind_of(path: str) -> str:
    return {"prompt.md": "prompt", "knowledge.md": "knowledge"}.get(path, "loop")


@dataclass
class Outcome:
    """What came of running a version on one project, once or more."""

    runs: int = 0
    solved: int = 0
    tokens: int = 0
    problem: str = ""  # of a run that did not solve it

    @property
    def reliable(self) -> bool:
        """Whether most of the runs solved it."""
        return 2 * self.solved > self.runs


@dataclass
class Score:
    """What came of running a version on some projects."""

    projects: dict[str, Outcome] = field(default_factory=dict)

    def add(self, project: str, outcome: Outcome) -> None:
        total = self.projects.setdefault(project, Outcome())
        total.runs += outcome.runs
        total.solved += outcome.solved
        total.tokens += outcome.tokens
        total.problem = outcome.problem or total.problem

    def _per_run(self, member: str) -> float:
        runs = sum(outcome.runs for outcome in self.projects.values())
        return sum(getattr(outcome, member) for outcome in self.projects.values()) / max(1, runs)

    @property
    def rate(self) -> float:
        """The share of the runs that solved their project."""
        return self._per_run("solved")

    @property
    def tokens(self) -> float:
        return self._per_run("tokens")

    def compare(self, other: "Score") -> tuple[list[str], list[str]]:
        """The projects that this version solves in most of its runs and the other does not, and the reverse."""
        changed = [name for name in self.projects if self.projects[name].reliable != other.projects[name].reliable]
        gained = [name for name in changed if self.projects[name].reliable]
        return gained, [name for name in changed if name not in gained]

    def growth(self, other: "Score") -> float:
        """How many more tokens it takes than the other, as a fraction."""
        return self.tokens / other.tokens - 1 if other.tokens else 0.0

    def __str__(self) -> str:
        return f"{self.rate * len(self.projects):.3g} of {len(self.projects)}"


@dataclass
class Noise:
    """How far measurements of one version are apart. A smaller difference says nothing."""

    rate: float = 0.0
    tokens: float = 0.0  # as a fraction, like growth

    @staticmethod
    def of(scores: list[Score]) -> "Noise":
        rates, tokens = [score.rate for score in scores], [score.tokens for score in scores]
        return Noise(max(rates) - min(rates), max(tokens) / min(tokens) - 1 if min(tokens) else 0.0)


@dataclass
class Edit:
    """What is known about one kind of change in a version that was measured."""

    round: int
    kind: str
    why: str
    gain: float
    growth: float
    verdict: str
    kept: bool


def verdict(gain: float, noise: Noise, kinds: int) -> str:
    """What a measurement shows about one kind of change: nothing certain when others were made with it."""
    if kinds > 1:
        return "confounded"
    return "helped" if exceeds(gain, noise.rate) else "hurt" if exceeds(-gain, noise.rate) else "no effect"


def exceeds(value: float, bound: float) -> bool:
    return value > bound + 1e-9


@dataclass(frozen=True)
class Limits:
    """The names in brackets are those of the RRSI paper."""

    rounds: int = 6             # of changes, at most [T]
    max_files: int = 3          # that a change may touch in the first round [b_max]
    stall: int = 3              # rounds without progress before the search tries something else [w]
    prune: int = 4              # rounds without a gain before a kind of change should go [n_prune]
    free_growth: float = 0.1    # more tokens that any gain may cost [beta_0]
    growth_per_project: float = 1.5  # and more for each project that it solves more [beta_1]

    def files(self, round: int) -> int:
        """How many files a change may touch: fewer in later rounds, when it has to be clear what a gain came from.
        Rounds count from 0."""
        share = (1 + math.cos(math.pi * round / self.rounds)) / 2
        return math.ceil(1 + (self.max_files - 1) * share - 1e-9)

    def useless(self, change: Score, base: Score, noise: Noise) -> str:
        """Why a change by itself is not worth a merge, or ""."""
        gained, lost = change.compare(base)
        if not change.tokens:
            return "it never asked the model"
        saves = change.rate > 0 and not lost and exceeds(-change.growth(base), noise.tokens)
        return "" if gained or saves else "it does not help"

    def refusal(self, version: Score, current: Score, best: float, noise: Noise) -> str:
        """Why a version may not replace the current one, or "". ``best`` is the best rate so far."""
        gain, growth = version.rate - current.rate, version.growth(current)
        if not version.tokens:
            return "it never asked the model"
        if not version.rate:
            return "it solves nothing"
        if exceeds(best - noise.rate, version.rate):
            return "it solves less than the best version"
        if exceeds(gain, noise.rate):
            price = self.free_growth + self.growth_per_project * gain * len(version.projects)
            return "the gain is not worth the tokens" if exceeds(growth, price) else ""
        return "" if exceeds(-growth, noise.tokens) else "it solves no more, and saves no tokens"

    def stalled(self, rates: list[float], noise: Noise) -> bool:
        """Whether the last rounds brought nothing. ``rates`` has the rate before each round and after the last."""
        return len(rates) > self.stall and not exceeds(rates[-1] - rates[-1 - self.stall], noise.rate)

    def review(self, history: list[Edit], round: int) -> tuple[list[str], list[str]]:
        """The kinds of change that were never measured, and those that brought nothing for many rounds."""
        untried, useless = [], []
        for kind in KINDS:
            edits = [edit for edit in history if edit.kind == kind]
            if not edits:
                untried.append(kind)
            elif round - edits[0].round >= self.prune:
                if not any(edit.gain > 0 and round - edit.round <= self.prune for edit in edits):
                    useless.append(kind)
        return untried, useless


def pick(versions: list, random) -> object:
    """The version to go on from after a stall: likely one that solves much and was not worked on often."""
    return max(versions, key=lambda version: random.betavariate(
        1 + version.score.rate, 1 + (1 - version.score.rate) + version.refined))
