#!/usr/bin/env python3
"""Deterministically render `zebrad` GitHub Release Markdown and `zfnd.org` blog skeleton."""

from __future__ import annotations

import argparse
import json
import sys
from pathlib import Path
from typing import Any

sys.dont_write_bytecode = True
SCRIPT_DIR = Path(__file__).resolve().parent
sys.path.insert(0, str(SCRIPT_DIR))

from release_notes_lint import lint_blog_notes, lint_release_notes  # noqa: E402
from release_notes_model import (  # noqa: E402
    DETAIL_GROUPS,
    EMBARGO_PLACEHOLDER,
    GHSA_RE,
    MAX_NOTICES,
    ROLE_DISPLAY_LABELS,
    ROLE_ORDER,
    apply_entry_overrides,
    format_height,
    normalize_inline_text,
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
    sec_count = sum(1 for e in active if e.get("kind") == "Security")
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
    if not crates:
        return None
    if len(crates) > 2:
        return f"**Rust crates ({len(crates)} updated):** per-crate `CHANGELOG.md` files"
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
    if entry.get("kind") != "Security":
        return []
    raw = entry.get("ghsas") or GHSA_RE.findall(entry.get("body", ""))
    return [tok.upper()[:5] + tok[5:].lower() for tok in raw]


def _append_unique(seen: list[str], tokens: list[str]) -> None:
    for tok in tokens:
        if tok not in seen:
            seen.append(tok)


def collect_ghsas(entries: list[dict[str, Any]]) -> list[str]:
    """Collect unique canonical GHSA IDs from non-embargoed Security entries."""
    seen: list[str] = []
    for entry in entries:
        _append_unique(seen, _entry_ghsa_tokens(entry))
    return seen


def _render_explicit_alert(explicit: dict[str, Any], embargoed: bool) -> list[str]:
    kind = str(explicit.get("kind", "CAUTION") or "CAUTION").upper()
    bullets = list(explicit.get("bullets") or [])
    if embargoed:
        bullets = [b for b in bullets if not GHSA_RE.search(b)]
        bullets.append(
            "**Security fixes:** Details withheld under coordinated disclosure embargo; update promptly."
        )
    lines = [f"> [!{kind}]", f"> **{explicit['title']}**"]
    if bullets:
        lines.extend([">", *(f"> - {b}" for b in bullets)])
    return lines


def _caution_headline(days: Any, sec_count: int, nu_count: int) -> str:
    headline: list[str] = []
    if nu_count:
        headline.append("Network Upgrade")
    if sec_count:
        headline.append("Critical security fixes")
    if isinstance(days, int):
        headline.append(f"{days}-day Mainnet support")
    return " & ".join(headline) + " — upgrade every node promptly"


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
    bullets: list[str] = []
    if eos:
        bullets.append(
            f"**EOS deadlines:** `v{record['version']}` warns at block `{format_height(eos.get('warn_height'))}` "
            f"and halts at `{format_height(eos.get('halt_height'))}` ({days} days)."
        )
    bullets.extend(_security_caution_bullet(sec_count, ghsas))
    return ["> [!CAUTION]", f"> **{title}**", ">", *(f"> - {b}" for b in bullets)]


def _render_embargo_alert(version: str, eos: Any) -> list[str]:
    eos_txt = "Check Mainnet support window below."
    if isinstance(eos, dict) and eos:
        days = eos.get("panic_after_days")
        eos_txt = (
            f"{days}-day Mainnet support (warns `{format_height(eos.get('warn_height'))}`, "
            f"halts `{format_height(eos.get('halt_height'))}`)."
        )
    return [
        "> [!CAUTION]",
        "> **Security release — upgrade every node promptly**",
        ">",
        f"> - **EOS deadlines:** {eos_txt}",
        "> - **Security fixes:** Details withheld under coordinated disclosure embargo; advisories will publish post-adoption.",
    ]


def _render_warning_alert(version: str, eos: dict[str, Any]) -> list[str]:
    halt_h = format_height(eos.get("halt_height"))
    warn_h = format_height(eos.get("warn_height"))
    days = eos.get("panic_after_days")
    return [
        "> [!WARNING]",
        f"> **{days}-day Mainnet End of Support window — schedule your upgrade before block `{halt_h}`**",
        ">",
        f"> - Zebra `v{version}` warns after `{warn_h}` and halts after `{halt_h}`.",
    ]


def _count_entry_kind(entries: list[dict[str, Any]], kind: str) -> int:
    return sum(1 for entry in entries if entry.get("kind") == kind)


def _needs_caution_alert(eos: Any, sec_count: int, nu_count: int) -> bool:
    if sec_count or nu_count:
        return True
    days = eos.get("panic_after_days") if isinstance(eos, dict) else None
    return isinstance(days, int) and days <= 21


def _auto_top_alert(record: dict[str, Any], entries: list[dict[str, Any]]) -> list[str]:
    eos = record.get("eos") or {}
    sec_count = _count_entry_kind(entries, "Security")
    if bool(record.get("embargoed")) and sec_count:
        return _render_embargo_alert(record["version"], eos)
    nu_count = _count_entry_kind(entries, "network-upgrade")
    if _needs_caution_alert(eos, sec_count, nu_count):
        return _render_caution_alert(record, sec_count, nu_count, collect_ghsas(entries))
    if eos:
        return _render_warning_alert(record["version"], eos)
    return []


def build_top_alert(record: dict[str, Any], entries: list[dict[str, Any]]) -> list[str]:
    """Render at most one top GFM urgency alert."""
    explicit = record.get("top_alert")
    if isinstance(explicit, dict) and explicit.get("title"):
        return _render_explicit_alert(explicit, bool(record.get("embargoed")))
    return _auto_top_alert(record, entries)


def _summarize_role_items(items: list[dict[str, Any]], embargoed: bool) -> str:
    sec = sum(1 for i in items if i.get("kind") == "Security")
    brk = sum(1 for i in items if _is_breaking_entry(i))
    acts = sum(1 for i in items if i.get("action"))
    other = len(items) - sec - brk
    counts: list[tuple[int, str]] = [
        (sec, "security fix" if embargoed else f"{sec} security"),
        (brk, f"{brk} breaking"),
        (max(0, acts - brk), f"{acts} action-required"),
        (other, f"{other} updates"),
    ]
    bits = [label for qty, label in counts if qty > 0]
    return "; ".join(bits) + " — check details below."


def _explicit_role_rows(explicit: dict[str, Any]) -> list[tuple[str, str]]:
    rows: list[tuple[str, str]] = []
    for role in ROLE_ORDER:
        note = normalize_inline_text(str(explicit.get(role, "")))
        if note:
            rows.append((ROLE_DISPLAY_LABELS[role], note))
    return rows


def build_role_rows(record: dict[str, Any], entries: list[dict[str, Any]]) -> list[tuple[str, str]]:
    """Build compact <=14-word role rows, omitting empty roles."""
    explicit = record.get("role_notes")
    if isinstance(explicit, dict) and explicit:
        return _explicit_role_rows(explicit)

    grouped: dict[str, list[dict[str, Any]]] = {r: [] for r in ROLE_ORDER}
    for entry in entries:
        if not entry.get("omit_from_details"):
            grouped[role_for_entry(entry)].append(entry)

    embargoed = bool(record.get("embargoed"))
    return [
        (ROLE_DISPLAY_LABELS[role], _summarize_role_items(grouped[role], embargoed))
        for role in ROLE_ORDER
        if grouped[role]
    ]


def _entry_action_pair(entry: dict[str, Any], embargoed: bool) -> tuple[str, str] | None:
    if entry.get("omit_from_details"):
        return None
    if embargoed and entry.get("kind") == "Security":
        return None
    action = normalize_inline_text(str(entry.get("action", "")))
    if not action:
        return None
    tier = "Breaking" if _is_breaking_entry(entry) else "Action Required"
    return tier, action


def _raw_action_candidates(record: dict[str, Any], entries: list[dict[str, Any]]) -> list[tuple[str, str]]:
    embargoed = bool(record.get("embargoed"))
    candidates = [pair for e in entries if (pair := _entry_action_pair(e, embargoed)) is not None]
    for extra in record.get("release_actions", []):
        text = normalize_inline_text(str(extra.get("text", "")))
        tier = normalize_inline_text(str(extra.get("tier", "Action Required") or "Action Required"))
        if text:
            candidates.append((tier, text))
    return candidates


def collect_actions(record: dict[str, Any], entries: list[dict[str, Any]]) -> list[tuple[str, str]]:
    """Deduplicate Breaking and Action Required instructions, keeping Breaking priority."""
    candidates = sorted(
        _raw_action_candidates(record, entries),
        key=lambda pair: 0 if pair[0] == "Breaking" else 1,
    )
    items: list[tuple[str, str]] = []
    seen: set[str] = set()
    for tier, text in candidates:
        if text not in seen:
            seen.add(text)
            items.append((tier, text))
    return items


def _default_db_rollback_note(db: dict[str, Any], prev_db: dict[str, Any]) -> str:
    if not db:
        return "Verify database format and `zebrad.toml` rollback compatibility before upgrading."
    ver_str = f"v{db['major']}.{db['minor']}.{db['patch']}"
    if not prev_db:
        return f"State format `{ver_str}`; verify downgrade and config compatibility in staging before upgrading."
    if prev_db.get("major") == db.get("major"):
        return (
            f"Major format remains `v{db['major']}` (state `{ver_str}`); verify minor compatibility "
            "and test downgrade + `zebrad.toml` keys in staging before relying on rollback."
        )
    return (
        f"Database format bumped from `v{prev_db.get('major')}` to `v{db['major']}` (`{ver_str}`); "
        "downgrade requires resync or pre-upgrade backup."
    )


def _eos_fact_cell(record: dict[str, Any]) -> str:
    explicit = normalize_inline_text(str(record.get("eos_summary", "")))
    if explicit:
        return explicit
    eos = record.get("eos") or {}
    if isinstance(eos, dict) and eos:
        return (
            f"{eos['panic_after_days']} days (`{format_height(eos['warn_height'])}` warn; "
            f"`{format_height(eos['halt_height'])}` halt)."
        )
    return "Check `zebrad/src/components/sync/end_of_support.rs` for support constants."


def build_upgrade_facts(record: dict[str, Any]) -> tuple[str, str, str]:
    """Return `(support_window, database_and_rollback, recovery)` table values."""
    eos_cell = _eos_fact_cell(record)
    db_cell = normalize_inline_text(str(record.get("database_and_rollback", "")))
    if not db_cell:
        db_cell = _default_db_rollback_note(
            record.get("database") or {}, record.get("previous_database") or {}
        )
    rec_cell = normalize_inline_text(str(record.get("recovery", "")))
    if not rec_cell:
        rec_cell = (
            "Confirm `/ready` OK, `zebrad_build_info` `commit`, and rising `zcash_chain_verified_block_height` "
            "(`/healthy` alone passes during silent resync)."
        )
    return eos_cell, db_cell, rec_cell


def _is_visible_notice(entry: dict[str, Any], embargoed: bool) -> bool:
    if entry.get("omit_from_details"):
        return False
    return not (embargoed and entry.get("kind") == "Security")


def collect_notices(record: dict[str, Any], entries: list[dict[str, Any]]) -> list[str]:
    """Collect optional concise review notices, capped at 5."""
    embargoed = bool(record.get("embargoed"))
    candidates = [str(n) for n in record.get("notices", [])]
    candidates.extend(str(e.get("notice", "")) for e in entries if _is_visible_notice(e, embargoed))
    out: list[str] = []
    seen: set[str] = set()
    for raw in candidates:
        text = normalize_inline_text(raw)
        if text and text not in seen:
            seen.add(text)
            out.append(text)
    return out[:MAX_NOTICES]


def _render_actions_section(record: dict[str, Any], actions: list[tuple[str, str]]) -> list[str]:
    if actions:
        return [
            "",
            "> [!IMPORTANT]",
            "> **Action required before or during upgrade**",
            ">",
            *(f"> - **[{tier}]** {text}" for tier, text in actions),
        ]
    if record.get("drop_in_verified"):
        return [
            "",
            "**Drop-in upgrade:** Confirmed drop-in; no configuration, database migration, or client changes required.",
        ]
    return ["", "_Upgrade impact review pending maintainer confirmation (`drop_in_verified: true`)._"]


def _render_group_entries(
    entries: list[dict[str, Any]], group_key: str, embargoed: bool
) -> list[str]:
    if embargoed and group_key == "security":
        return [f"- {EMBARGO_PLACEHOLDER}"]
    return [f"- {normalize_inline_text(e['body'])}" for e in entries]


def _group_entries_for(entries: list[dict[str, Any]], group_key: str) -> list[dict[str, Any]]:
    return [e for e in entries if not e.get("omit_from_details") and e.get("group") == group_key]


def _render_detail_disclosures(entries: list[dict[str, Any]], embargoed: bool) -> list[str]:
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
                *_render_group_entries(group_entries, group_key, embargoed),
                "",
                "</details>",
            ]
        )
    return lines


