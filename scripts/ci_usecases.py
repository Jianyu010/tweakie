#!/usr/bin/env python3
"""Offline check of the use-case tree under `usecases/` (docs/specs/2026-10-23-use-cases.md §8).

No model calls, no network, standard library only. It checks:

1. every `scenario.toml` and `case.toml` parses and has exactly the known keys, with valid values;
2. IDs are slugs equal to their directory names, unique, and UC aliases are unique;
3. every fixture a case names exists;
4. every non-retired scenario has a runnable case at or below its `floor` tier;
5. the nightly budget: twice the summed minutes of runnable nightly cases stays under the cap;
6. an eval family's `fixtures/<id>/scenario.json` manifests parse and match the fields
   `usecase eval` requires, and every path they name stays inside the fixture directory and
   exists (#407);
7. the index in `usecases/README.md` is current (`--write` regenerates it).

Run: `python3 scripts/ci_usecases.py [--write]`. Part of `make check`.
"""

from __future__ import annotations

import argparse
import json
import math
import re
import sys
import tomllib
from dataclasses import dataclass, field
from pathlib import Path

ROOT = Path(__file__).resolve().parent.parent
TREE = ROOT / "usecases"

SLUG = re.compile(r"^[a-z0-9]+(-[a-z0-9]+)*$")
UC = re.compile(r"^UC-\d{3}$")
# A case.toml is automated: manual checklists come later as case.md (spec §14), so "manual" is
# neither a case tier nor a floor until then.
TIERS = ["nightly", "weekly", "biweekly"]
CASE_STATUS = {"documented", "probation", "active", "quarantined", "retired"}
SCENARIO_STATUS = {"active", "retired"}
FAMILIES = {
    "read-screen",
    "recent-activity",
    "compiled-context",
    "context-quality",
    "ask-modes",
    "cua-act",
    "proactive",
}
# Families whose directory holds `usecase eval` fixtures instead of runner cases: the family
# `scenario.toml` is still the header (title/goal/owner/status), but the cases table is replaced
# by a table of `fixtures/<scenario>/scenario.json` manifests (#407).
EVAL_FAMILIES = {"context-quality"}
PLATFORMS = {"macos", "windows"}
BACKENDS = {"any", "claude-code", "anthropic-api", "openai-compatible"}
DIFFERS_BY = {"wording", "state", "route"}
STEPS = {
    "open",
    "front",
    "wait",
    "act",
    "batch",
    "confirm",
    "look",
    "ask",
    "snapshot",
    "snapshot_background",
    "read",
    "windows",
}
# The outcomes a live act step's receipt may be held to (#520).
ACT_OUTCOMES = {
    "verified",
    "dispatched",
    "unverified",
    "needs-authorization",
    "needs-confirmation",
    "renewed",
    "in-view",
    "opened",
}
# The outcomes a `confirm` step's receipt may be held to. A batch also takes `stopped:<n>`, the
# number of steps a stop left unrun.
CONFIRM_OUTCOMES = {"verified", "dispatched", "unverified"}
STOPPED_CONFIRM = re.compile(r"^stopped:[1-9][0-9]*$")
# The outcomes a `batch` step's summary may be held to before any click.
BATCH_OUTCOMES = {"needs-confirmation", "needs-authorization"}
# The verbs a batch may carry: the same semantic set `NodeVerb::batchable` allows.
BATCH_VERBS = {
    "invoke",
    "set-value",
    "toggle",
    "select",
    "expand",
    "collapse",
    "open-menu",
    "scroll",
    "scroll-to",
}
# The verbs a background act may carry: the same set `contracts::NodeVerb::background_allowed`
# allows (ADR-0012). The input, key and open-menu verbs stay inline.
BACKGROUND_VERBS = {
    "invoke",
    "set-value",
    "toggle",
    "select",
    "expand",
    "collapse",
    "scroll",
    "scroll-to",
}
# The keys `desktop.act` may send (driver::NodeKey). `key` is the same closed set.
ACT_KEYS = {
    "enter",
    "escape",
    "tab",
    "backspace",
    "up",
    "down",
    "left",
    "right",
}
# The keys and codes `FixtureControl` accepts (src/usecase/src/tree.rs).
FIXTURE_KEYS = {
    "alias",
    "role",
    "name",
    "index",
    "actions",
    "toggled",
    "selected",
    "expanded",
    "optional",
}
FIXTURE_ACTIONS = {"invoke", "value", "toggle", "select", "expand", "collapse", "scroll", "text"}
FIXTURE_STATES = {
    "toggled": {"on", "off", "indeterminate"},
    "selected": {"selected", "unselected"},
    "expanded": {"expanded", "collapsed", "partially-expanded", "leaf"},
}
# The modes a grant may name (contracts::ActMode).
POLICY_MODES = {"inline", "background"}
# What a `look` step must end in: a structured verdict (either decision), a spoken bubble, or
# silence. Only `verdict` is deterministic against a real model.
LOOK_EXPECT = {"verdict", "spoken", "silent"}
# The wire names of `contracts::IssueKind` (kebab-case), for an `act` step's expected refusal.
ISSUE_KINDS = {
    "unsupported",
    "permission-denied",
    "failed",
    "over-budget",
    "cancelled",
    "downgraded",
    "expired",
    "ambiguous",
}
EXPECT = {
    "front_app",
    "timeline_in_order",
    "earlier_screens_at_least",
    "last_earlier_screen",
    "capture_issues",
    "screenshot",
    "history_clean",
}
# Twice the summed nightly minutes (one attempt plus its retry) must fit in this many minutes.
NIGHTLY_MINUTE_BUDGET = 45
# The most one attempt may take (MAX_BUDGET_MINUTES in src/usecase/src/tree.rs).
MAX_BUDGET_MINUTES = 60

# Nested values, typed as the runner's structs (src/usecase/src/tree.rs) read them:
# "str", "bool", "count" (a non-negative integer) or "strs" (a list of strings).
NESTED: dict[str, dict[str, str]] = {
    "expect": {
        "front_app": "str",
        "timeline_in_order": "strs",
        "earlier_screens_at_least": "count",
        "last_earlier_screen": "strs",
        "capture_issues": "str",
        "screenshot": "bool",
        "history_clean": "bool",
    },
    "judge": {"required_facts": "strs", "forbidden_claims": "strs"},
    "setup": {"recent_activity": "bool"},
}

SCENARIO_KEYS = {
    "id": True,
    "title": True,
    "goal": True,
    "family": True,
    "feature_issue": False,
    "owner": True,
    "status": True,
    "retired_reason": False,
    "floor": True,
    "floor_reason": False,
}
CASE_KEYS = {
    "id": True,
    "uc": False,
    "title": True,
    "tier": True,
    "status": True,
    "retired_reason": False,
    "quarantine": False,
    "differs_by": True,
    "platforms": True,
    "backends": True,
    "repeats": False,
    "budget_minutes": True,
    "notes": False,
    "fixtures": False,
    "setup": True,
    "steps": False,
    "expect": False,
    "judge": False,
}

