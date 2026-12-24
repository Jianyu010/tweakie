"""The strict-JSON fork review of an untrusted PR head (opencode-review.yml `fork-review` job).

The gate dispatches main's opencode-review.yml with ``mode=fork`` for an external PR head that is
in the automatic fork-review scope. This script runs on the self-hosted reviewer runner without
checkout: the PR diff is read through the GitHub API as inert data, sent to the tool-less local
model, and the model's answer is accepted only as strict JSON. A clean result posts the bot
``Fork review #<pr>`` commit status whose digest binds the scope, head/base and this trusted run;
invalid or empty output posts only a comment, never a status, which leaves the automatic route
closed for the head. Nothing from the PR is executed or written into a command line.
"""

from __future__ import annotations

import html
import json
import os
import re
import sys
import urllib.error
import urllib.request
from typing import Any

# When run as ``python3 -I`` from the fetched scripts directory, the repository root is not on
# sys.path; add it explicitly so ``scripts.ci_gate`` resolves from the same trusted fetch.
_ROOT = os.path.dirname(os.path.dirname(os.path.abspath(__file__)))
if _ROOT not in sys.path:
    sys.path.insert(0, _ROOT)

from scripts.ci_gate import (  # noqa: E402
    DEFAULT_BRANCH,
    DOCS_LABEL,
    FORK_REVIEW_CONTEXT,
    FORK_REVIEW_HEADING,
    FORK_REVIEW_MAX_FINDINGS,
    FORK_REVIEW_MAX_REASON,
    FORK_REVIEW_MAX_TOKENS,
    HOLD_NAMES,
    GitHub,
    external_ci_definition_problem,
    fork_review_digest,
    fork_review_messages,
    fork_scope_digest,
    fork_scope_problems,
    is_trusted,
    review_exempt,
)

DEFAULT_BASE_URL = "http://127.0.0.1:18081/v1"
DEFAULT_MODEL = "DeepSeek-V4.1-Flash-1017"
MARK = "<!-- fork-review:sha={sha} run={run} attempt={attempt} -->"
SHA_RE = re.compile(r"^[0-9a-f]{40}$")


def _unique_object(pairs: list[tuple[str, Any]]) -> dict[str, Any]:
    obj: dict[str, Any] = {}
    for key, value in pairs:
        if key in obj:
            raise ValueError(f"duplicate key {key!r}")
        obj[key] = value
    return obj


def parse_fork_review(text: str | None, paths: set[str]) -> list[dict[str, str]]:
    """Validate the model's strict JSON; return findings ([] is a valid clean answer).

    Raises ``ValueError`` for an empty response, markdown fences, extra or duplicate keys, more
    than ``FORK_REVIEW_MAX_FINDINGS`` findings, an unknown severity/file, or an overlong reason.
    """
    if not isinstance(text, str) or not text.strip():
        raise ValueError("empty model response")
    try:
        data = json.loads(text, object_pairs_hook=_unique_object)
    except ValueError as exc:
        raise ValueError(f"invalid JSON: {exc}") from exc
    if not isinstance(data, dict) or set(data) != {"findings"}:
        raise ValueError("top-level JSON must have only the findings key")
    findings = data["findings"]
    if not isinstance(findings, list):
        raise ValueError("findings must be a list")
    if len(findings) > FORK_REVIEW_MAX_FINDINGS:
        raise ValueError(f"more than {FORK_REVIEW_MAX_FINDINGS} findings")
    clean: list[dict[str, str]] = []
    for item in findings:
        if not isinstance(item, dict) or set(item) != {"severity", "file", "reason"}:
            raise ValueError("each finding must have only severity, file and reason")
        severity = item["severity"]
        file = item["file"]
        reason = item["reason"]
        if severity not in ("P0", "P1", "P2"):
            raise ValueError("severity must be P0, P1 or P2")
        if not isinstance(file, str) or file not in paths:
            raise ValueError("file must be a changed file in the patch")
        if (
            not isinstance(reason, str)
            or not reason.strip()
            or len(reason) > FORK_REVIEW_MAX_REASON
        ):
            raise ValueError("reason must be 1-400 characters")
        clean.append({"severity": severity, "file": file, "reason": reason.strip()})
    return clean


def _comment_once(gh: GitHub, number: int, mark: str, body: str) -> None:
    comments = gh.issue_comments(number, "1970-01-01T00:00:00Z")
    if any(mark in str(c.get("body") or "") for c in comments):
        return
    gh.comment(number, f"{body}\n\n{mark}")


