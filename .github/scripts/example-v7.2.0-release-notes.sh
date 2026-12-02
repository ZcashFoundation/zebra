#!/usr/bin/env bash

# Reconstructs how Zebra v7.2.0 would have been extracted, linted, and rendered
# using the new operator release-notes workflow against real git history at tag v7.2.0.

set -euo pipefail

mode="curated"
show_blog=false
out_dir=""

while (($# > 0)); do
  case "$1" in
    --raw)
      mode="raw"
      shift
      ;;
    --blog)
      show_blog=true
      shift
      ;;
    --out-dir)
      if (($# < 2)); then
        echo "--out-dir requires a directory argument" >&2
        exit 2
      fi
      out_dir="$2"
      shift 2
      ;;
    -h | --help)
      echo "usage: $0 [--raw] [--blog] [--out-dir <dir>]"
      exit 0
      ;;
    *)
      echo "unknown argument: $1" >&2
      exit 2
      ;;
  esac
done

repository_root="$(git rev-parse --show-toplevel)"
scripts="${repository_root}/.github/scripts"
overlay="${repository_root}/.github/release-notes/examples/v7.2.0-overlay.json"

if ! git -C "$repository_root" rev-parse --verify --quiet 'v7.2.0^{commit}' >/dev/null ||
   ! git -C "$repository_root" rev-parse --verify --quiet 'v7.2.0^1^{commit}' >/dev/null; then
  echo "git tag v7.2.0 (with parent v7.2.0^1) is required; run 'git fetch --tags --unshallow' first." >&2
  exit 1
fi

temporary_root=""
if [[ -z "$out_dir" ]]; then
  temporary_root="$(mktemp -d)"
  trap 'rm -rf "$temporary_root"' EXIT
  out_dir="$temporary_root"
else
  mkdir -p "$out_dir"
  out_dir="$(cd "$out_dir" && pwd)"
fi

record="${out_dir}/v7.2.0.json"
github_md="${out_dir}/zebrad.md"
blog_md="${out_dir}/v7.2.0.blog.md"

# Always start from a clean record so switching between curated and --raw in one --out-dir is deterministic.
rm -f "$record" "$github_md" "$blog_md"

base_rev="$(git -C "$repository_root" rev-parse 'v7.2.0^1')"
target_rev="$(git -C "$repository_root" rev-parse 'v7.2.0')"

extract_args=(
  --base-rev "$base_rev"
  --target-rev "$target_rev"
  --version "7.2.0"
  --previous-tag "v7.1.0"
  --release-date "2026-12-01"
  --output "$record"
)
if [[ "$mode" == "curated" ]]; then
  extract_args+=(--overlay "$overlay")
fi

(
  cd "$repository_root"
  python3 "${scripts}/extract-release-record.py" "${extract_args[@]}"
  python3 "${scripts}/render-release-notes.py" \
    --record "$record" \
    --github-out "$github_md" \
    --blog-out "$blog_md" \
    --print-metrics
  if [[ "$mode" == "curated" ]]; then
    python3 "${scripts}/render-release-notes.py" \
      --record "$record" \
      --github-out "$github_md" \
      --blog-out "$blog_md" \
      --check \
      --strict
  else
    python3 "${scripts}/render-release-notes.py" \
      --record "$record" \
      --github-out "$github_md" \
      --blog-out "$blog_md" \
      --check
  fi
)

cat "$github_md"
if [[ "$show_blog" == "true" ]]; then
  echo
  echo "========================================"
  echo "zfnd.org Blog Skeleton (v7.2.0.blog.md)"
  echo "========================================"
  echo
  cat "$blog_md"
fi
