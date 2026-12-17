---
name: review
description: Adversarial cross-model or fresh-context code review of a diff or feature before shipping. Inspects real files, tests and surviving paths rather than self-narration, returning grounded findings only.
---

# Adversarial code review

Review the actual change on disk and in git, never just the author's summary.
Prefer a different model family than the one that wrote the code when a review
alias is configured in `~/.elmee/models.json`; otherwise use a fresh subagent
with the `research` role so confirmation bias does not travel with the
conversation history.

## 1. Gather ground truth first

Collect the diff and the status of the tree before forming an opinion:

```sh
git status --short
git diff --stat
git diff
```

If reviewing a branch or commit range, diff against its base (`git diff main...HEAD`).
Never trust prose claims about what changed or what passed — read the touched
files around each hunk and run the project's verification commands (or inspect
the exact test output).

## 2. Delegate an independent reviewer (preferred)

When `spawn_agent` is available, delegate the review to a fresh read-only agent
(`role: "research"`, and pick a distinct review/frontier `model` alias from the
roster when available). Pass it:

- The exact goal or acceptance criteria (what the change was supposed to achieve).
- The exact commands to inspect the diff (`git diff`, touched paths) and tests.
- The rubric below.

Do not pass your own explanation of why the code is right — let the reviewer
read the code cold.

## 3. Review rubric

Check every changed hunk for concrete defects:

1. **Correctness & edge cases**: off-by-one errors, empty/invalid inputs,
   concurrency or partial-failure races, silent truncation, error swallowing.
2. **Surviving paths**: when a guard or early return rejects bad input, trace
   what still reaches the sink. Does a sibling code path bypass the guard?
3. **Requirement completeness**: compare the diff against every asked item.
   Are there half-wired features, dead code, missing tests or stale docs?
4. **Minimalism & invariants**: does the change keep dependencies narrow,
   avoid compatibility shims, and preserve the repository's documented
   invariants?

## 4. Report format

Return **findings only** (or `No blocking findings.` plus any residual risk /
untested surface). Every finding must cite:

- Severity (`blocker`, `major`, `minor`)
- Live `path:line` and symbol name verified in the current file
- Concrete failure mode or violated invariant
- Minimal fix

Do not pad with praise, restatements of the diff, or speculative style nits.
