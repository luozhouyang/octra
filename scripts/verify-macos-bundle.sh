#!/usr/bin/env bash
#
# Verifies that a macOS bundle is Developer ID signed, notarized, stapled, and
# (for the universal job) contains both x86_64 and arm64 slices.
#
# Usage: scripts/verify-macos-bundle.sh <path-to.app> [--universal]
#
# This script requires Apple credentials to have been used by the build. It is
# intentionally fail-closed: an unsigned or signed-only bundle does not pass.

set -euo pipefail

usage() {
  echo "usage: $0 <path-to.app> [--universal]" >&2
  exit 2
}

[[ $# -ge 1 ]] || usage
app="$1"
universal=false
if [[ "${2:-}" == "--universal" ]]; then
  universal=true
elif [[ $# -gt 2 ]]; then
  usage
fi

if [[ "$(uname -s)" != "Darwin" ]]; then
  echo "macOS bundle verification requires Darwin" >&2
  exit 2
fi
if [[ ! -d "$app" ]]; then
  echo "bundle not found: $app" >&2
  exit 1
fi

for tool in codesign spctl xcrun lipo file; do
  if ! command -v "$tool" >/dev/null 2>&1; then
    echo "required tool not found: $tool" >&2
    exit 2
  fi
done

echo "verifying signature: $app"
codesign --verify --deep --strict --verbose=2 "$app"

signature_info="$(codesign -dv --verbose=4 "$app" 2>&1)"
if ! grep -q "Developer ID Application" <<<"$signature_info"; then
  echo "the bundle is not signed with a Developer ID Application identity" >&2
  echo "$signature_info" >&2
  exit 1
fi
if ! grep -Eq "flags=.*runtime" <<<"$signature_info"; then
  echo "the bundle does not enable the hardened runtime" >&2
  echo "$signature_info" >&2
  exit 1
fi

echo "verifying Gatekeeper assessment"
spctl --assess --type execute --verbose=4 "$app"

echo "verifying notarization ticket"
xcrun stapler validate "$app"

if [[ "$universal" == true ]]; then
  echo "verifying universal architectures"
  found=0
  while IFS= read -r binary; do
    [[ -f "$binary" ]] || continue
    if ! file "$binary" | grep -q "Mach-O"; then
      continue
    fi
    found=$((found + 1))
    archs="$(lipo -archs "$binary")"
    if [[ "$archs" != *x86_64* || "$archs" != *arm64* ]]; then
      echo "binary is not universal: $binary ($archs)" >&2
      exit 1
    fi
  done < <(find "$app/Contents/MacOS" -type f -perm -111)
  if [[ "$found" -eq 0 ]]; then
    echo "no Mach-O executables found under $app/Contents/MacOS" >&2
    exit 1
  fi
fi

echo "macOS bundle verified: signed, notarized, stapled"
