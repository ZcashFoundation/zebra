#!/usr/bin/env python3
"""Extract a deterministic structured release record for `zebrad` from git and changie."""

from __future__ import annotations

import argparse
import json
import re
import subprocess
import sys
from pathlib import Path
from typing import Any

sys.dont_write_bytecode = True
SCRIPT_DIR = Path(__file__).resolve().parent
sys.path.insert(0, str(SCRIPT_DIR))

from changie_yaml import parse_changie_fragment  # noqa: E402
from release_notes_model import (  # noqa: E402
    AREAS,
    GHSA_RE,
    KIND_PRIORITY,
    deep_merge_overlay,
    entry_fingerprint,
    extract_activation_schedule,
    extract_db_format,
    extract_eos_constants,
    infer_detail_group,
    normalize_inline_text,
    sanitize_embargoed_record,
)

SEMVER_TAG_RE = re.compile(r"^v(\d+)\.(\d+)\.(\d+)$")
CARGO_VERSION_RE = re.compile(r'^\s*version\s*=\s*"([^"]+)"', re.MULTILINE)
PACKAGE_SECTION_RE = re.compile(r"(?ms)^\[package\]\s*\n(.*?)(?:^\[|\Z)")
PROJECTS_BLOCK_RE = re.compile(r"(?m)^projects:\n((?:[ \t#].*\n|\n)*)")

EDITORIAL_KEYS = (
    "summary",
    "urgency",
    "top_alert",
    "crate_links_label",
    "blog",
    "role_notes",
    "release_actions",
    "notices",
    "eos_summary",
    "database_and_rollback",
    "recovery",
    "drop_in_verified",
    "embargoed",
    "entry_overrides",
)


def run_git(args: list[str]) -> str:
    """Run git and return stdout."""
    return subprocess.check_output(["git", *args], text=True)


def git_show_optional(rev: str, path: str) -> str | None:
    """Read a file from a git revision or `WORKTREE`, returning None if absent."""
    if rev == "WORKTREE":
        target = Path(path)
        return target.read_text(encoding="utf-8") if target.is_file() else None
    proc = subprocess.run(
        ["git", "show", f"{rev}:{path}"],
        capture_output=True,
        text=True,
        check=False,
    )
    return proc.stdout if proc.returncode == 0 else None


def extract_package_version(cargo_toml: str | None) -> str | None:
    """Read `[package].version` from Cargo.toml text."""
    if not cargo_toml:
        return None
    sec_m = PACKAGE_SECTION_RE.search(cargo_toml)
    if not sec_m:
        return None
    ver_m = CARGO_VERSION_RE.search(sec_m.group(1))
    return ver_m.group(1) if ver_m else None


def parse_semver_tuple(ver: str) -> tuple[int, int, int] | None:
    """Parse X.Y.Z core into an integer tuple."""
    core = ver.lstrip("v").split("-", 1)[0]
    parts = core.split(".")
    if len(parts) != 3 or not all(p.isdigit() for p in parts):
        return None
    return int(parts[0]), int(parts[1]), int(parts[2])


def _tag_candidate(
    tag: str, target_core: tuple[int, int, int] | None
) -> tuple[tuple[int, int, int], str] | None:
    clean = tag.strip()
    m = SEMVER_TAG_RE.match(clean)
    if not m:
        return None
    tup = (int(m.group(1)), int(m.group(2)), int(m.group(3)))
    if target_core is None or tup < target_core:
        return tup, clean
    return None


def detect_previous_tag(base_rev: str, version: str) -> str:
    """Pick the highest stable `vX.Y.Z` tag below `version`, or `v<base>`."""
    target_core = parse_semver_tuple(version)
    proc = subprocess.run(["git", "tag", "--list", "v*"], capture_output=True, text=True, check=False)
    tags = proc.stdout.splitlines() if proc.returncode == 0 else []

    candidates = [cand for tag in tags if (cand := _tag_candidate(tag, target_core)) is not None]
    if candidates:
        return sorted(candidates)[-1][1]

    base_ver = extract_package_version(git_show_optional(base_rev, "zebrad/Cargo.toml"))
    return f"v{base_ver}" if base_ver else ""


