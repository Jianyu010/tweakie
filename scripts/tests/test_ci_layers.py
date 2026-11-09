"""Layer check (scripts/ci_layers.py)."""

from __future__ import annotations

from pathlib import Path

import pytest

from scripts.ci_layers import (
    ROOT,
    check,
    check_facades,
    crate_dirs,
    facade_problems,
    load_manifests,
    main,
    needs_facade,
)


def manifest(name: str, **tables: dict) -> dict:
    return {"package": {"name": name}, **tables}


def ws(*manifests: dict) -> dict[str, dict]:
    return {m["package"]["name"]: m for m in manifests}


def dep(*names: str) -> dict:
    return {n: {"workspace": True} for n in names}


def test_the_repo_passes() -> None:
    assert check(load_manifests(ROOT / "crates")) == []
    assert check_facades(ROOT / "crates", crate_dirs(ROOT / "crates")) == []


@pytest.mark.parametrize(
    ("crate", "on"),
    [
        ("ui", "ambient-rt"),
        ("ambient-rt", "probe"),
        ("probe", "protocols"),
        ("protocols", "driver"),
        ("driver", "contracts"),
        ("ui", "common"),
    ],
)
def test_downward_edges_pass(crate: str, on: str) -> None:
    assert check(ws(manifest(crate, dependencies=dep(on)), manifest(on))) == []


@pytest.mark.parametrize(
    ("crate", "on", "word"),
    [
        ("probe", "tweaker", "beside"),
        ("probe", "model-call", "beside"),
        ("protocols", "ambient-rt", "above"),
        ("common", "contracts", "beside"),
        ("driver", "driver-macos", "beside"),
        ("media-manager", "guard", "beside"),
    ],
)
def test_sideways_and_upward_edges_fail(crate: str, on: str, word: str) -> None:
    errors = check(ws(manifest(crate, dependencies=dep(on)), manifest(on)))
    assert len(errors) == 1
    assert f"{crate} (L" in errors[0] and f"a crate {word} it" in errors[0]


@pytest.mark.parametrize(
    ("crate", "on"),
    [
        ("contracts", "common"),
        ("rules", "contracts"),
        ("driver-macos", "driver"),
        ("driver-windows", "driver"),
        ("protocols-youtube", "protocols"),
    ],
)
def test_allowed_same_layer_edges(crate: str, on: str) -> None:
    assert check(ws(manifest(crate, dependencies=dep(on)), manifest(on))) == []


def test_hunter_never_depends_on_engines() -> None:
    errors = check(
        ws(
            manifest("probe", dependencies=dep("engines")),
            manifest("engines"),
        )
    )
    assert errors == ["probe must not depend on engines (forbidden pair)"]


@pytest.mark.parametrize("table", ["dev-dependencies", "build-dependencies"])
def test_every_dependency_kind_counts(table: str) -> None:
    errors = check(
        ws(manifest("protocols", **{table: dep("probe")}), manifest("probe"))
    )
    assert len(errors) == 1 and f"[{table}]" in errors[0]


def test_target_specific_dependencies_count() -> None:
    m = manifest(
        "driver",
        target={"cfg(windows)": {"dependencies": dep("protocols")}},
    )
    errors = check(ws(m, manifest("protocols")))
    assert len(errors) == 1 and "[target.'cfg(windows)'.dependencies]" in errors[0]


def test_renamed_dependency_is_resolved() -> None:
    m = manifest("protocols", dependencies={"hunt": {"package": "probe"}})
    assert len(check(ws(m, manifest("probe")))) == 1


def test_external_crates_are_ignored() -> None:
    m = manifest("common", dependencies={"serde": "1", "tokio": {"version": "1"}})
    assert check(ws(m)) == []


def test_a_crate_without_a_layer_fails() -> None:
    errors = check(ws(manifest("tweakie-misc")))
    assert errors == ["tweakie-misc has no layer: add it to LAYERS in scripts/ci_layers.py"]


@pytest.mark.parametrize(
    ("crate", "needs"),
    [
        ("probe", True),
        ("media-manager", True),
        ("protocols-youtube", True),
        ("ambient-rt", True),
        ("driver", False),
        ("driver-macos", False),
        ("contracts", False),
        ("common", False),
        ("ui", False),
        ("probe-cli", False),
    ],
)
def test_which_crates_are_facades(crate: str, needs: bool) -> None:
    assert needs_facade(crate) is needs


def test_a_facade_lib_passes() -> None:
    lib = "//! Docs.\n\npub mod api;\n\nmod ports;\npub(crate) mod stage;\n"
    assert facade_problems("probe", lib) == []


@pytest.mark.parametrize(
    "item",
    ["pub mod ports;", "pub use ports::Ports;", "pub fn hunt() {}", "pub struct Hunter;"],
)
def test_a_second_public_item_fails(item: str) -> None:
    problems = facade_problems("probe", f"pub mod api;\n{item}\n")
    assert len(problems) == 1 and f"`{item}`" in problems[0]


def test_a_crate_without_api_fails() -> None:
    assert facade_problems("probe", "mod inner;\n") == [
        "probe: src/lib.rs has no `pub mod api;` facade"
    ]


def test_nested_pub_items_are_not_top_level() -> None:
    lib = "pub mod api;\nmod inner {\n    pub fn helper() {}\n}\n"
    assert facade_problems("probe", lib) == []


def test_main_checks_facades_on_disk(tmp_path: Path, capsys: pytest.CaptureFixture) -> None:
    crate = tmp_path / "guard"
    (crate / "src").mkdir(parents=True)
    (crate / "Cargo.toml").write_text('[package]\nname = "guard"\n')
    (crate / "src" / "lib.rs").write_text("pub mod api;\npub mod grants;\n")
    assert main(["--crates", str(tmp_path)]) == 1
    assert "guard: `pub mod grants;`" in capsys.readouterr().err

    (crate / "src" / "lib.rs").write_text("pub mod api;\nmod grants;\n")
    assert main(["--crates", str(tmp_path)]) == 0


def test_main_reads_manifests_from_disk(tmp_path: Path, capsys: pytest.CaptureFixture) -> None:
    for name, body in {
        "common": "",
        "ambient-rt": "[dependencies]\ncommon.workspace = true\n",
        "media-manager": '[dev-dependencies]\nambient-rt = { path = "../ambient-rt" }\n',
    }.items():
        (tmp_path / name / "src").mkdir(parents=True)
        (tmp_path / name / "Cargo.toml").write_text(f'[package]\nname = "{name}"\n{body}')
        (tmp_path / name / "src" / "lib.rs").write_text("pub mod api;\n")
    assert main(["--crates", str(tmp_path)]) == 1
    assert "media-manager (L1) depends on ambient-rt (L4)" in capsys.readouterr().err

    (tmp_path / "media-manager" / "Cargo.toml").write_text('[package]\nname = "media-manager"\n')
    assert main(["--crates", str(tmp_path)]) == 0
