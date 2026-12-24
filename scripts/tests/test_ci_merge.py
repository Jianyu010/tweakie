"""The merger (scripts/ci_merge.py; ported from PPMA)."""

from __future__ import annotations

import io
import urllib.error
from email.message import Message
from pathlib import Path
from typing import Any

import pytest

from scripts import ci_merge
from scripts.ci_gate import HOLD, LEGACY_OVERRIDE_SUCCESS, GitHub
from scripts.ci_merge import Pull, Step, apply, facts, plan

REQUIRED = ["check", "hygiene"]


def _pull(
    number: int,
    *,
    gate: str = "success",
    labels: tuple[str, ...] = (),
    draft: bool = False,
    conflicts: bool = False,
    trusted: bool = True,
) -> Pull:
    return Pull(
        number,
        f"{number:040x}",
        frozenset(labels),
        draft,
        gate,
        conflicts=conflicts,
        trusted=trusted,
    )


def _sha(number: int) -> str:
    return f"{number:040x}"


def _actions(steps: list[Step]) -> list[tuple[str, int]]:
    return [(step.action, step.number) for step in steps]


def test_every_green_pr_merges_oldest_first() -> None:
    """No up-to-date rule: main moving does not make a green gate stale."""
    steps = plan([_pull(9), _pull(5), _pull(7), _pull(6, gate="pending")])
    assert _actions(steps) == [("merge", 5), ("merge", 7), ("merge", 9)]


@pytest.mark.parametrize(
    "pull",
    [
        _pull(5, draft=True),
        _pull(5, labels=(HOLD,)),
        _pull(5, gate="pending"),
        _pull(5, gate="failure"),
        _pull(5, gate="missing"),
        _pull(5, trusted=False),
    ],
)
def test_nothing_happens_to_a_pr_that_may_not_merge(pull: Pull) -> None:
    assert plan([pull]) == []


def test_an_external_pr_is_never_merged_by_the_queue() -> None:
    gh = FakeGitHub([_api_pull(5, author_association="CONTRIBUTOR")])
    (pull,) = facts(gh, REQUIRED)
    assert not pull.trusted
    assert pull.blocked() == "external author: a person merges"
    assert plan([pull]) == []


@pytest.mark.parametrize("association", ["OWNER", "MEMBER", "COLLABORATOR"])
def test_a_trusted_authors_pr_is_merged(association: str) -> None:
    gh = FakeGitHub([_api_pull(5, author_association=association)])
    assert _actions(plan(facts(gh, REQUIRED))) == [("merge", 5)]


@pytest.mark.parametrize("association", ["CONTRIBUTOR", "FIRST_TIME_CONTRIBUTOR", "NONE"])
def test_an_outsiders_pr_is_still_reported_when_it_conflicts(association: str) -> None:
    gh = FakeGitHub([_api_pull(5, author_association=association, conflicts=True)])
    assert _actions(plan(facts(gh, REQUIRED))) == [("conflict", 5)]


def test_a_conflicting_pr_is_reported_never_merged() -> None:
    assert _actions(plan([_pull(5, conflicts=True)])) == [("conflict", 5)]
    assert _actions(plan([_pull(6, gate="pending", conflicts=True)])) == [("conflict", 6)]
    assert plan([_pull(7, conflicts=True, draft=True)]) == []
    assert plan([_pull(7, conflicts=True, labels=(HOLD,))]) == []


