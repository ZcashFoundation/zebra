#!/usr/bin/env bash

set -euo pipefail

repository_root="$(git rev-parse --show-toplevel)"
validator="${repository_root}/.github/scripts/validate-pr-changelogs.sh"
temporary_root="$(mktemp -d)"
fixture="${temporary_root}/repository"

trap 'rm -rf "$temporary_root"' EXIT

mkdir -p "$fixture"
git -C "$fixture" init --quiet
git -C "$fixture" config user.email changelog-validator@example.com
git -C "$fixture" config user.name "Changelog Validator"

write_file() {
	local path="$1"
	local content="$2"

	mkdir -p "$(dirname "${fixture}/${path}")"
	printf '%s\n' "$content" >"${fixture}/${path}"
}

remove_file() {
	rm -f "${fixture}/$1"
}

commit_fixture() {
	local message="$1"

	git -C "$fixture" add --all
	git -C "$fixture" commit --quiet --message "$message"
}

# Runs the validator over the last commit, the way the changelog gate runs it
# over a pull request's merge base and head.
expect_success() {
	local description="$1"
	shift

	if ! (cd "$fixture" && "$validator" HEAD^ HEAD "$@" >/dev/null 2>&1); then
		echo "expected validation to pass: $description" >&2
		(cd "$fixture" && "$validator" HEAD^ HEAD "$@") || true
		exit 1
	fi
}

expect_failure() {
	local description="$1"
	shift

	if (cd "$fixture" && "$validator" HEAD^ HEAD "$@" >/dev/null 2>&1); then
		echo "expected validation to fail: $description" >&2
		exit 1
	fi
}

fragment() {
	local path="$1"
	local project="$2"
	local kind="$3"

	write_file ".changes/unreleased/${path}" "project: ${project}
kind: ${kind}
body: An entry for ${project}."
}

# A minimal workspace: the validator reads the publishable packages from
# `cargo metadata`, and the project keys from `.changie.yaml`.
write_file Cargo.toml '[workspace]
members = ["zebrad", "zebra-example", "fixture-helper", "fixture-optional", "fixture-verification"]
resolver = "2"'
write_file zebrad/Cargo.toml '[package]
name = "zebrad"
version = "1.0.0"
edition = "2021"
[features]
default-release-binaries = []
optional-production = ["dep:fixture-optional"]
lightwalletd-grpc-tests = ["tonic-prost-build"]
[dependencies]
zebra-example = { path = "../zebra-example" }
fixture-helper = { path = "../fixture-helper" }
fixture-optional = { path = "../fixture-optional", optional = true }
tonic-prost-build = { package = "fixture-verification", path = "../fixture-verification", optional = true }'
write_file zebrad/src/main.rs 'fn main() {}'
write_file zebra-example/Cargo.toml '[package]
name = "zebra-example"
version = "2.0.0"
edition = "2021"'
write_file zebra-example/src/lib.rs '// A library.'
write_file fixture-helper/Cargo.toml '[package]
name = "fixture-helper"
version = "1.0.0"
edition = "2021"
publish = false
[features]
extra = []'
write_file fixture-helper/src/lib.rs '// A private dependency.'
write_file fixture-optional/Cargo.toml '[package]
name = "fixture-optional"
version = "1.0.0"
edition = "2021"
publish = false'
write_file fixture-optional/src/lib.rs '// A non-default production dependency.'
write_file fixture-verification/Cargo.toml '[package]
name = "fixture-verification"
version = "1.0.0"
edition = "2021"
publish = false'
write_file fixture-verification/src/lib.rs '// A verification-only dependency.'
write_file .changie.yaml 'changesDir: .changes
unreleasedDir: unreleased
projects:
    - label: zebrad
      key: zebrad
      changelog: CHANGELOG.md
    - label: zebra-example
      key: zebra-example
      changelog: zebra-example/CHANGELOG.md
