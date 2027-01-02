#!/usr/bin/env bash
# Reuse the server built for the editor tests. Run from the workspace root.
set -euo pipefail

host="$(rustc --print host-tuple | tr -d '\r')"
server=rust-glancer
python=python3
if [[ "$host" == *-windows-* ]]; then
  server=rust-glancer.exe
  python=python
fi

"target/release/$server" --help
# Release builds specify --target, so both packagers look under the host triple.
mkdir -p "target/$host/release"
cp "target/release/$server" "target/$host/release/"

# Use a known output path even when dist/ contains other local builds.
vsix="$PWD/dist/rust-glancer-$host.vsix"
npm --prefix editors/code run package:vsix -- --skip-build --target "$host" --out "$vsix"
"$python" -m zipfile -l "$vsix" | grep -F "extension/server/$server "

"$python" .github/scripts/package_server_archive.py --target "$host"
test -s "dist/rust-glancer-$host.tar.gz"
