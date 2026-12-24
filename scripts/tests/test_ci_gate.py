"""The merge gate rules (scripts/ci_gate.py; ported from PPMA)."""

from __future__ import annotations

import base64
import io
import json
import time
import zlib
import urllib.error
import urllib.request
from email.message import Message
from typing import Any

import pytest

from scripts import ci_gate
from scripts.ci_gate import (
    AUTO_PENDING,
    AUTO_SUCCESS,
    BASE_CHANGED,
    CALL_RETRIES,
    CHANGED,
    EXTERNAL_EXEMPT_DOCS,
    FORK_REVIEW,
    HOLD,
    LEGACY_OVERRIDE_PENDING,
    LEGACY_OVERRIDE_SUCCESS,
    NO_REVIEW,
    REVIEW_AUTHOR,
    REVIEW_CLEAN,
    REVIEW_HEADING,
    REVIEW_LABEL,
    REVIEW_WORKFLOW,
    RETRY_BACKOFF_S,
    UNATTRIBUTED,
    UNTRUSTED,
    SWEEP_SLOT_S,
    UNCHECKED,
    WAITING,
    BudgetSpent,
    GitHub,
    auto,
    auto_for_sha,
    guard,
    request_review,
    revoke,
    sweep,
    tier1_problems,
)

SHA = "a" * 40
OLD = "b" * 40
REQUIRED = ["check", "hygiene"]
GREEN = [
    {"name": "check", "status": "completed", "conclusion": "success", "started_at": "1"},
    {"name": "hygiene", "status": "completed", "conclusion": "success", "started_at": "1"},
]
MARK = f"<!-- opencode-review:sha={SHA} -->"
CLEAN = f"{REVIEW_HEADING}\n\n{REVIEW_CLEAN}\n\n{MARK}"
REVIEWED_AT = "2026-10-20T04:05:00Z"
REVIEW = {"user": {"login": REVIEW_AUTHOR}, "body": CLEAN, "submitted_at": REVIEWED_AT}
REVIEW_RUN = {
    "id": 11,
    "display_title": f"OpenCode review of #7 at {SHA}",
    "status": "completed",
    "conclusion": "success",
    "run_attempt": 1,
    "created_at": "2026-10-20T03:59:50Z",
    "run_started_at": "2026-10-20T04:00:00Z",
    "updated_at": "2026-10-20T04:06:00Z",
}
REVIEW_JOB = {
    "name": "review",
    "status": "completed",
    "conclusion": "success",
    "started_at": "2026-10-20T04:01:00Z",
    "completed_at": "2026-10-20T04:05:30Z",
}


@pytest.fixture(autouse=True)
def _no_sleep(monkeypatch: pytest.MonkeyPatch) -> None:
    """The re-judge pause (and the mergeable wait) take no real time in tests."""
    monkeypatch.setattr(time, "sleep", lambda _s: None)


@pytest.fixture
def autos(monkeypatch: pytest.MonkeyPatch) -> list[int]:
    """Hand-offs to the automatic route, for the guard tests that only check the hand-off."""
    calls: list[int] = []
    monkeypatch.setattr("scripts.ci_gate.auto", lambda gh, number, *a, **k: calls.append(number))
    return calls


class FakeGitHub(GitHub):
    """Canned PR state for the gate and the automatic route; records statuses."""

    def __init__(self, pull: dict[str, Any] | None = None) -> None:
        super().__init__("o/r", "t")
        self.pr: dict[str, Any] = {
            "number": 7,
            "created_at": "2026-10-15T00:00:00Z",
            "state": "open",
            "draft": False,
            "mergeable": True,
            "labels": [],
            "head": {
                "sha": SHA,
                "ref": "feature",
                "repo": {"id": 99, "owner": {"id": 55}, "name": "fork"},
            },
            "base": {"sha": OLD, "ref": "main", "repo": {"id": 1}},
            "merge_commit_sha": "c" * 40,
            "user": {"login": "dev", "id": 42},
            "author_association": "OWNER",
            **(pull or {}),
        }
        self.paths = ["src/x/src/lib.rs"]
        self.file_list: list[dict[str, Any]] | None = None
        self.review_list: list[dict[str, Any]] = [dict(REVIEW)]
        self.review_run_list: list[dict[str, Any]] = [dict(REVIEW_RUN)]
        self.review_job_of: dict[int, list[dict[str, Any]]] = {11: [dict(REVIEW_JOB)]}
        self.fork_job_of: dict[int, list[dict[str, Any]]] = {}
        self.jobs_of: dict[int, list[dict[str, Any]]] = {11: [dict(REVIEW_JOB)]}
        self.job_reads: list[int] = []
        self.forced: list[bool] = []
        self.thread_list: list[dict[str, Any]] = []
        self.comment_list: list[dict[str, Any]] = []
        self.dispatched: list[tuple[int, str]] = []
        self.fork_dispatched: list[tuple[int, str]] = []
        self.reran: list[str] = []
        self.roles: dict[str, str] = {"maintainer": "admin", "dev": "write"}
        self.removed = 0
        self.removed_named: list[str] = []
        self.closed: list[int] = []
        self.comments: list[str] = []
        self.runs: list[dict[str, Any]] = list(GREEN)
        self.workflow_run_list: list[dict[str, Any]] = []
        self.workflow_run_fail = False
        self.heads = [7]
        self.posted: list[tuple[str, str, str]] = []
        self.status_contexts: list[tuple[str, str, str, str, str | None]] = []
        self.base_changed = ""
        self.gates: dict[str, str] = {}
        self.waits: list[bool] = []
        self.reads = 0
        self.retarget_to = ""
        self.later: dict[str, Any] = {}
        self.later_from = 2
        self.recovers_after = 0
        self.event_list: list[dict[str, Any]] = []
        self.status_list: list[dict[str, Any]] = []
        self.main = OLD
        self.open_pull_list: list[dict[str, Any]] | None = None
        self.recent_pr_runs: list[dict[str, Any]] = []
        self.recent_reviews: list[dict[str, Any]] = []
        self.approved: list[int] = []
        self.git_commit_list: dict[str, dict[str, Any]] = {}
        self.git_tree_list: dict[tuple[str, bool], dict[str, Any]] = {}
        self.git_tree_fail = False

    def call(self, method: str, path: str, body: Any = None) -> Any:
        if path.startswith("/statuses/"):
            self.posted.append(
                (path.removeprefix("/statuses/"), body["state"], body["description"])
            )
        if path.endswith("/rerun"):
            self.reran.append(path)
        if path.startswith("/actions/runs/") and "/jobs?" in path:
            try:
                run_id = int(path.split("/")[3])
            except (IndexError, ValueError):
                return {"jobs": []}
            return {"jobs": self.jobs_of.get(run_id, [])}
        return None

    def files(self, number: int) -> list[str]:
        return list(self.paths)

    def pull_files(self, number: int) -> list[dict[str, Any]]:
        if self.file_list is not None:
            return [dict(item) for item in self.file_list]
        return [
            {
                "filename": path,
                "status": "modified",
                "changes": 1,
                "patch": "+changed\n",
                "sha": f"{i + 1:040x}",
            }
            for i, path in enumerate(self.paths)
        ]

    def reviews(self, number: int) -> list[dict[str, Any]]:
        return self.review_list

    def review_runs(self, sha: str) -> list[dict[str, Any]]:
        return self.review_run_list

    def review_runs_for(self, number: int, sha: str | None = None) -> list[dict[str, Any]]:
        found = []
        for run in self.review_run_list:
            match = ci_gate.REVIEW_RUN_NAME.search(str(run.get("display_title") or ""))
            if match and match.group(1) == str(number) and (
                sha is None or match.group(2) == sha
            ):
                found.append(run)
        return found

    def review_jobs(self, run_id: int) -> list[dict[str, Any]]:
        self.job_reads.append(run_id)
        return self.review_job_of.get(run_id, [])

    def fork_review_jobs(self, run_id: int) -> list[dict[str, Any]]:
        return self.fork_job_of.get(run_id, [])

    def dispatch_review(self, number: int, sha: str, force: bool = False) -> None:
        self.dispatched.append((number, sha))
        self.forced.append(force)

    def dispatch_fork_review(self, number: int, sha: str) -> None:
        self.fork_dispatched.append((number, sha))

    def threads(self, number: int) -> list[dict[str, Any]]:
        return self.thread_list

    def issue_comments(self, number: int, since: str) -> list[dict[str, Any]]:
        return self.comment_list

    def issue_events(self, number: int) -> list[dict[str, Any]]:
        return self.event_list

    def role(self, user: str) -> str:
        return self.roles.get(user, "read")

    def remove_label(self, number: int) -> None:
        self.removed += 1
        self.pr["labels"] = [x for x in self.pr["labels"] if x["name"] != REVIEW_LABEL]

    def remove_label_named(self, number: int, name: str) -> None:
        self.removed_named.append(name)
        self.pr["labels"] = [x for x in self.pr["labels"] if x["name"] != name]

    def close_pull(self, number: int) -> None:
        self.closed.append(number)
        self.pr["state"] = "closed"

    def comment(self, number: int, text: str) -> None:
        self.comments.append(text)
        self.comment_list.append({"body": text})

    def commit_statuses(self, sha: str) -> list[dict[str, Any]]:
        return self.status_list

    def set_status_context(
        self,
        sha: str,
        context: str,
        state: str,
        description: str,
        url: str | None = None,
    ) -> None:
        self.status_contexts.append((sha, context, state, description, url))

    def main_sha(self) -> str:
        return self.main

    def git_commit(self, sha: str) -> dict[str, Any]:
        if sha in self.git_commit_list:
            return self.git_commit_list[sha]
        return {
            "parents": [{"sha": OLD}, {"sha": SHA}],
            "tree": {"sha": "merge-tree-sha"},
        }

    def git_tree(self, sha: str, recursive: bool = False) -> dict[str, Any]:
        if self.git_tree_fail:
            raise urllib.error.URLError("tree unavailable")
        if (sha, recursive) in self.git_tree_list:
            return self.git_tree_list[(sha, recursive)]
        if recursive:
            return {"tree": []}
        return {"tree": [{"path": ".github", "type": "tree", "sha": "workflow-tree"}]}

    def approve_workflow(self, run_id: int) -> None:
        self.approved.append(run_id)

    def recent_pull_request_runs(self, since: float) -> list[dict[str, Any]]:
        return self.recent_pr_runs

    def recent_review_runs(self, since: float) -> list[dict[str, Any]]:
        return self.recent_reviews

    def pull(self, number: int, wait: bool = True) -> dict[str, Any]:
        self.waits.append(wait)
        self.reads += 1
        if self.retarget_to and self.reads > 1:  # retargeted after the first read
            return {**self.pr, "base": {**self.pr["base"], "ref": self.retarget_to}}
        if self.recovers_after and self.reads >= self.recovers_after + 2:
            return self.pr  # GitHub finished recomputing
        if self.later and self.reads >= self.later_from:  # changed after an earlier read
            return {**self.pr, **self.later}
        return self.pr

    def check_runs(self, sha: str) -> list[dict[str, Any]]:
        return self.runs

    def workflow_runs(self, sha: str) -> list[dict[str, Any]]:
        if self.workflow_run_fail:
            raise urllib.error.HTTPError("x", 500, "boom", Message(), None)
        return self.workflow_run_list

    def open_pulls_with_head(self, sha: str) -> list[int]:
        return self.heads

    def base_changed_at(self, number: int) -> str:
        return self.base_changed

    def open_pulls(self) -> list[dict[str, Any]]:
        return self.open_pull_list if self.open_pull_list is not None else [self.pr]

    def gate_description(self, sha: str) -> str:
        return self.gates.get(sha, "")


def _event(
    action: str,
    label: str | None = None,
    labels: tuple[str, ...] = (),
    changes: dict[str, Any] | None = None,
) -> dict[str, Any]:
    event: dict[str, Any] = {
        "action": action,
        "sender": {"login": "someone"},
        "pull_request": {
            "number": 7,
            "head": {"sha": SHA},
            "labels": [{"name": n} for n in labels],
        },
    }
    if label is not None:
        event["label"] = {"name": label}
    if changes is not None:
        event["changes"] = changes
    return event


def _state(gh: FakeGitHub) -> str:
    auto(gh, 7, REQUIRED, "run")
    assert len(gh.posted) <= 1
    return gh.posted[0][1] if gh.posted else "none"


def _reason(gh: FakeGitHub) -> str:
    auto(gh, 7, REQUIRED, "run")
    return gh.posted[-1][2]