kinds:
    - key: network-upgrade
      label: Network Upgrade
      auto: major
    - key: breaking
      label: Breaking Changes
      auto: major
    - label: Added
      auto: minor
    - label: Changed
      auto: minor
    - label: Removed
      auto: major'
write_file CHANGELOG.md '# Changelog'
write_file zebra-example/CHANGELOG.md '# Changelog'
cargo generate-lockfile --manifest-path "$fixture/Cargo.toml" --offline
commit_fixture base

# An invalid title fails whatever the diff contains.
write_file zebra-example/src/lib.rs '// Changed.'
commit_fixture non-conventional
expect_failure "non-conventional title" false feat false
expect_failure "disallowed type" true wip false

# Types that do not require an entry pass without a fragment.
expect_success "chore needs no fragment" true chore false
expect_success "docs needs no fragment" true docs false

# A code change in a package requires a fragment naming that package.
expect_failure "feat without a fragment" true feat false

fragment zebra-example-added.yaml zebra-example Added
commit_fixture with-fragment
expect_success "feat with a matching fragment" true feat false

# A fragment for a different project does not satisfy the changed package.
write_file zebra-example/src/lib.rs '// Changed again.'
fragment zebrad-added.yaml zebrad Added
commit_fixture wrong-project
expect_failure "fragment for another project" true feat false

# A breaking title needs a breaking fragment for the changed package.
write_file zebra-example/src/lib.rs '// Breaking change.'
fragment zebra-example-added-2.yaml zebra-example Added
commit_fixture breaking-title-without-breaking-fragment
expect_failure "breaking title with a non-breaking fragment" true feat true

write_file zebra-example/src/lib.rs '// Breaking change, declared.'
fragment zebra-example-breaking.yaml zebra-example breaking
commit_fixture breaking-declared
expect_success "breaking title with a breaking fragment" true feat true

# One breaking package is enough: the other changed packages keep their own kinds.
write_file zebra-example/src/lib.rs '// Breaking change in one of two packages.'
write_file zebrad/src/main.rs 'fn main() { /* log change */ }'
fragment zebra-example-breaking-3.yaml zebra-example breaking
fragment zebrad-added-3.yaml zebrad Added
commit_fixture breaking-one-of-two-packages
expect_success "breaking title with one breaking package of two" true feat true

# ... and the reverse: a breaking fragment needs the title marker, on any type.
write_file zebra-example/src/lib.rs '// Undeclared break.'
fragment zebra-example-breaking-2.yaml zebra-example breaking
commit_fixture breaking-undeclared
expect_failure "breaking fragment without a breaking title" true feat false
expect_failure "breaking fragment on a chore title" true chore false

# A zebrad network upgrade is a declared break, and no other package may use it.
remove_file .changes/unreleased/zebra-example-breaking-2.yaml
write_file zebrad/src/main.rs 'fn main() { /* network upgrade */ }'
fragment zebrad-network-upgrade.yaml zebrad network-upgrade
commit_fixture network-upgrade
expect_success "zebrad network upgrade with a breaking title" true feat true
expect_failure "zebrad network upgrade without a breaking title" true feat false

remove_file .changes/unreleased/zebrad-network-upgrade.yaml
write_file zebra-example/src/lib.rs '// Network upgrade in a library.'
fragment zebra-example-network-upgrade.yaml zebra-example network-upgrade
commit_fixture network-upgrade-outside-zebrad
expect_failure "network upgrade outside zebrad" true feat true

remove_file .changes/unreleased/zebra-example-network-upgrade.yaml

# Malformed fragments are rejected before they can reach a release.
write_file zebra-example/src/lib.rs '// Malformed fragment.'
write_file .changes/unreleased/no-body.yaml 'project: zebra-example
kind: Added'
commit_fixture malformed-fragment
expect_failure "fragment without a body" true feat false

