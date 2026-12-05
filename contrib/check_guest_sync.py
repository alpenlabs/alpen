#!/usr/bin/env python3
"""Enforce synchronization between the root workspace and provers/sp1/guest-checkpoint.

Checks:
1. Root `sp1-build`, `sp1-sdk`, and `sp1-verifier` declare a single SP1 version
   matching root `Cargo.lock`.
2. `provers/sp1/guest-checkpoint/Cargo.toml` `[patch.crates-io]` `-sp1-<ver>`
   tags and `sp1-*` packages in `provers/sp1/guest-checkpoint/Cargo.lock` match
   that SP1 version.
3. Git dependencies in `provers/sp1/guest-checkpoint/Cargo.toml` that share a
   repository with root `[workspace.dependencies]` use the same pin (`tag`/`rev`).
4. Shared git packages present in both root `Cargo.lock` and
   `provers/sp1/guest-checkpoint/Cargo.lock` resolve to the same revision.
"""

from __future__ import annotations

import argparse
import re
import sys
import tomllib
from pathlib import Path

SP1_WORKSPACE_CRATES = ("sp1-build", "sp1-sdk", "sp1-verifier")
SP1_PATCH_TAG_RE = re.compile(r"-sp1-([0-9]+\.[0-9]+\.[0-9]+)")


def extract_version(spec: object) -> str | None:
    if isinstance(spec, str):
        return spec
    if isinstance(spec, dict):
        ver = spec.get("version")
        return ver if isinstance(ver, str) else None
    return None


def git_packages_by_key(lock_data: dict) -> dict[tuple[str, str], set[str]]:
    out: dict[tuple[str, str], set[str]] = {}
    for pkg in lock_data.get("package", []):
        source = pkg.get("source", "")
        if not source.startswith("git+"):
            continue
        repo = source[4:].split("?")[0].split("#")[0].rstrip("/")
        out.setdefault((pkg["name"], repo), set()).add(source)
    return out


def normalize_repo(url: str) -> str:
    return url.rstrip("/")


