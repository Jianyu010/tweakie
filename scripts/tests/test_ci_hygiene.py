"""PR hygiene rules (scripts/ci_hygiene.py; ported from PPMA)."""

from __future__ import annotations

import pytest

from scripts.ci_hygiene import (
    check,
    enforced_protected,
    parse_protected,
    pr_files,
    protected_issues,
)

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
        page2: (
            b'[{"filename": "ci/new.yml", "previous_filename": ".github/old.yml"},'
            b' {"filename": "docs/b.md", "status": "added"}]',
            "",
        ),
    }
    added: set[str] = set()
    files = pr_files(7, pages.__getitem__, "https://api.example/", "o/r", added)
    assert files == ["docs/a.md", "ci/new.yml", ".github/old.yml", "docs/b.md"]
    assert added == {"docs/b.md"}
    assert check(GOOD_TITLE, GOOD_BODY, files).warnings  # the renamed workflow still warns


PROTECTED = frozenset({81})


@pytest.mark.parametrize(
    "body",
    [
        "Closes #92\nCloses #81",
        "Closes #92, fixes #81",
        "Closes #92\nRESOLVED: #81",
        "Closes #92\nclosed Jianyu010/tweakie#81",
        "Closes #92\nFix https://github.com/Jianyu010/tweakie/issues/81",
    ],
)
def test_a_closing_keyword_on_a_protected_issue_fails(body: str) -> None:
    errors = check(GOOD_TITLE, body, [], PROTECTED).errors
    assert len(errors) == 1
    assert "would close #81" in errors[0] and "`Refs #81`" in errors[0]


def test_a_closing_keyword_in_the_title_fails() -> None:
    errors = check("fix(ci): fixes #81", GOOD_BODY, [], PROTECTED).errors
    assert any("would close #81" in e for e in errors)


@pytest.mark.parametrize(
    "body", ["Closes #92\nRefs #81", "Closes #92\nPart of #81", "Closes #810", "Closes #92 #81"]
)
def test_other_mentions_of_a_protected_issue_pass(body: str) -> None:
    assert check(GOOD_TITLE, body, [], PROTECTED).errors == []


@pytest.mark.parametrize("body", ["Refs #81", "Closes #81"])
def test_a_link_to_a_protected_issue_alone_is_no_issue_link(body: str) -> None:
    errors = check(GOOD_TITLE, body, [], PROTECTED).errors
    assert any("links no issue" in e for e in errors)


def test_the_protected_list_is_read_from_its_file(tmp_path) -> None:
    path = tmp_path / "protected.txt"
    path.write_text("# comment\n81 # reservoir\n\n  7\n", encoding="utf-8")
    assert protected_issues(path) == {81, 7}


def test_a_missing_or_broken_protected_list_fails_closed(tmp_path) -> None:
    with pytest.raises(SystemExit, match="missing"):
        protected_issues(tmp_path / "missing.txt")
    with pytest.raises(SystemExit, match=r"list:2: '81, 82' is not an issue number"):
        parse_protected("7\n81, 82\n", "list")
    with pytest.raises(SystemExit, match="list:2: write the issue number without `#`"):
        parse_protected("# a comment\n#82\n", "list")


def test_the_base_list_is_enforced_and_the_pr_can_only_add(tmp_path) -> None:
    tree = tmp_path / "protected.txt"
    tree.write_text("7\n", encoding="utf-8")  # the PR dropped 81 and added 7
    edits = [".github/protected-issues.txt"]
    assert enforced_protected("81\n", "origin/main", edits, tree) == ({81, 7}, {81})
    # No base list: fine only while the PR adds the file, else the base read failed.
    assert enforced_protected(None, "origin/main", edits, tree, frozenset(edits)) == ({7}, set())
    with pytest.raises(SystemExit, match="could not read .* this PR changes it"):
        enforced_protected(None, "origin/main", edits, tree)
    assert enforced_protected(None, "origin/main", [], tree) == ({7}, set())
    assert enforced_protected("81\n", "origin/main", edits, tmp_path / "gone.txt") == ({81}, {81})
    with pytest.raises(SystemExit, match="no .github/protected-issues.txt"):
        enforced_protected(None, "origin/main", [], tmp_path / "gone.txt")


def test_a_branch_that_does_not_touch_the_list_drops_nothing(tmp_path) -> None:
    tree = tmp_path / "protected.txt"
    tree.write_text("81\n", encoding="utf-8")  # the branch predates #7 on the base
    assert enforced_protected("81\n7\n", "origin/main", ["docs/a.md"], tree) == ({81, 7}, set())


@pytest.mark.parametrize(
    "body", ["Closes: #92", "Closes https://github.com/Jianyu010/tweakie/issues/92", "Refs: #92"]
)
def test_colon_and_url_issue_links_are_recognised(body: str) -> None:
    assert check(GOOD_TITLE, body, [], PROTECTED).errors == []


def test_the_repo_protects_the_use_case_reservoir() -> None:
    assert 81 in protected_issues()


def test_dropping_a_protected_issue_needs_an_explicit_unprotect() -> None:
    errors = check(GOOD_TITLE, GOOD_BODY, [], PROTECTED, frozenset({81})).errors
    assert len(errors) == 1 and "removes #81" in errors[0] and "`Unprotect #81`" in errors[0]
    assert "merge the base branch" in errors[0]
    body = GOOD_BODY + "\nUnprotect #81: the reservoir moved to a project board."
    assert check(GOOD_TITLE, body, [], PROTECTED, frozenset({81})).errors == []


@pytest.mark.parametrize(
    "ref", ["other/repo#81", "https://github.com/other/repo/issues/81"]
)
def test_closing_another_repos_issue_is_not_ours(ref: str) -> None:
    body = f"Closes #92\nCloses {ref}"
    assert check(GOOD_TITLE, body, [], PROTECTED, repo="Jianyu010/tweakie").errors == []
    # Unknown repo: stay strict.
    assert check(GOOD_TITLE, body, [], PROTECTED).errors


def test_this_repos_full_reference_still_counts() -> None:
    body = "Closes #92\nCloses jianyu010/Tweakie#81"
    errors = check(GOOD_TITLE, body, [], PROTECTED, repo="Jianyu010/tweakie").errors
    assert any("would close #81" in e for e in errors)



def test_another_repos_issue_with_a_protected_number_is_an_issue_link() -> None:
    body = "Closes other/repo#81"
    assert check(GOOD_TITLE, body, [], PROTECTED, repo="Jianyu010/tweakie").errors == []
    assert any("links no issue" in e for e in check(GOOD_TITLE, body, [], PROTECTED).errors)
