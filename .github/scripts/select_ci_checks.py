"""Select checks for the tree GitHub Actions actually checked out."""

import json
import os
import subprocess
from pathlib import Path

from check_release_versions import version_only

# Use the job IDs from ci.yml. The editor tests, packaging, docs and fixture
# checks are steps that share a runner with the jobs selected here.
LINUX_EDITOR = {"server", "client", "editor-tests"}
ALL_EDITORS = LINUX_EDITOR | {"windows", "macos"}
RUST = LINUX_EDITOR | {"lints", "tests", "performance"}
FULL = RUST | ALL_EDITORS | {"benchmarks", "package", "fixtures", "docs"}

# Native editor runs exercise file watching, process handling, workspace
# discovery and the platform's path and URI representations.
NATIVE_CRATES = (
    "crates/lsp/server/",
    "crates/lsp/proto/",
    "crates/lsp/engine/src/",
    "crates/lib/std/",
    "crates/lib/toolchain/",
    "crates/engine/source/",
    "crates/engine/project/src/change/",
    "crates/engine/workspace/",
    "crates/engine/cfg-eval/",
    "crates/engine/proc-macro-expander/",
    "crates/rust-glancer/",
)
BENCHMARK_CRATES = (
    "crates/engine/",
    "crates/vendor/",
    "crates/lib/",
    "crates/lsp/engine/",
    "crates/lsp/proto/",
)


def select_checks(paths: set[str], *, push: bool) -> set[str]:
    checks: set[str] = set()
    dependencies = {
        path
        for path in paths
        if path in {"Cargo.lock", "Cargo.toml", "editors/zed/Cargo.toml"}
        or (path.startswith("crates/") and path.endswith("/Cargo.toml"))
    }
    if dependencies:
        checks.add("cargo-deny")
    for path in paths:
        if path.startswith("docs/"):
            checks.add("docs")
        elif path.startswith("editors/code/") or path in {
            "LICENSE-APACHE",
            "LICENSE-MIT",
            ".github/scripts/package_server_archive.py",
            ".github/scripts/check-packages.sh",
        }:
            checks.update(ALL_EDITORS | {"package"})
        elif path.startswith("test_targets/"):
            checks.update(ALL_EDITORS | {"fixtures", "tests"})
            # CodSpeed runs analysis_pipeline on small_app and query_latency
            # on moderate_workspace. The synthetic fixtures are local benchmarks.
            if path.startswith(
                (
                    "test_targets/bench_fixtures/small_app/",
                    "test_targets/moderate_workspace/",
                )
            ):
                checks.add("benchmarks")
            if path == "test_targets/bench_fixtures/fetch-rust-analyzer.sh":
                checks.add("performance")
        elif path in {"deny.toml", ".github/workflows/cargo-deny.yml"}:
            checks.add("cargo-deny")
        elif path in {"rustfmt.toml", "clippy.toml"}:
            checks.add("lints")
        elif path.startswith("editors/zed/"):
            checks.update({"lints", "tests"})
        elif path in dependencies:
            checks.update(RUST | ALL_EDITORS | {"benchmarks"})
        elif path.startswith("crates/"):
            checks.update(RUST)
            if path.startswith(NATIVE_CRATES):
                checks.update(ALL_EDITORS)
            if path.startswith(BENCHMARK_CRATES):
                checks.add("benchmarks")
        elif (
            path.endswith(".md")
            or path.startswith((".agents/", ".vscode/", ".github/ISSUE_TEMPLATE/"))
            or path in {".github/renovate.json5", ".coderabbit.yaml", ".gitignore"}
        ):
            continue
        else:
            # Toolchain, CI and unrecognized inputs can affect the whole build.
            checks.update(FULL)

    if push:
        # Main publishes measurements. Rebuild the Linux test and lint caches
        # only when their inputs can change, or on the daily schedule.
        keep = checks & {"benchmarks"}
        if "performance" in checks:
            keep.add("baseline")
        if dependencies or paths & {
            "rust-toolchain.toml",
            ".cargo/config.toml",
            "Justfile",
            ".github/workflows/ci.yml",
            ".github/actions/cargo-cache/action.yml",
        }:
            keep.update({"lints", "tests"})
        return keep
    return checks


def checks_for_event() -> set[str]:
    event = os.environ["GITHUB_EVENT_NAME"]
    if event == "workflow_dispatch":
        return FULL | {"cargo-deny"}
    if event == "schedule":
        if os.environ["GITHUB_SHA"] == os.environ.get("LAST_SUCCESSFUL_SCHEDULED_SHA"):
            return set()
        return {"macos", "windows", "package", "tests", "lints"}

    payload = json.loads(Path(os.environ["GITHUB_EVENT_PATH"]).read_text())
    push = event == "push"
    if push:
        base = payload["before"]
        check_version_only = True
    else:
        pr = payload["pull_request"]
        base = pr["base"]["sha"]
        check_version_only = (
            pr["base"]["ref"] == "main"
            and pr["head"]["repo"]["full_name"] == pr["base"]["repo"]["full_name"]
            and pr["head"]["ref"] == "release-please--branches--main"
        )

    # HEAD is the PR merge commit, so this also works for forks. Include
    # both sides of renames and every file, even in very large PRs.
    if push and (payload["created"] or payload["forced"]):
        # The old revision need not be reachable after a force push.
        diff = subprocess.check_output(["git", "ls-files", "-z"])
    else:
        diff = subprocess.check_output(
            ["git", "diff", "--no-renames", "--name-only", "-z", base, "HEAD", "--"]
        )
    paths = set(os.fsdecode(diff).split("\0")) - {""}
    if check_version_only and version_only(base, paths):
        return set() if push else {"server", "client", "package"}
    return select_checks(paths, push=push)


def main() -> None:
    checks = sorted(checks_for_event())
    print("Selected checks:", ", ".join(checks) or "version check only")
    with Path(os.environ["GITHUB_OUTPUT"]).open("a") as output:
        print(f"checks={json.dumps(dict.fromkeys(checks, True))}", file=output)


if __name__ == "__main__":
    main()
