#!/usr/bin/env bash

set -euo pipefail

repository_root="$(git rev-parse --show-toplevel)"
scripts="${repository_root}/.github/scripts"
sync_script="${scripts}/sync-amended-release-notes.sh"
extractor="${scripts}/extract-release-record.py"
renderer="${scripts}/render-release-notes.py"

temporary_root="$(mktemp -d)"
origin_repo="${temporary_root}/origin.git"
work_repo="${temporary_root}/main-source"
release_repo="${temporary_root}/release-source"
other_repo="${temporary_root}/other-source"
trap 'rm -rf "${temporary_root}"' EXIT

git init --bare --quiet "${origin_repo}"
git clone --quiet "${origin_repo}" "${work_repo}"
git -C "${work_repo}" checkout -b main --quiet
git -C "${work_repo}" config user.email release-notes@example.com
git -C "${work_repo}" config user.name "Release Notes Test"

write_repo_file() {
  local root="$1"
  local rel="$2"
  local content="$3"
  mkdir -p "$(dirname "${root}/${rel}")"
  printf '%s\n' "${content}" > "${root}/${rel}"
}

commit_main() {
  git -C "${work_repo}" add --all
  git -C "${work_repo}" commit --quiet --allow-empty --message "$1"
}

# Copy scripts needed by sync-amended-release-notes.sh into the fixture repo.
mkdir -p "${work_repo}/.github/scripts"
cp "${sync_script}" \
   "${extractor}" \
   "${renderer}" \
   "${scripts}/release_notes_model.py" \
   "${scripts}/release_notes_lint.py" \
   "${scripts}/changie_yaml.py" \
   "${work_repo}/.github/scripts/"
chmod +x "${work_repo}/.github/scripts/sync-amended-release-notes.sh"

write_repo_file "${work_repo}" zebrad/Cargo.toml '[package]
name = "zebrad"
version = "7.3.0"'
write_repo_file "${work_repo}" zebrad/src/components/sync/end_of_support.rs 'pub const ESTIMATED_RELEASE_HEIGHT: u32 = 3_700_000;
pub const EOS_PANIC_AFTER: u32 = 24;
pub const EOS_WARN_AFTER: u32 = EOS_PANIC_AFTER - 4;'
write_repo_file "${work_repo}" zebra-state/src/constants.rs 'const DATABASE_FORMAT_VERSION: u64 = 29;
const DATABASE_FORMAT_MINOR_VERSION: u64 = 0;
const DATABASE_FORMAT_PATCH_VERSION: u64 = 0;'
write_repo_file "${work_repo}" .changes/unreleased/zebrad-Security-1.yaml 'project: zebrad
kind: Security
body: Fixed critical peer sync stall (GHSA-1111-2222-3333).'
commit_main 'base release input'
git -C "${work_repo}" tag -a v7.3.0 -m v7.3.0

# Create Release PR merge commit (target_sha) with approved embargoed release notes.
rec_rel=".github/release-notes/zebrad/v7.4.0.json"
notes_rel=".github/release-notes/zebrad.md"
(
  cd "${work_repo}"
  python3 .github/scripts/extract-release-record.py \
    --base-rev HEAD \
    --target-rev WORKTREE \
    --version 7.4.0 \
    --release-date 2026-12-02 \
    --embargoed \
    --output "${rec_rel}"
)
python3 - "${work_repo}/${rec_rel}" <<'PY'
import json, pathlib, sys
p = pathlib.Path(sys.argv[1])
rec = json.loads(p.read_text())
rec["drop_in_verified"] = True
rec["open_checks"] = []
p.write_text(json.dumps(rec, indent=2) + "\n")
PY
(
  cd "${work_repo}"
  python3 .github/scripts/render-release-notes.py \
    --record "${rec_rel}" \
    --expected-version 7.4.0 \
    --github-out "${notes_rel}"
  python3 .github/scripts/render-release-notes.py \
    --record "${rec_rel}" \
    --expected-version 7.4.0 \
    --github-out "${notes_rel}" \
    --check --strict
)
commit_main 'chore: release zebrad v7.4.0'
target_sha="$(git -C "${work_repo}" rev-parse HEAD)"
git -C "${work_repo}" push --quiet origin main

# Check out immutable release-source at target_sha (matching release.yml).
git clone --quiet "${origin_repo}" "${release_repo}"
git -C "${release_repo}" checkout --quiet "${target_sha}"

# 1. Unrelated commit on main after release: resume must report amended=false.
write_repo_file "${work_repo}" README.md '# Unrelated docs update'
commit_main 'docs: update readme'
gh_out="${temporary_root}/out-1.txt"
body_1="${temporary_root}/body-1.md"
: > "${gh_out}"
GITHUB_OUTPUT="${gh_out}" \
  "${work_repo}/.github/scripts/sync-amended-release-notes.sh" \
    "${release_repo}" "${work_repo}" "${target_sha}" 7.4.0 "${body_1}" >/dev/null
