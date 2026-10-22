"""Layer check (scripts/ci_layers.py)."""

from __future__ import annotations

from pathlib import Path

import pytest

from scripts.ci_layers import ROOT, check, load_manifests, main


def manifest(name: str, **tables: dict) -> dict:
    return {"package": {"name": name}, **tables}


def ws(*manifests: dict) -> dict[str, dict]:
    return {m["package"]["name"]: m for m in manifests}


def dep(*names: str) -> dict:
    return {n: {"workspace": True} for n in names}


def test_the_repo_passes() -> None:
    assert check(load_manifests(ROOT / "crates")) == []


@pytest.mark.parametrize(
    ("crate", "on"),
    [
        ("tweakie-app", "tweakie-runtime"),
        ("tweakie-runtime", "tweakie-hunter"),
        ("tweakie-hunter", "tweakie-tools"),
        ("tweakie-tools", "tweakie-driver"),
        ("tweakie-driver", "tweakie-contracts"),
        ("tweakie-app", "tweakie-common"),
    ],
)
def test_downward_edges_pass(crate: str, on: str) -> None:
    assert check(ws(manifest(crate, dependencies=dep(on)), manifest(on))) == []


@pytest.mark.parametrize(
    ("crate", "on", "word"),
    [
        ("tweakie-hunter", "tweakie-tweaker", "beside"),
        ("tweakie-hunter", "tweakie-agent-bridge", "beside"),
        ("tweakie-tools", "tweakie-runtime", "above"),
        ("tweakie-common", "tweakie-contracts", "beside"),
        ("tweakie-driver", "tweakie-driver-macos", "beside"),
        ("tweakie-store", "tweakie-guard", "beside"),
    ],
)
def test_sideways_and_upward_edges_fail(crate: str, on: str, word: str) -> None:
    errors = check(ws(manifest(crate, dependencies=dep(on)), manifest(on)))
    assert len(errors) == 1
    assert f"{crate} (L" in errors[0] and f"a crate {word} it" in errors[0]


@pytest.mark.parametrize(
    ("crate", "on"),
    [
        ("tweakie-contracts", "tweakie-common"),
        ("tweakie-driver-macos", "tweakie-driver"),
        ("tweakie-driver-windows", "tweakie-driver"),
        ("tweakie-tool-youtube", "tweakie-tools"),
    ],
)
def test_allowed_same_layer_edges(crate: str, on: str) -> None:
    assert check(ws(manifest(crate, dependencies=dep(on)), manifest(on))) == []


def test_hunter_never_depends_on_engines() -> None:
    errors = check(
        ws(
            manifest("tweakie-hunter", dependencies=dep("tweakie-engines")),
            manifest("tweakie-engines"),
        )
    )
    assert errors == ["tweakie-hunter must not depend on tweakie-engines (forbidden pair)"]


@pytest.mark.parametrize("table", ["dev-dependencies", "build-dependencies"])
def test_every_dependency_kind_counts(table: str) -> None:
    errors = check(
        ws(manifest("tweakie-tools", **{table: dep("tweakie-hunter")}), manifest("tweakie-hunter"))
    )
    assert len(errors) == 1 and f"[{table}]" in errors[0]


def test_target_specific_dependencies_count() -> None:
    m = manifest(
        "tweakie-driver",
        target={"cfg(windows)": {"dependencies": dep("tweakie-tools")}},
    )
    errors = check(ws(m, manifest("tweakie-tools")))
    assert len(errors) == 1 and "[target.'cfg(windows)'.dependencies]" in errors[0]


def test_renamed_dependency_is_resolved() -> None:
    m = manifest("tweakie-tools", dependencies={"hunt": {"package": "tweakie-hunter"}})
    assert len(check(ws(m, manifest("tweakie-hunter")))) == 1


def test_external_crates_are_ignored() -> None:
    m = manifest("tweakie-common", dependencies={"serde": "1", "tokio": {"version": "1"}})
    assert check(ws(m)) == []


def test_a_crate_without_a_layer_fails() -> None:
    errors = check(ws(manifest("tweakie-misc")))
    assert errors == ["tweakie-misc has no layer: add it to LAYERS in scripts/ci_layers.py"]


def test_main_reads_manifests_from_disk(tmp_path: Path, capsys: pytest.CaptureFixture) -> None:
    for name, body in {
        "tweakie-common": "",
        "tweakie-runtime": "[dependencies]\ntweakie-common.workspace = true\n",
        "tweakie-store": '[dev-dependencies]\ntweakie-runtime = { path = "../tweakie-runtime" }\n',
    }.items():
        (tmp_path / name).mkdir()
        (tmp_path / name / "Cargo.toml").write_text(f'[package]\nname = "{name}"\n{body}')
    assert main(["--crates", str(tmp_path)]) == 1
    assert "tweakie-store (L1) depends on tweakie-runtime (L4)" in capsys.readouterr().err

    (tmp_path / "tweakie-store" / "Cargo.toml").write_text('[package]\nname = "tweakie-store"\n')
    assert main(["--crates", str(tmp_path)]) == 0
