"""Layer check for the Rust workspace (issue #53; the layout is #50's, spec in
docs/specs/2026-10-22-layered-architecture.md §2 and §6). Standard library only.

Reads every ``crates/*/Cargo.toml`` directly (no cargo, so the Linux runner needs no Rust
toolchain) and fails when a crate depends on another workspace crate that is not below it in
``LAYERS``. Every dependency kind counts: normal, dev, build and per-target. Also fails on a
crate that has no layer, so a new crate must be placed before it can merge.

Run: ``python3 scripts/ci_layers.py`` (``make layers``; part of ``make check``).
"""

from __future__ import annotations

import argparse
import fnmatch
import sys
import tomllib
from dataclasses import dataclass
from pathlib import Path

ROOT = Path(__file__).resolve().parent.parent

# Crate name (or glob) → layer. Dependencies point down only: a crate may depend on a crate in
# a lower layer, never on one beside or above it.
LAYERS: dict[str, int] = {
    # L0 shared
    "tweakie-contracts": 0,
    "tweakie-common": 0,
    # L1 foundation
    "tweakie-driver": 1,
    "tweakie-driver-*": 1,
    "tweakie-guard": 1,
    "tweakie-store": 1,
    # L2 capabilities
    "tweakie-recorder": 2,
    "tweakie-tools": 2,
    "tweakie-tool-*": 2,
    "tweakie-inference": 2,
    "tweakie-engines": 2,
    # L3 components
    "tweakie-hunter": 3,
    "tweakie-agent-bridge": 3,
    "tweakie-tweaker": 3,
    # L4 runtime
    "tweakie-runtime": 4,
    # L5 edges
    "tweakie-app": 5,
    "tweakie-probe": 5,
    "tweakie-mcp-server": 5,
    # Not yet moved (#53): tweakie-core becomes contracts/common/tools, tweakie-agent becomes
    # agent-bridge and store. Placed where their successors sit; removed by the moves.
    "tweakie-core": 2,
    "tweakie-agent": 3,
}

# Same-layer edges the design allows: an implementation over the interface crate it plugs into,
# and boundary types over the utilities they use.
SAME_LAYER: set[tuple[str, str]] = {
    ("tweakie-contracts", "tweakie-common"),
    ("tweakie-driver-*", "tweakie-driver"),
    ("tweakie-tool-*", "tweakie-tools"),
}

# Downward but still forbidden: hunting is read-only by construction (spec §6 rule 6).
FORBIDDEN: set[tuple[str, str]] = {
    ("tweakie-hunter", "tweakie-engines"),
}

DEP_TABLES = ("dependencies", "dev-dependencies", "build-dependencies")


@dataclass(frozen=True)
class Edge:
    crate: str
    dep: str
    table: str  # e.g. "dependencies", "target.'cfg(windows)'.dependencies"


def layer_of(crate: str) -> int | None:
    if crate in LAYERS:
        return LAYERS[crate]
    for pattern, layer in LAYERS.items():
        if fnmatch.fnmatchcase(crate, pattern):
            return layer
    return None


def _matches(pairs: set[tuple[str, str]], crate: str, dep: str) -> bool:
    return any(
        fnmatch.fnmatchcase(crate, a) and fnmatch.fnmatchcase(dep, b) for a, b in pairs
    )


def manifest_edges(manifest: dict, internal: set[str]) -> list[Edge]:
    """The edges from one parsed Cargo.toml to other workspace crates."""
    crate = manifest["package"]["name"]
    tables: list[tuple[str, dict]] = [(t, manifest.get(t, {})) for t in DEP_TABLES]
    for target, body in manifest.get("target", {}).items():
        tables += [(f"target.'{target}'.{t}", body.get(t, {})) for t in DEP_TABLES]
    edges = []
    for table, deps in tables:
        for key, spec in deps.items():
            # `foo = { package = "tweakie-x" }` renames a dependency.
            name = spec.get("package", key) if isinstance(spec, dict) else key
            if name in internal:
                edges.append(Edge(crate, name, table))
    return edges


def check_edge(edge: Edge) -> str | None:
    """Why ``edge`` is not allowed, or None when it is."""
    if _matches(FORBIDDEN, edge.crate, edge.dep):
        return f"{edge.crate} must not depend on {edge.dep} (forbidden pair)"
    src, dst = layer_of(edge.crate), layer_of(edge.dep)
    if src is None or dst is None:
        return None  # reported once per crate by check()
    if dst < src or (dst == src and _matches(SAME_LAYER, edge.crate, edge.dep)):
        return None
    where = "beside" if dst == src else "above"
    return (
        f"{edge.crate} (L{src}) depends on {edge.dep} (L{dst}), a crate {where} it,"
        f" in [{edge.table}]"
    )


def load_manifests(crates_dir: Path) -> dict[str, dict]:
    manifests = {}
    for path in sorted(crates_dir.glob("*/Cargo.toml")):
        with path.open("rb") as f:
            manifest = tomllib.load(f)
        manifests[manifest["package"]["name"]] = manifest
    return manifests


def check(manifests: dict[str, dict]) -> list[str]:
    errors = [
        f"{name} has no layer: add it to LAYERS in scripts/ci_layers.py"
        for name in manifests
        if layer_of(name) is None
    ]
    internal = set(manifests)
    for manifest in manifests.values():
        for edge in manifest_edges(manifest, internal):
            if (why := check_edge(edge)) is not None:
                errors.append(why)
    return errors


def main(argv: list[str] | None = None) -> int:
    parser = argparse.ArgumentParser(description=__doc__.splitlines()[0])
    parser.add_argument("--crates", type=Path, default=ROOT / "crates")
    args = parser.parse_args(argv)
    manifests = load_manifests(args.crates)
    if not manifests:
        print(f"layer check: no crates under {args.crates}", file=sys.stderr)
        return 1
    errors = check(manifests)
    for e in errors:
        print(f"layer check: {e}", file=sys.stderr)
    if errors:
        return 1
    print(f"layer check: {len(manifests)} crates, all dependencies point down")
    return 0


if __name__ == "__main__":
    sys.exit(main())