def _parse_release_row(raw_line: str) -> dict[str, str] | None:
    line = raw_line.strip()
    if not line:
        return None
    pkg, ver = line.split("\t", 1)
    return {"name": pkg, "version": ver} if pkg != "zebrad" else None


def _read_releases_tsv(releases_tsv: Path) -> list[dict[str, str]]:
    lines = releases_tsv.read_text(encoding="utf-8").splitlines()
    rows = [row for ln in lines if (row := _parse_release_row(ln)) is not None]
    return sorted(rows, key=lambda r: r["name"])


def _read_changie_projects(base_rev: str) -> list[str]:
    changie_cfg = git_show_optional(base_rev, ".changie.yaml") or ""
    block_m = PROJECTS_BLOCK_RE.search(changie_cfg + "\n")
    if not block_m:
        return []
    keys = re.findall(r"(?m)^\s+key:\s+(\S+)", block_m.group(1))
    return sorted(k for k in keys if k != "zebrad")


def extract_crate_releases(
    base_rev: str, target_rev: str, releases_tsv: Path | None
) -> list[dict[str, str]]:
    """Collect released workspace crates alongside zebrad."""
    if releases_tsv and releases_tsv.is_file():
        return _read_releases_tsv(releases_tsv)

    bumped: list[dict[str, str]] = []
    for pkg in _read_changie_projects(base_rev):
        base_v = extract_package_version(git_show_optional(base_rev, f"{pkg}/Cargo.toml"))
        tgt_v = extract_package_version(git_show_optional(target_rev, f"{pkg}/Cargo.toml"))
        if tgt_v and base_v != tgt_v:
            bumped.append({"name": pkg, "version": tgt_v})
    return bumped


def _build_entry_dict(path: str, parsed: dict[str, Any], body: str) -> dict[str, Any]:
    kind = str(parsed.get("kind", "")).strip()
    custom = parsed.get("custom", {})
    raw_area = str(custom.get("Area", "")).strip() if isinstance(custom, dict) else ""
    area = raw_area if raw_area in AREAS else ""
    action_raw = str(custom.get("Action", "")) if isinstance(custom, dict) else ""
    notice_raw = str(custom.get("Notice", "")) if isinstance(custom, dict) else ""
    return {
        "id": Path(path).stem,
        "source_ref": path,
        "kind": kind,
        "body": body,
        "area": area,
        "group": infer_detail_group(kind, area, body),
        "action": normalize_inline_text(action_raw),
        "notice": normalize_inline_text(notice_raw),
        "ghsas": sorted(set(GHSA_RE.findall(body))),
    }


def _parse_zebrad_fragment(base_rev: str, path: str) -> dict[str, Any] | None:
    if Path(path).name.endswith("-dependencies.yaml"):
        return None
    raw = git_show_optional(base_rev, path)
    if raw is None:
        return None
    parsed = parse_changie_fragment(raw)
    if parsed.get("project") != "zebrad":
        return None
    body = normalize_inline_text(str(parsed.get("body", "")))
    if body.startswith("Updated the following local packages:"):
        return None
    return _build_entry_dict(path, parsed, body)


def extract_entries(base_rev: str) -> list[dict[str, Any]]:
    """Read unreleased `zebrad` changie fragments from `base_rev` deterministically."""
    proc = subprocess.run(
        ["git", "ls-tree", "--name-only", base_rev, ".changes/unreleased/"],
        capture_output=True,
        text=True,
        check=False,
    )
    if proc.returncode != 0:
        return []

    paths = sorted(p for p in proc.stdout.splitlines() if p.endswith(".yaml"))
    entries = [e for p in paths if (e := _parse_zebrad_fragment(base_rev, p)) is not None]
    entries.sort(key=lambda e: (KIND_PRIORITY.get(e["kind"], 99), e["id"]))
    return entries


