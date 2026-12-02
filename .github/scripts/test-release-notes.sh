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
body: "Updated the following local packages: zebra-chain"'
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

# Verify no-TSV crate bump detection parses `- key:` entries in `.changie.yaml`.
write_file zebra-chain/Cargo.toml '[package]
name = "zebra-chain"
version = "17.1.0"'
no_tsv_rec="${temporary_root}/no-tsv.json"
(
  cd "$fixture"
  python3 "$extractor" --base-rev HEAD --target-rev WORKTREE --version 7.3.1 --output "$no_tsv_rec"
)
python3 - "$no_tsv_rec" <<'PY'
import json, pathlib, sys
rec = json.loads(pathlib.Path(sys.argv[1]).read_text())
assert rec["crate_releases"] == [{"name": "zebra-chain", "version": "17.1.0"}], rec["crate_releases"]
PY
git -C "$fixture" checkout -- zebra-chain/Cargo.toml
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
assert "Fragments or release constants changed since last review." in rec["open_checks"], rec["open_checks"]
rec["open_checks"] = []
p.write_text(json.dumps(rec, indent=2) + "\n")
PY

rm -f "${fixture}/.changes/unreleased/zebrad-Added-4.yaml"
commit_fixture 'remove fragment 4'
(
  cd "$fixture"
  python3 "$extractor" --base-rev HEAD --target-rev WORKTREE --version 7.3.1 --output "$record"
)
python3 - "$record" <<'PY'
import json, pathlib, sys
p = pathlib.Path(sys.argv[1])
rec = json.loads(p.read_text())
assert "Fragments or release constants changed since last review." in rec["open_checks"], rec["open_checks"]
rec["open_checks"] = []
p.write_text(json.dumps(rec, indent=2) + "\n")
PY

# Curating an existing raw record with an explicit overlay (open_checks: []) succeeds.
printf '{"open_checks": []}\n' > "${temporary_root}/approved-overlay.json"
raw_curate_rec="${temporary_root}/raw-curate.json"
(
  cd "$fixture"
  python3 "$extractor" --base-rev HEAD --target-rev WORKTREE --version 7.3.1 --output "$raw_curate_rec"
  python3 "$extractor" --base-rev HEAD --target-rev WORKTREE --version 7.3.1 --overlay "${temporary_root}/approved-overlay.json" --output "$raw_curate_rec"
)
python3 - "$raw_curate_rec" <<'PY'
import json, pathlib, sys
rec = json.loads(pathlib.Path(sys.argv[1]).read_text())
assert rec["open_checks"] == [], f"expected explicit overlay to approve unchanged raw record: {rec['open_checks']}"
PY

# Overlay overriding generated fields (like entry_fingerprints) and invalid --target-rev must fail.
printf '{"entry_fingerprints": {}, "open_checks": []}\n' > "${temporary_root}/bad-overlay.json"
if (
  cd "$fixture"
  python3 "$extractor" --base-rev HEAD --target-rev WORKTREE --version 7.3.1 --overlay "${temporary_root}/bad-overlay.json" --output "${temporary_root}/bad-overlay-out.json" 2>/dev/null
); then
  echo "expected overlay overriding entry_fingerprints to fail" >&2
  exit 1
fi
if (
  cd "$fixture"
  python3 "$extractor" --base-rev HEAD --target-rev nonexistent-rev-typo --version 7.3.1 --output "${temporary_root}/bad-target-out.json" 2>/dev/null
); then
  echo "expected invalid --target-rev to fail" >&2
  exit 1
fi
if (
  cd "$fixture"
  python3 "$extractor" --base-rev HEAD --target-rev WORKTREE --previous-tag v7.3.O --version 7.3.1 --output "${temporary_root}/bad-prev-out.json" 2>/dev/null
); then
  echo "expected invalid --previous-tag to fail" >&2
  exit 1
fi
if (
  cd "$fixture"
  python3 "$extractor" --base-rev HEAD --target-rev WORKTREE --releases-tsv "${temporary_root}/missing.tsv" --version 7.3.1 --output "${temporary_root}/bad-tsv-out.json" 2>/dev/null
); then
  echo "expected missing explicit --releases-tsv to fail" >&2
  exit 1
fi
# Running from a subdirectory with --target-rev WORKTREE must still find fragments, EOS, and DB constants.
(
  cd "${fixture}/zebrad"
  python3 "$extractor" --base-rev HEAD --target-rev WORKTREE --version 7.3.1 --output "${temporary_root}/subdir-out.json"
)
python3 - "${temporary_root}/subdir-out.json" "$record" <<'PY'
import json, pathlib, sys
sub = json.loads(pathlib.Path(sys.argv[1]).read_text())
root = json.loads(pathlib.Path(sys.argv[2]).read_text())
assert sub["eos"] and sub["database"], f"expected EOS and DB constants from subdir WORKTREE: {sub}"
assert [e["id"] for e in sub["entries"]] == [e["id"] for e in root["entries"]], "expected same entry IDs from subdir"
PY

# Reusing an output path for a different version must fail instead of inheriting prior approval.
if (
  cd "$fixture"
  python3 "$extractor" --base-rev HEAD --target-rev WORKTREE --version 7.3.2 --output "$record" 2>/dev/null
); then
  echo "expected cross-version extraction onto an existing 7.3.1 record to fail" >&2
  exit 1
fi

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

# 5. Verify public Security release renders CAUTION alert with GHSA links in GitHub and blog outputs.
write_file .changes/unreleased/zebrad-Security-1.yaml 'project: zebrad
kind: Security
body: Fixed critical peer stall (GHSA-1111-2222-3333).'
commit_fixture security-base
sec_rec="${temporary_root}/sec.json"
sec_md="${temporary_root}/sec.md"
sec_blog="${temporary_root}/sec.blog.md"
(
  cd "$fixture"
  python3 "$extractor" --base-rev HEAD --target-rev WORKTREE --version 7.3.3 --output "$sec_rec"
)
python3 - "$sec_rec" <<'PY'
import json, pathlib, sys
p = pathlib.Path(sys.argv[1])
r = json.loads(p.read_text())
r["drop_in_verified"] = True
r["open_checks"] = []
p.write_text(json.dumps(r, indent=2) + "\n")
PY
(
  cd "$fixture"
  python3 "$renderer" --record "$sec_rec" --github-out "$sec_md" --blog-out "$sec_blog"
)
grep -qF "> [!CAUTION]" "$sec_md"
grep -qF "GHSA-1111-2222-3333" "$sec_md"
grep -qF "GHSA-1111-2222-3333" "$sec_blog"
(
  cd "$fixture"
  python3 "$renderer" --record "$sec_rec" --github-out "$sec_md" --blog-out "$sec_blog" --check --strict
)