class FakeGitHub(GitHub):
    """Canned open PRs; records every write."""

    def __init__(
        self,
        pulls: list[dict[str, Any]],
        *,
        refuse_merge: bytes = b"",
        refuse_status: bool = False,
    ) -> None:
        super().__init__("o/r", "t")
        self.pulls = {int(p["number"]): p for p in pulls}
        self.refuse_merge = refuse_merge  # the 405's body for every merge, when set
        self.refuse_status = refuse_status  # a 403 on commit statuses, like the merge token
        self.comments: dict[int, list[str]] = {}
        self.writes: list[tuple[str, str, Any]] = []

    def call(self, method: str, path: str, body: Any = None) -> Any:
        if method != "GET":
            self.writes.append((method, path, body))
            if path.endswith("/merge") and self.refuse_merge:
                body_ = io.BytesIO(self.refuse_merge)
                raise urllib.error.HTTPError(path, 405, "no", Message(), body_)
            if path.endswith("/comments"):
                number = int(path.split("/")[2])
                self.comments.setdefault(number, []).append(body["body"])
            return None
        if path.startswith("/pulls?state=open"):
            return list(self.pulls.values()) if "page=1" in path else []
        if path.startswith("/commits/") and "/check-runs" in path:
            sha = path.split("/")[2]
            pull = next(p for p in self.pulls.values() if p["head"]["sha"] == sha)
            checks = pull.get("checks", {"check": "success", "hygiene": "success"})
            return {
                "check_runs": [
                    {"name": name, "status": "completed", "conclusion": state, "started_at": "t"}
                    if state != "in_progress"
                    else {"name": name, "status": "in_progress", "started_at": "t"}
                    for name, state in checks.items()
                ]
            }
        if path.startswith("/actions/runs?head_sha="):
            return {"workflow_runs": []}  # no workflow known: every check run counts
        if path.startswith("/commits/") and "/status?" in path:
            if self.refuse_status:
                raise urllib.error.HTTPError(path, 403, "Forbidden", Message(), None)
            sha = path.split("/")[2]
            pull = next(p for p in self.pulls.values() if p["head"]["sha"] == sha)
            default = [{"context": "merge-gate", "state": pull["gate"]}]
            statuses = pull.get("statuses", default)
            return {"statuses": statuses}
        if path.startswith("/pulls/"):
            pull = self.pulls[int(path.split("/")[2])]
            return {**pull, "mergeable": not pull.get("conflicts")}
        if path.startswith("/issues/") and "/comments" in path:
            number = int(path.split("/")[2])
            return [{"body": b} for b in self.comments.get(number, [])] if "page=1" in path else []
        raise AssertionError(f"unexpected GET {path}")


def _api_pull(number: int, **extra: Any) -> dict[str, Any]:
    return {
        "number": number,
        "created_at": "2026-10-15T00:00:00Z",
        "draft": False,
        "labels": [{"name": n} for n in extra.pop("labels", ())],
        "head": {"sha": f"{number:040x}"},
        "base": {"sha": "f" * 40},
        "gate": "success",
        "author_association": "OWNER",
        **extra,
    }


def test_facts_read_the_gate_whatever_the_pr_changes() -> None:
    gh = FakeGitHub(
        [
            _api_pull(5),
            _api_pull(6, files=[".github/workflows/x.yml"]),
            _api_pull(7, gate="pending"),
            _api_pull(8, draft=True),
        ]
    )
    got = {p.number: p for p in facts(gh, REQUIRED)}
    assert got[5].gate == "success"
    assert got[6].blocked() is None  # a CI change needs no person
    assert got[7].gate == "pending"
    assert got[8].draft
    assert gh.writes == []


def test_a_green_gate_counts_only_while_tier1_still_passes() -> None:
    """A check running again (a re-run, hygiene after an edit) holds the merge until it passes."""
    gh = FakeGitHub(
        [
            _api_pull(5, checks={"check": "success", "hygiene": "in_progress"}),
            _api_pull(6, checks={"check": "failure", "hygiene": "success"}),
            _api_pull(7),
        ]
    )
    got = {p.number: p.gate for p in facts(gh, REQUIRED)}
    assert got == {5: "pending", 6: "pending", 7: "success"}
    reader = FakeGitHub([_api_pull(5), _api_pull(6), _api_pull(7)])
    got = {p.number: p.gate for p in facts(gh, REQUIRED, reader)}
    assert got == {5: "success", 6: "success", 7: "success"}  # check runs come from ``checks``
    assert _actions(plan(facts(gh, REQUIRED))) == [("merge", 7)]


