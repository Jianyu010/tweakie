"""A PR lists only Gate jobs that run on its events (gate.yml / gate-queue.yml)."""

from __future__ import annotations

import re
from pathlib import Path

WORKFLOWS = Path(__file__).resolve().parents[2] / ".github/workflows"


def _parts(name: str) -> tuple[set[str], str]:
    """The workflow's trigger names and its `jobs:` section, read as text (no YAML dependency)."""
    source = (WORKFLOWS / name).read_text(encoding="utf-8")
    on = re.search(r"(?ms)^on:\n(.*?)^\S", source)
    assert on is not None, f"{name} has no on: block"
    return set(re.findall(r"(?m)^  (\w+):", on.group(1))), source.split("\njobs:\n", 1)[1]


def test_the_pr_gate_run_has_no_job_that_can_be_skipped() -> None:
    triggers, jobs = _parts("gate.yml")
    assert triggers == {"pull_request_target"}
    assert re.findall(r"(?m)^  (\w+):", jobs) == ["guard"]
    assert not re.search(r"(?m)^    needs:", jobs)
    # the only `if`: a draft's pushes and edits take no gate runner
    assert re.findall(r"(?m)^    if:", jobs) == ["    if:"]
    assert "!github.event.pull_request.draft" in jobs
    assert """'["opened","reopened","synchronize","edited"]'""" in jobs


def test_the_queue_keeps_its_jobs_and_drops_the_review_triggers() -> None:
    triggers, jobs = _parts("gate-queue.yml")
    assert triggers == {"workflow_run", "workflow_dispatch", "schedule"}
    assert re.findall(r"(?m)^  (\w+):", jobs) == ["revoke", "auto", "merge"]
    source = (WORKFLOWS / "gate-queue.yml").read_text(encoding="utf-8")
    assert "workflows: [CI, PR hygiene, Rust, Gate]" in source
    assert "types: [completed]" in source  # a tier-1 run that starts wakes nothing
    assert "issue_comment" not in source
    assert "OpenCode" not in source
    assert "ci_pr_relevance" not in source
    assert "actions: write" not in source  # no review re-runs any more


def test_gate_jobs_fetch_main_scripts_without_git() -> None:
    # A git checkout on the wiped workspace hung for minutes when github.com stalled.
    for name, jobs in (("gate.yml", 1), ("gate-queue.yml", 3)):
        source = (WORKFLOWS / name).read_text(encoding="utf-8")
        assert "actions/checkout" not in source
        assert source.count("Fetch main's gate scripts (contents API, not git)") == jobs
        # At most 55 s a file; each fetch step covers its serial downloads.
        fetch = "curl -fsSL --connect-timeout 10 --max-time 15 --retry 3 --retry-delay 2 "
        assert source.count(fetch + "--retry-max-time 55") == jobs
        assert "/contents/scripts/$f?ref=$REF" in source
    queue = (WORKFLOWS / "gate-queue.yml").read_text(encoding="utf-8")
    # Trusted main rules, at the commit that supplied this workflow. This must never be
    # github.sha: the queue's runs do not belong to a PR.
    assert queue.count("REF: ${{ github.workflow_sha }}") == 3
    assert "REF: ${{ github.sha }}" not in queue
    assert "for f in ci_gate.py; do" in queue
    assert "for f in ci_gate.py ci_merge.py; do" in queue
    assert "working-directory: ${{ runner.temp }}/gate" in queue


def test_no_gate_job_runs_pr_code_or_shares_the_pr_code_runner() -> None:
    for name in ("gate.yml", "gate-queue.yml"):
        source = (WORKFLOWS / name).read_text(encoding="utf-8")
        assert "actions/checkout" not in source
        assert "github.event.pull_request.head" not in source
    # The gate jobs hold write tokens, so they run on the trusted `tweakie-merge` runners, never on
    # `tweakie-gate`, which runs PR code (ci.yml, rust.yml, hygiene.yml).
    gate = (WORKFLOWS / "gate.yml").read_text()
    queue = (WORKFLOWS / "gate-queue.yml").read_text()
    assert gate.count("runs-on: [self-hosted, tweakie-merge]") == 1
    assert queue.count("runs-on: [self-hosted, tweakie-merge]") == 3
    assert "tweakie-gate]" not in gate + queue
    for name in ("ci.yml", "rust.yml", "hygiene.yml"):
        assert "tweakie-merge" not in (WORKFLOWS / name).read_text()


def test_required_checks_are_the_same_in_every_job() -> None:
    values = []
    for name in ("gate.yml", "gate-queue.yml"):
        source = (WORKFLOWS / name).read_text(encoding="utf-8")
        values += re.findall(r"(?m)^\s*REQUIRED_CHECKS: (\S+)$", source)
    assert values
    assert set(values) == {"check,hygiene"}


def test_queue_jobs_start_only_on_runs_that_can_change_a_gate() -> None:
    _, jobs = _parts("gate-queue.yml")
    revoke, rest = jobs.split("  auto:", 1)
    auto, merge = rest.split("  merge:", 1)
    # a draft's skipped tier-1 run does not fail the gate
    conclusion = "github.event.workflow_run.conclusion"
    assert f"""!contains(fromJSON('["success","skipped"]'), {conclusion})""" in revoke
    # the automatic route ignores the Gate run itself; a newer run for the same head replaces one
    assert "github.event.workflow_run.name != 'Gate'" in auto
    group = (
        "gate-auto-${{ github.event.workflow_run.pull_requests[0].number || "
        "github.event.workflow_run.head_sha || inputs.pr || 'sweep' }}"
    )
    assert f"group: {group}" in auto
    assert "cancel-in-progress: true" in auto
    assert "group: merge-queue\n      cancel-in-progress: false" in merge
    # the merger wakes on a PR's success, a Gate run, or main moving
    assert "github.event.workflow_run.name == 'Gate'" in merge
    gate_ran = "workflow_run.name == 'Gate' && github.event.workflow_run.conclusion != 'skipped'"
    assert gate_ran in merge
    main_moved = "workflow_run.name == 'CI' && github.event.workflow_run.event == 'push'"
    assert main_moved in merge
