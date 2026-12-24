"""The merger: merge every PR with a green ``merge-gate``, oldest first (ported from PPMA's
scripts/ci_merge.py).

Runs as the ``merge`` job of ``.github/workflows/gate-queue.yml`` (main's code, a GitHub-hosted
``ubuntu-24.04`` runner) after every gate event, on the 15-minute sweep and on a dispatch, from the fetched
scripts' root: ``python3 -m scripts.ci_merge [--dry-run]``. Standard library only; the rules that
decide what counts as a green tier 1 come from ``scripts/ci_gate.py``.

``merge-gate`` judges a PR's own change, so ``main`` moving does not make it stale: a PR does not
have to be up to date with ``main`` to merge, and the merger never updates a branch. A textual
conflict blocks itself (GitHub refuses the merge); a semantic one (each PR passes alone, the two
together do not) can break ``main``, which the next CI run on ``main`` reports.

One run looks at every open PR into ``main``; the job's concurrency group keeps runs one at a time:

- a PR is **eligible** when it is not a draft, has no ``pr/hold`` label, does not conflict with
  its base and its author is trusted (``OWNER``, ``MEMBER`` or ``COLLABORATOR``); what it changes
  does not matter. An outsider's PR is merged by a person, never by this queue, except the narrow
  public-docs route (whitelisted docs, maintainer scope label, clean fork review, CI and merge-tree
  checks), which runs after every internal merge and is rechecked at merge time;
- **merge**: every eligible PR whose head has a green ``merge-gate`` is merged with a merge commit,
  oldest first, each pinned to its head (a push in between fails that merge). A green gate counts
  only while every tier-1 check (``REQUIRED_CHECKS``) still passes on the head: a tier-1 run that
  starts again on a green head (a re-run, a hygiene re-check after an edit) no longer sets the gate
  pending, so the merger reads the checks itself. A PR that an earlier merge of the same run put in
  conflict is refused by GitHub and skipped; the next run reports the conflict;
- **conflict**: a PR (not a draft, no ``pr/hold``) that conflicts with ``main`` runs no tier 1 at
  all (GitHub starts no ``pull_request`` workflow for it), so it gets one comment per head asking
  for ``main`` to be merged in, whatever its gate says.

A merge with the workflow's token starts no push workflow on ``main`` (so no CI run there); a
merge with the merge token (``TWEAKIE_MERGE_TOKEN``, ``MERGE_WITH_TOKEN``) does start them. The
workflow token cannot be counted on for a PR that changes ``.github/workflows/``: it merged #42,
but GitHub refused #66 for want of the ``workflows`` permission (#98). When GitHub refuses a
merge, the refusal is commented once per head and a person merges.

``--dry-run`` reads everything and prints the steps it would take, writing nothing. ``plan`` is a
pure function of the PRs' facts, so the rules are tested without GitHub.
"""

from __future__ import annotations

import argparse
import os
import sys
import urllib.error
import urllib.parse
from dataclasses import dataclass
from typing import Any

from scripts.ci_gate import (
    CONTEXT,
    DOCS_LABEL,
    HOLD,
    HOLD_NAMES,
    LEGACY_OVERRIDE_SUCCESS,
    LINKED_ISSUE,
    TRUSTED_AUTHORS,
    GitHub,
    docs_scope_problems,
    external_ci_definition_problem,
    fork_review_problems,
    is_trusted,
    low_risk_docs_problems,
    tier1_problems,
    tier1_workflow_problems,
    verify_merge_tree,
)

BASE = "main"
CONFLICT_MARK = "<!-- ci-merge:conflict sha={sha} -->"
REFUSED_MARK = "<!-- ci-merge:refused-{action} sha={sha} -->"


@dataclass(frozen=True)
class Pull:
    """The facts about one open PR that the queue decides on."""

    number: int
    sha: str
    labels: frozenset[str]
    draft: bool
    gate: str
    """``merge-gate`` on the head: success, pending, failure, error, or missing."""
    conflicts: bool = False
    trusted: bool = True
    """An outsider's PR is merged by a person, never by this queue."""
    docs_eligible: bool = False
    """An external PR on the narrow docs whitelist with a current maintainer scope confirmation."""

    def blocked(self) -> str | None:
        """Why the merger leaves this PR alone, or ``None`` when it is eligible."""
        if self.draft:
            return "draft"
        if HOLD_NAMES & self.labels:
            return f"`{HOLD}`"
        if self.conflicts:
            return "conflicts with main"
        if not self.trusted and not self.docs_eligible:
            return "external author: a person merges"
        return None


@dataclass(frozen=True)
class Step:
    """One thing the merger does: ``merge`` or ``conflict``."""

    action: str
    number: int
    sha: str
    reason: str
    docs: bool = False
    """The external narrow-docs route; internal merges always go first."""


