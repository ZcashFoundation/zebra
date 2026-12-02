"""Semantic GFM, cargo-release, and operator-invariant validators for rendered release notes."""

from __future__ import annotations

import re
from dataclasses import dataclass
from typing import Any

from release_notes_model import (
    AREA_TITLES,
    AREA_TO_ROLE,
    MAX_NOTICES,
    apply_entry_overrides,
    is_network_upgrade_entry,
    is_security_entry,
    normalize_inline_text,
    role_for_entry,
)

_MD_EMPHASIS_EDGE_RE = re.compile(r"(?<!\w)_+|_+(?!\w)")
DROP_IN_CLAIM_RE = re.compile(r"\b(?:confirmed drop-in|drop-in upgrade)\b", re.IGNORECASE)
DROP_IN_NEGATION_RE = re.compile(r"\b(?:not|no\s+longer|no|isn't|is\s+not|cannot\s+be)\s+(?:a\s+)?$", re.IGNORECASE)
NESTED_ALERT_RE = re.compile(r"^(?:>\s*)*[-*+]\s+(?:>\s*)+\[!(CAUTION|IMPORTANT|WARNING|NOTE|TIP)\]")
ALERT_MARKER_RE = re.compile(r"^(?:>\s*)+\[!(CAUTION|IMPORTANT|WARNING|NOTE|TIP)\]")
MD_LINK_RE = re.compile(r"\[([^\]]+)\]\((?:[^()\s]+|\([^()\s]*\))+\)")
ABOVE_FOLD_STOP_RE = re.compile(r"(?m)^(?:## Full changelog\s*$|<details>)")
CODE_SPAN_RE = re.compile(r"(?<!`)(`+)(?!`)(?:(?!(?<!`)\1(?!`)).)*?(?<!`)\1(?!`)", re.DOTALL)
_PROTECTED_MD_RE = re.compile(
    r"(?<!`)(`+)(?!`)(?:(?!(?<!`)\1(?!`)).)*?(?<!`)\1(?!`)|\\.",
    re.DOTALL,
)
ACTION_PREFIX_RE = re.compile(r"^- (?:\*\*[^*]+:\*\*\s+)?")
MERMAID_FENCE_RE = re.compile(r"^(?:`{3,}|~{3,})\s*mermaid\b", re.IGNORECASE)
FENCE_OPEN_RE = re.compile(r"^(`{3,}|~{3,})")
FENCE_CLOSE_RE = re.compile(r"^(`{3,}|~{3,})\s*$")

MAX_ABOVE_FOLD_LINES = 52
MAX_ABOVE_FOLD_VISIBLE_BYTES = 5200
MAX_ACTION_CHARS = 300
MAX_ROLE_CELL_WORDS = 28
VALID_REPLACE_VERDICTS = frozenset({"**No, change setup first**", "**Yes, then update integrations**"})
VALID_REPLACE_INPUTS = frozenset({"no", "yes_integrations"})
VALID_TIMINGS = frozenset({"before", "alongside"})
VALID_ALERT_KINDS = frozenset({"CAUTION", "WARNING", "NOTE", "IMPORTANT", "TIP"})


@dataclass
class _ScanState:
    fence_char: str = ""
    fence_len: int = 0
    in_details: bool = False
    role_table_open: bool = False
    actions_open: bool = False
    top_alerts: int = 0
    important_alerts: int = 0

    @property
    def in_fence(self) -> bool:
        return bool(self.fence_char)


def strip_code_spans(line: str) -> str:
    """Remove inline backtick spans before pattern checks."""
    return CODE_SPAN_RE.sub("", line)


def extract_above_fold(body_text: str) -> str:
    """Return the top-of-release summary before `## Full changelog` or the first `<details>`."""
    match = ABOVE_FOLD_STOP_RE.search(body_text)
    above = body_text[: match.start()] if match else body_text
    return above.rstrip("\n")


