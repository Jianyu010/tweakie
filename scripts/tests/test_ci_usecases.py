"""Use-case tree check (scripts/ci_usecases.py)."""

from __future__ import annotations

from pathlib import Path

from scripts.ci_usecases import INDEX_END, INDEX_START, TREE, check_tree, load, main

SCENARIO = """
id = "demo"
title = "Demo"
goal = "Proves the demo."
family = "read-screen"
owner = "@x"
status = "active"
floor = "nightly"
"""

CASE = """
id = "{id}"
title = "A case"
tier = "{tier}"
status = "{status}"
differs_by = "route"
platforms = ["macos"]
backends = ["any"]
budget_minutes = {minutes}

[setup]
recent_activity = true
allow = ["com.apple.Preview"]

[[steps]]
open = {{ app = "Preview", file = "../../fixtures/pic.png" }}

[[steps]]
ask = "what is this?"

[expect]
front_app = "Preview"
"""


def tree(tmp: Path, *cases: tuple[str, str], scenario: str = SCENARIO, **fmt) -> Path:
    """A tree with one scenario `demo`; `cases` are (directory, case.toml text) pairs."""
    root = tmp / "usecases"
    (root / "demo" / "fixtures").mkdir(parents=True)
    (root / "demo" / "fixtures" / "pic.png").write_bytes(b"png")
    (root / "demo" / "scenario.toml").write_text(scenario)
    for name, text in cases:
        (root / "demo" / "cases" / name).mkdir(parents=True)
        (root / "demo" / "cases" / name / "case.toml").write_text(text)
    (root / "README.md").write_text(f"# x\n\n{INDEX_START}\n{INDEX_END}\n")
    return root


def case(id: str = "one", tier: str = "nightly", status: str = "probation", minutes: int = 3) -> str:
    return CASE.format(id=id, tier=tier, status=status, minutes=minutes)


def problems(root: Path) -> list[str]:
    scenarios, parse = load(root)
    return parse + check_tree(scenarios)


def test_a_valid_tree_passes_and_writes_its_index(tmp_path):
    root = tree(tmp_path, ("one", case()))
    assert problems(root) == []
    assert main(["--tree", str(root)]) == 1, "the index is not written yet"
    assert main(["--tree", str(root), "--write"]) == 0
    assert "`one`" in (root / "README.md").read_text()
    assert main(["--tree", str(root)]) == 0


def test_a_runnable_case_needs_an_allowlist(tmp_path):
    missing = case().replace('allow = ["com.apple.Preview"]', "")
    root = tree(tmp_path, ("one", missing))
    assert any("setup.allow" in p for p in problems(root))
    blank = case().replace('allow = ["com.apple.Preview"]', 'allow = ["  "]')
    (root / "demo" / "cases" / "one" / "case.toml").write_text(blank)
    assert any("non-blank `setup.allow`" in p for p in problems(root))


def test_id_must_match_the_directory_and_be_a_slug(tmp_path):
    root = tree(tmp_path, ("one", case(id="Other_Name")))
    assert any("slug equal to the directory name" in p for p in problems(root))


def test_unknown_keys_and_missing_fixtures_fail(tmp_path):
    text = case().replace('backends = ["any"]', 'backends = ["any"]\ncolour = "red"')
    text = text.replace("pic.png", "missing.png")
    found = problems(tree(tmp_path, ("one", text)))
    assert any("unknown key `colour`" in p for p in found)
    assert any("missing.png" in p for p in found)


def test_ask_must_be_the_single_last_step(tmp_path):
    text = case().replace('[[steps]]\nask = "what is this?"', '[[steps]]\nask = "a?"\n\n[[steps]]\nwait = 1.0')
    assert any("exactly one `ask`, as its last step" in p for p in problems(tree(tmp_path, ("one", text))))


