#!/usr/bin/env python3
"""Parse and validate Changie `.changes/unreleased/*.yaml` fragments via PyYAML."""

from __future__ import annotations

import json
import re
import sys
from typing import Any

import yaml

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
    r"<(a|area|article|aside|audio|base|br|button|canvas|col|details|div|embed|"
    r"figcaption|figure|footer|form|h[1-6]|header|hr|iframe|img|input|label|link|"
    r"main|math|meta|nav|object|option|p|param|picture|script|section|select|"
    r"source|span|style|summary|svg|table|textarea|track|video|wbr)([\s/>]|$)|"
    r"(^|\s)#\s)",
    re.IGNORECASE,
)


def _node_is_null(node: yaml.Node) -> bool:
    return (
        isinstance(node, yaml.ScalarNode)
        and node.style is None
        and node.value in ("", "~", "null", "Null", "NULL")
    )


_ALLOWED_SCALAR_TAGS = frozenset({"tag:yaml.org,2002:str", "tag:yaml.org,2002:null"})


def _check_scalar_tag(node: yaml.ScalarNode, key: str) -> None:
    if node.tag not in _ALLOWED_SCALAR_TAGS:
        raise ValueError(f"field '{key}' has unsupported YAML tag '{node.tag}'")


def _scalar_text(node: yaml.Node, key: str) -> str:
    if _node_is_null(node):
        return ""
    if not isinstance(node, yaml.ScalarNode):
        raise ValueError(f"field '{key}' must be a scalar string")
    _check_scalar_tag(node, key)
    return node.value


_LINE_BREAK_RE = re.compile(r"[\n\r\x85\u2028\u2029]")


def _spans_multiple_lines(node: yaml.ScalarNode) -> bool:
    if node.start_mark.line == node.end_mark.line:
        return False
    return node.style in ("|", ">", "'", '"') or node.end_mark.column > 0


def _is_multiline_scalar(node: yaml.Node, value: str) -> bool:
    if _LINE_BREAK_RE.search(value):
        return True
    return isinstance(node, yaml.ScalarNode) and _spans_multiple_lines(node)


def _add_custom_pair(
    custom: dict[str, str], multiline: set[str], k_node: yaml.Node, v_node: yaml.Node
) -> None:
    key = _scalar_text(k_node, "custom key")
    if key in custom:
        raise ValueError(f"duplicate custom key '{key}'")
    val = _scalar_text(v_node, f"custom.{key}")
    custom[key] = val
    if _is_multiline_scalar(v_node, val):
        multiline.add(key)


def _parse_custom_node(node: yaml.Node) -> tuple[dict[str, str], set[str]]:
    if _node_is_null(node):
        return {}, set()
    if not isinstance(node, yaml.MappingNode):
        raise ValueError("field 'custom' must be a YAML mapping")
    custom: dict[str, str] = {}
    multiline: set[str] = set()
    for k_node, v_node in node.value:
        _add_custom_pair(custom, multiline, k_node, v_node)
    return custom, multiline


def _compose_root(text: str) -> yaml.MappingNode | None:
    try:
        root = yaml.compose(text, Loader=yaml.BaseLoader)
    except yaml.YAMLError as exc:
        raise ValueError(str(exc)) from exc
    if root is None or _node_is_null(root):
        return None
    if not isinstance(root, yaml.MappingNode):
        raise ValueError("change fragment root must be a YAML mapping")
    return root


def _add_top_pair(
    result: dict[str, Any], multiline: set[str], k_node: yaml.Node, v_node: yaml.Node
) -> None:
    key = _scalar_text(k_node, "top-level key")
    if key in result:
        raise ValueError(f"duplicate key '{key}'")
    if key == "custom":
        result["custom"], custom_multi = _parse_custom_node(v_node)
        multiline.update(custom_multi)
    else:
        result[key] = _scalar_text(v_node, key)


def parse_changie_fragment_with_meta(text: str) -> tuple[dict[str, Any], set[str]]:
    """Parse `.changes/unreleased/*.yaml` and report multi-line `custom` field names."""
    root = _compose_root(text)
    if root is None:
        return {}, set()
    result: dict[str, Any] = {}
    multiline_custom: set[str] = set()
    for k_node, v_node in root.value:
        _add_top_pair(result, multiline_custom, k_node, v_node)
    return result, multiline_custom


def parse_changie_fragment(text: str) -> dict[str, Any]:
    """Parse one `.changes/unreleased/*.yaml` fragment."""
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