def strip_visible_link_urls(text: str) -> str:
    """Replace Markdown `[label](url)` with `label` while preserving inline code spans."""
    saved: list[str] = []

    def _stash(match: re.Match[str]) -> str:
        saved.append(match.group(0))
        return f"\x00{len(saved) - 1}\x00"

    masked = _PROTECTED_MD_RE.sub(_stash, text)
    stripped = MD_LINK_RE.sub(r"\1", masked)
    return re.sub(r"\x00(\d+)\x00", lambda m: saved[int(m.group(1))], stripped)


def _check_above_fold_budget(body_text: str) -> list[str]:
    above_fold = extract_above_fold(body_text)
    above_lines = len(above_fold.splitlines())
    visible_bytes = len(strip_visible_link_urls(above_fold).encode("utf-8"))
    errors: list[str] = []
    if above_lines > MAX_ABOVE_FOLD_LINES:
        errors.append(f"Above-the-fold line count {above_lines} exceeds limit {MAX_ABOVE_FOLD_LINES}.")
    if visible_bytes > MAX_ABOVE_FOLD_VISIBLE_BYTES:
        errors.append(f"Above-the-fold visible byte size {visible_bytes} exceeds limit {MAX_ABOVE_FOLD_VISIBLE_BYTES}.")
    return errors


def _body_after_h1(lines: list[str], errors: list[str]) -> str:
    if len(lines) >= 3 and lines[1] == "":
        return "\n".join(lines[2:])
    errors.append("Line 2 must be blank after '# Zebra <version>' heading.")
    return "\n".join(lines[1:])


def _check_extra_h1(lines: list[str]) -> list[str]:
    return [
        f"Line {idx}: additional H1 heading would truncate cargo-release output: {line!r}"
        for idx, line in enumerate(lines[1:], start=2)
        if re.match(r"^#\s", line)
    ]


def _check_header_and_budget(lines: list[str], markdown: str, version: str) -> list[str]:
    expected_h1 = f"# Zebra {version}"
    if not lines or lines[0] != expected_h1:
        return [f"Line 1 must equal {expected_h1!r} for cargo-release extraction."]
    errors = _check_extra_h1(lines)
    if f"<!-- zebra-release-notes:v1 version={version} " not in markdown:
        errors.append("Missing '<!-- zebra-release-notes:v1 version=... -->' provenance comment.")
    errors.extend(_check_above_fold_budget(_body_after_h1(lines, errors)))
    return errors


def _is_role_data_row(line: str) -> bool:
    if not line.startswith("|"):
        return False
    return not line.startswith(("|---", "| ---", "| Setup |"))


def _check_role_table_row(line: str, idx: int) -> list[str]:
    if not _is_role_data_row(line):
        return []
    cells = [c.strip() for c in re.split(r"(?<!\\)\|", line.strip().strip("|"))]
    if len(cells) != 3:
        return [f"Line {idx}: Impact by role row must have 3 cells, found {len(cells)}."]
    errors: list[str] = []
    if cells[1] not in VALID_REPLACE_VERDICTS:
        errors.append(f"Line {idx}: invalid Replace and restart? verdict {cells[1]!r}.")
    words = len(MD_LINK_RE.sub(r"\1", cells[2]).split())
    if words > MAX_ROLE_CELL_WORDS:
        errors.append(f"Line {idx}: Impact by role summary has {words} words (limit {MAX_ROLE_CELL_WORDS}).")
    return errors


def _closes_fence(state: _ScanState, stripped: str) -> bool:
    match = FENCE_CLOSE_RE.match(stripped)
    if not match:
        return False
    marker = match.group(1)
    return marker[0] == state.fence_char and len(marker) >= state.fence_len


def _check_fence_boundary(state: _ScanState, stripped: str, idx: int) -> tuple[bool, list[str]]:
    if state.fence_char:
        if not _closes_fence(state, stripped):
            return False, []
        state.fence_char = ""
        state.fence_len = 0
        return True, []
    match = FENCE_OPEN_RE.match(stripped)
    if not match:
        return False, []
    marker = match.group(1)
    state.fence_char = marker[0]
    state.fence_len = len(marker)
    if MERMAID_FENCE_RE.match(stripped):
        return True, [f"Line {idx}: mermaid code blocks are forbidden in GitHub Releases."]
    return True, []


