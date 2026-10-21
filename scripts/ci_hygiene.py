"""PR hygiene (ported from PPMA's scripts/ci_hygiene.py): the rules a PR's metadata and file
list must keep. Standard library only.

Errors (fail the check):
- the PR body links no issue (``Closes #n`` / ``Fixes owner/repo#n``): issue first, PR next;
- the title is not a Conventional Commit (``type(scope): summary``, AGENTS.md §10).

Warnings (shown on the PR, never fail):
- CI-sensitive files changed (workflows, Makefile, the CI scripts, the Swift package manifest):
  they decide what the gate runs, so the reviewer reads them first.

In CI it reads the ``pull_request`` event (``GITHUB_EVENT_PATH``). Locally:
``python scripts/ci_hygiene.py --from-gh`` (the current branch's PR via ``gh``), or pass
``--title``/``--body`` yourself. Changed files come from ``git diff <base>...HEAD``.
"""

from __future__ import annotations

import argparse
import json
import os
import re
import subprocess
import sys
from dataclasses import dataclass, field
from pathlib import Path

ROOT = Path(__file__).resolve().parent.parent

ISSUE_LINK = re.compile(
    r"\b(?:close[sd]?|fix(?:e[sd])?|resolve[sd]?|part of|refs?)\s+(?:[\w.-]+/[\w.-]+)?#\d+",
    re.IGNORECASE,
)
TITLE = re.compile(
    r"^(?:feat|fix|docs|refactor|test|ci|chore)"
    r"(?:\([a-z0-9][a-z0-9,/._-]*\))?!?: \S.*$"
)
CI_SENSITIVE = (
    ".github/",
    "Makefile",
    "scripts/ci_",
    "scripts/sync-labels.sh",
    "Package.swift",
    "Package.resolved",
)


@dataclass
class Report:
    """What the hygiene check found."""

    errors: list[str] = field(default_factory=list)
    warnings: list[str] = field(default_factory=list)


def check(title: str, body: str, changed: list[str]) -> Report:
    """Apply every rule to one PR's title, body and changed paths."""
    report = Report()
    if not ISSUE_LINK.search(body or ""):
        report.errors.append(
            "The PR body links no issue. Add `Closes #n` (or `Part of #n`): issue first, PR next."
        )
    if not TITLE.match(title.strip()):
        report.errors.append(
            f"The title {title!r} is not a Conventional Commit: "
            "`feat|fix|docs|refactor|test|ci|chore(<scope>): summary`."
        )
    sensitive = sorted({p for p in changed if p.startswith(CI_SENSITIVE)})
    if sensitive:
        report.warnings.append(
            "CI-sensitive files changed; they decide what the gate runs, review them first: "
            + ", ".join(sensitive)
        )
    return report


def changed_files(base: str) -> list[str]:
    """Paths changed on this branch since it left ``base`` (three-dot diff)."""
    result = subprocess.run(
        ["git", "diff", "--name-only", f"{base}...HEAD"],
        cwd=ROOT,
        capture_output=True,
        text=True,
        check=False,
    )
    if result.returncode != 0:
        raise SystemExit(f"hygiene: git diff {base}...HEAD failed: {result.stderr.strip()}")
    return [line for line in result.stdout.splitlines() if line]


def _from_event(path: str) -> tuple[str, str, str]:
    event = json.loads(Path(path).read_text(encoding="utf-8"))
    pr = event["pull_request"]
    return pr.get("title") or "", pr.get("body") or "", "origin/" + pr["base"]["ref"]


def _from_gh() -> tuple[str, str, str]:
    result = subprocess.run(
        ["gh", "pr", "view", "--json", "title,body,baseRefName"],
        cwd=ROOT,
        capture_output=True,
        text=True,
        check=False,
    )
    if result.returncode != 0:
        raise SystemExit(f"hygiene: gh pr view failed: {result.stderr.strip()}")
    pr = json.loads(result.stdout)
    return pr["title"], pr["body"], "origin/" + pr["baseRefName"]


def main(argv: list[str] | None = None) -> int:
    """Run the rules for the PR in the event, from gh, or from flags; 1 on any error."""
    parser = argparse.ArgumentParser(prog="ci_hygiene", description="PR hygiene")
    parser.add_argument("--from-gh", action="store_true", help="read the current branch's PR")
    parser.add_argument("--title")
    parser.add_argument("--body", default="")
    parser.add_argument("--base", default="origin/main")
    args = parser.parse_args(argv)
    if args.title is not None:
        title, body, base = args.title, args.body, args.base
    elif args.from_gh:
        title, body, base = _from_gh()
    elif os.environ.get("GITHUB_EVENT_PATH"):
        title, body, base = _from_event(os.environ["GITHUB_EVENT_PATH"])
    else:
        parser.error("give --title/--body, --from-gh, or run in a pull_request workflow")
    report = check(title, body, changed_files(base))
    in_ci = os.environ.get("GITHUB_ACTIONS") == "true"
    for warning in report.warnings:
        print(f"::warning title=PR hygiene::{warning}" if in_ci else f"hygiene: warning: {warning}")
    for error in report.errors:
        print(f"::error title=PR hygiene::{error}" if in_ci else f"hygiene: error: {error}")
    if os.environ.get("GITHUB_STEP_SUMMARY"):
        lines = ["## PR hygiene", ""]
        lines += [f"- ❌ {e}" for e in report.errors] + [f"- ⚠️ {w}" for w in report.warnings]
        lines += ["- ✅ all rules hold"] if not (report.errors or report.warnings) else []
        with open(os.environ["GITHUB_STEP_SUMMARY"], "a", encoding="utf-8") as fh:
            fh.write("\n".join(lines) + "\n")
    if not report.errors:
        print("hygiene: ok" + (f" ({len(report.warnings)} warning(s))" if report.warnings else ""))
    return 1 if report.errors else 0


if __name__ == "__main__":
    sys.exit(main())