INDEX_START = "<!-- usecase-index:start (generated by scripts/ci_usecases.py --write) -->"
INDEX_END = "<!-- usecase-index:end -->"


@dataclass
class Case:
    scenario: str
    path: Path
    data: dict

    @property
    def id(self) -> str:
        return str(self.data.get("id", ""))

    @property
    def runnable(self) -> bool:
        status = self.data.get("status")
        return isinstance(status, str) and status in {"probation", "active", "quarantined"}


@dataclass
class EvalFixture:
    path: Path
    data: dict


@dataclass
class Scenario:
    path: Path
    data: dict
    cases: list[Case] = field(default_factory=list)
    evals: list[EvalFixture] = field(default_factory=list)


def load(tree: Path) -> tuple[list[Scenario], list[str]]:
    """Every scenario directory (one holding `scenario.toml`) and its cases, plus parse errors."""
    problems: list[str] = []
    scenarios: list[Scenario] = []
    for scen_file in sorted(tree.glob("*/scenario.toml")):
        try:
            data = tomllib.loads(scen_file.read_text())
        except tomllib.TOMLDecodeError as e:
            problems.append(f"{rel(scen_file)}: does not parse: {e}")
            continue
        scenario = Scenario(scen_file.parent, data)
        for case_file in sorted(scen_file.parent.glob("cases/*/case.toml")):
            try:
                case_data = tomllib.loads(case_file.read_text())
            except tomllib.TOMLDecodeError as e:
                problems.append(f"{rel(case_file)}: does not parse: {e}")
                continue
            scenario.cases.append(Case(scenario.path.name, case_file.parent, case_data))
        if is_eval_family(data):
            for fixture_file in sorted(
                scen_file.parent.glob("fixtures/*/scenario.json")
            ):
                if not fixture_file.resolve().is_relative_to(fixture_file.parent.resolve()):
                    problems.append(
                        f"{rel(fixture_file)}: must stay inside the fixture directory"
                    )
                    continue
                try:
                    fixture_data = json.loads(fixture_file.read_text(encoding="utf-8"))
                except (OSError, ValueError) as e:
                    # JSONDecodeError and UnicodeDecodeError are both ValueErrors.
                    problems.append(f"{rel(fixture_file)}: does not parse: {e}")
                    continue
                scenario.evals.append(EvalFixture(fixture_file.parent, fixture_data))
        scenarios.append(scenario)
    return scenarios, problems


def is_eval_family(data: dict) -> bool:
    """Whether a scenario header names an eval family. A non-string `family` is reported by
    `check_scenario`; it must never reach a set membership test, which would raise."""
    family = data.get("family")
    return isinstance(family, str) and family in EVAL_FAMILIES


def rel(path: Path) -> str:
    try:
        return str(path.relative_to(ROOT))
    except ValueError:
        return str(path)


def one_line(text: str) -> str:
    """A table cell: no newlines, no cell separators."""
    return " ".join(text.split()).replace("|", "\\|")


def keys(where: str, data: dict, spec: dict[str, bool]) -> list[str]:
    out = [f"{where}: unknown key `{k}`" for k in data if k not in spec]
    out += [f"{where}: missing `{k}`" for k, required in spec.items() if required and k not in data]
    return out


def check_scenario(s: Scenario) -> list[str]:
    where = rel(s.path / "scenario.toml")
    d = s.data
    out = keys(where, d, SCENARIO_KEYS)
    wrong = [
        f"{where}: `{k}` must be a string"
        for k in (
            "id", "title", "goal", "family", "owner", "status", "floor", "retired_reason", "floor_reason"
        )
        if k in d and not isinstance(d[k], str)
    ]
    issue = d.get("feature_issue")
    if issue is not None and (not isinstance(issue, int) or isinstance(issue, bool) or issue < 1):
        wrong.append(f"{where}: `feature_issue` must be an issue number")
    if wrong:
        return out + wrong
    if d.get("id") != s.path.name or not SLUG.match(str(d.get("id", ""))):
        out.append(f"{where}: `id` must be a slug equal to the directory name `{s.path.name}`")
    if d.get("family") not in FAMILIES:
        out.append(f"{where}: `family` must be one of {sorted(FAMILIES)}")
    if d.get("status") not in SCENARIO_STATUS:
        out.append(f"{where}: `status` must be one of {sorted(SCENARIO_STATUS)}")
    if d.get("status") == "retired" and not d.get("retired_reason"):
        out.append(f"{where}: a retired scenario needs `retired_reason`")
    if d.get("floor") not in TIERS:
        out.append(f"{where}: `floor` must be one of {TIERS}")
    elif d.get("floor") != "nightly" and not d.get("floor_reason"):
        out.append(f"{where}: a floor other than nightly needs `floor_reason`")
    return out


# The TOML shape each case key must have; a wrong shape is reported, never a traceback.
CASE_SHAPES: dict[str, tuple[type, ...]] = {
    "id": (str,),
    "uc": (str,),
    "title": (str,),
    "tier": (str,),
    "status": (str,),
    "retired_reason": (str,),
    "quarantine": (dict,),
    "differs_by": (str,),
    "platforms": (list,),
    "backends": (list,),
    "repeats": (int,),
    "budget_minutes": (int, float),
    "notes": (str,),
    "fixtures": (list,),
    "setup": (dict,),
    "steps": (list,),
    "expect": (dict,),
    "judge": (dict,),
}


def shapes(where: str, d: dict) -> list[str]:
    out = []
    for key, kinds in CASE_SHAPES.items():
        if key in d and (not isinstance(d[key], kinds) or isinstance(d[key], bool)):
            names = " or ".join({dict: "a table", list: "a list"}.get(k, k.__name__) for k in kinds)
            out.append(f"{where}: `{key}` must be {names}")
    for table, fields in NESTED.items():
        values = d.get(table)
        if not isinstance(values, dict):
            continue
        for name, kind in fields.items():
            if name in values and not nested_ok(values[name], kind):
                out.append(f"{where}: `{table}.{name}` must be {NESTED_WORDS[kind]}")
    steps = d.get("steps")
    if isinstance(steps, list) and not all(isinstance(s, dict) for s in steps):
        out.append(f"{where}: every `[[steps]]` entry must be a table")
    for name in ("platforms", "backends", "fixtures"):
        values = d.get(name)
        if isinstance(values, list) and not all(isinstance(v, str) for v in values):
            out.append(f"{where}: `{name}` must list strings")
    return out


NESTED_WORDS = {
    "str": "a string",
    "bool": "true or false",
    "count": "a whole number, 0 or more",
    "strs": "a list of strings",
}


def nested_ok(value: object, kind: str) -> bool:
    if kind == "str":
        return isinstance(value, str)
    if kind == "bool":
        return isinstance(value, bool)
    if kind == "count":
        return isinstance(value, int) and not isinstance(value, bool) and value >= 0
    return isinstance(value, list) and all(isinstance(v, str) for v in value)