# --- guard (what a gate event does) ----------------------------------------------------------


def test_a_new_pr_starts_pending() -> None:
    gh = FakeGitHub()
    assert guard(gh, _event("opened"), REQUIRED, "run") is False
    assert gh.posted == [(SHA, "pending", WAITING)]


def test_new_commits_reset_the_gate() -> None:
    gh = FakeGitHub()
    assert guard(gh, _event("synchronize"), REQUIRED, "run") is False
    assert gh.posted == [(SHA, "pending", WAITING)]


def test_an_edit_without_a_base_change_changes_nothing() -> None:
    gh = FakeGitHub()
    assert guard(gh, _event("edited"), REQUIRED, "run") is False
    assert gh.posted == []


def test_a_base_change_resets_an_auto_green_gate() -> None:
    gh = FakeGitHub()
    gh.gates[SHA] = AUTO_SUCCESS
    event = _event("edited", changes={"base": {"ref": {"from": "main"}}})
    assert guard(gh, event, REQUIRED, "run") is False
    assert gh.posted == [(SHA, "pending", "automatic route: " + BASE_CHANGED)]


def test_a_base_change_puts_a_failed_tier1_back_on_top() -> None:
    gh = FakeGitHub()
    gh.gates[SHA] = AUTO_SUCCESS  # read just before revoke failed the gate
    gh.runs = [{**GREEN[0], "conclusion": "failure"}, GREEN[1]]
    assert guard(gh, _event("edited", changes={"base": {"ref": {"from": "main"}}}), REQUIRED, "run") is False
    assert [state for _, state, _ in gh.posted] == ["pending", "failure"]


def test_a_base_change_does_not_hide_a_failed_gate() -> None:
    gh = FakeGitHub()
    gh.gates[SHA] = "`check` failed on this commit"  # revoke's failure is not overwritten
    assert guard(gh, _event("edited", changes={"base": {"ref": {"from": "main"}}}), REQUIRED, "run") is False
    assert gh.posted == []


def test_a_title_or_body_edit_leaves_the_automatic_evidence_valid() -> None:
    gh = FakeGitHub()
    gh.gates[SHA] = AUTO_SUCCESS
    assert guard(gh, _event("edited", changes={"title": {"from": "old"}}), REQUIRED, "run") is False
    assert gh.posted == []


def test_hold_label_changes_hand_back_to_auto(autos: list[int]) -> None:
    gh = FakeGitHub()
    assert guard(gh, _event("unlabeled", label=HOLD), REQUIRED, "run") is False
    assert autos == [7]


def test_draft_and_ready_events_hand_back_to_auto(autos: list[int]) -> None:
    for action in ("converted_to_draft", "ready_for_review"):
        assert guard(FakeGitHub(), _event(action), REQUIRED, "run") is False
    assert autos == [7, 7]


def test_other_labels_are_ignored() -> None:
    gh = FakeGitHub()
    assert guard(gh, _event("labeled", label="bug"), REQUIRED, "run") is False
    assert gh.posted == []


# --- tier 1 ----------------------------------------------------------------------------------


def test_tier1_requires_every_run_of_a_name_to_pass() -> None:
    """``check`` comes from both ci.yml and rust.yml: a passing one must not hide a failing one."""
    both = [
        GREEN[0],
        {**GREEN[0], "conclusion": "failure", "started_at": "2"},
        GREEN[1],
    ]
    assert tier1_problems(both, REQUIRED) == ["`check` concluded failure"]
    # The masking case: the failing Rust `check` started first, the passing CI `check` later.
    masked = [
        {**GREEN[0], "conclusion": "failure", "started_at": "0"},
        GREEN[0],
        GREEN[1],
    ]
    assert tier1_problems(masked, REQUIRED) == ["`check` concluded failure"]
    assert tier1_problems(GREEN, REQUIRED) == []
    running = [GREEN[0], {**GREEN[0], "status": "in_progress", "conclusion": None}, GREEN[1]]
    assert tier1_problems(running, REQUIRED) == ["`check` is still in_progress"]


def test_skipped_runs_carry_no_verdict() -> None:
    """A draft's skipped runs stay on the head after it is marked ready; they must not block it."""
    skipped = [{**run, "conclusion": "skipped", "started_at": "0"} for run in GREEN]
    assert tier1_problems(skipped + GREEN, REQUIRED) == []
    assert tier1_problems(skipped, REQUIRED) == [
        "`check` has not run on this commit",
        "`hygiene` has not run on this commit",
    ]
    failed = {**GREEN[0], "conclusion": "failure", "started_at": "2"}
    assert tier1_problems(skipped + GREEN + [failed], REQUIRED) == ["`check` concluded failure"]


def test_cancelled_runs_carry_no_verdict() -> None:
    """A concurrency-cancelled run must not block a later successful run on the same head."""
    cancelled = [{**run, "conclusion": "cancelled", "started_at": "0"} for run in GREEN]
    assert tier1_problems(cancelled + GREEN, REQUIRED) == []
    assert tier1_problems(cancelled, REQUIRED) == [
        "`check` has not run on this commit",
        "`hygiene` has not run on this commit",
    ]
    failed = {**GREEN[0], "conclusion": "failure", "started_at": "2"}
    assert tier1_problems(cancelled + GREEN + [failed], REQUIRED) == [
        "`check` concluded failure"
    ]


def test_a_rerun_of_the_same_workflow_replaces_its_earlier_run() -> None:
    """Editing the PR body re-runs hygiene.yml on the same head; its pass replaces the failure."""
    hygiene = {**GREEN[1], "workflow": ".github/workflows/hygiene.yml"}
    failed = {**hygiene, "id": 1, "conclusion": "failure", "started_at": "1"}
    passed = {**hygiene, "id": 2, "started_at": "2"}
    assert tier1_problems([GREEN[0], failed, passed], REQUIRED) == []
    assert tier1_problems([GREEN[0], passed, failed], REQUIRED) == []
    # The other way round, the latest run's failure stands.
    later_failure = {**failed, "id": 3, "started_at": "3"}
    assert tier1_problems([GREEN[0], passed, later_failure], REQUIRED) == [
        "`hygiene` concluded failure"
    ]
    # A latest run that is running blocks until it ends.
    running = {**hygiene, "id": 4, "status": "in_progress", "conclusion": None, "started_at": "4"}
    assert tier1_problems([GREEN[0], failed, running], REQUIRED) == [
        "`hygiene` is still in_progress"
    ]


def test_the_newer_workflow_run_wins_whenever_its_job_started() -> None:
    """Tier 1 orders a workflow's runs as revoke does: by workflow run, not by job start."""
    hygiene = {**GREEN[1], "workflow": "hygiene.yml pull_request"}
    older = {**hygiene, "workflow_run_id": 10, "conclusion": "failure", "started_at": "5"}
    newer = {**hygiene, "workflow_run_id": 11, "started_at": "4"}  # its job started first
    assert tier1_problems([GREEN[0], older, newer], REQUIRED) == []


def test_a_queued_rerun_is_the_latest() -> None:
    """A queued run has no ``started_at`` yet; it must not lose to the older run it replaces."""
    hygiene = {**GREEN[1], "workflow": "hygiene.yml pull_request"}
    passed = {**hygiene, "id": 1, "started_at": "2026-10-22T16:00:00Z"}
    queued = {**hygiene, "id": 2, "status": "queued", "conclusion": None, "started_at": None}
    assert tier1_problems([GREEN[0], passed, queued], REQUIRED) == ["`hygiene` is still queued"]
    assert tier1_problems([GREEN[0], queued, passed], REQUIRED) == ["`hygiene` is still queued"]


def test_a_queued_run_after_a_base_change_is_not_stale() -> None:
    gh = FakeGitHub()
    gh.base_changed = "2"
    queued = {**GREEN[1], "status": "queued", "conclusion": None, "started_at": None}
    gh.runs = [{**GREEN[0], "started_at": "3"}, queued]
    assert _reason(gh).endswith("`hygiene` is still queued")


def test_a_newer_run_of_one_workflow_does_not_hide_another_workflows_failure() -> None:
    """``check`` from rust.yml failed; a later ``check`` from ci.yml passing must not clear it."""
    rust = {**GREEN[0], "workflow": ".github/workflows/rust.yml", "conclusion": "failure"}
    ci = {**GREEN[0], "workflow": ".github/workflows/ci.yml", "started_at": "2"}
    assert tier1_problems([rust, ci, GREEN[1]], REQUIRED) == ["`check` concluded failure"]


def test_runs_of_an_unknown_workflow_all_count() -> None:
    """Without the workflow (its lookup failed), no run replaces another: every one must pass."""
    failed = {**GREEN[1], "id": 1, "conclusion": "failure", "started_at": "1"}
    passed = {**GREEN[1], "id": 2, "started_at": "2"}
    assert tier1_problems([GREEN[0], failed, passed], REQUIRED) == [
        "`hygiene` concluded failure"
    ]


def test_a_running_workflow_with_no_required_check_yet_keeps_the_gate_pending() -> None:
    """``rust.yml``'s ``check`` starts only after the platform jobs; while Rust runs without it,
    the required ``check`` from ci.yml must not pass the gate."""
    ci = {"path": ".github/workflows/ci.yml", "name": "CI", "event": "pull_request", "id": 2,
          "status": "completed", "conclusion": "success"}
    rust = {"path": ".github/workflows/rust.yml", "name": "Rust", "event": "pull_request", "id": 3,
            "status": "in_progress", "conclusion": None}
    gh = FakeGitHub()
    gh.workflow_run_list = [ci, rust]
    assert _state(gh) == "pending"
    assert gh.posted[-1][2].endswith("`Rust` is still in_progress")
    # A newer completed run of the same workflow replaces the running one.
    gh = FakeGitHub()
    gh.workflow_run_list = [rust, {**rust, "id": 4, "status": "completed", "conclusion": "success"}]
    assert _state(gh) == "success"
    # Push runs and pull_request_target (Gate) runs are not tier 1.
    gh = FakeGitHub()
    gh.workflow_run_list = [ci, {**rust, "event": "push"}, {**rust, "id": 5, "event": "pull_request_target"}]
    assert _state(gh) == "success"
    # Nor is a pull_request workflow outside the gate's tier-1 list: revoke never wakes for it.
    gh = FakeGitHub()
    gh.workflow_run_list = [
        ci,
        {"path": ".github/workflows/lint.yml", "name": "Lint", "event": "pull_request",
         "id": 6, "status": "completed", "conclusion": "failure"},
    ]
    assert _state(gh) == "success"
    # Unreadable workflow runs fail closed.
    gh = FakeGitHub()
    gh.workflow_run_fail = True
    assert _state(gh) == "pending"


def test_check_runs_are_tagged_with_their_workflow(capsys: pytest.CaptureFixture[str]) -> None:
    """The check suite of each run maps to the workflow run, whose path names the workflow."""

    class Api(GitHub):
        def __init__(self, runs_fail: bool | Exception = False) -> None:
            super().__init__("o/r", "t")
            self.runs_fail = runs_fail

        def call(self, method: str, path: str, body: Any = None) -> Any:
            if path.startswith(f"/commits/{SHA}/check-runs"):
                return {
                    "check_runs": [
                        {"name": "hygiene", "check_suite": {"id": 5}},
                        {"name": "other", "check_suite": {"id": 6}},
                    ]
                }
            if path.startswith(f"/actions/runs?head_sha={SHA}"):
                if "page=1" not in path:
                    return {"workflow_runs": []}
                if isinstance(self.runs_fail, Exception):
                    raise self.runs_fail
                if self.runs_fail:
                    raise urllib.error.HTTPError(path, 500, "boom", Message(), None)
                return {
                    "workflow_runs": [
                        {
                            "id": 9,
                            "check_suite_id": 5,
                            "path": ".github/workflows/hygiene.yml",
                            "event": "pull_request",
                        }
                    ]
                }
            raise AssertionError(path)

    runs = Api().check_runs(SHA)
    assert [r.get("workflow") for r in runs] == [".github/workflows/hygiene.yml pull_request", None]
    assert [r.get("workflow_run_id") for r in runs] == [9, None]
    assert [r.get("workflow") for r in Api(runs_fail=True).check_runs(SHA)] == [None, None]
    assert "every run counts" in capsys.readouterr().out
    # A network failure (not only an HTTP error) also leaves the runs untagged.
    for exc in (urllib.error.URLError("reset"), TimeoutError("slow")):
        assert [r.get("workflow") for r in Api(runs_fail=exc).check_runs(SHA)] == [None, None]
    # The sweep's budget still stops the job.
    with pytest.raises(BudgetSpent):
        Api(runs_fail=BudgetSpent("GET /actions/runs")).check_runs(SHA)