remove_file .changes/unreleased/no-body.yaml
write_file zebra-example/src/lib.rs '// Unknown project.'
fragment typo.yaml zebra-exmaple Added
commit_fixture unknown-project
expect_failure "fragment naming an unknown project" true feat false

# A regenerated changelog is not a package change, so it needs no new fragment.
remove_file .changes/unreleased/typo.yaml
write_file zebra-example/CHANGELOG.md '# Changelog

## [2.0.1] - 2026-08-12

### Added

- An entry for zebra-example.'
commit_fixture regenerated-changelog
expect_success "changelog-only package change" true feat false

# Verification-only changes do not need package entries.
write_file zebra-example/src/tests.rs '// Unit tests.'
write_file zebra-example/src/module/tests.rs '// Nested unit tests.'
write_file zebra-example/src/module/tests/vectors.rs '// Test vectors.'
write_file zebra-example/tests/integration.rs '// Integration tests.'
write_file zebrad/benches/startup.rs '// Benchmark.'
write_file zebrad/README.md '# Node documentation'
commit_fixture verification-only
expect_success "verification and documentation need no fragment" true fix false

# A library's development dependency must not be attributed to the node.
write_file zebra-example/src/lib.rs 'pub fn entry() {}'
commit_fixture graph-baseline
write_file zebra-example/Cargo.toml '[package]
name = "zebra-example"
version = "2.0.0"
edition = "2021"
[dev-dependencies]
fixture-helper = { path = "../fixture-helper", features = ["extra"] }'
write_file zebra-example/src/lib.rs 'pub fn entry(_argument: u8) {}'
write_file zebrad/tests/config.rs '// Node configuration tests.'
cargo generate-lockfile --manifest-path "$fixture/Cargo.toml" --offline
fragment zebra-example-breaking-devdep.yaml zebra-example breaking
commit_fixture library-only-lockfile
expect_success "library-only lockfile update needs no operator entry" true fix true

# A changed production dependency still requires an operator entry.
write_file fixture-helper/Cargo.toml '[package]
name = "fixture-helper"
version = "1.1.0"
edition = "2021"
publish = false
[features]
extra = []'
cargo generate-lockfile --manifest-path "$fixture/Cargo.toml" --offline
commit_fixture production-lockfile
expect_failure "production dependency update without operator entry" true build false

write_file fixture-helper/Cargo.toml '[package]
name = "fixture-helper"
version = "1.2.0"
edition = "2021"
publish = false
[features]
extra = []'
cargo generate-lockfile --manifest-path "$fixture/Cargo.toml" --offline
fragment zebrad-dependency.yaml zebrad Added
commit_fixture production-lockfile-with-fragment
expect_success "production dependency update with operator entry" true build false

# Non-default production dependencies need entries; verification-only features do not.
write_file fixture-optional/Cargo.toml '[package]
name = "fixture-optional"
version = "1.1.0"
edition = "2021"
publish = false'
cargo generate-lockfile --manifest-path "$fixture/Cargo.toml" --offline
commit_fixture optional-production-lockfile
expect_failure "non-default production dependency update without operator entry" true build false

write_file fixture-optional/Cargo.toml '[package]
name = "fixture-optional"
version = "1.2.0"
edition = "2021"
publish = false'
cargo generate-lockfile --manifest-path "$fixture/Cargo.toml" --offline
fragment zebrad-optional-dependency.yaml zebrad Added
commit_fixture optional-production-lockfile-with-fragment
expect_success "non-default production dependency update with operator entry" true build false

write_file fixture-verification/Cargo.toml '[package]
name = "fixture-verification"
version = "1.1.0"
edition = "2021"
publish = false'
cargo generate-lockfile --manifest-path "$fixture/Cargo.toml" --offline
commit_fixture verification-feature-lockfile
expect_success "verification-only feature dependency needs no operator entry" true build false

