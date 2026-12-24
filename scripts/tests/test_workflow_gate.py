"""A PR lists only Gate jobs that run on its events (gate.yml / gate-queue.yml)."""

from __future__ import annotations

import re
from pathlib import Path

from scripts.ci_gate import REVIEW_RUN_NAME, TIER1_WORKFLOW_PATHS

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


def test_the_queue_keeps_its_jobs_and_may_dispatch_the_review() -> None:
    triggers, jobs = _parts("gate-queue.yml")
    assert triggers == {"workflow_run", "workflow_dispatch", "schedule"}
    assert re.findall(r"(?m)^  (\w+):", jobs) == ["revoke", "auto", "merge"]
    source = (WORKFLOWS / "gate-queue.yml").read_text(encoding="utf-8")
    # a review run wakes the gate through its wake-gate job, not workflow_run (#94)
    assert "workflows: [CI, PR hygiene, Rust, Gate]" in source
    assert "OpenCode Review" not in source
    assert "types: [completed]" in source  # a tier-1 run that starts wakes nothing
    assert "issue_comment" not in source
    assert "ci_pr_relevance" not in source
    revoke, rest = jobs.split("  auto:", 1)
    auto, merge = rest.split("  merge:", 1)
    # only auto dispatches and re-runs the review; revoke ignores review runs (not a tier-1 event)
    assert "actions: write" in auto
    assert "actions: write" not in revoke + merge
    assert "github.event.workflow_run.event == 'pull_request'" in revoke


def test_the_review_runs_only_from_main_and_never_runs_pr_code() -> None:
    triggers, jobs = _parts("opencode-review.yml")
    assert triggers == {"workflow_dispatch"}  # the gate starts it; a PR event cannot
    source = (WORKFLOWS / "opencode-review.yml").read_text(encoding="utf-8")
    review, rest = jobs.split("\n  fork-review:\n", 1)
    fork, wake = rest.split("\n  wake-gate:\n", 1)
    assert "if: github.ref == 'refs/heads/main'" in review
    assert "runs-on: [self-hosted, opencode-review]" in review
    assert "if: github.ref == 'refs/heads/main'" in fork
    assert "runs-on: [self-hosted, opencode-review]" in fork
    assert "actions/checkout" not in source
    assert "secrets." not in source
    for job in (review, fork, wake):
        for run in re.findall(r"(?ms)^        run: \|\n(.*?)(?=^      - |\Z)", job):
            assert "${{" not in run  # untrusted values reach the scripts only through env
    assert "format('opencode-review-{0}-{1}', github.repository, inputs.pr)" in source
    assert "format('opencode-review-{0}-fork', github.repository)" in source
    assert "cancel-in-progress: ${{ (inputs.mode || 'opencode') != 'fork' }}" in source
    assert "for f in ci_gate.py ci_fork_review.py; do" in fork
    assert "statuses: write" in fork  # the fork review posts its digest-bound status
    assert "issues: write" in fork  # and its findings comment
    assert "actions: write" not in fork


def _yaml_scalar(line: str) -> str:
    """A one-line YAML value as YAML reads it: quotes stripped, or cut at a ` #` comment."""
    value = line.split(":", 1)[1].strip()
    if value[:1] in ("'", '"'):
        return value[1:-1]
    return value.split(" #", 1)[0]


def test_the_review_run_name_names_the_pr_head_the_gate_reads() -> None:
    """#94: unquoted, ` #${{ inputs.pr }}…` was a YAML comment and every run was nameless."""
    source = (WORKFLOWS / "opencode-review.yml").read_text(encoding="utf-8")
    line = next(x for x in source.splitlines() if x.startswith("run-name:"))
    title = _yaml_scalar(line)
    assert title == (
        "${{ (inputs.mode || 'opencode') == 'fork' && 'Fork review' || 'OpenCode review' }}"
        " of #${{ inputs.pr }} at ${{ inputs.sha }}"
    )
    for mode, label in (("opencode", "OpenCode review"), ("fork", "Fork review")):
        rendered = (
            title.replace(
                "${{ (inputs.mode || 'opencode') == 'fork' && 'Fork review' || 'OpenCode review' }}",
                label,
            )
            .replace("${{ inputs.pr }}", "66")
            .replace("${{ inputs.sha }}", "a" * 40)
        )
        match = REVIEW_RUN_NAME.search(rendered)
        assert match is not None and match.groups() == ("66", "a" * 40)