def test_apply_merges_pinned_to_the_head() -> None:
    gh = FakeGitHub([_api_pull(5)])
    apply(gh, [Step("merge", 5, _sha(5), "green")], "run")
    assert gh.writes == [
        ("PUT", "/pulls/5/merge", {"merge_method": "merge", "sha": _sha(5)}),
    ]


def test_a_refused_merge_is_commented_once_per_head_not_raised() -> None:
    gh = FakeGitHub([_api_pull(5)], refuse_merge=b"workflows")
    apply(gh, [Step("merge", 5, _sha(5), "green")], "run")
    apply(gh, [Step("merge", 5, _sha(5), "green")], "run")
    assert len(gh.comments[5]) == 1
    assert "could not merge" in gh.comments[5][0]
    assert "workflows" in gh.comments[5][0]


def test_a_pr_an_earlier_merge_put_in_conflict_is_skipped_quietly() -> None:
    """The next run reads the conflict and says so; one run never stops at a refused merge."""
    gh = FakeGitHub([_api_pull(5), _api_pull(6)], refuse_merge=b"Pull Request is not mergeable")
    apply(gh, [Step("merge", 5, _sha(5), "green"), Step("merge", 6, _sha(6), "green")], "run")
    assert [w[1] for w in gh.writes] == ["/pulls/5/merge", "/pulls/6/merge"]
    assert gh.comments == {}


def test_facts_see_a_conflict_on_a_pending_pr_and_it_is_commented_once() -> None:
    gh = FakeGitHub([_api_pull(5, gate="pending", conflicts=True)])
    (pull,) = facts(gh, REQUIRED)
    assert pull.conflicts
    steps = plan([pull])
    apply(gh, steps, "run")
    apply(gh, steps, "run")
    assert len(gh.comments[5]) == 1
    assert "conflicts with `main`" in gh.comments[5][0]


def test_dry_run_prints_the_steps_and_writes_nothing(
    monkeypatch: pytest.MonkeyPatch, capsys: pytest.CaptureFixture[str]
) -> None:
    gh = FakeGitHub([_api_pull(5), _api_pull(6)])
    monkeypatch.setattr(ci_merge, "GitHub", lambda repo, token: gh)
    monkeypatch.setattr(ci_merge, "hold_label_exists", lambda _gh: True)
    monkeypatch.setenv("GITHUB_REPOSITORY", "o/r")
    monkeypatch.setenv("GITHUB_TOKEN", "t")
    assert ci_merge.main(["--dry-run"]) == 0
    out = capsys.readouterr().out
    assert "would merge #5" in out
    assert "would merge #6" in out
    assert gh.writes == []


def test_a_missing_hold_label_stops_the_run(
    monkeypatch: pytest.MonkeyPatch, capsys: pytest.CaptureFixture[str]
) -> None:
    gh = FakeGitHub([_api_pull(5)])
    monkeypatch.setattr(ci_merge, "GitHub", lambda repo, token: gh)
    monkeypatch.setattr(ci_merge, "hold_label_exists", lambda _gh: False)
    monkeypatch.setenv("GITHUB_REPOSITORY", "o/r")
    monkeypatch.setenv("GITHUB_TOKEN", "t")
    assert ci_merge.main([]) == 1
    assert "no `pr/hold` (or legacy) label" in capsys.readouterr().out
    assert gh.writes == []


def test_the_newest_gate_status_wins() -> None:
    """A stale success never outranks a later pending."""
    statuses = [
        {"context": "merge-gate", "state": "success", "updated_at": "2026-10-17T10:00:00Z"},
        {"context": "merge-gate", "state": "pending", "updated_at": "2026-10-17T11:00:00Z"},
    ]
    gh = FakeGitHub([_api_pull(5, statuses=statuses)])
    assert ci_merge.gate_state(gh, _sha(5)) == "pending"
    assert ci_merge.gate_state(FakeGitHub([_api_pull(6, statuses=[])]), _sha(6)) == "missing"


