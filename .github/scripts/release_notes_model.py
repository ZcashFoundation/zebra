"""Domain constants, EOS/DB extractors, and entry helpers for zebrad release notes."""

from __future__ import annotations

import hashlib
import re
from typing import Any

AREAS = (
    "node",
    "mining",
    "rpc-grpc",
    "state",
    "observability",
    "network-mempool",
    "build-packaging",
)

ROLE_VALIDATORS = "Fleet and observability"
ROLE_MINERS = "Miners and pools"
ROLE_RPC = "RPC, gRPC, and indexer operators"
ROLE_STATE = "Direct-state operators"

ROLE_ORDER = (
    ROLE_VALIDATORS,
    ROLE_MINERS,
    ROLE_RPC,
    ROLE_STATE,
)

ROLE_DISPLAY_LABELS = {
    ROLE_VALIDATORS: "**Fleet and observability**",
    ROLE_MINERS: "**Miners and pools**",
    ROLE_RPC: "**RPC, gRPC, and indexer operators**",
    ROLE_STATE: "**Direct-state operators**",
}

AREA_TITLES = {
    "node": "Node configuration",
    "mining": "Miners and pools",
    "rpc-grpc": "RPC, gRPC, and indexer operators",
    "state": "Direct-state operators",
    "observability": "Monitoring and observability",
    "network-mempool": "Networking and mempool",
    "build-packaging": "Custom builds and packaging",
}

AREA_TO_ROLE = {
    "node": ROLE_VALIDATORS,
    "observability": ROLE_VALIDATORS,
    "network-mempool": ROLE_VALIDATORS,
    "build-packaging": ROLE_VALIDATORS,
    "mining": ROLE_MINERS,
    "rpc-grpc": ROLE_RPC,
    "state": ROLE_STATE,
}

DETAIL_GROUPS = (
    ("security", "Security Advisories"),
    ("network-upgrade", "Network Upgrade"),
    ("breaking", "Breaking Operator Changes"),
    ("mining", "Mining & Block Templates"),
    ("rpc-grpc", "RPC, gRPC & Wallet Interfaces"),
    ("network-mempool", "Networking, Sync & Mempool"),
    ("observability", "Observability, Metrics & Logging"),
    ("state", "Verification, State & Consensus"),
    ("build-packaging", "Install, Containers & Dependencies"),
)

AREA_TO_GROUP = {
    "mining": "mining",
    "rpc-grpc": "rpc-grpc",
    "network-mempool": "network-mempool",
    "observability": "observability",
    "state": "state",
    "build-packaging": "build-packaging",
    "node": "state",
}

KIND_PRIORITY = {
    "Security": 0,
    "network-upgrade": 1,
    "breaking": 2,
    "Removed": 3,
    "Changed": 4,
    "Deprecated": 5,
    "Added": 6,
    "Fixed": 7,
}

GHSA_RE = re.compile(r"\bGHSA-[a-z0-9]{4}-[a-z0-9]{4}-[a-z0-9]{4}\b", re.IGNORECASE)
MAX_NOTICES = 5

VERDICT_NO = "**No, change setup first**"
VERDICT_YES_INTEGRATIONS = "**Yes, then update integrations**"

_EOS_PANIC_RE = re.compile(r"pub const EOS_PANIC_AFTER:\s*\w+\s*=\s*([\d_]+)\s*;")
_EOS_WARN_RE = re.compile(r"pub const EOS_WARN_AFTER:\s*\w+\s*=\s*([^;]+);")
_EOS_HEIGHT_RE = re.compile(r"pub const ESTIMATED_RELEASE_HEIGHT:\s*\w+\s*=\s*([\d_]+)\s*;")
_DB_VER_RE = re.compile(r"DATABASE_FORMAT_VERSION:\s*\w+\s*=\s*([\d_]+)\s*;")
_DB_MIN_RE = re.compile(r"DATABASE_FORMAT_MINOR_VERSION:\s*\w+\s*=\s*([\d_]+)\s*;")
_DB_PAT_RE = re.compile(r"DATABASE_FORMAT_PATCH_VERSION:\s*\w+\s*=\s*([\d_]+)\s*;")


