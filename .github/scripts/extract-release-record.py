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

import yaml

sys.dont_write_bytecode = True
SCRIPT_DIR = Path(__file__).resolve().parent
sys.path.insert(0, str(SCRIPT_DIR))

from changie_yaml import parse_changie_fragment  # noqa: E402
from release_notes_model import (  # noqa: E402
    AREAS,
    GHSA_RE,
    KIND_PRIORITY,
    deep_merge_overlay,
    extract_db_format,
    extract_eos_constants,
    infer_detail_group,
    normalize_inline_text,
)

SEMVER_TAG_RE = re.compile(r"^v(\d+)\.(\d+)\.(\d+)$")
CARGO_VERSION_RE = re.compile(r'^\s*version\s*=\s*"([^"]+)"', re.MULTILINE)
PACKAGE_SECTION_RE = re.compile(r"(?ms)^\[package\]\s*\n(.*?)(?:^\[|\Z)")

EDITORIAL_KEYS = (
    "summary",
    "upgrade_path",
    "top_alert",
    "crate_links_label",
    "blog",
    "impact_rows",
    "release_actions",
    "notices",
    "eos_summary",
    "drop_in_verified",
    "entry_overrides",
)
ALLOWED_OVERLAY_KEYS = frozenset(EDITORIAL_KEYS) | {"open_checks", "eos"}


def run_git(args: list[str]) -> str:
    """Run git and return stdout."""
    return subprocess.check_output(["git", *args], text=True)


def git_show_optional(rev: str, path: str) -> str | None:
    """Read a file from a git revision or `WORKTREE`, returning None if absent."""
    if rev == "WORKTREE":
        repo_root = Path(run_git(["rev-parse", "--show-toplevel"]).strip())
        target = repo_root / path
        return target.read_text(encoding="utf-8") if target.is_file() else None
    proc = subprocess.run(["git", "show", f"{rev}:{path}"], capture_output=True, text=True, check=False)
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
    parts = ver.lstrip("v").split("-", 1)[0].split(".")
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
    return (tup, clean) if target_core is None or tup < target_core else None


def _fallback_previous_tag(base_rev: str, target_core: tuple[int, int, int] | None) -> str:
    base_ver = extract_package_version(git_show_optional(base_rev, "zebrad/Cargo.toml"))
    cand = _tag_candidate(f"v{base_ver}", target_core) if base_ver else None
    return cand[1] if cand is not None else ""


def detect_previous_tag(base_rev: str, version: str) -> str:
    """Pick the highest stable `vX.Y.Z` tag below `version`, or `v<base>`."""
    target_core = parse_semver_tuple(version)
    proc = subprocess.run(["git", "tag", "--list", "v*"], capture_output=True, text=True, check=False)
    tags = proc.stdout.splitlines() if proc.returncode == 0 else []
    candidates = [cand for tag in tags if (cand := _tag_candidate(tag, target_core)) is not None]
    return sorted(candidates)[-1][1] if candidates else _fallback_previous_tag(base_rev, target_core)


def _tsv_crate_entry(line: str) -> dict[str, str] | None:
    parts = line.strip().split("\t")
    return {"name": parts[0], "version": parts[1]} if len(parts) >= 2 and parts[0] != "zebrad" else None


def _crates_from_tsv(releases_tsv: Path) -> list[dict[str, str]]:
    if not releases_tsv.is_file():
        raise SystemExit(f"ERROR: Releases TSV file not found: {releases_tsv}")
    lines = releases_tsv.read_text(encoding="utf-8").splitlines()
    crates = [entry for line in lines if (entry := _tsv_crate_entry(line)) is not None]
    return sorted(crates, key=lambda c: c["name"])


def _changie_crate_projects(base_rev: str) -> list[str]:
    cfg_text = git_show_optional(base_rev, ".changie.yaml")
    if not cfg_text:
        return []
    data = yaml.safe_load(cfg_text) or {}
    projects = data.get("projects") if isinstance(data, dict) else []
    return [
        str(p["key"])
        for p in (projects or [])
        if isinstance(p, dict) and p.get("key") and p["key"] != "zebrad"
    ]


def extract_crate_releases(base_rev: str, target_rev: str, releases_tsv: Path | None) -> list[dict[str, str]]:
    """Collect released library crates from TSV plan or changed `Cargo.toml` versions."""
    if releases_tsv is not None:
        return _crates_from_tsv(releases_tsv)
    crates: list[dict[str, str]] = []
    for crate in _changie_crate_projects(base_rev):
        old_v = extract_package_version(git_show_optional(base_rev, f"{crate}/Cargo.toml"))
        new_v = extract_package_version(git_show_optional(target_rev, f"{crate}/Cargo.toml"))
        if new_v and new_v != old_v:
            crates.append({"name": crate, "version": new_v})
    return sorted(crates, key=lambda c: c["name"])


