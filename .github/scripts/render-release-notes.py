#!/usr/bin/env python3
"""Deterministically render `zebrad` GitHub Release Markdown and `zfnd.org` blog skeleton."""

from __future__ import annotations

import argparse
import json
import re
import sys
from pathlib import Path
from typing import Any

sys.dont_write_bytecode = True
SCRIPT_DIR = Path(__file__).resolve().parent
sys.path.insert(0, str(SCRIPT_DIR))

from release_notes_lint import (  # noqa: E402
    extract_above_fold,
    lint_blog_notes,
    lint_release_notes,
    strip_visible_link_urls,
)
from release_notes_model import (  # noqa: E402
    AREA_TITLES,
    DETAIL_GROUPS,
    GHSA_RE,
    ROLE_DISPLAY_LABELS,
    ROLE_ORDER,
    VERDICT_NO,
    VERDICT_YES_INTEGRATIONS,
    apply_entry_overrides,
    dedupe_actions,
    format_height,
    is_network_upgrade_entry,
    is_security_entry,
    normalize_inline_text,
    parse_explicit_impact_rows,
    role_for_entry,
    sha256_short,
)

REPO_BASE = "https://github.com/ZcashFoundation/zebra"


def _is_breaking_entry(entry: dict[str, Any]) -> bool:
    if entry.get("group") == "breaking":
        return True
    return entry.get("kind") in ("breaking", "Removed")


def _count_phrase(count: int, singular: str, plural: str) -> str:
    return f"{count} {singular if count == 1 else plural}"


def _summary_highlights(active: list[dict[str, Any]]) -> list[str]:
    sec_count = sum(1 for e in active if is_security_entry(e))
    brk_count = sum(1 for e in active if _is_breaking_entry(e))
    out: list[str] = []
    if sec_count:
        out.append(_count_phrase(sec_count, "security fix", "security fixes"))
    if brk_count:
        out.append(_count_phrase(brk_count, "breaking operator change", "breaking operator changes"))
    return out


def default_summary(record: dict[str, Any], entries: list[dict[str, Any]]) -> str:
    """Build a purely factual fallback summary without inventing changes."""
    version = record["version"]
    active = [e for e in entries if not e.get("omit_from_details")]
    highlights = _summary_highlights(active)
    summary = f"Zebra `v{version}` ships {len(active)} operator-facing change entries"
    if highlights:
        summary += ", including " + " and ".join(highlights)
    summary += "."

    eos = record.get("eos", {})
    if isinstance(eos, dict) and eos.get("halt_height"):
        summary += (
            f" Mainnet support runs for {eos.get('panic_after_days')} days"
            f" (halts after block `{format_height(eos['halt_height'])}`)."
        )
    return summary


def _crate_links_item(record: dict[str, Any]) -> str | None:
    crate_label = str(record.get("crate_links_label", "")).strip()
    if crate_label:
        return f"**Rust crates:** {crate_label}"
    crates = record.get("crate_releases", [])
    if not crates or len(crates) > 2:
        return None
    links = ", ".join(
        f"[`{c['name']}`]({REPO_BASE}/blob/{c['name']}-v{c['version']}/{c['name']}/CHANGELOG.md)"
        for c in crates
    )
    return f"**Rust crates:** {links}"


def build_links_line(record: dict[str, Any]) -> str:
    """Render the verified links line, omitting unconfirmed optional items."""
    version = record["version"]
    previous_tag = str(record.get("previous_tag", "")).strip()
    blog = record.get("blog", {})
    blog_url = str(blog.get("url", "")).strip() if isinstance(blog, dict) else ""

    items: list[str] = []
    if blog_url:
        items.append(f"[Release blog post]({blog_url})")
    items.append(f"[Full changelog]({REPO_BASE}/blob/v{version}/CHANGELOG.md)")
    if previous_tag:
        items.append(
            f"[All commits (`{previous_tag}...v{version}`)]({REPO_BASE}/compare/{previous_tag}...v{version})"
        )
    crate_item = _crate_links_item(record)
    if crate_item:
        items.append(crate_item)
    return "**Links:** " + " · ".join(items)


def _entry_ghsa_tokens(entry: dict[str, Any]) -> list[str]:
    if not is_security_entry(entry):
        return []
    raw = entry.get("ghsas") or GHSA_RE.findall(entry.get("body", ""))
    return [tok.upper()[:5] + tok[5:].lower() for tok in raw]