def plan(pulls: list[Pull]) -> list[Step]:
    """The steps of one run, in order; see the module docstring."""
    ordered = sorted(pulls, key=lambda p: p.number)
    steps = [
        Step("conflict", pull.number, pull.sha, "conflicts with main")
        for pull in ordered
        if pull.conflicts and not pull.draft and not HOLD_NAMES & pull.labels
    ]
    internal = [
        pull
        for pull in ordered
        if pull.trusted and pull.blocked() is None and pull.gate == "success"
    ]
    external_docs = [
        pull
        for pull in ordered
        if not pull.trusted
        and pull.docs_eligible
        and pull.blocked() is None
        and pull.gate == "success"
    ]
    for pull in internal + external_docs:
        steps.append(
            Step(
                "merge",
                pull.number,
                pull.sha,
                f"`{CONTEXT}` green",
                docs=not pull.trusted,
            )
        )
    return steps


def gate_state(gh: GitHub, sha: str) -> str:
    """``merge-gate``'s newest state on ``sha`` (``missing`` when it has none).

    The combined status lists one status per context, but the newest is picked by time anyway, so
    a stale ``success`` can never outrank a later ``pending`` or ``failure``. A legacy success
    the removed ``ready`` override posted reads as ``pending`` (ADR-0015).
    """
    data = gh.call("GET", f"/commits/{sha}/status?per_page=100") or {}
    found = [s for s in data.get("statuses") or [] if s.get("context") == CONTEXT]
    if not found:
        return "missing"
    newest = max(found, key=lambda s: str(s.get("updated_at") or s.get("created_at") or ""))
    state = str(newest.get("state") or "missing")
    if state == "success" and str(newest.get("description") or "") == LEGACY_OVERRIDE_SUCCESS:
        return "pending"
    return state


def _tier1_problems(checks: GitHub, sha: str, required: list[str]) -> list[str]:
    """Recheck whole workflows too: Rust may have no aggregate check yet."""
    return tier1_problems(checks.check_runs(sha), required) + tier1_workflow_problems(checks, sha)


def external_docs_problems(
    gh: GitHub,
    pull: dict[str, Any],
    files: list[dict[str, Any]],
    statuses: GitHub | None = None,
) -> str:
    """Why an external PR may not use the narrow docs auto-merge route ("" when it may).

    ``statuses`` is the reader client: the merge token may lack commit-statuses read.
    """
    number = int(pull["number"])
    sha = str((pull.get("head") or {}).get("sha") or "")
    base = pull.get("base") or {}
    labels = {label.get("name") for label in pull.get("labels") or []}
    if is_trusted(pull):
        return "not an external PR"
    if DOCS_LABEL not in labels:
        return f"no `{DOCS_LABEL}` scope confirmation"
    if pull.get("state", "open") != "open":
        return "the PR is not open"
    if pull.get("draft"):
        return "the PR is a draft"
    if base.get("ref") != BASE:
        return f"the base is not `{BASE}`"
    if HOLD_NAMES & labels:
        return f"`{HOLD}`"
    if pull.get("mergeable") is not True:
        return "GitHub does not report the PR mergeable"
    if not LINKED_ISSUE.search(str(pull.get("body") or "")):
        return "no linked issue (Closes #N or Refs #N)"
    ci_problem = external_ci_definition_problem(gh, pull, files)
    if ci_problem:
        return ci_problem
    docs = low_risk_docs_problems(files)
    if docs:
        return docs
    scope = docs_scope_problems(gh, pull, files, statuses=statuses)
    if scope:
        return scope[0]
    tree = verify_merge_tree(gh, pull, files)
    if tree:
        return tree
    review = fork_review_problems(gh, pull, files, statuses=statuses)
    if review:
        return review[0]
    try:
        if gh.main_sha() != str(base.get("sha") or ""):
            return "base is not current main"
        if gh.open_pulls_with_head(sha) != [number]:
            return "head is shared with another open PR"
    except (urllib.error.URLError, TimeoutError) as exc:
        print(f"::warning::external docs facts for #{number} unreadable: {exc}")
        return "base or head could not be verified"
    return ""