def normalize_inline_text(text: str) -> str:
    """Collapse internal newlines and repeated spaces into one clean line."""
    return " ".join(text.strip().split())


def sha256_short(data: bytes) -> str:
    """Return a 12-char SHA-256 hex digest."""
    return hashlib.sha256(data).hexdigest()[:12]


def format_height(value: Any) -> str:
    """Format an integer block height with thousands separators."""
    return f"{value:,}" if isinstance(value, int) else str(value)


def _match_int(pattern: re.Pattern[str], text: str) -> int | None:
    match = pattern.search(text)
    return int(match.group(1).replace("_", "")) if match else None


def extract_eos_constants(eos_src: str) -> dict[str, Any] | None:
    """Extract EOS support window days and estimated release height from `end_of_support.rs`."""
    days = _match_int(_EOS_PANIC_RE, eos_src)
    est_height = _match_int(_EOS_HEIGHT_RE, eos_src)
    if days is None or est_height is None:
        return None
    eos: dict[str, Any] = {
        "estimated_release_height": est_height,
        "panic_after_days": days,
    }
    warn_match = _EOS_WARN_RE.search(eos_src)
    if warn_match:
        eos["warn_after_expr"] = normalize_inline_text(warn_match.group(1))
    return eos


def extract_db_format(constants_src: str) -> dict[str, int] | None:
    """Extract database format `major.minor.patch` from `zebra-state/src/constants.rs`."""
    major = _match_int(_DB_VER_RE, constants_src)
    if major is None:
        return None
    return {
        "major": major,
        "minor": _match_int(_DB_MIN_RE, constants_src) or 0,
        "patch": _match_int(_DB_PAT_RE, constants_src) or 0,
    }


def infer_detail_group(kind: str, area: str = "") -> str:
    """Derive detail disclosure group from fragment `kind` and declared `custom.Area`."""
    norm_kind = kind.strip().lower()
    if norm_kind == "security":
        return "security"
    if norm_kind == "network-upgrade":
        return "network-upgrade"
    if norm_kind in ("breaking", "removed"):
        return "breaking"
    return AREA_TO_GROUP.get(area, "state")


def is_security_entry(entry: dict[str, Any]) -> bool:
    """Return True if an entry is classified as security by kind or group."""
    kind = str(entry.get("kind", "")).strip().lower()
    group = str(entry.get("group", "")).strip().lower()
    return kind == "security" or group == "security"


def is_network_upgrade_entry(entry: dict[str, Any]) -> bool:
    """Return True if an entry is classified as a network upgrade by kind or group."""
    kind = str(entry.get("kind", "")).strip().lower()
    group = str(entry.get("group", "")).strip().lower()
    return kind == "network-upgrade" or group == "network-upgrade"


def _refresh_override_fields(item: dict[str, Any], patch: dict[str, Any]) -> None:
    recompute_group = "kind" in patch or "area" in patch
    if "group" not in patch and recompute_group:
        item["group"] = infer_detail_group(str(item.get("kind", "")), str(item.get("area", "")))
    if "body" in patch and "ghsas" not in patch:
        item["ghsas"] = sorted({m.group(0) for m in GHSA_RE.finditer(str(item.get("body", "")))})


def _apply_one_override(entry: dict[str, Any], patch: Any) -> dict[str, Any]:
    item = dict(entry)
    if not isinstance(patch, dict):
        return item
    item.update(patch)
    _refresh_override_fields(item, patch)
    return item