def extract_eos_for_rev(rev: str) -> dict[str, Any] | None:
    """Compute EOS constants at `rev` using that revision's activation schedule."""
    if not rev:
        return None
    eos_src = git_show_optional(rev, "zebrad/src/components/sync/end_of_support.rs")
    if not eos_src:
        return None
    consts = git_show_optional(rev, "zebra-chain/src/parameters/constants.rs") or ""
    nu_src = git_show_optional(rev, "zebra-chain/src/parameters/network_upgrade.rs") or ""
    return extract_eos_constants(eos_src, extract_activation_schedule(consts, nu_src))


def _missing_breaking_action(entry: dict[str, Any]) -> bool:
    return entry.get("kind") in ("breaking", "Removed") and not entry.get("action")


def _entry_open_checks(entries: list[dict[str, Any]]) -> list[str]:
    checks: list[str] = []
    if not entries:
        checks.append("Confirm whether zebrad should be released with zero non-dependency fragments.")
    if any(_missing_breaking_action(e) for e in entries):
        checks.append("Add custom.Action / entry_overrides for breaking/Removed entries missing actions.")
    if not any(e.get("action") for e in entries):
        checks.append(
            "Confirm Drop-in Test passes or add Release PR actions (set drop_in_verified: true only if zero actions apply)."
        )
    if any(e.get("kind") == "Security" for e in entries):
        checks.append("Verify security advisory disclosure state (set embargoed: true if advisories are not yet public).")
    return checks


def initial_open_checks(
    entries: list[dict[str, Any]], eos: dict[str, Any] | None, db: dict[str, Any] | None
) -> list[str]:
    """Build concrete maintainer verification items before release approval."""
    checks = _entry_open_checks(entries)
    if db is not None:
        checks.append(
            f"Confirm database v{db['major']}.{db['minor']}.{db['patch']} rollback/downgrade compatibility and new zebrad.toml key caveats."
        )
    if eos is not None:
        checks.append(
            f"Confirm EOS support window ({eos['panic_after_days']} days, halt {eos['halt_height']:,}) and any earlier still-supported release halt dates."
        )
    checks.append("Review generated summary, role notes, and approve release notes.")
    return checks


def _append_unique(items: list[str], message: str) -> None:
    if message not in items:
        items.append(message)


def _fragment_delta_checks(
    checks: list[str], cur_fp: dict[str, str], prev_fp: dict[str, str]
) -> None:
    added = sorted(set(cur_fp) - set(prev_fp))
    removed = sorted(set(prev_fp) - set(cur_fp))
    modified = sorted(k for k in set(cur_fp) & set(prev_fp) if cur_fp[k] != prev_fp[k])
    if added:
        _append_unique(checks, "Review newly added fragments: " + ", ".join(added))
    if removed:
        _append_unique(checks, "Review removed fragments: " + ", ".join(removed))
    if modified:
        _append_unique(checks, "Review edited fragments: " + ", ".join(modified))


def _state_change_checks(checks: list[str], existing: dict[str, Any], record: dict[str, Any]) -> None:
    eos_changed = existing.get("eos") != record["eos"] or existing.get("previous_eos") != record["previous_eos"]
    db_changed = (
        existing.get("database") != record["database"]
        or existing.get("previous_database") != record["previous_database"]
    )
    if eos_changed:
        _append_unique(checks, "Confirm updated EOS support deadlines.")
    if db_changed:
        _append_unique(checks, "Confirm updated database compatibility guidance.")


def _prev_fingerprints(existing: dict[str, Any]) -> dict[str, str]:
    prev_fp = existing.get("entry_fingerprints")
    if isinstance(prev_fp, dict) and prev_fp:
        return dict(prev_fp)
    return {e["id"]: entry_fingerprint(e) for e in existing.get("entries", []) if "id" in e}


def _merge_existing_record(record: dict[str, Any], existing: dict[str, Any]) -> None:
    for key in EDITORIAL_KEYS:
        if key in existing:
            record[key] = existing[key]
    if "open_checks" in existing:
        record["open_checks"] = list(existing["open_checks"])


