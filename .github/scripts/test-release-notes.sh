#!/usr/bin/env bash

set -euo pipefail

repository_root="$(git rev-parse --show-toplevel)"
scripts="${repository_root}/.github/scripts"
extractor="${scripts}/extract-release-record.py"
renderer="${scripts}/render-release-notes.py"
example="${scripts}/example-v7.2.0-release-notes.sh"

temporary_root="$(mktemp -d)"
fixture="${temporary_root}/repository"
trap 'rm -rf "$temporary_root"' EXIT

mkdir -p "$fixture"
git -C "$fixture" init --quiet
git -C "$fixture" config user.email release-notes@example.com
git -C "$fixture" config user.name "Release Notes Test"

write_file() {
  mkdir -p "$(dirname "${fixture}/$1")"
  printf '%s\n' "$2" > "${fixture}/$1"
}

commit_fixture() {
  git -C "$fixture" add --all
  git -C "$fixture" commit --quiet --allow-empty --message "$1"
}

# Minimal repo state matching extract-release-record.py expectations.
write_file .changie.yaml 'projects:
    - key: zebrad
    - key: zebra-chain'
write_file zebrad/Cargo.toml '[package]
name = "zebrad"
version = "7.3.0"'
write_file zebra-chain/Cargo.toml '[package]
name = "zebra-chain"
version = "17.0.0"'
write_file zebrad/src/components/sync/end_of_support.rs 'pub const ESTIMATED_RELEASE_HEIGHT: u32 = 3_700_000;
pub const EOS_PANIC_AFTER: u32 = 24;
pub const EOS_WARN_AFTER: u32 = EOS_PANIC_AFTER - 4;'
write_file zebra-state/src/constants.rs 'const DATABASE_FORMAT_VERSION: u64 = 29;
const DATABASE_FORMAT_MINOR_VERSION: u64 = 0;
const DATABASE_FORMAT_PATCH_VERSION: u64 = 0;'
write_file .changes/unreleased/zebrad-breaking-1.yaml "project: zebrad
kind: breaking
body: 'Removed \`--old-flag\`; don''t pass it ([#100](https://github.com/ZcashFoundation/zebra/pull/100)).'
time: 2026-12-01T00:00:00Z
custom:
  Area: node
  Action: 'If you pass \`--old-flag\`, remove it before starting \`zebrad\`.'"
write_file .changes/unreleased/zebrad-Changed-2.yaml 'project: zebrad
kind: Changed
body: >-
  Adjusted mempool limit across multiple
  folded lines for throughput.
time: 2026-12-01T00:01:00Z
custom:
  Area: network-mempool'
write_file .changes/unreleased/zebrad-Fixed-3.yaml 'project: zebrad
kind: Fixed
body: "Fixed escaped quote \"bug\" in RPC parser."
time: 2026-12-01T00:02:00Z
custom:
  Area: rpc-grpc'
write_file .changes/unreleased/zebrad-Added-dependencies.yaml 'project: zebrad
kind: Changed
body: Updated the following local packages: zebra-chain'
commit_fixture base
git -C "$fixture" tag -a v7.3.0 -m v7.3.0

# 1. Verify stdlib YAML parser handles all YAML scalar styles and strict escapes.
python3 - "${scripts}" <<'PY'
import sys
sys.path.insert(0, sys.argv[1])
from changie_yaml import parse_changie_fragment

sample = """project: zebrad
kind: Changed
body: |
  Line one.
  Line two.
custom:
  Area: rpc-grpc
  Notice: "Double-quoted \\u0061 notice"
"""
parsed = parse_changie_fragment(sample)
assert parsed["project"] == "zebrad"
assert parsed["body"] == "Line one.\nLine two.\n"
assert parsed["custom"]["Area"] == "rpc-grpc"
assert parsed["custom"]["Notice"] == "Double-quoted a notice"

try:
    parse_changie_fragment('project: zebrad\nkind: Changed\nbody: "bad \\q escape"\n')
except ValueError:
    pass
else:
    raise AssertionError("expected ValueError on unknown escape \\q")