def apply_entry_overrides(record: dict[str, Any]) -> list[dict[str, Any]]:
    """Return entries merged with `entry_overrides` without mutating `record`."""
    overrides = record.get("entry_overrides") or {}
    return [
        _apply_one_override(e, overrides.get(e.get("id")))
        for e in record.get("entries", [])
    ]


def deep_merge_overlay(base: dict[str, Any], overlay: dict[str, Any]) -> dict[str, Any]:
    """Deep-merge editorial overlay dicts into `base`, replacing lists/scalars."""
    merged = dict(base)
    for key, val in overlay.items():
        if isinstance(val, dict) and isinstance(merged.get(key), dict):
            merged[key] = deep_merge_overlay(merged[key], val)
        else:
            merged[key] = val
    return merged


def role_for_entry(entry: dict[str, Any]) -> str:
    """Map an entry's `area` (or non-default `group`) to its operator role bucket."""
    area = str(entry.get("area", "")).strip()
    if area in AREA_TO_ROLE:
        return AREA_TO_ROLE[area]
    group = str(entry.get("group", "")).strip()
    if group != "state":
        return AREA_TO_ROLE.get(group, ROLE_VALIDATORS)
    return ROLE_VALIDATORS


def _format_verdict(raw: str) -> str:
    norm = raw.strip().lower()
    if norm == "no":
        return VERDICT_NO
    if norm == "yes_integrations":
        return VERDICT_YES_INTEGRATIONS
    raise ValueError(f"Invalid impact_rows replace_and_restart value {raw!r}; expected 'no' or 'yes_integrations'.")


def _require_row_text(item: dict[str, Any], key: str) -> str:
    value = normalize_inline_text(str(item.get(key) or ""))
    if not value:
        raise ValueError(f"Invalid impact_rows item {item!r}; {key!r} must be non-empty.")
    return value


def _parse_one_impact_row(item: Any) -> tuple[str, str, str]:
    if not isinstance(item, dict):
        raise ValueError(f"Invalid impact_rows item {item!r}; expected a JSON object.")
    setup = _require_row_text(item, "setup")
    summary = _require_row_text(item, "summary")
    verdict = _format_verdict(str(item.get("replace_and_restart") or ""))
    return f"**{setup}**", verdict, summary


def parse_explicit_impact_rows(explicit: list[Any]) -> list[tuple[str, str, str]]:
    """Validate and format curated `impact_rows` objects into `(setup, verdict, summary)` tuples."""
    return [_parse_one_impact_row(item) for item in explicit]


def _promote_generic_before(
    candidates: list[tuple[str, str, str]],
) -> tuple[list[tuple[str, str, str]], set[str]]:
    named_texts = {txt for _, title, txt in candidates if title != "Upgrade action"}
    before_generic = {txt for tm, title, txt in candidates if tm == "before" and title == "Upgrade action"}
    kept: list[tuple[str, str, str]] = []
    for tm, title, txt in candidates:
        if title == "Upgrade action" and txt in named_texts:
            continue
        kept.append(("before" if txt in before_generic else tm, title, txt))
    return kept, before_generic


def _append_unique_action(
    out: list[tuple[str, str, str]],
    seen: set[tuple[str, str]],
    before_keys: set[tuple[str, str]],
    item: tuple[str, str, str],
) -> None:
    tm, title, txt = item
    key = (title.casefold(), txt)
    if key in seen:
        return
    seen.add(key)
    out.append(("before" if key in before_keys else tm, title, txt))


def dedupe_actions(candidates: list[tuple[str, str, str]]) -> list[tuple[str, str, str]]:
    """Deduplicate `(timing, title, text)` tuples per setup, preserving `before` over `alongside`."""
    kept, _ = _promote_generic_before(candidates)
    before_keys = {(title.casefold(), txt) for tm, title, txt in kept if tm == "before"}
    seen: set[tuple[str, str]] = set()
    out: list[tuple[str, str, str]] = []
    for item in kept:
        _append_unique_action(out, seen, before_keys, item)
    return out
