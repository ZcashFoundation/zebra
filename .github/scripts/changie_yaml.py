#!/usr/bin/env python3
"""Stdlib-only YAML subset parser and PR fragment validator for `.changes/unreleased/*.yaml`."""

from __future__ import annotations

import json
import re
import sys
from typing import Any

sys.dont_write_bytecode = True

ALLOWED_AREAS = frozenset(
    {
        "node",
        "mining",
        "rpc-grpc",
        "state",
        "observability",
        "network-mempool",
        "build-packaging",
    }
)

ACTION_PREFIXES = (
    "If you ",
    "If your ",
    "Before upgrading, ",
    "After upgrading, ",
)

FORBIDDEN_ACTION_RE = re.compile(
    r"(\[!(CAUTION|IMPORTANT|WARNING|NOTE|TIP)\]|</[a-zA-Z]|"
    r"<(details|summary|br|hr|div|span|p|a|img|table|script|iframe|style)([\s/>]|$)|"
    r"(^|\s)#\s)",
    re.IGNORECASE,
)

NEWLINE_CHARS = ("\n", "\r", "\u0085", "\u2028", "\u2029")

SIMPLE_ESCAPES = {
    "0": "\0",
    "a": "\a",
    "b": "\b",
    "t": "\t",
    "\t": "\t",
    "n": "\n",
    "v": "\v",
    "f": "\f",
    "r": "\r",
    "e": "\x1b",
    " ": " ",
    '"': '"',
    "/": "/",
    "\\": "\\",
    "N": "\u0085",
    "_": "\u00a0",
    "L": "\u2028",
    "P": "\u2029",
}

_SQ_QUOTE_RE = re.compile(r"''|(')")
_DQ_QUOTE_RE = re.compile(r'\\.|(")')
_DQ_ESCAPE_RE = re.compile(r"\\(x[0-9a-fA-F]{2}|u[0-9a-fA-F]{4}|U[0-9a-fA-F]{8}|.)", re.DOTALL)
_TOKEN_RE = re.compile(r"""'(?:''|[^'])*'|"(?:\\.|[^"\\])*"|.""", re.DOTALL)
_PLAIN_COMMENT_RE = re.compile(r"`[^`]*`|((?:^|\s)#.*)$")
_BLOCK_IND_RE = re.compile(r"^[|>][+-]?\d?(?:\s+#.*|\s*)$")


def _indent_len(line: str) -> int:
    return len(line) - len(line.lstrip(" "))


def _has_newline_char(value: str) -> bool:
    return any(ch in value for ch in NEWLINE_CHARS)


def _strip_plain_comment(text: str) -> str:
    for match in _PLAIN_COMMENT_RE.finditer(text):
        if match.group(1) is not None:
            return text[: match.start(1)].rstrip()
    return text.rstrip()


def _check_trailing_after_quote(rest: str, quote_char: str) -> None:
    stripped = rest.lstrip()
    if stripped and not stripped.startswith("#"):
        raise ValueError(f"Unexpected trailing characters after closing {quote_char}: {rest!r}")


def _decode_escape_token(match: re.Match[str]) -> str:
    tok = match.group(1)
    if tok in SIMPLE_ESCAPES:
        return SIMPLE_ESCAPES[tok]
    if len(tok) > 1:
        code = int(tok[1:], 16)
        if 0xD800 <= code <= 0xDFFF or code > 0x10FFFF:
            raise ValueError(f"Invalid Unicode scalar value: {tok!r}")
        return chr(code)
    raise ValueError(f"Invalid or unsupported YAML escape sequence: \\{tok}")


def _unescape_double_segment(raw: str) -> str:
    return _DQ_ESCAPE_RE.sub(_decode_escape_token, raw)


def _fold_flow_step(paragraphs: list[str], current: list[str], raw: str) -> list[str]:
    stripped = raw.strip()
    if stripped:
        current.append(stripped)
        return current
    if current:
        paragraphs.append(" ".join(current))
        return []
    if paragraphs:
        paragraphs.append("")
    return []


def _fold_flow_lines(raw_lines: list[str]) -> str:
    """Fold wrapped quoted scalar lines matching YAML paragraph folding."""
    paragraphs: list[str] = []
    current: list[str] = []
    for raw in raw_lines:
        current = _fold_flow_step(paragraphs, current, raw)
    if current:
        paragraphs.append(" ".join(current))
    return "\n".join(paragraphs)


def _ends_with_unescaped_backslash(segment: str) -> bool:
    count = len(segment) - len(segment.rstrip("\\"))
    return (count % 2) == 1