PY

# 2. Extract raw record and verify deterministic extraction, cascade filter, and strict failure when open_checks remain.
record="${fixture}/.github/release-notes/zebrad/v7.3.1.json"
github_md="${fixture}/.github/release-notes/zebrad.md"
blog_md="${fixture}/.github/release-notes/zebrad/v7.3.1.blog.md"
printf 'zebrad\t7.3.1\nzebra-chain\t17.1.0\n' > "${temporary_root}/releases.tsv"

(
  cd "$fixture"
  python3 "$extractor" \
    --base-rev HEAD \
    --target-rev WORKTREE \
    --version 7.3.1 \
    --releases-tsv "${temporary_root}/releases.tsv" \
    --release-date 2026-12-02 \
    --output "$record"
  python3 "$renderer" --record "$record" --github-out "$github_md" --blog-out "$blog_md"
)

grep -qF "# Zebra 7.3.1" "$github_md"
grep -qF "If you pass \`--old-flag\`" "$github_md"
grep -qF "If you pass \`--old-flag\`" "$blog_md"
if grep -qF "Updated the following local packages" "$github_md"; then
  echo "expected auto dependency cascade entry to be filtered from operator notes" >&2
  exit 1
fi
if python3 "$renderer" --record "$record" --github-out "$github_md" --check --strict 2>/dev/null; then
  echo "expected --check --strict to fail while open_checks is non-empty" >&2
  exit 1
fi

# 3. Approve record, verify --check --strict passes, and confirm idempotent re-extraction keeps edits + open_checks: [].
python3 - "$record" <<'PY'
import json, pathlib, sys
p = pathlib.Path(sys.argv[1])
rec = json.loads(p.read_text())
rec["summary"] = "Zebra `v7.3.1` removes `--old-flag` and improves mempool throughput."
rec["open_checks"] = []
p.write_text(json.dumps(rec, indent=2) + "\n")
PY
cp "$record" "${temporary_root}/approved.json"
(
  cd "$fixture"
  python3 "$renderer" --record "$record" --github-out "$github_md" --blog-out "$blog_md"
  python3 "$renderer" --record "$record" --github-out "$github_md" --blog-out "$blog_md" --check --strict
  python3 "$extractor" \
    --base-rev HEAD \
    --target-rev WORKTREE \
    --version 7.3.1 \
    --releases-tsv "${temporary_root}/releases.tsv" \
    --release-date 2026-12-02 \
    --output "$record"
)
diff -u "${temporary_root}/approved.json" "$record"

# Adding, editing, or removing fragments, or changing EOS constants, must reopen open_checks.
write_file .changes/unreleased/zebrad-Added-4.yaml 'project: zebrad
kind: Added
body: Added metric foo.'
commit_fixture 'add fragment 4'
(
  cd "$fixture"
  python3 "$extractor" \
    --base-rev HEAD \
    --target-rev WORKTREE \
    --version 7.3.1 \
    --releases-tsv "${temporary_root}/releases.tsv" \
    --release-date 2026-12-02 \
    --output "$record"
)
python3 - "$record" <<'PY'
import json, pathlib, sys
p = pathlib.Path(sys.argv[1])
rec = json.loads(p.read_text())
assert any("zebrad-Added-4" in c for c in rec["open_checks"]), rec["open_checks"]
rec["open_checks"] = []
p.write_text(json.dumps(rec, indent=2) + "\n")
PY

write_file .changes/unreleased/zebrad-Added-4.yaml 'project: zebrad
kind: Added
body: Added metric bar instead of foo.'
commit_fixture 'edit fragment 4'
(
  cd "$fixture"
  python3 "$extractor" --base-rev HEAD --target-rev WORKTREE --version 7.3.1 --output "$record"
)
python3 - "$record" <<'PY'
import json, pathlib, sys
p = pathlib.Path(sys.argv[1])
rec = json.loads(p.read_text())
assert any("edited fragments" in c and "zebrad-Added-4" in c for c in rec["open_checks"]), rec["open_checks"]
rec["open_checks"] = []
p.write_text(json.dumps(rec, indent=2) + "\n")
PY

