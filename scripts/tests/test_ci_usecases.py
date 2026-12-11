"""Use-case tree check (scripts/ci_usecases.py)."""

from __future__ import annotations

import json
import shutil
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


def test_a_scroll_needs_a_direction_and_other_verbs_cannot_take_one(tmp_path):
    steps = (
        '[[steps]]\nsnapshot = "s"\n\n'
        '[[steps]]\nact = { snapshot = "s", node = "list", verb = "scroll", '
        'direction = "down", expect = "renewed" }\n\n'
        '[[steps]]\nask = "what is this?"'
    )
    opening = '[[steps]]\nopen = { app = "Preview", file = "../../fixtures/pic.png" }\n\n'
    good = case().replace(opening + '[[steps]]\nask = "what is this?"', opening + steps)
    good = good.replace(
        'allow = ["com.apple.Preview"]',
        'allow = ["com.apple.Preview"]\nbinding = "powershell.exe"\n'
        'snapshot = "../../fixtures/controls.toml"',
    )
    fixture = (
        '[[control]]\nalias = "list"\nrole = "List"\nname = "Fixture list"\n'
        'actions = ["scroll"]\n'
    )

    def checked(directory: str, text: str) -> list[str]:
        root = tree(tmp_path / directory, ("one", text))
        (root / "demo" / "fixtures" / "controls.toml").write_text(fixture)
        return problems(root)

    assert checked("ok", good) == []
    missing = good.replace(', direction = "down"', "")
    assert any(
        "verb `scroll` needs a `direction`" in p for p in checked("missing", missing)
    )
    stray = good.replace(
        'verb = "scroll", direction = "down"', 'verb = "invoke", direction = "down"'
    )
    assert any(
        "belongs to the `scroll` and `scroll-to` verbs" in p
        for p in checked("stray", stray)
    )

    # A scroll-to names its target and moves the same way a scroll does.
    scroll_to = good.replace(
        'verb = "scroll", direction = "down"', 'verb = "scroll-to", name = "Fixture target", direction = "down"'
    ).replace('expect = "renewed"', 'expect = "in-view"')
    assert checked("to-ok", scroll_to) == []
    no_direction = scroll_to.replace(', direction = "down"', "")
    assert any(
        "verb `scroll-to` needs a `direction`" in p
        for p in checked("to-direction", no_direction)
    )
    no_name = scroll_to.replace('name = "Fixture target", ', "")
    assert any(
        "verb `scroll-to` needs a non-blank `name`" in p
        for p in checked("to-name", no_name)
    )
    stray_name = good.replace(
        'verb = "scroll", direction = "down"', 'verb = "invoke", name = "Fixture target"'
    )
    assert any(
        "`act.name` and `act.role` belong to the `scroll-to` verb" in p
        for p in checked("to-stray", stray_name)
    )


def test_a_look_step_is_shaped_and_typed(tmp_path):
    look = '[[steps]]\nlook = { expect = "verdict" }\n'
    base = case().replace('[expect]\nfront_app = "Preview"\n', "")
    good = base.replace('[[steps]]\nask = "what is this?"', look)
    assert problems(tree(tmp_path / "ok", ("one", good))) == []

    # A table in `expect` is unhashable: it must be reported, not raised (#481 F5).
    found = problems(tree(tmp_path / "unhashable", ("one", good.replace('expect = "verdict"', "expect = []"))))
    assert any("`look` needs `expect`" in p for p in found)

    wording = good.replace('look = { expect = "verdict" }', 'look = { expect = "verdict", line_contains = ["x"] }')
    assert any(
        "`look.line_contains` needs" in p
        for p in problems(tree(tmp_path / "wording", ("one", wording)))
    )

    with_expect = case().replace('[[steps]]\nask = "what is this?"', look)
    assert any(
        "takes no `[expect]` or `[judge]`" in p
        for p in problems(tree(tmp_path / "expect", ("one", with_expect)))
    )

    both = base.replace('[[steps]]\nask = "what is this?"', look + '\n[[steps]]\nask = "a?"\n')
    assert any("either `ask` or `look`" in p for p in problems(tree(tmp_path / "both", ("one", both))))

    off = good.replace("recent_activity = true", "recent_activity = false")
    assert any(
        "`look` case needs `setup.recent_activity = true`" in p
        for p in problems(tree(tmp_path / "off", ("one", off)))
    )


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