@pytest.mark.parametrize(
    ("pull", "why"),
    [
        (_api_pull(5, labels=(HOLD,)), "`pr/hold` added"),
        (_api_pull(5, draft=True), "a draft now"),
        (_api_pull(5, gate="pending"), "`merge-gate` is pending now"),
        (_api_pull(5, state="closed"), "no longer open"),
        (_api_pull(5, base={"sha": "f" * 40, "ref": "release"}), "its base is no longer `main`"),
    ],
)
def test_each_merge_rereads_its_pr_first(pull: dict[str, Any], why: str) -> None:
    """One run merges several PRs, so a hold added meanwhile still stops a later one."""
    gh = FakeGitHub([pull])
    assert ci_merge.still_mergeable(gh, 5, _sha(5)) == why
    apply(gh, [Step("merge", 5, _sha(5), "green")], "run")
    assert gh.writes == []


def test_the_gate_status_is_read_with_the_checks_token() -> None:
    """The merge token has no Commit statuses permission (403): ``checks`` reads the gate (#112)."""
    gh = FakeGitHub([_api_pull(5)], refuse_status=True)
    reader = FakeGitHub([_api_pull(5)])
    assert _actions(plan(facts(gh, REQUIRED, reader))) == [("merge", 5)]
    assert ci_merge.still_mergeable(gh, 5, _sha(5), required=REQUIRED, checks=reader) is None
    apply(gh, [Step("merge", 5, _sha(5), "green")], "run", required=REQUIRED, checks=reader)
    assert [w[1] for w in gh.writes] == ["/pulls/5/merge"]


def test_a_pr_pushed_since_the_plan_is_not_merged() -> None:
    gh = FakeGitHub([_api_pull(5)])
    assert ci_merge.still_mergeable(gh, 5, "e" * 40) == "pushed since"


def test_a_legacy_ready_override_success_does_not_merge() -> None:
    statuses = [
        {
            "context": "merge-gate",
            "state": "success",
            "description": LEGACY_OVERRIDE_SUCCESS,
            "updated_at": "2026-10-17T11:00:00Z",
        }
    ]
    gh = FakeGitHub([_api_pull(5, statuses=statuses)])
    assert ci_merge.gate_state(gh, _sha(5)) == "pending"
    assert plan(facts(gh, REQUIRED)) == []


def test_a_tier1_run_failing_since_the_plan_stops_the_merge() -> None:
    """The re-check reads the tier-1 runs, as facts does."""
    gh = FakeGitHub([_api_pull(5, checks={"check": "failure", "hygiene": "success"})])
    apply(gh, [Step("merge", 5, _sha(5), "green")], "run", required=REQUIRED)
    assert gh.writes == []
    assert ci_merge.still_mergeable(gh, 5, _sha(5), required=REQUIRED) == (
        "`check` concluded failure"
    )


@pytest.mark.parametrize(
    "error",
    [
        urllib.error.URLError("temporary connection reset"),
        urllib.error.HTTPError("url", 503, "unavailable", Message(), None),
        RuntimeError("incomplete review threads"),
    ],
)
def test_merge_recheck_failure_skips_only_affected_pr(
    monkeypatch: pytest.MonkeyPatch,
    capsys: pytest.CaptureFixture[str],
    error: Exception,
) -> None:
    """A failed API read must not merge that PR or abort later merges."""
    gh = FakeGitHub([_api_pull(5), _api_pull(6)])
    original = ci_merge.still_mergeable

    def recheck(
        client: GitHub,
        number: int,
        sha: str,
        *,
        required: list[str] | None = None,
        checks: GitHub | None = None,
    ) -> str | None:
        if number == 5:
            raise error
        return original(client, number, sha, required=None, checks=checks)

    monkeypatch.setattr(ci_merge, "still_mergeable", recheck)
    steps = [Step("merge", n, _sha(n), "green") for n in (5, 6)]
    with pytest.raises(RuntimeError, match=r"eligibility re-check failed for #5"):
        apply(gh, steps, "run", required=REQUIRED)
    assert [path for method, path, _ in gh.writes if method == "PUT"] == ["/pulls/6/merge"]
    assert "merge: #5 skipped (eligibility re-check failed:" in capsys.readouterr().out


