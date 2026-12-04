#!/usr/bin/env bash
set -euo pipefail

cd "$(dirname "$0")/.."

cargo test -p octra-api-gateway --test proxy_overhead --release -- --ignored --nocapture