EVAL_SCENARIO = """
id = "eval-demo"
title = "Eval demo"
goal = "Proves the eval family."
family = "context-quality"
owner = "@x"
status = "active"
floor = "biweekly"
floor_reason = "eval fixtures run at the biweekly gate"
"""


def eval_manifest(**over) -> dict:
    data = {
        "id": "case-one",
        "title": "Case one",
        "source": "web",
        "app": "browser",
        "question": "What is below the fold?",
        "raw": {"app": "Chrome", "title": "Example", "screenshot": "screen.jpg"},
        "compiled": [{"tool": "dom", "source": "https://example.test", "text": "the answer"}],
        "judge": {"required_facts": ["the answer"]},
    }
    data.update(over)
    return data


def eval_tree(tmp: Path, manifest: dict | None = None) -> Path:
    """A tree with one eval family `eval-demo` and one fixture `case-one`."""
    root = tmp / "usecases"
    family = root / "eval-demo"
    fixture = family / "fixtures" / "case-one"
    fixture.mkdir(parents=True)
    (fixture / "screen.jpg").write_bytes(b"jpg")
    (fixture / "scenario.json").write_text(
        json.dumps(manifest if manifest is not None else eval_manifest()), encoding="utf-8"
    )
    (family / "scenario.toml").write_text(EVAL_SCENARIO)
    (root / "README.md").write_text(f"# x\n\n{INDEX_START}\n{INDEX_END}\n")
    return root


def test_an_eval_family_needs_no_cases_and_is_indexed(tmp_path):
    root = eval_tree(tmp_path)
    assert problems(root) == []
    assert main(["--tree", str(root), "--write"]) == 0
    readme = (root / "README.md").read_text()
    assert "Evaluation fixtures" in readme
    assert "(eval-demo/fixtures/case-one/scenario.json)" in readme


def test_an_eval_family_needs_at_least_one_fixture(tmp_path):
    root = eval_tree(tmp_path)
    shutil.rmtree(root / "eval-demo" / "fixtures" / "case-one")
    assert any("at least one" in p for p in problems(root))


def test_eval_manifest_id_and_files_are_checked(tmp_path):
    root = eval_tree(tmp_path, eval_manifest(id="Other"))
    assert any("slug equal to the directory name" in p for p in problems(root))
    raw = eval_manifest()
    raw["raw"]["screenshot"] = "missing.jpg"
    root = eval_tree(tmp_path / "second", raw)
    assert any("`raw.screenshot` `missing.jpg` does not exist" in p for p in problems(root))


def test_eval_manifest_labels_and_facts_are_checked(tmp_path):
    root = eval_tree(tmp_path, eval_manifest(source="  "))
    assert any("`source` must be a non-empty string" in p for p in problems(root))
    facts = eval_manifest()
    facts["judge"]["required_facts"] = []
    root = eval_tree(tmp_path / "second", facts)
    assert any("`judge.required_facts`" in p for p in problems(root))


def test_an_eval_manifest_may_have_no_compiled_evidence(tmp_path):
    # The D group (login wall, JS-only canvas, scan, silent video) runs with no ideal text.
    assert problems(eval_tree(tmp_path, eval_manifest(compiled=[]))) == []


def test_eval_questions_are_made_safe_for_the_index_table(tmp_path):
    root = eval_tree(tmp_path, eval_manifest(question="A | B\nsecond line"))
    assert main(["--tree", str(root), "--write"]) == 0
    assert "A \\| B second line" in (root / "README.md").read_text()


def test_a_non_string_family_is_reported_not_raised(tmp_path):
    root = tree(tmp_path, ("one", case()), scenario=SCENARIO.replace('"read-screen"', '["read-screen"]'))
    assert any("`family` must be a string" in p for p in problems(root))


def test_an_invalid_utf8_manifest_is_reported_not_raised(tmp_path):
    root = eval_tree(tmp_path)
    (root / "eval-demo" / "fixtures" / "case-one" / "scenario.json").write_bytes(b"\xff\xfe{")
    assert any("does not parse" in p for p in problems(root))