def _resolved_summary(record: dict[str, Any], entries: list[dict[str, Any]]) -> str:
    return normalize_inline_text(str(record.get("summary", ""))) or default_summary(record, entries)


def _render_role_table(version: str, role_rows: list[tuple[str, str]]) -> list[str]:
    if not role_rows:
        return []
    return [
        "",
        "## What Changes by Role",
        "",
        f"| Operator Role | What to Check in `v{version}` |",
        "|---|---|",
        *(f"| {role} | {check} |" for role, check in role_rows),
    ]


def _render_upgrade_table(version: str, facts: tuple[str, str, str]) -> list[str]:
    eos_cell, db_cell, rec_cell = facts
    return [
        "",
        "## Upgrade Facts & Recovery",
        "",
        f"| Check | Zebra {version} |",
        "|---|---|",
        f"| **Support window** | {eos_cell} |",
        f"| **Database & rollback** | {db_cell} |",
        f"| **Verify recovery** | {rec_cell} |",
    ]


def _render_notices_section(notices: list[str]) -> list[str]:
    if not notices:
        return []
    return ["", "## Behavior Changes to Review", "", *(f"- {n}" for n in notices)]


def render_github(record: dict[str, Any], record_sha: str) -> str:
    """Render `# Zebra <version>` + GFM operator release notes from structured record."""
    version = record["version"]
    entries = apply_entry_overrides(record)
    summary = _resolved_summary(record, entries)
    embargoed = bool(record.get("embargoed"))

    lines = [
        f"# Zebra {version}",
        "",
        f"<!-- zebra-release-notes:v1 version={version} record_sha={record_sha} -->",
        f"{summary}  ",
        build_links_line(record),
    ]
    top_alert = build_top_alert(record, entries)
    if top_alert:
        lines.extend(["", *top_alert])

    lines.extend(_render_role_table(version, build_role_rows(record, entries)))
    lines.extend(_render_actions_section(record, collect_actions(record, entries)))
    lines.extend(_render_upgrade_table(version, build_upgrade_facts(record)))
    lines.extend(_render_notices_section(collect_notices(record, entries)))
    lines.extend(_render_detail_disclosures(entries, embargoed))
    return "\n".join(lines) + "\n"