def still_mergeable(
    gh: GitHub,
    number: int,
    sha: str,
    *,
    required: list[str] | None = None,
    checks: GitHub | None = None,
    docs: bool = False,
) -> str | None:
    """Why a PR planned for merging may no longer merge (``None`` when it still may).

    One run merges several PRs, so the snapshot ``facts`` read can be old by the time a later
    PR's turn comes. Any of these since then stops that merge: a ``pr/hold`` or a draft conversion,
    a base other than ``main``, a new push, a gate that is no longer green, or a ``required`` tier-1
    check on the head that is running again or failed (the gate and the check runs are read with
    ``checks``, as ``facts`` does). An external narrow-docs merge also rechecks every docs-route
    fact at merge time.
    """
    checks = checks or gh
    pull = gh.call("GET", f"/pulls/{number}") or {}
    labels = {label.get("name") for label in pull.get("labels") or []}
    if pull.get("state", "open") != "open":
        return "no longer open"
    if (pull.get("base") or {}).get("ref", BASE) != BASE:
        return f"its base is no longer `{BASE}`"
    if pull.get("draft"):
        return "a draft now"
    if HOLD_NAMES & set(labels):
        return f"`{HOLD}` added"
    if (pull.get("head") or {}).get("sha", sha) != sha:
        return "pushed since"
    gate = gate_state(checks, sha)
    if gate != "success":
        return f"`{CONTEXT}` is {gate} now"
    problems = _tier1_problems(checks, sha, required) if required else []
    if problems:
        return problems[0]
    if docs:
        files = gh.pull_files(number)
        docs_problem = external_docs_problems(gh, pull, files, statuses=checks)
        if docs_problem:
            return docs_problem
    return None


def facts(gh: GitHub, required: list[str], checks: GitHub | None = None) -> list[Pull]:
    """The open PRs into ``main``, with what ``plan`` needs (drafts and ``pr/hold`` read cheaply).

    A green ``merge-gate`` reads as ``pending`` while a ``required`` tier-1 check on the head is
    running again or did not pass: ``revoke`` only reacts to a run that ended without success.
    ``checks`` reads the ``merge-gate`` status, the check runs and their workflows (the workflow's
    token, which has ``statuses: read``, ``checks: read`` and ``actions: read``; the merge token is
    granted neither the Commit statuses nor the Checks permission, #112); ``gh`` when not given.
    """
    checks = checks or gh
    pulls: list[Pull] = []
    for item in gh.pages(f"/pulls?state=open&base={BASE}"):
        number, sha = int(item["number"]), str(item["head"]["sha"])
        labels = frozenset(label["name"] for label in item.get("labels", []))
        trusted = str(item.get("author_association") or "") in TRUSTED_AUTHORS
        if item.get("draft") or HOLD_NAMES & labels:
            pulls.append(
                Pull(number, sha, labels, bool(item.get("draft")), "skipped", trusted=trusted)
            )
            continue
        gate = gate_state(checks, sha)
        if gate == "success" and _tier1_problems(checks, sha, required):
            gate = "pending"
        if gate != "success":
            # One read, no wait: a conflict stops tier 1 itself, so it is reported either way.
            detail = gh.call("GET", f"/pulls/{number}") or {}
            conflicts = detail.get("mergeable") is False
            pulls.append(
                Pull(number, sha, labels, False, gate, conflicts=conflicts, trusted=trusted)
            )
            continue
        pull = gh.pull(number)
        docs_eligible = False
        if not trusted and DOCS_LABEL in labels:
            try:
                files = gh.pull_files(number)
                docs_eligible = external_docs_problems(gh, pull, files, statuses=checks) == ""
            except Exception as exc:
                # An external docs check failure must never change internal PRs or the sweep.
                print(
                    f"::warning::external docs eligibility for #{number} failed: "
                    f"{type(exc).__name__}: {str(exc)[:160]}"
                )
        pulls.append(
            Pull(
                number,
                sha,
                labels,
                False,
                gate,
                conflicts=pull.get("mergeable") is False,
                trusted=trusted,
                docs_eligible=docs_eligible,
            )
        )
    return pulls


def _commented(gh: GitHub, number: int, mark: str) -> bool:
    return any(mark in str(c.get("body") or "") for c in gh.pages(f"/issues/{number}/comments"))


def _comment_once(gh: GitHub, number: int, mark: str, text: str) -> None:
    """Comment ``text`` with ``mark`` unless a comment with ``mark`` is already there."""
    if not _commented(gh, number, mark):
        gh.comment(number, f"{text}\n\n{mark}")


