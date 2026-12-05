#!/usr/bin/env bash
#
# Verifies that a macOS bundle is Developer ID signed, notarized, stapled, and
# (for the universal job) contains both x86_64 and arm64 slices. When a disk
# image is given, it must also be Developer ID signed, notarized, and stapled.
#
# Usage: scripts/verify-macos-bundle.sh <path-to.app> [--universal] [--dmg <path>]
#
# This script requires Apple credentials to have been used by the build. It is
# intentionally fail-closed: an unsigned or signed-only bundle does not pass.

set -euo pipefail

usage() {
  echo "usage: $0 <path-to.app> [--universal] [--dmg <path>]" >&2
  exit 2
}

app=""
universal=false
dmg=""
while [[ $# -gt 0 ]]; do
  case "$1" in
    --universal)
      universal=true
      shift
      ;;
    --dmg)
      [[ $# -ge 2 ]] || usage
      dmg="$2"
      shift 2
      ;;
    -h | --help)
      usage
      ;;
    *)
      [[ -z "$app" ]] || usage
      app="$1"
      shift
      ;;
  esac
done

[[ -n "$app" ]] || usage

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

if [[ -n "$dmg" ]]; then
  if [[ ! -f "$dmg" ]]; then
    echo "disk image not found: $dmg" >&2
    exit 1
  fi
  echo "verifying disk image signature: $dmg"
  codesign --verify --strict --verbose=2 "$dmg"
  dmg_signature_info="$(codesign -dv --verbose=4 "$dmg" 2>&1)"
  if ! grep -q "Developer ID Application" <<<"$dmg_signature_info"; then
    echo "the disk image is not signed with a Developer ID Application identity" >&2
    echo "$dmg_signature_info" >&2
    exit 1
  fi

  echo "verifying disk image Gatekeeper assessment"
  spctl --assess --type open --context context:primary-signature --verbose=4 "$dmg"

  echo "verifying disk image notarization ticket"
  xcrun stapler validate "$dmg"
fi

echo "macOS bundle verified: signed, notarized, stapled"