def _missing_summary_blank(lines: list[str], idx: int, stripped: str) -> bool:
    return stripped.endswith("</summary>") and idx < len(lines) and lines[idx] != ""


def _check_details_tags(lines: list[str], idx: int, stripped: str, in_details: bool) -> tuple[bool, list[str]]:
    if stripped == "<details>":
        return True, []
    if stripped == "</details>":
        return False, []
    if _missing_summary_blank(lines, idx, stripped):
        return in_details, [f"Line {idx}: missing mandatory blank line after </summary>."]
    return in_details, []


def _action_body_len(line: str) -> int:
    return len(ACTION_PREFIX_RE.sub("", line, count=1))


def _check_line_semantics(line: str, idx: int, actions_open: bool) -> list[str]:
    no_code = strip_code_spans(line)
    errors: list[str] = []
    if re.search(r"\]\(#[^)]+\)", no_code):
        errors.append(f"Line {idx}: internal #anchor link is broken on GitHub Releases: {line!r}")
    if NESTED_ALERT_RE.match(line):
        errors.append(f"Line {idx}: GFM alert nested inside list item is forbidden.")
    if actions_open and line.startswith("- "):
        body_len = _action_body_len(line)
        if body_len > MAX_ACTION_CHARS:
            errors.append(f"Line {idx}: action text is {body_len} chars (limit {MAX_ACTION_CHARS}).")
    return errors


def _record_alert_marker(state: _ScanState, line: str, idx: int) -> list[str]:
    alert_m = ALERT_MARKER_RE.match(line)
    if not alert_m:
        return []
    kind = alert_m.group(1)
    state.top_alerts += int(kind in ("CAUTION", "WARNING", "NOTE"))
    state.important_alerts += int(kind == "IMPORTANT")
    return [f"Line {idx}: GFM alert nested inside <details> is forbidden."] if state.in_details else []


def _update_section_flags(state: _ScanState, line: str) -> None:
    if line == "## What you need to do":
        state.actions_open = True
    elif line.startswith("## "):
        state.actions_open = False


def _update_role_table(state: _ScanState, line: str, idx: int) -> list[str]:
    if line in ("## Impact by role", "## What Changes by Role"):
        state.role_table_open = True
        return []
    if not state.role_table_open:
        return []
    if line.startswith("|"):
        return _check_role_table_row(line, idx)
    if line != "":
        state.role_table_open = False
    return []


def _scan_one_line(state: _ScanState, lines: list[str], idx: int, line: str) -> list[str]:
    is_fence, fence_errs = _check_fence_boundary(state, line.strip(), idx)
    if is_fence or state.in_fence:
        return fence_errs
    _update_section_flags(state, line)
    state.in_details, tag_errs = _check_details_tags(lines, idx, line.strip(), state.in_details)
    errors = fence_errs + tag_errs
    errors.extend(_record_alert_marker(state, line, idx))
    errors.extend(_update_role_table(state, line, idx))
    errors.extend(_check_line_semantics(line, idx, state.actions_open))
    return errors


def _scan_summary_errors(state: _ScanState) -> list[str]:
    errors: list[str] = []
    if state.top_alerts > 1:
        errors.append(f"At most 1 top urgency alert allowed, found {state.top_alerts}.")
    if state.important_alerts > 1:
        errors.append(f"At most 1 [!IMPORTANT] block allowed, found {state.important_alerts}.")
    if state.in_fence:
        errors.append("Unterminated Markdown code fence at end of document.")
    return errors


def _scan_markdown_lines(lines: list[str]) -> list[str]:
    state = _ScanState()
    errors: list[str] = []
    for idx, line in enumerate(lines, start=1):
        errors.extend(_scan_one_line(state, lines, idx, line))
    errors.extend(_scan_summary_errors(state))
    return errors


def _check_details_blocks(markdown: str) -> list[str]:
    blocks = re.findall(r"<details>\n<summary>.*?</summary>\n\n(.*?)\n\n</details>", markdown, re.DOTALL)
    if markdown.count("<details>") != markdown.count("</details>") or len(blocks) != markdown.count("<details>"):
        return ["Malformed <details>...</details> block structure."]
    return [
        "Found <details> block with zero '- ' entries."
        for blk in blocks
        if not any(ln.startswith("- ") for ln in blk.splitlines())
    ]


