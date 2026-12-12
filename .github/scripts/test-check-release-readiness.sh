#!/usr/bin/env bash

set -euo pipefail

scripts="$(git rev-parse --show-toplevel)/.github/scripts"
temporary_root="$(mktemp -d)"
fixture="${temporary_root}/repository"
trap 'rm -rf "$temporary_root"' EXIT

# The readiness check calls its sibling scripts, so the fixture carries copies.
mkdir -p "${fixture}/.github/scripts"
cp "${scripts}/check-release-readiness.sh" "${scripts}/plan-release-versions.sh" \
  "${scripts}/validate-release-changelogs.sh" \
  "${scripts}/changie_yaml.py" "${scripts}/release_notes_model.py" \
  "${scripts}/release_notes_lint.py" "${scripts}/render-release-notes.py" \
  "${fixture}/.github/scripts/"
checker="${fixture}/.github/scripts/check-release-readiness.sh"

git -C "$fixture" init --quiet
git -C "$fixture" config user.email release-readiness@example.com
git -C "$fixture" config user.name "Release Readiness"

write_file() {
  mkdir -p "$(dirname "${fixture}/$1")"
  printf '%s\n' "$2" > "${fixture}/$1"
}

manifest() {
  write_file "$1/Cargo.toml" "[package]
name = \"$1\"
version = \"$2\"
edition = \"2021\"

[dependencies]
${3:-}"
}

release() {
  local project="$1" version="$2" changelog="$1/CHANGELOG.md" heading="## [$2]"

  if [[ "$project" == "zebrad" ]]; then
    changelog=CHANGELOG.md
    heading="## [Zebra $2]"
  fi
  manifest "$project" "$version" "${3:-}"
  write_file "$changelog" "# Changelog

${heading} - 2026-10-01

### Fixed

- An entry."
  if [[ "$project" == "zebrad" ]]; then
    write_file ".github/release-notes/zebrad/v${version}.json" "{
  \"schema_version\": 1,
  \"version\": \"${version}\",
  \"previous_tag\": \"v6.4.2\",
  \"release_date\": \"2026-10-01\",
  \"base_rev\": \"0000000\",
  \"summary\": \"Zebra \`v${version}\` release notes test entry.\",
  \"drop_in_verified\": true,
  \"open_checks\": [],
  \"entries\": [
    {
      \"id\": \"zebrad-Fixed-1\",
      \"source_ref\": \".changes/unreleased/zebrad-Fixed-1.yaml\",
      \"kind\": \"Fixed\",
      \"body\": \"A fix.\",
      \"area\": \"node\",
      \"group\": \"build-packaging\",
      \"action\": \"\",
      \"ghsas\": []
    }
  ]
}"
    python3 "${fixture}/.github/scripts/render-release-notes.py" \
      --record "${fixture}/.github/release-notes/zebrad/v${version}.json" \
      --github-out "${fixture}/.github/release-notes/zebrad.md" \
      --blog-out "${fixture}/.github/release-notes/zebrad/v${version}.blog.md"
  fi
}

write_file .changie.yaml 'changesDir: .changes
unreleasedDir: unreleased
projects:
    - label: zebrad
      key: zebrad
      changelog: CHANGELOG.md
    - label: zebra-chain
      key: zebra-chain
      changelog: zebra-chain/CHANGELOG.md
kinds:
    - key: breaking
      label: Breaking Changes
      auto: major
    - label: Fixed
      auto: patch'
manifest zebrad 6.4.2 'zebra-chain = { path = "../zebra-chain", version = "13.0.0" }'
manifest zebra-chain 13.0.0
write_file .changes/unreleased/zebrad-Fixed-1.yaml 'project: zebrad
kind: Fixed
body: A fix.'
write_file .changes/unreleased/zebra-chain-breaking-1.yaml 'project: zebra-chain
kind: breaking
body: A break.'
git -C "$fixture" add --all
git -C "$fixture" commit --quiet --message base
git -C "$fixture" update-ref refs/tags/base HEAD

run_checker() {
  git -C "$fixture" add --all
  git -C "$fixture" commit --quiet --allow-empty --message release
  (cd "$fixture" && GITHUB_STEP_SUMMARY='' "$checker" base HEAD 2>&1)
}

reset_fixture() {
  git -C "$fixture" reset --hard --quiet base
  git -C "$fixture" clean --force -d --quiet
}

expect_success() {
  local output

  if ! output="$(run_checker)"; then
    echo "expected readiness to pass: $1" >&2
    echo "$output" >&2
    exit 1
  fi
  reset_fixture
}

expect_failure() {
  local description="$1" output expected

  if output="$(run_checker)"; then
    echo "expected readiness to fail: ${description}" >&2
    exit 1
  fi
  shift
  for expected in "$@"; do
    if [[ "$output" != *"$expected"* ]]; then
      echo "expected the failure for '${description}' to mention: ${expected}" >&2
      echo "$output" >&2
      exit 1
    fi
  done
  reset_fixture
}