def check_case(c: Case) -> list[str]:
    where = rel(c.path / "case.toml")
    d = c.data
    wrong = shapes(where, d)
    if wrong:
        return keys(where, d, CASE_KEYS) + wrong
    out = keys(where, d, CASE_KEYS)
    if d.get("id") != c.path.name or not SLUG.match(c.id):
        out.append(f"{where}: `id` must be a slug equal to the directory name `{c.path.name}`")
    if "uc" in d and not UC.match(str(d["uc"])):
        out.append(f"{where}: `uc` must look like UC-001")
    if d.get("tier") not in TIERS:
        out.append(f"{where}: `tier` must be one of {TIERS}")
    status = d.get("status")
    if status not in CASE_STATUS:
        out.append(f"{where}: `status` must be one of {sorted(CASE_STATUS)}")
    if status == "retired" and not d.get("retired_reason"):
        out.append(f"{where}: a retired case needs `retired_reason`")
    if status == "quarantined":
        q = d.get("quarantine") or {}
        if not all(q.get(k) for k in ("owner", "since", "until", "reason")):
            out.append(f"{where}: a quarantined case needs quarantine.owner/since/until/reason")
    if status == "documented" and not d.get("notes"):
        out.append(f"{where}: a documented case needs `notes` saying what blocks automation")
    if d.get("expect", {}).get("capture_issues", "none") != "none":
        out.append(f"{where}: `expect.capture_issues` takes only \"none\"")
    if d.get("differs_by") not in DIFFERS_BY:
        out.append(f"{where}: `differs_by` must be one of {sorted(DIFFERS_BY)}")
    for name, allowed in (("platforms", PLATFORMS), ("backends", BACKENDS)):
        values = d.get(name)
        if not isinstance(values, list) or not values or any(v not in allowed for v in values):
            out.append(f"{where}: `{name}` must be a non-empty list from {sorted(allowed)}")
    repeats = d.get("repeats", 3)
    if not isinstance(repeats, int) or repeats < 1:
        out.append(f"{where}: `repeats` must be a positive integer")
    minutes = d.get("budget_minutes")
    if (
        not isinstance(minutes, (int, float))
        or not math.isfinite(minutes)
        or not 0 < minutes <= MAX_BUDGET_MINUTES
    ):
        out.append(f"{where}: `budget_minutes` must be in (0, {MAX_BUDGET_MINUTES}]")
    setup = d.get("setup", {})
    setup_keys = {"recent_activity", "allow", "policy", "binding", "snapshot"}
    if not isinstance(setup, dict) or set(setup) - setup_keys:
        out.append(f"{where}: `setup` takes only {sorted(setup_keys)}")
    if isinstance(setup, dict):
        if "allow" in setup and not nested_ok(setup["allow"], "strs"):
            out.append(f"{where}: `setup.allow` must be a list of stable app id strings")
        for key in ("policy", "binding", "snapshot"):
            value = setup.get(key)
            if value is not None and (not isinstance(value, str) or not value.strip()):
                out.append(f"{where}: `setup.{key}` must be a non-blank string")
        for key in ("policy", "snapshot"):
            value = setup.get(key)
            if isinstance(value, str) and value.strip() and not (c.path / value).is_file():
                out.append(f"{where}: `setup.{key}` fixture `{value}` does not exist")
        if c.runnable:
            allow = setup.get("allow")
            if (
                not isinstance(allow, list)
                or not allow
                or not all(isinstance(v, str) and v.strip() for v in allow)
            ):
                out.append(f"{where}: a runnable case needs non-blank `setup.allow` stable app ids")
            out += check_live_inputs(where, c, setup)
    for f in d.get("fixtures", []):
        if not (c.path / f).is_file():
            out.append(f"{where}: fixture `{f}` does not exist")
    out += check_steps(where, c)
    expect = d.get("expect", {})
    out += [f"{where}: unknown expectation `expect.{k}`" for k in expect if k not in EXPECT]
    steps = d.get("steps", [])
    has_look = any("look" in step for step in steps)
    has_ask = any("ask" in step for step in steps)
    checks = any(
        isinstance(step, dict)
        and any(
            k in step
            for k in (
                "snapshot",
                "snapshot_background",
                "read",
                "windows",
                "act",
                "batch",
                "confirm",
            )
        )
        for step in steps
    )
    if c.runnable and not expect and not d.get("judge") and not has_look and not checks:
        out.append(f"{where}: a runnable case needs `expect`, `judge` or a `look` step")
    if has_look and (expect or d.get("judge") is not None):
        # The look path never evaluates these, so accepting them would hide an unchecked claim.
        out.append(f"{where}: a `look` case takes no `[expect]` or `[judge]`; its `look` step decides")
    if checks and not has_look and not has_ask and (expect or d.get("judge") is not None):
        # A checks case decides itself; a declared expectation would never be evaluated.
        out.append(f"{where}: a checks case takes no `[expect]` or `[judge]`; its steps decide")
    judge = d.get("judge")
    if judge is not None:
        out += keys(f"{where} [judge]", judge, {"required_facts": True, "forbidden_claims": False, "min_score": True})
        score = judge.get("min_score")
        if (
            isinstance(score, bool)
            or not isinstance(score, (int, float))
            or not math.isfinite(score)
            or not 0 < score <= 1
        ):
            out.append(f"{where}: `judge.min_score` must be in (0, 1]")
    return out