def test_a_finished_review_wakes_the_gate_from_a_trusted_runner() -> None:
    """#94: a run the gate dispatched starts no `workflow_run`, so the review wakes the gate."""
    _, jobs = _parts("opencode-review.yml")
    review, rest = jobs.split("\n  fork-review:\n", 1)
    fork, wake = rest.split("\n  wake-gate:\n", 1)
    assert "actions: write" not in review  # the reviewer's job never holds it
    assert "needs: [review, fork-review]" in wake
    assert "actions: write" not in fork
    assert "if: always() && github.ref == 'refs/heads/main'" in wake
    assert "runs-on: ubuntu-24.04" in wake
    assert "actions: write" in wake
    assert "/actions/workflows/gate-queue.yml/dispatches" in wake
    assert '*[!0-9]*' in wake  # the PR input is checked to be a number before it is sent
    assert "continue-on-error: true" in wake  # a lost wake never turns the review run red
    # #622: GitHub can leave a dispatched gate-queue run queued with no jobs. The wake checks the
    # new run's jobs and dispatches again, up to three times; the POST itself is never retried by
    # curl, since GitHub may have taken a dispatch whose reply timed out.
    assert "urllib.request" in wake and "--retry" not in wake
    assert "for attempt in range(1, 4):" in wake
    # new runs are told apart by run id, not by the runner's clock against GitHub's (#622 F7)
    assert 'if int(run["id"]) <= before:' in wake
    assert "created_at" not in wake
    # the whole loop is bounded inside the job's timeout (#622 F8)
    assert "deadline = time.monotonic() + 120" in wake
    assert "timeout=15" in wake
    assert "except Exception" in wake  # a transient API error does not end the retries
    assert "/actions/runs/{run['id']}/jobs?per_page=1" in wake
    assert "total_count" in wake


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
    # The gate jobs hold write tokens and run only main's code, on GitHub-hosted runners (#640).
    # The guard job of gate.yml runs on GitHub-hosted ubuntu-24.04: in a public repository GitHub
    # refuses `pull_request_target` workflows on self-hosted runners at startup (#622).
    gate = (WORKFLOWS / "gate.yml").read_text()
    queue = (WORKFLOWS / "gate-queue.yml").read_text()
    assert gate.count("runs-on: ubuntu-24.04") == 1
    assert "runs-on: [self-hosted" not in gate
    assert queue.count("runs-on: ubuntu-24.04") == 3
    assert "self-hosted" not in queue
    for name in ("ci.yml", "rust.yml", "hygiene.yml"):
        assert "self-hosted" not in (WORKFLOWS / name).read_text()


def test_the_label_bots_hold_write_tokens_so_they_never_run_pr_code() -> None:
    # label-lint and protect-issues can write to issues; they run on GitHub-hosted runners, which
    # never keep state between jobs (#640). auto-label still runs the local model gateway, so it
    # stays on the self-hosted runners, never on `tweakie-gate`, which runs PR code (#89).
    for name in ("label-lint.yml", "protect-issues.yml"):
        source = (WORKFLOWS / name).read_text(encoding="utf-8")
        assert source.count("runs-on: ubuntu-24.04") == 1
        assert "self-hosted" not in source
        assert "actions/checkout" not in source
    auto = (WORKFLOWS / "auto-label.yml").read_text(encoding="utf-8")
    assert auto.count("runs-on: [self-hosted, tweakie-merge]") == 1
    assert "tweakie-gate]" not in auto
    assert "actions/checkout" not in auto


def test_the_rust_jobs_run_on_hosted_runners_and_check_waits_for_all_of_them() -> None:
    triggers, jobs = _parts("rust.yml")
    assert triggers == {"pull_request", "push"}
    assert re.findall(r"(?m)^  ([\w-]+):", jobs) == [
        "linux", "macos", "windows-target", "windows", "check",
    ]
    source = (WORKFLOWS / "rust.yml").read_text(encoding="utf-8")
    assert "self-hosted" not in source
    assert jobs.count("runs-on: ubuntu-24.04") == 4
    assert jobs.count("runs-on: windows-2025") == 1
    linux, rest = jobs.split("  macos:", 1)
    macos, rest = rest.split("  windows-target:", 1)
    windows_target, rest = rest.split("  windows:", 1)
    windows, check = rest.split("  check:", 1)
    assert "cargo fmt --all --check" in linux
    assert "cargo test --workspace --exclude ui --locked" in linux
    assert "--target x86_64-pc-windows-msvc" not in linux
    assert "--target x86_64-pc-windows-msvc" in windows_target
    # cargo-xwin and its SDK download are gone: windows-2025 links natively
    assert "cargo xwin" not in source and "cargo-xwin" not in source
    assert "${{ github.workspace }}/target" in linux + macos + windows_target + windows
    assert "--target aarch64-apple-darwin" in macos and "--exclude ui" in macos
    # one build invocation links every binary and test harness: a second `cargo test --no-run`
    # would recompile the dependency graph for the dev-dependency feature set
    assert (
        "cargo build --workspace --locked --target x86_64-pc-windows-msvc --all-targets"
        in windows
    )
    assert "run: cargo test --no-run" not in windows
    assert "CARGO_PROFILE_DEV_DEBUG: 0" in windows
    assert "actions/cache@v4" in windows
    # checkout must not leave the job token in .git/config for PR code to read
    assert source.count("persist-credentials: false") == 4
    # the required check name stays `check`, and it fails when any job did not succeed
    assert "needs: [linux, macos, windows-target, windows]" in check
    assert "if: always()" in check
    for result in ("failure", "cancelled", "skipped"):
        assert f"contains(needs.*.result, '{result}')" in check


