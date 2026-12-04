"""Domain constants, EOS/DB extractors, grouping, and embargo sanitization for release notes."""

from __future__ import annotations

import hashlib
import json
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

ROLE_VALIDATORS = "Validators & Managed Fleets"
ROLE_MINERS = "Miners & Mining Pools"
ROLE_RPC = "Network RPC, gRPC & Gateways"
ROLE_STATE = "Direct-State & Co-Versioned Stacks"

ROLE_ORDER = (
    ROLE_VALIDATORS,
    ROLE_MINERS,
    ROLE_RPC,
    ROLE_STATE,
)

ROLE_DISPLAY_LABELS = {
    ROLE_VALIDATORS: "**Validators & Managed Fleets**",
    ROLE_MINERS: "**Miners & Mining Pools**",
    ROLE_RPC: "**Network RPC, gRPC & Gateways** (`lightwalletd`, `Zinder`, exchanges)",
    ROLE_STATE: "**Direct-State & Co-Versioned Stacks** (`Zallet`, `Zaino Direct`, `lightwalletd-rs`)",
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

GROUP_LABELS = dict(DETAIL_GROUPS)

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

EMBARGO_PLACEHOLDER = (
    "Security details withheld pending coordinated advisory disclosure; upgrade promptly."
)

GHSA_RE = re.compile(r"\bGHSA-[a-z0-9]{4}-[a-z0-9]{4}-[a-z0-9]{4}\b", re.IGNORECASE)
ACTION_PREFIX_RE = re.compile(r"^(?:If you |If your |Before upgrading, |After upgrading, )")
MAX_NOTICES = 5

_DETAIL_KEYWORD_TABLE: tuple[tuple[str, tuple[str, ...]], ...] = (
    (
        "observability",
        (
            "opentelemetry",
            "otel_",
            "sentry",
            "grafana",
            "prometheus",
            "tracing.log_format",
            "metrics-catalog.json",
            "zebrad_build_info",
            "chain_network_upgrade",
            "alert rules",
        ),
    ),
    (
        "network-mempool",
        (
            "network.compact_block_relay",
            "mempool starting",
            "verified transactions",
            "gossip newly committed",
            "banning honest peers",
            "zakura",
            "ip4",
            "ipv4",
            "messages a peer sends",
            "continuous stream of messages",
            "zatoshi",
            "getstandardfee",
        ),
    ),
    (
        "mining",
        (
            "mining block template",
            "block proposal",
            "coinbase-only block template",
            "solved `getblocktemplate`",
            "submitblock",
        ),
    ),
    (
        "rpc-grpc",
        (
            "getblockchaininfo",
            "verbose `getblock`",
            "rpc.rpc_user",
            "indexer_listen_addr",
            "lightwalletd",
            "getrawtransaction",
        ),
    ),
    (
        "state",
        (
            "commitment tree",
            "commitment-tree",
            "proof",
            "transparent script",
            "transparent_script",
            "mempool_reuse",
            "equihash",
            "zcash_primitives",
            "signature batches",
            "decode large blocks",
            "database",
            "rocksdb",
        ),
    ),
)

_SPACING_FALLBACK = ((0, 150), (653_600, 75), (3_543_405, 25))


def sha256_short(data: bytes) -> str:
    """Return a 12-hex-digit SHA-256 digest."""
    return hashlib.sha256(data).hexdigest()[:12]


def normalize_inline_text(value: str) -> str:
    """Collapse multi-line fragment whitespace into a single clean line."""
    return " ".join(value.replace("\r\n", "\n").split()).strip()


def format_height(height: int | None) -> str:
    """Format an optional block height with comma separators."""
    return f"{height:,}" if isinstance(height, int) else "TBD"


def _parse_rust_int(token: str) -> int:
    return int(token.replace("_", "").strip())


def _extract_mainnet_heights(constants_src: str) -> dict[str, int]:
    """Parse `activation_heights::mainnet` constants from `constants.rs`."""
    match = re.search(r"pub mod mainnet\s*\{(?P<body>.*?)\n\s*\}", constants_src, re.DOTALL)
    if not match:
        return {}
    heights: dict[str, int] = {"GENESIS": 0}
    for m in re.finditer(r"pub const ([A-Z0-9_]+):\s*Height\s*=\s*Height\(([0-9_]+)\);", match.group("body")):
        heights[m.group(1)] = _parse_rust_int(m.group(2))
    return heights


def _extract_spacing_constants(nu_src: str) -> dict[str, int]:
    """Parse `*_POW_TARGET_SPACING` seconds from `network_upgrade.rs`."""
    spacings: dict[str, int] = {}
    for m in re.finditer(r"(?:pub\s+)?const\s+([A-Z0-9_]*POW_TARGET_SPACING):\s*[iu]\d+\s*=\s*([0-9_]+);", nu_src):
        spacings[m.group(1)] = _parse_rust_int(m.group(2))
    return spacings


def _upgrade_to_const_key(variant: str) -> str:
    # Convert Rust variant names like Blossom -> BLOSSOM, Nu6_1 -> NU6_1, Nu7 -> NU7.
    out = re.sub(r"([a-z0-9])([A-Z])", r"\1_\2", variant)
    return out.upper()


def _parse_schedule_pairs(
    nu_src: str, heights: dict[str, int], spacings: dict[str, int]
) -> list[tuple[int, int]]:
    block_m = re.search(r"fn target_spacings\b.*?\[(?P<items>.*?)\]\s*\.into_iter", nu_src, re.DOTALL)
    if not block_m:
        return []
    pair_re = re.compile(
        r"\(\s*NetworkUpgrade::([A-Za-z0-9_]+)\s*,\s*([A-Z0-9_]+)(?:\.into\(\))?\s*,?\s*\)"
    )
    schedule: list[tuple[int, int]] = []
    for variant, const_name in pair_re.findall(block_m.group("items")):
        key = _upgrade_to_const_key(variant)
        if key in heights and const_name in spacings:
            schedule.append((heights[key], spacings[const_name]))
    return sorted(schedule, key=lambda pair: pair[0])


def extract_activation_schedule(
    constants_src: str, nu_src: str
) -> list[tuple[int, int]]:
    """Build sorted Mainnet `[(activation_height, spacing_seconds), ...]` from Zebra sources."""
    if not constants_src or not nu_src:
        return list(_SPACING_FALLBACK)
    heights = _extract_mainnet_heights(constants_src)
    spacings = _extract_spacing_constants(nu_src)
    if not heights or not spacings:
        return list(_SPACING_FALLBACK)
    return _parse_schedule_pairs(nu_src, heights, spacings) or list(_SPACING_FALLBACK)


def _starting_spacing(sorted_sched: list[tuple[int, int]], start_height: int) -> int:
    cur_spacing = sorted_sched[0][1]
    for change_height, spacing in sorted_sched:
        if change_height > start_height:
            break
        cur_spacing = spacing
    return cur_spacing


def _step_segment(cur_height: int, cur_spacing: int, next_change: int, elapsed: int) -> tuple[int, int]:
    boundary_height = max(0, next_change - 1)
    elapsed += (boundary_height - cur_height) * cur_spacing
    return boundary_height, elapsed


def _advance_across_schedule(
    start_height: int,
    target_seconds: int,
    sorted_sched: list[tuple[int, int]],
) -> tuple[int, int, int]:
    cur_spacing = _starting_spacing(sorted_sched, start_height)
    cur_height = start_height
    elapsed_seconds = 0
    for change_height, next_spacing in [p for p in sorted_sched if p[0] > start_height]:
        cur_height, elapsed_seconds = _step_segment(cur_height, cur_spacing, change_height, elapsed_seconds)
        if elapsed_seconds >= target_seconds:
            return cur_height, elapsed_seconds, cur_spacing
        cur_spacing = next_spacing
    return cur_height, elapsed_seconds, cur_spacing


def estimate_height_after_days(
    start_height: int, days: int, schedule: list[tuple[int, int]]
) -> tuple[int, int]:
    """Mirror `NetworkChainTipHeightEstimator::estimate_height_at` cleanly in pure Python."""
    sorted_sched = sorted(schedule, key=lambda pair: pair[0])
    cur_height, elapsed_seconds, cur_spacing = _advance_across_schedule(
        start_height, days * 86_400, sorted_sched
    )
    remaining_seconds = (days * 86_400) - elapsed_seconds
    final_height = cur_height + (remaining_seconds // cur_spacing)
    blocks_per_day = 86_400 // cur_spacing
    return final_height, blocks_per_day


def _extract_warn_days(rust_src: str, panic_after: int) -> int:
    lit_m = re.search(r"pub const EOS_WARN_AFTER:\s*u32\s*=\s*([0-9_]+)\s*;", rust_src)
    if lit_m:
        return _parse_rust_int(lit_m.group(1))
    sub_m = re.search(
        r"pub const EOS_WARN_AFTER:\s*u32\s*=\s*EOS_PANIC_AFTER\s*-\s*([0-9_]+)\s*;", rust_src
    )
    if sub_m:
        return max(0, panic_after - _parse_rust_int(sub_m.group(1)))
    return max(0, panic_after - 4)


def extract_eos_constants(
    rust_src: str, schedule: list[tuple[int, int]] | None = None
) -> dict[str, Any] | None:
    """Extract EOS constants and compute warn/halt heights using the activation schedule."""
    est_m = re.search(r"pub const ESTIMATED_RELEASE_HEIGHT:\s*u32\s*=\s*([0-9_]+)\s*;", rust_src)
    panic_m = re.search(r"pub const EOS_PANIC_AFTER:\s*u32\s*=\s*([0-9_]+)\s*;", rust_src)
    if not est_m or not panic_m:
        return None

    estimated = _parse_rust_int(est_m.group(1))
    panic_after = _parse_rust_int(panic_m.group(1))
    warn_after = _extract_warn_days(rust_src, panic_after)
    active_schedule = schedule or list(_SPACING_FALLBACK)

    warn_height, _ = estimate_height_after_days(estimated, warn_after, active_schedule)
    halt_height, final_bpd = estimate_height_after_days(estimated, panic_after, active_schedule)

    return {
        "estimated_release_height": estimated,
        "panic_after_days": panic_after,
        "warn_after_days": warn_after,
        "blocks_per_day": final_bpd,
        "warn_height": warn_height,
        "halt_height": halt_height,
    }


def extract_db_format(rust_src: str) -> dict[str, int] | None:
    """Extract RocksDB format version constants from `zebra-state/src/constants.rs`."""
    major_m = re.search(r"const DATABASE_FORMAT_VERSION:\s*u64\s*=\s*([0-9_]+)\s*;", rust_src)
    if not major_m:
        return None
    minor_m = re.search(r"const DATABASE_FORMAT_MINOR_VERSION:\s*u64\s*=\s*([0-9_]+)\s*;", rust_src)
    patch_m = re.search(r"const DATABASE_FORMAT_PATCH_VERSION:\s*u64\s*=\s*([0-9_]+)\s*;", rust_src)
    return {
        "major": _parse_rust_int(major_m.group(1)),
        "minor": _parse_rust_int(minor_m.group(1)) if minor_m else 0,
        "patch": _parse_rust_int(patch_m.group(1)) if patch_m else 0,
    }


def _classify_update_prefix(low: str) -> str | None:
    prefixes = (
        "updated ",
        "fixed `zebrad` aborting",
        "fixed docker",
        "changed `cargo binstall",
        "added the `siphasher`",
    )
    if not low.startswith(prefixes):
        return None
    if "zcash_script` to 0.6.1" in low:
        return "rpc-grpc"
    if "equihash" in low or "zcash_primitives" in low:
        return "state"
    return "build-packaging"


_DIRECT_AREAS = frozenset(
    {"mining", "rpc-grpc", "network-mempool", "observability", "build-packaging", "state"}
)
_FIXED_KIND_GROUPS = {
    "Security": "security",
    "network-upgrade": "network-upgrade",
    "breaking": "breaking",
    "Removed": "breaking",
}
_FALLBACK_KEYWORD_GROUPS: tuple[tuple[str, tuple[str, ...]], ...] = (
    ("build-packaging", ("docker", "rustsec-")),
    ("network-mempool", ("peer", "mempool", "sync")),
)


def _match_keyword_group(low: str, table: tuple[tuple[str, tuple[str, ...]], ...]) -> str | None:
    for group_name, tokens in table:
        if any(tok in low for tok in tokens):
            return group_name
    return None


def infer_detail_group(kind: str, area: str, body: str) -> str:
    """Map an entry deterministically onto its collapsible group."""
    if kind in _FIXED_KIND_GROUPS:
        return _FIXED_KIND_GROUPS[kind]
    if area in _DIRECT_AREAS:
        return area

    low = body.lower()
    matched = (
        _classify_update_prefix(low)
        or _match_keyword_group(low, _DETAIL_KEYWORD_TABLE)
        or _match_keyword_group(low, _FALLBACK_KEYWORD_GROUPS)
    )
    if matched is not None:
        return matched
    return "build-packaging" if area == "node" else "network-mempool"


def role_for_entry(entry: dict[str, Any]) -> str:
    """Resolve primary binary operator role row for an entry."""
    area = entry.get("area") or ""
    if area in AREA_TO_ROLE:
        return AREA_TO_ROLE[area]
    return {
        "mining": ROLE_MINERS,
        "rpc-grpc": ROLE_RPC,
        "state": ROLE_STATE,
    }.get(entry.get("group") or "", ROLE_VALIDATORS)


def _merge_entry_overrides(existing: dict[str, Any], patches: dict[str, Any]) -> dict[str, Any]:
    merged = dict(existing)
    for eid, patch in patches.items():
        cur = dict(merged.get(eid, {}))
        cur.update(patch)
        merged[eid] = cur
    return merged


def _merge_overlay_field(merged: dict[str, Any], key: str, val: Any) -> None:
    if key == "entry_overrides" and isinstance(val, dict):
        merged[key] = _merge_entry_overrides(merged.get(key) or {}, val)
        return
    if key in ("blog", "role_notes", "top_alert") and isinstance(val, dict):
        cur = dict(merged.get(key) or {})
        cur.update(val)
        merged[key] = cur
        return
    merged[key] = val


def deep_merge_overlay(record: dict[str, Any], overlay: dict[str, Any]) -> dict[str, Any]:
    """Merge an editorial overlay JSON dict cleanly into a release record."""
    merged = json.loads(json.dumps(record))
    for key, val in overlay.items():
        _merge_overlay_field(merged, key, val)
    return merged


def apply_entry_overrides(record: dict[str, Any]) -> list[dict[str, Any]]:
    """Apply curated `entry_overrides` non-destructively to extracted entries."""
    overrides = record.get("entry_overrides") or {}
    out: list[dict[str, Any]] = []
    for entry in record.get("entries", []):
        item = dict(entry)
        patch = overrides.get(item["id"])
        if isinstance(patch, dict):
            item.update(patch)
        out.append(item)
    return out


def entry_fingerprint(entry: dict[str, Any]) -> str:
    """Return a short hash covering raw fragment semantics without storing secret bodies."""
    canonical = json.dumps(
        {
            "kind": entry.get("kind", ""),
            "body": entry.get("body", ""),
            "area": entry.get("area", ""),
            "action": entry.get("action", ""),
            "notice": entry.get("notice", ""),
            "ghsas": entry.get("ghsas", []),
        },
        sort_keys=True,
    )
    return sha256_short(canonical.encode("utf-8"))


def _collect_dict_values(mapping: Any, fields: tuple[str, ...]) -> list[str]:
    if not isinstance(mapping, dict):
        return []
    out: list[str] = []
    for field in fields:
        val = mapping.get(field)
        if isinstance(val, list):
            out.extend(str(item) for item in val)
        elif val:
            out.append(str(val))
    return out


def _collect_override_strings(overrides: Any) -> list[str]:
    if not isinstance(overrides, dict):
        return []
    out: list[str] = []
    for patch in overrides.values():
        out.extend(_collect_dict_values(patch, ("body", "action", "notice", "ghsas")))
    return out


def collect_editorial_strings(record: dict[str, Any]) -> list[str]:
    """Collect normalized strings across all editorial and open_checks record fields."""
    texts = _collect_dict_values(
        record,
        (
            "summary",
            "urgency",
            "crate_links_label",
            "eos_summary",
            "database_and_rollback",
            "recovery",
            "notices",
            "open_checks",
        ),
    )
    texts.extend(_collect_dict_values(record.get("blog"), ("url",)))
    texts.extend(_collect_dict_values(record.get("top_alert"), ("title", "bullets")))
    texts.extend(str(v) for v in (record.get("role_notes") or {}).values())
    for action in record.get("release_actions") or []:
        texts.extend(_collect_dict_values(action, ("text",)))
    texts.extend(_collect_override_strings(record.get("entry_overrides")))
    return [normalize_inline_text(t) for t in texts if t]


def _extract_raw_sec_strings(entry: dict[str, Any]) -> list[str]:
    raw_body = normalize_inline_text(str(entry.get("body") or ""))
    if not raw_body or raw_body == EMBARGO_PLACEHOLDER:
        return []
    out = [raw_body]
    core = re.sub(
        r"(?:\s*\([^()]*(?:GHSA-|https?://|#[0-9]+)[^()]*\)\.?|\s*[.;:])+$",
        "",
        raw_body,
    ).strip()
    if len(core) >= 12 and core not in out:
        out.append(core)
    return out


def _redact_security_entry(entry: dict[str, Any], raw_sec_bodies: list[str]) -> dict[str, Any]:
    item = dict(entry)
    if item.get("kind") != "Security":
        return item
    raw_sec_bodies.extend(_extract_raw_sec_strings(item))
    item["body"] = EMBARGO_PLACEHOLDER
    item["ghsas"] = []
    item["action"] = ""
    item["notice"] = ""
    return item


def _check_text_leak(text: str, raw_sec_bodies: list[str]) -> list[str]:
    leaks: list[str] = []
    if GHSA_RE.search(text):
        leaks.append("Embargoed release record contains GHSA-* identifier in curated text.")
    if any(raw_body in text for raw_body in raw_sec_bodies):
        leaks.append("Embargoed release record copies raw Security entry body into curated text.")
    return leaks


def sanitize_embargoed_record(record: dict[str, Any]) -> list[str]:
    """Redact Security entries inside `record` in place and check editorial text for leaks."""
    if not record.get("embargoed"):
        return []

    raw_sec_bodies: list[str] = []
    record["entries"] = [_redact_security_entry(e, raw_sec_bodies) for e in record.get("entries", [])]

    leaks: list[str] = []
    for text in collect_editorial_strings(record):
        leaks.extend(_check_text_leak(text, raw_sec_bodies))
    return leaks
