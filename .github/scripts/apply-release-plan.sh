#!/usr/bin/env bash

# Makes a Release PR branch release exactly the versions in a release plan, the
# `<package>\t<version>` lines that plan-release-versions.sh prints.
#
# Run with the Release PR branch checked out. The result depends only on the base
# revision and the plan, so re-running it is safe:
#
# - Every manifest and Cargo.lock is restored to the base revision, which undoes
#   the versions release-plz picked, including its dependency-only cascades.
# - Each planned package gets its planned version, and each planned package's
#   requirement on another planned package moves to that package's new version.
#   Packages outside the plan keep their base manifests.
# - `cargo update --workspace` refreshes Cargo.lock, then cargo metadata confirms
#   the versions and requirements.
# - batch-release-changelogs.sh batches the fragments into the planned versions.
# - With a PR body file, its "Release summary" list is rewritten from the plan.
#
# Prints the Release PR title on stdout, and everything else on stderr.

set -euo pipefail

if [[ $# -lt 2 || $# -gt 3 ]]; then
  echo "usage: $0 <base-revision> <releases-tsv> [<pr-body-file>]" >&2
  echo "  <releases-tsv>: tab separated '<package> <version>' lines, from plan-release-versions.sh" >&2
  exit 2
fi

base_revision="$1"
releases_tsv="$(realpath "$2")"
body_file="${3:+$(realpath "$3")}"
scripts="$(cd "$(dirname "$0")" && pwd)"
repository_root="$(git rev-parse --show-toplevel)"

cd "$repository_root"

metadata() {
  cargo metadata --no-deps --format-version 1 --quiet
}

declare -A planned=() previous=() directory=()
packages=()

while IFS=$'\t' read -r package version; do
  [[ -n "$package" ]] || continue
  planned["$package"]="$version"
  packages+=("$package")
done < "$releases_tsv"

# Only manifests and the lockfile are restored: the branch's other changes are
# release-plz's, and the changelog batching below owns `.changes` and changelogs.
mapfile -t changed < <(git diff --name-only "$base_revision" -- Cargo.lock '*Cargo.toml')
if ((${#changed[@]} > 0)); then
  git checkout "$base_revision" -- "${changed[@]}"
  printf 'Restored %s from %s.\n' "${changed[*]}" "$base_revision" >&2
fi

while IFS=$'\t' read -r package version manifest; do
  previous["$package"]="$version"
  directory["$package"]="$(dirname "$manifest")"
done < <(metadata | jq -r '.packages[] | [.name, .version, .manifest_path] | @tsv')

for package in "${packages[@]}"; do
  if [[ -z "${directory[$package]:-}" ]]; then
    echo "::error title=Unknown release package::${package} is in the release plan, but not in the Cargo workspace." >&2
    exit 1
  fi
done

# Sets a planned package's version, and moves its requirement on each other
# planned package to that package's version, keeping the requirement's operator,
# the way release-plz and cargo-edit rewrite dependents.
set_planned_versions() {
  local manifest="$1" package="$2"

  awk -v plan="$releases_tsv" -v package="$package" '
    BEGIN {
      while ((getline line < plan) > 0) {
        split(line, field, "\t")
        planned[field[1]] = field[2]
      }
    }
    /^\[/ {
      in_package = ($0 ~ /^\[package\][[:space:]]*$/)
      in_dependencies = ($0 ~ /dependencies\][[:space:]]*$/)
    }
    in_package && !done && /^[[:space:]]*version[[:space:]]*=/ {
      sub(/"[^"]*"/, "\"" planned[package] "\"")
      done = 1
    }
    in_dependencies && ($1 in planned) && /path[[:space:]]*=/ &&
      match($0, /version[[:space:]]*=[[:space:]]*"[=^~<>[:space:]]*/) {
      prefix = substr($0, 1, RSTART + RLENGTH - 1)
      rest = substr($0, RSTART + RLENGTH)
      sub(/^[^"]*/, planned[$1], rest)
      $0 = prefix rest
    }
    { print }
  ' "$manifest" > "${manifest}.new"
  mv "${manifest}.new" "$manifest"
}

for package in "${packages[@]}"; do
  set_planned_versions "${directory[$package]}/Cargo.toml" "$package"
  printf 'Set %s %s -> %s.\n' "$package" "${previous[$package]}" "${planned[$package]}" >&2
done

cargo update --workspace --quiet

# Confirm the edits through Cargo, so a manifest shape the edits above do not
# handle fails here instead of on the Release PR.
problems="$(metadata | jq -r --rawfile plan "$releases_tsv" '
  ($plan | split("\n") | map(select(length > 0) | split("\t") | {(.[0]): .[1]}) | add // {}) as $planned
  | .packages[]
  | select($planned[.name])
  | (select(.version != $planned[.name])
      | "\(.name) has version \(.version), but the plan releases \($planned[.name])."),
    (.name as $dependent
      | .dependencies[]
      | select(.path != null and .req != "*" and $planned[.name])
      | select((.req | sub("^[=^~<>\\s]*"; "")) != $planned[.name])
      | "\($dependent) requires \(.name) \(.req), but the plan releases \(.name) \($planned[.name]).")
')"
if [[ -n "$problems" ]]; then
  while IFS= read -r problem; do
    echo "::error title=Release plan not applied::${problem}" >&2
  done <<< "$problems"
  exit 1
fi

"${scripts}/batch-release-changelogs.sh" "$base_revision" "$releases_tsv" >&2

# Keep operator release notes synchronized cleanly with the planned zebrad version.
# Clean up any temporary version files created on this Release PR branch that no longer match.
if [[ -d .github/release-notes/zebrad ]]; then
  for existing_file in .github/release-notes/zebrad/v*.json .github/release-notes/zebrad/v*.blog.md; do
    [[ -e "$existing_file" ]] || continue
    if [[ -n "${planned[zebrad]:-}" ]] && {
      [[ "$existing_file" == ".github/release-notes/zebrad/v${planned[zebrad]}.json" ]] ||
      [[ "$existing_file" == ".github/release-notes/zebrad/v${planned[zebrad]}.blog.md" ]];
    }; then
      continue
    fi
    if ! git cat-file -e "${base_revision}:${existing_file}" 2>/dev/null; then
      rm -f "$existing_file"
    fi
  done
fi

if [[ -n "${planned[zebrad]:-}" ]]; then
  zebrad_version="${planned[zebrad]}"
  zebrad_release_date="$(sed -nE '1s/.* - ([0-9]{4}-[0-9]{2}-[0-9]{2})$/\1/p' ".changes/zebrad/v${zebrad_version}.md" 2>/dev/null || true)"
  if [[ -z "$zebrad_release_date" ]]; then
    zebrad_release_date="$(git show -s --format=%cs "$base_revision")"
  fi
  zebrad_record=".github/release-notes/zebrad/v${zebrad_version}.json"
  zebrad_github_md=".github/release-notes/zebrad.md"
  zebrad_blog_md=".github/release-notes/zebrad/v${zebrad_version}.blog.md"

  if [[ ! -f "$zebrad_record" ]]; then
    snapshot_record=""
    if [[ -n "${ZEBRA_RELEASE_NOTES_SNAPSHOT_DIR:-}" && -f "${ZEBRA_RELEASE_NOTES_SNAPSHOT_DIR}/v${zebrad_version}.json" ]]; then
      snapshot_record="${ZEBRA_RELEASE_NOTES_SNAPSHOT_DIR}/v${zebrad_version}.json"
    elif [[ -n "${ZEBRA_RELEASE_NOTES_SNAPSHOT_FALLBACK_DIR:-}" ]]; then
      if [[ -e "${ZEBRA_RELEASE_NOTES_SNAPSHOT_FALLBACK_DIR}/v${zebrad_version}.json.ambiguous" ]]; then
        echo "::error title=Ambiguous release notes snapshot::Multiple open release-plz PRs hold conflicting snapshots for v${zebrad_version}.json and branch snapshot is absent." >&2
        exit 1
      elif [[ -f "${ZEBRA_RELEASE_NOTES_SNAPSHOT_FALLBACK_DIR}/v${zebrad_version}.json" ]]; then
        snapshot_record="${ZEBRA_RELEASE_NOTES_SNAPSHOT_FALLBACK_DIR}/v${zebrad_version}.json"
      fi
    fi
    if [[ -n "$snapshot_record" ]]; then
      mkdir -p "$(dirname "$zebrad_record")"
      cp "$snapshot_record" "$zebrad_record"
      printf 'Restored %s from snapshot before extraction.\n' "$zebrad_record" >&2
    fi
  fi

  python3 "${scripts}/extract-release-record.py" \
    --base-rev "$base_revision" \
    --target-rev WORKTREE \
    --version "$zebrad_version" \
    --releases-tsv "$releases_tsv" \
    --release-date "$zebrad_release_date" \
    --output "$zebrad_record" >&2
  python3 "${scripts}/render-release-notes.py" \
    --record "$zebrad_record" \
    --github-out "$zebrad_github_md" \
    --blog-out "$zebrad_blog_md" >&2
  printf 'Rendered operator release notes for zebrad %s.\n' "$zebrad_version" >&2
elif [[ -e .github/release-notes/zebrad.md ]]; then
  if git cat-file -e "${base_revision}:.github/release-notes/zebrad.md" 2>/dev/null; then
    git checkout "$base_revision" -- .github/release-notes/zebrad.md
  else
    rm -f .github/release-notes/zebrad.md
  fi
fi

summary=""
for package in "${packages[@]}"; do
  summary+="- \`${package}\`: ${previous[$package]} → ${planned[$package]}"$'\n'
done
if [[ -z "$summary" ]]; then
  echo "::warning title=No planned release::The unreleased change fragments plan no release, so this Release PR releases nothing." >&2
  summary=$'No package has unreleased change fragments.\n'
fi

if [[ -n "$body_file" ]]; then
  if grep -q '^## Release summary[[:space:]]*$' "$body_file"; then
    SUMMARY="$summary" awk '
      skipping && (/^> \[!/ || /^##/ || /^---[[:space:]]*$/) { skipping = 0 }
      skipping { next }
      { print }
      !done && /^## Release summary[[:space:]]*$/ {
        printf "\n%s\n", ENVIRON["SUMMARY"]
        skipping = 1
        done = 1
      }
    ' "$body_file" > "${body_file}.new"
    mv "${body_file}.new" "$body_file"
  else
    echo "::warning title=No release summary::The Release PR body has no '## Release summary' heading, so its list was not rewritten." >&2
  fi
fi

# The same title release-plz's `pr_name` template gives, except that a zebrad
# release always names the zebrad version.
if [[ -n "${planned[zebrad]:-}" ]]; then
  echo "chore: release v${planned[zebrad]}"
elif ((${#packages[@]} == 1)); then
  echo "chore: release v${planned[${packages[0]}]}"
else
  echo "chore: release"
fi