def test_a_missing_check_is_a_problem() -> None:
    assert tier1_problems([GREEN[0]], REQUIRED) == ["`hygiene` has not run on this commit"]


# --- revoke ----------------------------------------------------------------------------------


def test_a_failed_tier1_run_revokes_the_gate_and_others_do_not() -> None:
    gh = FakeGitHub()
    revoke(gh, SHA, "PR hygiene", "failure", "run")
    revoke(gh, SHA, "CI", "cancelled", "run")
    assert [state for _, state, _ in gh.posted] == ["failure"]
    assert gh.posted[0][2] == "PR hygiene concluded failure; fix it and push"
    gh = FakeGitHub()
    revoke(gh, SHA, "CI", "success", "run")
    assert gh.posted == []


def test_a_tier1_rerun_resets_the_gate_while_it_runs() -> None:
    gh = FakeGitHub()
    revoke(gh, SHA, "CI", "in_progress", "run")
    assert gh.posted == [(SHA, "pending", "CI is running again")]


# --- the automatic route ---------------------------------------------------------------------


def test_green_tier1_passes_the_gate() -> None:
    gh = FakeGitHub()
    assert _state(gh) == "success"
    assert gh.posted[0] == (SHA, "success", AUTO_SUCCESS)


def test_a_shared_head_keeps_the_gate_pending() -> None:
    gh = FakeGitHub()
    gh.heads = [7, 9]
    assert "open PR #9" in _reason(gh)


def test_hold_draft_and_conflicts_close_the_route() -> None:
    gh = FakeGitHub()
    gh.pr["labels"] = [{"name": HOLD}]
    assert "on `pr/hold`" in _reason(gh)
    gh = FakeGitHub()
    gh.pr["draft"] = True
    assert _state(gh) == "pending"
    gh = FakeGitHub()
    gh.pr["mergeable"] = False
    assert _state(gh) == "pending"


def test_revoke_skips_a_run_a_newer_run_of_its_workflow_replaced() -> None:
    """An old failed run finishing after its re-run must not re-fail the gate auto greened."""
    hygiene = {"path": ".github/workflows/hygiene.yml", "event": "pull_request"}
    done = {"status": "completed", "conclusion": "success"}
    gh = FakeGitHub()
    gh.workflow_run_list = [{**hygiene, "id": 10}, {**hygiene, "id": 11, **done}]
    revoke(gh, SHA, "PR hygiene", "failure", "run", run_id=10)
    assert gh.posted == []
    # The newest run's failure stands, and so does one from another workflow or trigger.
    revoke(gh, SHA, "PR hygiene", "failure", "run", run_id=11)
    gh.workflow_run_list += [{**hygiene, "id": 12, "event": "push"}]
    revoke(gh, SHA, "PR hygiene", "failure", "run", run_id=11)
    assert [state for _, state, _ in gh.posted] == ["failure", "failure"]
    # Only a newer run that passed replaces the failure: one that was cancelled or skipped carries
    # no verdict, and one still running may yet be cancelled (its success re-greens the gate).
    gh = FakeGitHub()
    for later in ("cancelled", "skipped", "failure", None):
        gh.posted.clear()
        gh.workflow_run_list = [
            {**hygiene, "id": 10},
            {**hygiene, "id": 11, "status": "completed" if later else "in_progress",
             "conclusion": later},
        ]
        revoke(gh, SHA, "PR hygiene", "failure", "run", run_id=10)
        assert len(gh.posted) == 1, later
    # Without the runs (a failed lookup, or no run id) the failure stands: fail closed.
    gh = FakeGitHub()
    gh.workflow_run_fail = True
    revoke(gh, SHA, "PR hygiene", "failure", "run", run_id=10)
    revoke(gh, SHA, "PR hygiene", "failure", "run")
    assert [state for _, state, _ in gh.posted] == ["failure", "failure"]


def test_a_failed_tier1_leaves_the_gate_to_revoke_and_a_running_one_waits() -> None:
    gh = FakeGitHub()
    gh.runs = [GREEN[0], {**GREEN[1], "conclusion": "failure"}]
    assert _state(gh) == "none"
    gh = FakeGitHub()
    gh.runs = [GREEN[0], {**GREEN[1], "status": "in_progress"}]
    assert _state(gh) == "pending"


def test_auto_for_a_sha_needs_exactly_one_open_pr() -> None:
    gh = FakeGitHub()
    auto_for_sha(gh, SHA, REQUIRED, "run")
    assert gh.posted[-1][1] == "success"
    gh = FakeGitHub()
    gh.heads = [7, 9]
    auto_for_sha(gh, SHA, REQUIRED, "run")
    assert gh.posted == []


def test_hold_label_changes_re_evaluate_the_route() -> None:
    gh = FakeGitHub()
    assert guard(gh, _event("unlabeled", label=HOLD), REQUIRED, "run") is False
    assert gh.posted[-1][1] == "success"


def test_draft_conversions_re_evaluate_the_route() -> None:
    gh = FakeGitHub()
    gh.pr["draft"] = True
    assert guard(gh, _event("converted_to_draft"), REQUIRED, "run") is False
    assert gh.posted[-1][1:] == ("pending", "automatic route: the PR is a draft")


def test_a_base_change_makes_earlier_evidence_stale() -> None:
    gh = FakeGitHub()
    gh.base_changed = "2"  # after the check runs started ("1")
    assert "before the PR's base changed" in _reason(gh)
    gh = FakeGitHub()
    gh.base_changed = "0"
    assert _state(gh) == "success"


def test_a_rerun_after_a_base_change_clears_the_stale_evidence() -> None:
    """Re-running each workflow on the head counts, though the earlier runs stay listed.

    The review is a separate rule: one submitted before the base change is stale until the
    review runs again.
    """
    gh = FakeGitHub()
    gh.base_changed = "2026-10-20T04:10:00Z"  # after REVIEWED_AT
    old = [
        {**run, "workflow": f"{run['name']}.yml", "id": 1, "started_at": "2026-10-20T03:00:00Z"}
        for run in GREEN
    ]
    new = [{**run, "started_at": "2026-10-20T04:20:00Z", "id": 2} for run in old]
    gh.runs = old
    assert "before the PR's base changed" in _reason(gh)
    gh.runs = old + new
    assert "predates the PR's base change" in _reason(gh)
    gh.review_list = [{**REVIEW, "submitted_at": "2026-10-20T04:30:00Z"}]
    gh.review_run_list = [{**REVIEW_RUN, "created_at": "2026-10-20T04:24:00Z"}]
    gh.review_job_of = {
        11: [
            {**REVIEW_JOB, "started_at": "2026-10-20T04:25:00Z", "completed_at": "2026-10-20T04:31:00Z"}
        ]
    }
    gh.posted.clear()
    assert _state(gh) == "success"


# --- the write is checked after it lands -----------------------------------------------------


def test_a_change_that_lands_after_the_success_write_is_repaired() -> None:
    for later in (
        {"draft": True},
        {"labels": [{"name": HOLD}]},
        {"mergeable": False},
    ):
        gh = FakeGitHub()
        gh.later, gh.later_from = later, 3
        auto(gh, 7, REQUIRED, "run")
        assert [state for _, state, _ in gh.posted] == ["success", "pending"], later
        assert CHANGED in gh.posted[-1][2]


def test_removing_ai_review_while_a_judgement_runs_re_pends_an_outsider() -> None:
    gh = FakeGitHub({"author_association": "CONTRIBUTOR", "labels": [{"name": REVIEW_LABEL}]})
    gh.later, gh.later_from = {"labels": []}, 3
    auto(gh, 7, REQUIRED, "run")
    assert [state for _, state, _ in gh.posted] == ["success", "pending"]
    assert CHANGED in gh.posted[-1][2]


def test_removing_ai_review_from_a_trusted_pr_mid_judgement_keeps_the_success() -> None:
    gh = FakeGitHub({"labels": [{"name": REVIEW_LABEL}]})
    gh.later, gh.later_from = {"labels": []}, 3
    auto(gh, 7, REQUIRED, "run")
    assert [state for _, state, _ in gh.posted] == ["success"]


def test_recomputed_mergeability_is_judged_again_instead_of_left_pending() -> None:
    """A base move makes `mergeable` null after the write; no event ends that."""
    gh = FakeGitHub()
    gh.later, gh.later_from = {"mergeable": None}, 3
    gh.recovers_after = 2  # the re-judgement's read sees it computed again
    auto(gh, 7, REQUIRED, "run")
    assert [state for _, state, _ in gh.posted] == ["success", "pending", "success"]


def test_mergeability_that_stays_unknown_gives_up_after_the_re_judgements() -> None:
    gh = FakeGitHub()
    gh.later, gh.later_from = {"mergeable": None}, 3
    auto(gh, 7, REQUIRED, "run")
    states = [state for _, state, _ in gh.posted]
    assert states[-1] == "pending"
    assert "merges cleanly" in gh.posted[-1][2]  # fail closed, with the reason
    assert len(states) <= 2 * (ci_gate.REJUDGES + 1)


def test_a_sweep_never_re_judges() -> None:
    gh = FakeGitHub()
    gh.later, gh.later_from = {"mergeable": None}, 3
    auto(gh, 7, REQUIRED, "run", wait=False)
    assert [state for _, state, _ in gh.posted] == ["success", "pending"]


def test_a_retarget_while_auto_runs_posts_no_success() -> None:
    gh = FakeGitHub()
    gh.retarget_to = "release"
    auto(gh, 7, REQUIRED, "run")
    assert gh.posted == []


def test_a_label_or_draft_while_auto_runs_posts_no_success() -> None:
    for later in (
        {"labels": [{"name": HOLD}]},
        {"draft": True},
        {"state": "closed"},
    ):
        gh = FakeGitHub()
        gh.later = later
        auto(gh, 7, REQUIRED, "run")
        assert gh.posted == [], later


def test_a_conflict_seen_before_the_write_posts_no_success() -> None:
    gh = FakeGitHub()
    gh.later = {"mergeable": False}
    auto(gh, 7, REQUIRED, "run")
    assert gh.posted == []


class _OutOfTimeAfterWrite(FakeGitHub):
    """The sweep's time runs out right after the success write."""

    def pull(self, number: int, wait: bool = True) -> dict[str, Any]:
        if self.posted:
            raise BudgetSpent("GET /pulls/7")
        return super().pull(number, wait)


def test_a_success_that_cannot_be_re_checked_does_not_stand() -> None:
    gh = _OutOfTimeAfterWrite()
    gh.gates[SHA] = AUTO_PENDING + "a problem solved since"
    sweep(gh, REQUIRED, "run")
    assert [state for _, state, _ in gh.posted] == ["success", "pending"]
    assert UNCHECKED in gh.posted[-1][2]


class _ReadFailsAfterWrite(FakeGitHub):
    """GitHub fails the read that checks a success write."""

    def pull(self, number: int, wait: bool = True) -> dict[str, Any]:
        if self.posted:
            raise urllib.error.URLError("connection reset")
        return super().pull(number, wait)


def test_a_success_whose_check_fails_is_set_back_and_the_error_raised() -> None:
    gh = _ReadFailsAfterWrite()
    with pytest.raises(urllib.error.URLError):
        auto(gh, 7, REQUIRED, "run")
    assert [state for _, state, _ in gh.posted] == ["success", "pending"]


class _SecondPrOpensDuringWrite(FakeGitHub):
    """Another PR with the same head opens between the judged reads and the success write."""

    def open_pulls_with_head(self, sha: str) -> list[int]:
        return [7, 9] if self.posted else [7]


def test_a_shared_head_that_appears_during_the_write_is_repaired() -> None:
    gh = _SecondPrOpensDuringWrite()
    auto(gh, 7, REQUIRED, "run")
    assert [state for _, state, _ in gh.posted] == ["success", "pending"]
    assert "open PR #9" in gh.posted[-1][2]


def test_a_shared_head_is_repaired_even_when_this_pr_moved_on() -> None:
    gh = _SecondPrOpensDuringWrite()
    gh.later, gh.later_from = {"head": {"sha": "c" * 40}}, 3  # a new commit lands after the write
    auto(gh, 7, REQUIRED, "run")
    assert [(sha, state) for sha, state, _ in gh.posted] == [(SHA, "success"), (SHA, "pending")]


