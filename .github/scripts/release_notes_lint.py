"""GFM, markdownlint, cargo-release, and embargo safety validators for rendered release notes."""

from __future__ import annotations

import re
from dataclasses import dataclass
from typing import Any

from release_notes_model import (
    EMBARGO_PLACEHOLDER,
    GHSA_RE,
    apply_entry_overrides,
    collect_editorial_strings,
    normalize_inline_text,
)

BARE_URL_RE = re.compile(r"(?<![\[(`'<])https?://")
ITALIC_STAR_RE = re.compile(r"(?<!\*)\*[^*\s][^*]*\*(?!\*)")
DROP_IN_CLAIM_RE = re.compile(r"\b(?:confirmed drop-in|drop-in upgrade)\b", re.IGNORECASE)

MAX_ABOVE_FOLD_LINES = 42
MAX_ABOVE_FOLD_BYTES = 4800
MAX_ACTION_CHARS = 300
MAX_ROLE_CELL_WORDS = 14


@dataclass
class _ScanState:
    in_fence: bool = False
    in_details: bool = False
    consecutive_blanks: int = 0
    role_table_open: bool = False
    top_alerts: int = 0
    important_alerts: int = 0


def strip_code_spans(line: str) -> str:
    """Remove inline backtick spans before markdownlint pattern checks."""
    return re.sub(r"`[^`]*`", "", line)


def _check_extra_h1(lines: list[str]) -> list[str]:
    return [
        f"Line {idx}: additional H1 heading would truncate cargo-release output: {line!r}"
        for idx, line in enumerate(lines[1:], start=2)
        if re.match(r"^#\s", line)
    ]


def _check_above_fold_budget(body_text: str) -> list[str]:
    above_fold = body_text.split("<details>", 1)[0].rstrip("\n")
    above_lines = len(above_fold.splitlines())
    above_bytes = len(above_fold.encode("utf-8"))
    errors: list[str] = []
    if above_lines > MAX_ABOVE_FOLD_LINES:
        errors.append(f"Above-the-fold line count {above_lines} exceeds limit {MAX_ABOVE_FOLD_LINES}.")
    if above_bytes > MAX_ABOVE_FOLD_BYTES:
        errors.append(f"Above-the-fold byte size {above_bytes} exceeds limit {MAX_ABOVE_FOLD_BYTES}.")
    return errors


def _body_after_h1(lines: list[str], errors: list[str]) -> str:
    if len(lines) >= 3 and lines[1] == "":
        return "\n".join(lines[2:])
    errors.append("Line 2 must be blank after '# Zebra <version>' heading.")
    return "\n".join(lines[1:])


def _check_header_and_budget(
    lines: list[str], markdown: str, version: str
) -> list[str]:
    expected_h1 = f"# Zebra {version}"
    if not lines or lines[0] != expected_h1:
        return [f"Line 1 must equal {expected_h1!r} for cargo-release extraction."]
    errors = _check_extra_h1(lines)
    if f"<!-- zebra-release-notes:v1 version={version} " not in markdown:
        errors.append("Missing '<!-- zebra-release-notes:v1 version=... -->' provenance comment.")
    body_text = _body_after_h1(lines, errors)
    errors.extend(_check_above_fold_budget(body_text))
    return errors


def _is_role_data_row(line: str) -> bool:
    if not line.startswith("|"):
        return False
    return not line.startswith(("|---", "| ---"))


def _check_role_table_row(line: str, idx: int) -> list[str]:
    if not _is_role_data_row(line):
        return []
    cells = [c.strip() for c in line.strip("|").split("|")]
    if len(cells) < 2 or cells[0] == "Operator Role":
        return []
    words = cells[-1].split()
    if len(words) > MAX_ROLE_CELL_WORDS:
        return [f"Line {idx}: role cell has {len(words)} words (limit {MAX_ROLE_CELL_WORDS})."]
    return []