def _visible_inline_text(text: str) -> str:
    unlinked = MD_LINK_RE.sub(r"\1", text)
    plain = _MD_EMPHASIS_EDGE_RE.sub("", re.sub(r"[`*~]+", "", unlinked))
    return normalize_inline_text(plain).casefold()


def _extra_has_text(extra: Any) -> bool:
    if not isinstance(extra, dict) or not isinstance(extra.get("text"), str):
        return False
    return bool(normalize_inline_text(extra["text"]))


def _entry_has_action(entry: dict[str, Any]) -> bool:
    act = entry.get("action", "")
    return isinstance(act, str) and bool(normalize_inline_text(act))


def _has_any_action(record: dict[str, Any], entries: list[dict[str, Any]]) -> bool:
    if any(_extra_has_text(a) for a in (record.get("release_actions") or [])):
        return True
    return any(_entry_has_action(e) for e in entries)


def _has_affirmative_drop_in_claim(markdown: str) -> bool:
    vis = _visible_inline_text(markdown)
    for match in DROP_IN_CLAIM_RE.finditer(vis):
        prefix = vis[max(0, match.start() - 24) : match.start()]
        if not DROP_IN_NEGATION_RE.search(prefix):
            return True
    return False


def _check_drop_in_claim(markdown: str, record: dict[str, Any], entries: list[dict[str, Any]]) -> list[str]:
    if not isinstance(record.get("drop_in_verified", False), bool):
        return ["Record field 'drop_in_verified' must be a JSON boolean (true or false)."]
    if not _has_affirmative_drop_in_claim(markdown):
        return []
    if _has_any_action(record, entries) or bool(record.get("impact_rows")):
        return ["Drop-in claim contradicts breaking, impact-row, or action-required upgrade steps."]
    if record.get("drop_in_verified") is not True:
        return ["Drop-in claim rendered without drop_in_verified: true."]
    return []


def _missing_detail_bullet(detail_lines: set[str], entry: dict[str, Any]) -> str | None:
    omit = entry.get("omit_from_details", False)
    if not isinstance(omit, bool):
        return f"Entry {entry.get('id')!r} has non-boolean omit_from_details={omit!r}."
    if omit:
        return None
    body = normalize_inline_text(str(entry.get("body", "")))
    if body and f"- {body}" not in detail_lines:
        return f"Missing detail bullet verbatim for entry {entry['id']!r}."
    return None


def _check_verbatim_details(markdown: str, entries: list[dict[str, Any]]) -> list[str]:
    details_part = markdown.split("<details>", 1)[1] if "<details>" in markdown else ""
    detail_lines = set(details_part.splitlines())
    return [err for entry in entries if (err := _missing_detail_bullet(detail_lines, entry))]


def _requires_caution_alert(record: dict[str, Any], entries: list[dict[str, Any]]) -> bool:
    if any(is_security_entry(e) or is_network_upgrade_entry(e) for e in entries):
        return True
    eos = record.get("eos") or {}
    days = eos.get("panic_after_days") if isinstance(eos, dict) else None
    return isinstance(days, int) and days <= 21


def _check_top_alert_kind(record: dict[str, Any], entries: list[dict[str, Any]]) -> list[str]:
    top_alert = record.get("top_alert")
    if not isinstance(top_alert, dict) or not top_alert.get("kind"):
        return []
    kind = str(top_alert["kind"]).strip().upper()
    if kind not in VALID_ALERT_KINDS:
        return [f"Invalid top_alert.kind {top_alert['kind']!r}."]
    if _requires_caution_alert(record, entries) and kind != "CAUTION":
        return [f"Explicit top_alert.kind {kind!r} cannot downgrade a mandatory CAUTION alert."]
    return []


