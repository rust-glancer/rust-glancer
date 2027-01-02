#!/usr/bin/env python3
"""Reject compatibility reports where a supported LSP method went entirely silent."""

import argparse
import json
import os
import subprocess
from pathlib import Path
from typing import Any


# The rust-analyzer fixture is pinned and contains positive cases for every method below. Scores
# remain informational, but an empty aggregate means the LSP stopped serving a feature altogether.
EXPECTED_CLEAN_METHODS = {
    "textDocument/references",
    "textDocument/definition",
    "textDocument/typeDefinition",
    "textDocument/implementation",
    "textDocument/prepareRename",
    "textDocument/rename",
    "textDocument/documentHighlight",
    "textDocument/documentSymbol",
    "workspace/symbol",
    "textDocument/inlayHint",
    "textDocument/hover",
}

EXPECTED_DIRTY_METHODS = {
    "textDocument/definition",
    "textDocument/typeDefinition",
    "textDocument/documentHighlight",
    "textDocument/documentSymbol",
    "textDocument/inlayHint",
    "textDocument/hover",
}


def main() -> None:
    parser = argparse.ArgumentParser()
    parser.add_argument("--report", type=Path, required=True)
    parser.add_argument(
        "--fixture",
        choices=("rust_analyzer", "rust_analyzer_dirty"),
        help="Run the comparison and write the report before checking it.",
    )
    args = parser.parse_args()

    if args.fixture:
        analyzer = subprocess.check_output(
            ["rustup", "which", "rust-analyzer"], text=True
        )
        server = "rust-glancer.exe" if os.name == "nt" else "rust-glancer"
        args.report.parent.mkdir(parents=True, exist_ok=True)
        with args.report.open("wb") as output:
            subprocess.run(
                [
                    Path("target/release") / server,
                    "compare-lsp",
                    args.fixture,
                    "--path",
                    "test_targets/bench_fixtures/rust-analyzer",
                    "--format",
                    "json",
                ],
                env={
                    **os.environ,
                    "RUST_GLANCER_COMPARE_LSP_RUST_ANALYZER": analyzer.strip(),
                },
                stdout=output,
                check=True,
            )

    with args.report.open(encoding="utf-8") as file:
        report = json.load(file)
    failures = liveness_failures(report)
    if failures:
        details = "\n".join(f"- {failure}" for failure in failures)
        raise SystemExit(f"LSP compatibility liveness check failed:\n{details}")


def liveness_failures(report: Any) -> list[str]:
    if not isinstance(report, dict):
        return ["report root is not an object"]

    fixture = report.get("fixture")
    fixture_kind = fixture.get("kind") if isinstance(fixture, dict) else None
    if fixture_kind == "rust_analyzer":
        expected_methods = EXPECTED_CLEAN_METHODS
    elif fixture_kind == "rust_analyzer_dirty":
        expected_methods = EXPECTED_DIRTY_METHODS
    else:
        return [f"unsupported fixture kind {fixture_kind!r}"]

    aggregates = report.get("aggregates")
    if not isinstance(aggregates, list):
        return ["report does not contain an aggregate list"]

    aggregates_by_method = {
        aggregate.get("method"): aggregate
        for aggregate in aggregates
        if isinstance(aggregate, dict) and isinstance(aggregate.get("method"), str)
    }
    failures: list[str] = []
    for method in sorted(expected_methods):
        aggregate = aggregates_by_method.get(method)
        if aggregate is None:
            failures.append(f"{method} is missing from the report")
            continue

        result_count = aggregate.get("rust_glancer_count")
        if not isinstance(result_count, int) or isinstance(result_count, bool):
            failures.append(f"{method} has no integer rust_glancer_count")
        elif result_count <= 0:
            failures.append(f"{method} returned no rust-glancer results")

    return failures


if __name__ == "__main__":
    main()