def _append_unique(seen: list[str], tokens: list[str]) -> None:
    for tok in tokens:
        if tok not in seen:
            seen.append(tok)


def collect_ghsas(entries: list[dict[str, Any]]) -> list[str]:
    """Collect unique canonical GHSA IDs from Security entries."""
    seen: list[str] = []
    for entry in entries:
        _append_unique(seen, _entry_ghsa_tokens(entry))
    return seen


VALID_ALERT_KINDS = frozenset({"CAUTION", "WARNING", "NOTE", "IMPORTANT", "TIP"})


def _requires_caution_alert(record: dict[str, Any], entries: list[dict[str, Any]]) -> bool:
    eos = record.get("eos") or {}
    sec_count = sum(1 for entry in entries if is_security_entry(entry))
    nu_count = sum(1 for entry in entries if is_network_upgrade_entry(entry))
    return _needs_caution_alert(eos, sec_count, nu_count)


def _validated_alert_kind(explicit: dict[str, Any], require_caution: bool) -> str:
    kind = str(explicit.get("kind", "CAUTION") or "CAUTION").strip().upper()
    if kind not in VALID_ALERT_KINDS:
        raise ValueError(f"Invalid top_alert.kind {explicit.get('kind')!r}; expected one of {sorted(VALID_ALERT_KINDS)}.")
    if require_caution and kind != "CAUTION":
        raise ValueError(f"Explicit top_alert.kind {kind!r} cannot downgrade a mandatory CAUTION alert.")
    return kind


def _render_explicit_alert(explicit: dict[str, Any], require_caution: bool = False) -> list[str]:
    kind = _validated_alert_kind(explicit, require_caution)
    bullets = list(explicit.get("bullets") or [])
    lines = [f"> [!{kind}]", f"> **{explicit['title']}**"]
    if bullets:
        lines.extend([">", *(f"> - {b}" for b in bullets)])
    return lines


def _caution_headline(days: Any, sec_count: int, nu_count: int) -> str:
    headline: list[str] = []
    if nu_count:
        headline.append("a network upgrade")
    if sec_count:
        headline.append(_count_phrase(sec_count, "security fix", "security fixes"))
    if isinstance(days, int):
        headline.append(f"a {days}-day support window")
    return "Upgrade every node promptly for " + " and ".join(headline) + "."


def _security_caution_bullet(sec_count: int, ghsas: list[str]) -> list[str]:
    if ghsas:
        links = ", ".join(f"[{g}]({REPO_BASE}/security/advisories/{g})" for g in ghsas)
        return [f"**Security fixes ({len(ghsas)}):** {links}."]
    if sec_count:
        return [f"**Security fixes ({sec_count}):** See Security Advisories below."]
    return []


def _render_caution_alert(
    record: dict[str, Any], sec_count: int, nu_count: int, ghsas: list[str]
) -> list[str]:
    eos = record.get("eos", {})
    days = eos.get("panic_after_days") if isinstance(eos, dict) else None
    title = _caution_headline(days, sec_count, nu_count)
    bullets = _security_caution_bullet(sec_count, ghsas)
    if eos or normalize_inline_text(str(record.get("eos_summary", ""))):
        bullets.append(f"**Support window:** {_eos_fact_cell(record)}")
    return ["> [!CAUTION]", f"> **{title}**", ">", *(f"> - {b}" for b in bullets)]


def _render_warning_alert(record: dict[str, Any], eos: dict[str, Any]) -> list[str]:
    days = eos.get("panic_after_days")
    halt = eos.get("halt_height")
    headline = (
        f"**{days}-day Mainnet support window: schedule your upgrade before block {format_height(halt)}.**"
        if halt is not None
        else f"**{days}-day Mainnet support window: schedule your upgrade before end of support.**"
    )
    return [
        "> [!WARNING]",
        f"> {headline}",
        ">",
        f"> - **Support window:** {_eos_fact_cell(record)}",
    ]


def _needs_caution_alert(eos: Any, sec_count: int, nu_count: int) -> bool:
    if sec_count or nu_count:
        return True
    days = eos.get("panic_after_days") if isinstance(eos, dict) else None
    return isinstance(days, int) and days <= 21


