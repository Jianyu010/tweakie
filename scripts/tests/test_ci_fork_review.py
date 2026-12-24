"""The strict-JSON fork review script (scripts/ci_fork_review.py)."""

from __future__ import annotations

import json
import urllib.error
from typing import Any

import pytest

from scripts import ci_fork_review
from scripts.ci_fork_review import parse_fork_review, run
from scripts.ci_gate import (
    FORK_REVIEW_CONTEXT,
    FORK_REVIEW_MAX_TOKENS,
    GitHub,
    fork_review_digest,
)

SHA = "a" * 40
BASE = "b" * 40
MERGE = "c" * 40
FILES = [
    {
        "filename": "README.md",
        "status": "modified",
        "changes": 1,
        "patch": "+changed\n",
        "sha": "1" * 40,
    }
]


class FakeGitHub(GitHub):
    def __init__(self) -> None:
        super().__init__("o/r", "t")
        self.pr: dict[str, Any] = {
            "number": 7,
            "state": "open",
            "draft": False,
            "mergeable": True,
            "labels": [],
            "head": {
                "sha": SHA,
                "ref": "feature",
                "repo": {"id": 99, "owner": {"id": 55}},
            },
            "base": {"sha": BASE, "ref": "main"},
            "merge_commit_sha": MERGE,
            "user": {"login": "dev", "id": 42},
            "author_association": "CONTRIBUTOR",
        }
        self.files: list[dict[str, Any]] = [dict(item) for item in FILES]
        self.main = BASE
        self.heads = [7]
        self.tree_sha = "workflow-tree"
        self.merge_parents = [BASE, SHA]
        self.statuses: list[tuple[str, str, str, str, str | None]] = []
        self.comments: list[str] = []
        self.reads = 0

    def pull(self, number: int, wait: bool = True) -> dict[str, Any]:
        self.reads += 1
        return dict(self.pr)

    def pull_files(self, number: int) -> list[dict[str, Any]]:
        return [dict(item) for item in self.files]

    def main_sha(self) -> str:
        return self.main

    def open_pulls_with_head(self, sha: str) -> list[int]:
        return self.heads

    def git_commit(self, sha: str) -> dict[str, Any]:
        return {
            "parents": [{"sha": p} for p in self.merge_parents],
            "tree": {"sha": "merge-tree"},
        }

    def git_tree(self, sha: str, recursive: bool = False) -> dict[str, Any]:
        if recursive:
            return {"tree": []}
        if sha == "merge-tree":
            return {"tree": [{"path": ".github", "type": "tree", "sha": self.tree_sha}]}
        return {"tree": [{"path": ".github", "type": "tree", "sha": "workflow-tree"}]}

    def set_status_context(
        self,
        sha: str,
        context: str,
        state: str,
        description: str,
        url: str | None = None,
    ) -> None:
        self.statuses.append((sha, context, state, description, url))

    def issue_comments(self, number: int, since: str) -> list[dict[str, Any]]:
        return [{"body": b} for b in self.comments]

    def comment(self, number: int, text: str) -> None:
        self.comments.append(text)


def _paths() -> set[str]:
    return {item["filename"] for item in FILES}


# --- strict JSON parser -----------------------------------------------------------------------


def test_valid_empty_and_findings_parse() -> None:
    assert parse_fork_review('{"findings":[]}', _paths()) == []
    got = parse_fork_review(
        '{"findings":[{"severity":"P1","file":"README.md","reason":" fix wording "}]}',
        _paths(),
    )
    assert got == [{"severity": "P1", "file": "README.md", "reason": "fix wording"}]


@pytest.mark.parametrize(
    "text",
    [
        None,
        "",
        "   \n",
        "```json\n{\"findings\":[]}\n```",
        "{}",
        '{"findings":[],"extra":1}',
        '{"findings":[],"findings":[]}',
        '{"findings":{}}',
        '{"findings":[{"severity":"P0","file":"README.md","reason":"a"},'
        '{"severity":"P0","file":"README.md","reason":"b"},'
        '{"severity":"P0","file":"README.md","reason":"c"}]}',
        '{"findings":[{"severity":"P3","file":"README.md","reason":"a"}]}',
        '{"findings":[{"severity":"P0","file":"other.md","reason":"a"}]}',
        '{"findings":[{"severity":"P0","file":"README.md","reason":""}]}',
        '{"findings":[{"severity":"P0","file":"README.md","reason":"'
        + "x" * 401
        + '"}]}',
        '{"findings":[{"severity":"P0","file":"README.md","reason":"a","extra":1}]}',
        "not json",
    ],
)
def test_invalid_model_output_is_rejected(text: str | None) -> None:
    with pytest.raises(ValueError):
        parse_fork_review(text, _paths())