def test_merge_recheck_does_not_treat_unknown_exceptions_as_success(
    monkeypatch: pytest.MonkeyPatch,
) -> None:
    """The conservative boundary must never call PUT when the read failed."""
    gh = FakeGitHub([_api_pull(5)])

    def broke(*args: Any, **kwargs: Any) -> None:
        raise AssertionError("API response shape changed")

    monkeypatch.setattr(ci_merge, "still_mergeable", broke)
    with pytest.raises(RuntimeError, match=r"eligibility re-check failed for #5"):
        apply(gh, [Step("merge", 5, _sha(5), "green")], "run", required=REQUIRED)
    assert gh.writes == []


def test_global_auth_failure_never_looks_like_a_green_merge_run(
    monkeypatch: pytest.MonkeyPatch,
) -> None:
    """Isolate each candidate, but fail the overall job after the sweep."""
    gh = FakeGitHub([_api_pull(5), _api_pull(6)])

    def forbidden(*args: Any, **kwargs: Any) -> None:
        raise urllib.error.HTTPError("url", 403, "bad credentials", Message(), None)

    monkeypatch.setattr(ci_merge, "still_mergeable", forbidden)
    with pytest.raises(RuntimeError, match=r"eligibility re-check failed for #5, #6"):
        apply(
            gh,
            [Step("merge", n, _sha(n), "green") for n in (5, 6)],
            "run",
            required=REQUIRED,
        )
    assert gh.writes == []


def _label_gh(status: int | None, *, legacy_only: bool = False) -> GitHub:
    class Gh(GitHub):
        def call(self, method: str, path: str, body: Any = None) -> Any:
            assert method == "GET"
            code = 404 if legacy_only and path == "/labels/pr%2Fhold" else status
            if code is not None:
                raise urllib.error.HTTPError(path, code, "x", Message(), io.BytesIO(b""))
            return {"name": path}

    return Gh("o/r", "t")


def test_the_hold_label_check_reads_the_label_the_merger_stops_on() -> None:
    assert ci_merge.hold_label_exists(_label_gh(None)) is True
    assert ci_merge.hold_label_exists(_label_gh(404)) is False
    assert ci_merge.hold_label_exists(_label_gh(None, legacy_only=True)) is True
    with pytest.raises(urllib.error.HTTPError):
        ci_merge.hold_label_exists(_label_gh(500))


def test_the_labeling_manifest_lists_the_hold_label() -> None:
    manifest = Path(__file__).resolve().parents[2].joinpath("LABELING.md").read_text()
    assert f"| {HOLD} |" in manifest


@pytest.mark.parametrize(
    "status, conclusion",
    [("queued", None), ("in_progress", None), ("completed", "startup_failure")],
)
def test_workflow_without_a_check_blocks_both_merge_reads(
    status: str, conclusion: str | None,
) -> None:
    class Reader(FakeGitHub):
        def workflow_runs(self, sha: str) -> list[dict[str, Any]]:
            return [{"path": ".github/workflows/rust.yml", "name": "Rust", "event": "pull_request",
                     "id": 3, "status": status, "conclusion": conclusion}]

    gh = FakeGitHub([_api_pull(5)])
    reader = Reader([_api_pull(5)])
    steps = plan(facts(gh, REQUIRED))
    assert _actions(steps) == [("merge", 5)]
    apply(gh, steps, "run", required=REQUIRED, checks=reader)
    assert gh.writes == []
    assert facts(gh, REQUIRED, reader)[0].gate == "pending"