def _auto_top_alert(record: dict[str, Any], entries: list[dict[str, Any]]) -> list[str]:
    eos = record.get("eos") or {}
    sec_count = sum(1 for entry in entries if is_security_entry(entry))
    nu_count = sum(1 for e in entries if is_network_upgrade_entry(e))
    if _needs_caution_alert(eos, sec_count, nu_count):
        return _render_caution_alert(record, sec_count, nu_count, collect_ghsas(entries))
    if eos:
        return _render_warning_alert(record, eos)
    return []


def build_top_alert(record: dict[str, Any], entries: list[dict[str, Any]]) -> list[str]:
    """Render at most one top GFM urgency alert."""
    explicit = record.get("top_alert")
    if isinstance(explicit, dict) and explicit.get("title"):
        return _render_explicit_alert(explicit, _requires_caution_alert(record, entries))
    return _auto_top_alert(record, entries)


def _auto_impact_row(
    role: str, keys: set[tuple[str, str]], action_timing: dict[tuple[str, str], str]
) -> tuple[str, str, str]:
    has_before = any(action_timing.get(k) == "before" for k in keys)
    verdict = VERDICT_NO if has_before else VERDICT_YES_INTEGRATIONS
    summary = _count_phrase(len(keys), "upgrade action", "upgrade actions") + " listed under What you need to do."
    return ROLE_DISPLAY_LABELS[role], verdict, summary


def _group_entry_actions(
    entries: list[dict[str, Any]],
) -> tuple[dict[str, set[tuple[str, str]]], set[tuple[str, str]]]:
    grouped: dict[str, set[tuple[str, str]]] = {r: set() for r in ROLE_ORDER}
    matched: set[tuple[str, str]] = set()
    for entry in entries:
        act = _entry_action_tuple(entry)
        if act is not None:
            key = (act[1].casefold(), act[2])
            grouped[role_for_entry(entry)].add(key)
            matched.add(key)
    return grouped, matched


def _format_extra_row(label: str, items: list[tuple[str, str]]) -> tuple[str, str, str]:
    verdict = VERDICT_NO if any(tm == "before" for tm, _ in items) else VERDICT_YES_INTEGRATIONS
    noun = "action" if len(items) == 1 else "actions"
    return (f"**{label}**", verdict, f"{len(items)} upgrade {noun} listed under What you need to do.")


def _extra_action_rows(
    actions: list[tuple[str, str, str]], matched: set[tuple[str, str]]
) -> list[tuple[str, str, str]]:
    by_setup: dict[str, list[tuple[str, str]]] = {}
    labels: dict[str, str] = {}
    for timing, title, text in actions:
        if (title.casefold(), text) in matched:
            continue
        key = title.casefold()
        labels.setdefault(key, title)
        by_setup.setdefault(key, []).append((timing, text))
    return [_format_extra_row(labels[key], items) for key, items in by_setup.items()]


def _action_timing_map(actions: list[tuple[str, str, str]]) -> dict[tuple[str, str], str]:
    timing_map: dict[tuple[str, str], str] = {}
    for timing, title, text in actions:
        timing_map.setdefault((title.casefold(), text), timing)
        if timing == "before":
            timing_map.setdefault(("upgrade action", text), "before")
    return timing_map


_ROLE_BY_FOLD = {role.casefold(): role for role in ROLE_ORDER}


def _merge_role_release_actions(
    grouped: dict[str, set[tuple[str, str]]],
    matched: set[tuple[str, str]],
    actions: list[tuple[str, str, str]],
) -> None:
    for _, title, text in actions:
        key = (title.casefold(), text)
        role = _ROLE_BY_FOLD.get(title.casefold())
        if role and key not in matched:
            grouped[role].add(key)
            matched.add(key)


def build_impact_rows(record: dict[str, Any], entries: list[dict[str, Any]]) -> list[tuple[str, str, str]]:
    """Build Role/Setup rows only for setups with changes beyond replacing the binary."""
    raw_explicit = record.get("impact_rows")
    if isinstance(raw_explicit, list) and raw_explicit:
        rows = parse_explicit_impact_rows(raw_explicit)
    else:
        actions = collect_actions(record, entries)
        action_timing = _action_timing_map(actions)
        grouped, matched = _group_entry_actions(entries)
        _merge_role_release_actions(grouped, matched, actions)
        rows = [_auto_impact_row(role, grouped[role], action_timing) for role in ROLE_ORDER if grouped[role]]
        rows.extend(_extra_action_rows(actions, matched))
    rows.sort(key=lambda row: 0 if row[1] == VERDICT_NO else 1)
    return rows