class _HeadsReadFails(FakeGitHub):
    """GitHub fails the shared-head read that checks a success write."""

    def open_pulls_with_head(self, sha: str) -> list[int]:
        if self.posted:
            raise urllib.error.URLError("connection reset")
        return [7]


def test_a_failed_shared_head_check_sets_the_success_back() -> None:
    gh = _HeadsReadFails()
    with pytest.raises(urllib.error.URLError):
        auto(gh, 7, REQUIRED, "run")
    assert [state for _, state, _ in gh.posted] == ["success", "pending"]
    assert UNCHECKED in gh.posted[-1][2]


# --- the sweep -------------------------------------------------------------------------------


def test_the_sweep_re_checks_only_what_the_automatic_route_posted() -> None:
    gh = FakeGitHub()
    gh.gates[SHA] = AUTO_SUCCESS
    sweep(gh, REQUIRED, "run")
    assert gh.posted == []  # identical periodic evaluations are a no-op
    gh = FakeGitHub()
    gh.gates[SHA] = WAITING
    sweep(gh, REQUIRED, "run")
    assert gh.posted == []
    gh = FakeGitHub()
    gh.gates[SHA] = AUTO_PENDING + "a problem solved since"
    sweep(gh, REQUIRED, "run")  # nothing is wrong now
    assert gh.posted[-1][1] == "success"


def test_the_sweep_re_checks_a_tier1_failure() -> None:
    """A failure posted while the runs could not be read must not stick once tier 1 passes."""
    for failed in ("PR hygiene concluded failure; fix it and push",  # revoke
                   "`hygiene` concluded failure; fix it and push"):  # guard, on a base change
        gh = FakeGitHub()
        gh.gates[SHA] = failed
        sweep(gh, REQUIRED, "run")
        assert gh.posted[-1][1] == "success"
        gh = FakeGitHub()
        gh.gates[SHA] = failed
        gh.runs = [GREEN[0], {**GREEN[1], "conclusion": "failure"}]
        sweep(gh, REQUIRED, "run")
        assert gh.posted == []  # still failing: the failure stays


def test_the_sweep_keeps_a_tier1_failure_no_required_check_shows() -> None:
    """A workflow whose latest run failed keeps the gate failed, whatever its check runs say."""
    hygiene = {"path": ".github/workflows/hygiene.yml", "event": "pull_request"}
    rust = {"path": ".github/workflows/rust.yml", "event": "pull_request"}
    failed = "Rust concluded startup_failure; fix it and push"
    gh = FakeGitHub()
    gh.gates[SHA] = failed
    gh.workflow_run_list = [{**rust, "id": 3, "status": "completed", "conclusion": "startup_failure"}]
    sweep(gh, REQUIRED, "run")
    assert gh.posted == []
    # Superseded by a run of the same workflow that passed: re-judged. One still queued or
    # running has no verdict yet, so the failure stays until it passes.
    for later, posted in (({"status": "completed", "conclusion": "success"}, True),
                          ({"status": "in_progress", "conclusion": None}, False),
                          ({"status": "queued"}, False)):
        gh = FakeGitHub()
        gh.gates[SHA] = failed
        gh.workflow_run_list = [
            {**rust, "id": 3, "status": "completed", "conclusion": "failure"},
            {**rust, "id": 4, **later},
            {**hygiene, "id": 5, "status": "completed", "conclusion": "success"},
        ]
        sweep(gh, REQUIRED, "run")
        assert (gh.posted[-1][1] == "success" if posted else gh.posted == []), later
    # A cancelled newer run supersedes nothing; unreadable runs keep the failure.
    gh = FakeGitHub()
    gh.gates[SHA] = failed
    gh.workflow_run_list = [
        {**rust, "id": 3, "status": "completed", "conclusion": "failure"},
        {**rust, "id": 4, "status": "completed", "conclusion": "cancelled"},
    ]
    sweep(gh, REQUIRED, "run")
    gh.workflow_run_fail = True
    sweep(gh, REQUIRED, "run")
    assert gh.posted == []
    # The Gate's own pull_request_target runs are not tier 1.
    gh = FakeGitHub()
    gh.gates[SHA] = failed
    gh.workflow_run_list = [
        {"path": ".github/workflows/gate.yml", "event": "pull_request_target", "id": 6,
         "status": "completed", "conclusion": "failure"},
    ]
    sweep(gh, REQUIRED, "run")
    assert gh.posted[-1][1] == "success"


def test_the_sweep_leaves_an_uncomputed_mergeable_for_the_next_sweep() -> None:
    gh = FakeGitHub()
    gh.gates[SHA] = AUTO_SUCCESS
    gh.pr["mergeable"] = None
    sweep(gh, REQUIRED, "run")
    assert gh.waits == [False]
    assert gh.posted == []  # no 30 s wait, and nothing else is wrong: left as it is
    auto(gh, 7, REQUIRED, "run")  # an event-driven run still waits and then says why
    assert gh.waits[1] is True
    assert gh.posted[-1][1] == "pending"


def test_an_uncomputed_mergeable_still_fails_closed_on_other_problems() -> None:
    gh = FakeGitHub()
    gh.gates[SHA] = AUTO_SUCCESS
    gh.pr["mergeable"] = None
    gh.pr["labels"] = [{"name": HOLD}]  # a hold while GitHub recomputes mergeability
    sweep(gh, REQUIRED, "run")
    assert gh.posted[-1][1] == "pending"
    assert "pr/hold" in gh.posted[-1][2]


def test_the_sweep_stops_when_its_budget_is_spent() -> None:
    gh = FakeGitHub()
    gh.gates[SHA] = AUTO_PENDING + "a problem"
    sweep(gh, REQUIRED, "run", budget_s=0)
    assert gh.posted == []


class _SlowGitHub(FakeGitHub):
    """A sweep whose time runs out in the middle of a PR (or while listing them)."""

    def __init__(self, listing: bool = False) -> None:
        super().__init__()
        self.listing = listing

    def open_pulls(self) -> list[dict[str, Any]]:
        assert self.deadline is not None  # the listing runs under the deadline
        if self.listing:
            raise BudgetSpent("GET /pulls")
        return super().open_pulls()

    def gate_description(self, sha: str) -> str:
        raise BudgetSpent("GET /commits/x/status")


def test_a_sweep_that_runs_out_stops_cleanly() -> None:
    for listing in (False, True):
        gh = _SlowGitHub(listing)
        sweep(gh, REQUIRED, "run")
        assert gh.posted == []
        assert gh.deadline is None


class _ManyPulls(FakeGitHub):
    """Three open PRs; records the order the sweep looks at them."""

    def __init__(self) -> None:
        super().__init__()
        self.seen: list[str] = []

    def open_pulls(self) -> list[dict[str, Any]]:
        return [{"number": n, "labels": [], "head": {"sha": str(n)}} for n in (9, 7, 8)]

    def gate_description(self, sha: str) -> str:
        self.seen.append(sha)
        return ""


def test_the_sweep_starts_one_pr_further_each_slot(monkeypatch: pytest.MonkeyPatch) -> None:
    orders = []
    for slot in (0, 1, 2, 3):
        monkeypatch.setattr(time, "time", lambda slot=slot: slot * SWEEP_SLOT_S + 5.0)
        gh = _ManyPulls()
        sweep(gh, REQUIRED, "run")
        orders.append(gh.seen)
    assert orders == [["7", "8", "9"], ["8", "9", "7"], ["9", "7", "8"], ["7", "8", "9"]]


# --- the client's timeouts and budget --------------------------------------------------------


def test_an_http_error_near_the_deadline_stays_an_error(monkeypatch: pytest.MonkeyPatch) -> None:
    def refused(*args: Any, **kwargs: Any) -> Any:
        raise urllib.error.HTTPError("u", 502, "bad gateway", Message(), None)

    monkeypatch.setattr(urllib.request, "urlopen", refused)
    gh = GitHub("o/r", "t")
    gh.deadline = time.monotonic() + 0.5
    with pytest.raises(urllib.error.HTTPError):
        gh.call("GET", "/pulls/7")


class _Flaky:
    """``urlopen`` that answers ``codes`` as HTTP errors in turn, then 200 with ``[]``."""

    def __init__(self, *codes: int) -> None:
        self.codes = list(codes)
        self.sent: list[str] = []

    def __call__(self, request: urllib.request.Request, timeout: float) -> Any:
        self.sent.append(f"{request.get_method()} {request.full_url}")
        if self.codes:
            code = self.codes.pop(0)
            raise urllib.error.HTTPError("u", code, "error", Message(), None)
        return io.BytesIO(b"[]")


@pytest.mark.parametrize("code", [429, 500, 502, 503, 504])
def test_a_transient_server_error_is_retried(monkeypatch: pytest.MonkeyPatch, code: int) -> None:
    flaky = _Flaky(code)  # run 39808716894: a 500, then 200 a minute later
    monkeypatch.setattr(urllib.request, "urlopen", flaky)
    assert GitHub("o/r", "t").open_pulls_with_head(SHA) == []
    assert len(flaky.sent) == 2


def test_a_server_error_that_persists_stays_an_error(monkeypatch: pytest.MonkeyPatch) -> None:
    flaky = _Flaky(*[500] * (CALL_RETRIES + 1))
    monkeypatch.setattr(urllib.request, "urlopen", flaky)
    with pytest.raises(urllib.error.HTTPError):
        GitHub("o/r", "t").call("GET", "/pulls/7")
    assert len(flaky.sent) == CALL_RETRIES + 1


def test_a_client_error_is_not_retried(monkeypatch: pytest.MonkeyPatch) -> None:
    flaky = _Flaky(404)
    monkeypatch.setattr(urllib.request, "urlopen", flaky)
    with pytest.raises(urllib.error.HTTPError):
        GitHub("o/r", "t").call("GET", "/pulls/7")
    assert len(flaky.sent) == 1


@pytest.mark.parametrize(
    ("path", "body"),
    [
        ("/issues/7/comments", {"body": "hi"}),  # a second comment
        (f"/actions/workflows/{REVIEW_WORKFLOW}/dispatches", {"ref": "main"}),  # a second run
        ("/actions/runs/11/rerun", None),
    ],
)
def test_a_write_that_is_not_idempotent_is_not_retried(
    monkeypatch: pytest.MonkeyPatch, path: str, body: Any
) -> None:
    flaky = _Flaky(502)  # a 502 may follow a write that landed
    monkeypatch.setattr(urllib.request, "urlopen", flaky)
    with pytest.raises(urllib.error.HTTPError):
        GitHub("o/r", "t").call("POST", path, body)
    assert len(flaky.sent) == 1


def test_idempotent_writes_are_retried(monkeypatch: pytest.MonkeyPatch) -> None:
    gh = GitHub("o/r", "t")
    for write in (
        lambda: gh.status(SHA, "pending", "automatic route: a problem"),
        lambda: gh.remove_label(7),
        lambda: gh.call("POST", "https://api.github.com/graphql", {"query": "{viewer{login}}"}),
    ):
        flaky = _Flaky(500)
        monkeypatch.setattr(urllib.request, "urlopen", flaky)
        write()
        assert len(flaky.sent) == 2


def test_a_retry_never_waits_past_the_deadline(monkeypatch: pytest.MonkeyPatch) -> None:
    flaky = _Flaky(500, 500)
    monkeypatch.setattr(urllib.request, "urlopen", flaky)
    gh = GitHub("o/r", "t")
    gh.deadline = time.monotonic() + RETRY_BACKOFF_S / 2  # no time for the pause
    with pytest.raises(urllib.error.HTTPError):
        gh.call("GET", "/pulls/7")
    assert len(flaky.sent) == 1
    # A fail-closed write after the deadline still lands once, but is not retried: 150 + 10 < 180.
    gh.deadline = time.monotonic() - 1
    with pytest.raises(urllib.error.HTTPError):
        gh.status(SHA, "pending", "automatic route: a problem")
    assert len(flaky.sent) == 2


def test_a_graphql_read_is_bounded_by_the_deadline() -> None:
    gh = GitHub("o/r", "t")
    gh.deadline = time.monotonic() - 1
    with pytest.raises(BudgetSpent):
        gh.call("POST", "https://api.github.com/graphql", {"query": "{viewer{login}}"})