def _reopen_delta_checks(record: dict[str, Any], existing: dict[str, Any]) -> None:
    checks = list(record.get("open_checks") or [])
    _fragment_delta_checks(checks, record["entry_fingerprints"], _prev_fingerprints(existing))
    _state_change_checks(checks, existing, record)
    record["open_checks"] = checks


def _db_for_optional_rev(rev: str) -> dict[str, int] | None:
    if not rev:
        return None
    return extract_db_format(git_show_optional(rev, "zebra-state/src/constants.rs") or "")


def _build_base_record(args: argparse.Namespace, base_sha: str, previous_tag: str) -> dict[str, Any]:
    release_date = args.release_date or run_git(["show", "-s", "--format=%cs", base_sha]).strip()
    eos = extract_eos_for_rev(args.target_rev)
    db = extract_db_format(git_show_optional(args.target_rev, "zebra-state/src/constants.rs") or "")
    entries = extract_entries(base_sha)
    return {
        "schema_version": 1,
        "version": args.version,
        "previous_tag": previous_tag,
        "release_date": release_date,
        "base_rev": base_sha,
        "summary": "",
        "urgency": "",
        "top_alert": None,
        "eos": eos,
        "previous_eos": extract_eos_for_rev(previous_tag),
        "database": db,
        "previous_database": _db_for_optional_rev(previous_tag),
        "crate_releases": extract_crate_releases(base_sha, args.target_rev, args.releases_tsv),
        "crate_links_label": "",
        "blog": {"url": ""},
        "role_notes": {},
        "release_actions": [],
        "notices": [],
        "eos_summary": "",
        "database_and_rollback": "",
        "recovery": "",
        "drop_in_verified": False,
        "embargoed": bool(args.embargoed),
        "entry_overrides": {},
        "entry_fingerprints": {e["id"]: entry_fingerprint(e) for e in entries},
        "open_checks": initial_open_checks(entries, eos, db),
        "entries": entries,
    }


def _apply_existing_and_overlay(args: argparse.Namespace, record: dict[str, Any]) -> dict[str, Any]:
    existing: dict[str, Any] | None = None
    if args.output.is_file():
        existing = json.loads(args.output.read_text(encoding="utf-8"))
        _merge_existing_record(record, existing)
    if args.overlay:
        record = deep_merge_overlay(record, json.loads(args.overlay.read_text(encoding="utf-8")))
    if existing is not None:
        _reopen_delta_checks(record, existing)
    if args.embargoed:
        record["embargoed"] = True
    return record


def _report_leaks(leak_errors: list[str]) -> int:
    for err in leak_errors:
        print(f"::error title=Embargo disclosure violation::{err}", file=sys.stderr)
    return 1


def _parse_args() -> argparse.Namespace:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--base-rev", required=True, help="Git revision holding unreleased fragments")
    parser.add_argument("--target-rev", default="WORKTREE", help="Git revision or WORKTREE for code constants")
    parser.add_argument("--version", required=True, help="Planned zebrad version without 'v' prefix")
    parser.add_argument("--previous-tag", default="", help="Previous zebrad git tag (default: auto-detect)")
    parser.add_argument("--releases-tsv", type=Path, help="Optional <package>\\t<version> TSV plan")
    parser.add_argument("--release-date", default="", help="Release YYYY-MM-DD (default: base commit date)")
    parser.add_argument("--overlay", type=Path, help="Optional JSON overlay for editorial fields")
    parser.add_argument("--embargoed", action="store_true", help="Redact Security entries in the public record")
    parser.add_argument("--output", type=Path, required=True, help="Output JSON release record path")
    return parser.parse_args()


def main() -> int:
    args = _parse_args()
    base_sha = run_git(["rev-parse", args.base_rev]).strip()
    previous_tag = args.previous_tag or detect_previous_tag(base_sha, args.version)
    record = _build_base_record(args, base_sha, previous_tag)
    record = _apply_existing_and_overlay(args, record)

    leak_errors = sanitize_embargoed_record(record)
    if leak_errors:
        return _report_leaks(leak_errors)

    args.output.parent.mkdir(parents=True, exist_ok=True)
    args.output.write_text(json.dumps(record, indent=2) + "\n", encoding="utf-8")
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