def _validate_timing(raw: str, default: str) -> str:
    norm = str(raw).strip().lower()
    if not norm:
        return default
    if norm in ("before", "alongside"):
        return norm
    raise ValueError(f"Invalid timing value {raw!r}; expected 'before' or 'alongside'.")


def _default_action_timing(text: str, is_breaking: bool) -> str:
    if is_breaking or text.casefold().startswith("before upgrading,"):
        return "before"
    return "alongside"


def _entry_timing(entry: dict[str, Any]) -> str:
    raw_act = entry.get("action", "")
    action = normalize_inline_text(raw_act) if isinstance(raw_act, str) else ""
    default = _default_action_timing(action, _is_breaking_entry(entry))
    return _validate_timing(str(entry.get("timing", "")), default)


def _entry_action_tuple(entry: dict[str, Any]) -> tuple[str, str, str] | None:
    raw_act = entry.get("action", "")
    if not isinstance(raw_act, str):
        return None
    action = normalize_inline_text(raw_act)
    if not action:
        return None
    grp = str(entry.get("group", "")).strip()
    area_key = str(entry.get("area", "")).strip() or ("" if grp == "state" else grp)
    title = normalize_inline_text(str(entry.get("title", ""))) or AREA_TITLES.get(area_key, "Upgrade action")
    return _entry_timing(entry), title, action


def _extra_action_tuple(extra: dict[str, Any]) -> tuple[str, str, str] | None:
    raw_text = extra.get("text", "")
    if not isinstance(raw_text, str):
        return None
    text = normalize_inline_text(raw_text)
    if not text:
        return None
    tier = str(extra.get("tier", "")).strip().lower()
    timing = _validate_timing(str(extra.get("timing", "")), _default_action_timing(text, tier == "breaking"))
    default_title = "Setup requirement" if timing == "before" else "Integration update"
    title = normalize_inline_text(str(extra.get("title", ""))) or default_title
    return timing, title, text


def _raw_action_candidates(record: dict[str, Any], entries: list[dict[str, Any]]) -> list[tuple[str, str, str]]:
    candidates = [item for e in entries if (item := _entry_action_tuple(e)) is not None]
    for extra in record.get("release_actions", []):
        if isinstance(extra, dict) and (item := _extra_action_tuple(extra)) is not None:
            candidates.append(item)
    return candidates


def collect_actions(record: dict[str, Any], entries: list[dict[str, Any]]) -> list[tuple[str, str, str]]:
    """Deduplicate upgrade actions per setup, preserving `before` priority over `alongside`."""
    return dedupe_actions(_raw_action_candidates(record, entries))


def _eos_height_parts(eos: dict[str, Any]) -> list[str]:
    parts: list[str] = []
    if eos.get("warn_height") is not None:
        parts.append(f"warns at block {format_height(eos['warn_height'])}")
    if eos.get("halt_height") is not None:
        parts.append(f"stops at block {format_height(eos['halt_height'])}")
    return parts


def _eos_fact_cell(record: dict[str, Any]) -> str:
    explicit = normalize_inline_text(str(record.get("eos_summary", "")))
    if explicit:
        return explicit
    eos = record.get("eos") or {}
    if isinstance(eos, dict) and eos:
        parts = _eos_height_parts(eos)
        if parts:
            return f"{eos['panic_after_days']} days ({', '.join(parts)})."
        return f"{eos['panic_after_days']} days (see `zebrad/src/components/sync/end_of_support.rs`)."
    return "Check `zebrad/src/components/sync/end_of_support.rs` for support constants."


def collect_notices(record: dict[str, Any], entries: list[dict[str, Any]]) -> list[str]:
    """Collect optional concise notable changes, capped at 5."""
    candidates = [str(n) for n in record.get("notices", [])]
    candidates.extend(str(e.get("notice", "")) for e in entries if not e.get("omit_from_details"))
    out: list[str] = []
    seen: set[str] = set()
    for raw in candidates:
        text = normalize_inline_text(raw)
        if text and text not in seen:
            seen.add(text)
            out.append(text)
    return out


