#!/usr/bin/env bash
#
# Build the Windows installer: `dist/desktop/butai-setup-<version>.exe`.
#
#   scripts/desktop.sh path/to/butai.exe
#
# The one file holds the desktop app (`desktop/`), the browser client it shows
# and the `butai.exe` given here. Runs on Windows as it is, and on Linux inside
# `electronuserland/builder:wine`, which has what electron-builder needs to write
# a Windows executable:
#
#   docker run --rm -v "$PWD:/project" -w /project \
#     electronuserland/builder:wine scripts/desktop.sh --package
#
set -euo pipefail

REPO_ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
cd "$REPO_ROOT"
version="$(grep -m1 '^version = ' Cargo.toml | sed 's/.*"\(.*\)".*/\1/')"

if [ "${1:-}" != "--package" ]; then
  exe="${1:?usage: scripts/desktop.sh path/to/butai.exe | --package}"
  (cd web && bun install --frozen-lockfile && bun run build)
  (cd desktop && bun install --frozen-lockfile && bun run build)
  mkdir -p desktop/build/bin
  cp "$exe" desktop/build/bin/butai.exe
  case "$(uname -s)" in MINGW* | MSYS* | CYGWIN*) ;; *) exit 0 ;; esac
fi

# electron-builder only warns about a file it was told to ship and cannot find.
for needed in desktop/build/bin/butai.exe desktop/build/main.js web/dist/index.html; do
  [ -f "$needed" ] || { echo "missing $needed: run scripts/desktop.sh path/to/butai.exe first" >&2; exit 1; }
done

# The version is the workspace's, so the one in package.json is never read.
cd desktop
node node_modules/electron-builder/cli.js --win --x64 --publish never \
  -c.extraMetadata.version="$version"