def test_a_status_write_lands_after_the_deadline(monkeypatch: pytest.MonkeyPatch) -> None:
    sent: list[tuple[str, float]] = []

    class Answer:
        def __enter__(self) -> Answer:
            return self

        def __exit__(self, *args: Any) -> None:
            return None

        def read(self) -> bytes:
            return b""

    def urlopen(request: urllib.request.Request, timeout: float) -> Answer:
        sent.append((request.get_method(), timeout))
        return Answer()

    monkeypatch.setattr(urllib.request, "urlopen", urlopen)
    gh = GitHub("o/r", "t")
    gh.deadline = time.monotonic() - 1  # reads are refused ...
    gh.status(SHA, "pending", "automatic route: a problem")  # ... a fail-closed write is not
    assert sent == [("POST", 10.0)]
    with pytest.raises(BudgetSpent):  # success is held: it would land unverified
        gh.status(SHA, "success", AUTO_SUCCESS)
    assert sent == [("POST", 10.0)]


def test_a_clipped_call_that_times_out_is_the_budget(monkeypatch: pytest.MonkeyPatch) -> None:
    def slow(*args: Any, **kwargs: Any) -> Any:
        raise TimeoutError("timed out")

    monkeypatch.setattr(urllib.request, "urlopen", slow)
    gh = GitHub("o/r", "t")
    gh.deadline = time.monotonic() + 0.5  # the call is clipped and runs out
    with pytest.raises(BudgetSpent):
        gh.call("GET", "/pulls/7")
    gh.deadline = time.monotonic() + 60  # time left: a real failure stays one
    with pytest.raises(TimeoutError):
        gh.call("GET", "/pulls/7")


def test_no_api_call_is_made_after_the_deadline() -> None:
    gh = GitHub("o/r", "t")
    gh.deadline = time.monotonic() - 1
    with pytest.raises(BudgetSpent):
        gh.call("GET", "/pulls/7")


# --- the AI review (ADR-0005) ----------------------------------------------------------------


def _ledger(*findings: tuple[str, str]) -> str:
    """A reviewer ledger marker holding ``findings`` as (id, status)."""
    state = {"findings": [{"id": fid, "status": status} for fid, status in findings]}
    packed = base64.urlsafe_b64encode(zlib.compress(json.dumps(state).encode())).decode()
    return f"<!-- opencode-review:state={packed.rstrip('=')} -->"


def test_a_clean_review_of_the_head_passes_the_gate() -> None:
    gh = FakeGitHub()
    assert _state(gh) == "success"
    assert gh.posted[0][2] == AUTO_SUCCESS
    assert gh.dispatched == []


def test_green_tier1_without_a_review_dispatches_one_and_waits() -> None:
    gh = FakeGitHub()
    gh.review_list, gh.review_run_list = [], []
    assert _reason(gh) == f"{AUTO_PENDING}{NO_REVIEW}; review requested"
    assert gh.dispatched == [(7, SHA)]


def test_no_review_is_dispatched_before_tier1_passes() -> None:
    gh = FakeGitHub()
    gh.review_list, gh.review_run_list = [], []
    gh.runs = [GREEN[0], {**GREEN[1], "status": "in_progress", "conclusion": None}]
    assert _state(gh) == "pending"
    assert gh.dispatched == []


def test_a_draft_gets_no_review() -> None:
    gh = FakeGitHub({"draft": True})
    gh.review_list, gh.review_run_list = [], []
    assert _state(gh) == "pending"
    assert gh.dispatched == []


def test_an_outsiders_pr_gets_an_automatic_fork_review_request() -> None:
    gh = FakeGitHub({"author_association": "CONTRIBUTOR"})
    gh.review_list, gh.review_run_list = [], []
    assert _reason(gh) == f"{AUTO_PENDING}{FORK_REVIEW}; fork review requested"
    assert gh.fork_dispatched == [(7, SHA)]
    assert gh.dispatched == []


def test_a_running_review_is_not_dispatched_again() -> None:
    gh = FakeGitHub()
    gh.review_list = []
    gh.review_run_list = [{**REVIEW_RUN, "status": "in_progress", "conclusion": None}]
    assert _reason(gh) == f"{AUTO_PENDING}{NO_REVIEW}; review running"
    assert gh.dispatched == []


def test_blocking_findings_keep_the_gate_pending() -> None:
    gh = FakeGitHub()
    body = f"{REVIEW_HEADING}\n\n**Verdict: ❌ 2 blocking findings.**\n\n{MARK}"
    gh.review_list = [{**REVIEW, "body": body}]
    assert "has blocking findings" in _reason(gh)


def test_the_verdict_counts_only_on_its_own_line() -> None:
    gh = FakeGitHub()
    body = f"{REVIEW_HEADING}\n\nSummary.\n\n{REVIEW_CLEAN}\n\n{MARK}"
    gh.review_list = [{**REVIEW, "body": body}]
    assert "has blocking findings" in _reason(gh)


def test_a_review_no_run_vouches_for_is_reviewed_again_forced() -> None:
    """#95 F6: a review from a nameless pre-#94 run is ignored, and a forced review replaces it."""
    gh = FakeGitHub()
    gh.review_run_list = []  # the run that posted it is named "OpenCode review of"
    assert _reason(gh) == f"{AUTO_PENDING}{UNATTRIBUTED}; review requested"
    assert gh.dispatched == [(7, SHA)] and gh.forced == [True]
    # a fresh review is not forced
    gh = FakeGitHub()
    gh.review_list, gh.review_run_list = [], []
    _reason(gh)
    assert gh.forced == [False]


def test_a_forced_review_that_left_no_review_is_re_run_by_the_sweep() -> None:
    """#95 F7: the forced run exists but started after the old review, and posted nothing."""
    gh = FakeGitHub()
    after = "2026-10-20T04:30:00Z"  # created after REVIEWED_AT; it ended long before now
    gh.review_run_list = [{**REVIEW_RUN, "created_at": after, "run_started_at": after}]
    gh.review_job_of = {11: [{**REVIEW_JOB, "started_at": after, "completed_at": after}]}
    auto(gh, 7, REQUIRED, "run", wait=False)
    assert gh.reran == ["/actions/runs/11/rerun"]
    assert gh.posted[-1][2] == f"{AUTO_PENDING}{UNATTRIBUTED}; review re-run (2/3)"
    assert gh.dispatched == []  # the run exists: it is re-run, not dispatched again


def test_a_review_of_another_commit_or_by_someone_else_does_not_count() -> None:
    gh = FakeGitHub()
    gh.review_list = [
        {**REVIEW, "body": CLEAN.replace(SHA, OLD)},
        {**REVIEW, "user": {"login": "dev"}},
    ]
    assert NO_REVIEW in _reason(gh)


def test_a_review_outside_mains_review_run_does_not_count() -> None:
    gh = FakeGitHub()
    gh.review_list = [{**REVIEW, "submitted_at": "2026-10-20T05:00:00Z"}]
    assert "did not come from main's review workflow" in _reason(gh)
    gh = FakeGitHub()
    gh.review_job_of = {11: [{**REVIEW_JOB, "conclusion": "failure"}]}
    assert "did not come from main's review workflow" in _reason(gh)
    gh = FakeGitHub()
    gh.review_job_of = {}  # a run with no review job yet
    assert "did not come from main's review workflow" in _reason(gh)


def test_review_jobs_are_read_only_when_they_can_decide() -> None:
    """A blocking review needs no job; a run that started after the review cannot have posted it."""
    gh = FakeGitHub()
    body = f"{REVIEW_HEADING}\n\n**Verdict: ❌ 1 blocking finding.**\n\n{MARK}"
    gh.review_list = [{**REVIEW, "body": body}]
    _reason(gh)
    assert gh.job_reads == []
    gh = FakeGitHub()
    later = {**REVIEW_RUN, "id": 12, "created_at": "2026-10-20T05:00:00Z"}
    gh.review_run_list = [later, dict(REVIEW_RUN)]
    assert _state(gh) == "success"
    assert gh.job_reads == [11]


def test_a_re_run_does_not_hide_the_review_an_earlier_attempt_posted() -> None:
    """#95 F5: the latest attempt's job started after the review; the first attempt's posted it."""
    gh = FakeGitHub()
    six = "2026-10-20T06:00:00Z"  # a re-run moves the run's run_started_at; created_at stays
    rerun = {**REVIEW_JOB, "started_at": six, "completed_at": "2026-10-20T06:01:00Z"}
    gh.review_run_list = [{**REVIEW_RUN, "run_attempt": 2, "run_started_at": six}]
    gh.review_job_of = {11: [dict(REVIEW_JOB), rerun]}
    assert _state(gh) == "success"


def test_a_review_counts_while_its_run_is_still_going() -> None:
    """#94: wake-gate re-judges the PR from inside the review run, which has not ended yet."""
    gh = FakeGitHub()
    gh.review_run_list = [
        {**REVIEW_RUN, "status": "in_progress", "conclusion": None, "updated_at": REVIEWED_AT}
    ]
    assert _state(gh) == "success"
    assert gh.dispatched == []


def test_a_review_older_than_a_base_change_does_not_count() -> None:
    gh = FakeGitHub()
    gh.runs = [{**run, "started_at": "2026-10-20T05:00:00Z"} for run in GREEN]
    gh.base_changed = "2026-10-20T04:30:00Z"
    assert "predates the PR's base change" in _reason(gh)


def test_record_docs_of_a_member_need_no_review() -> None:
    gh = FakeGitHub()
    gh.review_list, gh.review_run_list = [], []
    gh.paths = [
        "docs/updates/2026-10-22-x.md",
        "docs/status/2026-10-22-x.md",
        "docs/lessons/x.md",
        "docs/research/x.md",
    ]
    assert _state(gh) == "success"
    assert gh.dispatched == []


@pytest.mark.parametrize(
    "path",
    [
        "README.md",
        "docs/adr/0003-x.md",
        "docs/current-status.md",
        "docs/protocols/invariants-and-privacy.md",
        "docs/procedures/verification.md",
        "docs/windows-driver.md",
    ],
)
def test_other_docs_of_a_member_are_reviewed(path: str) -> None:
    gh = FakeGitHub()
    gh.review_list, gh.review_run_list = [], []
    gh.paths = ["docs/status/2026-10-22-x.md", path]
    assert _state(gh) == "pending"
    assert gh.dispatched == [(7, SHA)]


def test_an_outsiders_docs_only_pr_waits_without_automatic_review() -> None:
    gh = FakeGitHub({"author_association": "CONTRIBUTOR"})
    gh.review_list, gh.review_run_list = [], []
    gh.paths = ["docs/updates/2026-10-22-x.md", "docs/status/2026-10-22-x.md"]
    assert _reason(gh) == f"{AUTO_PENDING}{EXTERNAL_EXEMPT_DOCS}"
    assert gh.dispatched == [] and gh.fork_dispatched == []


def test_an_outsider_with_ai_review_and_a_clean_review_passes() -> None:
    gh = FakeGitHub({"author_association": "CONTRIBUTOR", "labels": [{"name": REVIEW_LABEL}]})
    assert _state(gh) == "success"
    assert gh.posted[0][2] == AUTO_SUCCESS
    assert gh.dispatched == []


def test_an_outsiders_pr_with_ai_review_dispatches_the_review() -> None:
    gh = FakeGitHub({"author_association": "CONTRIBUTOR", "labels": [{"name": REVIEW_LABEL}]})
    gh.review_list, gh.review_run_list = [], []
    assert _reason(gh) == f"{AUTO_PENDING}{NO_REVIEW}; review requested"
    assert gh.dispatched == [(7, SHA)]


def test_an_outsiders_docs_only_pr_with_ai_review_is_reviewed() -> None:
    gh = FakeGitHub({"author_association": "CONTRIBUTOR", "labels": [{"name": REVIEW_LABEL}]})
    gh.review_list, gh.review_run_list = [], []
    gh.paths = ["docs/updates/2026-10-22-x.md", "docs/status/2026-10-22-x.md"]
    assert _reason(gh) == f"{AUTO_PENDING}{NO_REVIEW}; review requested"
    assert gh.dispatched == [(7, SHA)]


def test_open_findings_need_an_answer() -> None:
    def gh_with(comments: list[dict[str, Any]]) -> FakeGitHub:
        gh = FakeGitHub()
        ledger = _ledger(("F1", "open"), ("F2", "fixed"))
        gh.review_list = [{**REVIEW, "body": f"{CLEAN}\n{ledger}"}]
        gh.comment_list = comments
        return gh

    assert "1 unanswered OpenCode finding(s): F1" in _reason(gh_with([]))
    by_author = {"user": {"login": "dev"}, "created_at": "2026-10-20T04:10:00Z", "body": "F1: done"}
    assert _state(gh_with([by_author])) == "success"
    by_other = {**by_author, "user": {"login": "x"}}
    assert _state(gh_with([by_other])) == "pending"