def _render_action_group(heading: str, group: list[tuple[str, str, str]]) -> list[str]:
    if not group:
        return []
    return ["", f"### {heading}", "", *(f"- **{title}:** {text}" for _, title, text in group)]


def _render_actions_section(record: dict[str, Any], actions: list[tuple[str, str, str]]) -> list[str]:
    if actions:
        before = [item for item in actions if item[0] == "before"]
        alongside = [item for item in actions if item[0] != "before"]
        lines = ["", "## What you need to do"]
        lines.extend(_render_action_group("Change setup first", before))
        lines.extend(_render_action_group("Update integrations", alongside))
        return lines
    if record.get("drop_in_verified") is True:
        return [
            "",
            "Confirmed drop-in upgrade. Replace your `zebrad` binary or Docker image and restart; no configuration, database, or client changes are required.",
        ]
    return ["", "_Upgrade impact review pending maintainer confirmation (`drop_in_verified: true`)._"]


def _render_group_entries(entries: list[dict[str, Any]]) -> list[str]:
    return [f"- {normalize_inline_text(e['body'])}" for e in entries]


def _group_entries_for(entries: list[dict[str, Any]], group_key: str) -> list[dict[str, Any]]:
    return [e for e in entries if not e.get("omit_from_details") and e.get("group") == group_key]


def _render_detail_disclosures(entries: list[dict[str, Any]]) -> list[str]:
    lines: list[str] = []
    for group_key, group_title in DETAIL_GROUPS:
        group_entries = _group_entries_for(entries, group_key)
        if not group_entries:
            continue
        html_title = group_title.replace("&", "&amp;")
        lines.extend(
            [
                "",
                "<details>",
                f"<summary><strong>{html_title} ({len(group_entries)})</strong></summary>",
                "",
                *_render_group_entries(group_entries),
                "",
                "</details>",
            ]
        )
    return lines


def _resolved_summary(record: dict[str, Any], entries: list[dict[str, Any]]) -> str:
    return normalize_inline_text(str(record.get("summary", ""))) or default_summary(record, entries)


def _escape_table_cell(text: str) -> str:
    return re.sub(r"(?<!\\)\|", r"\\|", text)


def _render_impact_section(impact_rows: list[tuple[str, str, str]]) -> list[str]:
    if not impact_rows:
        return []
    return [
        "",
        "## Impact by role",
        "",
        "| Setup | Replace and restart? | Summary |",
        "|---|---|---|",
        *(
            f"| {_escape_table_cell(setup)} | {_escape_table_cell(verdict)} | {_escape_table_cell(summary)} |"
            for setup, verdict, summary in impact_rows
        ),
        "",
        "Everyone else: replace your `zebrad` binary or Docker image and restart.",
    ]


def _render_notices_section(notices: list[str]) -> list[str]:
    if not notices:
        return []
    return ["", "## Notable changes", "", *(f"- {n}" for n in notices)]


def _render_full_changelog(entries: list[dict[str, Any]]) -> list[str]:
    disclosures = _render_detail_disclosures(entries)
    if not disclosures:
        return []
    return ["", "## Full changelog", *disclosures]


def render_github(record: dict[str, Any], record_sha: str) -> str:
    """Render `# Zebra <version>` + GFM operator release notes from structured record."""
    version = record["version"]
    entries = apply_entry_overrides(record)
    summary = _resolved_summary(record, entries)

    lines = [
        f"# Zebra {version}",
        "",
        f"<!-- zebra-release-notes:v1 version={version} record_sha={record_sha} -->",
        summary,
        "",
        build_links_line(record),
    ]
    top_alert = build_top_alert(record, entries)
    if top_alert:
        lines.extend(["", *top_alert])
    upgrade_path = normalize_inline_text(str(record.get("upgrade_path", "")))
    if upgrade_path:
        lines.extend(["", f"**Upgrade path:** {upgrade_path}"])

    lines.extend(_render_impact_section(build_impact_rows(record, entries)))
    lines.extend(_render_actions_section(record, collect_actions(record, entries)))
    lines.extend(_render_notices_section(collect_notices(record, entries)))
    lines.extend(_render_full_changelog(entries))
    return "\n".join(lines) + "\n"


def _blog_explicit_alert_lines(explicit: dict[str, Any]) -> list[str]:
    lines = ["## Security and Upgrade Deadline", "", f"**{explicit['title']}**"]
    bullets = list(explicit.get("bullets") or [])
    if bullets:
        lines.extend(["", *(f"- {b}" for b in bullets)])
    return lines


