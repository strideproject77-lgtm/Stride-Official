#!/usr/bin/env bash
# Extract an XAPK's base APK and configuration splits, then run Stride's real
# host-side AndroidRuntime probe against all extracted APK roots.
set -euo pipefail

usage() {
  echo "Usage: $0 <package.xapk> [--release]" >&2
  exit 2
}

[[ $# -ge 1 && $# -le 2 ]] || usage
archive=$(cd "$(dirname "$1")" && pwd)/$(basename "$1")
[[ -f "$archive" ]] || { echo "XAPK not found: $archive" >&2; exit 2; }
[[ ${2:-} == "" || ${2:-} == "--release" ]] || usage

for tool in unzip jq cargo; do
  command -v "$tool" >/dev/null 2>&1 || {
    echo "Required tool is missing: $tool" >&2
    exit 2
  }
done

repo_root=$(cd "$(dirname "$0")/.." && pwd)
tmp=$(mktemp -d "${TMPDIR:-/tmp}/stride-xapk-probe.XXXXXX")
trap 'rm -rf "$tmp"' EXIT

# Reject absolute paths and parent traversal before extracting untrusted input.
while IFS= read -r entry; do
  case "$entry" in
    /*|../*|*/../*|*/..)
      echo "Unsafe archive entry: $entry" >&2
      exit 2
      ;;
  esac
done < <(unzip -Z1 "$archive")

unzip -q "$archive" -d "$tmp/container"
manifest="$tmp/container/manifest.json"
[[ -s "$manifest" ]] || { echo "XAPK manifest.json is missing" >&2; exit 2; }

package=$(jq -er '.package_name | select(type == "string" and length > 0)' "$manifest")
split_count=$(jq -er '.split_apks | if type == "array" then length else error("split_apks is not an array") end' "$manifest")
[[ "$split_count" =~ ^[0-9]+$ && "$split_count" -gt 0 ]] || {
  echo "XAPK has no valid split_apks list" >&2
  exit 2
}
[[ $(jq -er '.split_apks[0].id' "$manifest") == "base" ]] || {
  echo "First XAPK entry is not the base APK" >&2
  exit 2
}

jq -er '.split_apks[] | .file | select(type == "string" and length > 0)' "$manifest" > "$tmp/apk-files.txt"
[[ $(wc -l < "$tmp/apk-files.txt" | tr -d ' ') -eq "$split_count" ]] || {
  echo "XAPK split_apks entries are malformed" >&2
  exit 2
}

roots=()
index=0
while IFS= read -r relative; do
  case "$relative" in
    ..|../*|*/../*|*/..|/*)
      echo "Unsafe APK path in manifest: $relative" >&2
      exit 2
      ;;
  esac
  split_id=$(jq -er ".split_apks[$index].id | select(type == \"string\" and length > 0)" "$manifest")
  apk="$tmp/container/$relative"
  [[ -s "$apk" ]] || { echo "Listed APK is missing: $relative" >&2; exit 2; }
  safe_id=$(printf '%s' "$split_id" | tr -c 'a-zA-Z0-9_.-' '_')
  root=$(printf '%s/apk-roots/%03d-%s' "$tmp" "$index" "$safe_id")
  mkdir -p "$root"
  unzip -q "$apk" -d "$root"
  [[ -s "$root/AndroidManifest.xml" ]] || {
    echo "APK has no AndroidManifest.xml: $relative" >&2
    exit 2
  }
  roots+=("$root")
  index=$((index + 1))
done < "$tmp/apk-files.txt"

printf 'XAPK package: %s\nExtracted APK roots: %d (base + %d split(s))\n' \
  "$package" "${#roots[@]}" "$((${#roots[@]} - 1))"
printf 'Running stride-dex-runtime apk_probe against the extracted package...\n'
cd "$repo_root"
if [[ ${2:-} == "--release" ]]; then
  cargo run --release -p stride-dex-runtime --example apk_probe -- "${roots[@]}"
else
  cargo run -p stride-dex-runtime --example apk_probe -- "${roots[@]}"
fi