def _blog_security_lines(record: dict[str, Any], entries: list[dict[str, Any]], eos_cell: str) -> list[str]:
    lines = ["## Security & Upgrade Deadline", "", f"- **Support window:** {eos_cell}"]
    embargoed = bool(record.get("embargoed"))
    if embargoed and any(e.get("kind") == "Security" for e in entries):
        lines.append(f"- **Security fixes:** {EMBARGO_PLACEHOLDER}")
        return lines
    if not embargoed:
        ghsas = collect_ghsas(entries)
        if ghsas:
            links = ", ".join(f"[{g}]({REPO_BASE}/security/advisories/{g})" for g in ghsas)
            lines.append(f"- **Security advisories:** {links}")
    return lines


def _blog_upgrade_lines(record: dict[str, Any], actions: list[tuple[str, str]]) -> list[str]:
    lines = ["", "## Before You Upgrade", ""]
    if actions:
        lines.extend(f"- **[{tier}]** {text}" for tier, text in actions)
    elif record.get("drop_in_verified"):
        lines.append("- **Confirmed drop-in:** No configuration, database migration, or client changes required.")
    else:
        lines.append("- _Upgrade impact review pending maintainer confirmation (`drop_in_verified: true`)._")
    _, db_cell, rec_cell = build_upgrade_facts(record)
    lines.extend(
        [
            "",
            "## Database, Rollback & Recovery Verification",
            "",
            f"- **Database & rollback:** {db_cell}",
            f"- **Verify recovery:** {rec_cell}",
        ]
    )
    return lines