def _blog_auto_security_lines(entries: list[dict[str, Any]], eos_cell: str) -> list[str]:
    lines = ["## Security and Upgrade Deadline", "", f"- **Support window:** {eos_cell}"]
    ghsas = collect_ghsas(entries)
    if ghsas:
        links = ", ".join(f"[{g}]({REPO_BASE}/security/advisories/{g})" for g in ghsas)
        lines.append(f"- **Security advisories:** {links}")
    elif any(is_security_entry(e) for e in entries):
        lines.append("- **Security fixes:** See Security Advisories below.")
    return lines


def _blog_security_lines(record: dict[str, Any], entries: list[dict[str, Any]], eos_cell: str) -> list[str]:
    explicit = record.get("top_alert")
    if isinstance(explicit, dict) and explicit.get("title"):
        lines = _blog_explicit_alert_lines(explicit)
    else:
        lines = _blog_auto_security_lines(entries, eos_cell)
    upgrade_path = normalize_inline_text(str(record.get("upgrade_path", "")))
    if upgrade_path:
        lines.append(f"- **Upgrade path:** {upgrade_path}")
    return lines


def _blog_upgrade_lines(record: dict[str, Any], actions: list[tuple[str, str, str]]) -> list[str]:
    if actions:
        before = [item for item in actions if item[0] == "before"]
        alongside = [item for item in actions if item[0] != "before"]
        lines = ["", "## What You Need to Do"]
        lines.extend(_render_action_group("Change Setup First", before))
        lines.extend(_render_action_group("Update Integrations", alongside))
        return lines
    if record.get("drop_in_verified") is True:
        return [
            "",
            "## What You Need to Do",
            "",
            "- **Confirmed drop-in:** Replace your `zebrad` binary or Docker image and restart; no configuration, database, or client changes are required.",
        ]
    return [
        "",
        "## What You Need to Do",
        "",
        "- _Upgrade impact review pending maintainer confirmation (`drop_in_verified: true`)._",
    ]


def _blog_detail_lines(entries: list[dict[str, Any]]) -> list[str]:
    lines = [
        "",
        "## What Changed",
        "",
        "<!-- EDITORIAL: Expand notable highlights below; keep factual links and upgrade actions anchored to the release record. -->",
    ]
    for group_key, group_title in DETAIL_GROUPS:
        group_entries = _group_entries_for(entries, group_key)
        if group_entries:
            lines.extend(["", f"### {group_title}", "", *_render_group_entries(group_entries)])
    return lines


def render_blog_skeleton(record: dict[str, Any]) -> str:
    """Render an asynchronous plain-Markdown `zfnd.org` blog draft from the same record."""
    version = record["version"]
    release_date = record.get("release_date", "YYYY-MM-DD") or "YYYY-MM-DD"
    previous_tag = str(record.get("previous_tag", ""))
    entries = apply_entry_overrides(record)
    summary = _resolved_summary(record, entries)
    eos_cell = _eos_fact_cell(record)
    notices = collect_notices(record, entries)

    lines = [
        f"# Announcing Zebra {version}",
        "",
        f"<!-- Derived from .github/release-notes/zebrad/v{version}.json on {release_date} -->",
        "",
        summary,
        "",
        "<!-- EDITORIAL: Optional 2-3 sentence narrative framing why this release matters for Zcash operators and ecosystem partners. -->",
        "",
        *_blog_security_lines(record, entries, eos_cell),
        *_blog_upgrade_lines(record, collect_actions(record, entries)),
    ]
    if notices:
        lines.extend(["", "## Notable Changes", "", *(f"- {n}" for n in notices)])
    lines.extend(_blog_detail_lines(entries))
    lines.extend(
        [
            "",
            "## Links",
            "",
            f"- [GitHub Release v{version}]({REPO_BASE}/releases/tag/v{version})",
            f"- [Full CHANGELOG.md]({REPO_BASE}/blob/v{version}/CHANGELOG.md)",
        ]
    )
    if previous_tag:
        lines.append(f"- [Commit Diff (`{previous_tag}...v{version}`)]({REPO_BASE}/compare/{previous_tag}...v{version})")
    return "\n".join(lines) + "\n"