def check_steps(where: str, c: Case) -> list[str]:
    steps = c.data.get("steps", [])
    if not c.runnable:
        return []
    out: list[str] = []
    if not steps:
        return [f"{where}: a runnable case needs `steps`"]
    for i, step in enumerate(steps, 1):
        if len(step) != 1 or next(iter(step)) not in STEPS:
            out.append(f"{where}: step {i} must be exactly one of {sorted(STEPS)}")
            continue
        kind, value = next(iter(step.items()))
        if kind == "open":
            if (
                not isinstance(value, dict)
                or set(value) != {"app", "file"}
                or not all(isinstance(v, str) for v in value.values())
            ):
                out.append(f"{where}: step {i} `open` needs exactly `app` and `file`")
            elif not (c.path / value["file"]).is_file():
                out.append(f"{where}: step {i} fixture `{value['file']}` does not exist")
        elif kind == "front" and not isinstance(value, str):
            out.append(f"{where}: step {i} `front` takes an app name")
        elif kind == "wait" and (
            isinstance(value, bool)
            or not isinstance(value, (int, float))
            or not math.isfinite(value)
            or not 0 < value <= 30
        ):
            out.append(f"{where}: step {i} `wait` takes seconds in (0, 30]")
        elif kind == "act":
            allowed = {
                "snapshot",
                "node",
                "verb",
                "mode",
                "value",
                "text",
                "key",
                "direction",
                "name",
                "role",
                "expect_issue",
                "expect_contains",
                "expect",
            }
            if (
                not isinstance(value, dict)
                or set(value) - allowed
                or not all(
                    isinstance(value.get(k), str) and value.get(k).strip()
                    for k in ("node", "verb")
                )
                or any(
                    not isinstance(value[k], str)
                    for k in (
                        "snapshot",
                        "mode",
                        "value",
                        "text",
                        "key",
                        "direction",
                        "name",
                        "role",
                        "expect_issue",
                        "expect_contains",
                        "expect",
                    )
                    if k in value
                )
                or ("expect" not in value and "expect_issue" not in value)
                or ("expect" in value and "expect_issue" in value)
                or ("expect_contains" in value and "expect_issue" not in value)
                or (
                    "value" in value
                    and ("direction" in value or "name" in value)
                )
            ):
                out.append(
                    f"{where}: step {i} `act` needs `node` and `verb`, an optional `snapshot`, "
                    f"`value` or the scroll arguments, and `expect_contains`, and exactly one of "
                    f"`expect` or `expect_issue`"
                )
            else:
                if "expect_issue" in value and value["expect_issue"] not in ISSUE_KINDS:
                    out.append(
                        f"{where}: step {i} `expect_issue` must be one of {sorted(ISSUE_KINDS)}"
                    )
                if "mode" in value and value["mode"] not in {"inline", "background"}:
                    out.append(
                        f"{where}: step {i} `act.mode` must be `inline` or `background`"
                    )
                if value.get("mode") == "background" and value["verb"] not in BACKGROUND_VERBS:
                    out.append(
                        f"{where}: step {i} `act` with verb `{value['verb']}` runs only inline"
                    )
                if "expect" in value and value["expect"] not in ACT_OUTCOMES:
                    out.append(
                        f"{where}: step {i} `act.expect` must be one of {sorted(ACT_OUTCOMES)}"
                    )
                if "direction" in value and value["direction"] not in {
                    "up",
                    "down",
                    "left",
                    "right",
                }:
                    out.append(
                        f"{where}: step {i} `act.direction` must be up, down, left or right"
                    )
                # The direction belongs to the scrolling verbs: one without it cannot run, and
                # no other verb reads it, so both are case-author mistakes the load can catch.
                scrolls = value["verb"] in {"scroll", "scroll-to"}
                if scrolls and "direction" not in value:
                    out.append(
                        f"{where}: step {i} `act` with verb `{value['verb']}` needs a `direction`"
                    )
                elif not scrolls and "direction" in value:
                    out.append(
                        f"{where}: step {i} `act.direction` belongs to the `scroll` and "
                        f"`scroll-to` verbs"
                    )
                # `scroll-to` names its target; `name`/`role` are read by no other verb.
                if value["verb"] == "scroll-to" and not value.get("name", "").strip():
                    out.append(
                        f"{where}: step {i} `act` with verb `scroll-to` needs a non-blank `name`"
                    )
                elif value["verb"] != "scroll-to" and (
                    "name" in value or "role" in value
                ):
                    out.append(
                        f"{where}: step {i} `act.name` and `act.role` belong to the "
                        f"`scroll-to` verb"
                    )
                if "role" in value and not value["role"].strip():
                    out.append(f"{where}: step {i} `act.role` must not be blank")
                # The input verbs carry their string in `text`; no other verb reads it. Like the
                # loader, only an empty string is refused: spaces are text a field may take.
                if value["verb"] in ("type", "paste"):
                    verb = value["verb"]
                    text = value.get("text")
                    if not isinstance(text, str) or text == "":
                        out.append(
                            f"{where}: step {i} `act` with verb `{verb}` needs a non-empty `text`"
                        )
                    if any(k in value for k in ("value", "direction", "name", "role")):
                        out.append(
                            f"{where}: step {i} `act` with verb `{verb}` takes only `text`"
                        )
                elif "text" in value:
                    out.append(
                        f"{where}: step {i} `act.text` belongs to the `type` and `paste` verbs"
                    )
                # `key` is the same closed set the driver maps; a chord or unknown name can
                # never run, so the load refuses it rather than letting a case fail live.
                if value["verb"] == "key":
                    if value.get("key") not in ACT_KEYS:
                        out.append(
                            f"{where}: step {i} `act` with verb `key` needs one of "
                            f"{sorted(ACT_KEYS)}"
                        )
                    if any(
                        k in value
                        for k in ("value", "text", "direction", "name", "role")
                    ):
                        out.append(
                            f"{where}: step {i} `act` with verb `key` takes only `key`"
                        )
                elif "key" in value:
                    out.append(
                        f"{where}: step {i} `act.key` belongs to the `key` verb"
                    )
        elif kind == "batch":
            allowed = {"snapshot", "steps", "expect_issue", "expect_contains", "expect"}
            if (
                not isinstance(value, dict)
                or set(value) - allowed
                or not isinstance(value.get("steps"), list)
                or not 2 <= len(value["steps"]) <= 5
                or (
                    "snapshot" in value
                    and not (isinstance(value["snapshot"], str) and value["snapshot"].strip())
                )
                or any(
                    not isinstance(value[k], str)
                    for k in ("expect_issue", "expect_contains", "expect")
                    if k in value
                )
                or ("expect" not in value and "expect_issue" not in value)
                or ("expect" in value and "expect_issue" in value)
                or ("expect_contains" in value and "expect_issue" not in value)
            ):
                out.append(
                    f"{where}: step {i} `batch` needs 2 to 5 `steps`, each with `node` and "
                    f"`verb`, an optional `snapshot`, and exactly one of `expect` or "
                    f"`expect_issue`"
                )
            else:
                if "expect_issue" in value and value["expect_issue"] not in ISSUE_KINDS:
                    out.append(
                        f"{where}: step {i} `batch.expect_issue` must be one of "
                        f"{sorted(ISSUE_KINDS)}"
                    )
                if "expect" in value and value["expect"] not in BATCH_OUTCOMES:
                    out.append(
                        f"{where}: step {i} `batch.expect` must be one of "
                        f"{sorted(BATCH_OUTCOMES)}"
                    )
                entries = value["steps"]
                for j, entry in enumerate(entries, 1):
                    entry_allowed = {"node", "verb", "value", "direction", "name", "role"}
                    if (
                        not isinstance(entry, dict)
                        or set(entry) - entry_allowed
                        or not all(
                            isinstance(entry.get(k), str) and entry.get(k).strip()
                            for k in ("node", "verb")
                        )
                        or any(
                            not isinstance(entry[k], str)
                            for k in ("value", "direction", "name", "role")
                            if k in entry
                        )
                    ):
                        out.append(
                            f"{where}: step {i} batch entry {j} needs `node` and `verb`, and "
                            f"only the scroll arguments beside them"
                        )
                        continue
                    # Guard accepts only the semantic verbs in a batch, and a step that changes
                    # the tree must be last: the load catches both before a live attempt.
                    if entry["verb"] not in BATCH_VERBS:
                        out.append(
                            f"{where}: step {i} batch entry {j} `verb` must be one of "
                            f"{sorted(BATCH_VERBS)}"
                        )
                    scrolls = entry["verb"] in {"scroll", "scroll-to"}
                    if (
                        "direction" in entry
                        and entry["direction"] not in {"up", "down", "left", "right"}
                    ):
                        out.append(
                            f"{where}: step {i} batch entry {j} `direction` must be up, down, "
                            f"left or right"
                        )
                    if scrolls and "direction" not in entry:
                        out.append(
                            f"{where}: step {i} batch entry {j} with verb "
                            f"`{entry['verb']}` needs a `direction`"
                        )
                    elif not scrolls and "direction" in entry:
                        out.append(
                            f"{where}: step {i} batch entry {j} `direction` belongs to the "
                            f"`scroll` and `scroll-to` verbs"
                        )
                    if entry["verb"] == "scroll-to" and not entry.get("name", "").strip():
                        out.append(
                            f"{where}: step {i} batch entry {j} with verb `scroll-to` needs a "
                            f"non-blank `name`"
                        )
                    elif entry["verb"] != "scroll-to" and (
                        "name" in entry or "role" in entry
                    ):
                        out.append(
                            f"{where}: step {i} batch entry {j} `name` and `role` belong to the "
                            f"`scroll-to` verb"
                        )
                    if "role" in entry and not entry["role"].strip():
                        out.append(
                            f"{where}: step {i} batch entry {j} `role` must not be blank"
                        )
                    if entry["verb"] == "set-value" and "value" not in entry:
                        out.append(
                            f"{where}: step {i} batch entry {j} with verb `set-value` needs a "
                            f"`value`"
                        )
                    elif entry["verb"] != "set-value" and "value" in entry:
                        out.append(
                            f"{where}: step {i} batch entry {j} `value` belongs to the "
                            f"`set-value` verb"
                        )
                    if entry["verb"] in {"scroll", "scroll-to", "open-menu"} and j != len(
                        entries
                    ):
                        out.append(
                            f"{where}: step {i} batch entry {j} must be last: a scroll, "
                            f"scroll-to or open-menu changes the tree later references name"
                        )
        elif kind == "confirm" and (
            not isinstance(value, str)
            or (value not in CONFIRM_OUTCOMES and not STOPPED_CONFIRM.match(value))
        ):
            out.append(
                f"{where}: step {i} `confirm` must be one of {sorted(CONFIRM_OUTCOMES)} or "
                f"`stopped:<n>`"
            )
        elif kind in {"snapshot", "snapshot_background"} and (
            not isinstance(value, str) or not value.strip()
        ):
            out.append(f"{where}: step {i} `{kind}` takes a label")
        elif kind == "read":
            if (
                not isinstance(value, dict)
                or set(value) - {"snapshot", "node", "expect", "background"}
                or not all(
                    isinstance(value.get(k), str) and value.get(k).strip()
                    for k in ("snapshot", "node", "expect")
                )
                or not isinstance(value.get("background", False), bool)
            ):
                out.append(
                    f"{where}: step {i} `read` needs `snapshot`, `node` and `expect` strings "
                    f"and an optional boolean `background`"
                )
            elif value["expect"] != "recovered" and value["expect"] not in ISSUE_KINDS:
                out.append(
                    f"{where}: step {i} `read.expect` must be `recovered` or an issue kind"
                )
        elif kind == "windows":
            if (
                not isinstance(value, dict)
                or set(value) - {"expect", "expect_contains"}
                or not isinstance(value.get("expect"), str)
                or value.get("expect") not in ISSUE_KINDS | {"listed"}
                or (
                    "expect_contains" in value
                    and not isinstance(value["expect_contains"], str)
                )
                or (
                    "expect_contains" in value and value.get("expect") == "listed"
                )
            ):
                out.append(
                    f"{where}: step {i} `windows` needs `expect` `listed` or an issue kind, and "
                    f"takes `expect_contains` only with an issue expectation"
                )
        elif kind == "look":
            if (
                not isinstance(value, dict)
                or set(value) - {"expect", "line_contains"}
                # Check the type first: a table or array in `expect` is unhashable, and the
                # membership test would raise instead of reporting the mistake.
                or not isinstance(value.get("expect"), str)
                or value.get("expect") not in LOOK_EXPECT
                or (
                    "line_contains" in value
                    and (
                        not isinstance(value["line_contains"], list)
                        or any(
                            not isinstance(s, str) or not s.strip()
                            for s in value["line_contains"]
                        )
                    )
                )
            ):
                out.append(
                    f"{where}: step {i} `look` needs `expect` in {sorted(LOOK_EXPECT)} and an "
                    f"optional `line_contains` list of non-blank strings"
                )
            if (
                isinstance(value, dict)
                and isinstance(value.get("line_contains"), list)
                and value["line_contains"]
                and value.get("expect") != "spoken"
            ):
                # Wording is only checkable when the case demands a line.
                out.append(
                    f'{where}: step {i} `look.line_contains` needs `look.expect = "spoken"`'
                )
        elif kind == "ask" and (not isinstance(value, str) or not value.strip()):
            out.append(f"{where}: step {i} `ask` takes the question")
    asks = [i for i, s in enumerate(steps) if "ask" in s]
    looks = [i for i, s in enumerate(steps) if "look" in s]
    checks = [
        i
        for i, s in enumerate(steps)
        if any(
            k in s
            for k in (
                "snapshot",
                "snapshot_background",
                "read",
                "windows",
                "act",
                "batch",
                "confirm",
            )
        )
    ]
    if looks:
        if asks:
            out.append(f"{where}: a case takes either `ask` or `look`, never both")
        elif looks != [len(steps) - 1]:
            out.append(f"{where}: a runnable case has exactly one `look`, as its last step")
        elif not c.data.get("setup", {}).get("recent_activity"):
            out.append(f"{where}: a `look` case needs `setup.recent_activity = true`")
    elif not asks:
        # A case of deterministic checks decides itself; without one, an answer is required.
        if not checks:
            out.append(f"{where}: a runnable case has exactly one `ask`, as its last step")
    elif asks != [len(steps) - 1]:
        out.append(f"{where}: a runnable case has exactly one `ask`, as its last step")
    return out