def _parse_zebrad_fragment(base_rev: str, path: str) -> dict[str, Any] | None:
    content = git_show_optional(base_rev, path)
    if content is None:
        return None
    parsed = parse_changie_fragment(content)
    if parsed.get("project") != "zebrad":
        return None
    kind = str(parsed.get("kind", "Changed"))
    body = normalize_inline_text(str(parsed.get("body", "")))
    if body.startswith("Updated the following local packages:"):
        return None
    custom = parsed.get("custom") if isinstance(parsed.get("custom"), dict) else {}
    area = str(custom.get("Area", "")).strip()
    area = area if area in AREAS else ""
    ghsas = sorted({m.upper()[:5] + m[5:].lower() for m in GHSA_RE.findall(body)})
    return {
        "id": Path(path).stem,
        "kind": kind,
        "area": area,
        "group": infer_detail_group(kind, area),
        "body": body,
        "action": normalize_inline_text(str(custom.get("Action", ""))),
        "notice": normalize_inline_text(str(custom.get("Notice", ""))),
        "ghsas": ghsas,
        "source_ref": path,
    }


def extract_entries(base_rev: str) -> list[dict[str, Any]]:
    """Extract all unreleased `zebrad` changie fragments at `base_rev`."""
    proc = subprocess.run(
        ["git", "ls-tree", "-r", "--full-tree", "--name-only", base_rev, ".changes/unreleased"],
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


def _missing_breaking_action(entry: dict[str, Any]) -> bool:
    return entry.get("kind") in ("breaking", "Removed") and not entry.get("action")


def initial_open_checks(entries: list[dict[str, Any]], eos: dict[str, Any] | None) -> list[str]:
    """Build concise maintainer verification items before release approval."""
    checks: list[str] = []
    if not entries:
        checks.append("Confirm whether zebrad should be released with zero non-dependency fragments.")
    if any(_missing_breaking_action(e) for e in entries):
        checks.append("Add custom.Action / entry_overrides for breaking/Removed entries missing actions.")
    if not any(e.get("action") for e in entries):
        checks.append(
            "Confirm Drop-in Test passes or add Release PR actions (set drop_in_verified: true only if zero actions apply)."
        )
    if eos is not None:
        checks.append(f"Confirm EOS support window ({eos['panic_after_days']} days) and exact halt heights/dates.")
    checks.append("Review generated summary, role table, and approve release notes.")
    return checks


def _build_base_record(args: argparse.Namespace, base_sha: str, previous_tag: str) -> dict[str, Any]:
    release_date = args.release_date or run_git(["show", "-s", "--format=%cs", base_sha]).strip()
    eos_src = git_show_optional(args.target_rev, "zebrad/src/components/sync/end_of_support.rs") or ""
    eos = extract_eos_constants(eos_src)
    db = extract_db_format(git_show_optional(args.target_rev, "zebra-state/src/constants.rs") or "")
    entries = extract_entries(base_sha)
    return {
        "schema_version": 1,
        "version": args.version,
        "previous_tag": previous_tag,
        "release_date": release_date,
        "base_rev": base_sha,
        "summary": "",
        "upgrade_path": "",
        "top_alert": None,
        "eos": eos,
        "database": db,
        "crate_releases": extract_crate_releases(base_sha, args.target_rev, args.releases_tsv),
        "crate_links_label": "",
        "blog": {"url": ""},
        "impact_rows": [],
        "release_actions": [],
        "notices": [],
        "eos_summary": "",
        "drop_in_verified": False,
        "entry_overrides": {},
        "open_checks": initial_open_checks(entries, eos),
        "entries": entries,
    }


def _load_matching_existing(output_path: Path, expected_version: str) -> dict[str, Any] | None:
    if not output_path.is_file():
        return None
    existing = json.loads(output_path.read_text(encoding="utf-8"))
    existing_ver = str(existing.get("version", "")).strip()
    if existing_ver and existing_ver != expected_version:
        raise SystemExit(
            f"ERROR: Existing record {output_path} is for version {existing_ver!r}, not {expected_version!r}."
        )
    return existing


_ALLOWED_EOS_OVERLAY_KEYS = frozenset({"warn_height", "halt_height"})


def _validate_eos_overlay(overlay: dict[str, Any], overlay_path: Path) -> None:
    if "eos" not in overlay:
        return
    eos = overlay["eos"]
    if not isinstance(eos, dict):
        raise SystemExit(f"ERROR: Overlay {overlay_path} field 'eos' must be a JSON object.")
    bad = sorted(set(eos) - _ALLOWED_EOS_OVERLAY_KEYS)
    if bad:
        raise SystemExit(
            f"ERROR: Overlay {overlay_path} sets disallowed eos keys {bad}; only warn_height and halt_height are allowed."
        )


def _load_validated_overlay(overlay_path: Path) -> dict[str, Any]:
    overlay = json.loads(overlay_path.read_text(encoding="utf-8"))
    if not isinstance(overlay, dict):
        raise SystemExit(f"ERROR: Overlay {overlay_path} must be a JSON object.")
    unknown = sorted(set(overlay) - ALLOWED_OVERLAY_KEYS)
    if unknown:
        raise SystemExit(
            f"ERROR: Overlay {overlay_path} sets disallowed keys {unknown}; only editorial fields and open_checks are allowed."
        )
    _validate_eos_overlay(overlay, overlay_path)
    return overlay


_EOS_BASE_KEYS = ("estimated_release_height", "panic_after_days", "warn_after_expr")


def _eos_base(eos: Any) -> dict[str, Any]:
    return {k: eos.get(k) for k in _EOS_BASE_KEYS} if isinstance(eos, dict) else {}


def _merge_existing_eos(record: dict[str, Any], existing: dict[str, Any]) -> bool:
    old_eos = existing.get("eos")
    new_eos = record.get("eos")
    if _eos_base(old_eos) != _eos_base(new_eos):
        return True
    if isinstance(old_eos, dict) and isinstance(new_eos, dict):
        for key, val in old_eos.items():
            if key not in new_eos:
                new_eos[key] = val
    return False


def _merge_existing_fields(record: dict[str, Any], existing: dict[str, Any]) -> None:
    for key in EDITORIAL_KEYS:
        if key in existing:
            record[key] = existing[key]
    if "open_checks" in existing:
        record["open_checks"] = list(existing["open_checks"])


_CHANGED_INPUTS_NOTE = "Fragments or release constants changed since last review."


def _flag_changed_inputs(record: dict[str, Any], existing: dict[str, Any], force_reopen: bool) -> None:
    entries_changed = existing.get("entries", []) != record.get("entries", [])
    db_changed = existing.get("database") != record.get("database")
    if any((entries_changed, force_reopen, db_changed)):
        if _CHANGED_INPUTS_NOTE not in record["open_checks"]:
            record["open_checks"].append(_CHANGED_INPUTS_NOTE)


def _apply_existing_and_overlay(args: argparse.Namespace, record: dict[str, Any]) -> dict[str, Any]:
    existing = _load_matching_existing(args.output, str(record.get("version", "")))
    force_reopen = False
    if existing is not None:
        _merge_existing_fields(record, existing)
        eos_changed = _merge_existing_eos(record, existing)
        already_flagged = _CHANGED_INPUTS_NOTE in (existing.get("open_checks") or [])
        force_reopen = eos_changed or already_flagged
    if args.overlay:
        record = deep_merge_overlay(record, _load_validated_overlay(args.overlay))
    if existing is not None:
        _flag_changed_inputs(record, existing, force_reopen)
    return record


def _verify_git_revs(args: argparse.Namespace) -> str:
    base_sha = run_git(["rev-parse", "--verify", f"{args.base_rev}^{{commit}}"]).strip()
    if args.target_rev != "WORKTREE":
        run_git(["rev-parse", "--verify", f"{args.target_rev}^{{commit}}"])
    if args.previous_tag:
        run_git(["rev-parse", "--verify", f"{args.previous_tag}^{{commit}}"])
    return base_sha


def _parse_args() -> argparse.Namespace:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--base-rev", required=True, help="Git revision holding unreleased fragments")
    parser.add_argument("--target-rev", default="WORKTREE", help="Git revision or WORKTREE for code constants")
    parser.add_argument("--version", required=True, help="Planned zebrad version without 'v' prefix")
    parser.add_argument("--previous-tag", default="", help="Previous zebrad git tag (default: auto-detect)")
    parser.add_argument("--releases-tsv", type=Path, help="Optional <package>\\t<version> TSV plan")
    parser.add_argument("--release-date", default="", help="Release YYYY-MM-DD (default: base commit date)")
    parser.add_argument("--overlay", type=Path, help="Optional JSON overlay for editorial fields")
    parser.add_argument("--output", type=Path, required=True, help="Output JSON release record path")
    return parser.parse_args()


def main() -> int:
    args = _parse_args()
    base_sha = _verify_git_revs(args)
    previous_tag = args.previous_tag or detect_previous_tag(base_sha, args.version)
    record = _build_base_record(args, base_sha, previous_tag)
    record = _apply_existing_and_overlay(args, record)

    args.output.parent.mkdir(parents=True, exist_ok=True)
    args.output.write_text(json.dumps(record, indent=2) + "\n", encoding="utf-8")
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