grep -qxF "amended=false" "${gh_out}"
if [[ -e "${body_1}" ]]; then
  echo "expected unamended resume not to emit a release body file" >&2
  exit 1
fi

# 2. Amend-then-resume: attach blog.url + lift security embargo on main.
python3 - "${work_repo}/${rec_rel}" <<'PY'
import json, pathlib, sys
p = pathlib.Path(sys.argv[1])
rec = json.loads(p.read_text())
rec["embargoed"] = False
rec["blog"] = {"url": "https://zfnd.org/zebra-7-4-0/"}
rec["entries"][0]["body"] = "Fixed critical peer sync stall (GHSA-1111-2222-3333)."
rec["entries"][0]["ghsas"] = ["GHSA-1111-2222-3333"]
p.write_text(json.dumps(rec, indent=2) + "\n")
PY
commit_main 'docs(release): publish v7.4.0 blog link and lift embargo'

# Simulate cargo-release finalize resetting live GitHub Release notes to target_sha.
live_release="${temporary_root}/live-release.md"
sed -n '3,$p' "${release_repo}/${notes_rel}" > "${live_release}"
if grep -qF "GHSA-1111-2222-3333" "${live_release}"; then
  echo "expected target_sha release notes to be embargoed before resume sync" >&2
  exit 1
fi

gh_out="${temporary_root}/out-2.txt"
body_2="${temporary_root}/body-2.md"
: > "${gh_out}"
GITHUB_OUTPUT="${gh_out}" \
  "${work_repo}/.github/scripts/sync-amended-release-notes.sh" \
    "${release_repo}" "${work_repo}" "${target_sha}" 7.4.0 "${body_2}" >/dev/null
grep -qxF "amended=true" "${gh_out}"
grep -qxF "body_path=${body_2}" "${gh_out}"
cp "${body_2}" "${live_release}"

grep -qF "https://zfnd.org/zebra-7-4-0/" "${live_release}"
grep -qF "GHSA-1111-2222-3333" "${live_release}"
if grep -qF "Details withheld under coordinated disclosure embargo" "${live_release}"; then
  echo "expected resumed release notes to reflect lifted embargo from main" >&2
  exit 1
fi

# 3. Unapproved amendment on main must fail loudly instead of publishing unreviewed notes.
python3 - "${work_repo}/${rec_rel}" <<'PY'
import json, pathlib, sys
p = pathlib.Path(sys.argv[1])
rec = json.loads(p.read_text())
rec["open_checks"] = ["Pending review"]
p.write_text(json.dumps(rec, indent=2) + "\n")
PY
commit_main 'wip: unapproved release record'
if "${work_repo}/.github/scripts/sync-amended-release-notes.sh" \
  "${release_repo}" "${work_repo}" "${target_sha}" 7.4.0 "${temporary_root}/body-3.md" 2>/dev/null; then
  echo "expected unapproved record on main to fail sync-amended-release-notes.sh" >&2
  exit 1
fi

# 4. Historical version with no JSON record on main exits 0 with amended=false.
gh_out="${temporary_root}/out-4.txt"
: > "${gh_out}"
GITHUB_OUTPUT="${gh_out}" \
  "${work_repo}/.github/scripts/sync-amended-release-notes.sh" \
    "${release_repo}" "${work_repo}" "${target_sha}" 7.3.0 "${temporary_root}/body-4.md" >/dev/null
grep -qxF "amended=false" "${gh_out}"

# 5. Non-ancestor target_sha must fail loudly.
git clone --quiet "${origin_repo}" "${other_repo}"
git -C "${other_repo}" checkout --orphan unrelated --quiet
git -C "${other_repo}" config user.email release-notes@example.com
git -C "${other_repo}" config user.name "Release Notes Test"
write_repo_file "${other_repo}" dummy.txt "unrelated"
git -C "${other_repo}" add dummy.txt
git -C "${other_repo}" commit --quiet -m "unrelated root"
bad_sha="$(git -C "${other_repo}" rev-parse HEAD)"
git -C "${work_repo}" fetch --quiet "${other_repo}" unrelated
if "${work_repo}/.github/scripts/sync-amended-release-notes.sh" \
  "${release_repo}" "${work_repo}" "${bad_sha}" 7.4.0 "${temporary_root}/body-5.md" 2>/dev/null; then
  echo "expected non-ancestor target_sha to fail sync-amended-release-notes.sh" >&2
  exit 1
fi

echo "All resumed amended release-notes sync tests passed."
