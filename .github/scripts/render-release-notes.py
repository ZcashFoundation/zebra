#!/usr/bin/env python3
"""Render operator notes from the same fragments Changie batches for zebrad."""

import argparse
import html
from collections import defaultdict
from pathlib import Path

import release_changes

REPO = "https://github.com/ZcashFoundation/zebra"
INSTALL = "[replace your `zebrad` binary or Docker image](https://zebra.zfnd.org/user/install.html)"


def links(version, previous, releases):
    parts = [f"[Full changelog]({REPO}/blob/v{version}/CHANGELOG.md)"]
    if previous:
        span = f"{previous}...v{version}"
        parts.append(f"[All commits (`{span}`)]({REPO}/compare/{span})")
    crates = [
        f"[`{name}`]({REPO}/blob/{name}-v{tag}/{name}/CHANGELOG.md)"
        for name, tag in releases
        if name != "zebrad"
    ]
    if 0 < len(crates) <= 2:
        parts.append("**Rust crates** " + ", ".join(crates))
    return " · ".join(parts)


def cell(value):
    return value.replace("|", r"\|")


def impact_table(rows, before, complete):
    lines = [
        "## Impact by role",
        "",
        "| Setup | Replace and restart? | Summary |",
        "|---|---|---|",
    ]
    # A setup that also needs a client update still cannot restart first.
    for setup in sorted(rows, key=lambda name: name not in before):
        answer, _ = release_changes.IMPACTS[
            "before" if setup in before else "integration"
        ]
        text = " ".join(dict.fromkeys(rows[setup]))
        lines.append(f"| **{cell(setup)}** | **{answer}** | {cell(text)} |")
    lines.append("")
    if complete:
        lines.extend([f"If none of these steps apply, {INSTALL} and restart.", ""])
    return lines


def drop_in_message(previous, version, changes):
    if not previous:
        return []
    if "-" in previous or "-" in version:
        return []
    if any(c["Kind"] in release_changes.URGENT for c in changes):
        return []
    return [
        f"Confirmed drop-in upgrade from {previous}. Replace your `zebrad` binary or Docker image and restart.",
        "",
    ]


def instructions(actions):
    headings = {key: title for key, (_, title) in release_changes.IMPACTS.items()}
    headings["check"] = "Check before upgrading"
    lines = ["## What you need to do", ""]
    for key, title in headings.items():
        if steps := actions.get(key):
            lines.extend([f"### {title}", ""])
            lines.extend(f"- {step}" for step in dict.fromkeys(steps))
            lines.append("")
    return lines


def operator_steps(changes, previous, version):
    rows = defaultdict(list)
    before = set()
    actions = defaultdict(list)
    complete = True
    for change in changes:
        meta = change["Custom"]
        impact = release_changes.impact_for(change)
        if impact in release_changes.IMPACTS:
            rows[meta["Setup"]].append(release_changes.summary(change))
            actions[impact].append(meta["Action"])
        if impact == "before":
            before.add(meta["Setup"])
        if impact == "check":
            actions[impact].append(meta.get("Action") or change["Body"])
        if impact in {None, "check"}:
            complete = False

    if not actions:
        return drop_in_message(previous, version, changes) if complete else []
    table = impact_table(rows, before, complete) if rows else []
    return table + instructions(actions)


def alerts(version, changes, lead):
    kinds = {c["Kind"] for c in changes}
    messages = [release_changes.notice_for(c) for c in changes]
    if "Security" in kinds:
        messages.append("Upgrade promptly for the security fixes in this release.")

    lines = ["> [!CAUTION]" if kinds & release_changes.URGENT else "> [!IMPORTANT]"]
    for message in dict.fromkeys(messages):
        if message and message != lead:
            lines.extend([f"> {message}", ">"])
    return [*lines, f"> {release_changes.support(version)}", ""]


def upgrade_path(previous, changes):
    paths = release_changes.custom_values(changes, "Upgrade")
    if paths:
        advice = " ".join(dict.fromkeys(paths))
    elif previous:
        link = f"[{previous}]({REPO}/releases/tag/{previous})"
        if "-rc." in previous:
            advice = f"If you skipped release candidates, check {link} and earlier candidates for additional upgrade steps."
        else:
            advice = f"If you run a version older than {link}, check the intervening releases for upgrade steps."
    else:
        return []
    return ["**Upgrade path**", "", advice, ""]


def full_changelog(changes):
    groups = defaultdict(list)
    for change in changes:
        groups[release_changes.area_for(change)].append(change["Body"])

    lines = ["## Full changelog"]
    for key, title in release_changes.AREAS.items():
        if entries := groups.get(key):
            lines.extend(
                [
                    "",
                    "<details>",
                    f"<summary><strong>{html.escape(title)} ({len(entries)})</strong></summary>",
                    "",
                ]
            )
            lines.extend(f"- {body}" for body in entries)
            lines.extend(["", "</details>"])
    return lines


def render(version, previous, changes, releases):
    # Only setup and integration instructions carry over to stable. In
    # particular, release candidates have their own deadlines and cutoffs.
    current = [c for c in changes if Path(c["Filename"]).parent.name == "unreleased"]
    if not current:
        raise SystemExit("No pending zebrad fragments to preview.")
    if previous == "v0.0.0":
        previous = ""
    lead, notable = release_changes.highlights(current)
    lines = [f"# Zebra {version}", "", lead, "", links(version, previous, releases), ""]
    lines.extend(alerts(version, current, lead))
    lines.extend(upgrade_path(previous, current))
    lines.extend(operator_steps(changes, previous, version))
    if notable:
        lines.extend(["## Notable changes", "", *(f"- {h}" for h in notable), ""])
    lines.extend(full_changelog(current))
    return "\n".join(lines) + "\n"


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("version", help="zebrad version without the v prefix")
    parser.add_argument("--plan", type=Path)
    args = parser.parse_args()
    prior, fragments = release_changes.collect(args.version)
    plan = (
        [row.split("\t") for row in args.plan.read_text().splitlines() if row]
        if args.plan
        else []
    )
    print(render(args.version, prior, fragments, plan), end="")
