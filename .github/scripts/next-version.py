#!/usr/bin/env python3
"""Choose the release version for a push to main.

The version in Cargo.toml is tagged as-is when it has not been released yet.
When that version already has a tag but the tagged commit is not HEAD, the
patch version is bumped so every main commit gets a new release. A rerun on an
already tagged HEAD reuses the existing version instead of bumping again.

Writes Cargo.toml and Cargo.lock when bumping and prints GitHub Actions job
outputs (`version` and `bumped`) to stdout.
"""

from __future__ import annotations

import re
import subprocess
import sys
from pathlib import Path

ROOT = Path(__file__).resolve().parents[2]
CARGO_TOML = ROOT / "Cargo.toml"
CARGO_LOCK = ROOT / "Cargo.lock"


def git(*args: str) -> subprocess.CompletedProcess[str]:
    return subprocess.run(
        ["git", *args],
        cwd=ROOT,
        text=True,
        capture_output=True,
        check=False,
    )


def read_versions() -> tuple[str, str]:
    toml = CARGO_TOML.read_text(encoding="utf-8")
    match = re.search(r'(?m)^version\s*=\s*"([^"]+)"\s*$', toml)
    if match is None:
        fail("could not find the package version in Cargo.toml")
    version = match.group(1)
    if re.fullmatch(r"\d+\.\d+\.\d+", version) is None:
        fail(f"cannot automatically bump non-simple version {version!r}")

    lock = CARGO_LOCK.read_text(encoding="utf-8")
    pattern = re.compile(
        r'(?m)^(\[\[package\]\]\nname = "rustwrap"\nversion = ")[^"]+("\n)'
    )
    if pattern.search(lock) is None:
        fail("could not find the rustwrap package entry in Cargo.lock")
    if len(pattern.findall(lock)) != 1:
        fail("expected exactly one rustwrap package entry in Cargo.lock")

    return version, toml


def fail(message: str) -> None:
    print(f"error: {message}", file=sys.stderr)
    raise SystemExit(1)


def tag_exists(version: str) -> bool:
    return (
        git("rev-parse", "--verify", "--quiet", f"refs/tags/v{version}").returncode
        == 0
    )


def tag_points_at_head(version: str) -> bool:
    tagged = git("rev-parse", "--verify", f"refs/tags/v{version}^{{commit}}")
    head = git("rev-parse", "HEAD")
    if tagged.returncode != 0 or head.returncode != 0:
        fail(f"could not resolve tag v{version} or HEAD")
    return tagged.stdout.strip() == head.stdout.strip()


def bump_patch(version: str) -> str:
    major, minor, patch = (int(part) for part in version.split("."))
    return f"{major}.{minor}.{patch + 1}"


def main() -> None:
    current, toml = read_versions()

    if not tag_exists(current):
        version = current
        bumped = False
    elif tag_points_at_head(current):
        # A previous run already tagged this commit (e.g. the build failed).
        version = current
        bumped = False
    else:
        version = bump_patch(current)
        bumped = True

    if bumped:
        updated_toml = re.sub(
            r'(?m)^version\s*=\s*"[^"]+"\s*$',
            f'version = "{version}"',
            toml,
            count=1,
        )
        if updated_toml == toml:
            fail("failed to update the version in Cargo.toml")
        lock = CARGO_LOCK.read_text(encoding="utf-8")
        updated_lock = re.sub(
            r'(?m)^(\[\[package\]\]\nname = "rustwrap"\nversion = ")'
            r'[^"]+("\n)',
            rf"\g<1>{version}\g<2>",
            lock,
            count=1,
        )
        if updated_lock == lock:
            fail("failed to update the version in Cargo.lock")
        CARGO_TOML.write_text(updated_toml, encoding="utf-8")
        CARGO_LOCK.write_text(updated_lock, encoding="utf-8")

    print(f"version={version}")
    print(f"bumped={'true' if bumped else 'false'}")


if __name__ == "__main__":
    main()