def test_a_resolved_finding_thread_answers_it() -> None:
    gh = FakeGitHub()
    gh.review_list = [{**REVIEW, "body": CLEAN + "\n" + _ledger(("F1", "open"))}]
    gh.thread_list = [
        {
            "resolved": True,
            "author": REVIEW_AUTHOR,
            "body": "<!-- opencode-review:finding=F1 --> x",
            "replies": [],
        }
    ]
    assert _state(gh) == "success"


def test_a_broken_ledger_keeps_the_gate_pending() -> None:
    gh = FakeGitHub()
    gh.review_list = [{**REVIEW, "body": CLEAN + "\n<!-- opencode-review:state=AAAA -->"}]
    assert "ledger is missing or invalid" in _reason(gh)


def test_the_sweep_re_runs_a_review_run_that_left_no_review() -> None:
    gh = FakeGitHub()
    ended = ci_gate._epoch(REVIEW_RUN["updated_at"])
    assert ended is not None
    pull = gh.pr
    assert request_review(gh, pull, sweeping=True, now=ended + 60) == ""  # too recent
    assert request_review(gh, pull, sweeping=False, now=ended + 900) == ""  # events never re-run
    assert request_review(gh, pull, sweeping=True, now=ended + 900) == "review re-run (2/3)"
    assert gh.reran == ["/actions/runs/11/rerun"]
    gh.review_run_list = [{**REVIEW_RUN, "run_attempt": 3}]
    assert request_review(gh, pull, sweeping=True, now=ended + 900) == ""  # attempts spent
    gh.review_run_list = [{**REVIEW_RUN, "conclusion": "cancelled"}]
    assert request_review(gh, pull, sweeping=True, now=ended + 900) == ""  # a newer head won


def test_a_model_written_concluded_is_not_a_tier1_failure() -> None:
    gh = FakeGitHub()
    gh.review_list = [{**REVIEW, "body": f"{REVIEW_HEADING}\n\n`check` concluded badly\n\n{MARK}"}]
    assert _state(gh) == "pending"  # posted, not left to revoke


# --- the collaborator label `ai-review` ------------------------------------------------------


def _ai_event(sender: str = "maintainer") -> dict[str, Any]:
    event = _event("labeled", label=REVIEW_LABEL, labels=(REVIEW_LABEL,))
    event["sender"] = {"login": sender}
    return event


@pytest.mark.parametrize("sender", ["dev", "maintainer"])
def test_a_collaborators_ai_review_dispatches_the_review(sender: str) -> None:
    gh = FakeGitHub({"author_association": "CONTRIBUTOR", "labels": [{"name": REVIEW_LABEL}]})
    gh.review_list, gh.review_run_list = [], []
    assert guard(gh, _ai_event(sender), REQUIRED, "run") is False
    assert gh.removed == 0
    assert gh.comments == []
    assert gh.dispatched == [(7, SHA)]
    assert gh.posted[-1][:2] == (SHA, "pending")


def test_ai_review_from_a_non_collaborator_is_removed() -> None:
    gh = FakeGitHub({"author_association": "CONTRIBUTOR", "labels": [{"name": REVIEW_LABEL}]})
    gh.review_list, gh.review_run_list = [], []
    assert guard(gh, _ai_event("outsider"), REQUIRED, "run") is False
    assert gh.removed == 1
    assert "only a collaborator" in gh.comments[0]
    assert all(state != "success" for _, state, _ in gh.posted)
    assert gh.dispatched == []  # an outsider's PR without the label stays pending


def test_a_user_without_a_collaborator_record_has_no_role() -> None:
    class Gh(GitHub):
        def call(self, method: str, path: str, body: Any = None) -> Any:
            raise urllib.error.HTTPError(path, 404, "Not Found", Message(), None)

    assert Gh("o/r", "t").role("bot") == "none"


def test_ai_review_added_by_an_account_without_a_collaborator_record_is_removed() -> None:
    class Gh(FakeGitHub):
        def role(self, user: str) -> str:
            return GitHub.role(self, user)

        def call(self, method: str, path: str, body: Any = None) -> Any:
            if "/collaborators/" in path:
                raise urllib.error.HTTPError(path, 404, "Not Found", Message(), None)
            return super().call(method, path, body)

    gh = Gh({"author_association": "CONTRIBUTOR", "labels": [{"name": REVIEW_LABEL}]})
    gh.review_list, gh.review_run_list = [], []
    assert guard(gh, _ai_event("bot"), REQUIRED, "run") is False
    assert gh.removed == 1
    assert "only a collaborator" in gh.comments[0]
    assert gh.dispatched == []


def test_ai_review_does_not_skip_tier1() -> None:
    gh = FakeGitHub({"labels": [{"name": REVIEW_LABEL}]})
    gh.runs = [GREEN[0], {**GREEN[1], "conclusion": "failure"}]
    assert guard(gh, _ai_event(), REQUIRED, "run") is False
    assert gh.removed == 0
    assert all(state != "success" for _, state, _ in gh.posted)


def test_new_commits_and_edits_keep_ai_review() -> None:
    gh = FakeGitHub()
    assert guard(gh, _event("synchronize", labels=(REVIEW_LABEL,)), REQUIRED, "run") is False
    assert gh.posted == [(SHA, "pending", WAITING)]
    assert gh.removed == 0 and gh.comments == []
    for changes in (None, {"base": {"ref": {"from": "main"}}}):
        gh = FakeGitHub()
        event = _event("edited", labels=(REVIEW_LABEL,), changes=changes)
        assert guard(gh, event, REQUIRED, "run") is False
        assert gh.removed == 0 and gh.comments == []
        assert all(state != "success" for _, state, _ in gh.posted)


def test_an_outsider_without_ai_review_stays_pending_with_a_clean_review() -> None:
    gh = FakeGitHub({"author_association": "CONTRIBUTOR"})
    assert _reason(gh) == f"{AUTO_PENDING}{FORK_REVIEW}; fork review requested"


def test_removing_ai_review_returns_an_outsiders_pr_to_the_fork_route() -> None:
    gh = FakeGitHub({"author_association": "CONTRIBUTOR"})
    gh.gates[SHA] = f"{AUTO_PENDING}{NO_REVIEW}"  # it was pending on the review
    assert _reason(gh) == f"{AUTO_PENDING}{FORK_REVIEW}; fork review requested"
    assert gh.dispatched == [] and gh.fork_dispatched == [(7, SHA)]


def test_removing_ai_review_hands_back_to_auto(autos: list[int]) -> None:
    assert guard(FakeGitHub(), _event("unlabeled", label=REVIEW_LABEL), REQUIRED, "run") is False
    assert autos == [7]


def test_the_sweep_re_judges_a_legacy_ready_override_gate() -> None:
    gh = FakeGitHub()
    gh.gates[SHA] = LEGACY_OVERRIDE_SUCCESS
    sweep(gh, REQUIRED, "run")
    assert gh.posted[-1][1:] == ("success", AUTO_SUCCESS)
    gh = FakeGitHub({"author_association": "CONTRIBUTOR"})
    gh.gates[SHA] = LEGACY_OVERRIDE_SUCCESS
    sweep(gh, REQUIRED, "run")
    assert gh.posted[-1][:2] == (SHA, "pending")
    assert FORK_REVIEW in gh.posted[-1][2]
    gh = FakeGitHub()
    gh.review_list, gh.review_run_list = [], []
    gh.gates[SHA] = f"{LEGACY_OVERRIDE_PENDING}the PR is a draft; mark it ready for review first"
    sweep(gh, REQUIRED, "run")
    assert gh.dispatched == [(7, SHA)]


def test_the_sweep_leaves_a_green_pr_alone() -> None:
    gh = FakeGitHub({"labels": [{"name": REVIEW_LABEL}]})
    gh.gates[SHA] = AUTO_SUCCESS
    sweep(gh, REQUIRED, "run")
    assert gh.posted == []


def test_auto_preserves_startup_failure_without_a_check_run() -> None:
    gh = FakeGitHub()
    gh.gates[SHA] = "Rust concluded startup_failure; fix it and push"
    failed = {"path": ".github/workflows/rust.yml", "name": "Rust", "event": "pull_request",
              "id": 3, "status": "completed", "conclusion": "startup_failure"}
    gh.workflow_run_list = [failed, {**failed, "id": 4, "conclusion": "cancelled"}]
    auto(gh, 7, REQUIRED, "run")
    assert gh.posted == []
    gh.workflow_run_list.append({**failed, "id": 5, "conclusion": "success"})
    assert _state(gh) == "success"


# --- external governance ----------------------------------------------------------------------


def _external(**extra: Any) -> FakeGitHub:
    return FakeGitHub({"author_association": "CONTRIBUTOR", **extra})


@pytest.mark.parametrize(
    "path,expected",
    [
        (".github/workflows/ci.yml", True),
        (".github/pull_request_template.md", True),
        ("Makefile", True),
        ("makefile", True),
        ("GNUmakefile", True),
        ("conftest.py", True),
        ("scripts/conftest.py", True),
        ("scripts/tests/conftest.py", True),
        ("scripts/__init__.py", True),
        ("pytest.ini", True),
        ("pyproject.toml", True),
        ("setup.cfg", True),
        ("tox.ini", True),
        ("scripts/pytest.ini", True),
        ("scripts/pyproject.toml", True),
        ("scripts/setup.cfg", True),
        ("scripts/tox.ini", True),
        ("src/conftest.py", False),
        ("scripts/tests/test_ci_gate.py", True),
        ("scripts/ci_gate.py", True),
        ("scripts/ci_fork_review.py", True),
        ("scripts/actual.py", False),
        ("scripts/sub/ci_gate.py", False),
        ("README.md", False),
        ("scripts/tests.md", False),
    ],
)
def test_ci_definition_paths_are_not_trusted_from_forks(path: str, expected: bool) -> None:
    assert ci_gate.is_ci_definition_path(path) is expected


def test_entry_quota_keeps_the_oldest_two_external_prs_and_closes_the_newer() -> None:
    gh = _external(number=9, created_at="2026-10-16T00:00:00Z")
    base = gh.pr
    gh.open_pull_list = [
        {**base, "number": 1, "created_at": "2026-10-01T00:00:00Z", "draft": True},
        {**base, "number": 2, "created_at": "2026-10-02T00:00:00Z"},
        {**base, "number": 9, "created_at": "2026-10-16T00:00:00Z"},
    ]
    assert ci_gate.enforce_entry_quota(gh, gh.pr, "run") is True
    assert gh.closed == [9]
    assert "at most 2 open pull requests" in gh.comments[0]
    # a repeated evaluation (e.g. the close failed first) does not repeat the comment
    ci_gate.close_external_over_quota(gh, gh.pr, "run")
    assert len(gh.comments) == 1


def test_entry_quota_ignores_trusted_other_author_and_closed_prs() -> None:
    gh = _external()
    other = {**gh.pr, "number": 8, "user": {"login": "other", "id": 43}}
    trusted = {**gh.pr, "number": 9, "author_association": "MEMBER"}
    closed = {**gh.pr, "number": 10, "state": "closed"}
    gh.open_pull_list = [
        {**gh.pr, "number": 1, "created_at": "2026-10-01T00:00:00Z"},
        {**gh.pr, "number": 2, "created_at": "2026-10-02T00:00:00Z"},
        other,
        trusted,
        closed,
    ]
    assert ci_gate.enforce_entry_quota(gh, gh.pr, "run") is False
    assert gh.closed == []


def test_the_guard_closes_an_over_quota_external_pr_on_open() -> None:
    gh = _external(number=9, created_at="2026-10-16T00:00:00Z")
    base = gh.pr
    gh.open_pull_list = [
        {**base, "number": 1, "created_at": "2026-10-01T00:00:00Z"},
        {**base, "number": 2, "created_at": "2026-10-02T00:00:00Z"},
        gh.pr,
    ]
    event = _event("opened")
    event["pull_request"]["author_association"] = "CONTRIBUTOR"
    event["pull_request"]["number"] = 9
    guard(gh, event, REQUIRED, "run")
    assert gh.closed == [9]
    assert gh.posted[0][1] == "pending"


def test_an_external_ci_definition_change_is_never_trusted() -> None:
    gh = _external()
    gh.file_list = [
        {
            "filename": ".github/workflows/ci.yml",
            "status": "modified",
            "changes": 1,
            "patch": "+x\n",
            "sha": "1" * 40,
        }
    ]
    files = gh.pull_files(7)
    assert ci_gate.external_ci_definition_problem(gh, gh.pr, files).startswith(
        ci_gate.CI_DEFINITION_PROBLEM
    )
    # the normal file list with matching workflow trees is accepted
    assert ci_gate.external_ci_definition_problem(gh, gh.pr, FakeGitHub().pull_files(7)) == ""