def _invalid_impact_row(row: Any) -> str | None:
    if not isinstance(row, dict):
        return f"Invalid impact_rows item {row!r}; expected a JSON object."
    setup = normalize_inline_text(str(row.get("setup") or ""))
    summary = normalize_inline_text(str(row.get("summary") or ""))
    if not setup or not summary:
        return f"Invalid impact_rows item {row!r}; 'setup' and 'summary' must be non-empty."
    raw = str(row.get("replace_and_restart", "")).strip().lower()
    if raw not in VALID_REPLACE_INPUTS:
        return f"Invalid impact_rows replace_and_restart {row.get('replace_and_restart')!r}; expected 'no' or 'yes_integrations'."
    return None


def _check_timing_fields(record: dict[str, Any]) -> list[str]:
    errors = [
        f"Invalid release_actions timing {a['timing']!r}; expected 'before' or 'alongside'."
        for a in (record.get("release_actions") or [])
        if isinstance(a, dict) and str(a.get("timing", "")).strip().lower() not in ("", *VALID_TIMINGS)
    ]
    overrides = record.get("entry_overrides") or {}
    errors.extend(
        f"Invalid entry_overrides[{eid!r}].timing {p['timing']!r}; expected 'before' or 'alongside'."
        for eid, p in overrides.items()
        if isinstance(p, dict) and str(p.get("timing", "")).strip().lower() not in ("", *VALID_TIMINGS)
    )
    return errors


def _check_action_types(record: dict[str, Any], entries: list[dict[str, Any]]) -> list[str]:
    errors = [
        f"Entry {entry.get('id')!r} has non-string action {entry['action']!r}."
        for entry in entries
        if "action" in entry and not isinstance(entry["action"], str)
    ]
    for item in record.get("release_actions") or []:
        if not isinstance(item, dict) or not isinstance(item.get("text"), str):
            errors.append("Invalid release_actions entry: 'text' must be a string.")
    return errors


def _check_override_ids(record: dict[str, Any]) -> list[str]:
    known_ids = {e["id"] for e in record.get("entries", []) if isinstance(e, dict) and "id" in e}
    return [
        f"entry_overrides key {eid!r} does not match any extracted entry ID."
        for eid in (record.get("entry_overrides") or {})
        if eid not in known_ids
    ]


def _count_unique_notices(record: dict[str, Any], entries: list[dict[str, Any]]) -> int:
    candidates = [str(n) for n in (record.get("notices") or [])]
    candidates.extend(str(e.get("notice", "")) for e in entries if not e.get("omit_from_details"))
    return len({normalize_inline_text(c) for c in candidates if normalize_inline_text(c)})


def _check_blog_link(markdown: str, record: dict[str, Any]) -> list[str]:
    blog = record.get("blog")
    blog_url = str(blog.get("url", "")).strip() if isinstance(blog, dict) else ""
    if not blog_url and "Release blog post" in markdown:
        return ["Rendered 'Release blog post' link while blog.url is empty."]
    return []


def _before_action_titles(markdown: str) -> set[str]:
    if "### Change setup first\n" not in markdown:
        return set()
    section = markdown.split("### Change setup first\n", 1)[1]
    section = re.split(r"\n#{2,3} ", section, maxsplit=1)[0]
    return {m.group(1).strip().casefold() for m in re.finditer(r"^- \*\*([^*]+):\*\*", section, re.MULTILINE)}


def _row_contradicts_before(row: Any, before_titles: set[str]) -> str | None:
    if not isinstance(row, dict):
        return None
    setup = normalize_inline_text(str(row.get("setup") or ""))
    verdict = str(row.get("replace_and_restart") or "").strip().lower()
    if setup.casefold() in before_titles and verdict == "yes_integrations":
        return f"Impact row {setup!r} has replace_and_restart='yes_integrations' but has a 'Change setup first' action."
    return None


def _is_before_entry_action(entry: dict[str, Any]) -> bool:
    action = normalize_inline_text(str(entry.get("action") or ""))
    if not action:
        return False
    timing = str(entry.get("timing") or "").strip().lower()
    if timing:
        return timing == "before"
    return _is_breaking_entry(entry) or action.lower().startswith("before upgrading,")


_AREA_TITLE_TO_ROLE = {title.casefold(): AREA_TO_ROLE[area].casefold() for area, title in AREA_TITLES.items()}