rm -f "${fixture}/.changes/unreleased/zebrad-Added-4.yaml"
write_file zebrad/src/components/sync/end_of_support.rs 'pub const ESTIMATED_RELEASE_HEIGHT: u32 = 3_750_000;
pub const EOS_PANIC_AFTER: u32 = 24;
pub const EOS_WARN_AFTER: u32 = EOS_PANIC_AFTER - 4;'
commit_fixture 'remove fragment 4 and bump release height'
(
  cd "$fixture"
  python3 "$extractor" --base-rev HEAD --target-rev WORKTREE --version 7.3.1 --output "$record"
)
python3 - "$record" <<'PY'
import json, pathlib, sys
p = pathlib.Path(sys.argv[1])
rec = json.loads(p.read_text())
checks = "\n".join(rec["open_checks"])
assert "removed fragments" in checks and "zebrad-Added-4" in checks, rec["open_checks"]
assert "EOS support deadlines" in checks, rec["open_checks"]
rec["open_checks"] = []
p.write_text(json.dumps(rec, indent=2) + "\n")
PY

# Unchanged overlay with open_checks: [] must not erase newly reopened fragment checks.
printf '{"open_checks": []}\n' > "${temporary_root}/approved-overlay.json"
write_file .changes/unreleased/zebrad-Added-5.yaml 'project: zebrad
kind: Added
body: Added metric baz.'
commit_fixture 'add fragment 5 with overlay present'
(
  cd "$fixture"
  python3 "$extractor" --base-rev HEAD --target-rev WORKTREE --version 7.3.1 --overlay "${temporary_root}/approved-overlay.json" --output "$record"
)
python3 - "$record" <<'PY'
import json, pathlib, sys
rec = json.loads(pathlib.Path(sys.argv[1]).read_text())
assert any("zebrad-Added-5" in c for c in rec["open_checks"]), rec["open_checks"]
PY
rm -f "${fixture}/.changes/unreleased/zebrad-Added-5.yaml"

# 4. Verify drop_in_verified guard on zero-action release.
write_file .changes/unreleased/zebrad-Fixed-only.yaml 'project: zebrad
kind: Fixed
body: Fixed internal edge case.'
rm -f "${fixture}/.changes/unreleased/zebrad-breaking-1.yaml" \
      "${fixture}/.changes/unreleased/zebrad-Changed-2.yaml" \
      "${fixture}/.changes/unreleased/zebrad-Fixed-3.yaml" \
      "${fixture}/.changes/unreleased/zebrad-Added-4.yaml"
commit_fixture dropin-base
dropin_rec="${temporary_root}/dropin.json"
dropin_md="${temporary_root}/dropin.md"
(
  cd "$fixture"
  python3 "$extractor" --base-rev HEAD --target-rev WORKTREE --version 7.3.2 --output "$dropin_rec"
  python3 "$renderer" --record "$dropin_rec" --github-out "$dropin_md"
)
if grep -qF "Confirmed drop-in" "$dropin_md"; then
  echo "expected drop_in_verified: false not to emit Confirmed drop-in claim" >&2
  exit 1
fi
python3 - "$dropin_rec" <<'PY'
import json, pathlib, sys
p = pathlib.Path(sys.argv[1])
r = json.loads(p.read_text())
r["drop_in_verified"] = True
r["open_checks"] = []
p.write_text(json.dumps(r, indent=2) + "\n")
PY
python3 "$renderer" --record "$dropin_rec" --github-out "$dropin_md"
grep -qF "Confirmed drop-in" "$dropin_md"
python3 "$renderer" --record "$dropin_rec" --github-out "$dropin_md" --check --strict

