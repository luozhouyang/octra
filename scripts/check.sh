#!/usr/bin/env bash
set -euo pipefail

cd "$(dirname "$0")/.."

LIVING_DOCS_VERSION="${LIVING_DOCS_VERSION:-0.25.2}"

if ! command -v living-docs >/dev/null 2>&1; then
    echo "living-docs $LIVING_DOCS_VERSION is required; run scripts/install-living-docs.sh" >&2
    exit 1
fi

installed_living_docs="$(living-docs --plain --version | awk '{print $2}')"
if [[ "$installed_living_docs" != "$LIVING_DOCS_VERSION" ]]; then
    echo "living-docs $LIVING_DOCS_VERSION is required (found $installed_living_docs); run scripts/install-living-docs.sh" >&2
    exit 1
fi

living-docs check .livingdocs

cargo fmt --all --check
cargo clippy --workspace --exclude octra-desktop --all-targets -- -D warnings
cargo test --workspace --exclude octra-desktop

if [[ "${OCTRA_SKIP_WASM_TESTS:-0}" != "1" ]]; then
    bash scripts/test-wasm.sh
fi

pnpm typecheck
pnpm test
pnpm build