def test_eval_manifest_matches_the_fields_the_eval_reads(tmp_path):
    bad = eval_manifest()
    bad["raw"]["url"] = 3
    bad["compiled"][0]["tier"] = "pixels"
    bad["history"] = {
        "recent_activity": 5,
        "earlier_frames": [{"screenshot": "screen.jpg"}],
    }
    bad["follow_up"] = {
        "question": "and then?",
        "compiled": [{"tool": "dom"}],
        "judge": {"forbidden_claims": []},
    }
    found = problems(eval_tree(tmp_path, bad))
    assert any("`raw.url` must be a string or null" in p for p in found)
    assert any("`compiled` item 1 `tier` must be one of" in p for p in found)
    assert any("`history.recent_activity` must be a string" in p for p in found)
    assert any("history frame 1 needs a string `label`" in p for p in found)
    assert any("`follow_up.compiled` item 1 needs string" in p for p in found)
    assert any("`follow_up.judge.required_facts`" in p for p in found)


def test_an_explicit_null_tier_is_reported(tmp_path):
    # The Rust default applies to a missing key only; a present null fails to deserialize.
    manifest = eval_manifest()
    manifest["compiled"][0]["tier"] = None
    found = problems(eval_tree(tmp_path, manifest))
    assert any("`compiled` item 1 `tier` must be one of" in p for p in found)


def test_a_manifest_symlink_out_of_the_fixture_is_reported(tmp_path):
    outside = tmp_path / "outside.json"
    outside.write_text(json.dumps(eval_manifest()), encoding="utf-8")
    root = eval_tree(tmp_path / "tree")
    manifest = root / "eval-demo" / "fixtures" / "case-one" / "scenario.json"
    manifest.unlink()
    try:
        manifest.symlink_to(outside)
    except OSError:
        return  # Windows without symlink privilege; the confinement is still exercised on CI.
    assert any("must stay inside the fixture directory" in p for p in problems(root))


def test_eval_manifest_paths_must_stay_inside_the_fixture(tmp_path):
    outside = tmp_path / "secret.jpg"
    outside.write_bytes(b"jpg")
    for i, name in enumerate(("../secret.jpg", str(outside), "..\\secret.jpg")):
        manifest = eval_manifest()
        manifest["raw"]["screenshot"] = name
        root = eval_tree(tmp_path / f"case{i}", manifest)
        assert any("must stay inside the fixture directory" in p for p in problems(root)), name


LIVE_CASE = """
id = "live"
title = "A live case"
tier = "weekly"
status = "probation"
differs_by = "state"
platforms = ["windows"]
backends = ["any"]
budget_minutes = 2

[setup]
recent_activity = false
allow = ["powershell.exe"]
policy = "../../fixtures/policy.json"
binding = "powershell.exe"
snapshot = "../../fixtures/controls.toml"

[[steps]]
snapshot = "first"

[[steps]]
act = { snapshot = "first", node = "toggle", verb = "toggle", expect_issue = "expired" }
"""

CONTROLS = """
[[control]]
alias = "toggle"
role = "CheckBox"
name = "Fixture toggle"
actions = ["toggle"]
toggled = "off"
"""


def live_tree(tmp: Path, text: str = LIVE_CASE) -> Path:
    # A nightly filler keeps the demo scenario above its floor.
    root = tree(tmp, ("live", text), ("filler", case(id="filler")))
    fixtures = root / "demo" / "fixtures"
    (fixtures / "policy.json").write_text("{}", encoding="utf-8")
    (fixtures / "controls.toml").write_text(CONTROLS, encoding="utf-8")
    return root


def test_a_live_case_needs_its_binding_and_snapshot_fixtures(tmp_path):
    assert problems(live_tree(tmp_path)) == []
    missing = LIVE_CASE.replace('binding = "powershell.exe"\n', "")
    found = problems(live_tree(tmp_path / "no-binding", missing))
    assert any("a live step needs `setup.binding`" in p for p in found)


def test_a_live_act_names_an_earlier_snapshot_label(tmp_path):
    text = LIVE_CASE.replace('snapshot = "first", node', 'snapshot = "missing", node')
    found = problems(live_tree(tmp_path, text))
    assert any("`act.snapshot` `missing` is not an earlier `snapshot` label" in p for p in found)
    text = LIVE_CASE.replace(
        'act = { snapshot = "first", node = "toggle", verb = "toggle", expect_issue = "expired" }',
        'read = { snapshot = "missing", node = "toggle", expect = "recovered" }',
    )
    found = problems(live_tree(tmp_path / "read", text))
    assert any("`read.snapshot` `missing` is not an earlier `snapshot` label" in p for p in found)
    text = LIVE_CASE.replace('[[steps]]\nsnapshot = "first"\n\n', "").replace(
        'act = { snapshot = "first", node', "act = { node"
    )
    found = problems(live_tree(tmp_path / "no-first", text))
    assert any("needs an earlier `snapshot` step" in p for p in found)