def _check_action_bullet(line: str, idx: int) -> list[str]:
    if not line.startswith(("> - **[Breaking]**", "> - **[Action Required]**")):
        return []
    action_text = re.sub(r"^>\s*-\s*\*\*\[[^\]]+\]\*\*\s*", "", line)
    if len(action_text) > MAX_ACTION_CHARS:
        return [f"Line {idx}: '[!IMPORTANT]' bullet is {len(action_text)} chars (limit {MAX_ACTION_CHARS})."]
    return []


def _check_line_format(line: str, idx: int) -> list[str]:
    errors: list[str] = []
    trailing = len(line) - len(line.rstrip(" "))
    if trailing not in (0, 2):
        errors.append(f"Line {idx}: trailing spaces ({trailing}) violate MD009.")
    if re.search(r"\]\(#[^)]+\)", line):
        errors.append(f"Line {idx}: '#anchor' link breaks in GitHub Releases: {line!r}")
    if re.match(r"^(?:>\s*)?\*\s", line):
        errors.append(f"Line {idx}: unordered list must use '-' dashes, not '*' (MD004).")
    return errors


def _check_line_hygiene(line: str, idx: int) -> list[str]:
    errors = _check_line_format(line, idx)
    no_code = strip_code_spans(line)
    if ITALIC_STAR_RE.search(re.sub(r"\*\*[^*]+\*\*", "", no_code)):
        errors.append(f"Line {idx}: asterisk emphasis '*...*' violates MD049; use '_..._'.")
    if BARE_URL_RE.search(no_code):
        errors.append(f"Line {idx}: bare URL outside Markdown link or code span (MD034).")
    errors.extend(_check_action_bullet(line, idx))
    return errors


def _line_matches(lines: list[str], idx: int, prefix: str) -> bool:
    return idx < len(lines) and lines[idx].startswith(prefix)


def _check_details_open(lines: list[str], idx: int) -> list[str]:
    if _line_matches(lines, idx, "<summary>"):
        return []
    return [f"Line {idx + 1}: <details> must be immediately followed by <summary>."]


def _check_summary_blank(lines: list[str], idx: int) -> list[str]:
    if idx < len(lines) and lines[idx] == "":
        return []
    return [f"Line {idx}: missing mandatory blank line after </summary>."]


def _check_details_tags(
    lines: list[str], idx: int, stripped: str, in_details: bool
) -> tuple[bool, list[str]]:
    if stripped == "<details>":
        return True, _check_details_open(lines, idx)
    if stripped.startswith("<summary>"):
        return in_details, _check_summary_blank(lines, idx)
    if stripped == "</details>":
        return False, []
    return in_details, []


def _check_fence_boundary(state: _ScanState, stripped: str, idx: int) -> tuple[bool, list[str]]:
    if not stripped.startswith("```"):
        return False, []
    errs: list[str] = []
    if not state.in_fence and re.match(r"^```\s*mermaid\b", stripped, re.IGNORECASE):
        errs.append(f"Line {idx}: Mermaid code blocks are forbidden in GitHub Releases.")
    state.in_fence = not state.in_fence
    return True, errs


def _record_alert_marker(state: _ScanState, line: str, idx: int) -> list[str]:
    alert_m = re.match(r"^>\s*\[!(CAUTION|IMPORTANT|WARNING|NOTE|TIP)\]", line)
    if not alert_m:
        return []
    kind = alert_m.group(1)
    state.top_alerts += int(kind in ("CAUTION", "WARNING", "NOTE"))
    state.important_alerts += int(kind == "IMPORTANT")
    return [f"Line {idx}: GFM alert nested inside <details> is forbidden."] if state.in_details else []


def _update_role_table(state: _ScanState, line: str, idx: int) -> list[str]:
    if line == "## What Changes by Role":
        state.role_table_open = True
        return []
    if not state.role_table_open:
        return []
    if line.startswith("|"):
        return _check_role_table_row(line, idx)
    if line != "":
        state.role_table_open = False
    return []