def budget_problems(where: str, name: str, budget: object) -> list[str]:
    """The field types `contracts::ActionBudget` deserializes."""
    if not isinstance(budget, dict):
        return [f"{where}: `setup.policy` fixture `{name}` `budget` must be an object"]
    out: list[str] = []
    for key in ("per_session", "per_hour"):
        value = budget.get(key)
        if value is not None and (
            not isinstance(value, int) or isinstance(value, bool) or value < 0
        ):
            out.append(
                f"{where}: `setup.policy` fixture `{name}` `budget.{key}` must be a "
                f"non-negative integer"
            )
    return out


def check_policy_shape(where: str, name: str, data: dict) -> list[str]:
    """The field types `contracts::ActionPolicy` deserializes; unknown keys are allowed."""
    out: list[str] = []
    grants = data.get("grants", [])
    if not isinstance(grants, list):
        out.append(f"{where}: `setup.policy` fixture `{name}` `grants` must be a list")
    else:
        for i, grant in enumerate(grants, 1):
            if not isinstance(grant, dict) or not isinstance(grant.get("app"), str):
                out.append(
                    f"{where}: `setup.policy` fixture `{name}` grant {i} needs an `app` string"
                )
                continue
            verbs = grant.get("verbs", [])
            if not isinstance(verbs, list) or not all(isinstance(v, str) for v in verbs):
                out.append(
                    f"{where}: `setup.policy` fixture `{name}` grant {i} `verbs` must be a "
                    f"list of strings"
                )
            if "mode" in grant and (
                not isinstance(grant["mode"], str) or grant["mode"] not in POLICY_MODES
            ):
                out.append(
                    f"{where}: `setup.policy` fixture `{name}` grant {i} `mode` must be one "
                    f"of {sorted(POLICY_MODES)}"
                )
            if "budget" in grant:
                out += budget_problems(where, name, grant["budget"])
    out += budget_problems(where, name, data.get("budget", {}))
    irreversible = data.get("irreversible", [])
    if not isinstance(irreversible, list) or not all(isinstance(v, str) for v in irreversible):
        out.append(
            f"{where}: `setup.policy` fixture `{name}` `irreversible` must be a list of strings"
        )
    if "stopped" in data and not isinstance(data["stopped"], bool):
        out.append(f"{where}: `setup.policy` fixture `{name}` `stopped` must be true or false")
    limit = data.get("max_actions_per_run")
    if limit is not None and (
        not isinstance(limit, int) or isinstance(limit, bool) or not 0 <= limit <= 5
    ):
        out.append(
            f"{where}: `setup.policy` fixture `{name}` `max_actions_per_run` must be an "
            f"integer in 0..=5"
        )
    return out