def compute_metrics(github_md: str, record: dict[str, Any]) -> dict[str, Any]:
    """Return machine-readable above-fold and bullet metrics."""
    lines = github_md.splitlines()
    body = "\n".join(lines[2:]) if len(lines) >= 2 else github_md
    above_fold = extract_above_fold(body)
    visible_above = strip_visible_link_urls(above_fold)
    details_part = body.split("<details>", 1)[1] if "<details>" in body else ""
    return {
        "version": record.get("version"),
        "above_fold_lines": len(above_fold.splitlines()),
        "above_fold_bytes": len(above_fold.encode("utf-8")),
        "above_fold_visible_bytes": len(visible_above.encode("utf-8")),
        "total_chars": len(github_md),
        "detail_bullets": sum(1 for ln in details_part.splitlines() if ln.startswith("- ")),
        "open_checks_count": len(record.get("open_checks") or []),
    }


def _check_file_match(path: Path, expected: str, kind_label: str) -> str | None:
    if not path.is_file():
        return f"Missing rendered {kind_label} file: {path}"
    if path.read_text(encoding="utf-8") != expected:
        return f"{kind_label.capitalize()} file {path} is out of date with release record."
    return None


def _write_text_output(path: Path, text: str) -> None:
    path.parent.mkdir(parents=True, exist_ok=True)
    path.write_text(text, encoding="utf-8")


def _parse_cli_args() -> argparse.Namespace:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--record", type=Path, required=True, help="Input JSON release record")
    parser.add_argument("--github-out", type=Path, required=True, help="GitHub release Markdown path")
    parser.add_argument("--blog-out", type=Path, help="Optional zfnd.org blog skeleton Markdown path")
    parser.add_argument("--expected-version", default="", help="Fail unless record version equals this value")
    parser.add_argument("--check", action="store_true", help="Verify outputs match rendered output and lint rules")
    parser.add_argument("--strict", action="store_true", help="Fail if open_checks is non-empty")
    parser.add_argument("--print-metrics", action="store_true", help="Print JSON metrics to stderr")
    return parser.parse_args()


def _check_expected_version(args: argparse.Namespace, record: dict[str, Any]) -> list[str]:
    if not args.expected_version:
        return []
    actual = str(record.get("version", ""))
    if actual != args.expected_version:
        return [f"Record version {actual!r} does not match expected version {args.expected_version!r}."]
    return []


def _check_rendered_files(
    args: argparse.Namespace, expected_gh: str, expected_blog: str | None
) -> list[str]:
    errors: list[str] = []
    gh_err = _check_file_match(args.github_out, expected_gh, "GitHub release")
    if gh_err:
        errors.append(gh_err)
    if args.blog_out and expected_blog is not None:
        blog_err = _check_file_match(args.blog_out, expected_blog, "blog skeleton")
        if blog_err:
            errors.append(blog_err)
    return errors


def _collect_validation_errors(
    args: argparse.Namespace, record: dict[str, Any], expected_gh: str, expected_blog: str | None
) -> list[str]:
    errors = _check_expected_version(args, record)
    errors.extend(lint_release_notes(expected_gh, record, strict=args.strict))
    if expected_blog is not None:
        errors.extend(lint_blog_notes(expected_blog, record))
    if args.check:
        errors.extend(_check_rendered_files(args, expected_gh, expected_blog))
    return errors


def _write_rendered_outputs(
    args: argparse.Namespace, expected_gh: str, expected_blog: str | None
) -> None:
    _write_text_output(args.github_out, expected_gh)
    if args.blog_out and expected_blog is not None:
        _write_text_output(args.blog_out, expected_blog)


def _report_errors(errors: list[str]) -> int:
    for err in errors:
        print(f"::error title=Release notes check failed::{err}", file=sys.stderr)
    return 1


def main() -> int:
    args = _parse_cli_args()
    raw_bytes = args.record.read_bytes()
    record = json.loads(raw_bytes.decode("utf-8"))
    expected_github = render_github(record, sha256_short(raw_bytes))
    expected_blog = render_blog_skeleton(record) if args.blog_out else None

    errors = _collect_validation_errors(args, record, expected_github, expected_blog)
    if errors:
        return _report_errors(errors)
    if not args.check:
        _write_rendered_outputs(args, expected_github, expected_blog)
    if args.print_metrics:
        print(json.dumps(compute_metrics(expected_github, record)), file=sys.stderr)
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