# A breaking root manifest change needs a breaking fragment, but not for zebrad.
write_file Cargo.toml '[workspace]
members = ["zebrad", "zebra-example", "fixture-helper"]
resolver = "3"'
fragment zebrad-added-4.yaml zebrad Added
commit_fixture breaking-root-manifest-without-breaking-fragment
expect_failure "breaking root manifest without a breaking fragment" true build true

write_file Cargo.toml '[workspace]
members = ["zebrad", "zebra-example", "fixture-helper"]
resolver = "2"'
write_file zebra-example/src/lib.rs '// Breaking dependency bump.'
fragment zebrad-added-5.yaml zebrad Added
fragment zebra-example-breaking-4.yaml zebra-example breaking
commit_fixture breaking-root-manifest-with-library-break
expect_success "breaking root manifest with a library break" true build true

# Valid zebrad custom.Area and custom.Action pass.
write_file zebrad/src/main.rs 'fn main() { /* valid custom metadata */ }'
write_file .changes/unreleased/zebrad-custom-valid.yaml 'project: zebrad
kind: Changed
body: Renamed metric label.
custom:
  Area: observability
  Action: "If you alert on old_metric, update to new_metric."'
commit_fixture valid-custom-metadata
expect_success "zebrad fragment with valid Area and Action" true feat false

# Placeholder angle brackets in Action are permitted, and "If your ..." prefix works.
write_file zebrad/src/main.rs 'fn main() { /* placeholder brackets */ }'
write_file .changes/unreleased/zebrad-custom-placeholder.yaml "project: zebrad
kind: breaking
body: Changed RPC address flag.
custom:
  Area: rpc-grpc
  Action: 'If your scripts pass --old-addr <host:port>, switch to --listen-addr <host:port>.'"
commit_fixture valid-placeholder-action
expect_success "zebrad breaking fragment with valid Action and angle-bracket placeholder" true feat true

# Invalid Area value fails.
write_file zebrad/src/main.rs 'fn main() { /* bad area */ }'
write_file .changes/unreleased/zebrad-custom-bad-area.yaml 'project: zebrad
kind: Added
body: Added something.
custom:
  Area: unknown-area'
commit_fixture bad-custom-area
expect_failure "invalid custom.Area value" true feat false
remove_file .changes/unreleased/zebrad-custom-bad-area.yaml

# custom.Area or custom.Action on non-zebrad crate fails.
write_file zebra-example/src/lib.rs '// crate with custom.'
write_file .changes/unreleased/crate-custom-area.yaml 'project: zebra-example
kind: Added
body: Added crate API.
custom:
  Area: node'
commit_fixture crate-custom-area
expect_failure "custom.Area outside zebrad" true feat false
remove_file .changes/unreleased/crate-custom-area.yaml

# zebrad breaking or Removed fragment without custom.Action fails.
write_file zebrad/src/main.rs 'fn main() { /* breaking without action */ }'
fragment zebrad-breaking-no-action.yaml zebrad breaking
commit_fixture zebrad-breaking-missing-action
expect_failure "zebrad breaking fragment missing custom.Action" true feat true
remove_file .changes/unreleased/zebrad-breaking-no-action.yaml

write_file zebrad/src/main.rs 'fn main() { /* removed without action */ }'
fragment zebrad-removed-no-action.yaml zebrad Removed
commit_fixture zebrad-removed-missing-action
expect_failure "zebrad Removed fragment missing custom.Action" true feat false

# Adding Action on the Removed fragment fixes it.
write_file .changes/unreleased/zebrad-removed-no-action.yaml "project: zebrad
kind: Removed
body: Removed legacy option.
custom:
  Area: node
  Action: 'Before upgrading, remove legacy_option from zebrad.toml.'"
commit_fixture zebrad-removed-with-action
expect_success "zebrad Removed fragment with custom.Action" true feat true