def check_live_inputs(where: str, c: Case, setup: dict) -> list[str]:
    """A live step needs the binding and snapshot fixtures, and both fixtures must parse."""
    out: list[str] = []
    steps = c.data.get("steps", [])
    # The run routes every act of a binding case through the live ladder, so the binding itself
    # marks a case as live, exactly as the loader does.
    binding = isinstance(setup.get("binding"), str) and bool(setup["binding"].strip())
    live = binding or any(
        isinstance(step, dict)
        and (
            "snapshot" in step
            or "snapshot_background" in step
            or "read" in step
            or "windows" in step
            or "batch" in step
            or "confirm" in step
            or ("act" in step and isinstance(step["act"], dict) and "snapshot" not in step["act"])
        )
        for step in steps
    )
    if live:
        if not binding:
            out.append(f"{where}: a live step needs `setup.binding`, the stable app it acts in")
        if not isinstance(setup.get("snapshot"), str) or not setup["snapshot"].strip():
            out.append(f"{where}: a live step needs `setup.snapshot`, its control fixture")
    if binding:
        # In a live case `act.snapshot` and `read.snapshot` name a label an earlier `snapshot`
        # step recorded.
        labels: set[str] = set()
        acted = False
        for i, step in enumerate(steps, 1):
            if not isinstance(step, dict):
                continue
            if set(step) == {"snapshot"} and isinstance(step["snapshot"], str):
                labels.add(step["snapshot"])
            if set(step) == {"snapshot_background"} and isinstance(
                step["snapshot_background"], str
            ):
                labels.add(step["snapshot_background"])
            # A confirmation answers the action the nearest earlier act left waiting, and only
            # an act held to needs-confirmation can leave one, like the loader. Steps between
            # that act and the confirm (a wait, a snapshot) do not clear it; only an act does.
            if "confirm" in step and not acted:
                out.append(
                    f"{where}: step {i} `confirm` needs an earlier `act` or `batch` with "
                    f"`expect = \"needs-confirmation\"`"
                )
            act = step.get("act")
            if isinstance(act, dict):
                acted = act.get("expect") == "needs-confirmation"
            batch = step.get("batch")
            if isinstance(batch, dict):
                acted = batch.get("expect") == "needs-confirmation"
                if isinstance(batch.get("snapshot"), str):
                    if batch["snapshot"] not in labels:
                        out.append(
                            f"{where}: step {i} `batch.snapshot` `{batch['snapshot']}` is not "
                            f"an earlier `snapshot` label"
                        )
                elif not labels:
                    out.append(
                        f"{where}: step {i} a batch without `snapshot` needs an earlier "
                        f"`snapshot` step"
                    )
            if isinstance(act, dict) and isinstance(act.get("snapshot"), str):
                if act["snapshot"] not in labels:
                    out.append(
                        f"{where}: step {i} `act.snapshot` `{act['snapshot']}` is not an "
                        f"earlier `snapshot` label"
                    )
            if isinstance(act, dict) and "snapshot" not in act and not labels:
                out.append(
                    f"{where}: step {i} an act without `snapshot` needs an earlier `snapshot` step"
                )
            read = step.get("read")
            if isinstance(read, dict) and isinstance(read.get("snapshot"), str):
                if read["snapshot"] not in labels:
                    out.append(
                        f"{where}: step {i} `read.snapshot` `{read['snapshot']}` is not an "
                        f"earlier `snapshot` label"
                    )
    else:
        # An expected outcome belongs to a live case; without a binding every act is the
        # literal refusal path.
        for i, step in enumerate(steps, 1):
            act = step.get("act") if isinstance(step, dict) else None
            if isinstance(act, dict) and "expect" in act:
                out.append(
                    f"{where}: step {i} `act.expect` needs a live case with `setup.binding`"
                )
            if isinstance(act, dict) and act.get("mode") == "background":
                out.append(
                    f"{where}: step {i} a background act needs a live case with `setup.binding`"
                )
            batch = step.get("batch") if isinstance(step, dict) else None
            if isinstance(batch, dict) and "expect" in batch:
                out.append(
                    f"{where}: step {i} `batch.expect` needs a live case with `setup.binding`"
                )
    policy = setup.get("policy")
    if isinstance(policy, str) and policy.strip():
        try:
            data = json.loads((c.path / policy).read_text())
        except (OSError, ValueError) as error:
            out.append(f"{where}: `setup.policy` fixture `{policy}` does not parse: {error}")
        else:
            if not isinstance(data, dict):
                out.append(f"{where}: `setup.policy` fixture `{policy}` must be a JSON object")
            else:
                out += check_policy_shape(where, policy, data)
    snapshot = setup.get("snapshot")
    if isinstance(snapshot, str) and snapshot.strip():
        try:
            # UTF-16 or another non-UTF-8 encoding is a fixture error, not a gate crash.
            data = tomllib.loads((c.path / snapshot).read_text(encoding="utf-8"))
        except (OSError, UnicodeError, tomllib.TOMLDecodeError) as error:
            out.append(f"{where}: `setup.snapshot` fixture `{snapshot}` does not parse: {error}")
        else:
            controls = data.get("control", [])
            aliases: set[str] = set()
            for control in controls if isinstance(controls, list) else []:
                index = control.get("index") if isinstance(control, dict) else None
                if (
                    not isinstance(control, dict)
                    or set(control) - FIXTURE_KEYS
                    or not all(
                        isinstance(control.get(k), str) and control[k].strip()
                        for k in ("alias", "role")
                    )
                    or (
                        "name" in control
                        and (not isinstance(control["name"], str) or not control["name"].strip())
                    )
                    or (
                        not (isinstance(control.get("name"), str) and control["name"].strip())
                        and not (
                            isinstance(index, int) and not isinstance(index, bool) and index >= 0
                        )
                    )
                ):
                    out.append(
                        f"{where}: `setup.snapshot` fixture `{snapshot}` needs alias, role, a "
                        f"non-blank name or an index, and known keys"
                    )
                    break
                actions = control.get("actions", [])
                if not isinstance(actions, list) or not all(
                    isinstance(action, str) and action in FIXTURE_ACTIONS
                    for action in actions
                ):
                    out.append(
                        f"{where}: `setup.snapshot` fixture `{snapshot}` control "
                        f"`{control['alias']}` names an unknown action"
                    )
                    break
                state = next(
                    (
                        key
                        for key, codes in FIXTURE_STATES.items()
                        if key in control
                        and (
                            not isinstance(control[key], str) or control[key] not in codes
                        )
                    ),
                    None,
                )
                if state is not None:
                    out.append(
                        f"{where}: `setup.snapshot` fixture `{snapshot}` control "
                        f"`{control['alias']}` has an unknown `{state}` code"
                    )
                    break
                if "optional" in control and not isinstance(control["optional"], bool):
                    out.append(
                        f"{where}: `setup.snapshot` fixture `{snapshot}` control "
                        f"`{control['alias']}` has a non-boolean `optional`"
                    )
                    break
                if control["alias"] in aliases:
                    out.append(
                        f"{where}: `setup.snapshot` fixture `{snapshot}` repeats alias "
                        f"`{control['alias']}`"
                    )
                aliases.add(control["alias"])
    return out