def test_a_differing_workflow_tree_or_merge_parent_is_distrusted() -> None:
    gh = _external()
    files = gh.pull_files(7)
    merge = "c" * 40
    gh.git_commit_list[merge] = {
        "parents": [{"sha": OLD}, {"sha": SHA}],
        "tree": {"sha": "merge-tree-sha"},
    }
    gh.git_tree_list[("merge-tree-sha", False)] = {
        "tree": [{"path": ".github", "type": "tree", "sha": "other-tree"}]
    }
    assert "workflow tree differs from base" in ci_gate.external_ci_definition_problem(
        gh, gh.pr, files
    )
    gh.git_commit_list[merge] = {
        "parents": [{"sha": OLD}],
        "tree": {"sha": "merge-tree-sha"},
    }
    pending = ci_gate.external_ci_definition_problem(gh, gh.pr, files)
    assert "merge parents changed" in pending
    assert not pending.startswith(ci_gate.CI_DEFINITION_PROBLEM)
    missing = {**gh.pr, "merge_commit_sha": None}
    assert ci_gate.external_ci_definition_problem(gh, missing, files) == (
        ci_gate.CI_DEFINITION_PENDING
    )
    # a stale branch whose own .github differs from base but never touched it merges base's tree
    gh.git_commit_list[merge] = {
        "parents": [{"sha": OLD}, {"sha": SHA}],
        "tree": {"sha": "merge-tree-sha"},
    }
    gh.git_tree_list[("merge-tree-sha", False)] = {
        "tree": [{"path": ".github", "type": "tree", "sha": "workflow-tree"}]
    }
    gh.git_tree_list[(SHA, False)] = {
        "tree": [{"path": ".github", "type": "tree", "sha": "old-tree"}]
    }
    assert ci_gate.external_ci_definition_problem(gh, gh.pr, files) == ""


def test_an_external_ci_definition_change_comments_once_and_keeps_the_gate_pending() -> None:
    gh = _external()
    gh.file_list = [
        {
            "filename": ".github/workflows/ci.yml",
            "status": "modified",
            "changes": 1,
            "patch": "+x\n",
            "sha": "1" * 40,
        }
    ]
    auto(gh, 7, REQUIRED, "run")
    auto(gh, 7, REQUIRED, "run")
    assert gh.posted[-1][1] == "pending"
    assert ci_gate.CI_DEFINITION_PROBLEM in gh.posted[-1][2]
    assert sum("needs maintainer review" in c for c in gh.comments) == 1
    assert gh.fork_dispatched == []
    assert gh.approved == []


def test_a_missing_merge_commit_keeps_the_gate_pending_without_the_distrust_comment() -> None:
    gh = _external(merge_commit_sha=None)
    auto(gh, 7, REQUIRED, "run")
    assert gh.posted[-1][1] == "pending"
    assert ci_gate.CI_DEFINITION_PENDING in gh.posted[-1][2]
    assert gh.comments == []
    assert gh.approved == []


def _wf_run(number: int, **extra: Any) -> dict[str, Any]:
    return {
        "id": 21,
        "event": "pull_request",
        "path": ".github/workflows/ci.yml",
        "head_sha": SHA,
        "head_branch": "feature",
        "head_repository": {"id": 99},
        "repository": {"full_name": "o/r"},
        "created_at": "2026-10-15T01:00:00Z",
        "pull_requests": [{"number": number}],
        "status": "completed",
        "conclusion": "action_required",
        "run_attempt": 1,
        **extra,
    }


class _AttemptFake(FakeGitHub):
    def __init__(self, pull: dict[str, Any] | None = None) -> None:
        super().__init__(pull)
        self.attempt1: dict[int, dict[str, Any]] = {}

    def call(self, method: str, path: str, body: Any = None) -> Any:
        if "/attempts/1" in path:
            return self.attempt1.get(int(path.split("/")[3]), {})
        return super().call(method, path, body)


def test_exact_head_tier1_runs_are_approved_once_within_budget() -> None:
    gh = _AttemptFake({"author_association": "CONTRIBUTOR"})
    gh.workflow_run_list = [
        _wf_run(7),
        _wf_run(7, id=22, path=".github/workflows/other.yml"),
        _wf_run(7, id=23, head_branch="other"),
        _wf_run(7, id=24, head_sha=OLD),
        _wf_run(7, id=25, event="push"),
        _wf_run(8),
        _wf_run(7, id=26, created_at="2026-10-14T00:00:00Z"),
        _wf_run(7, id=27, path=".github/workflows/hygiene.yml", status="completed", conclusion="success"),
    ]
    assert ci_gate.approve_external_workflows(gh, gh.pr, gh.pull_files(7)) == ""
    assert gh.approved == [21]


def test_an_action_required_attempt_two_is_approved_after_its_first_attempt() -> None:
    gh = _AttemptFake({"author_association": "CONTRIBUTOR"})
    gh.workflow_run_list = [_wf_run(7, run_attempt=2)]
    gh.attempt1[21] = {
        "conclusion": "action_required",
        "run_attempt": 1,
        "id": 21,
        "workflow_id": None,
        "event": "pull_request",
        "head_sha": SHA,
    }
    assert ci_gate.approve_external_workflows(gh, gh.pr, gh.pull_files(7)) == ""
    assert gh.approved == [21]
    gh.attempt1[21] = {**gh.attempt1[21], "head_sha": OLD}
    gh.approved.clear()
    assert ci_gate.approve_external_workflows(gh, gh.pr, gh.pull_files(7)) == ""
    assert gh.approved == []


def test_ci_head_budgets_block_only_new_heads_past_the_limit() -> None:
    gh = _AttemptFake({"author_association": "CONTRIBUTOR"})
    now = 1_800_000_000
    runs = [
        {
            "head_repository": {"id": 99, "owner": {"id": 55}},
            "head_branch": "feature",
            "head_sha": f"{i:040x}",
            "actor": {"id": 55},
            "repository": {"id": 1},
        }
        for i in range(1, 9)
    ]
    gh.recent_pr_runs = runs
    assert "PR reached its 7-day CI head budget" in ci_gate.ci_budget_problem(
        gh, gh.pr, now
    )
    # the current head is one of the eight counted heads: approving it again is allowed
    runs[-1]["head_sha"] = SHA
    assert ci_gate.ci_budget_problem(gh, gh.pr, now) == ""
    # seven other heads on the branch leave room for one new head
    gh.recent_pr_runs = runs[:-1]
    assert ci_gate.ci_budget_problem(gh, gh.pr, now) == ""


def test_ci_head_budgets_cover_author_and_global_limits() -> None:
    gh = _AttemptFake({"author_association": "CONTRIBUTOR"})
    now = 1_800_000_000
    author_runs = [
        {
            "head_repository": {"id": 88, "owner": {"id": 42}},
            "head_branch": "other",
            "head_sha": f"{i:040x}",
            "actor": {"id": 42},
            "repository": {"id": 1},
        }
        for i in range(1, 9)
    ]
    gh.recent_pr_runs = author_runs
    assert "the author reached the 7-day CI head budget" in ci_gate.ci_budget_problem(
        gh, gh.pr, now
    )
    # an org-owned fork with the author as the pusher still charges the author
    gh.recent_pr_runs = [
        {
            **run,
            "head_repository": {"id": 88, "owner": {"id": 999}},
            "actor": {"id": 42},
        }
        for run in author_runs
    ]
    assert "the author reached the 7-day CI head budget" in ci_gate.ci_budget_problem(
        gh, gh.pr, now
    )
    gh.recent_pr_runs = [
        {
            "head_repository": {"id": 100 + i, "owner": {"id": 500 + i}},
            "head_branch": "b",
            "head_sha": f"{i:040x}",
            "actor": {"id": 900 + i},
            "repository": {"id": 1},
        }
        for i in range(1, 41)
    ]
    assert "global external 7-day CI head budget" in ci_gate.ci_budget_problem(
        gh, gh.pr, now
    )
    gh.recent_pr_runs.pop()
    assert ci_gate.ci_budget_problem(gh, gh.pr, now) == ""
    assert gh.approved == []


def test_an_approval_problem_keeps_the_gate_pending_without_fork_dispatch() -> None:
    gh = _external()
    gh.main = "z" * 40  # base is no longer current main
    gh.workflow_run_list = [_wf_run(7)]
    auto(gh, 7, REQUIRED, "run")
    assert gh.fork_dispatched == []
    assert gh.posted[-1][1] == "pending"
    assert "base is not current main" in gh.posted[-1][2]


def test_a_historical_base_change_does_not_block_runs_created_after_it() -> None:
    gh = _AttemptFake({"author_association": "CONTRIBUTOR"})
    gh.workflow_run_list = [_wf_run(7, created_at="2026-10-15T02:00:00Z")]
    gh.event_list = [
        {"event": "base_ref_changed", "created_at": "2026-10-15T01:00:00Z"}
    ]
    assert ci_gate.approve_external_workflows(gh, gh.pr, gh.pull_files(7)) == ""
    assert gh.approved == [21]
    # a run created before the base change is not approved (and posts no approval note)
    gh.approved.clear()
    gh.workflow_run_list = [_wf_run(7, created_at="2026-10-15T00:30:00Z")]
    assert ci_gate.approve_external_workflows(gh, gh.pr, gh.pull_files(7)) == ""
    assert gh.approved == []


def test_the_ci_budget_is_only_consulted_when_a_run_needs_approval() -> None:
    gh = _AttemptFake({"author_association": "CONTRIBUTOR"})
    now = 1_800_000_000
    gh.recent_pr_runs = [
        {
            "head_repository": {"id": 100 + i, "owner": {"id": 500 + i}},
            "head_branch": "b",
            "head_sha": f"{i:040x}",
            "actor": {"id": 900 + i},
            "repository": {"id": 1},
        }
        for i in range(1, 41)
    ]
    # no action_required run: nothing is approved, so the budget is irrelevant
    assert ci_gate.approve_external_workflows(gh, gh.pr, gh.pull_files(7), now) == ""
    gh.workflow_run_list = [_wf_run(7)]
    note = ci_gate.approve_external_workflows(gh, gh.pr, gh.pull_files(7), now)
    assert "global external 7-day CI head budget" in note
    assert gh.approved == []


def test_unapproved_runs_do_not_count_and_a_counted_head_is_not_revoked() -> None:
    gh = _AttemptFake({"author_association": "CONTRIBUTOR"})
    now = 1_800_000_000
    runs = [
        {
            "head_repository": {"id": 88, "owner": {"id": 42}},
            "head_branch": "other",
            "head_sha": f"{i:040x}",
            "actor": {"id": 42},
            "repository": {"id": 1},
            "conclusion": "action_required",
            "status": "completed",
        }
        for i in range(1, 9)
    ]
    gh.recent_pr_runs = runs
    assert ci_gate.ci_budget_problem(gh, gh.pr, now) == ""
    # eight executed heads plus the current head (manually approved past the limit): allowed
    counted = [{**run, "conclusion": "success"} for run in runs]
    counted.append(
        {
            **runs[0],
            "head_sha": SHA,
            "head_repository": {"id": 99, "owner": {"id": 42}},
            "conclusion": "success",
        }
    )
    gh.recent_pr_runs = counted
    assert ci_gate.ci_budget_problem(gh, gh.pr, now) == ""
    # a different new head is still refused while those eight are counted
    gh.pr["head"]["sha"] = "f" * 40
    assert "7-day CI head budget" in ci_gate.ci_budget_problem(gh, gh.pr, now)


def test_fork_review_is_dispatched_for_an_eligible_pr() -> None:
    gh = _external()
    gh.review_run_list = []
    note = ci_gate.request_fork_review(gh, gh.pr, gh.pull_files(7), sweeping=False)
    assert note == "fork review requested"
    assert gh.fork_dispatched == [(7, SHA)]