def _find_closing_quote(cur: str, quote: str) -> int:
    pattern = _SQ_QUOTE_RE if quote == "'" else _DQ_QUOTE_RE
    return next((m.start() for m in pattern.finditer(cur) if m.group(1) is not None), -1)


def _decode_quoted_segment(raw: str, quote: str) -> str:
    if quote == "'":
        return raw.replace("''", "'")
    return _unescape_double_segment(raw)


def _scan_unclosed_chunk(cur: str, quote: str) -> str:
    if quote == "'":
        return cur.replace("''", "'")
    segment = cur[:-1] if _ends_with_unescaped_backslash(cur) else cur
    return _unescape_double_segment(segment)


def _scan_quoted_line(cur: str, quote: str) -> tuple[str, bool]:
    close_pos = _find_closing_quote(cur, quote)
    if close_pos < 0:
        return _scan_unclosed_chunk(cur, quote), False
    _check_trailing_after_quote(cur[close_pos + 1 :], quote)
    return _decode_quoted_segment(cur[:close_pos], quote), True


def _next_quoted_chunk(lines: list[str], idx: int, start_idx: int, quote: str) -> str:
    if idx >= len(lines):
        raise ValueError(f"Unterminated {quote}-quoted YAML scalar at line {start_idx + 1}")
    nxt = lines[idx]
    return nxt.lstrip(" ") if nxt.strip() else ""


def _finish_quoted_scalar(chunks: list[str], idx: int) -> tuple[str, bool, int]:
    value = chunks[0] if len(chunks) == 1 else _fold_flow_lines(chunks)
    return value, len(chunks) > 1 or _has_newline_char(value), idx + 1


def _parse_quoted_scalar(
    lines: list[str], start_idx: int, first_rest: str, quote: str
) -> tuple[str, bool, int]:
    chunks: list[str] = []
    cur = first_rest[1:]
    idx = start_idx
    while True:
        chunk, closed = _scan_quoted_line(cur, quote)
        chunks.append(chunk)
        if closed:
            return _finish_quoted_scalar(chunks, idx)
        idx += 1
        cur = _next_quoted_chunk(lines, idx, start_idx, quote)


def _chomp_block(text: str, chomp: str, trailing_blanks: int) -> str:
    if chomp == "-":
        return text
    if chomp == "+":
        return text + ("\n" * (trailing_blanks + 1))
    return text + "\n"


def _folded_join(line: str, nxt: str) -> str:
    if not nxt:
        return ""
    if line[0].isspace() or nxt[0].isspace():
        return "\n"
    return " "


def _folded_piece(raw_block: list[str], idx: int) -> str:
    line = raw_block[idx]
    if line == "":
        return "\n"
    if idx + 1 == len(raw_block):
        return line
    return line + _folded_join(line, raw_block[idx + 1])


def _fold_block_lines(raw_block: list[str]) -> str:
    return "".join(_folded_piece(raw_block, idx) for idx in range(len(raw_block)))


def _block_line_slice(
    line: str, parent_indent: int, content_indent: int | None
) -> tuple[str | None, int | None]:
    if not line.strip():
        return "", content_indent
    cur_indent = _indent_len(line)
    limit = parent_indent + 1 if content_indent is None else content_indent
    if cur_indent < limit:
        return None, content_indent
    chosen = cur_indent if content_indent is None else content_indent
    return line[chosen:], chosen


def _collect_block_raw(
    lines: list[str], start_idx: int, parent_indent: int, content_indent: int | None
) -> tuple[list[str], int]:
    raw_block: list[str] = []
    idx = start_idx + 1
    while idx < len(lines):
        sliced, content_indent = _block_line_slice(lines[idx], parent_indent, content_indent)
        if sliced is None:
            break
        raw_block.append(sliced)
        idx += 1
    return raw_block, idx


def _trim_trailing_blanks(raw_block: list[str]) -> int:
    trailing = 0
    while raw_block and raw_block[-1] == "":
        trailing += 1
        raw_block.pop()
    return trailing


def _parse_block_scalar(
    lines: list[str], start_idx: int, indicator: str, parent_indent: int
) -> tuple[str, bool, int]:
    chomp = next((c for c in indicator[1:] if c in ("-", "+")), "")
    hint = next((int(c) for c in indicator[1:] if c.isdigit()), None)
    init_indent = parent_indent + hint if hint is not None else None
    raw_block, idx = _collect_block_raw(lines, start_idx, parent_indent, init_indent)
    trailing_blanks = _trim_trailing_blanks(raw_block)
    if not raw_block:
        return "", True, idx
    body = "\n".join(raw_block) if indicator[0] == "|" else _fold_block_lines(raw_block)
    return _chomp_block(body, chomp, trailing_blanks), True, idx


