"""PR hygiene (ported from PPMA's scripts/ci_hygiene.py): the rules a PR's metadata and file
list must keep. Standard library only.

Errors (fail the check):
- the PR body links no issue (``Closes #n`` / ``Fixes owner/repo#n``): issue first, PR next.
  A link to a protected issue does not count;
- the title or body would close a protected issue (``.github/protected-issues.txt``, e.g. the
  pinned #81): GitHub closes it when the PR merges, so write ``Refs #n`` instead. The base
  branch's list is enforced (the PR's copy can only add to it), and a missing or broken list
  fails the check;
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
import base64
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

# A keyword, an optional colon, then #n, owner/repo#n or the issue's URL. Groups: the URL's
# owner/repo, the short form's owner/repo (both None for a bare #n), the number.
_REF = (
    r":?\s+(?:https?://github\.com/([\w.-]+/[\w.-]+)/issues/|(?:([\w.-]+/[\w.-]+))?#)(\d+)\b"
)
_CLOSE = r"close[sd]?|fix(?:e[sd])?|resolve[sd]?"  # GitHub's closing keywords
ISSUE_LINK = re.compile(rf"\b(?:{_CLOSE}|part of|refs?){_REF}", re.IGNORECASE)
CLOSING = re.compile(rf"\b(?:{_CLOSE}){_REF}", re.IGNORECASE)
UNPROTECT = re.compile(r"\bunprotect\s+#(\d+)\b", re.IGNORECASE)
PROTECTED_PATH = ".github/protected-issues.txt"
PROTECTED_FILE = ROOT / PROTECTED_PATH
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


def parse_protected(text: str, source: str) -> frozenset[int]:
    """The issue numbers in a protected list: one per line, ``#`` starts a comment. A line that
    is not a number fails the check: a broken list must not quietly protect nothing. So does
    ``#82``, which would otherwise read as a comment and protect nothing."""
    numbers = set()
    for lineno, line in enumerate(text.splitlines(), 1):
        if re.match(r"\s*#\s*\d", line):
            raise SystemExit(
                f"hygiene: {source}:{lineno}: write the issue number without `#` (a leading `#` "
                "starts a comment)"
            )
        entry = line.split("#", 1)[0].strip()
        if not entry:
            continue
        if not entry.isdigit():
            raise SystemExit(f"hygiene: {source}:{lineno}: {entry!r} is not an issue number")
        numbers.add(int(entry))
    return frozenset(numbers)


def protected_issues(path: Path = PROTECTED_FILE) -> frozenset[int]:
    """The issue numbers that must stay open, from ``path``; a missing list fails closed."""
    if not path.exists():
        raise SystemExit(f"hygiene: {path} is missing, so no issue is protected")
    return parse_protected(path.read_text(encoding="utf-8"), str(path))


def enforced_protected(
    base_text: str | None,
    base: str,
    changed: list[str],
    tree: Path = PROTECTED_FILE,
    added: frozenset[str] = frozenset(),
) -> tuple[frozenset[int], frozenset[int]]:
    """The issues the check enforces, and the base's issues the PR's copy drops. The base's list
    counts, so a PR cannot lift its own protection; the PR's copy adds to it (and stands alone
    while the base has none). Neither exists: fail closed. Only a PR that changes the list can
    drop an entry: a branch that predates an entry the base added has not removed it. In CI the
    tree is the PR's merge commit, which holds the base's newer entries; a local run on a stale
    head can still report one, and the error says to merge the base first. No base list while
    the PR changes one it did not add means the base's could not be read: fail closed, since
    the tree alone would let the PR drop an entry unseen. ``added``: paths the PR creates."""
    if base_text is None and PROTECTED_PATH in changed and PROTECTED_PATH not in added:
        raise SystemExit(
            f"hygiene: could not read {PROTECTED_PATH} on {base}, and this PR changes it"
        )
    if base_text is None and not tree.exists():
        raise SystemExit(f"hygiene: no {PROTECTED_PATH} on {base} or in the tree")
    on_base = parse_protected(base_text, f"{base}:{PROTECTED_PATH}") if base_text else frozenset()
    in_tree = protected_issues(tree) if tree.exists() else frozenset()
    dropped = on_base - in_tree if PROTECTED_PATH in changed else frozenset()
    return on_base | in_tree, dropped


def base_protected(base: str, pr: int | None) -> str | None:
    """The protected list on the base branch (None when the base has none yet). With ``--pr``
    it comes from the contents API, else from ``git show``. The PR's own copy can add issues
    but never drop one the base protects (see ``main``)."""
    if pr is not None:
        token, repo = os.environ.get("GH_TOKEN"), os.environ.get("GITHUB_REPOSITORY")
        if not token or not repo:
            raise SystemExit("hygiene: --pr needs GH_TOKEN and GITHUB_REPOSITORY")
        api = os.environ.get("GITHUB_API_URL", "https://api.github.com").rstrip("/")
        ref = base.removeprefix("origin/")
        url = f"{api}/repos/{repo}/contents/{PROTECTED_PATH}?ref={ref}"
        body, _ = api_get(url, token, missing_ok=True)
        if not body:
            return None
        return base64.b64decode(json.loads(body)["content"]).decode("utf-8")
    result = subprocess.run(
        ["git", "show", f"{base}:{PROTECTED_PATH}"],
        cwd=ROOT,
        capture_output=True,
        text=True,
        check=False,
    )
    return result.stdout if result.returncode == 0 else None


@dataclass
class Report:
    """What the hygiene check found."""

    errors: list[str] = field(default_factory=list)
    warnings: list[str] = field(default_factory=list)