# Overlong (> 300 chars) Action fails.
long_action="If you use this setting, $(printf 'a%.0s' {1..285})"
write_file zebrad/src/main.rs 'fn main() { /* long action */ }'
write_file .changes/unreleased/zebrad-action-long.yaml "project: zebrad
kind: Changed
body: Changed setting.
custom:
  Action: '${long_action}'"
commit_fixture overlong-custom-action
expect_failure "custom.Action exceeding 300 chars" true feat false
remove_file .changes/unreleased/zebrad-action-long.yaml

# Multi-line Action fails.
write_file zebrad/src/main.rs 'fn main() { /* multiline action */ }'
write_file .changes/unreleased/zebrad-action-multiline.yaml 'project: zebrad
kind: Changed
body: Changed setting.
custom:
  Action: >-
    If you use X, change it.'
commit_fixture multiline-custom-action
expect_failure "multi-line custom.Action" true feat false
remove_file .changes/unreleased/zebrad-action-multiline.yaml

# Non-conditional Action fails.
write_file zebrad/src/main.rs 'fn main() { /* non-conditional action */ }'
write_file .changes/unreleased/zebrad-action-imperative.yaml 'project: zebrad
kind: Changed
body: Changed setting.
custom:
  Action: "Updated metrics format."'
commit_fixture non-conditional-custom-action
expect_failure "non-conditional custom.Action" true feat false
remove_file .changes/unreleased/zebrad-action-imperative.yaml

# HTML tags and GFM alerts in Action fail.
write_file zebrad/src/main.rs 'fn main() { /* html action */ }'
write_file .changes/unreleased/zebrad-action-html.yaml 'project: zebrad
kind: Changed
body: Changed setting.
custom:
  Action: "If you upgrade, see <details>below</details>."'
commit_fixture html-custom-action
expect_failure "HTML in custom.Action" true feat false
remove_file .changes/unreleased/zebrad-action-html.yaml

write_file zebrad/src/main.rs 'fn main() { /* alert action */ }'
write_file .changes/unreleased/zebrad-action-alert.yaml 'project: zebrad
kind: Changed
body: Changed setting.
custom:
  Action: "If you upgrade, [!IMPORTANT] do X."'
commit_fixture alert-custom-action
expect_failure "GFM alert in custom.Action" true feat false
remove_file .changes/unreleased/zebrad-action-alert.yaml

# Operator-facing change without custom.Action emits non-blocking warning, then disappears with Action.
write_file zebrad/src/config.rs '// modified config'
fragment zebrad-config-no-action.yaml zebrad Added
commit_fixture config-without-action
warning_output="$(cd "$fixture" && "$validator" HEAD^ HEAD true feat false 2>&1)"
if [[ "$warning_output" != *"::warning title=Consider operator Action metadata::"* ]]; then
  echo "expected non-blocking ::warning when editing zebrad/src/config.rs without Action" >&2
  echo "$warning_output" >&2
  exit 1
fi

write_file zebrad/src/config.rs '// modified config with action'
write_file .changes/unreleased/zebrad-config-no-action.yaml 'project: zebrad
kind: Added
body: Added optional config key.
custom:
  Area: node
  Action: "If you want feature X, set x = true in zebrad.toml."'
commit_fixture config-with-action
clean_output="$(cd "$fixture" && "$validator" HEAD^ HEAD true feat false 2>&1)"
if [[ "$clean_output" == *"::warning"* ]]; then
  echo "expected no ::warning once custom.Action is provided" >&2
  echo "$clean_output" >&2
  exit 1
fi

# Flow mapping under custom: is validated (rejects invalid Area and library custom fields).
write_file zebrad/src/main.rs 'fn main() { /* flow mapping invalid area */ }'
write_file .changes/unreleased/zebrad-flow-bad-area.yaml 'project: zebrad
kind: Added
body: Added flow setting.
custom: {Area: invalid}'
commit_fixture flow-mapping-invalid-area
expect_failure "flow mapping with invalid custom.Area" true feat false
remove_file .changes/unreleased/zebrad-flow-bad-area.yaml