def test_required_checks_are_the_same_in_every_job() -> None:
    values = []
    for name in ("gate.yml", "gate-queue.yml"):
        source = (WORKFLOWS / name).read_text(encoding="utf-8")
        values += re.findall(r"(?m)^\s*REQUIRED_CHECKS: (\S+)$", source)
    assert values
    assert set(values) == {"check,hygiene"}


def test_tier1_workflows_are_the_queue_list_minus_gate() -> None:
    """The gate reads workflow runs only for the workflows whose completion wakes the queue."""
    queue = (WORKFLOWS / "gate-queue.yml").read_text(encoding="utf-8")
    listed = re.search(r"workflows: \[([^\]]+)\]", queue)
    assert listed is not None
    names = {name.strip() for name in listed.group(1).split(",")}
    tier1 = set()
    for path in TIER1_WORKFLOW_PATHS:
        text = (WORKFLOWS / Path(path).name).read_text(encoding="utf-8")
        name = re.search(r"(?m)^name: (.+)$", text)
        assert name is not None
        tier1.add(name.group(1).strip())
    assert tier1 == names - {"Gate"}


def test_queue_jobs_start_only_on_runs_that_can_change_a_gate() -> None:
    _, jobs = _parts("gate-queue.yml")
    revoke, rest = jobs.split("  auto:", 1)
    auto, merge = rest.split("  merge:", 1)
    # a draft's skipped tier-1 run does not fail the gate
    conclusion = "github.event.workflow_run.conclusion"
    assert f"""!contains(fromJSON('["success","skipped","action_required"]'), {conclusion})""" in revoke
    assert f"""contains(fromJSON('["success","action_required"]'), {conclusion})""" in auto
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


def test_a_dispatch_without_a_pr_runs_the_sweep() -> None:
    # GitHub fires the `*/15` schedule only every few hours (#92), so gate-tick.yml dispatches the
    # sweep instead: a dispatch from main with no `pr` must do what the schedule does.
    source = (WORKFLOWS / "gate-queue.yml").read_text(encoding="utf-8")
    pr_input = re.search(r"(?ms)^      pr:\n(.*?)^      \w", source)
    assert pr_input is not None
    assert "required: false" in pr_input.group(1)
    assert (
        "SWEEP: ${{ github.event_name == 'schedule' || "
        "(github.event_name == 'workflow_dispatch' && !inputs.pr) }}" in source
    )


def test_the_tick_dispatches_the_sweep_from_its_own_trusted_runner() -> None:
    triggers, jobs = _parts("gate-tick.yml")
    assert triggers == {"schedule", "workflow_dispatch"}
    source = (WORKFLOWS / "gate-tick.yml").read_text(encoding="utf-8")
    # GitHub-hosted (#640): it sleeps between ticks and holds actions: write, so it must never
    # hold a self-hosted runner the gate needs or one that runs PR code.
    assert jobs.count("runs-on: ubuntu-24.04") == 1
    assert "runs-on: [self-hosted" not in source
    assert "actions/checkout" not in source
    assert "permissions: {}" in source and "actions: write" in source
    # One chain: a newer run waits for the running one instead of cancelling it.
    assert "group: gate-tick" in source and "cancel-in-progress: false" in source
    # Each tick dispatches the sweep on main; the last one hands over to a fresh run.
    assert "dispatch gate-queue.yml" in source and "dispatch gate-tick.yml" in source
    assert '{"ref":"main"}' in source
    assert "sleep 900" in source
    # A POST that reached GitHub is never retried, and an outage turns the run red.
    assert "--retry-all-errors" not in source
    assert 'if [ "$fails" -ge 2 ]' in source and "exit 1" in source
    assert 'cron: "7 * * * *"' in source