def test_a_completed_internal_review_run_does_not_count_as_a_fork_attempt() -> None:
    gh = _external()
    gh.review_run_list = [dict(REVIEW_RUN)]
    gh.jobs_of[11] = [dict(REVIEW_JOB)]  # only the internal review job
    note = ci_gate.request_fork_review(gh, gh.pr, gh.pull_files(7), sweeping=False)
    assert note == "fork review requested"
    assert gh.fork_dispatched == [(7, SHA)]
    # the skipped fork-review job of an internal run is not a fork attempt either
    gh.fork_dispatched.clear()
    gh.jobs_of[11] = [
        dict(REVIEW_JOB),
        {"name": "fork-review", "status": "completed", "conclusion": "skipped"},
    ]
    note = ci_gate.request_fork_review(gh, gh.pr, gh.pull_files(7), sweeping=False)
    assert note == "fork review requested"
    assert gh.fork_dispatched == [(7, SHA)]


def test_a_fork_review_run_s_skipped_review_job_is_not_an_internal_run() -> None:
    gh = _external()
    gh.review_run_list = [dict(REVIEW_RUN)]
    gh.jobs_of[11] = [
        {"name": "review", "status": "completed", "conclusion": "skipped"},
        {"name": "fork-review", "status": "completed", "conclusion": "success"},
    ]
    assert ci_gate._internal_review_runs(gh, gh.pr, SHA) == []


def test_a_busy_or_budgeted_fork_review_is_not_dispatched() -> None:
    gh = _external()
    gh.review_run_list = []
    gh.recent_reviews = [{"id": 77, "status": "in_progress"}]
    gh.fork_job_of[77] = [{"status": "queued"}]
    note = ci_gate.request_fork_review(gh, gh.pr, gh.pull_files(7), sweeping=False)
    assert note == "the external review slot is busy"
    assert gh.fork_dispatched == []
    gh.recent_reviews = [
        {"display_title": f"Fork review of #7 at {SHA}", "status": "completed"}
        for _ in range(ci_gate.EXTERNAL_REVIEW_RUNS)
    ]
    note = ci_gate.request_fork_review(gh, gh.pr, gh.pull_files(7), sweeping=False)
    assert "7-day AI review budget" in note
    assert gh.fork_dispatched == []


class _PullMap(FakeGitHub):
    def __init__(self, pulls: dict[int, dict[str, Any]]) -> None:
        super().__init__()
        self.pull_map = pulls

    def pull(self, number: int, wait: bool = True) -> dict[str, Any]:
        return self.pull_map[number]


def _untrusted(number: int, author: int) -> dict[str, Any]:
    return {
        "number": number,
        "user": {"login": f"dev{author}", "id": author},
        "author_association": "CONTRIBUTOR",
    }


def test_review_budgets_cover_per_author_and_global_limits() -> None:
    now = 1_800_000_000
    pr = _untrusted(100, 42)
    author_pulls = {100: pr, 8: _untrusted(8, 42)}
    gh = _PullMap(author_pulls)
    gh.recent_reviews = [
        {"display_title": f"Fork review of #8 at {SHA}"} for _ in range(8)
    ]
    assert "the author reached the 7-day AI review budget" in ci_gate.review_budget_problem(
        gh, pr, now
    )
    pulls = {100: pr, **{n: _untrusted(n, 1000 + n) for n in range(1, 21)}}
    gh = _PullMap(pulls)
    gh.recent_reviews = [
        {"display_title": f"Fork review of #{n} at {SHA}"} for n in range(1, 21)
    ]
    assert "global external 7-day AI review budget" in ci_gate.review_budget_problem(
        gh, pr, now
    )
    gh.recent_reviews.pop()
    assert ci_gate.review_budget_problem(gh, pr, now) == ""
    gh.recent_reviews = [
        {"display_title": f"OpenCode review of #{n} at {SHA}"} for n in range(1, 21)
    ]
    assert ci_gate.review_budget_problem(gh, pr, now) == ""


def test_a_failed_fork_review_run_is_retried_only_by_the_sweep_up_to_three_attempts() -> None:
    gh = _external()
    gh.review_run_list = [
        dict(
            REVIEW_RUN,
            status="completed",
            conclusion="failure",
            run_attempt=1,
            updated_at="2026-10-20T04:06:00Z",
        )
    ]
    gh.jobs_of[11] = [{"name": "fork-review", "status": "completed", "conclusion": "failure"}]
    now = ci_gate._epoch("2026-10-20T04:20:00Z")
    assert ci_gate.request_fork_review(gh, gh.pr, gh.pull_files(7), False, now) == ""
    note = ci_gate.request_fork_review(gh, gh.pr, gh.pull_files(7), True, now)
    assert note == "review re-run (2/3)"
    assert gh.reran == ["/actions/runs/11/rerun"]
    gh.reran.clear()
    for conclusion in ("cancelled", "startup_failure"):
        gh.review_run_list[0].update(run_attempt=1, conclusion=conclusion)
        gh.reran.clear()
        assert (
            ci_gate.request_fork_review(gh, gh.pr, gh.pull_files(7), True, now)
            == "review re-run (2/3)"
        )
        assert gh.reran == ["/actions/runs/11/rerun"]
    gh.review_run_list[0]["run_attempt"] = ci_gate.REVIEW_RERUNS
    gh.reran.clear()
    assert ci_gate.request_fork_review(gh, gh.pr, gh.pull_files(7), True, now) == ""
    assert gh.reran == []
    assert gh.fork_dispatched == []


def _fork_status(gh: FakeGitHub, run_id: int = 11, attempt: int = 3, **extra: Any) -> dict[str, Any]:
    files = gh.pull_files(7)
    return {
        "context": ci_gate.FORK_REVIEW_CONTEXT.format(7),
        "creator": {"login": REVIEW_AUTHOR},
        "state": "success",
        "description": ci_gate.fork_review_digest(gh.pr, files, run_id, attempt),
        "target_url": f"https://github.com/o/r/actions/runs/{run_id}",
        "created_at": "2026-10-20T04:02:00Z",
        **extra,
    }


def test_a_clean_fork_review_status_must_bind_scope_head_base_and_job_time() -> None:
    gh = _external()
    gh.review_run_list = [
        dict(
            REVIEW_RUN,
            run_attempt=3,
            event="workflow_dispatch",
            head_branch="main",
            path=REVIEW_WORKFLOW,
        )
    ]
    gh.fork_job_of[11] = [
        {
            "name": "fork-review",
            "conclusion": "success",
            "started_at": "2026-10-20T04:01:00Z",
            "completed_at": "2026-10-20T04:05:30Z",
        }
    ]
    files = gh.pull_files(7)
    gh.status_list = [_fork_status(gh)]
    assert ci_gate.fork_review_problems(gh, gh.pr, files) == []
    for change in (
        {"creator": {"login": "someone"}},
        {"state": "pending"},
        {"target_url": "https://github.com/o/r/actions/runs/99"},
        {"created_at": "2026-10-20T04:00:59Z"},
        {"description": ci_gate.fork_review_digest(gh.pr, files, 11, 2)},
    ):
        gh.status_list = [_fork_status(gh, **change)]
        assert ci_gate.fork_review_problems(gh, gh.pr, files) == [ci_gate.FORK_REVIEW_INVALID]
    gh.status_list = [_fork_status(gh)]
    gh.fork_job_of[11][0]["conclusion"] = "failure"
    assert ci_gate.fork_review_problems(gh, gh.pr, files) == [ci_gate.FORK_REVIEW_INVALID]
    gh.fork_job_of[11][0]["conclusion"] = "success"
    # the run may still be in progress (wake-gate re-judges from inside it): the succeeded job counts
    gh.review_run_list[0]["status"] = "in_progress"
    gh.review_run_list[0]["conclusion"] = None
    assert ci_gate.fork_review_problems(gh, gh.pr, files) == []
    gh.review_run_list[0]["status"] = "completed"
    gh.review_run_list[0]["conclusion"] = "success"
    gh.review_run_list[0]["head_branch"] = "feature"
    assert ci_gate.fork_review_problems(gh, gh.pr, files) == [ci_gate.FORK_REVIEW_INVALID]


def test_the_sweep_judges_a_waiting_external_pr_and_closes_an_over_quota_draft() -> None:
    gh = _external()
    gh.open_pull_list = [gh.pr]
    gh.gates[SHA] = WAITING
    sweep(gh, REQUIRED, "run", budget_s=120)
    assert gh.fork_dispatched == [(7, SHA)]

    gh = _external(number=3, created_at="2026-10-16T00:00:00Z")
    base = gh.pr
    gh.open_pull_list = [
        {**base, "number": 1, "created_at": "2026-10-01T00:00:00Z", "draft": True},
        {**base, "number": 2, "created_at": "2026-10-02T00:00:00Z"},
        {**base, "number": 3, "created_at": "2026-10-16T00:00:00Z"},
    ]
    sweep(gh, REQUIRED, "run", budget_s=120)
    assert gh.closed == [3]


def _docs_status(gh: FakeGitHub, actor: str = "maintainer", number: int = 7) -> dict[str, Any]:
    return {
        "context": ci_gate.DOCS_SCOPE_CONTEXT.format(number),
        "creator": {"login": REVIEW_AUTHOR},
        "state": "success",
        "description": ci_gate.docs_scope_digest(gh.pr, gh.pull_files(number), actor),
        "created_at": "2026-10-20T04:00:00Z",
    }


def test_the_docs_scope_confirmation_binds_actor_head_and_file_set() -> None:
    gh = _external(labels=[{"name": ci_gate.DOCS_LABEL}])
    files = gh.pull_files(7)
    gh.event_list = [
        {
            "event": "labeled",
            "id": 1,
            "created_at": "2026-10-20T04:00:00Z",
            "label": {"name": ci_gate.DOCS_LABEL},
            "actor": {"login": "maintainer"},
        }
    ]
    gh.status_list = [_docs_status(gh)]
    assert ci_gate.docs_scope_problems(gh, gh.pr, files) == []
    # a different actor or file set does not match the recorded digest
    assert ci_gate.docs_scope_problems(gh, gh.pr, files + [{"filename": "README.md"}])
    # added by a non-collaborator
    gh.event_list[0]["actor"] = {"login": "random"}
    gh.status_list = [_docs_status(gh, actor="random")]
    assert ci_gate.docs_scope_problems(gh, gh.pr, files) == [
        "scope confirmation was not made by a collaborator"
    ]


@pytest.mark.parametrize(
    "event_name,label",
    [
        ("synchronize", None),
        ("base_ref_changed", None),
        ("reopened", None),
        ("head_ref_force_pushed", None),
        ("unlabeled", ci_gate.DOCS_LABEL),
    ],
)
def test_a_later_push_base_change_or_label_removal_makes_scope_stale(
    event_name: str, label: str | None
) -> None:
    gh = _external(labels=[{"name": ci_gate.DOCS_LABEL}])
    files = gh.pull_files(7)
    gh.event_list = [
        {
            "event": "labeled",
            "id": 1,
            "created_at": "2026-10-20T04:00:00Z",
            "label": {"name": ci_gate.DOCS_LABEL},
            "actor": {"login": "maintainer"},
        },
        {
            "event": event_name,
            "id": 2,
            "created_at": "2026-10-20T05:00:00Z",
            **({"label": {"name": label}} if label else {}),
        },
    ]
    gh.status_list = [_docs_status(gh)]
    problems = ci_gate.docs_scope_problems(gh, gh.pr, files)
    assert problems and (
        problems[0] == "scope confirmation label was removed"
        or problems[0].startswith("scope confirmation is stale after")
    )


def test_the_docs_scope_label_event_records_the_digest_and_rejects_outsiders() -> None:
    gh = _external()
    event = _event("labeled", ci_gate.DOCS_LABEL)
    event["sender"] = {"login": "maintainer"}
    guard(gh, event, REQUIRED, "run")
    assert gh.status_contexts[0][0] == SHA
    assert gh.status_contexts[0][1] == ci_gate.DOCS_SCOPE_CONTEXT.format(7)
    assert gh.status_contexts[0][2] == "success"
    assert gh.status_contexts[0][3] == ci_gate.docs_scope_digest(
        gh.pr, gh.pull_files(7), "maintainer"
    )
    # a label added by a non-collaborator is removed and not recorded
    gh = _external()
    event["sender"] = {"login": "random"}
    guard(gh, event, REQUIRED, "run")
    assert gh.removed_named == [ci_gate.DOCS_LABEL]
    assert gh.status_contexts == []
    assert "only a collaborator" in gh.comments[0]


def test_the_docs_scope_label_is_ignored_for_trusted_authors() -> None:
    gh = FakeGitHub()
    event = _event("labeled", ci_gate.DOCS_LABEL)
    event["sender"] = {"login": "maintainer"}
    guard(gh, event, REQUIRED, "run")
    assert gh.removed_named == []
    assert gh.status_contexts == []