consume() {
  rm -f "${fixture}"/.changes/unreleased/*.yaml
}

release zebra-chain 14.0.0
release zebrad 6.4.3 'zebra-chain = { path = "../zebra-chain", version = "14.0.0" }'
consume
expect_success "the planned versions with their changelogs"

release zebra-chain 14.0.0
release zebrad 6.4.3 'zebra-chain = { path = "../zebra-chain", version = "14.0.0" }'
expect_failure "a release that leaves its fragments unreleased" \
  "zebra-chain is released, but .changes/unreleased/zebra-chain-breaking-1.yaml is still unreleased" \
  "| Versions | \`success\` |" \
  "| Fragments | \`failure\` |"

release zebra-chain 14.0.0
release zebrad 7.0.0 'zebra-chain = { path = "../zebra-chain", version = "14.0.0" }'
consume
expect_failure "an unapproved zebrad major" \
  "zebrad moves from 6.4.2 to 7.0.0, but its fragments plan 6.4.3" \
  "| Versions | \`failure\` |"

release zebra-chain 13.0.1
release zebrad 6.4.3 'zebra-chain = { path = "../zebra-chain", version = "13.0.1" }'
consume
expect_failure "a break released as a patch" \
  "zebra-chain moves from 13.0.0 to 13.0.1, but its fragments plan 14.0.0"

release zebra-chain 14.0.0-rc.1
release zebrad 6.4.3-rc.1 'zebra-chain = { path = "../zebra-chain", version = "14.0.0-rc.1" }'
consume
expect_success "a prerelease of each planned version"

manifest zebra-chain 13.0.0 '[features]'
release zebrad 6.4.3
consume
expect_failure "a changed manifest without a release, and checks keep running after a failure" \
  "zebra-chain/Cargo.toml changes, but zebra-chain keeps its version" \
  "| Changelogs | \`success\` |" \
  "| Versions | \`failure\` |" \
  "| Manifests | \`failure\` |"

manifest zebra-chain 14.0.0
release zebrad 6.4.3 'zebra-chain = { path = "../zebra-chain", version = "14.0.0" }'
consume
expect_failure "a release without a changelog section" \
  "zebra-chain 14.0.0 requires zebra-chain/CHANGELOG.md" \
  "| Changelogs | \`failure\` |" \
  "| Versions | \`success\` |"

write_file .changes/unreleased/zebra-chain-Unknown-1.yaml 'project: zebra-chain
kind: Unknown
body: An entry.'
git -C "$fixture" add --all
git -C "$fixture" commit --quiet --message "unplannable base"
git -C "$fixture" update-ref refs/tags/base HEAD
release zebrad 6.4.3 'zebra-chain = { path = "../zebra-chain", version = "13.0.0" }'
consume
expect_failure "a planner failure fails Versions, and the other checks still run" \
  "can't be planned" \
  "| Changelogs | \`success\` |" \
  "| Versions | \`failure\` |" \
  "| Manifests | \`success\` |"
git -C "$fixture" reset --hard --quiet HEAD~1
git -C "$fixture" update-ref refs/tags/base HEAD

# A prerelease base: zebrad 7.0.0-rc.0 and zebra-chain 13.0.1-rc.0, with only a
# zebra-chain fix pending.
rm -f "${fixture}"/.changes/unreleased/*.yaml
manifest zebrad 7.0.0-rc.0 'zebra-chain = { path = "../zebra-chain", version = "13.0.0" }'
manifest zebra-chain 13.0.0
write_file .changes/unreleased/zebra-chain-Fixed-1.yaml 'project: zebra-chain
kind: Fixed
body: A fix.'
git -C "$fixture" add --all
git -C "$fixture" commit --quiet --message "prerelease base"
git -C "$fixture" update-ref refs/tags/base HEAD

release zebra-chain 13.0.1
consume
expect_success "an omitted prerelease package without fragments stays as it is"

release zebra-chain 13.0.1
release zebrad 7.0.0 'zebra-chain = { path = "../zebra-chain", version = "13.0.1" }'
consume
expect_success "a prerelease without fragments graduates"

release zebra-chain 13.0.1-rc.0
release zebrad 7.0.0-rc.1 'zebra-chain = { path = "../zebra-chain", version = "13.0.1-rc.0" }'
consume
expect_failure "a compatible prerelease that its dependents' requirements reject" \
  "zebra-chain 13.0.1-rc.0 doesn't satisfy the 13.0.0 requirement of zebrad" \
  "| Versions | \`failure\` |"

write_file .changes/unreleased/zebrad-Fixed-1.yaml 'project: zebrad
kind: Fixed
body: A fix.'
git -C "$fixture" add --all
git -C "$fixture" commit --quiet --message "zebrad fragment"
git -C "$fixture" update-ref refs/tags/base HEAD

release zebra-chain 13.0.1
consume
expect_failure "an unchanged prerelease that has pending fragments" \
  "zebrad moves from 7.0.0-rc.0 to 7.0.0-rc.0, but its fragments plan 7.0.0" \
  "| Versions | \`failure\` |"

release zebra-chain 13.0.1
release zebrad 7.0.0-rc.1 'zebra-chain = { path = "../zebra-chain", version = "13.0.1" }'
consume
expect_success "a new prerelease of a planned graduation"

# Release-notes readiness gate checks.
release zebra-chain 13.0.1
release zebrad 7.0.0-rc.1 'zebra-chain = { path = "../zebra-chain", version = "13.0.1" }'
rm -f "${fixture}/.github/release-notes/zebrad.md"
consume
expect_failure "missing zebrad.md blocks readiness" \
  "requires .github/release-notes/zebrad.md" \
  "| Release notes | \`failure\` |"

release zebra-chain 13.0.1
release zebrad 7.0.0-rc.1 'zebra-chain = { path = "../zebra-chain", version = "13.0.1" }'
python3 - "${fixture}/.github/release-notes/zebrad/v7.0.0-rc.1.json" <<'PY'
import json, pathlib, sys
p = pathlib.Path(sys.argv[1])
rec = json.loads(p.read_text())
rec["open_checks"] = ["Review summary."]
p.write_text(json.dumps(rec, indent=2) + "\n")
PY
python3 "${fixture}/.github/scripts/render-release-notes.py" \
  --record "${fixture}/.github/release-notes/zebrad/v7.0.0-rc.1.json" \
  --github-out "${fixture}/.github/release-notes/zebrad.md" \
  --blog-out "${fixture}/.github/release-notes/zebrad/v7.0.0-rc.1.blog.md"
consume
expect_failure "non-empty open_checks blocks readiness" \
  "open_checks" \
  "| Release notes | \`failure\` |"

release zebra-chain 13.0.1
release zebrad 7.0.0-rc.1 'zebra-chain = { path = "../zebra-chain", version = "13.0.1" }'
printf '\n# Extra H1\n' >> "${fixture}/.github/release-notes/zebrad.md"
consume
expect_failure "invalid GFM zebrad.md blocks readiness" \
  "| Release notes | \`failure\` |"

release zebra-chain 13.0.1
release zebrad 7.0.0-rc.1 'zebra-chain = { path = "../zebra-chain", version = "13.0.1" }'
python3 - "${fixture}/.github/release-notes/zebrad.md" <<'PY'
import pathlib, sys
p = pathlib.Path(sys.argv[1])
p.write_text(p.read_text().replace("release notes test entry.", "stale manual edit out of sync with JSON."))
PY
consume
expect_failure "stale zebrad.md out of sync with record blocks readiness" \
  "out of date" \
  "| Release notes | \`failure\` |"

release zebra-chain 13.0.1
release zebrad 7.0.0-rc.1 'zebra-chain = { path = "../zebra-chain", version = "13.0.1" }'
python3 - "${fixture}/.github/release-notes/zebrad/v7.0.0-rc.1.json" <<'PY'
import json, pathlib, sys
p = pathlib.Path(sys.argv[1])
rec = json.loads(p.read_text())
rec["version"] = "9.9.9"
p.write_text(json.dumps(rec, indent=2) + "\n")
PY
consume
expect_failure "mismatched record version blocks readiness" \
  "does not match expected version" \
  "| Release notes | \`failure\` |"

release zebra-chain 13.0.1
release zebrad 7.0.0-rc.1 'zebra-chain = { path = "../zebra-chain", version = "13.0.1" }'
python3 - "${fixture}/.github/release-notes/zebrad/v7.0.0-rc.1.json" <<'PY'
import json, pathlib, sys
p = pathlib.Path(sys.argv[1])
rec = json.loads(p.read_text())
rec["drop_in_verified"] = False
rec["open_checks"] = []
p.write_text(json.dumps(rec, indent=2) + "\n")
PY
python3 "${fixture}/.github/scripts/render-release-notes.py" \
  --record "${fixture}/.github/release-notes/zebrad/v7.0.0-rc.1.json" \
  --github-out "${fixture}/.github/release-notes/zebrad.md" \
  --blog-out "${fixture}/.github/release-notes/zebrad/v7.0.0-rc.1.blog.md"
consume
expect_failure "zero-action record without drop_in_verified blocks readiness" \
  "Zero-action release requires drop_in_verified: true" \
  "| Release notes | \`failure\` |"

echo "Release readiness tests passed."