def _check_impact_row_verdicts(markdown: str, record: dict[str, Any], entries: list[dict[str, Any]]) -> list[str]:
    before_setups = _before_action_titles(markdown)
    before_setups.update(_AREA_TITLE_TO_ROLE[t] for t in list(before_setups) if t in _AREA_TITLE_TO_ROLE)
    before_setups.update(role_for_entry(e).casefold() for e in entries if _is_before_entry_action(e))
    if not before_setups:
        return []
    return [err for row in (record.get("impact_rows") or []) if (err := _row_contradicts_before(row, before_setups))]


def _check_record_invariants(markdown: str, record: dict[str, Any]) -> list[str]:
    entries = apply_entry_overrides(record)
    errors: list[str] = _check_top_alert_kind(record, entries)
    errors.extend(err for row in (record.get("impact_rows") or []) if (err := _invalid_impact_row(row)))
    errors.extend(_check_impact_row_verdicts(markdown, record, entries))
    errors.extend(_check_timing_fields(record))
    errors.extend(_check_override_ids(record))
    errors.extend(_check_action_types(record, entries))
    notice_count = _count_unique_notices(record, entries)
    if notice_count > MAX_NOTICES:
        errors.append(f"Record has {notice_count} unique notices (limit {MAX_NOTICES}).")
    errors.extend(_check_drop_in_claim(markdown, record, entries))
    errors.extend(_check_blog_link(markdown, record))
    errors.extend(_check_verbatim_details(markdown, entries))
    return errors


def _is_breaking_entry(entry: dict[str, Any]) -> bool:
    kind = str(entry.get("kind", "")).strip().lower()
    group = str(entry.get("group", "")).strip().lower()
    return kind in ("breaking", "removed") or group == "breaking"


def _missing_breaking_action(entry: dict[str, Any]) -> bool:
    act = entry.get("action", "")
    return _is_breaking_entry(entry) and not (isinstance(act, str) and normalize_inline_text(act))


def _check_strict_gates(record: dict[str, Any]) -> list[str]:
    entries = apply_entry_overrides(record)
    errors: list[str] = []
    if record.get("open_checks"):
        errors.append(f"Record still has open_checks blocking release: {record['open_checks']}")
    errors.extend(
        f"Breaking/Removed entry {e.get('id')!r} requires a non-empty action or reclassification before publishing."
        for e in entries
        if _missing_breaking_action(e)
    )
    if not _has_any_action(record, entries) and record.get("drop_in_verified") is not True:
        errors.append("Zero-action release requires drop_in_verified: true before publishing.")
    return errors


def lint_release_notes(markdown: str, record: dict[str, Any], *, strict: bool = False) -> list[str]:
    """Validate GFM structure, cargo-release compatibility, budget limits, and operator invariants."""
    version = str(record.get("version", "")).strip()
    if not version:
        return ["Release record is missing 'version'."]
    errors: list[str] = []
    if not markdown.endswith("\n") or markdown.endswith("\n\n"):
        errors.append("Rendered Markdown must end with exactly one newline (MD047).")
    lines = markdown.splitlines()
    errors.extend(_check_header_and_budget(lines, markdown, version))
    errors.extend(_scan_markdown_lines(lines))
    errors.extend(_check_details_blocks(markdown))
    errors.extend(_check_record_invariants(markdown, record))
    if strict:
        errors.extend(_check_strict_gates(record))
    return errors


def lint_blog_notes(blog_md: str, record: dict[str, Any]) -> list[str]:
    """Validate the optional `zfnd.org` blog skeleton against structure and drop-in rules."""
    version = str(record.get("version", "")).strip()
    entries = apply_entry_overrides(record)
    errors: list[str] = []
    if not blog_md.startswith(f"# Announcing Zebra {version}\n"):
        errors.append(f"Blog skeleton must start with '# Announcing Zebra {version}'.")
    if not blog_md.endswith("\n") or blog_md.endswith("\n\n"):
        errors.append("Blog skeleton must end with a single newline (MD047).")
    errors.extend(_check_drop_in_claim(blog_md, record, entries))
    return errors