def _blog_detail_lines(entries: list[dict[str, Any]], embargoed: bool) -> list[str]:
    lines = [
        "",
        "## What Changed",
        "",
        "<!-- EDITORIAL: Expand notable highlights below; keep factual links and breaking actions anchored to the release record. -->",
    ]
    for group_key, group_title in DETAIL_GROUPS:
        group_entries = _group_entries_for(entries, group_key)
        if group_entries:
            lines.extend(["", f"### {group_title}", "", *_render_group_entries(group_entries, group_key, embargoed)])
    return lines


def render_blog_skeleton(record: dict[str, Any]) -> str:
    """Render an asynchronous plain-Markdown `zfnd.org` blog draft from the same record."""
    version = record["version"]
    release_date = record.get("release_date", "YYYY-MM-DD") or "YYYY-MM-DD"
    previous_tag = str(record.get("previous_tag", ""))
    entries = apply_entry_overrides(record)
    summary = _resolved_summary(record, entries)
    eos_cell, _, _ = build_upgrade_facts(record)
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
        lines.extend(["", "## Behavior Changes to Review", "", *(f"- {n}" for n in notices)])
    lines.extend(_blog_detail_lines(entries, bool(record.get("embargoed"))))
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
    above_fold = body.split("<details>", 1)[0].rstrip("\n")
    details_part = body.split("<details>", 1)[1] if "<details>" in body else ""
    return {
        "version": record.get("version"),
        "above_fold_lines": len(above_fold.splitlines()),
        "above_fold_bytes": len(above_fold.encode("utf-8")),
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