write_file zebra-example/src/lib.rs '// flow mapping on library.'
write_file .changes/unreleased/crate-flow-area.yaml 'project: zebra-example
kind: Added
body: Added flow crate API.
custom: {Area: node}'
commit_fixture flow-mapping-crate
expect_failure "flow mapping custom.Area outside zebrad" true feat false
remove_file .changes/unreleased/crate-flow-area.yaml

# Block scalar content under custom.Notes must never count as custom.Action.
write_file zebrad/src/main.rs 'fn main() { /* nested scalar decoy */ }'
write_file .changes/unreleased/zebrad-breaking-decoy.yaml 'project: zebrad
kind: breaking
body: Removed setting.
custom:
  Notes: |
    Action: If you use X, change it.'
commit_fixture breaking-decoy-notes
expect_failure "indented Action inside custom.Notes block scalar" true feat true
remove_file .changes/unreleased/zebrad-breaking-decoy.yaml

# Valid quoted scalars with trailing YAML comments pass while preserving '#' inside quotes.
write_file zebrad/src/main.rs 'fn main() { /* trailing comments */ }'
write_file .changes/unreleased/zebrad-trailing-comments.yaml "project: zebrad
kind: Changed
body: Updated node check.
custom:
  Area: 'node' # grouping
  Action: 'If you track issue #123, update node flags.' # migration"
commit_fixture valid-trailing-comments
expect_success "single-quoted Area and Action with trailing YAML comments" true feat false

# Unicode escape newline, Unicode escape HTML markup, and unsupported escapes all fail.
write_file zebrad/src/main.rs 'fn main() { /* unicode newline escape */ }'
write_file .changes/unreleased/zebrad-escape-newline.yaml 'project: zebrad
kind: Changed
body: Changed setting.
custom:
  Action: "If you use X, change it.\u000aMore text"'
commit_fixture escaped-newline-action
expect_failure "double-quoted Unicode newline escape in Action" true feat false
remove_file .changes/unreleased/zebrad-escape-newline.yaml

write_file zebrad/src/main.rs 'fn main() { /* unicode html escape */ }'
write_file .changes/unreleased/zebrad-escape-html.yaml 'project: zebrad
kind: Changed
body: Changed setting.
custom:
  Action: "If you use X, see \u003cdetails\u003ebelow\u003c/details\u003e."'
commit_fixture escaped-html-action
expect_failure "double-quoted Unicode HTML escape in Action" true feat false
remove_file .changes/unreleased/zebrad-escape-html.yaml

write_file zebrad/src/main.rs 'fn main() { /* unknown escape */ }'
write_file .changes/unreleased/zebrad-escape-bad.yaml 'project: zebrad
kind: Changed
body: Changed setting.
custom:
  Action: "If you use \q, change it."'
commit_fixture invalid-yaml-escape
expect_failure "unsupported YAML escape sequence in Action" true feat false
remove_file .changes/unreleased/zebrad-escape-bad.yaml

# Flow mapping preserves hashes inside quoted values and decodes escaped/quoted keys.
write_file zebrad/src/main.rs 'fn main() { /* flow quoted hash */ }'
write_file .changes/unreleased/zebrad-flow-hash.yaml "project: zebrad
kind: breaking
body: Changed flag.
custom: {Area: node, Action: 'If you track issue #123, update node flags.'} # comment"
commit_fixture flow-quoted-hash
expect_success "flow mapping with hash inside quoted Action and trailing comment" true feat true

write_file zebrad/src/main.rs 'fn main() { /* flow escaped key bad area */ }'
write_file .changes/unreleased/zebrad-flow-escaped-key.yaml 'project: zebrad
kind: Added
body: Added setting.
custom: {"\u0041rea": invalid}'
commit_fixture flow-escaped-key-invalid-area
expect_failure "flow mapping with escaped Area key and invalid value" true feat false
remove_file .changes/unreleased/zebrad-flow-escaped-key.yaml