def test_a_background_read_names_an_earlier_label_and_a_boolean_choice(tmp_path):
    step = 'act = { snapshot = "first", node = "toggle", verb = "toggle", expect_issue = "expired" }'
    text = LIVE_CASE.replace(
        step,
        'snapshot_background = "behind"\n\n[[steps]]\n'
        'read = { snapshot = "behind", node = "toggle", expect = "recovered", '
        "background = true }",
    )
    assert problems(live_tree(tmp_path / "ok", text)) == []

    malformed = LIVE_CASE.replace(
        step,
        'read = { snapshot = "first", node = "toggle", expect = "recovered", '
        'background = "yes" }',
    )
    found = problems(live_tree(tmp_path / "bad", malformed))
    assert any("optional boolean `background`" in p for p in found)

    # The detectors treat the new key like `snapshot`: background-only steps mark the case
    # live, and they count as a check when the case names no expectation.
    background_only = LIVE_CASE.replace('snapshot = "first"', 'snapshot_background = "first"')
    background_only = background_only.replace(step, 'snapshot_background = "behind"')
    found = problems(live_tree(tmp_path / "check", background_only))
    assert not any("needs `expect`, `judge` or a `look` step" in p for p in found), found
    assert not any("exactly one `ask`" in p for p in found), found
    unbound = background_only.replace('binding = "powershell.exe"\n', "")
    found = problems(live_tree(tmp_path / "unbound", unbound))
    assert any("a live step needs `setup.binding`" in p for p in found), found


def test_a_confirm_needs_an_earlier_act_in_a_live_case(tmp_path):
    text = LIVE_CASE.split("[[steps]]")[0] + '[[steps]]\nconfirm = "verified"\n'
    found = problems(live_tree(tmp_path, text))
    assert any("`confirm` needs an earlier `act`" in p for p in found)


def test_a_confirm_after_a_needs_confirmation_act_is_accepted(tmp_path):
    text = LIVE_CASE.replace(
        'act = { snapshot = "first", node = "toggle", verb = "toggle", expect_issue = "expired" }',
        'act = { snapshot = "first", node = "toggle", verb = "toggle", '
        'expect = "needs-confirmation" }',
    )
    text += '[[steps]]\nconfirm = "verified"\n'
    assert problems(live_tree(tmp_path, text)) == []


def test_a_batch_preview_and_its_confirm_are_accepted(tmp_path):
    text = LIVE_CASE.replace(
        'act = { snapshot = "first", node = "toggle", verb = "toggle", expect_issue = "expired" }',
        'batch = { snapshot = "first", steps = [\n'
        '  { node = "toggle", verb = "toggle" },\n'
        '  { node = "toggle", verb = "select" },\n'
        '], expect = "needs-confirmation" }',
    )
    text += '[[steps]]\nconfirm = "stopped:1"\n'
    assert problems(live_tree(tmp_path, text)) == []


def test_a_batch_rejects_an_input_verb_and_a_non_last_renewal(tmp_path):
    def with_batch(entries: str) -> str:
        return LIVE_CASE.replace(
            'act = { snapshot = "first", node = "toggle", verb = "toggle", '
            'expect_issue = "expired" }',
            f'batch = {{ snapshot = "first", steps = [\n{entries}], '
            f'expect = "needs-confirmation" }}',
        )

    input_verb = with_batch(
        '  { node = "toggle", verb = "type" },\n'
        '  { node = "toggle", verb = "toggle" },\n'
    )
    found = problems(live_tree(tmp_path / "input", input_verb))
    assert any("batch entry 1 `verb` must be one of" in p for p in found)
    renewal = with_batch(
        '  { node = "toggle", verb = "scroll", direction = "down" },\n'
        '  { node = "toggle", verb = "toggle" },\n'
    )
    found = problems(live_tree(tmp_path / "renewal", renewal))
    assert any("batch entry 1 must be last" in p for p in found)
    diagonal = with_batch(
        '  { node = "toggle", verb = "scroll", direction = "diagonal" },\n'
        '  { node = "toggle", verb = "toggle" },\n'
    )
    found = problems(live_tree(tmp_path / "diagonal", diagonal))
    assert any("`direction` must be up, down, left or right" in p for p in found)
    one = with_batch('  { node = "toggle", verb = "toggle" },\n')
    found = problems(live_tree(tmp_path / "one", one))
    assert any("`batch` needs 2 to 5 `steps`" in p for p in found)