# 5. Verify --embargoed sanitizes public JSON and rejects leaks into curated fields/outputs.
write_file .changes/unreleased/zebrad-Security-1.yaml 'project: zebrad
kind: Security
body: Fixed critical peer stall (GHSA-1111-2222-3333).'
commit_fixture security-base
sec_rec="${temporary_root}/sec.json"
sec_md="${temporary_root}/sec.md"
sec_blog="${temporary_root}/sec.blog.md"
(
  cd "$fixture"
  python3 "$extractor" --base-rev HEAD --target-rev WORKTREE --version 7.3.3 --embargoed --output "$sec_rec"
)
if grep -qE "GHSA-1111-2222-3333|Fixed critical peer stall" "$sec_rec"; then
  echo "expected --embargoed extractor to scrub raw Security body and GHSA IDs from record JSON" >&2
  exit 1
fi
printf '{"summary": "Fixed critical peer stall without bullet."}\n' > "${temporary_root}/leak-overlay.json"
if (
  cd "$fixture"
  python3 "$extractor" --base-rev HEAD --target-rev WORKTREE --version 7.3.3 --embargoed --overlay "${temporary_root}/leak-overlay.json" --output "${temporary_root}/sec-leak.json" 2>/dev/null
); then
  echo "expected --embargoed extractor to reject unbulleted raw Security body in summary" >&2
  exit 1
fi
printf '{"entry_overrides": {"zebrad-Security-1": {"ghsas": ["GHSA-9999-8888-7777"]}}}\n' > "${temporary_root}/override-leak.json"
if (
  cd "$fixture"
  python3 "$extractor" --base-rev HEAD --target-rev WORKTREE --version 7.3.3 --embargoed --overlay "${temporary_root}/override-leak.json" --output "${temporary_root}/sec-override-leak.json" 2>/dev/null
); then
  echo "expected --embargoed extractor to reject entry_overrides[*].ghsas" >&2
  exit 1
fi
printf '{"open_checks": ["Confirm GHSA-1111-2222-3333 is public"]}\n' > "${temporary_root}/open-check-ghsa-leak.json"
if (
  cd "$fixture"
  python3 "$extractor" --base-rev HEAD --target-rev WORKTREE --version 7.3.3 --embargoed --overlay "${temporary_root}/open-check-ghsa-leak.json" --output "${temporary_root}/sec-check-ghsa-leak.json" 2>/dev/null
); then
  echo "expected --embargoed extractor to reject GHSA-* in open_checks" >&2
  exit 1
fi
printf '{"open_checks": ["Review Fixed critical peer stall"]}\n' > "${temporary_root}/open-check-body-leak.json"
if (
  cd "$fixture"
  python3 "$extractor" --base-rev HEAD --target-rev WORKTREE --version 7.3.3 --embargoed --overlay "${temporary_root}/open-check-body-leak.json" --output "${temporary_root}/sec-check-body-leak.json" 2>/dev/null
); then
  echo "expected --embargoed extractor to reject raw Security body in open_checks" >&2
  exit 1
fi
python3 - "$sec_rec" <<'PY'
import json, pathlib, sys
p = pathlib.Path(sys.argv[1])
r = json.loads(p.read_text())
r["drop_in_verified"] = True
r["open_checks"] = []
p.write_text(json.dumps(r, indent=2) + "\n")
PY
python3 "$renderer" --record "$sec_rec" --github-out "$sec_md" --blog-out "$sec_blog"
if grep -qE "GHSA-1111-2222-3333|Fixed critical peer stall" "$sec_md" "$sec_blog"; then
  echo "expected embargoed security release to withhold GHSA and details" >&2
  exit 1
fi
python3 "$renderer" --record "$sec_rec" --github-out "$sec_md" --blog-out "$sec_blog" --check --strict

# 6. Negative GFM/lint, blog, version-mismatch, override-GHSA, and piecewise NU7 EOS checks.
python3 - "${scripts}" "$dropin_rec" "$dropin_md" "$sec_rec" "$sec_blog" <<'PY'
import json, pathlib, sys
sys.path.insert(0, sys.argv[1])
from release_notes_lint import lint_blog_notes, lint_release_notes
from release_notes_model import estimate_height_after_days, extract_activation_schedule, sha256_short
from importlib.machinery import SourceFileLoader

