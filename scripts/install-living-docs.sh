#!/usr/bin/env bash
set -euo pipefail

VERSION="${LIVING_DOCS_VERSION:-0.38.0}"
PREFIX="${LIVING_DOCS_PREFIX:-$HOME/.local}"
BIN="$PREFIX/bin/living-docs"
REPOSITORY="https://github.com/ejklock/living-docs-skill"

if [[ -x "$BIN" ]]; then
    installed="$("$BIN" --plain --version | awk '{print $2}')"
    if [[ "$installed" == "$VERSION" ]]; then
        echo "living-docs $VERSION is already installed at $BIN"
        exit 0
    fi
fi

echo "Installing living-docs $VERSION into $PREFIX" >&2
cargo install \
    --git "$REPOSITORY" \
    --tag "v$VERSION" \
    --locked \
    --root "$PREFIX" \
    living-docs \
    --force

"$BIN" --plain --version
