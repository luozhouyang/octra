#!/usr/bin/env bash
#
# Stages the desktop artifacts of one tagged build into a flat release
# directory, renames them after the tag, and writes SHA256SUMS.
#
# Usage: scripts/stage-release-assets.sh <artifacts-dir> <output-dir> <tag>
#
# <artifacts-dir> must contain the directories produced by the Desktop
# workflow: octra-desktop-macos-15, octra-desktop-macos-universal,
# octra-desktop-windows-2022, and octra-desktop-ubuntu-22.04.

set -euo pipefail

usage() {
  echo "usage: $0 <artifacts-dir> <output-dir> <tag>" >&2
  exit 2
}

[[ $# -eq 3 ]] || usage
artifacts="$1"
output="$2"
tag="$3"

if [[ ! "$tag" =~ ^v[0-9A-Za-z._-]+$ ]]; then
  echo "release tag must start with 'v' and contain only [0-9A-Za-z._-]: $tag" >&2
  exit 2
fi
if [[ ! -d "$artifacts" ]]; then
  echo "artifacts directory not found: $artifacts" >&2
  exit 1
fi
if [[ -d "$output" ]] && [[ -n "$(find "$output" -mindepth 1 -maxdepth 1 -print -quit)" ]]; then
  echo "output directory is not empty: $output" >&2
  exit 1
fi
mkdir -p "$output"

stage_file() {
  local source="$1"
  local name="$2"
  if [[ -e "$output/$name" ]]; then
    echo "duplicate release asset: $name" >&2
    exit 1
  fi
  cp "$source" "$output/$name"
}

# Prints the matching files, one per line, sorted.
find_files() {
  local root="$1"
  local pattern="$2"
  find "$root" -type f -name "$pattern" -print | LC_ALL=C sort
}

# Requires exactly one matching file and prints its path.
single_file() {
  local root="$1"
  local pattern="$2"
  local label="$3"
  local matches
  matches="$(find_files "$root" "$pattern")"
  local count
  count="$(printf '%s\n' "$matches" | sed '/^$/d' | wc -l | tr -d ' ')"
  if [[ "$count" -ne 1 ]]; then
    echo "expected exactly one $label, found $count under $root" >&2
    exit 1
  fi
  printf '%s\n' "$matches"
}

require_dir() {
  local path="$1"
  if [[ ! -d "$path" ]]; then
    echo "artifact directory not found: $path" >&2
    exit 1
  fi
}

macos_native="$artifacts/octra-desktop-macos-15"
macos_universal="$artifacts/octra-desktop-macos-universal"
windows="$artifacts/octra-desktop-windows-2022"
linux="$artifacts/octra-desktop-ubuntu-22.04"
for directory in "$macos_native" "$macos_universal" "$windows" "$linux"; do
  require_dir "$directory"
done

native_dmg="$(single_file "$macos_native" '*.dmg' 'native macOS DMG')" || exit 1
universal_dmg="$(single_file "$macos_universal" '*.dmg' 'universal macOS DMG')" || exit 1
windows_msi="$(single_file "$windows" '*.msi' 'Windows MSI')" || exit 1
windows_setup="$(single_file "$windows" '*-setup.exe' 'Windows NSIS installer')" || exit 1

stage_file "$native_dmg" "octra-$tag-macos-arm64.dmg"
stage_file "$universal_dmg" "octra-$tag-macos-universal.dmg"
stage_file "$windows_msi" "octra-$tag-windows-x64.msi"
stage_file "$windows_setup" "octra-$tag-windows-x64-setup.exe"

linux_count=0
for entry in 'deb:.deb' 'rpm:.rpm' 'appimage:.AppImage'; do
  label="${entry%%:*}"
  extension="${entry##*:}"
  matches="$(find_files "$linux" "*$extension")"
  count="$(printf '%s\n' "$matches" | sed '/^$/d' | wc -l | tr -d ' ')"
  if [[ "$count" -gt 1 ]]; then
    echo "expected at most one Linux $label package, found $count under $linux" >&2
    exit 1
  fi
  if [[ "$count" -eq 1 ]]; then
    case "$label" in
      deb) name="octra-$tag-linux-x64.deb" ;;
      rpm) name="octra-$tag-linux-x64.rpm" ;;
      appimage) name="octra-$tag-linux-x64.AppImage" ;;
    esac
    stage_file "$matches" "$name"
    linux_count=$((linux_count + 1))
  fi
done
if [[ "$linux_count" -eq 0 ]]; then
  echo "no Linux packages found under $linux" >&2
  exit 1
fi

if command -v sha256sum >/dev/null 2>&1; then
  hash_command=(sha256sum)
else
  hash_command=(shasum -a 256)
fi

asset_names=()
while IFS= read -r path; do
  asset_names+=("$(basename "$path")")
done < <(find "$output" -maxdepth 1 -type f ! -name SHA256SUMS -print | LC_ALL=C sort)

(
  cd "$output"
  "${hash_command[@]}" "${asset_names[@]}" > SHA256SUMS
)

echo "staged ${#asset_names[@]} release assets in $output"