def check_tree(scenarios: list[Scenario]) -> list[str]:
    out: list[str] = []
    seen_uc: dict[str, str] = {}
    nightly_minutes = 0.0
    for s in scenarios:
        out += check_scenario(s)
        if is_eval_family(s.data):
            out += check_eval_fixtures(s)
        ids = [c.id for c in s.cases]
        out += [f"{rel(s.path)}: case id `{i}` is used twice" for i in sorted({i for i in ids if ids.count(i) > 1})]
        for c in s.cases:
            out += check_case(c)
            uc = c.data.get("uc")
            if isinstance(uc, str) and uc:
                if uc in seen_uc:
                    out.append(f"{rel(c.path)}: {uc} is already {seen_uc[uc]}")
                seen_uc[uc] = f"{s.path.name}/{c.id}"
            if c.runnable and c.data.get("tier") == "nightly":
                minutes = c.data.get("budget_minutes")
                if isinstance(minutes, (int, float)) and math.isfinite(minutes):
                    nightly_minutes += minutes
        out += check_floor(s)
    if 2 * nightly_minutes > NIGHTLY_MINUTE_BUDGET:
        out.append(
            f"usecases: the nightly needs {2 * nightly_minutes:g} min (twice the summed nightly "
            f"budget_minutes), over the {NIGHTLY_MINUTE_BUDGET} min budget: move a case to weekly"
        )
    return out


def check_floor(s: Scenario) -> list[str]:
    if is_eval_family(s.data):
        # An eval family has no runner cases; its `fixtures/` tree is validated instead, and the
        # floor only names the cadence its eval run belongs to.
        return []
    if s.data.get("status") == "retired" or s.data.get("floor") not in TIERS:
        return []
    floor = TIERS.index(s.data["floor"])
    for c in s.cases:
        tier = c.data.get("tier")
        if tier in TIERS and c.runnable and TIERS.index(tier) <= floor:
            return []
    return [
        f"{rel(s.path)}: no runnable case at or below the `{s.data['floor']}` floor "
        "(a documented case does not count)"
    ]


def check_eval_fixtures(s: Scenario) -> list[str]:
    """The eval family's `fixtures/<id>/scenario.json` manifests, as `usecase eval` reads them."""
    where = rel(s.path)
    out: list[str] = []
    if not s.evals:
        out.append(f"{where}: an eval family needs at least one `fixtures/<id>/scenario.json`")
    seen: dict[str, str] = {}
    for fixture in s.evals:
        fwhere = rel(fixture.path / "scenario.json")
        d = fixture.data
        if not isinstance(d, dict):
            out.append(f"{fwhere}: must be a JSON object")
            continue
        ident = d.get("id")
        if not isinstance(ident, str) or not ident:
            out.append(f"{fwhere}: `id` must be a non-empty string")
        else:
            if ident in seen:
                out.append(f"{fwhere}: id `{ident}` is already {seen[ident]}")
            seen[ident] = fwhere
            if ident != fixture.path.name or not SLUG.match(ident):
                out.append(
                    f"{fwhere}: `id` must be a slug equal to the directory name "
                    f"`{fixture.path.name}`"
                )
        for key in ("title", "source", "app", "question"):
            value = d.get(key)
            if not isinstance(value, str) or not value.strip():
                out.append(f"{fwhere}: `{key}` must be a non-empty string")
        raw = d.get("raw")
        if not isinstance(raw, dict):
            out.append(f"{fwhere}: `raw` must be a table")
        else:
            out += check_fixture_raw(fwhere, fixture.path, raw)
        out += check_fixture_compiled(fwhere, "compiled", d.get("compiled"))
        out += check_fixture_judge(fwhere, "judge", d.get("judge"))
        history = d.get("history")
        if history is not None:
            if not isinstance(history, dict):
                out.append(f"{fwhere}: `history` must be a table")
            else:
                activity = history.get("recent_activity")
                if activity is not None and not isinstance(activity, str):
                    out.append(f"{fwhere}: `history.recent_activity` must be a string")
                frames = history.get("earlier_frames", [])
                if not isinstance(frames, list):
                    out.append(f"{fwhere}: `history.earlier_frames` must be a list")
                else:
                    for i, frame in enumerate(frames, 1):
                        out += check_history_frame(fwhere, fixture.path, i, frame)
        follow = d.get("follow_up")
        if follow is not None:
            if not isinstance(follow, dict):
                out.append(f"{fwhere}: `follow_up` must be a table")
            else:
                question = follow.get("question")
                if not isinstance(question, str) or not question.strip():
                    out.append(f"{fwhere}: `follow_up.question` must be a non-empty string")
                out += check_fixture_judge(fwhere, "follow_up.judge", follow.get("judge"))
                follow_compiled = follow.get("compiled")
                if follow_compiled is not None:
                    out += check_fixture_compiled(
                        fwhere, "follow_up.compiled", follow_compiled
                    )
                follow_raw = follow.get("raw")
                if follow_raw is not None:
                    if not isinstance(follow_raw, dict):
                        out.append(f"{fwhere}: `follow_up.raw` must be a table")
                    else:
                        out += check_fixture_raw(
                            f"{fwhere} follow_up", fixture.path, follow_raw
                        )
    return out


# The wire names of `contracts::Tier` (kebab-case).
FIXTURE_TIERS = {"text", "ui-tree", "ocr", "crop", "screenshot"}


