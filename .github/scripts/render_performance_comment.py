#!/usr/bin/env python3
"""Render the three measurements from one CI run as a single PR comment."""

import argparse
from pathlib import Path

import render_lsp_compatibility_comment as lsp
import render_memory_profile_comment as memory


def main() -> None:
    parser = argparse.ArgumentParser()
    parser.add_argument(
        "directory", type=Path, help="Contains current/ and optionally base/"
    )
    directory = parser.parse_args().directory
    current = directory / "current"
    base = directory / "base"

    profile = memory.render_files(current / "memory.json", base / "memory.json")
    clean = lsp.render_files(current / "clean.json", base / "clean.json")
    dirty = lsp.render_files(
        current / "dirty.json", base / "dirty.json", "Dirty-buffer LSP compatibility"
    )
    markdown = section("Memory usage analysis", profile) + section(
        "LSP compatibility", clean + "\n" + dirty
    )
    (directory / "comment.md").write_text(markdown, encoding="utf-8")


def section(title: str, body: str) -> str:
    return f"""## {title}

<details>
<summary>Click to see</summary>

{body.strip()}

</details>

"""


if __name__ == "__main__":
    main()
