#!/usr/bin/env python3
"""Bump the shared Cargo workspace version without third-party dependencies."""

from pathlib import Path
import re
import sys

ROOT = Path(__file__).resolve().parents[1]
MANIFEST = ROOT / "Cargo.toml"
PARTS = {"patch", "minor", "major"}


def main() -> int:
    part = sys.argv[1] if len(sys.argv) > 1 else "patch"
    if len(sys.argv) > 2 or part not in PARTS:
        print("Usage: python3 scripts/bump-version.py [patch|minor|major]", file=sys.stderr)
        return 2

    lines = MANIFEST.read_text(encoding="utf-8").splitlines(keepends=True)
    try:
        section = lines.index("[workspace.package]\n")
    except ValueError:
        print("Could not find [workspace.package] in Cargo.toml.", file=sys.stderr)
        return 1

    version_line = next(
        (i for i in range(section + 1, len(lines)) if lines[i].startswith("version = ")),
        None,
    )
    if version_line is None:
        print("Could not find workspace package version.", file=sys.stderr)
        return 1

    match = re.fullmatch(r'version = "(\d+)\.(\d+)\.(\d+)"\s*\n?', lines[version_line])
    if not match:
        print("Workspace version must use numeric MAJOR.MINOR.PATCH format.", file=sys.stderr)
        return 1

    major, minor, patch = map(int, match.groups())
    if part == "major":
        major, minor, patch = major + 1, 0, 0
    elif part == "minor":
        minor, patch = minor + 1, 0
    else:
        patch += 1

    old = ".".join(match.groups())
    new = f"{major}.{minor}.{patch}"
    ending = "\n" if lines[version_line].endswith("\n") else ""
    lines[version_line] = f'version = "{new}"{ending}'
    MANIFEST.write_text("".join(lines), encoding="utf-8")
    print(f"Workspace version: {old} -> {new}")
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