def test_a_documented_case_needs_notes_and_does_not_meet_the_floor(tmp_path):
    found = problems(tree(tmp_path, ("one", case(status="documented"))))
    assert any("needs `notes`" in p for p in found)
    assert any("no runnable case at or below the `nightly` floor" in p for p in found)


def test_a_retired_case_needs_a_reason(tmp_path):
    found = problems(tree(tmp_path, ("one", case(status="retired")), ("two", case(id="two"))))
    assert any("needs `retired_reason`" in p for p in found)


def test_the_nightly_budget_is_capped(tmp_path):
    root = tree(tmp_path, ("one", case(minutes=12)), ("two", case(id="two", minutes=12)))
    assert any("over the 45 min budget" in p for p in problems(root))


def test_uc_aliases_are_unique(tmp_path):
    a = case().replace('title = "A case"', 'uc = "UC-009"\ntitle = "A case"')
    b = case(id="two").replace('title = "A case"', 'uc = "UC-009"\ntitle = "A case"')
    assert any("UC-009 is already" in p for p in problems(tree(tmp_path, ("one", a), ("two", b))))


def test_the_repo_tree_is_valid_and_its_index_current():
    assert main(["--tree", str(TREE)]) == 0


def test_capture_issues_takes_only_none(tmp_path):
    text = case().replace('front_app = "Preview"', 'front_app = "Preview"\ncapture_issues = "None"')
    assert any('takes only "none"' in p for p in problems(tree(tmp_path, ("one", text))))


def test_manual_is_not_a_case_tier_yet(tmp_path):
    found = problems(tree(tmp_path, ("one", case(tier="manual")), ("two", case(id="two"))))
    assert any("`tier` must be one of" in p for p in found)


def test_wrong_shapes_are_reported_not_raised(tmp_path):
    bad = case().replace('[expect]\nfront_app = "Preview"', "")
    bad = bad.replace("budget_minutes = 3", 'budget_minutes = 3\nexpect = "everything"')
    bad = bad.replace('status = "probation"', 'status = ["probation"]')
    found = problems(tree(tmp_path, ("one", bad), ("two", case(id="two"))))
    assert any("`expect` must be a table" in p for p in found)
    assert any("`status` must be str" in p for p in found)


def test_budget_must_be_finite(tmp_path):
    found = problems(tree(tmp_path, ("one", case().replace("budget_minutes = 3", "budget_minutes = nan")), ("two", case(id="two"))))
    assert any("`budget_minutes` must be in (0, 60]" in p for p in found)


def test_booleans_are_not_numbers(tmp_path):
    bad = case().replace('[[steps]]\nask = "what is this?"', '[[steps]]\nwait = true\n\n[[steps]]\nask = "what is this?"')
    found = problems(tree(tmp_path, ("one", bad), ("two", case(id="two"))))
    assert any("`wait` takes seconds" in p for p in found)


def test_nested_values_are_typed_like_the_runner(tmp_path):
    bad = case().replace('front_app = "Preview"', 'front_app = "Preview"\ntimeline_in_order = "switched to Preview"\nscreenshot = "yes"')
    bad = bad.replace("recent_activity = true", 'recent_activity = "yes"')
    found = problems(tree(tmp_path, ("one", bad), ("two", case(id="two"))))
    assert any("`expect.timeline_in_order` must be a list of strings" in p for p in found)
    assert any("`expect.screenshot` must be true or false" in p for p in found)
    assert any("`setup.recent_activity` must be true or false" in p for p in found)


def test_budget_has_an_upper_bound(tmp_path):
    found = problems(tree(tmp_path, ("one", case(minutes=61)), ("two", case(id="two"))))
    assert any("`budget_minutes` must be in (0, 60]" in p for p in found)


def test_scenario_reasons_are_strings(tmp_path):
    scen = SCENARIO + "floor_reason = 3\n"
    assert any("`floor_reason` must be a string" in p for p in problems(tree(tmp_path, ("one", case()), scenario=scen)))