# --- narrow external docs route ---------------------------------------------------------------

from scripts.ci_gate import (  # noqa: E402
    DOCS_LABEL,
    FORK_REVIEW,
    REVIEW_AUTHOR,
    REVIEW_WORKFLOW,
    docs_scope_digest,
    fork_review_digest,
)

DOC_SHA = "a" * 40
DOC_BASE = "b" * 40
DOC_MERGE = "c" * 40


def _docs_pull(number: int) -> Pull:
    return Pull(
        number,
        _sha(number),
        frozenset(),
        False,
        "success",
        trusted=False,
        docs_eligible=True,
    )


def test_internal_merges_go_before_external_docs_and_docs_steps_carry_the_flag() -> None:
    steps = plan([_docs_pull(1), _pull(9), _pull(3, trusted=False)])
    assert _actions(steps) == [("merge", 9), ("merge", 1)]
    assert [step.docs for step in steps] == [False, True]


class DocsFake(GitHub):
    def __init__(self) -> None:
        super().__init__("o/r", "t")
        self.pr: dict[str, Any] = {
            "number": 5,
            "state": "open",
            "draft": False,
            "mergeable": True,
            "labels": [{"name": DOCS_LABEL}],
            "head": {
                "sha": DOC_SHA,
                "ref": "patch",
                "repo": {"id": 77, "owner": {"id": 55}},
            },
            "base": {"sha": DOC_BASE, "ref": "main"},
            "merge_commit_sha": DOC_MERGE,
            "user": {"login": "dev", "id": 42},
            "author_association": "CONTRIBUTOR",
            "body": "Closes #123",
        }
        self.files: list[dict[str, Any]] = [
            {
                "filename": "README.md",
                "status": "modified",
                "changes": 1,
                "patch": "+x\n",
                "sha": "2" * 40,
            }
        ]
        self.events: list[dict[str, Any]] = [
            {
                "event": "labeled",
                "id": 1,
                "created_at": "2026-10-20T04:00:00Z",
                "label": {"name": DOCS_LABEL},
                "actor": {"login": "maintainer"},
            }
        ]
        self.roles = {"maintainer": "admin", "dev": "write"}
        self.main = DOC_BASE
        self.heads = [5]
        self.statuses: list[dict[str, Any]] = [
            {
                "context": "Docs scope #5",
                "creator": {"login": REVIEW_AUTHOR},
                "state": "success",
                "description": docs_scope_digest(self.pr, self.files, "maintainer"),
                "created_at": "2026-10-20T04:00:00Z",
            },
            {
                "context": "Fork review #5",
                "creator": {"login": REVIEW_AUTHOR},
                "state": "success",
                "description": fork_review_digest(self.pr, self.files, 11, 1),
                "target_url": "https://github.com/o/r/actions/runs/11",
                "created_at": "2026-10-20T04:02:00Z",
            },
        ]
        self.review_run_list = [
            {
                "id": 11,
                "display_title": f"OpenCode review of #5 at {DOC_SHA}",
                "event": "workflow_dispatch",
                "head_branch": "main",
                "path": REVIEW_WORKFLOW,
                "status": "completed",
                "conclusion": "success",
                "run_attempt": 1,
            }
        ]
        self.fork_job = {
            "name": "fork-review",
            "conclusion": "success",
            "started_at": "2026-10-20T04:01:00Z",
            "completed_at": "2026-10-20T04:05:30Z",
        }

    def call(self, method: str, path: str, body: Any = None) -> Any:
        if method == "GET" and path.startswith("/pulls/"):
            return {**self.pr, "mergeable": True}
        if method == "GET" and path.startswith("/commits/") and "/status?" in path:
            return {"statuses": [{"context": "merge-gate", "state": "success"}]}
        if method == "GET" and "/actions/runs/" in path and "/jobs?" in path:
            return {"jobs": [self.fork_job]}
        raise AssertionError(f"unexpected {method} {path}")

    def pull(self, number: int, wait: bool = True) -> dict[str, Any]:
        return dict(self.pr)

    def pull_files(self, number: int) -> list[dict[str, Any]]:
        return [dict(item) for item in self.files]

    def commit_statuses(self, sha: str) -> list[dict[str, Any]]:
        return self.statuses

    def issue_events(self, number: int) -> list[dict[str, Any]]:
        return self.events

    def role(self, user: str) -> str:
        return self.roles.get(user, "read")

    def main_sha(self) -> str:
        return self.main

    def open_pulls_with_head(self, sha: str) -> list[int]:
        return self.heads

    def git_commit(self, sha: str) -> dict[str, Any]:
        return {
            "parents": [{"sha": DOC_BASE}, {"sha": DOC_SHA}],
            "tree": {"sha": "merge-tree"},
        }

    def git_tree(self, sha: str, recursive: bool = False) -> dict[str, Any]:
        if not recursive:
            return {"tree": [{"path": ".github", "type": "tree", "sha": "wt"}]}
        if sha == "merge-tree":
            return {
                "tree": [
                    {"path": ".github", "type": "tree", "sha": "wt"},
                    {"path": "README.md", "type": "blob", "mode": "100644", "sha": "2" * 40},
                ]
            }
        if sha == DOC_BASE:
            return {
                "tree": [
                    {"path": ".github", "type": "tree", "sha": "wt"},
                    {"path": "README.md", "type": "blob", "mode": "100644", "sha": "1" * 40},
                ]
            }
        return {"tree": []}

    def review_runs_for(self, number: int, sha: str | None = None) -> list[dict[str, Any]]:
        return self.review_run_list

    def fork_review_jobs(self, run_id: int) -> list[dict[str, Any]]:
        return [self.fork_job]

    def check_runs(self, sha: str) -> list[dict[str, Any]]:
        return [
            {"name": "check", "status": "completed", "conclusion": "success", "started_at": "1"},
            {"name": "hygiene", "status": "completed", "conclusion": "success", "started_at": "1"},
        ]

    def workflow_runs(self, sha: str) -> list[dict[str, Any]]:
        return []