# --- model request ----------------------------------------------------------------------------


class _Response:
    def __init__(self, body: bytes) -> None:
        self.body = body

    def __enter__(self) -> "_Response":
        return self

    def __exit__(self, *args: Any) -> None:
        return None

    def read(self) -> bytes:
        return self.body


def test_the_model_request_is_tool_less_bounded_and_reads_content(monkeypatch) -> None:
    seen: list[dict[str, Any]] = []

    def fake_urlopen(request: Any, timeout: float) -> _Response:
        seen.append(
            {"url": request.full_url, "data": json.loads(request.data), "timeout": timeout}
        )
        return _Response(b'{"choices":[{"message":{"content":"{\\"findings\\":[]}"}}]}')

    monkeypatch.setattr(ci_fork_review.urllib.request, "urlopen", fake_urlopen)
    messages = ci_fork_review.fork_review_messages(FILES)
    got = ci_fork_review.ask_model(messages, "http://127.0.0.1:18081/v1", "m")
    assert got == '{"findings":[]}'
    assert seen[0]["url"] == "http://127.0.0.1:18081/v1/chat/completions"
    body = seen[0]["data"]
    assert body["max_tokens"] == FORK_REVIEW_MAX_TOKENS
    assert body["temperature"] == 0 and body["stream"] is False
    assert body["messages"] == messages
    assert "tools" not in body


@pytest.mark.parametrize(
    "body",
    [b'{"choices":[]}', b'{"choices":[{"message":{}}]}', b"not json", bytes([0xFF, 0xFE])],
)
def test_a_malformed_model_envelope_is_retryable(monkeypatch, body: bytes) -> None:
    monkeypatch.setattr(
        ci_fork_review.urllib.request,
        "urlopen",
        lambda request, timeout: _Response(body),
    )
    with pytest.raises(ci_fork_review.GatewayError):
        ci_fork_review.ask_model([], "http://x", "m")


def test_a_gateway_error_returns_failure_for_retry(monkeypatch) -> None:
    gh = FakeGitHub()

    def bad_envelope(*args: Any, **kwargs: Any) -> Any:
        raise ci_fork_review.GatewayError("gateway response has no choices")

    monkeypatch.setattr(ci_fork_review, "ask_model", bad_envelope)
    assert run(gh, 7, SHA, 55, 2, "https://github.com/o/r/actions/runs/55") == 1
    assert gh.statuses == [] and gh.comments == []


# --- run --------------------------------------------------------------------------------------


def _run(gh: FakeGitHub, monkeypatch, content: str | None) -> int:
    monkeypatch.setattr(ci_fork_review, "ask_model", lambda *a, **k: content)
    return run(gh, 7, SHA, 55, 2, "https://github.com/o/r/actions/runs/55")


def test_a_clean_result_posts_the_digest_bound_status_and_comment(monkeypatch) -> None:
    gh = FakeGitHub()
    assert _run(gh, monkeypatch, '{"findings":[]}') == 0
    assert len(gh.statuses) == 1
    sha, context, state, description, url = gh.statuses[0]
    assert (sha, context, state, url) == (
        SHA,
        FORK_REVIEW_CONTEXT.format(7),
        "success",
        "https://github.com/o/r/actions/runs/55",
    )
    assert description == fork_review_digest(gh.pr, gh.files, 55, 2)
    assert len(gh.comments) == 1 and "Fork review" in gh.comments[0]
    assert "findings" not in gh.comments[0].lower() or "no blocking findings" in gh.comments[0]