def _scan_non_fence_line(state: _ScanState, lines: list[str], idx: int) -> list[str]:
    line = lines[idx - 1]
    state.in_details, errors = _check_details_tags(lines, idx, line.strip(), state.in_details)
    errors.extend(_record_alert_marker(state, line, idx))
    errors.extend(_update_role_table(state, line, idx))
    errors.extend(_check_line_hygiene(line, idx))
    return errors


def _scan_one_line(state: _ScanState, lines: list[str], idx: int) -> list[str]:
    line = lines[idx - 1]
    state.consecutive_blanks = state.consecutive_blanks + 1 if line == "" else 0
    errors = [f"Line {idx}: multiple consecutive blank lines (MD012)."] if state.consecutive_blanks > 1 else []
    is_fence, fence_errs = _check_fence_boundary(state, line.strip(), idx)
    errors.extend(fence_errs)
    if not is_fence and not state.in_fence:
        errors.extend(_scan_non_fence_line(state, lines, idx))
    return errors


def _scan_markdown_lines(lines: list[str]) -> list[str]:
    state = _ScanState()
    errors: list[str] = []
    for idx in range(1, len(lines) + 1):
        errors.extend(_scan_one_line(state, lines, idx))
    if state.top_alerts > 1:
        errors.append(f"At most 1 top urgency alert allowed, found {state.top_alerts}.")
    if state.important_alerts > 1:
        errors.append(f"At most 1 [!IMPORTANT] block allowed, found {state.important_alerts}.")
    return errors


def _check_details_blocks(markdown: str) -> list[str]:
    blocks = re.findall(r"<details>\n<summary>.*?</summary>\n\n(.*?)\n\n</details>", markdown, re.DOTALL)
    if markdown.count("<details>") != markdown.count("</details>") or len(blocks) != markdown.count("<details>"):
        return ["Malformed <details>...</details> block structure."]
    return ["Found <details> block with zero '- ' entries." for blk in blocks if not any(ln.startswith("- ") for ln in blk.splitlines())]


def _entry_leaked_in_doc(norm_doc: str, entry: dict[str, Any]) -> bool:
    if entry.get("kind") != "Security":
        return False
    body = normalize_inline_text(str(entry.get("body", "")))
    if not body or body == EMBARGO_PLACEHOLDER:
        return False
    return body in norm_doc


def _check_embargo_markdown(
    markdown: str, raw_entries: list[dict[str, Any]]
) -> list[str]:
    errors: list[str] = []
    if GHSA_RE.search(markdown):
        errors.append("Embargoed release must not disclose GHSA-* identifiers.")
    norm_doc = normalize_inline_text(markdown)
    errors.extend(
        f"Embargoed Security entry {entry['id']!r} body leaked into output."
        for entry in raw_entries
        if _entry_leaked_in_doc(norm_doc, entry)
    )
    return errors


def _entry_has_raw_secret(entry: dict[str, Any]) -> bool:
    if entry.get("kind") != "Security":
        return False
    raw_body = normalize_inline_text(str(entry.get("body", "")))
    return raw_body != EMBARGO_PLACEHOLDER or bool(entry.get("ghsas"))


def _override_leaks_secret(patch: Any) -> bool:
    if not isinstance(patch, dict):
        return False
    if patch.get("ghsas"):
        return True
    return any(GHSA_RE.search(str(patch.get(k, ""))) for k in ("body", "action", "notice"))