def _ours(match: re.Match[str], repo: str | None) -> bool:
    """Whether a reference names this repo's issue: a bare #n, or owner/repo equal to ``repo``
    (any owner/repo counts when ``repo`` is unknown)."""
    named = match.group(1) or match.group(2)
    return not named or not repo or named.lower() == repo.lower()


def check(
    title: str,
    body: str,
    changed: list[str],
    protected: frozenset[int] | None = None,
    dropped: frozenset[int] = frozenset(),
    repo: str | None = None,
) -> Report:
    """Apply every rule to one PR's title, body and changed paths. ``dropped``: protected issues
    the PR removes from the list; ``repo``: this repository's owner/name."""
    protected = protected_issues() if protected is None else protected
    report = Report()
    # Any issue link counts except one to our own protected issue (another repo's #81 counts).
    links = ISSUE_LINK.finditer(body or "")
    if not any(int(m.group(3)) not in protected or not _ours(m, repo) for m in links):
        report.errors.append(
            "The PR body links no issue. Add `Closes #n` (or `Part of #n`): issue first, PR next."
            + (" A link to a protected issue does not count." if protected else "")
        )
    closing = sorted(
        {int(m.group(3)) for m in CLOSING.finditer(f"{title}\n{body or ''}") if _ours(m, repo)}
        & protected
    )
    for number in closing:
        report.errors.append(
            f"The PR would close #{number}, which must stay open "
            f"(`.github/protected-issues.txt`). Write `Refs #{number}` instead of a closing "
            "keyword (close/fix/resolve) before it."
        )
    unprotect = {int(m.group(1)) for m in UNPROTECT.finditer(body or "")}
    for number in sorted(dropped - unprotect):
        report.errors.append(
            f"The PR removes #{number} from `.github/protected-issues.txt`, so it could close "
            "later. If the base added it after this branch started, merge the base branch and "
            f"run again; if the removal is intended, say so in the body: `Unprotect #{number}`."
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


def changed_files(base: str, only: str = "") -> list[str]:
    """Paths changed on this branch since it left ``base`` (three-dot diff); ``only`` is a
    ``--diff-filter`` (``A``: the paths it adds)."""
    result = subprocess.run(
        ["git", "diff", "--name-only", *([f"--diff-filter={only}"] if only else []),
         f"{base}...HEAD"],
        cwd=ROOT,
        capture_output=True,
        text=True,
        check=False,
    )
    if result.returncode != 0:
        raise SystemExit(f"hygiene: git diff {base}...HEAD failed: {result.stderr.strip()}")
    return [line for line in result.stdout.splitlines() if line]


def api_get(url: str, token: str, missing_ok: bool = False) -> tuple[bytes, str]:
    """GET ``url`` with a bounded timeout and retries; the body and the ``Link`` header.
    With ``missing_ok`` a 404 returns an empty body instead of failing."""
    request = urllib.request.Request(url)
    request.add_header("Accept", "application/vnd.github+json")
    request.add_header("Authorization", f"Bearer {token}")
    request.add_header("X-GitHub-Api-Version", "2022-11-28")
    for attempt in range(1, ATTEMPTS + 1):
        try:
            with urllib.request.urlopen(request, timeout=TIMEOUT_S) as response:
                return response.read(), response.headers.get("Link") or ""
        except urllib.error.HTTPError as exc:
            if missing_ok and exc.code == 404:
                return b"", ""
            if (exc.code < 500 and exc.code != 429) or attempt == ATTEMPTS:
                raise SystemExit(f"hygiene: GET {url}: HTTP {exc.code}") from exc
        except (urllib.error.URLError, OSError, http.client.HTTPException) as exc:
            if attempt == ATTEMPTS:
                raise SystemExit(f"hygiene: GET {url}: {exc}") from exc
        time.sleep(2**attempt)
    raise AssertionError("unreachable")


def pr_files(
    pr: int,
    get: Callable[[str], tuple[bytes, str]],
    base: str,
    repo: str,
    added: set[str] | None = None,
) -> list[str]:
    """Paths the PR changes, from every page of ``pulls/N/files``. A rename lists both names,
    so moving a CI-sensitive file out of its place still warns. ``added`` collects the paths
    the PR creates."""
    url: str | None = f"{base.rstrip('/')}/repos/{repo}/pulls/{pr}/files?per_page={PER_PAGE}"
    paths: list[str] = []
    while url:
        body, link = get(url)
        for item in json.loads(body):
            paths.append(item["filename"])
            if added is not None and item.get("status") == "added":
                added.add(item["filename"])
            if item.get("previous_filename"):
                paths.append(item["previous_filename"])
        found = _NEXT.search(link)
        url = found.group(1) if found else None
    return paths


def _api_files(pr: int, added: set[str]) -> list[str]:
    token = os.environ.get("GH_TOKEN")
    repo = os.environ.get("GITHUB_REPOSITORY")
    if not token or not repo:
        raise SystemExit("hygiene: --pr needs GH_TOKEN and GITHUB_REPOSITORY")
    base = os.environ.get("GITHUB_API_URL", "https://api.github.com")
    return pr_files(pr, lambda url: api_get(url, token), base, repo, added)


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
    added: set[str] = set()
    if args.pr is not None:
        changed = _api_files(args.pr, added)
    else:
        changed, added = changed_files(base), set(changed_files(base, only="A"))
    protected, dropped = enforced_protected(
        base_protected(base, args.pr), base, changed, added=frozenset(added)
    )
    report = check(title, body, changed, protected, dropped, os.environ.get("GITHUB_REPOSITORY"))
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
