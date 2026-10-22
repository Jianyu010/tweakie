"""PR hygiene (ported from PPMA's scripts/ci_hygiene.py): the rules a PR's metadata and file
list must keep. Standard library only.

Errors (fail the check):
- the PR body links no issue (``Closes #n`` / ``Fixes owner/repo#n``): issue first, PR next.
  A link to a protected issue does not count;
- the title or body would close a protected issue (``.github/protected-issues.txt``, e.g. the
  pinned #81): GitHub closes it when the PR merges, so write ``Refs #n`` instead;
- the title is not a Conventional Commit (``type(scope): summary``, AGENTS.md §10).

Warnings (shown on the PR, never fail):
- CI-sensitive files changed (workflows, Makefile, the CI scripts, the Swift package manifest):
  they decide what the gate runs, so the reviewer reads them first.

In CI it reads the ``pull_request`` event (``GITHUB_EVENT_PATH``). Locally:
``python scripts/ci_hygiene.py --from-gh`` (the current branch's PR via ``gh``), or pass
``--title``/``--body`` yourself. Changed files come from ``git diff <base>...HEAD``, or with
``--pr N`` from the REST API (``pulls/N/files``): CI uses that, since hp-laptop's runners often
reach api.github.com while git over github.com times out (#41). The API needs ``GH_TOKEN``,
``GITHUB_REPOSITORY`` and ``GITHUB_API_URL`` (the defaults in a workflow).
"""

from __future__ import annotations

import argparse
import http.client
import json
import os
import re
import subprocess
import sys
import time
import urllib.error
import urllib.request
from collections.abc import Callable
from dataclasses import dataclass, field
from pathlib import Path

ROOT = Path(__file__).resolve().parent.parent

ISSUE_LINK = re.compile(
    r"\b(?:close[sd]?|fix(?:e[sd])?|resolve[sd]?|part of|refs?)\s+(?:[\w.-]+/[\w.-]+)?#\d+",
    re.IGNORECASE,
)
# GitHub's closing keywords (an optional colon, then #n, owner/repo#n or the issue's URL).
CLOSING = re.compile(
    r"\b(?:close[sd]?|fix(?:e[sd])?|resolve[sd]?):?\s+"
    r"(?:https?://github\.com/[\w.-]+/[\w.-]+/issues/|(?:[\w.-]+/[\w.-]+)?#)(\d+)\b",
    re.IGNORECASE,
)
PROTECTED_FILE = ROOT / ".github" / "protected-issues.txt"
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
ATTEMPTS = 5
TIMEOUT_S = 30
PER_PAGE = 100
_NEXT = re.compile(r'<([^>]+)>;\s*rel="next"')


def protected_issues(path: Path = PROTECTED_FILE) -> frozenset[int]:
    """The issue numbers that must stay open: one per line, ``#`` starts a comment."""
    if not path.exists():
        return frozenset()
    text = path.read_text(encoding="utf-8")
    lines = (line.split("#", 1)[0].strip() for line in text.splitlines())
    return frozenset(int(line) for line in lines if line)


@dataclass
class Report:
    """What the hygiene check found."""

    errors: list[str] = field(default_factory=list)
    warnings: list[str] = field(default_factory=list)


def check(
    title: str, body: str, changed: list[str], protected: frozenset[int] | None = None
) -> Report:
    """Apply every rule to one PR's title, body and changed paths."""
    protected = protected_issues() if protected is None else protected
    report = Report()
    links = (int(m.group(0).rsplit("#", 1)[1]) for m in ISSUE_LINK.finditer(body or ""))
    if not any(n not in protected for n in links):
        report.errors.append(
            "The PR body links no issue. Add `Closes #n` (or `Part of #n`): issue first, PR next."
            + (" A link to a protected issue does not count." if protected else "")
        )
    closing = sorted(
        {int(m.group(1)) for m in CLOSING.finditer(f"{title}\n{body or ''}")} & protected
    )
    for number in closing:
        report.errors.append(
            f"The PR would close #{number}, which must stay open "
            f"(`.github/protected-issues.txt`). Write `Refs #{number}` instead of a closing "
            "keyword (close/fix/resolve) before it."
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


def api_get(url: str, token: str) -> tuple[bytes, str]:
    """GET ``url`` with a bounded timeout and retries; the body and the ``Link`` header."""
    request = urllib.request.Request(url)
    request.add_header("Accept", "application/vnd.github+json")
    request.add_header("Authorization", f"Bearer {token}")
    request.add_header("X-GitHub-Api-Version", "2022-11-28")
    for attempt in range(1, ATTEMPTS + 1):
        try:
            with urllib.request.urlopen(request, timeout=TIMEOUT_S) as response:
                return response.read(), response.headers.get("Link") or ""
        except urllib.error.HTTPError as exc:
            if (exc.code < 500 and exc.code != 429) or attempt == ATTEMPTS:
                raise SystemExit(f"hygiene: GET {url}: HTTP {exc.code}") from exc
        except (urllib.error.URLError, OSError, http.client.HTTPException) as exc:
            if attempt == ATTEMPTS:
                raise SystemExit(f"hygiene: GET {url}: {exc}") from exc
        time.sleep(2**attempt)
    raise AssertionError("unreachable")


def pr_files(
    pr: int, get: Callable[[str], tuple[bytes, str]], base: str, repo: str
) -> list[str]:
    """Paths the PR changes, from every page of ``pulls/N/files``. A rename lists both names,
    so moving a CI-sensitive file out of its place still warns."""
    url: str | None = f"{base.rstrip('/')}/repos/{repo}/pulls/{pr}/files?per_page={PER_PAGE}"
    paths: list[str] = []
    while url:
        body, link = get(url)
        for item in json.loads(body):
            paths.append(item["filename"])
            if item.get("previous_filename"):
                paths.append(item["previous_filename"])
        found = _NEXT.search(link)
        url = found.group(1) if found else None
    return paths


def _api_files(pr: int) -> list[str]:
    token = os.environ.get("GH_TOKEN")
    repo = os.environ.get("GITHUB_REPOSITORY")
    if not token or not repo:
        raise SystemExit("hygiene: --pr needs GH_TOKEN and GITHUB_REPOSITORY")
    base = os.environ.get("GITHUB_API_URL", "https://api.github.com")
    return pr_files(pr, lambda url: api_get(url, token), base, repo)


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
    parser.add_argument("--pr", type=int, help="read changed files from the API, not git")
    args = parser.parse_args(argv)
    if args.title is not None:
        title, body, base = args.title, args.body, args.base
    elif args.from_gh:
        title, body, base = _from_gh()
    elif os.environ.get("GITHUB_EVENT_PATH"):
        title, body, base = _from_event(os.environ["GITHUB_EVENT_PATH"])
    else:
        parser.error("give --title/--body, --from-gh, or run in a pull_request workflow")
    changed = _api_files(args.pr) if args.pr is not None else changed_files(base)
    report = check(title, body, changed)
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
