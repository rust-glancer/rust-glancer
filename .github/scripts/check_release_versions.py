#!/usr/bin/env python3
"""Ensure the server and VS Code packages use the release version."""

import json
import re
import subprocess
from pathlib import Path
from typing import Any


WORKSPACE_ROOT = Path(__file__).resolve().parents[2]
VERSION = ".github/release-please/version.txt"
MANIFEST = ".github/release-please/manifest.json"
SERVER = "crates/lsp/server/src/methods/mod.rs"
PACKAGE = "editors/code/package.json"
LOCK = "editors/code/package-lock.json"
VERSION_FILES = {VERSION, MANIFEST, SERVER, PACKAGE, LOCK}

STABLE_SEMVER = re.compile(r"^(0|[1-9][0-9]*)\.(0|[1-9][0-9]*)\.(0|[1-9][0-9]*)$")
SERVER_VERSION = re.compile(
    r'^pub const SERVER_VERSION: &str = "([^"]+)"; // x-release-please-version$',
    re.MULTILINE,
)


def main() -> None:
    version = (WORKSPACE_ROOT / VERSION).read_text(encoding="utf-8").strip()
    failures: list[str] = []
    if STABLE_SEMVER.fullmatch(version) is None:
        failures.append(f"{VERSION} contains unsupported version {version!r}")

    # The VS Code extension ships the server. They share a release version while the
    # Cargo package version stays fixed.
    methods = (WORKSPACE_ROOT / SERVER).read_text(encoding="utf-8")
    server_version = SERVER_VERSION.search(methods)
    if server_version is None:
        failures.append("LSP server release version marker is missing")
    elif server_version.group(1) != version:
        failures.append(
            f"LSP server has version {server_version.group(1)!r}, expected {version}"
        )

    package_json = read_json(WORKSPACE_ROOT / PACKAGE)
    if package_json.get("version") != version:
        failures.append(
            f"{PACKAGE} has version {package_json.get('version')!r}, expected {version}"
        )

    package_lock = read_json(WORKSPACE_ROOT / LOCK)
    if package_lock.get("version") != version:
        failures.append(
            f"{LOCK} has version {package_lock.get('version')!r}, expected {version}"
        )

    lock_root = package_lock.get("packages", {}).get("")
    lock_root_version = (
        lock_root.get("version") if isinstance(lock_root, dict) else None
    )
    if lock_root_version != version:
        failures.append(
            f"{LOCK} root package has version {lock_root_version!r}, expected {version}"
        )

    # The manifest is empty before the first release. After that, its value is the last released
    # version and Release Please updates it in the same release PR as the product files.
    release_manifest = read_json(WORKSPACE_ROOT / MANIFEST)
    manifest_version = release_manifest.get(".")
    if manifest_version is not None and manifest_version != version:
        failures.append(
            f"{MANIFEST} has version {manifest_version!r}, expected {version}"
        )

    if failures:
        details = "\n".join(f"- {failure}" for failure in failures)
        raise SystemExit(f"Release version check failed:\n{details}")

    print(
        f"Release version {version} is synchronized across the LSP server "
        "and the VS Code extension."
    )


def version_only(base: str, paths: set[str]) -> bool:
    # Reproduce the bump on the old files so that a dependency update in
    # the same package-lock.json still gets the normal checks.
    if paths - {"CHANGELOG.md"} != VERSION_FILES:
        return False

    def previous(path: str) -> str:
        return subprocess.check_output(["git", "show", f"{base}:{path}"], text=True)

    version = Path(VERSION).read_text().strip()
    if version == previous(VERSION).strip():
        return False

    methods = SERVER_VERSION.sub(
        f'pub const SERVER_VERSION: &str = "{version}"; // x-release-please-version',
        previous(SERVER),
    )
    if methods != Path(SERVER).read_text():
        return False

    manifest = json.loads(previous(MANIFEST))
    manifest["."] = version
    package = json.loads(previous(PACKAGE))
    package["version"] = version
    lock = json.loads(previous(LOCK))
    lock["version"] = lock["packages"][""]["version"] = version
    return (
        manifest == json.loads(Path(MANIFEST).read_text())
        and package == json.loads(Path(PACKAGE).read_text())
        and lock == json.loads(Path(LOCK).read_text())
    )


def read_json(path: Path) -> dict[str, Any]:
    with path.open(encoding="utf-8") as file:
        value = json.load(file)
    if not isinstance(value, dict):
        raise SystemExit(f"{path.relative_to(WORKSPACE_ROOT)} is not a JSON object")
    return value


if __name__ == "__main__":
    main()