def _ends_plain_scalar(nxt: str, key_indent: int) -> bool:
    if not nxt.strip():
        return True
    if _indent_len(nxt) <= key_indent:
        return True
    return bool(re.match(r"^\s+[A-Za-z0-9_-]+:", nxt))


def _parse_plain_multiline(
    lines: list[str], idx: int, rest_l: str, key_indent: int
) -> tuple[str, bool, int]:
    parts = [_strip_plain_comment(rest_l)]
    cur_idx = idx + 1
    while cur_idx < len(lines) and not _ends_plain_scalar(lines[cur_idx], key_indent):
        parts.append(_strip_plain_comment(lines[cur_idx].strip()))
        cur_idx += 1
    value = " ".join(p for p in parts if p)
    return value, len(parts) > 1 or _has_newline_char(value), cur_idx


def _parse_scalar_at(lines: list[str], idx: int, rest: str, key_indent: int) -> tuple[str, bool, int]:
    rest_l = rest.lstrip()
    if not rest_l or rest_l.startswith("#"):
        return "", False, idx + 1
    if rest_l[0] in ("|", ">") and _BLOCK_IND_RE.match(rest_l):
        return _parse_block_scalar(lines, idx, rest_l.split("#", 1)[0].strip(), key_indent)
    if rest_l[0] in ("'", '"'):
        return _parse_quoted_scalar(lines, idx, rest_l, rest_l[0])
    return _parse_plain_multiline(lines, idx, rest_l, key_indent)


def _check_unquoted_token(tok: str, text: str) -> bool:
    if len(tok) > 1:
        return False
    if tok in ("'", '"'):
        raise ValueError(f"Unterminated quote in YAML expression: {text!r}")
    return True


def _iter_unquoted(text: str, start: int = 0):
    """Yield `(index, char)` for characters outside single/double YAML quotes."""
    for match in _TOKEN_RE.finditer(text, start):
        tok = match.group(0)
        if _check_unquoted_token(tok, text):
            yield match.start(), tok


def _split_key_value(entry_text: str) -> tuple[str, str]:
    """Split `key: value` at the first unquoted colon."""
    pos = next((p for p, ch in _iter_unquoted(entry_text) if ch == ":"), -1)
    if pos < 0:
        raise ValueError(f"Expected ':' separating key and value in {entry_text!r}")
    return entry_text[:pos], entry_text[pos + 1 :]


def _decode_mapping_key(raw_key: str) -> str:
    key_s = raw_key.strip()
    if not key_s:
        raise ValueError("Empty YAML mapping key")
    if key_s[0] in ("'", '"'):
        decoded, _, _ = _parse_quoted_scalar([key_s], 0, key_s, key_s[0])
        return decoded
    return _strip_plain_comment(key_s)


def _record_custom_entry(
    mapping: dict[str, str], multiline_keys: set[str], entry: tuple[str, str, bool]
) -> None:
    key, val, is_ml = entry
    mapping[key] = val
    if is_ml:
        multiline_keys.add(key)


def _close_flow_at(src: str, pos: int, ch: str) -> str | None:
    if ch == "}":
        _check_trailing_after_quote(src[pos + 1 :], "}")
        return src[1:pos].strip()
    if ch in ("{", "[", "]"):
        raise ValueError(f"Unsupported nested collection in YAML flow mapping: {src!r}")
    return None


def _extract_flow_inner(text: str) -> str:
    """Return content inside `{...}` while ignoring `#` inside quoted values."""
    src = text.lstrip()
    if not src.startswith("{"):
        raise ValueError(f"Malformed YAML flow mapping under 'custom:': {text!r}")
    for pos, ch in _iter_unquoted(src, 1):
        inner = _close_flow_at(src, pos, ch)
        if inner is not None:
            return inner
    raise ValueError(f"Unterminated YAML flow mapping under 'custom:': {text!r}")


def _split_flow_items(inner: str) -> list[str]:
    cuts = [pos for pos, ch in _iter_unquoted(inner) if ch == ","]
    spans = list(zip([0, *(c + 1 for c in cuts)], [*cuts, len(inner)]))
    return [inner[a:b] for a, b in spans if inner[a:b].strip()]


