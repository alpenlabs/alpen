#!/usr/bin/env python3
"""Enforce lint-suppression hygiene across Rust crates, binaries, and benches.

Checks:
1. No Rust source file suppresses `clippy::allow_attributes` (bypassing the
   workspace `#[expect(..., reason = "...")]` policy) outside an explicit
   allowlist of generated-code and macro-wrapper files.
2. Every file in that allowlist still suppresses `clippy::allow_attributes`
   (keeps the allowlist from growing stale).
3. No Rust source file suppresses `rustdoc::private_doc_tests` (fix or remove
   private doctests instead of silencing rustdoc).
"""

from __future__ import annotations

import argparse
import re
import sys
from pathlib import Path

SCAN_ROOTS = ("crates", "bin", "benches")

# Files that wrap generated code (`include!(concat!(env!("OUT_DIR"), ...))`)
# or expand macro-generated items where `#[expect]` cannot fire uniformly across
# all expansions.
ALLOW_ATTRIBUTES_ALLOWLIST = frozenset(
    {
        "crates/acct-types/src/lib.rs",
        "crates/db/store-sled/src/macros.rs",
        "crates/ol/chain-types-v1/src/lib.rs",
        "crates/ol/state-types/src/lib.rs",
        "crates/ol/state-types-v1/src/lib.rs",
        "crates/ol/tx-types-v1/src/lib.rs",
        "crates/snark-acct-types/src/lib.rs",
    }
)

ALLOW_ATTRIBUTES_RE = re.compile(r"\bclippy::allow_attributes\b")
PRIVATE_DOC_TESTS_RE = re.compile(r"\brustdoc::private_doc_tests\b")


def strip_line_comment(line: str) -> str:
    idx = line.find("//")
    return line if idx == -1 else line[:idx]


def check_lint_suppressions(root: Path) -> list[str]:
    violations: list[str] = []
    seen_allowlisted: set[str] = set()

    for scan_dir_name in SCAN_ROOTS:
        scan_dir = root / scan_dir_name
        if not scan_dir.is_dir():
            continue
        for rs_file in sorted(scan_dir.rglob("*.rs")):
            rel = rs_file.relative_to(root).as_posix()
            text = rs_file.read_text(encoding="utf-8")
            for lineno, raw_line in enumerate(text.splitlines(), start=1):
                code = strip_line_comment(raw_line)
                if ALLOW_ATTRIBUTES_RE.search(code):
                    if rel in ALLOW_ATTRIBUTES_ALLOWLIST:
                        seen_allowlisted.add(rel)
                    else:
                        violations.append(
                            f"{rel}:{lineno}: suppresses `clippy::allow_attributes`; "
                            "fix the underlying lint or use `#[expect(..., reason = \"...\")]` instead"
                        )
                if PRIVATE_DOC_TESTS_RE.search(code):
                    violations.append(
                        f"{rel}:{lineno}: suppresses `rustdoc::private_doc_tests`; "
                        "remove or fix the private doctest instead of suppressing rustdoc"
                    )

    for stale in sorted(ALLOW_ATTRIBUTES_ALLOWLIST - seen_allowlisted):
        if (root / stale).exists():
            violations.append(
                f"{stale}: listed in ALLOW_ATTRIBUTES_ALLOWLIST in contrib/check_lint_suppressions.py "
                "but no longer suppresses `clippy::allow_attributes`; remove it from the allowlist"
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

    violations = check_lint_suppressions(args.root.resolve())
    if violations:
        print(
            f"Found {len(violations)} lint suppression violation(s):",
            file=sys.stderr,
        )
        for violation in violations:
            print(f"  - {violation}", file=sys.stderr)
        return 1

    print("All Rust lint suppressions conform to workspace policy.")
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