render_mod = SourceFileLoader("render_notes", str(pathlib.Path(sys.argv[1]) / "render-release-notes.py")).load_module()

rec = json.loads(pathlib.Path(sys.argv[2]).read_text())
valid = pathlib.Path(sys.argv[3]).read_text()
assert lint_release_notes(valid, rec, strict=True) == []

sec_rec = json.loads(pathlib.Path(sys.argv[4]).read_text())
sec_md = pathlib.Path(sys.argv[4]).with_name("sec.md").read_text()
sec_blog = pathlib.Path(sys.argv[5]).read_text()
assert lint_blog_notes(sec_blog, sec_rec) == []
assert lint_blog_notes(sec_blog + "\nLeaked GHSA-1111-2222-3333.\n", sec_rec)
sec_override_rec = json.loads(json.dumps(sec_rec))
sec_override_rec["entry_overrides"] = {"zebrad-Security-1": {"ghsas": ["GHSA-9999-8888-7777"]}}
assert lint_release_notes(sec_md, sec_override_rec, strict=True)
sec_check_rec = json.loads(json.dumps(sec_rec))
sec_check_rec["open_checks"] = ["Confirm GHSA-1111-2222-3333 is public"]
assert lint_release_notes(sec_md, sec_check_rec, strict=False)

# Contradictory drop-in claim with actions must fail regardless of drop_in_verified.
for verified in (False, True):
    contra_rec = json.loads(json.dumps(rec))
    contra_rec["summary"] = "Confirmed drop-in."
    contra_rec["drop_in_verified"] = verified
    contra_rec["open_checks"] = []
    contra_rec["release_actions"] = [{"tier": "Breaking", "text": "If you use --old, remove it."}]
    contra_sha = sha256_short(json.dumps(contra_rec, sort_keys=True).encode("utf-8"))
    contra_md = render_mod.render_github(contra_rec, contra_sha)
    contra_blog = render_mod.render_blog_skeleton(contra_rec)
    assert lint_release_notes(contra_md, contra_rec, strict=True), f"expected GitHub lint error for verified={verified}"
    assert lint_blog_notes(contra_blog, contra_rec), f"expected blog lint error for verified={verified}"

# Duplicate action text must retain Breaking priority over earlier Action Required.
prio_rec = json.loads(json.dumps(rec))
prio_rec["drop_in_verified"] = False
prio_rec["open_checks"] = []
prio_rec["entries"][0]["action"] = "If you run Prometheus, update histogram queries."
prio_rec["release_actions"] = [{"tier": "Breaking", "text": "If you run Prometheus, update histogram queries."}]
prio_sha = sha256_short(json.dumps(prio_rec, sort_keys=True).encode("utf-8"))
prio_md = render_mod.render_github(prio_rec, prio_sha)
prio_blog = render_mod.render_blog_skeleton(prio_rec)
for rendered in (prio_md, prio_blog):
    assert "**[Breaking]** If you run Prometheus, update histogram queries." in rendered
    assert "**[Action Required]** If you run Prometheus, update histogram queries." not in rendered

# Exact piecewise NU7 spacing schedule (Blossom=653_600 -> 75s, NU7=3_543_405 -> 25s).
constants_src = """
pub mod mainnet {
    pub const BLOSSOM: Height = Height(653_600);
    pub const NU7: Height = Height(3_543_405);
}
"""
nu_src = """
const PRE_BLOSSOM_POW_TARGET_SPACING: i64 = 150;
const POST_BLOSSOM_POW_TARGET_SPACING: i64 = 75;
const POST_NU7_POW_TARGET_SPACING: i64 = 25;
impl NetworkUpgrade {
    pub fn target_spacings(network: &Network) -> impl Iterator<Item = (NetworkUpgrade, Duration)> {
        [
            (NetworkUpgrade::Genesis, PRE_BLOSSOM_POW_TARGET_SPACING),
            (NetworkUpgrade::Blossom, POST_BLOSSOM_POW_TARGET_SPACING),
            (NetworkUpgrade::Nu7, POST_NU7_POW_TARGET_SPACING),
        ].into_iter()
    }
}
"""
sched = extract_activation_schedule(constants_src, nu_src)
assert estimate_height_after_days(3_526_000, 56, sched) == (3_684_728, 3456)
assert estimate_height_after_days(3_550_000, 16, sched) == (3_605_296, 3456)
assert estimate_height_after_days(3_629_432, 16, sched) == (3_684_728, 3456)