def _parse_flow_mapping(text: str) -> tuple[dict[str, str], set[str]]:
    inner = _extract_flow_inner(text)
    if not inner:
        return {}, set()
    mapping: dict[str, str] = {}
    multiline_keys: set[str] = set()
    for raw_item in _split_flow_items(inner):
        raw_k, raw_v = _split_key_value(raw_item)
        key = _decode_mapping_key(raw_k)
        val, is_ml, _ = _parse_scalar_at([raw_v], 0, raw_v, 0)
        _record_custom_entry(mapping, multiline_keys, (key, val, is_ml))
    return mapping, multiline_keys


def _is_ignorable_line(line: str) -> bool:
    stripped = line.lstrip()
    return not stripped or stripped.startswith("#")


def _skip_blank_or_comment(lines: list[str], idx: int) -> int:
    while idx < len(lines) and _is_ignorable_line(lines[idx]):
        idx += 1
    return idx


def _resolve_sub_indent(cur_ind: int, sub_indent: int | None, line_no: int) -> int:
    if sub_indent is None:
        return cur_ind
    if cur_ind != sub_indent:
        raise ValueError(f"Unexpected indentation under custom: at line {line_no}")
    return sub_indent


def _read_custom_entry(lines: list[str], idx: int, sub_indent: int) -> tuple[str, str, bool, int]:
    raw_k, sub_rest = _split_key_value(lines[idx].lstrip())
    sub_k = _decode_mapping_key(raw_k)
    val, is_ml, next_idx = _parse_scalar_at(lines, idx, sub_rest, sub_indent)
    return sub_k, val, is_ml, next_idx


def _parse_custom_block(lines: list[str], idx: int) -> tuple[dict[str, str], set[str], int]:
    mapping: dict[str, str] = {}
    multiline_keys: set[str] = set()
    sub_indent: int | None = None
    while idx < len(lines):
        idx = _skip_blank_or_comment(lines, idx)
        if idx >= len(lines) or _indent_len(lines[idx]) == 0:
            break
        sub_indent = _resolve_sub_indent(_indent_len(lines[idx]), sub_indent, idx + 1)
        sub_k, val, is_ml, idx = _read_custom_entry(lines, idx, sub_indent)
        _record_custom_entry(mapping, multiline_keys, (sub_k, val, is_ml))
    return mapping, multiline_keys, idx


def _parse_top_custom(lines: list[str], idx: int, rest: str) -> tuple[dict[str, str], set[str], int]:
    rest_s = rest.strip()
    if not rest_s or rest_s.startswith("#"):
        return _parse_custom_block(lines, idx + 1)
    if rest_s.lstrip().startswith("{"):
        custom, multiline_custom = _parse_flow_mapping(rest_s)
        return custom, multiline_custom, idx + 1
    raise ValueError(f"Expected mapping under 'custom:' at line {idx + 1}")


def _read_top_entry(
    lines: list[str], idx: int, result: dict[str, Any], multiline_custom: set[str]
) -> int:
    line = lines[idx]
    if _indent_len(line) != 0:
        raise ValueError(f"Unexpected top-level indentation at line {idx + 1}: {line!r}")
    raw_k, rest = _split_key_value(line)
    key = _decode_mapping_key(raw_k)
    if key == "custom":
        result["custom"], custom_ml, next_idx = _parse_top_custom(lines, idx, rest)
        multiline_custom.update(custom_ml)
        return next_idx
    val, _, next_idx = _parse_scalar_at(lines, idx, rest, 0)
    result[key] = val
    return next_idx


def parse_changie_fragment_with_meta(text: str) -> tuple[dict[str, Any], set[str]]:
    """Parse `.changes/unreleased/*.yaml` and also report multi-line `custom` field names."""
    lines = text.replace("\r\n", "\n").split("\n")
    result: dict[str, Any] = {}
    multiline_custom: set[str] = set()
    idx = _skip_blank_or_comment(lines, 0)
    while idx < len(lines):
        idx = _read_top_entry(lines, idx, result, multiline_custom)
        idx = _skip_blank_or_comment(lines, idx)
    return result, multiline_custom


def parse_changie_fragment(text: str) -> dict[str, Any]:
    """Parse one `.changes/unreleased/*.yaml` fragment using Python stdlib only."""
    parsed, _ = parse_changie_fragment_with_meta(text)
    return parsed


def _outside_zebrad_error(path: str, project: str, field_name: str) -> str:
    return (
        f"::error title=Operator metadata outside zebrad::{path} sets custom.{field_name} on '{project}'; "
        f"only zebrad fragments may declare operator {field_name} metadata."
    )