def check_fixture_raw(where: str, fixture_dir: Path, raw: dict) -> list[str]:
    out = [
        f"{where}: `raw.{key}` must be a string"
        for key in ("app", "title")
        if not isinstance(raw.get(key), str)
    ]
    for key in ("url", "document"):
        if raw.get(key) is not None and not isinstance(raw.get(key), str):
            out.append(f"{where}: `raw.{key}` must be a string or null")
    if "screenshot" not in raw:
        out.append(f"{where}: `raw.screenshot` must be a string")
    else:
        out += check_fixture_file(where, fixture_dir, "raw.screenshot", raw["screenshot"])
    return out


def check_fixture_compiled(where: str, label: str, compiled: object) -> list[str]:
    if not isinstance(compiled, list):
        return [f"{where}: `{label}` must be a list (empty for a D-group scenario)"]
    out: list[str] = []
    for i, item in enumerate(compiled, 1):
        if not isinstance(item, dict) or not all(
            isinstance(item.get(k), str) for k in ("tool", "source", "text")
        ):
            out.append(f"{where}: `{label}` item {i} needs string `tool`, `source` and `text`")
            continue
        if "tier" in item:
            # The Rust default applies only when the key is absent; an explicit null is an error.
            tier = item["tier"]
            if not isinstance(tier, str) or tier not in FIXTURE_TIERS:
                out.append(
                    f"{where}: `{label}` item {i} `tier` must be one of {sorted(FIXTURE_TIERS)}"
                )
    return out


def check_fixture_judge(where: str, label: str, judge: object) -> list[str]:
    if not isinstance(judge, dict):
        return [f"{where}: `{label}` must be a table"]
    out: list[str] = []
    facts = judge.get("required_facts")
    if not isinstance(facts, list) or not facts or not all(
        isinstance(v, str) and v.strip() for v in facts
    ):
        out.append(f"{where}: `{label}.required_facts` must be a non-empty list of strings")
    claims = judge.get("forbidden_claims", [])
    if not isinstance(claims, list) or not all(isinstance(v, str) for v in claims):
        out.append(f"{where}: `{label}.forbidden_claims` must be a list of strings")
    return out


def check_history_frame(where: str, fixture_dir: Path, i: int, frame: object) -> list[str]:
    if not isinstance(frame, dict):
        return [f"{where}: history frame {i} must be a table"]
    out: list[str] = []
    if not isinstance(frame.get("label"), str):
        out.append(f"{where}: history frame {i} needs a string `label`")
    for key in ("display", "seconds_before"):
        value = frame.get(key, 0)
        if isinstance(value, bool) or not isinstance(value, int) or value < 0:
            out.append(f"{where}: history frame {i} `{key}` must be a whole number, 0 or more")
    if "screenshot" not in frame:
        out.append(f"{where}: history frame {i} needs a `screenshot`")
    else:
        out += check_fixture_file(
            where, fixture_dir, f"history frame {i} screenshot", frame["screenshot"]
        )
    return out


def check_fixture_file(where: str, fixture_dir: Path, label: str, name: object) -> list[str]:
    """A path as `usecase eval`'s `safe_fixture_path` reads it: a plain name under the fixture
    directory, with no absolute path, drive or `..`, and no symlink out of the directory."""
    if not isinstance(name, str):
        return [f"{where}: `{label}` must be a string"]
    parts = [part for part in re.split(r"[\\/]", name) if part]
    if (
        not name.strip()
        or re.match(r"^[A-Za-z]:", name)
        or name.startswith(("/", "\\"))
        or ".." in parts
    ):
        return [f"{where}: `{label}` `{name}` must stay inside the fixture directory"]
    path = fixture_dir / name
    if not path.is_file():
        return [f"{where}: `{label}` `{name}` does not exist"]
    if not path.resolve().is_relative_to(fixture_dir.resolve()):
        return [f"{where}: `{label}` `{name}` must stay inside the fixture directory"]
    return []


def index(scenarios: list[Scenario]) -> str:
    """The Markdown index of every scenario and case, as it appears in usecases/README.md."""
    lines = [INDEX_START, ""]
    for s in scenarios:
        d = s.data
        lines.append(f"### `{d.get('id')}` · {d.get('title')}")
        lines.append("")
        lines.append(f"{' '.join(str(d.get('goal', '')).split())}")
        lines.append("")
        lines.append(
            f"Family `{d.get('family')}` · floor `{d.get('floor')}` · status `{d.get('status')}`"
            + (f" · guards #{d['feature_issue']}" if d.get("feature_issue") else "")
        )
        lines.append("")
        if is_eval_family(d):
            lines.append("Evaluation fixtures (read by `usecase eval`, not the case runner):")
            lines.append("")
            lines.append("| Scenario | Source · app | Question |")
            lines.append("|---|---|---|")
            for f in s.evals:
                fd = f.data if isinstance(f.data, dict) else {}
                ident = str(fd.get("id", f.path.name))
                link = f"[`{ident}`]({s.path.name}/fixtures/{f.path.name}/scenario.json)"
                labels = " · ".join(
                    one_line(str(fd.get(key, ""))) for key in ("source", "app")
                )
                lines.append(
                    f"| {link} | {labels} | {one_line(str(fd.get('question', '')))} |"
                )
            lines.append("")
            continue
        lines.append("| Case | UC | Title | Tier | Status | Platforms | Judge |")
        lines.append("|---|---|---|---|---|---|---|")
        for c in s.cases:
            cd = c.data
            link = f"[`{c.id}`]({s.path.name}/cases/{c.id}/case.toml)"
            lines.append(
                f"| {link} | {cd.get('uc', '')} | {cd.get('title', '')} | {cd.get('tier', '')} | "
                f"{cd.get('status', '')} | {', '.join(cd.get('platforms', []))} | "
                f"{'yes' if cd.get('judge') else 'no'} |"
            )
        lines.append("")
    lines.append(INDEX_END)
    return "\n".join(lines)


def check_index(readme: Path, scenarios: list[Scenario], write: bool) -> list[str]:
    text = readme.read_text() if readme.is_file() else ""
    if INDEX_START not in text or INDEX_END not in text:
        return [f"{rel(readme)}: missing the index markers"]
    head, rest = text.split(INDEX_START, 1)
    _, tail = rest.split(INDEX_END, 1)
    fresh = head + index(scenarios) + tail
    if fresh == text:
        return []
    if write:
        readme.write_text(fresh)
        return []
    return [f"{rel(readme)}: the index is out of date; run `python3 scripts/ci_usecases.py --write`"]


def main(argv: list[str] | None = None) -> int:
    parser = argparse.ArgumentParser(description=__doc__.splitlines()[0])
    parser.add_argument("--write", action="store_true", help="regenerate the README index")
    parser.add_argument("--tree", type=Path, default=TREE)
    args = parser.parse_args(argv)
    scenarios, problems = load(args.tree)
    problems += check_tree(scenarios)
    problems += check_index(args.tree / "README.md", scenarios, args.write)
    for p in problems:
        print(f"::error::{p}")
    cases = sum(len(s.cases) for s in scenarios)
    if problems:
        print(f"use cases: {len(problems)} problem(s) in {len(scenarios)} scenarios, {cases} cases")
        return 1
    print(f"use cases: {len(scenarios)} scenarios, {cases} cases, all valid")
    return 0


if __name__ == "__main__":
    sys.exit(main())