def test_a_batch_associates_value_with_set_value(tmp_path):
    def with_batch(entries: str) -> str:
        return LIVE_CASE.replace(
            'act = { snapshot = "first", node = "toggle", verb = "toggle", '
            'expect_issue = "expired" }',
            f'batch = {{ snapshot = "first", steps = [\n{entries}], '
            f'expect = "needs-confirmation" }}',
        )

    stray = with_batch(
        '  { node = "toggle", verb = "toggle", value = "x" },\n'
        '  { node = "toggle", verb = "select" },\n'
    )
    found = problems(live_tree(tmp_path / "stray", stray))
    assert any("`value` belongs to the `set-value` verb" in p for p in found)
    missing = with_batch(
        '  { node = "toggle", verb = "toggle" },\n'
        '  { node = "toggle", verb = "set-value" },\n'
    )
    found = problems(live_tree(tmp_path / "missing", missing))
    assert any("needs a `value`" in p for p in found)
    ok = with_batch(
        '  { node = "toggle", verb = "set-value", value = "x" },\n'
        '  { node = "toggle", verb = "toggle" },\n'
    )
    assert problems(live_tree(tmp_path / "ok", ok)) == []


def test_a_confirm_after_a_refusal_act_is_rejected(tmp_path):
    text = LIVE_CASE + '[[steps]]\nconfirm = "verified"\n'
    found = problems(live_tree(tmp_path, text))
    assert any("needs an earlier `act` or `batch` with" in p for p in found)


def test_a_confirm_after_a_wait_keeps_the_needs_confirmation_act(tmp_path):
    text = LIVE_CASE.replace(
        'act = { snapshot = "first", node = "toggle", verb = "toggle", expect_issue = "expired" }',
        'act = { snapshot = "first", node = "toggle", verb = "toggle", '
        'expect = "needs-confirmation" }',
    )
    text += '[[steps]]\nwait = 1\n[[steps]]\nconfirm = "verified"\n'
    assert problems(live_tree(tmp_path, text)) == []


def test_a_confirm_after_a_later_refusal_act_is_rejected(tmp_path):
    text = LIVE_CASE.replace(
        'act = { snapshot = "first", node = "toggle", verb = "toggle", expect_issue = "expired" }',
        'act = { snapshot = "first", node = "toggle", verb = "toggle", '
        'expect = "needs-confirmation" }\n\n[[steps]]\n'
        'act = { snapshot = "first", node = "toggle", verb = "toggle", '
        'expect_issue = "expired" }',
    )
    text += '[[steps]]\nconfirm = "verified"\n'
    found = problems(live_tree(tmp_path, text))
    assert any("needs an earlier `act` or `batch` with" in p for p in found)


def test_a_lone_confirm_makes_a_case_live(tmp_path):
    text = LIVE_CASE.split("[[steps]]")[0].replace('binding = "powershell.exe"\n', "")
    text += '[[steps]]\nconfirm = "verified"\n'
    found = problems(live_tree(tmp_path, text))
    assert any("a live step needs `setup.binding`" in p for p in found)


def test_a_non_live_act_with_an_outcome_is_rejected(tmp_path):
    ask = '[[steps]]\nask = "what is this?"'
    with_act = (
        '[[steps]]\nact = { snapshot = "snapshot-absent", node = "uia:1.1", '
        'verb = "toggle", expect = "verified" }\n\n' + ask
    )
    text = case().replace(ask, with_act, 1)
    found = problems(tree(tmp_path, ("one", text)))
    assert any("`act.expect` needs a live case with `setup.binding`" in p for p in found)


def type_live_case(args: str) -> str:
    """The live case plus a failing type act carrying `args` (empty for none)."""
    extra = f"{args}, " if args else ""
    return LIVE_CASE + (
        '[[steps]]\nact = { snapshot = "first", node = "toggle", verb = "type", '
        f'{extra}expect_issue = "expired" }}\n'
    )


def test_a_type_act_takes_whitespace_only_text(tmp_path):
    assert problems(live_tree(tmp_path, type_live_case('text = " "'))) == []