def apply(
    gh: GitHub,
    steps: list[Step],
    run_url: str,
    *,
    required: list[str] | None = None,
    checks: GitHub | None = None,
) -> None:
    """Take the planned steps; a refused merge is commented once per head, not raised.

    A merge that an earlier merge of the run put in conflict (GitHub: not mergeable) or whose head
    moved (409) is skipped quietly: the next run sees the conflict, or the new head is judged again.

    Each merge first re-reads its PR (``still_mergeable``), so a ``pr/hold`` added while the run
    merges earlier PRs still stops it.
    """
    failed_rechecks: list[int] = []
    for step in steps:
        n = step.number
        if step.action == "merge":
            try:
                if step.docs:
                    why = still_mergeable(
                        gh, n, step.sha, required=required, checks=checks, docs=True
                    )
                else:
                    why = still_mergeable(
                        gh, n, step.sha, required=required, checks=checks
                    )
            except Exception as exc:
                if step.docs:
                    print(
                        f"merge: #{n} external docs skipped (re-check failed: "
                        f"{type(exc).__name__}: {str(exc)[:180]})"
                    )
                    continue
                # Fail closed for this candidate while processing later PRs. Record a
                # nonzero job outcome below: repeated auth/API failures must never look
                # like a healthy, successful merge sweep.
                failed_rechecks.append(n)
                print(
                    f"merge: #{n} skipped (eligibility re-check failed: "
                    f"{type(exc).__name__}: {str(exc)[:180]})"
                )
                continue
            if why:
                print(f"merge: #{n} skipped ({why})")
                continue
            try:
                gh.call("PUT", f"/pulls/{n}/merge", {"merge_method": "merge", "sha": step.sha})
            except urllib.error.HTTPError as exc:
                reason = _reason(exc)
                if exc.code == 409 or "not mergeable" in reason.lower():
                    print(f"merge: #{n} skipped ({exc.code}: {reason})")
                    continue
                _comment_once(
                    gh,
                    n,
                    REFUSED_MARK.format(action="merge", sha=step.sha),
                    f"The merger could not merge `{step.sha[:7]}` ({exc.code}: {reason}). "
                    f"A person merges it by hand while `{CONTEXT}` is green. [Run]({run_url})",
                )
                continue
        elif step.action == "conflict":
            _comment_once(
                gh,
                n,
                CONFLICT_MARK.format(sha=step.sha),
                f"This PR conflicts with `{BASE}`, so GitHub runs none of its `pull_request` "
                f"checks (tier 1) and nothing can pass it. Merge `{BASE}` into the branch and "
                f"resolve the conflict. [Run]({run_url})",
            )
    if failed_rechecks:
        # Other eligible PRs were processed. Report the errors after the loop so an
        # expired token/outage cannot yield green.
        failed = ", ".join(f"#{number}" for number in failed_rechecks)
        raise RuntimeError(f"merge: eligibility re-check failed for {failed}; job is not green")


def _reason(exc: urllib.error.HTTPError) -> str:
    try:
        return str(exc.read().decode("utf-8", "replace"))[:200]
    except Exception:  # the reason is only for the comment
        return str(exc.reason)


def hold_label_exists(gh: GitHub) -> bool:
    """Whether the repository has a label that stops the merger (``HOLD`` or its legacy name).

    With none, nobody can hold a PR, so a green one would merge whatever a person intended. Only a
    404 means "missing"; any other error is raised.
    """
    for name in (HOLD, *sorted(HOLD_NAMES - {HOLD})):
        try:
            gh.call("GET", f"/labels/{urllib.parse.quote(name, safe='')}")
        except urllib.error.HTTPError as exc:
            if exc.code == 404:
                continue
            raise
        return True
    return False


def main(argv: list[str] | None = None) -> int:
    """Entry point for the gate workflow's ``merge`` job."""
    parser = argparse.ArgumentParser(prog="ci_merge", description="merge green PRs, oldest first")
    parser.add_argument("--dry-run", action="store_true", help="print the steps, write nothing")
    args = parser.parse_args(argv)
    gh = GitHub(os.environ["GITHUB_REPOSITORY"], os.environ["GITHUB_TOKEN"])
    server = os.environ.get("GITHUB_SERVER_URL", "https://github.com")
    run_url = f"{server}/{gh.repo}/actions/runs/{os.environ.get('GITHUB_RUN_ID', '')}"
    # ``MERGE_WITH_TOKEN`` tells which token the workflow chose; a merge with the merge token
    # starts push workflows on ``main``, a merge with the workflow token does not.
    _merge_token = os.environ.get("MERGE_WITH_TOKEN") == "true"
    required = [c for c in os.environ.get("REQUIRED_CHECKS", "check").split(",") if c]
    if not hold_label_exists(gh):
        print(
            f"::error::the repository has no `{HOLD}` (or legacy) label: merging is stopped"
        )
        return 1
    reader = os.environ.get("CHECKS_TOKEN")
    checks = GitHub(gh.repo, reader) if reader else gh
    steps = plan(facts(gh, required, checks))
    for step in steps:
        print(
            f"{'would ' if args.dry_run else ''}{step.action} #{step.number} "
            f"({step.sha[:7]}): {step.reason}"
        )
    if not steps:
        print("merge: nothing to do")
    if not args.dry_run:
        apply(gh, steps, run_url, required=required, checks=checks)
    return 0


if __name__ == "__main__":
    sys.exit(main())