write_file zebra-example/src/lib.rs '// flow escaped key crate.'
write_file .changes/unreleased/crate-flow-escaped-key.yaml 'project: zebra-example
kind: Added
body: Added crate API.
custom: {"\u0041rea": node}'
commit_fixture flow-escaped-key-crate
expect_failure "flow mapping with escaped Area key on library crate" true feat false
remove_file .changes/unreleased/crate-flow-escaped-key.yaml

# Block mapping decodes quoted keys for both required-Action and non-zebrad checks.
write_file zebrad/src/main.rs 'fn main() { /* quoted block Action key */ }'
write_file .changes/unreleased/zebrad-quoted-key-action.yaml "project: zebrad
kind: breaking
body: Removed option.
custom:
  'Action': 'If you use X, change it.'"
commit_fixture quoted-block-action-key
expect_success "breaking zebrad fragment with quoted Action key" true feat true

write_file zebra-example/src/lib.rs '// quoted block Area key crate.'
write_file .changes/unreleased/crate-quoted-key-area.yaml "project: zebra-example
kind: Added
body: Added crate API.
custom:
  'Area': node"
commit_fixture quoted-block-area-key-crate
expect_failure "quoted Area key on library crate" true feat false
remove_file .changes/unreleased/crate-quoted-key-area.yaml

# Wrapped single-quoted and double-quoted bodies containing escaped quotes validate and decode cleanly.
write_file zebrad/src/main.rs 'fn main() { /* wrapped single-quoted body */ }'
write_file .changes/unreleased/zebrad-wrapped-single-quote.yaml "project: zebrad
kind: Changed
body: 'Updated the node''s configuration:
  use the new key.'
custom:
  Area: node"
commit_fixture wrapped-single-quote-body
expect_success "wrapped single-quoted body with doubled apostrophe" true feat false

write_file zebrad/src/main.rs 'fn main() { /* wrapped double-quoted body */ }'
write_file .changes/unreleased/zebrad-wrapped-double-quote.yaml 'project: zebrad
kind: Fixed
body: "Updated \"quoted\" handling across
  multiple lines."
custom:
  Area: node'
commit_fixture wrapped-double-quote-body
expect_success "wrapped double-quoted body with escaped quote" true feat false

write_file zebrad/src/main.rs 'fn main() { /* invalid trailing quote junk */ }'
write_file .changes/unreleased/zebrad-trailing-quote-junk.yaml "project: zebrad
kind: Changed
body: 'foo' bar'
custom:
  Area: node"
commit_fixture trailing-quote-junk
expect_failure "invalid trailing characters after closing single quote" true feat false
remove_file .changes/unreleased/zebrad-trailing-quote-junk.yaml

write_file zebrad/src/main.rs 'fn main() { /* wrapped plain URL body */ }'
write_file .changes/unreleased/zebrad-wrapped-plain-url.yaml 'project: zebrad
kind: Changed
body: Updated the endpoint to
  https://example.com/rpc.
custom:
  Area: rpc-grpc'
commit_fixture wrapped-plain-url-body
expect_success "wrapped plain body containing a URL with colon" true feat false

# Void HTML tags (<input>, <wbr>) fail Action validation while placeholders (<host:port>) pass.
write_file zebrad/src/main.rs 'fn main() { /* void html input */ }'
write_file .changes/unreleased/zebrad-action-input.yaml 'project: zebrad
kind: Changed
body: Changed setting.
custom:
  Action: "If you upgrade, remove <input type=text> from templates."'
commit_fixture void-html-input-action
expect_failure "HTML <input> void tag in custom.Action" true feat false
remove_file .changes/unreleased/zebrad-action-input.yaml

write_file zebrad/src/main.rs 'fn main() { /* void html wbr */ }'
write_file .changes/unreleased/zebrad-action-wbr.yaml 'project: zebrad
kind: Changed
body: Changed setting.
custom:
  Action: "If you upgrade, remove <wbr> from templates."'