# 6. Negative GFM/lint, blog, version-mismatch, and piecewise NU7 EOS checks.
(
  cd "$fixture"
  python3 - "${scripts}" "$dropin_rec" "$dropin_md" "$sec_rec" "$sec_blog" <<'PY'
import json, pathlib, sys
sys.path.insert(0, sys.argv[1])
from release_notes_lint import lint_blog_notes, lint_release_notes
from release_notes_model import sha256_short
from importlib.machinery import SourceFileLoader

render_mod = SourceFileLoader("render_notes", str(pathlib.Path(sys.argv[1]) / "render-release-notes.py")).load_module()

rec = json.loads(pathlib.Path(sys.argv[2]).read_text())
valid = pathlib.Path(sys.argv[3]).read_text()
assert lint_release_notes(valid, rec, strict=True) == []

sec_rec = json.loads(pathlib.Path(sys.argv[4]).read_text())
sec_blog = pathlib.Path(sys.argv[5]).read_text()
assert lint_blog_notes(sec_blog, sec_rec) == []

# Invalid top_alert.kind typo ("CAUTON") must fail both renderer and linter.
bad_alert_rec = json.loads(json.dumps(rec))
bad_alert_rec["top_alert"] = {"kind": "CAUTON", "title": "Heads up"}
assert lint_release_notes(valid, bad_alert_rec, strict=True), "expected invalid top_alert.kind to fail lint"
try:
    render_mod.render_github(bad_alert_rec, "deadbeef")
except ValueError:
    pass
else:
    raise AssertionError("expected ValueError on invalid top_alert.kind")

# "Before upgrading," prefix infers "before" timing (Change setup first + No, change setup first) on both entry and release actions.
for label, setup_fn in (
    ("entry", lambda r: r["entries"][0].update({"kind": "Changed", "action": "Before upgrading, back up your state directory."})),
    ("release", lambda r: r.update({"release_actions": [{"title": "Backups", "text": "Before upgrading, back up your state directory."}]})),
):
    bu_rec = json.loads(json.dumps(rec))
    bu_rec["drop_in_verified"] = False
    bu_rec["open_checks"] = []
    setup_fn(bu_rec)
    bu_sha = sha256_short(json.dumps(bu_rec, sort_keys=True).encode("utf-8"))
    bu_md = render_mod.render_github(bu_rec, bu_sha)
    assert "### Change setup first" in bu_md, f"{label}: {bu_md}"
    assert "**No, change setup first**" in bu_md, f"{label}: {bu_md}"

# Verbatim detail bullet check must match complete lines, not prefixes of longer bullets.
prefix_rec = json.loads(json.dumps(rec))
prefix_rec["entries"] = [
    {"id": "zebrad-Fixed-long", "kind": "Fixed", "group": "network", "body": "Fixed parser crash. Added regression tests."},
    {"id": "zebrad-Fixed-short", "kind": "Fixed", "group": "unknown-dropped-group", "body": "Fixed parser crash."},
]
prefix_sha = sha256_short(json.dumps(prefix_rec, sort_keys=True).encode("utf-8"))
prefix_md = render_mod.render_github(prefix_rec, prefix_sha)
assert lint_release_notes(prefix_md, prefix_rec, strict=True), "expected dropped shorter prefix bullet to fail verbatim check"

# Non-boolean drop_in_verified ("false") must fail lint and must not emit Confirmed drop-in.
str_bool_rec = json.loads(json.dumps(rec))
str_bool_rec["drop_in_verified"] = "false"
str_bool_rec["open_checks"] = []
str_bool_sha = sha256_short(json.dumps(str_bool_rec, sort_keys=True).encode("utf-8"))
str_bool_md = render_mod.render_github(str_bool_rec, str_bool_sha)
assert "Confirmed drop-in" not in str_bool_md, str_bool_md
assert lint_release_notes(str_bool_md, str_bool_rec, strict=True), "expected non-boolean drop_in_verified to fail lint"

# Editorial eos_summary appears in both GitHub automatic support alert and blog skeleton.
eos_rec = json.loads(json.dumps(rec))
eos_rec["eos_summary"] = "7.1.0 stops around 10 Dec 2026; 7.3.2 runs for 24 days."
eos_sha = sha256_short(json.dumps(eos_rec, sort_keys=True).encode("utf-8"))
eos_gh = render_mod.render_github(eos_rec, eos_sha)
eos_blog = render_mod.render_blog_skeleton(eos_rec)
assert "7.1.0 stops around 10 Dec 2026" in eos_gh, eos_gh
assert "7.1.0 stops around 10 Dec 2026" in eos_blog, eos_blog

# Invalid replace_and_restart verdict typo ("befroe") must fail both renderer and linter.
bad_v_rec = json.loads(json.dumps(rec))
bad_v_rec["impact_rows"] = [{"setup": "Custom", "replace_and_restart": "befroe", "summary": "Update config."}]
assert lint_release_notes(valid, bad_v_rec, strict=True), "expected invalid replace_and_restart to fail lint"
try:
    render_mod.render_github(bad_v_rec, "deadbeef")
except ValueError:
    pass
else:
    raise AssertionError("expected ValueError on invalid replace_and_restart in render_github")

# Invalid timing typo ("befroe") in entry_overrides or release_actions must fail both renderer and linter.
for kind_label, patch_fn in (
    ("entry_overrides", lambda r: r.update({"entry_overrides": {"zebrad-Fixed-only": {"timing": "befroe", "action": "If you use X, update Y."}}})),
    ("release_actions", lambda r: r.update({"release_actions": [{"timing": "befroe", "title": "Setup", "text": "If you use X, update Y."}]})),
):
    bad_t_rec = json.loads(json.dumps(rec))
    patch_fn(bad_t_rec)
    assert lint_release_notes(valid, bad_t_rec, strict=True), f"expected invalid timing in {kind_label} to fail lint"
    try:
        render_mod.render_github(bad_t_rec, "deadbeef")
    except ValueError:
        pass
    else:
        raise AssertionError(f"expected ValueError on invalid timing in {kind_label}")

# Non-empty impact_rows with drop_in_verified: true and no action text must fail drop-in contradiction lint.
imp_drop_rec = json.loads(json.dumps(rec))
imp_drop_rec["drop_in_verified"] = True
imp_drop_rec["open_checks"] = []
imp_drop_rec["impact_rows"] = [{"setup": "Custom", "replace_and_restart": "no", "summary": "Update config."}]
imp_drop_sha = sha256_short(json.dumps(imp_drop_rec, sort_keys=True).encode("utf-8"))
imp_drop_md = render_mod.render_github(imp_drop_rec, imp_drop_sha)
assert lint_release_notes(imp_drop_md, imp_drop_rec, strict=True), "expected impact_rows + Confirmed drop-in contradiction to fail lint"

# Breaking/Removed or group="breaking" entry with empty action and drop_in_verified: true must fail strict lint.
for brk_patch in ({"kind": "Removed"}, {"kind": "Changed", "group": "breaking"}):
    brk_empty_rec = json.loads(json.dumps(rec))
    brk_empty_rec["drop_in_verified"] = True
    brk_empty_rec["open_checks"] = []
    brk_empty_rec["entries"][0].update(brk_patch)
    brk_empty_rec["entries"][0]["action"] = ""
    brk_empty_sha = sha256_short(json.dumps(brk_empty_rec, sort_keys=True).encode("utf-8"))
    brk_empty_md = render_mod.render_github(brk_empty_rec, brk_empty_sha)
    assert lint_release_notes(brk_empty_md, brk_empty_rec, strict=True), f"expected {brk_patch} without action to fail strict lint"

# omit_from_details: true keeps the entry's upgrade action active (does not allow Confirmed drop-in).
omit_act_rec = json.loads(json.dumps(rec))
omit_act_rec["drop_in_verified"] = True
omit_act_rec["open_checks"] = []
omit_act_rec["entries"][0]["action"] = "If you pass --old-flag, remove it."
omit_act_rec["entry_overrides"] = {"zebrad-Fixed-only": {"omit_from_details": True}}
omit_act_sha = sha256_short(json.dumps(omit_act_rec, sort_keys=True).encode("utf-8"))
omit_act_md = render_mod.render_github(omit_act_rec, omit_act_sha)
assert "If you pass --old-flag, remove it." in omit_act_md, omit_act_md
assert "Confirmed drop-in" not in omit_act_md, omit_act_md

# Duplicate action text across two fragments in the same role counts as 1 upgrade action in Impact by role.
dup_role_rec = json.loads(json.dumps(rec))
dup_role_rec["drop_in_verified"] = False
dup_role_rec["open_checks"] = []
dup_role_rec["entries"] = [
    {"id": "zebrad-Changed-a", "kind": "Changed", "area": "observability", "group": "observability", "body": "Metric A.", "action": "If you query Prometheus, update histograms."},
    {"id": "zebrad-Changed-b", "kind": "Changed", "area": "observability", "group": "observability", "body": "Metric B.", "action": "If you query Prometheus, update histograms."},
]
dup_role_sha = sha256_short(json.dumps(dup_role_rec, sort_keys=True).encode("utf-8"))
dup_role_md = render_mod.render_github(dup_role_rec, dup_role_sha)
assert "1 upgrade action listed under What you need to do." in dup_role_md, dup_role_md
assert "2 upgrade actions" not in dup_role_md, dup_role_md

# Already-bumped manifest fallback in detect_previous_tag must not select self as previous tag.
extract_mod = SourceFileLoader("extract_rec", str(pathlib.Path(sys.argv[1]) / "extract-release-record.py")).load_module()
assert extract_mod._tag_candidate("v7.3.1", (7, 3, 1)) is None

# Overriding kind to Security without explicit group recomputes group to "security".
from release_notes_model import apply_entry_overrides
regrp_rec = json.loads(json.dumps(rec))
regrp_rec["entry_overrides"] = {"zebrad-Fixed-only": {"kind": "Security"}}
assert apply_entry_overrides(regrp_rec)[0]["group"] == "security"

# Blank/whitespace release_actions must not satisfy the drop_in_verified strict gate.
ws_rec = json.loads(json.dumps(rec))
ws_rec["drop_in_verified"] = False
ws_rec["open_checks"] = []
ws_rec["release_actions"] = [{"text": "   "}]
ws_sha = sha256_short(json.dumps(ws_rec, sort_keys=True).encode("utf-8"))
ws_md = render_mod.render_github(ws_rec, ws_sha)
assert lint_release_notes(ws_md, ws_rec, strict=True), "expected whitespace-only release_actions with drop_in_verified=False to fail strict lint"

# Pipe characters in explicit Impact by role cells ("backup | gzip") must be escaped and pass 3-cell lint,
# while an unescaped extra pipe must fail lint.
pipe_rec = json.loads(json.dumps(rec))
pipe_rec["drop_in_verified"] = False
pipe_rec["open_checks"] = []
pipe_rec["impact_rows"] = [
    {"setup": "Backups", "replace_and_restart": "no", "summary": "Run `backup | gzip` before upgrading."}
]
pipe_rec["release_actions"] = [
    {"timing": "before", "title": "Backups", "text": "Run `backup | gzip` before upgrading."}
]
pipe_sha = sha256_short(json.dumps(pipe_rec, sort_keys=True).encode("utf-8"))
pipe_md = render_mod.render_github(pipe_rec, pipe_sha)
assert r"`backup \| gzip`" in pipe_md, pipe_md
assert lint_release_notes(pipe_md, pipe_rec, strict=True) == [], lint_release_notes(pipe_md, pipe_rec, strict=True)
assert lint_release_notes(pipe_md.replace(r"\|", "|"), pipe_rec, strict=True), "expected unescaped pipe in role table row to fail lint"

# Long (>28 words, <=300 chars) release-only action renders concise Summary cell and passes strict lint.
long_act_rec = json.loads(json.dumps(rec))
long_act_rec["drop_in_verified"] = False
long_act_rec["open_checks"] = []
long_act_rec["release_actions"] = [
    {
        "timing": "before",
        "title": "Custom setups",
        "text": "If you run a custom deployment with multiple secondary readers and external automation scripts, stop every secondary reader, flush pending caches, verify permissions, update your configuration keys, and restart before upgrading zebrad.",
    }
]
long_act_sha = sha256_short(json.dumps(long_act_rec, sort_keys=True).encode("utf-8"))
long_act_md = render_mod.render_github(long_act_rec, long_act_sha)
assert lint_release_notes(long_act_md, long_act_rec, strict=True) == [], lint_release_notes(long_act_md, long_act_rec, strict=True)

# Over-limit (>5) unique notices must fail lint instead of silently dropping the 6th notice.
six_notices_rec = json.loads(json.dumps(rec))
six_notices_rec["notices"] = [f"**Topic {i}:** Notice number {i}." for i in range(1, 7)]
six_sha = sha256_short(json.dumps(six_notices_rec, sort_keys=True).encode("utf-8"))
six_md = render_mod.render_github(six_notices_rec, six_sha)
assert lint_release_notes(six_md, six_notices_rec, strict=True), "expected 6 unique notices to fail lint"

# Contradictory drop-in claim with actions must fail regardless of drop_in_verified,
# while negated mentions ("This is not a drop-in upgrade.") must pass.
for verified in (False, True):
    contra_rec = json.loads(json.dumps(rec))
    contra_rec["summary"] = "Confirmed drop-in."
    contra_rec["drop_in_verified"] = verified
    contra_rec["open_checks"] = []
    contra_rec["release_actions"] = [{"timing": "before", "title": "Removed flag", "text": "If you use --old, remove it."}]
    contra_sha = sha256_short(json.dumps(contra_rec, sort_keys=True).encode("utf-8"))
    contra_md = render_mod.render_github(contra_rec, contra_sha)
    contra_blog = render_mod.render_blog_skeleton(contra_rec)
    assert lint_release_notes(contra_md, contra_rec, strict=True), f"expected GitHub lint error for verified={verified}"
    assert lint_blog_notes(contra_blog, contra_rec), f"expected blog lint error for verified={verified}"

neg_rec = json.loads(json.dumps(rec))
neg_rec["summary"] = "This is not a drop-in upgrade."
neg_rec["drop_in_verified"] = False
neg_rec["open_checks"] = []
neg_rec["release_actions"] = [{"timing": "before", "title": "Removed flag", "text": "If you use --old, remove it."}]
neg_sha = sha256_short(json.dumps(neg_rec, sort_keys=True).encode("utf-8"))
neg_md = render_mod.render_github(neg_rec, neg_sha)
neg_blog = render_mod.render_blog_skeleton(neg_rec)
assert lint_release_notes(neg_md, neg_rec, strict=True) == [], lint_release_notes(neg_md, neg_rec, strict=True)
assert lint_blog_notes(neg_blog, neg_rec) == [], lint_blog_notes(neg_blog, neg_rec)

# Zero-action record with open_checks: [] and drop_in_verified: false must fail --strict lint.
unverified_rec = json.loads(json.dumps(rec))
unverified_rec["drop_in_verified"] = False
unverified_rec["open_checks"] = []
unverified_sha = sha256_short(json.dumps(unverified_rec, sort_keys=True).encode("utf-8"))
unverified_md = render_mod.render_github(unverified_rec, unverified_sha)
assert lint_release_notes(unverified_md, unverified_rec, strict=True), "expected unverified zero-action record to fail strict lint"

# Duplicate action text must retain "before" ("Change setup first") priority in both
# What you need to do AND automatic Impact by role rows.
prio_rec = json.loads(json.dumps(rec))
prio_rec["drop_in_verified"] = False
prio_rec["open_checks"] = []
prio_rec["entries"][0]["action"] = "If you run Prometheus, update histogram queries."
prio_rec["release_actions"] = [
    {"timing": "before", "title": "Prometheus", "text": "If you run Prometheus, update histogram queries."}
]
prio_sha = sha256_short(json.dumps(prio_rec, sort_keys=True).encode("utf-8"))
prio_md = render_mod.render_github(prio_rec, prio_sha)
prio_blog = render_mod.render_blog_skeleton(prio_rec)
assert "**No, change setup first**" in prio_md, prio_md
assert "**Yes, then update integrations**" not in prio_md, prio_md
for rendered in (prio_md, prio_blog):
    assert "### change setup first" in rendered.lower(), rendered
    assert "### update integrations" not in rendered.lower(), rendered
    assert "If you run Prometheus, update histogram queries." in rendered, rendered

# Blog skeleton retains approved top_alert prose and upgrade_path.
blog_alert_rec = json.loads(json.dumps(rec))
blog_alert_rec["top_alert"] = {
    "kind": "CAUTION",
    "title": "Upgrade promptly: previous release stops soon.",
    "bullets": ["**Support window:** Zebra 7.1.0 stops around 10 Dec 2026."],
}
blog_alert_rec["upgrade_path"] = "Upgrade from 7.1.0 directly to 7.3.2."
blog_alert_md = render_mod.render_blog_skeleton(blog_alert_rec)
assert "Zebra 7.1.0 stops around 10 Dec 2026." in blog_alert_md, blog_alert_md
assert "Upgrade from 7.1.0 directly to 7.3.2." in blog_alert_md, blog_alert_md

# List-item nested alerts ("- > [!NOTE]" inside <details> AND "> - > [!NOTE]" in top_alert) must fail lint.
nested_rec = json.loads(json.dumps(rec))
nested_rec["entries"][0]["body"] = "> [!NOTE] nested alert inside bullet"
nested_sha = sha256_short(json.dumps(nested_rec, sort_keys=True).encode("utf-8"))
nested_md = render_mod.render_github(nested_rec, nested_sha)
assert "- > [!NOTE]" in nested_md, nested_md
assert lint_release_notes(nested_md, nested_rec, strict=True), "expected list-item nested alert to fail lint"

nested_top_rec = json.loads(json.dumps(rec))
nested_top_rec["top_alert"] = {"kind": "WARNING", "title": "Heads up", "bullets": ["> [!NOTE] nested top bullet"]}
nested_top_sha = sha256_short(json.dumps(nested_top_rec, sort_keys=True).encode("utf-8"))
nested_top_md = render_mod.render_github(nested_top_rec, nested_top_sha)
assert "> - > [!NOTE]" in nested_top_md, nested_top_md
assert lint_release_notes(nested_top_md, nested_top_rec, strict=True), "expected top_alert list-nested alert to fail lint"

# Malformed impact_rows (missing/whitespace setup or summary, or non-dict) must be rejected by both render and lint.
for bad_row in (
    {"setup": "   ", "summary": "Needs change", "replace_and_restart": "no"},
    {"setup": "Miners", "summary": "", "replace_and_restart": "no"},
    "not-an-object",
):
    bad_imp_rec = json.loads(json.dumps(rec))
    bad_imp_rec["impact_rows"] = [bad_row]
    try:
        render_mod.build_impact_rows(bad_imp_rec, bad_imp_rec["entries"])
    except ValueError:
        pass
    else:
        raise AssertionError(f"expected ValueError for malformed impact_row {bad_row!r}")
    assert lint_release_notes(valid, bad_imp_rec, strict=True), f"expected lint error for malformed impact_row {bad_row!r}"

# Emphasized drop-in claims and emphasized negations are classified using visible text.
action_rec = json.loads(json.dumps(rec))
action_rec["drop_in_verified"] = False
action_rec["release_actions"] = [{"title": "Config", "text": "Before upgrading, update zebrad.toml.", "timing": "before"}]
emph_claim_md = valid.replace("Confirmed drop-in", "Confirmed **drop-in**", 1)
assert any("Drop-in claim" in e for e in lint_release_notes(emph_claim_md, action_rec, strict=True))
emph_neg_md = valid.replace("Confirmed drop-in", "This is **not** a drop-in upgrade", 1)
assert not any("Drop-in claim" in e for e in lint_release_notes(emph_neg_md, action_rec, strict=True))
no_longer_md = valid.replace("Confirmed drop-in", "This is no longer a drop-in upgrade", 1)
assert not any("Drop-in claim" in e for e in lint_release_notes(no_longer_md, action_rec, strict=True))

# Above-the-fold budget stops before `## Full changelog` (exact 52-line top fold passes),
# and preserves literal `[label](url)` inside inline code spans.
top_body = valid.split("\n## Full changelog", 1)[0].rstrip("\n")
body_only = "\n".join(top_body.splitlines()[2:])
pad_needed = 52 - len(body_only.splitlines())
exact_52 = top_body + ("\nfiller" * pad_needed) + "\n\n## Full changelog" + valid.split("\n## Full changelog", 1)[1]
assert not lint_release_notes(exact_52, rec, strict=True), lint_release_notes(exact_52, rec, strict=True)
assert render_mod.compute_metrics(exact_52, rec)["above_fold_lines"] == 52

code_url_pad = f"`[x](https://example.com/{'a' * 5250})`"
code_over_budget = valid.replace("Confirmed drop-in", code_url_pad, 1)
assert lint_release_notes(code_over_budget, rec, strict=True), "expected literal Markdown link inside code span to count toward 5200-byte limit"
assert render_mod.compute_metrics(code_over_budget, rec)["above_fold_visible_bytes"] > 5200

# Non-string entry actions (e.g. null) and non-string release_actions[*].text are rejected.
null_act_rec = json.loads(json.dumps(rec))
null_act_rec["entry_overrides"] = {rec["entries"][0]["id"]: {"action": None}}
assert lint_release_notes(valid, null_act_rec, strict=True), "expected null entry action override to fail lint"
null_rel_rec = json.loads(json.dumps(rec))
null_rel_rec["release_actions"] = [{"title": "Upgrade", "text": None}]
assert lint_release_notes(valid, null_rel_rec, strict=True), "expected null release_actions.text to fail lint"

# Unmatched entry_overrides IDs (typos or stale IDs) must fail lint.
typo_ov_rec = json.loads(json.dumps(rec))
typo_ov_rec["entry_overrides"] = {"zebrad-typo-id": {"action": "Before upgrading, change config."}}
assert any("does not match any extracted entry ID" in e for e in lint_release_notes(valid, typo_ov_rec, strict=True))

# Identical action text targeting different setups preserves both setups.
same_text_rec = json.loads(json.dumps(rec))
same_text_rec["entries"].append({
    "id": "zebrad-breaking-rpc-backup",
    "kind": "breaking",
    "area": "rpc-grpc",
    "body": "Changed RPC config.",
    "action": "Before upgrading, back up your configuration.",
    "group": "rpc-grpc",
})
same_text_rec["release_actions"] = [
    {"timing": "before", "title": "All nodes", "text": "Before upgrading, back up your configuration."}
]
same_text_rows = render_mod.build_impact_rows(same_text_rec, same_text_rec["entries"])
assert any("RPC" in r[0] for r in same_text_rows) and any("All nodes" in r[0] for r in same_text_rows), same_text_rows

# Generic breaking entry's `before` timing carries onto a named `alongside` release action with identical text.
carry_rec = json.loads(json.dumps(rec))
carry_rec["entries"].append({
    "id": "zebrad-breaking-no-area",
    "kind": "breaking",
    "area": "",
    "body": "Removed old flag.",
    "action": "If you pass --old-flag, remove it.",
    "group": "breaking",
})
carry_rec["release_actions"] = [
    {"timing": "alongside", "title": "CLI flags", "text": "If you pass --old-flag, remove it."}
]
carry_actions = render_mod.collect_actions(carry_rec, carry_rec["entries"])
assert carry_actions == [("before", "CLI flags", "If you pass --old-flag, remove it.")], carry_actions

# Identical action text with different setups and timings preserves each setup's own verdict.
diff_timing_rec = json.loads(json.dumps(rec))
diff_timing_rec["entries"].extend([
    {
        "id": "zebrad-breaking-node-same",
        "kind": "breaking",
        "area": "node",
        "body": "Changed node config.",
        "action": "If you customize config, update settings.",
        "group": "breaking",
    },
    {
        "id": "zebrad-Changed-rpc-same",
        "kind": "Changed",
        "area": "rpc-grpc",
        "body": "Changed RPC defaults.",
        "action": "If you customize config, update settings.",
        "group": "rpc-grpc",
    },
])
diff_rows = render_mod.build_impact_rows(diff_timing_rec, diff_timing_rec["entries"])
assert any("Fleet" in r[0] and "No, change setup first" in r[1] for r in diff_rows), diff_rows
assert any("RPC" in r[0] and "Yes, then update integrations" in r[1] for r in diff_rows), diff_rows

# Override setting only group="security" on a Fixed entry triggers security alerts AND GHSA links in GitHub and blog.
grp_sec_rec = json.loads(json.dumps(rec))
grp_sec_rec["entries"][0]["body"] = "Fixed parser DoS (GHSA-4444-5555-6666)."
grp_sec_rec["entry_overrides"] = {grp_sec_rec["entries"][0]["id"]: {"group": "security"}}
grp_sec_gh = render_mod.render_github(grp_sec_rec, sha256_short(b"grpsec"))
grp_sec_blog = render_mod.render_blog_skeleton(grp_sec_rec)
assert "[!CAUTION]" in grp_sec_gh and "GHSA-4444-5555-6666" in grp_sec_gh, grp_sec_gh
assert "GHSA-4444-5555-6666" in grp_sec_blog, grp_sec_blog

# Explicit top_alert.kind="NOTE" cannot downgrade a mandatory CAUTION alert on security/network-upgrade releases.
downgrade_rec = json.loads(json.dumps(grp_sec_rec))
downgrade_rec["top_alert"] = {"kind": "NOTE", "title": "Routine heads up"}
assert any("cannot downgrade a mandatory CAUTION alert" in e for e in lint_release_notes(valid, downgrade_rec, strict=True))
try:
    render_mod.render_github(downgrade_rec, sha256_short(b"downgrade"))
except ValueError:
    pass
else:
    raise AssertionError("expected ValueError when downgrading mandatory CAUTION alert to NOTE")

# Unterminated code fence at EOF must fail lint.
open_fence_md = valid.replace("Confirmed drop-in", "```toml\nunclosed = true", 1)
assert any("Unterminated Markdown code fence" in e for e in lint_release_notes(open_fence_md, rec, strict=True))

# Escaped Markdown link opener `\[x](...)` counts its full URL toward the 5200-byte budget.
esc_link_pad = rf"\[x](https://example.com/{'a' * 5250})"
esc_over_budget = valid.replace("Confirmed drop-in", esc_link_pad, 1)
assert lint_release_notes(esc_over_budget, rec, strict=True), "expected escaped link opener to count toward 5200-byte limit"
assert render_mod.compute_metrics(esc_over_budget, rec)["above_fold_visible_bytes"] > 5200

# Longer inner backtick run does not prematurely close a single-backtick code span during byte counting.
inner_run_pad = f"`prefix `` [x](https://example.com/{'a' * 5250})`"
inner_run_over = valid.replace("Confirmed drop-in", inner_run_pad, 1)
assert lint_release_notes(inner_run_over, rec, strict=True), "expected code span with longer inner backtick run to count full URL"

# Linked code span containing a literal Markdown link preserves the literal URL in visible byte count.
linked_code_pad = f"[`[x](https://example.com/{'a' * 5250})`](https://example.com/short)"
linked_code_over = valid.replace("Confirmed drop-in", linked_code_pad, 1)
assert lint_release_notes(linked_code_over, rec, strict=True), "expected linked code span to count literal URL"

# Non-link prose with spaces in parentheses counts toward visible bytes; valid balanced-paren URL is stripped.
prose_paren_over = valid.replace("Confirmed drop-in", f"[Release details](this is visible prose {'x' * 5250})", 1)
assert lint_release_notes(prose_paren_over, rec, strict=True), "expected prose with spaces in parens to count as visible bytes"
bal_url_ok = valid.replace("Confirmed drop-in", f"[Guide](https://example.com/Path_(v1)/{'a' * 5250})", 1)
assert not lint_release_notes(bal_url_ok, rec, strict=True), lint_release_notes(bal_url_ok, rec, strict=True)

# Double-backtick inline code span containing `[x](#section)` is valid and not flagged as an anchor link.
dbl_code_ok = valid.replace("Confirmed drop-in", "Confirmed drop-in ``[x](#section)``", 1)
assert not lint_release_notes(dbl_code_ok, rec, strict=True), lint_release_notes(dbl_code_ok, rec, strict=True)

# Non-boolean omit_from_details (e.g. string "false") is rejected by lint.
bad_omit_rec = json.loads(json.dumps(rec))
bad_omit_rec["entry_overrides"] = {bad_omit_rec["entries"][0]["id"]: {"omit_from_details": "false"}}
assert lint_release_notes(valid, bad_omit_rec, strict=True), "expected non-boolean omit_from_details to fail lint"

# Changed entry curated into group="network-upgrade" triggers automatic CAUTION urgency alert.
nu_grp_rec = json.loads(json.dumps(rec))
nu_grp_rec["eos"] = {"panic_after_days": 45, "warn_height": 3800000, "halt_height": 3850000}
nu_grp_rec["entries"][0]["group"] = "network-upgrade"
nu_grp_md = render_mod.render_github(nu_grp_rec, sha256_short(b"nugrp"))
assert "> [!CAUTION]" in nu_grp_md, nu_grp_md

# network-upgrade kind routes directly to the network-upgrade detail group.
from release_notes_model import ROLE_STATE, ROLE_VALIDATORS, infer_detail_group, role_for_entry
assert infer_detail_group("network-upgrade", "") == "network-upgrade"
assert infer_detail_group("network-upgrade", "state") == "network-upgrade"
assert role_for_entry({"kind": "Changed", "area": "", "group": "state"}) == ROLE_VALIDATORS
assert role_for_entry({"kind": "Changed", "area": "state", "group": "state"}) == ROLE_STATE

# Extractor overlay allowlist permits eos height overrides.
import importlib.util
ext_spec = importlib.util.spec_from_file_location("extract_mod", pathlib.Path(sys.argv[1]) / "extract-release-record.py")
ext_mod = importlib.util.module_from_spec(ext_spec)
ext_spec.loader.exec_module(ext_mod)
assert "eos" in ext_mod.ALLOWED_OVERLAY_KEYS
ext_mod._validate_eos_overlay({"eos": {"warn_height": 3610000, "halt_height": 3616000}}, pathlib.Path("ok.json"))
try:
    ext_mod._validate_eos_overlay({"eos": {"panic_after_days": 365}}, pathlib.Path("bad.json"))
except SystemExit:
    pass
else:
    raise AssertionError("expected overlay overriding eos.panic_after_days to fail")

# Re-extracting over an approved record preserves curated eos heights when constants match,
# and reopens open_checks when same-ID fragment contents or release constants change.
approved_existing = {
    "version": "7.3.2",
    "summary": "Approved summary.",
    "open_checks": [],
    "entries": [{"id": "e1", "kind": "Changed", "body": "Old body.", "area": "node", "action": ""}],
    "eos": {"estimated_release_height": 3600000, "panic_after_days": 14, "warn_height": 3610000, "halt_height": 3616000},
    "database": {"major": 29, "minor": 0, "patch": 0},
}
unchanged_new = {
    "version": "7.3.2",
    "summary": "",
    "open_checks": ["fresh"],
    "entries": [{"id": "e1", "kind": "Changed", "body": "Old body.", "area": "node", "action": ""}],
    "eos": {"estimated_release_height": 3600000, "panic_after_days": 14},
    "database": {"major": 29, "minor": 0, "patch": 0},
}
ext_mod._merge_existing_fields(unchanged_new, approved_existing)
eos_chg = ext_mod._merge_existing_eos(unchanged_new, approved_existing)
ext_mod._flag_changed_inputs(unchanged_new, approved_existing, eos_chg)
assert not eos_chg and unchanged_new["open_checks"] == []
assert unchanged_new["eos"]["warn_height"] == 3610000 and unchanged_new["eos"]["halt_height"] == 3616000

same_id_edit = json.loads(json.dumps(unchanged_new))
same_id_edit["entries"][0]["body"] = "Edited body."
same_id_edit["eos"] = {"estimated_release_height": 3600000, "panic_after_days": 14}
ext_mod._merge_existing_fields(same_id_edit, approved_existing)
eos_chg = ext_mod._merge_existing_eos(same_id_edit, approved_existing)
same_id_edit = ext_mod.deep_merge_overlay(same_id_edit, {"open_checks": []})
ext_mod._flag_changed_inputs(same_id_edit, approved_existing, eos_chg)
assert same_id_edit["open_checks"], "expected same-ID fragment edit to reopen open_checks even with approval overlay"

# Second consecutive re-extraction with the same approval overlay still preserves the reopened check.
second_run = json.loads(json.dumps(same_id_edit))
second_run["open_checks"] = ["fresh"]
ext_mod._merge_existing_fields(second_run, same_id_edit)
already_flagged = ext_mod._CHANGED_INPUTS_NOTE in (same_id_edit.get("open_checks") or [])
second_run = ext_mod.deep_merge_overlay(second_run, {"open_checks": []})
ext_mod._flag_changed_inputs(second_run, same_id_edit, already_flagged)
assert ext_mod._CHANGED_INPUTS_NOTE in second_run["open_checks"], "expected second re-extraction with overlay to preserve reopened check"

db_edit = json.loads(json.dumps(unchanged_new))
db_edit["database"] = {"major": 30, "minor": 0, "patch": 0}
db_edit["eos"] = {"estimated_release_height": 3600000, "panic_after_days": 14}
ext_mod._merge_existing_fields(db_edit, approved_existing)
eos_chg = ext_mod._merge_existing_eos(db_edit, approved_existing)
ext_mod._flag_changed_inputs(db_edit, approved_existing, eos_chg)
assert db_edit["open_checks"], "expected database format change to reopen open_checks"

eos_const_edit = json.loads(json.dumps(unchanged_new))
eos_const_edit["eos"] = {"estimated_release_height": 3600000, "panic_after_days": 7}
ext_mod._merge_existing_fields(eos_const_edit, approved_existing)
eos_chg = ext_mod._merge_existing_eos(eos_const_edit, approved_existing)
ext_mod._flag_changed_inputs(eos_const_edit, approved_existing, eos_chg)
assert eos_chg and eos_const_edit["open_checks"], "expected EOS constant change to reopen open_checks"
assert "halt_height" not in eos_const_edit["eos"], "expected stale halt_height to be dropped on EOS constant change"

# Changing EOS_WARN_AFTER also invalidates curated warn_height and reopens open_checks.
from release_notes_model import apply_entry_overrides, extract_eos_constants
eos_w1 = extract_eos_constants("pub const EOS_PANIC_AFTER: i32 = 14;\npub const EOS_WARN_AFTER: i32 = EOS_PANIC_AFTER - 4;\npub const ESTIMATED_RELEASE_HEIGHT: u32 = 3_600_000;\n")
eos_w2 = extract_eos_constants("pub const EOS_PANIC_AFTER: i32 = 14;\npub const EOS_WARN_AFTER: i32 = EOS_PANIC_AFTER - 7;\npub const ESTIMATED_RELEASE_HEIGHT: u32 = 3_600_000;\n")
assert eos_w1 and eos_w2 and eos_w1["warn_after_expr"] != eos_w2["warn_after_expr"]
warn_existing = {"eos": {**eos_w1, "warn_height": 3610000}}
warn_new = {"eos": dict(eos_w2)}
assert ext_mod._merge_existing_eos(warn_new, warn_existing) is True
assert "warn_height" not in warn_new["eos"]

# Body override recomputes ghsas unless patch explicitly sets ghsas.
ov_entries = apply_entry_overrides({
    "entries": [{"id": "s1", "kind": "Security", "body": "Fixes GHSA-aaaa-bbbb-cccc.", "ghsas": ["GHSA-aaaa-bbbb-cccc"]}],
    "entry_overrides": {"s1": {"body": "Fixes GHSA-1111-2222-3333."}},
})
assert ov_entries[0]["ghsas"] == ["GHSA-1111-2222-3333"], ov_entries[0]["ghsas"]

# 295-char action body with bold title prefix passes lint (matches custom.Action <= 300 limit).
ok_action_md = valid.replace(
    "## Full changelog",
    "## What you need to do\n\n### Change setup first\n\n- **Monitoring and observability:** If you do X, " + ("a" * 282) + "\n\n## Full changelog",
)
assert not lint_release_notes(ok_action_md, rec, strict=True), lint_release_notes(ok_action_md, rec, strict=True)

# Impact section omits the 2-bullet legend and Links omits non-linked multi-crate plain text.
multi_crate_rec = json.loads(json.dumps(rec))
multi_crate_rec["crate_releases"] = [
    {"name": f"zebra-c{i}", "version": "1.0.0"} for i in range(3)
]
multi_crate_rec["impact_rows"] = [
    {"setup": "Monitoring", "replace_and_restart": "yes_integrations", "summary": "Update dashboards."}
]
multi_crate_md = render_mod.render_github(multi_crate_rec, sha256_short(b"mc"))
assert "- **No, change setup first:**" not in multi_crate_md, multi_crate_md
assert "per-crate `CHANGELOG.md` files" not in multi_crate_md, multi_crate_md

# Multiple release_actions for the same setup group into one row prioritizing "before".
dup_setup_rec = json.loads(json.dumps(rec))
dup_setup_rec["release_actions"] = [
    {"timing": "alongside", "title": "Custom builds", "text": "If you use CI, update cache keys."},
    {"timing": "before", "title": "Custom builds", "text": "If you enable --features foo, remove it."},
]
dup_rows = render_mod.build_impact_rows(dup_setup_rec, dup_setup_rec["entries"])
assert len(dup_rows) == 1 and dup_rows[0][0] == "**Custom builds**", dup_rows
assert dup_rows[0][1] == "**No, change setup first**" and "2 upgrade actions" in dup_rows[0][2], dup_rows

# Halt-height-only eos overlay renders the halt block rather than falling back to source-file text.
halt_only_rec = json.loads(json.dumps(rec))
halt_only_rec["summary"] = "Zebra 7.3.2 routine release."
halt_only_rec["eos"] = {"panic_after_days": 16, "halt_height": 3684728}
halt_only_md = render_mod.render_github(halt_only_rec, sha256_short(b"ho"))
assert "stops at block 3,684,728" in halt_only_md, halt_only_md

# Curated impact_row claiming yes_integrations contradicts a matching Change setup first action.
bad_verdict_rec = json.loads(json.dumps(rec))
bad_verdict_rec["release_actions"] = [
    {"timing": "before", "title": "Node configuration", "text": "Before upgrading, remove the obsolete key."}
]
bad_verdict_rec["impact_rows"] = [
    {"setup": "Node configuration", "replace_and_restart": "yes_integrations", "summary": "Update config."}
]
bad_verdict_md = render_mod.render_github(bad_verdict_rec, sha256_short(b"bv"))
assert lint_release_notes(bad_verdict_md, bad_verdict_rec, strict=True), "expected contradictory impact_row verdict to fail lint"

# Curated standard role row claiming yes_integrations also contradicts a breaking area: node entry.
bad_role_rec = json.loads(json.dumps(rec))
bad_role_rec["entries"][0]["kind"] = "breaking"
bad_role_rec["entries"][0]["area"] = "node"
bad_role_rec["entries"][0]["action"] = "Before upgrading, remove the obsolete config key."
bad_role_rec["impact_rows"] = [
    {"setup": "Fleet and observability", "replace_and_restart": "yes_integrations", "summary": "Update config."}
]
bad_role_md = render_mod.render_github(bad_role_rec, sha256_short(b"br"))
assert lint_release_notes(bad_role_md, bad_role_rec, strict=True), "expected contradictory role verdict to fail lint"

# Changed entry with "Before upgrading," prefix also contradicts a Fleet and observability yes_integrations row.
bad_prefix_rec = json.loads(json.dumps(rec))
bad_prefix_rec["entries"][0]["kind"] = "Changed"
bad_prefix_rec["entries"][0]["area"] = "node"
bad_prefix_rec["entries"][0]["action"] = "Before upgrading, back up your config."
bad_prefix_rec["impact_rows"] = [
    {"setup": "Fleet and observability", "replace_and_restart": "yes_integrations", "summary": "Update config."}
]
bad_prefix_md = render_mod.render_github(bad_prefix_rec, sha256_short(b"bp"))
assert lint_release_notes(bad_prefix_md, bad_prefix_rec, strict=True), "expected Before upgrading prefix to contradict yes_integrations role row"

# Mixed-source entry + release_action for the same standard role merge into one row prioritizing "before".
mixed_role_rec = json.loads(json.dumps(rec))
mixed_role_rec["entries"][0]["kind"] = "Changed"
mixed_role_rec["entries"][0]["area"] = "node"
mixed_role_rec["entries"][0]["action"] = "If you query metrics, update dashboards."
mixed_role_rec["release_actions"] = [
    {"timing": "before", "title": "Fleet and observability", "text": "Before upgrading, remove old TOML key."}
]
mixed_rows = render_mod.build_impact_rows(mixed_role_rec, mixed_role_rec["entries"])
assert len(mixed_rows) == 1 and mixed_rows[0][0] == "**Fleet and observability**", mixed_rows
assert mixed_rows[0][1] == "**No, change setup first**" and "2 upgrade actions" in mixed_rows[0][2], mixed_rows

# Deduplicated before promotion of an alongside node entry contradicts a Fleet and observability yes_integrations row.
promo_rec = json.loads(json.dumps(rec))
promo_rec["entries"][0]["kind"] = "Changed"
promo_rec["entries"][0]["area"] = "node"
promo_rec["entries"][0]["action"] = "If you use --old, remove it."
promo_rec["release_actions"] = [
    {"timing": "before", "title": "Node configuration", "text": "If you use --old, remove it."}
]
promo_rec["impact_rows"] = [
    {"setup": "Fleet and observability", "replace_and_restart": "yes_integrations", "summary": "Update config."}
]
promo_md = render_mod.render_github(promo_rec, sha256_short(b"pr"))
assert lint_release_notes(promo_md, promo_rec, strict=True), "expected promoted before action to contradict yes_integrations role row"

bad_cases = [
    ("extra H1 heading", valid.replace("## Full changelog", "# Extra H1")),
    ("missing blank after summary", valid.replace("</summary>\n\n", "</summary>\n")),
    ("anchor link", valid.replace("7.3.2", "[link](#what-you-need-to-do)", 1)),
    ("mermaid block", valid.replace("## Full changelog", "```mermaid\ngraph TD\n```\n\n## Full changelog")),
    ("tilde mermaid block", valid.replace("## Full changelog", "~~~mermaid\ngraph TD\n~~~\n\n## Full changelog")),
    ("four-backtick mermaid block", valid.replace("## Full changelog", "````mermaid\ngraph TD\n````\n\n## Full changelog")),
    ("mismatched fence length", valid.replace("## Full changelog", "````text\nhello\n```\n\n## Full changelog")),
    ("mismatched fence char", valid.replace("## Full changelog", "```text\nhello\n~~~\n\n## Full changelog")),
    ("nested alert", valid.replace("- Fixed internal edge case.", "> [!NOTE]\n> nested")),
    ("over 52 above-fold lines", valid.replace("<!-- zebra-release-notes:v1 ", "line\n" * 50 + "<!-- zebra-release-notes:v1 ")),
    ("over 5200 above-fold bytes", valid.replace("7.3.2", "A" * 5400, 1)),
    ("over 300-char action bullet", valid.replace("## Full changelog", "## What you need to do\n\n### Change setup first\n\n- **Big action:** If you do X, " + ("a" * 290) + "\n\n## Full changelog")),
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
)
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