def _check_embargo_record_entries(record: dict[str, Any]) -> list[str]:
    errors = [
        f"Embargoed record leaves unredacted Security data on {entry['id']!r}."
        for entry in record.get("entries", [])
        if _entry_has_raw_secret(entry)
    ]
    overrides = record.get("entry_overrides", {})
    errors.extend(
        f"Embargoed record leaves GHSA or secret data in entry_overrides[{eid!r}]."
        for eid, patch in overrides.items()
        if _override_leaks_secret(patch)
    )
    if any(GHSA_RE.search(text) for text in collect_editorial_strings(record)):
        errors.append("Embargoed record discloses GHSA-* identifier in editorial fields or open_checks.")
    return errors


def _has_any_action(record: dict[str, Any], entries: list[dict[str, Any]]) -> bool:
    if record.get("release_actions"):
        return True
    return any(bool(e.get("action")) for e in entries if not e.get("omit_from_details"))


def _check_drop_in_claim(markdown: str, record: dict[str, Any], entries: list[dict[str, Any]]) -> list[str]:
    if not DROP_IN_CLAIM_RE.search(markdown):
        return []
    if _has_any_action(record, entries):
        return ["Drop-in claim contradicts breaking or action-required upgrade steps."]
    if not record.get("drop_in_verified"):
        return ["Drop-in claim rendered without drop_in_verified: true."]
    return []


def _check_blog_link(markdown: str, record: dict[str, Any]) -> list[str]:
    blog = record.get("blog", {})
    blog_url = str(blog.get("url", "")).strip() if isinstance(blog, dict) else ""
    if not blog_url and "Release blog post" in markdown:
        return ["Rendered 'Release blog post' link while blog.url is empty."]
    return []


def _missing_detail_bullet(details_part: str, entry: dict[str, Any], embargoed: bool) -> str | None:
    if entry.get("omit_from_details"):
        return None
    if embargoed and entry.get("kind") == "Security":
        return None
    body = normalize_inline_text(str(entry.get("body", "")))
    if body and f"- {body}" not in details_part:
        return f"Missing detail bullet verbatim for entry {entry['id']!r}."
    return None


def _check_verbatim_details(
    markdown: str, entries: list[dict[str, Any]], embargoed: bool
) -> list[str]:
    details_part = markdown.split("<details>", 1)[1] if "<details>" in markdown else ""
    errors: list[str] = []
    for entry in entries:
        err = _missing_detail_bullet(details_part, entry, embargoed)
        if err:
            errors.append(err)
    return errors


def _check_record_invariants(markdown: str, record: dict[str, Any]) -> list[str]:
    entries = apply_entry_overrides(record)
    embargoed = bool(record.get("embargoed"))
    errors: list[str] = []
    if embargoed:
        errors.extend(_check_embargo_markdown(markdown, entries))
        errors.extend(_check_embargo_record_entries(record))
    errors.extend(_check_drop_in_claim(markdown, record, entries))
    errors.extend(_check_blog_link(markdown, record))
    errors.extend(_check_verbatim_details(markdown, entries, embargoed))
    return errors


def lint_release_notes(
    markdown: str, record: dict[str, Any], *, strict: bool = False
) -> list[str]:
    """Validate GFM hygiene, cargo-release compatibility, budget limits, and safety invariants."""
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

    if strict and record.get("open_checks"):
        errors.append(f"Record still has open_checks blocking release: {record['open_checks']}")
    return errors


def lint_blog_notes(blog_md: str, record: dict[str, Any]) -> list[str]:
    """Validate the rendered `zfnd.org` blog skeleton against structure and embargo rules."""
    version = str(record.get("version", "")).strip()
    entries = apply_entry_overrides(record)
    errors: list[str] = []
    if not blog_md.startswith(f"# Announcing Zebra {version}\n"):
        errors.append(f"Blog skeleton must start with '# Announcing Zebra {version}'.")
    if not blog_md.endswith("\n") or blog_md.endswith("\n\n"):
        errors.append("Blog skeleton must end with a single newline (MD047).")
    if record.get("embargoed"):
        errors.extend(_check_embargo_markdown(blog_md, entries))
    errors.extend(_check_drop_in_claim(blog_md, record, entries))
    return errors