def check_guest_sync(root: Path) -> list[str]:
    violations: list[str] = []

    root_toml_path = root / "Cargo.toml"
    root_lock_path = root / "Cargo.lock"
    guest_dir = root / "provers" / "sp1" / "guest-checkpoint"
    guest_toml_path = guest_dir / "Cargo.toml"
    guest_lock_path = guest_dir / "Cargo.lock"

    root_toml = tomllib.loads(root_toml_path.read_text(encoding="utf-8"))
    root_lock = tomllib.loads(root_lock_path.read_text(encoding="utf-8"))
    guest_toml = tomllib.loads(guest_toml_path.read_text(encoding="utf-8"))
    guest_lock = tomllib.loads(guest_lock_path.read_text(encoding="utf-8"))

    ws_deps = root_toml.get("workspace", {}).get("dependencies", {})

    # 1. Check root SP1 crate versions agree with each other and with root Cargo.lock.
    declared_sp1: dict[str, str] = {}
    for crate in SP1_WORKSPACE_CRATES:
        ver = extract_version(ws_deps.get(crate))
        if ver is None:
            violations.append(
                f"Cargo.toml: missing version for `{crate}` in [workspace.dependencies]"
            )
        else:
            declared_sp1[crate] = ver

    sp1_version: str | None = None
    unique_versions = set(declared_sp1.values())
    if len(unique_versions) == 1:
        sp1_version = next(iter(unique_versions))
    elif len(unique_versions) > 1:
        summary = ", ".join(f"{k}={v}" for k, v in sorted(declared_sp1.items()))
        violations.append(
            f"Cargo.toml: mismatched SP1 workspace dependency versions ({summary}); "
            "align sp1-build, sp1-sdk, and sp1-verifier to the same version"
        )

    if sp1_version is not None:
        root_lock_pkgs = root_lock.get("package", [])
        for crate in SP1_WORKSPACE_CRATES:
            locked = {p["version"] for p in root_lock_pkgs if p["name"] == crate}
            if locked != {sp1_version}:
                violations.append(
                    f"Cargo.lock: `{crate}` is locked to {sorted(locked)} instead of {sp1_version}; "
                    "refresh root Cargo.lock"
                )

        # 2a. Check guest [patch.crates-io] -sp1-<ver> tags.
        patches = guest_toml.get("patch", {}).get("crates-io", {})
        for patch_name, spec in patches.items():
            if not isinstance(spec, dict):
                continue
            tag = spec.get("tag")
            if not isinstance(tag, str):
                continue
            if "-sp1-" in tag and not re.search(
                rf"-sp1-{re.escape(sp1_version)}(?=-|$)", tag
            ):
                match = SP1_PATCH_TAG_RE.search(tag)
                found = match.group(1) if match else "unknown"
                violations.append(
                    f"provers/sp1/guest-checkpoint/Cargo.toml: [patch.crates-io].{patch_name} "
                    f"tag `{tag}` targets SP1 {found}, expected {sp1_version}; "
                    f"update the patch tag to `-sp1-{sp1_version}` and regenerate "
                    "provers/sp1/guest-checkpoint/Cargo.lock"
                )

        # 2b. Check locked sp1-* crates in guest Cargo.lock.
        for pkg in guest_lock.get("package", []):
            name = pkg["name"]
            if name.startswith("sp1-") and pkg["version"] != sp1_version:
                violations.append(
                    f"provers/sp1/guest-checkpoint/Cargo.lock: `{name}` is locked to "
                    f"{pkg['version']}, expected {sp1_version}; regenerate "
                    "provers/sp1/guest-checkpoint/Cargo.lock with "
                    "`cargo update --manifest-path provers/sp1/guest-checkpoint/Cargo.toml`"
                )

    # 3. Check shared git dependency pins between root Cargo.toml and guest Cargo.toml.
    root_git_pins: dict[str, set[tuple[str | None, str | None, str | None]]] = {}
    for spec in ws_deps.values():
        if isinstance(spec, dict) and "git" in spec:
            repo = normalize_repo(spec["git"])
            pin = (spec.get("tag"), spec.get("rev"), spec.get("branch"))
            root_git_pins.setdefault(repo, set()).add(pin)

    for dep_name, spec in guest_toml.get("dependencies", {}).items():
        if not isinstance(spec, dict) or "git" not in spec:
            continue
        repo = normalize_repo(spec["git"])
        if repo not in root_git_pins:
            continue
        guest_pin = (spec.get("tag"), spec.get("rev"), spec.get("branch"))
        if guest_pin not in root_git_pins[repo]:
            violations.append(
                f"provers/sp1/guest-checkpoint/Cargo.toml: dependency `{dep_name}` pins "
                f"{repo} to {guest_pin}, which does not match root Cargo.toml "
                f"{sorted(root_git_pins[repo])}; align the pin and regenerate "
                "provers/sp1/guest-checkpoint/Cargo.lock"
            )

    # 4. Check shared git packages across root Cargo.lock and guest Cargo.lock.
    root_git_pkgs = git_packages_by_key(root_lock)
    guest_git_pkgs = git_packages_by_key(guest_lock)
    for key in sorted(set(root_git_pkgs) & set(guest_git_pkgs)):
        root_sources = root_git_pkgs[key]
        guest_sources = guest_git_pkgs[key]
        if root_sources != guest_sources:
            pkg_name, repo = key
            violations.append(
                f"provers/sp1/guest-checkpoint/Cargo.lock: `{pkg_name}` ({repo}) resolved to "
                f"{sorted(guest_sources)} while root Cargo.lock resolved to {sorted(root_sources)}; "
                "regenerate provers/sp1/guest-checkpoint/Cargo.lock with "
                "`cargo update --manifest-path provers/sp1/guest-checkpoint/Cargo.toml`"
            )

    return violations


def main() -> int:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument(
        "--root",
        type=Path,
        default=Path(__file__).resolve().parent.parent,
        help="Repository root directory (defaults to repo containing this script).",
    )
    args = parser.parse_args()

    violations = check_guest_sync(args.root.resolve())
    if violations:
        print(
            f"Found {len(violations)} SP1 guest synchronization violation(s):",
            file=sys.stderr,
        )
        for violation in violations:
            print(f"  - {violation}", file=sys.stderr)
        return 1

    print("SP1 guest manifest and lockfile are synchronized with the root workspace.")
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
