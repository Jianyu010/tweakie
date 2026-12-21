# Isolate untrusted PR code from write tokens and design around runner/schedule faults

**Context:** self-hosted continuous integration, automated OpenCode review, and unattended merge-gate operation on Linux runners (`hp-laptop`, ADR-0001, ADR-0002, ADR-0005).

**Attempt:** ran validation suites, automated AI review, and pull request auto-merging under standard GitHub Actions runner configurations, relying on default `GITHUB_TOKEN` credentials, scheduled cron workflows (`*/15`), and native git CLI operations over `github.com`.

**Outcome:** several critical operational bottlenecks and security vulnerabilities emerged:
1. Running untrusted pull request code in the same runner context or workflow holding repository write tokens would permit malicious PRs to forge commit statuses or bypass the merge gate (ADR-0002).
2. Git CLI transport operations (`git fetch`, `git diff`) against `github.com` experienced intermittent connection drops and timeouts on the self-hosted network, whereas HTTPS REST queries to `api.github.com` remained reliable (#41).
3. GitHub Actions' scheduled cron events (`schedule: '*/15 * * * *'`) were heavily delayed or dropped, firing only every few hours and stranding fully approved, green PRs in the merge queue (#92).
4. Automated merges performed with the workflow token (`GITHUB_TOKEN`) failed with HTTP 403 when touching `.github/workflows/` due to missing `workflows` permissions (#66, #98), and failed to trigger subsequent `push` CI workflows on `main` (#48).
5. After the repository became public, `pull_request_target` workflows on self-hosted runners failed at startup with no jobs, and a workflow dispatch could leave its new run queued with no jobs, forcing PRs to wait for the 15-minute sweep (#622).

**Lesson:**
1. **Runner and token isolation:** strictly segregate runner pools. Untrusted PR code runs only on unprivileged `tweakie-gate` runners with read-only permissions; write tokens, AI review dispatch, and merge execution are restricted to trusted `tweakie-merge` and `tweakie-tick` runners executing vetted scripts from `main` (ADR-0002).
2. **Resilient API fallbacks:** implement GitHub REST API fallbacks with retry and backoff in CI helper scripts (`scripts/ci_gate.py`, `scripts/ci_hygiene.py`) to retrieve PR diffs, file lists, and commit statuses when local git transport stalls.
3. **Self-chaining queue ticks:** replace unreliable cron schedules with an active self-chaining daemon workflow (`gate-tick.yml`). A single runner job executes periodic 15-minute sweep iterations over a 4-hour window before dispatching its successor (#92).
4. **Dedicated merge credentials:** configure a separate `TWEAKIE_MERGE_TOKEN` for workflow file changes to trigger post-merge push workflows, with clear human-escalation protocols when privilege barriers arise (#98, #112).
5. **Author-supplied platform evidence:** because self-hosted Linux runners cannot compile or execute macOS and Windows native UI/driver implementations, require explicit local verification logs (`make check-mac` on macOS, `probe-cli` on Windows) before merging platform-touching PRs (ADR-0001, ADR-0005).
6. **Public-repo platform limits:** once a repository is public, GitHub refuses `pull_request_target` workflows on self-hosted runners and can leave a dispatched run queued with no jobs. Keep a gate job that runs no PR code on GitHub-hosted `ubuntu-24.04`, and have the review's wake job check that the dispatched run has jobs and dispatch again when it does not (#622).

**Evidence and limits:** ADR-0001, ADR-0002, ADR-0005, `[verification.md](../procedures/verification.md)`, `scripts/ci_gate.py`, `scripts/ci_merge.py`, `scripts/ci_hygiene.py`, and issues #41, #48, #66, #92, #98, #112, and #622. These patterns address self-hosted Linux infrastructure under GitHub API constraints; managed GitHub-hosted runner pools have different security and scheduling tradeoffs.
