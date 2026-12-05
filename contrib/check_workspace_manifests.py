#!/usr/bin/env python3
"""Enforce Cargo workspace manifest invariants across the repository.

Checks:
1. Every crate under crates/, bin/, provers/, and benches/ (excluding standalone
   workspaces that declare their own [workspace]) is listed in root
   [workspace.members].
2. Every workspace member inherits version.workspace = true, and standalone
   workspaces match [workspace.package].version.
3. Every workspace member inherits [lints] workspace = true.
4. Every dependency in workspace members inherits workspace = true instead of
   declaring its own version or git source.
5. Neither the root workspace nor any workspace member depends on borsh.
"""

import argparse
import sys
import tomllib
from pathlib import Path

CRATE_ROOT_DIRS = ("crates", "bin", "provers", "benches")
DEP_SECTIONS = ("dependencies", "dev-dependencies", "build-dependencies")
BANNED_CRATES = ("borsh", "borsh-derive")


def load_toml(path: Path) -> dict:
    with path.open("rb") as f:
        return tomllib.load(f)


def discover_manifests(repo_root: Path) -> tuple[list[Path], list[Path]]:
    """Return (member_candidates, standalone_workspaces) relative to repo_root."""
    candidates: list[Path] = []
    standalone: list[Path] = []
    for top in CRATE_ROOT_DIRS:
        base = repo_root / top
        if not base.is_dir():
            continue
        for manifest in sorted(base.rglob("Cargo.toml")):
            rel = manifest.relative_to(repo_root)
            if "target" in rel.parts:
                continue
            data = load_toml(manifest)
            if "workspace" in data:
                standalone.append(rel)
            elif "package" in data:
                candidates.append(rel)
    return candidates, standalone


def iter_dep_tables(data: dict):
    """Yield (section_label, dep_name, dep_spec) across normal and target dep tables."""
    for section in DEP_SECTIONS:
        for name, spec in data.get(section, {}).items():
            yield section, name, spec
    for target, target_table in data.get("target", {}).items():
        if not isinstance(target_table, dict):
            continue
        for section in DEP_SECTIONS:
            for name, spec in target_table.get(section, {}).items():
                yield f"target.{target}.{section}", name, spec


def check_repo(repo_root: Path) -> list[str]:
    violations: list[str] = []
    root_manifest = repo_root / "Cargo.toml"
    if not root_manifest.is_file():
        return [f"{root_manifest}: root Cargo.toml not found"]

    root_data = load_toml(root_manifest)
    workspace = root_data.get("workspace", {})
    listed_members = set(workspace.get("members", []))
    ws_version = workspace.get("package", {}).get("version")

    for name in workspace.get("dependencies", {}):
        if name in BANNED_CRATES:
            violations.append(
                f"Cargo.toml: [workspace.dependencies] declares banned crate '{name}'. "
                "Borsh has been removed from the workspace; use SSZ, strata-codec, rkyv, or CBOR."
            )

    candidates, standalone = discover_manifests(repo_root)

    for rel in candidates:
        crate_dir = rel.parent.as_posix()
        if crate_dir not in listed_members:
            violations.append(
                f"{rel}: crate directory '{crate_dir}' is missing from [workspace.members] in "
                f'Cargo.toml. Add "{crate_dir}" to [workspace.members].'
            )

    if ws_version is None:
        violations.append(
            "Cargo.toml: [workspace.package] is missing `version`. "
            "Declare the shared crate version in [workspace.package]."
        )
    else:
        for rel in standalone:
            data = load_toml(repo_root / rel)
            pkg = data.get("package")
            if not isinstance(pkg, dict):
                continue
            pkg_version = pkg.get("version")
            if pkg_version != ws_version:
                violations.append(
                    f"{rel}: standalone package version is {pkg_version!r}, expected "
                    f'{ws_version!r} to match [workspace.package].version in Cargo.toml.'
                )

    for member in sorted(listed_members):
        rel = Path(member) / "Cargo.toml"
        manifest = repo_root / rel
        if not manifest.is_file():
            violations.append(
                f"Cargo.toml: [workspace.members] lists '{member}', but {rel} does not exist."
            )
            continue

        data = load_toml(manifest)
        pkg = data.get("package", {})

        if pkg.get("version") != {"workspace": True}:
            violations.append(
                f"{rel}: [package] version is {pkg.get('version')!r}. "
                "Set `version.workspace = true` to inherit [workspace.package].version."
            )

        lints = data.get("lints")
        if not (isinstance(lints, dict) and lints.get("workspace") is True):
            violations.append(
                f"{rel}: missing workspace lint inheritance. "
                "Add `[lints]\\nworkspace = true` so workspace rustc/clippy lints apply."
            )

        for section, dep_name, dep_spec in iter_dep_tables(data):
            if dep_name in BANNED_CRATES:
                violations.append(
                    f"{rel}: [{section}] declares banned crate '{dep_name}'. "
                    "Borsh has been removed from the workspace; use SSZ, strata-codec, rkyv, or CBOR."
                )
                continue

            inherits_workspace = isinstance(dep_spec, dict) and dep_spec.get("workspace") is True
            if not inherits_workspace:
                violations.append(
                    f"{rel}: [{section}].{dep_name} does not inherit from the workspace "
                    f"({dep_spec!r}). Declare '{dep_name}' in root Cargo.toml "
                    "[workspace.dependencies] and reference it with `workspace = true`."
                )

    return violations


def main() -> int:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument(
        "--root",
        type=Path,
        default=Path(__file__).resolve().parent.parent,
        help="repository root to check (defaults to the repo containing this script)",
    )
    args = parser.parse_args()

    violations = check_repo(args.root.resolve())
    if violations:
        print("Workspace manifest violations found:\n", file=sys.stderr)
        for item in violations:
            print(f"  - {item}", file=sys.stderr)
        print(f"\n{len(violations)} violation(s) found.", file=sys.stderr)
        return 1

    print("All workspace manifests conform to workspace invariants.")
    return 0


if __name__ == "__main__":
    sys.exit(main())
