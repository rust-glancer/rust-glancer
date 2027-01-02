"""Check the selection rules that allow required CI work to be skipped."""

import json
import os
import subprocess
import sys
import tempfile
import unittest
from pathlib import Path

from check_release_versions import version_only
from select_ci_checks import select_checks


class CheckSelection(unittest.TestCase):
    def test_pr_checks(self) -> None:
        editor = {"server", "client", "editor-tests"}
        rust = editor | {"lints", "tests", "performance"}
        native = {"windows", "macos"}
        cases = [
            ({"docs/src/index.md"}, {"docs"}),
            ({"editors/code/src/extension.ts"}, editor | native | {"package"}),
            ({"editors/code/package-lock.json"}, editor | native | {"package"}),
            ({"crates/engine/ty/src/lib.rs"}, rust | {"benchmarks"}),
            (
                {"docs/book.toml", "crates/lsp/server/src/lib.rs"},
                rust | native | {"docs"},
            ),
            ({"crates/engine/workspace/src/cargo.rs"}, rust | native | {"benchmarks"}),
            ({"Cargo.lock"}, rust | native | {"benchmarks", "cargo-deny"}),
            ({".github/workflows/cargo-deny.yml"}, {"cargo-deny"}),
        ]
        for paths, expected in cases:
            with self.subTest(paths=paths):
                self.assertEqual(select_checks(paths, push=False), expected)

    def test_codspeed_fixtures_on_prs_and_main(self) -> None:
        cases = [
            ("test_targets/moderate_workspace/crates/math/src/lib.rs", True),
            ("test_targets/bench_fixtures/small_app/Cargo.toml", True),
            ("test_targets/bench_fixtures/synthetic_parse_heavy/Cargo.toml", False),
            ("test_targets/bench_fixtures/lsp/targets.json", False),
            ("test_targets/bench_fixtures/fetch-rust-analyzer.sh", False),
        ]
        for path, expected in cases:
            for push in (False, True):
                with self.subTest(path=path, push=push):
                    checks = select_checks({path}, push=push)
                    self.assertEqual("benchmarks" in checks, expected)

    def test_nightly_checks_wait_for_a_success_on_the_same_revision(self) -> None:
        nightly = {"macos", "windows", "package", "tests", "lints"}
        script = Path(__file__).with_name("select_ci_checks.py")
        with tempfile.TemporaryDirectory() as directory:
            output = Path(directory) / "output"
            for previous, expected in [
                ("", nightly),
                ("older", nightly),
                ("current", set()),
            ]:
                with self.subTest(last_success=previous):
                    output.write_text("")
                    subprocess.run(
                        [sys.executable, "-B", script],
                        env={
                            **os.environ,
                            "GITHUB_EVENT_NAME": "schedule",
                            "GITHUB_OUTPUT": str(output),
                            "GITHUB_SHA": "current",
                            "LAST_SUCCESSFUL_SCHEDULED_SHA": previous,
                        },
                        check=True,
                        stdout=subprocess.DEVNULL,
                    )
                    checks = json.loads(output.read_text().removeprefix("checks="))
                    self.assertEqual(checks, {name: True for name in expected})

    def test_unknown_input_keeps_broad_coverage(self) -> None:
        checks = select_checks({"new-build-script.sh"}, push=False)
        self.assertTrue(
            {"lints", "tests", "windows", "macos", "fixtures", "package", "benchmarks"}
            <= checks
        )

    def test_main_updates_baselines_and_dependency_caches(self) -> None:
        cases = [
            ("editors/code/src/extension.ts", set()),
            ("crates/lsp/server/src/lib.rs", {"baseline"}),
            ("crates/engine/ty/src/lib.rs", {"baseline", "benchmarks"}),
            ("test_targets/bench_fixtures/fetch-rust-analyzer.sh", {"baseline"}),
            ("Cargo.lock", {"baseline", "benchmarks", "lints", "tests"}),
        ]
        for path, expected in cases:
            with self.subTest(path=path):
                self.assertEqual(select_checks({path}, push=True), expected)

    def test_version_bump_must_not_hide_code_or_dependency_changes(self) -> None:
        # Use a Git tree as the base so we can exercise the file comparisons
        # without relying on a particular release in the repository's history.
        directory = tempfile.TemporaryDirectory()
        self.addCleanup(directory.cleanup)
        self.addCleanup(os.chdir, Path.cwd())
        os.chdir(directory.name)
        subprocess.run(["git", "init", "--quiet"], check=True)
        server = "crates/lsp/server/src/methods/mod.rs"
        lock = "editors/code/package-lock.json"
        files = {
            server: 'pub const SERVER_VERSION: &str = "1.0.0"; // x-release-please-version\n',
            lock: '{"version":"1.0.0","packages":{"":{"version":"1.0.0"},"dep":{"version":"3.0.0"}}}',
            "editors/code/package.json": '{"version":"1.0.0"}',
            ".github/release-please/version.txt": "1.0.0",
            ".github/release-please/manifest.json": '{".":"1.0.0"}',
        }
        for path, content in files.items():
            Path(path).parent.mkdir(parents=True, exist_ok=True)
            Path(path).write_text(content)
        subprocess.run(["git", "add", "."], check=True)
        base = subprocess.check_output(["git", "write-tree"], text=True).strip()
        paths = set(files) | {"CHANGELOG.md"}
        for path, content in files.items():
            Path(path).write_text(content.replace("1.0.0", "1.0.1"))

        self.assertTrue(version_only(base, paths))
        self.assertFalse(version_only(base, paths | {"Cargo.lock"}))
        Path(lock).write_text(Path(lock).read_text().replace("3.0.0", "3.0.1"))
        self.assertFalse(version_only(base, paths))
        Path(lock).write_text(files[lock].replace("1.0.0", "1.0.1"))
        Path(server).write_text(Path(server).read_text() + "fn something_else() {}\n")
        self.assertFalse(version_only(base, paths))