bad_cases = [
    ("extra H1 heading", valid.replace("## Upgrade Facts & Recovery", "# Extra H1")),
    ("missing blank after summary", valid.replace("</summary>\n\n", "</summary>\n")),
    ("anchor link", valid.replace("`v7.3.2`", "[link](#upgrade-facts)")),
    ("mermaid block", valid.replace("## Upgrade Facts & Recovery", "```mermaid\ngraph TD\n```\n\n## Upgrade Facts & Recovery")),
    ("nested alert", valid.replace("- Fixed internal edge case.", "> [!NOTE]\n> nested")),
    ("asterisk italic", valid.replace("Upgrade Facts", "*Upgrade* Facts")),
    ("over 42 above-fold lines", valid.replace("<!-- zebra-release-notes:v1 ", ("\n" * 0) + "line\n" * 40 + "<!-- zebra-release-notes:v1 ")),
    ("over 4800 above-fold bytes", valid.replace("Zebra `v7.3.2`", "A" * 5000)),
    ("over 300-char action bullet", valid.replace("## Upgrade Facts & Recovery", "> [!IMPORTANT]\n> **Action required**\n>\n> - **[Breaking]** If you do X, " + ("a" * 290) + "\n\n## Upgrade Facts & Recovery")),
    ("missing drop_in_verified flag", valid),
]
for label, mutated in bad_cases:
    mut_rec = dict(rec)
    if label == "missing drop_in_verified flag":
        mut_rec["drop_in_verified"] = False
    errs = lint_release_notes(mutated, mut_rec, strict=True)
    assert errs, f"expected lint failure for {label}"

# Stale output detection under --check.
stale = pathlib.Path(sys.argv[3]).with_name("stale.md")
stale.write_text(valid + "\nextra\n", encoding="utf-8")
PY
if python3 "$renderer" --record "$dropin_rec" --github-out "$dropin_md" --expected-version 9.9.9 --check 2>/dev/null; then
  echo "expected --expected-version mismatch to fail --check" >&2
  exit 1
fi
if python3 "$renderer" --record "$dropin_rec" --github-out "${temporary_root}/stale.md" --check 2>/dev/null; then
  echo "expected --check to fail on stale markdown output" >&2
  exit 1
fi

# 7. Real repository v7.2.0 example (skipped on shallow CI clones without v7.2.0 history).
if git -C "$repository_root" rev-parse --verify --quiet 'v7.2.0^{commit}' >/dev/null &&
   git -C "$repository_root" rev-parse --verify --quiet 'v7.2.0^1^{commit}' >/dev/null; then
  "$example" --blog >/dev/null
  "$example" --raw >/dev/null
  # Relative --out-dir from subdirectory works and switching curated -> --raw stays raw.
  (
    cd "${repository_root}/.github"
    rel_out="$(python3 -c 'import os, sys; print(os.path.relpath(sys.argv[1], sys.argv[2]))' "${temporary_root}/rel-example" "${repository_root}/.github")"
    "$example" --out-dir "$rel_out" >/dev/null
    "$example" --raw --out-dir "$rel_out" >/dev/null
    python3 - "${rel_out}/v7.2.0.json" <<'PY'
import json, pathlib, sys
rec = json.loads(pathlib.Path(sys.argv[1]).read_text())
assert rec["summary"] == "", rec["summary"]
assert rec["open_checks"], "expected --raw in reused --out-dir to restore open_checks"
PY
  )
else
  echo "Skipping real v7.2.0 tag verification (shallow clone without tag v7.2.0)."
fi

echo "All release-notes extractor, renderer, and linter tests passed."