def test_a_paste_act_needs_its_text(tmp_path):
    text = LIVE_CASE + (
        '[[steps]]\nact = { snapshot = "first", node = "toggle", verb = "paste", '
        'expect_issue = "expired" }\n'
    )
    found = problems(live_tree(tmp_path, text))
    assert any("verb `paste` needs a non-empty `text`" in p for p in found)


def test_a_key_act_needs_an_allowlisted_key(tmp_path):
    for name, extra in (("missing", ""), ("chord", 'key = "ctrl+a", ')):
        text = LIVE_CASE + (
            '[[steps]]\nact = { snapshot = "first", node = "toggle", verb = "key", '
            f'{extra}expect_issue = "expired" }}\n'
        )
        found = problems(live_tree(tmp_path / name, text))
        assert any("verb `key` needs one of" in p for p in found), found


def test_a_key_act_takes_only_its_key(tmp_path):
    text = LIVE_CASE + (
        '[[steps]]\nact = { snapshot = "first", node = "toggle", verb = "key", '
        'key = "tab", text = "x", expect_issue = "expired" }\n'
    )
    found = problems(live_tree(tmp_path, text))
    assert any("verb `key` takes only `key`" in p for p in found), found


def test_a_key_on_another_verb_is_rejected(tmp_path):
    text = LIVE_CASE.replace(
        'verb = "toggle", expect_issue = "expired"',
        'verb = "toggle", key = "tab", expect_issue = "expired"',
    )
    found = problems(live_tree(tmp_path, text))
    assert any("`act.key` belongs to the `key` verb" in p for p in found), found


def test_a_type_act_needs_a_non_empty_text(tmp_path):
    missing = type_live_case("")
    empty = type_live_case('text = ""')
    for name, text in (("missing", missing), ("empty", empty)):
        found = problems(live_tree(tmp_path / name, text))
        assert any("verb `type` needs a non-empty `text`" in p for p in found)


def test_a_non_utf8_snapshot_fixture_is_reported_not_crashed(tmp_path):
    root = live_tree(tmp_path)
    controls = root / "demo" / "fixtures" / "controls.toml"
    controls.write_bytes('[[control]]\nalias = "toggle"'.encode("utf-16"))
    found = problems(root)
    assert any("`setup.snapshot` fixture" in p and "does not parse" in p for p in found)


def test_an_act_takes_exactly_one_expected_outcome(tmp_path):
    text = LIVE_CASE.replace(
        'expect_issue = "expired"', 'expect_issue = "expired", expect = "verified"'
    )
    found = problems(live_tree(tmp_path, text))
    assert any("exactly one of `expect` or `expect_issue`" in p for p in found)


def test_fixture_action_and_state_codes_are_checked(tmp_path):
    root = live_tree(tmp_path)
    controls = root / "demo" / "fixtures" / "controls.toml"
    controls.write_text(
        CONTROLS.replace('actions = ["toggle"]', 'actions = ["press"]'), encoding="utf-8"
    )
    assert any("names an unknown action" in p for p in problems(root))
    controls.write_text(CONTROLS.replace('toggled = "off"', 'toggled = "yes"'), encoding="utf-8")
    assert any("unknown `toggled` code" in p for p in problems(root))


def test_policy_shape_is_checked(tmp_path):
    root = live_tree(tmp_path)
    policy = root / "demo" / "fixtures" / "policy.json"
    policy.write_text('{"stopped": "yes"}', encoding="utf-8")
    assert any("`stopped` must be true or false" in p for p in problems(root))
    policy.write_text('{"grants": "all"}', encoding="utf-8")
    assert any("`grants` must be a list" in p for p in problems(root))
    policy.write_text('{"budget": {"per_session": -1}}', encoding="utf-8")
    assert any("`budget.per_session` must be a non-negative integer" in p for p in problems(root))
    policy.write_text('{"grants": [{"app": "x", "mode": ["inline"]}]}', encoding="utf-8")
    assert any("`mode` must be one of" in p for p in problems(root))


def test_a_non_scalar_state_code_is_reported_not_crashed(tmp_path):
    root = live_tree(tmp_path)
    controls = root / "demo" / "fixtures" / "controls.toml"
    controls.write_text(
        CONTROLS.replace('toggled = "off"', 'toggled = ["off"]'), encoding="utf-8"
    )
    assert any("unknown `toggled` code" in p for p in problems(root))