def _display(text: str) -> str:
    return " ".join(html.escape(text).split())


def _snapshot_problem(gh: GitHub, pull: dict[str, Any], files: list[dict[str, Any]], number: int, sha: str) -> str:
    if pull.get("state", "open") != "open":
        return "the PR is not open"
    if pull.get("draft"):
        return "the PR is a draft"
    if is_trusted(pull):
        return "the PR author is not external"
    if str((pull.get("head") or {}).get("sha") or "") != sha:
        return "the PR head changed"
    base = pull.get("base") or {}
    if base.get("ref") != DEFAULT_BRANCH:
        return "the PR base is not main"
    if pull.get("mergeable") is False:
        return "the PR conflicts with its base"
    labels = {label.get("name") for label in pull.get("labels") or []}
    if HOLD_NAMES & labels:
        return "the PR is on hold"
    if gh.main_sha() != str(base.get("sha") or ""):
        return "the base is not current main"
    if gh.open_pulls_with_head(sha) != [number]:
        return "the head is shared with another open PR"
    ci_problem = external_ci_definition_problem(gh, pull, files)
    if ci_problem:
        return ci_problem
    paths = [str(item.get("filename") or "") for item in files]
    if review_exempt(paths):
        return "the PR changes only review-exempt record docs"
    scope = fork_scope_problems(pull, files)
    if scope:
        return scope
    return ""


def _snapshot_key(pull: dict[str, Any], files: list[dict[str, Any]]) -> tuple[str, str, str]:
    return (
        fork_scope_digest(pull, files),
        str((pull.get("head") or {}).get("sha") or ""),
        str((pull.get("base") or {}).get("sha") or ""),
    )


def _load(gh: GitHub, number: int, sha: str) -> tuple[dict[str, Any], list[dict[str, Any]]]:
    # wait=True: the test merge commit GitHub computes is needed for the CI-definition check.
    pull = gh.pull(number, wait=True)
    files = gh.pull_files(number)
    return pull, files


def _outcome_comment(sha: str, run_id: int, heading: str, lines: list[str]) -> str:
    return "\n".join([f"{FORK_REVIEW_HEADING} {heading}", *lines])


class GatewayError(Exception):
    """The model gateway returned an unusable HTTP envelope; retry rather than blame the model."""


def ask_model(
    messages: list[dict[str, str]],
    base_url: str,
    model: str,
    api_key: str = "",
    timeout: float = 120.0,
) -> str:
    """Call the tool-less local chat-completions gateway; return the message content."""
    url = base_url.rstrip("/") + "/chat/completions"
    body = {
        "model": model,
        "messages": messages,
        "max_tokens": FORK_REVIEW_MAX_TOKENS,
        "temperature": 0,
        "stream": False,
    }
    request = urllib.request.Request(
        url, data=json.dumps(body).encode("utf-8"), method="POST"
    )
    request.add_header("Content-Type", "application/json")
    if api_key:
        request.add_header("Authorization", f"Bearer {api_key}")
    with urllib.request.urlopen(request, timeout=timeout) as response:
        raw = response.read()
    try:
        data = json.loads(raw.decode("utf-8"))
    except ValueError as exc:
        raise GatewayError(f"unreadable gateway response: {exc}") from exc
    choices = data.get("choices") if isinstance(data, dict) else None
    if not isinstance(choices, list) or not choices:
        raise GatewayError("gateway response has no choices")
    message = choices[0].get("message") if isinstance(choices[0], dict) else None
    content = message.get("content") if isinstance(message, dict) else None
    if not isinstance(content, str):
        raise GatewayError("gateway response has no message content")
    return content