def test_findings_post_a_comment_and_never_a_status(monkeypatch) -> None:
    gh = FakeGitHub()
    content = json.dumps(
        {"findings": [{"severity": "P1", "file": "README.md", "reason": "bad <b> fix"}]}
    )
    assert _run(gh, monkeypatch, content) == 0
    assert gh.statuses == []
    assert len(gh.comments) == 1
    assert "P1" in gh.comments[0] and "bad &lt;b&gt; fix" in gh.comments[0]


def test_invalid_output_posts_only_a_comment(monkeypatch) -> None:
    gh = FakeGitHub()
    assert _run(gh, monkeypatch, "not json") == 0
    assert gh.statuses == []
    assert len(gh.comments) == 1 and "valid result" in gh.comments[0]
    # a repeated run of the same attempt comments once; a retry reports its own outcome
    assert _run(gh, monkeypatch, "not json") == 0
    assert len(gh.comments) == 1
    monkeypatch.setattr(ci_fork_review, "ask_model", lambda *a, **k: "not json")
    assert run(gh, 7, SHA, 55, 3, "https://github.com/o/r/actions/runs/55") == 0
    assert len(gh.comments) == 2


def test_a_snapshot_change_during_review_posts_no_status(monkeypatch) -> None:
    gh = FakeGitHub()
    original_pull = gh.pull

    def changed_pull(number: int, wait: bool = True) -> dict[str, Any]:
        pull = original_pull(number, wait)
        if gh.reads >= 2:
            pull["mergeable"] = False
        return pull

    gh.pull = changed_pull  # type: ignore[method-assign]
    assert _run(gh, monkeypatch, '{"findings":[]}') == 0
    assert gh.statuses == []
    assert any("was not posted" in c for c in gh.comments)


@pytest.mark.parametrize(
    "change",
    [
        {"main": "d" * 40},
        {"tree_sha": "other"},
        {"merge_parents": [SHA, BASE]},
        {"head": {"sha": "e" * 40, "ref": "feature", "repo": {"id": 99}}},
        {"author_association": "OWNER"},
        {"draft": True},
        {"state": "closed"},
        {"labels": [{"name": "pr/hold"}]},
        {"heads": [7, 8]},
    ],
)
def test_an_out_of_scope_snapshot_never_calls_the_model(monkeypatch, change: dict[str, Any]) -> None:
    gh = FakeGitHub()
    for key, value in change.items():
        if key == "main":
            gh.main = value
        elif key == "tree_sha":
            gh.tree_sha = value
        elif key == "merge_parents":
            gh.merge_parents = value
        elif key == "heads":
            gh.heads = value
        else:
            gh.pr[key] = value
    called: list[bool] = []
    monkeypatch.setattr(ci_fork_review, "ask_model", lambda *a, **k: called.append(True))
    assert _run(gh, monkeypatch, '{"findings":[]}') == 1
    assert called == []
    assert gh.statuses == []
    assert len(gh.comments) == 1 and "not started" in gh.comments[0]


def test_a_finding_may_cite_a_renamed_file_s_previous_path(monkeypatch) -> None:
    gh = FakeGitHub()
    gh.files = [{**FILES[0], "status": "renamed", "previous_filename": "OLD.md"}]
    content = json.dumps(
        {"findings": [{"severity": "P1", "file": "OLD.md", "reason": "bad move"}]}
    )
    assert _run(gh, monkeypatch, content) == 0
    assert gh.statuses == []
    assert len(gh.comments) == 1 and "bad move" in gh.comments[0]


def test_a_network_error_returns_failure_for_retry(monkeypatch) -> None:
    gh = FakeGitHub()

    def boom(*args: Any, **kwargs: Any) -> Any:
        raise urllib.error.URLError("down")

    monkeypatch.setattr(ci_fork_review, "ask_model", boom)
    assert run(gh, 7, SHA, 55, 2, "https://github.com/o/r/actions/runs/55") == 1
    assert gh.statuses == [] and gh.comments == []


def test_the_user_payload_is_inert_json_of_the_changed_files() -> None:
    messages = ci_fork_review.fork_review_messages(FILES)
    assert messages[0]["role"] == "system"
    payload = json.loads(messages[1]["content"])
    assert payload["files"][0]["file"] == "README.md"
    assert payload["files"][0]["patch"] == "+changed\n"
