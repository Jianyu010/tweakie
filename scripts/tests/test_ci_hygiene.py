"""PR hygiene rules (scripts/ci_hygiene.py; ported from PPMA)."""

from __future__ import annotations

import pytest

from scripts.ci_hygiene import check, pr_files

GOOD_TITLE = "feat(core): a new provider"
GOOD_BODY = "Closes #92\n\nWhat and why."


def test_a_clean_pr_passes() -> None:
    report = check(GOOD_TITLE, GOOD_BODY, ["Sources/TweakieCore/Agent/X.swift"])
    assert report.errors == []
    assert report.warnings == []


@pytest.mark.parametrize(
    "body",
    [
        "Closes #<!-- issue number -->",
        "no issue here",
        "",
        "see issue 12",
    ],
)
def test_a_pr_without_an_issue_link_fails(body: str) -> None:
    assert any("links no issue" in e for e in check(GOOD_TITLE, body, []).errors)


@pytest.mark.parametrize(
    "body",
    ["Closes #1", "fixes Jianyu010/tweakie#60", "Part of #117", "Resolves #3."],
)
def test_issue_links_are_recognised(body: str) -> None:
    assert check(GOOD_TITLE, body, []).errors == []


@pytest.mark.parametrize(
    "title", ["Update stuff", "feat:missing space", "Feat(api): caps", "perf(api): x", "style: y"]
)
def test_a_non_conventional_title_fails(title: str) -> None:
    assert any("Conventional Commit" in e for e in check(title, GOOD_BODY, []).errors)


@pytest.mark.parametrize("title", ["ci: gate", "fix(api)!: break", "docs(adr,ci): x"])
def test_conventional_titles_pass(title: str) -> None:
    assert check(title, GOOD_BODY, []).errors == []


def test_ci_sensitive_files_warn() -> None:
    report = check(GOOD_TITLE, GOOD_BODY, [".github/workflows/ci.yml", "Makefile"])
    assert report.errors == []
    assert ".github/workflows/ci.yml, Makefile" in report.warnings[0]


@pytest.mark.parametrize(
    "path", ["scripts/ci_hygiene.py", "scripts/sync-labels.sh", "Package.swift"]
)
def test_other_ci_sensitive_paths_warn(path: str) -> None:
    report = check(GOOD_TITLE, GOOD_BODY, [path])
    assert report.errors == []
    assert any(path in w for w in report.warnings)


def test_a_non_sensitive_path_does_not_warn() -> None:
    assert check(GOOD_TITLE, GOOD_BODY, ["docs/idea.md"]).warnings == []


def test_pr_files_reads_every_page_and_both_names_of_a_rename() -> None:
    page2 = "https://api.example/repos/o/r/pulls/7/files?per_page=100&page=2"
    pages = {
        "https://api.example/repos/o/r/pulls/7/files?per_page=100": (
            b'[{"filename": "docs/a.md"}]',
            f'<{page2}>; rel="next", <{page2}>; rel="last"',
        ),
        page2: (b'[{"filename": "ci/new.yml", "previous_filename": ".github/old.yml"}]', ""),
    }
    files = pr_files(7, pages.__getitem__, "https://api.example/", "o/r")
    assert files == ["docs/a.md", "ci/new.yml", ".github/old.yml"]
    assert check(GOOD_TITLE, GOOD_BODY, files).warnings  # the renamed workflow still warns