def run(
    gh: GitHub,
    number: int,
    sha: str,
    run_id: int,
    run_attempt: int,
    run_url: str,
    *,
    base_url: str = DEFAULT_BASE_URL,
    model: str = DEFAULT_MODEL,
    api_key: str = "",
) -> int:
    mark = MARK.format(sha=sha, run=run_id, attempt=run_attempt)
    try:
        pull, files = _load(gh, number, sha)
        problem = _snapshot_problem(gh, pull, files, number, sha)
        if problem:
            _comment_once(
                gh,
                number,
                mark,
                _outcome_comment(
                    sha,
                    run_id,
                    "is unavailable",
                    [f"The fork review was not started: {_display(problem)}."],
                ),
            )
            print(f"fork review: #{number}: not started: {problem}")
            return 1  # a failed run is retried by the sweep once the snapshot is in scope
        before = _snapshot_key(pull, files)
        paths = {
            str(item.get(key) or "")
            for item in files
            for key in ("filename", "previous_filename")
        } - {""}
        # Envelope failures raise GatewayError (retried by the sweep); only the model's own
        # content is judged here and deliberately not retried.
        content = ask_model(fork_review_messages(files), base_url, model, api_key)
        try:
            findings = parse_fork_review(content, paths)
            invalid = ""
        except ValueError as exc:
            findings = []
            invalid = str(exc)
        if invalid:
            _comment_once(
                gh,
                number,
                mark,
                _outcome_comment(
                    sha,
                    run_id,
                    "did not produce a valid result",
                    [
                        "The automated fork review could not produce a valid result for this "
                        "head, so no clean fork review status was posted. A maintainer can add "
                        "`ai-review` to review it by hand.",
                        f"Reason: {_display(invalid)}",
                    ],
                ),
            )
            print(f"fork review: #{number}: invalid model result: {invalid}")
            return 0
        if findings:
            lines = [
                f"The automated fork review reported {len(findings)} finding(s); no clean fork "
                "review status was posted. A maintainer can review the PR.",
                "",
            ]
            for finding in findings:
                lines.append(
                    f"- **{finding['severity']}** `{_display(finding['file'])}`: "
                    f"{_display(finding['reason'])}"
                )
            _comment_once(
                gh, number, mark, _outcome_comment(sha, run_id, "findings", lines)
            )
            print(f"fork review: #{number}: {len(findings)} finding(s)")
            return 0
        after_pull, after_files = _load(gh, number, sha)
        problem = _snapshot_problem(gh, after_pull, after_files, number, sha)
        if problem or _snapshot_key(after_pull, after_files) != before:
            _comment_once(
                gh,
                number,
                mark,
                _outcome_comment(
                    sha,
                    run_id,
                    "was not posted",
                    [
                        "The PR changed while the fork review was running, so its clean result "
                        "does not cover the current revision ("
                        f"{_display(problem or 'revision changed')})."
                    ],
                ),
            )
            print(f"fork review: #{number}: PR changed during review; no status posted")
            return 0
        digest = fork_review_digest(after_pull, after_files, run_id, run_attempt)
        gh.set_status_context(
            sha, FORK_REVIEW_CONTEXT.format(number), "success", digest, run_url
        )
        _comment_once(
            gh,
            number,
            mark,
            _outcome_comment(
                sha,
                run_id,
                "clean",
                [
                    f"The automated fork review of `{sha[:7]}` reported no blocking findings. "
                    "The narrow docs auto-merge route still requires a collaborator's "
                    f"`{DOCS_LABEL}` scope confirmation; other external PRs are merged by a "
                    "person."
                ],
            ),
        )
        print(f"fork review: #{number}: clean status posted for {sha[:7]}")
        return 0
    except (urllib.error.URLError, TimeoutError, OSError, GatewayError) as exc:
        print(f"::error::fork review #{number} failed: {exc}")
        return 1


def _env_int(name: str) -> int:
    value = os.environ.get(name, "")
    if not value.isdigit() or int(value) <= 0:
        raise ValueError(f"{name} is missing or not a positive integer")
    return int(value)


def main() -> int:
    number = _env_int("PR")
    sha = os.environ.get("SHA", "")
    if not SHA_RE.match(sha):
        raise SystemExit("SHA is missing or not a 40-hex commit")
    run_id = _env_int("GITHUB_RUN_ID")
    attempt = _env_int("GITHUB_RUN_ATTEMPT")
    repo = os.environ["GITHUB_REPOSITORY"]
    server = os.environ.get("GITHUB_SERVER_URL", "https://github.com")
    run_url = f"{server}/{repo}/actions/runs/{run_id}"
    gh = GitHub(repo, os.environ["GITHUB_TOKEN"])
    return run(
        gh,
        number,
        sha,
        run_id,
        attempt,
        run_url,
        base_url=os.environ.get("FORK_REVIEW_BASE_URL", DEFAULT_BASE_URL),
        model=os.environ.get("FORK_REVIEW_MODEL", DEFAULT_MODEL),
        api_key=os.environ.get("FORK_REVIEW_API_KEY", ""),
    )


if __name__ == "__main__":
    sys.exit(main())