def _docs_problem(gh: DocsFake) -> str:
    return ci_merge.external_docs_problems(gh, gh.pr, gh.files)


def test_a_valid_narrow_docs_pr_is_eligible_for_auto_merge() -> None:
    assert _docs_problem(DocsFake()) == ""


class _StatusDenied(DocsFake):
    """The merger token cannot read commit statuses; the reader client can."""

    def commit_statuses(self, sha: str) -> list[dict[str, Any]]:
        raise AssertionError("the merger client must not read commit statuses")


def test_docs_eligibility_reads_statuses_with_the_reader_client() -> None:
    gh = _StatusDenied()
    statuses = DocsFake()
    assert ci_merge.external_docs_problems(gh, gh.pr, gh.files, statuses=statuses) == ""


def test_a_trusted_pr_is_not_on_the_external_docs_route() -> None:
    gh = DocsFake()
    gh.pr["author_association"] = "OWNER"
    assert _docs_problem(gh) == "not an external PR"


@pytest.mark.parametrize(
    "case,expected",
    [
        ("no_label", f"no `{DOCS_LABEL}`"),
        ("no_issue", "no linked issue"),
        ("not_whitelisted", "outside the narrow docs whitelist"),
        ("too_many_changes", "not 1-200 changed lines"),
        ("removed_file", "outside the narrow docs whitelist"),
        ("renamed_file", "outside the narrow docs whitelist"),
        ("too_many_files", "not 1-6 changed files"),
        ("draft", "the PR is a draft"),
        ("closed", "the PR is not open"),
        ("hold", f"`{HOLD}`"),
        ("not_mergeable", "does not report the PR mergeable"),
        ("wrong_base", "the base is not `main`"),
        ("main_moved", "base is not current main"),
        ("shared_head", "head is shared"),
        ("bad_scope_actor", "not made by a collaborator"),
        ("docs_digest_mismatch", "scope confirmation summary does not match"),
        ("no_fork_status", FORK_REVIEW),
        ("blob_differs", "blob differs from the reviewed file"),
        ("tree_extra", "changes more than the reviewed regular files"),
    ],
)
def test_the_narrow_docs_route_refuses_every_unmet_condition(case: str, expected: str) -> None:
    gh = DocsFake()
    if case == "no_label":
        gh.pr["labels"] = []
    elif case == "no_issue":
        gh.pr["body"] = ""
    elif case == "not_whitelisted":
        gh.files[0]["filename"] = "src/main.rs"
    elif case == "too_many_changes":
        gh.files[0]["changes"] = 201
        gh.files[0]["patch"] = "+x\n" * 201
    elif case == "removed_file":
        gh.files[0]["status"] = "removed"
    elif case == "renamed_file":
        gh.files[0]["previous_filename"] = "OLD.md"
    elif case == "too_many_files":
        gh.files = [dict(gh.files[0]) for _ in range(7)]
    elif case == "draft":
        gh.pr["draft"] = True
    elif case == "closed":
        gh.pr["state"] = "closed"
    elif case == "hold":
        gh.pr["labels"] = [{"name": DOCS_LABEL}, {"name": HOLD}]
    elif case == "not_mergeable":
        gh.pr["mergeable"] = False
    elif case == "wrong_base":
        gh.pr["base"]["ref"] = "dev"
    elif case == "main_moved":
        gh.main = "z" * 40
    elif case == "shared_head":
        gh.heads = [5, 6]
    elif case == "bad_scope_actor":
        gh.events[0]["actor"] = {"login": "random"}
    elif case == "docs_digest_mismatch":
        gh.statuses[0]["description"] = "0" * 64
    elif case == "no_fork_status":
        gh.statuses = gh.statuses[:1]
    elif case == "blob_differs":
        gh.files[0]["sha"] = "3" * 40
    elif case == "tree_extra":
        gh.git_tree = lambda sha, recursive=False: {
            "tree": [
                {"path": ".github", "type": "tree", "sha": "wt"},
                {"path": "README.md", "type": "blob", "mode": "100644", "sha": "2" * 40},
                {"path": "other.txt", "type": "blob", "mode": "100644", "sha": "4" * 40},
            ]
        } if recursive and sha == "merge-tree" else {"tree": [{"path": ".github", "type": "tree", "sha": "wt"}]}
    assert expected in _docs_problem(gh)


def test_a_docs_merge_rechecks_every_fact_before_merging() -> None:
    gh = DocsFake()
    assert (
        ci_merge.still_mergeable(
            gh, 5, DOC_SHA, required=REQUIRED, checks=gh, docs=True
        )
        is None
    )
    gh.main = "z" * 40
    assert (
        ci_merge.still_mergeable(
            gh, 5, DOC_SHA, required=REQUIRED, checks=gh, docs=True
        )
        == "base is not current main"
    )


def test_a_docs_recheck_error_never_stops_or_fails_internal_merges(monkeypatch) -> None:
    gh = FakeGitHub([_api_pull(1), _api_pull(2)])

    def recheck(gh_: GitHub, number: int, sha: str, **kwargs: Any) -> str | None:
        if kwargs.get("docs"):
            raise RuntimeError("boom")
        return None

    monkeypatch.setattr(ci_merge, "still_mergeable", recheck)
    apply(
        gh,
        [
            Step("merge", 1, _sha(1), "internal"),
            Step("merge", 2, _sha(2), "external docs", docs=True),
        ],
        "run",
    )
    merged = [path for method, path, _ in gh.writes if path.endswith("/merge")]
    assert merged == ["/pulls/1/merge"]
