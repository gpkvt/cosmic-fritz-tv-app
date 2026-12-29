#!/usr/bin/env python3
"""Bump the shared Cargo workspace version without third-party dependencies."""

from pathlib import Path
import re
import sys

ROOT = Path(__file__).resolve().parents[1]
MANIFEST = ROOT / "Cargo.toml"
PARTS = {"patch": 2, "minor": 1, "major": 0}


def main() -> int:
    part = sys.argv[1] if len(sys.argv) > 1 else "patch"
    if len(sys.argv) > 2 or part not in PARTS:
        print("Usage: python3 scripts/bump-version.py [patch|minor|major]", file=sys.stderr)
        return 2

    content = MANIFEST.read_text(encoding="utf-8")
    match = re.search(
        r"(?ms)(^\[workspace\.package\]\s*\n.*?^version\s*=\s*\")"
        r"(\d+)\.(\d+)\.(\d+)(\"\s*$)",
        content,
    )
    if not match:
        print("Could not find a numeric workspace.package version in Cargo.toml.", file=sys.stderr)
        return 1

    major, minor, patch = map(int, match.group(2, 3, 4))
    if part == "major":
        major, minor, patch = major + 1, 0, 0
    elif part == "minor":
        minor, patch = minor + 1, 0
    else:
        patch += 1

    old = f"{match.group(2)}.{match.group(3)}.{match.group(4)}"
    new = f"{major}.{minor}.{patch}"
    updated = content[:match.start(2)] + new + content[match.end(5):]
    MANIFEST.write_text(updated, encoding="utf-8")
    print(f"Workspace version: {old} -> {new}")
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
