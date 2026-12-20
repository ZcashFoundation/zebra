#!/usr/bin/env bash

# Runs every repository-owned Release PR check between the base revision the PR
# forked from and the release revision, reports one row per check, and fails if
# any check fails. Every check runs even when an earlier one fails.
#
# - Changelogs: each released package has a non-empty versioned changelog.
# - Versions: each package moves to the version its fragments plan. A prerelease
#   of the planned version is accepted when it is new, and when the planned
#   version breaks compatibility or no workspace package depends on the package.
#   A compatible prerelease would not satisfy its dependents' requirements, so
#   they would need releases the plan doesn't have. A prerelease base without a
#   planned version may also stay, graduate, or move to another prerelease.
# - Manifests: a package whose Cargo.toml changes is released.
# - Fragments: a released package's unreleased fragments are consumed.
#
# Writes the table and any zebrad release notes to GITHUB_STEP_SUMMARY.

set -euo pipefail

if [[ $# -ne 2 ]]; then
  echo "usage: $0 <base-revision> <release-revision>" >&2
  exit 2
fi

base_revision="$1"
release_revision="$2"
scripts="$(cd "$(dirname "$0")" && pwd)"

package_version() {
  git show "${1}:${2}/Cargo.toml" 2>/dev/null | awk '
    /^\[package\]/ { in_package = 1; next }
    /^\[/ { in_package = 0 }
    in_package && $1 == "version" { gsub(/"/, "", $3); print $3; exit }
  '
}

projects() {
  git show "${base_revision}:.changie.yaml" | awk '
    /^projects:/ { in_projects = 1; next }
    /^[^[:space:]#]/ { in_projects = 0 }
    in_projects && $1 == "key:" { print $2 }
  '
}

path_dependents() {
  local project="$1" dependent

  while IFS= read -r dependent; do
    git show "${base_revision}:${dependent}/Cargo.toml" 2>/dev/null | awk -v dependency="$project" '
      /^\[/ { normal = ($0 ~ /^\[(target\..*\.)?(build-)?dependencies\]$/); next }
      normal && $1 == dependency && /path[[:space:]]*=/ { found = 1 }
      END { exit !found }
    ' && echo "$dependent"
  done < <(projects)
}

compatible() {
  local old_major old_minor new_major new_minor
  IFS=. read -r old_major old_minor _ <<< "${1%%-*}"
  IFS=. read -r new_major new_minor _ <<< "${2%%-*}"
  [[ "$old_major" == "$new_major" && ("$old_major" != "0" || "$old_minor" == "$new_minor") ]]
}

check_versions() {
  local plan project planned base actual dependents failed=false

  if ! plan="$("${scripts}/plan-release-versions.sh" "$base_revision")"; then
    echo "::error title=Release plan failed::The fragments at ${base_revision} can't be planned. Fix them on main." >&2
    return 1
  fi

  while IFS= read -r project; do
    base="$(package_version "$base_revision" "$project")"
    actual="$(package_version "$release_revision" "$project")"
    planned="$(awk -F'\t' -v project="$project" '$1 == project { print $2 }' <<< "$plan")"

    if [[ -z "$planned" ]]; then
      # A prerelease base without new fragments may stay, graduate, or take another prerelease.
      if [[ "$actual" == "$base" || ("$base" == *-* && ("$actual" == "${base%%-*}" || "$actual" == "${base%%-*}-"*)) ]]; then
        continue
      fi
      planned="$base"
    elif [[ "$actual" == "$planned" ]]; then
      continue
    elif [[ "$actual" == "${planned}-"* && "$actual" != "$base" ]]; then
      dependents="$(path_dependents "$project" | paste -sd, - | sed 's/,/, /g')"
      if ! compatible "$base" "$planned" || [[ -z "$dependents" ]]; then
        continue
      fi
      echo "::error title=Prerelease needs dependent releases::${project} ${actual} doesn't satisfy the ${base} requirement of ${dependents}, which the plan doesn't release. Set ${project}/Cargo.toml to ${planned}." >&2
      failed=true
      continue
    fi
    echo "::error title=Unplanned version::${project} moves from ${base} to ${actual}, but its fragments plan ${planned}. If a fragment is wrong, fix it on main. Otherwise apply the plan with: .github/scripts/plan-release-versions.sh ${base_revision} > releases.tsv && .github/scripts/apply-release-plan.sh ${base_revision} releases.tsv" >&2
    failed=true
  done < <(projects)

  [[ "$failed" == "false" ]]
}

check_manifests() {
  local project failed=false

  while IFS= read -r project; do
    if [[ "$(package_version "$base_revision" "$project")" == "$(package_version "$release_revision" "$project")" ]] &&
      ! git diff --quiet "$base_revision" "$release_revision" -- "${project}/Cargo.toml"; then
      echo "::error title=Changed manifest without a release::${project}/Cargo.toml changes, but ${project} keeps its version. Restore it with: git checkout ${base_revision} -- ${project}/Cargo.toml" >&2
      failed=true
    fi
  done < <(projects)

  [[ "$failed" == "false" ]]
}

check_fragments() {
  local fragment project failed=false

  while IFS= read -r fragment; do
    [[ "$fragment" == *.yaml ]] || continue
    project="$(git show "${base_revision}:${fragment}" | sed -n 's/^project: *//p')"
    if [[ "$(package_version "$base_revision" "$project")" != "$(package_version "$release_revision" "$project")" ]] &&
      git cat-file -e "${release_revision}:${fragment}" 2>/dev/null; then
      echo "::error title=Unconsumed fragment::${project} is released, but ${fragment} is still unreleased. The next plan would count it again. Remove it in the Release PR." >&2
      failed=true
    fi
  done < <(git ls-tree --name-only "$base_revision" .changes/unreleased/)

  [[ "$failed" == "false" ]]
}

rows=()
failed=false

run_check() {
  local name="$1"
  shift

  echo "::group::${name}"
  if "$@"; then
    rows+=("| ${name} | \`success\` |")
  else
    rows+=("| ${name} | \`failure\` |")
    failed=true
  fi
  echo "::endgroup::"
}

notes="$(mktemp)"
trap 'rm -f "$notes"' EXIT
run_check Changelogs "${scripts}/validate-release-changelogs.sh" "$base_revision" "$release_revision" "$notes"
run_check Versions check_versions
run_check Manifests check_manifests
run_check Fragments check_fragments

{
  echo "| Validation | Result |"
  echo "| --- | --- |"
  printf '%s\n' "${rows[@]}"
  if [[ -s "$notes" ]]; then
    echo
    cat "$notes"
  fi
} >> "${GITHUB_STEP_SUMMARY:-/dev/stdout}"

[[ "$failed" == "false" ]]