def _validate_custom_area(path: str, project: str, area: str, is_multiline: bool) -> list[str]:
    if project != "zebrad":
        return [_outside_zebrad_error(path, project, "Area")]
    bad = is_multiline or not area
    if bad or area not in ALLOWED_AREAS:
        return [
            f"::error title=Invalid fragment custom.Area::{path} custom.Area '{area}' must be a single line "
            f"in: {', '.join(sorted(ALLOWED_AREAS))}."
        ]
    return []


def _validate_action_content(path: str, action: str) -> str | None:
    if not action.strip():
        return (
            f"::error title=Empty fragment custom.Action::{path} sets an empty custom.Action; "
            "remove it or write an 'If you ...' instruction."
        )
    if len(action) > 300:
        return f"::error title=custom.Action too long::{path} custom.Action is {len(action)} characters (limit 300)."
    if not action.startswith(ACTION_PREFIXES):
        return (
            f"::error title=Invalid fragment custom.Action::{path} custom.Action must start with "
            "'If you ', 'If your ', 'Before upgrading, ', or 'After upgrading, '."
        )
    if FORBIDDEN_ACTION_RE.search(action):
        return (
            f"::error title=Forbidden markup in custom.Action::{path} custom.Action must not contain HTML tags, "
            "GFM alerts, or Markdown headings."
        )
    return None


def _validate_custom_action(
    path: str, project: str, action: str, is_multiline: bool
) -> tuple[list[str], bool]:
    if project != "zebrad":
        return [_outside_zebrad_error(path, project, "Action")], False
    if is_multiline:
        return [
            f"::error title=Invalid fragment custom.Action::{path} custom.Action must be a single line of at most 300 characters."
        ], False
    err = _validate_action_content(path, action)
    return ([err], False) if err else ([], True)


def _missing_action_error(path: str, project: str, kind: str) -> str | None:
    if project == "zebrad" and kind in ("breaking", "Removed"):
        return (
            f"::error title=Missing operator Action::{path} declares '{kind}' for zebrad without custom.Action. "
            "Add custom: with Action: 'If you ..., ...' (single line, <= 300 chars) in the fragment YAML."
        )
    return None


def _validate_zebrad_custom(
    path: str, parsed: dict[str, Any], custom: dict[str, Any], multiline_custom: set[str]
) -> tuple[list[str], bool]:
    project = str(parsed.get("project") or "")
    kind = str(parsed.get("kind") or "")
    errors: list[str] = []
    if "Area" in custom:
        errors.extend(_validate_custom_area(path, project, custom["Area"], "Area" in multiline_custom))
    if "Action" in custom:
        act_errors, has_valid_action = _validate_custom_action(
            path, project, custom["Action"], "Action" in multiline_custom
        )
        errors.extend(act_errors)
        return errors, has_valid_action
    missing_err = _missing_action_error(path, project, kind)
    if missing_err:
        errors.append(missing_err)
    return errors, False


def validate_custom_metadata(
    path: str, parsed: dict[str, Any], multiline_custom: set[str]
) -> tuple[list[str], bool]:
    """Validate optional `custom.Area` and `custom.Action` on a PR fragment."""
    custom = parsed.get("custom") or {}
    if not isinstance(custom, dict):
        return [f"::error title=Malformed fragment custom section::{path} 'custom' must be a YAML mapping."], False
    return _validate_zebrad_custom(path, parsed, custom, multiline_custom)


def _cli_inspect(path: str) -> int:
    raw = sys.stdin.read()
    try:
        parsed, multiline_custom = parse_changie_fragment_with_meta(raw)
    except ValueError as exc:
        print(f"Malformed change fragment YAML in {path}: {exc}", file=sys.stderr)
        print(f"::error title=Malformed change fragment::{path}: {exc}", file=sys.stderr)
        return 1

    errors, has_action = validate_custom_metadata(path, parsed, multiline_custom)
    for err in errors:
        print(err, file=sys.stderr)
    payload = {
        "project": str(parsed.get("project") or ""),
        "kind": str(parsed.get("kind") or ""),
        "body": str(parsed.get("body") or ""),
        "has_valid_action": has_action,
        "valid_custom": len(errors) == 0,
    }
    print(json.dumps(payload))
    return 0


def main() -> int:
    if len(sys.argv) == 3 and sys.argv[1] == "--inspect":
        return _cli_inspect(sys.argv[2])
    print("usage: changie_yaml.py --inspect <fragment-path>", file=sys.stderr)
    return 2


if __name__ == "__main__":
    raise SystemExit(main())