commit_fixture void-html-wbr-action
expect_failure "HTML <wbr> void tag in custom.Action" true feat false
remove_file .changes/unreleased/zebrad-action-wbr.yaml

# Flow mapping with apostrophe inside a plain value succeeds.
write_file zebrad/src/main.rs 'fn main() { /* flow apostrophe */ }'
write_file .changes/unreleased/zebrad-flow-apostrophe.yaml "project: zebrad
kind: Changed
body: Updated RPC.
custom: {Area: node, Action: If you use zebrad's RPC then update your scripts.}"
commit_fixture flow-plain-apostrophe
expect_success "flow mapping with apostrophe in plain scalar" true feat false

# Indented comment-only line under a one-line Action or Area does not trigger multiline failure.
write_file zebrad/src/main.rs 'fn main() { /* indented comment under action */ }'
write_file .changes/unreleased/zebrad-indented-comment.yaml 'project: zebrad
kind: Changed
body: Updated node config.
custom:
  Area: node
    # comment indented further than Area
  Action: If you pass --old, remove it.
    # comment indented further than Action'
commit_fixture indented-comment-under-action
expect_success "indented comment line under one-line Area/Action" true feat false

# Subdirectory config module (src/config/*.rs) emits operator Action warning when Action is omitted.
write_file zebra-rpc/src/config/rpc.rs '// modified rpc config module'
fragment zebrad-rpc-config-no-action.yaml zebrad Added
commit_fixture rpc-config-subdir-no-action
warning_out="$(cd "$fixture" && "$validator" HEAD^ HEAD true feat false 2>&1)"
if ! printf '%s\n' "$warning_out" | grep -qF "Consider operator Action metadata"; then
	echo "expected warning for src/config/rpc.rs without custom.Action" >&2
	exit 1
fi

python3 - "${repository_root}/.github/scripts" <<'PY'
import sys
sys.path.insert(0, sys.argv[1])
from changie_yaml import parse_changie_fragment

# Verify standard YAML forms (quoted scalars, flow mappings, comments, UTF-8 BOM)
# and contract rejections (duplicate keys, multi-document streams, non-mapping roots).
parsed = parse_changie_fragment(
    "\ufeffproject: zebrad # comment\nkind: Changed\n"
    "body: 'Updated the node''s config.'\n"
    'custom: {"Area":"node","Action":"If you use --old, remove it."}\n'
)
assert parsed["project"] == "zebrad"
assert parsed["kind"] == "Changed"
assert parsed["body"] == "Updated the node's config."
assert parsed["custom"] == {"Area": "node", "Action": "If you use --old, remove it."}

for bad_yaml in (
    "project: zebrad\nproject: zebrad\nkind: Fixed\nbody: Duplicate.\n",
    "---\nproject: zebrad\nkind: Changed\nbody: First.\n---\nproject: zebrad\nkind: Fixed\nbody: Second.\n",
    "[project, zebrad]\n",
    "project: zebrad\nkind: !!binary UmVtb3ZlZA==\nbody: Tagged scalar.\n",
):
    try:
        parse_changie_fragment(bad_yaml)
    except ValueError:
        pass
    else:
        raise AssertionError(f"expected ValueError for invalid fragment YAML: {bad_yaml!r}")

from changie_yaml import parse_changie_fragment_with_meta
for esc in (r"\r", r"\N", r"\L", r"\P"):
    _, multiline_custom = parse_changie_fragment_with_meta(
        f'project: zebrad\nkind: Changed\nbody: X.\ncustom:\n  Area: node\n  Action: "If you use --old, remove it.{esc}Then restart."\n'
    )
    assert "Action" in multiline_custom, f"expected {esc} in Action to be flagged multiline"
PY

echo "All PR changelog validator tests passed."
