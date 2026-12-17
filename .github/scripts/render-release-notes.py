#!/usr/bin/env python3
"""Render operator notes from the same fragments Changie batches for zebrad."""

import argparse
import html
from collections import defaultdict
from pathlib import Path
from textwrap import indent

import release_changes

REPO = "https://github.com/ZcashFoundation/zebra"
INSTALL = "[replace your `zebrad` binary or Docker image](https://zebra.zfnd.org/user/install.html)"


def crate_links(releases):
    return [
        f"[`{name}`]({REPO}/blob/{name}-v{tag}/{name}/CHANGELOG.md)"
        for name, tag in releases
        if name != "zebrad"
    ]


def links(version, previous, releases):
    parts = [f"[Full changelog]({REPO}/blob/v{version}/CHANGELOG.md)"]
    if previous:
        span = f"{previous}...v{version}"
        parts.append(f"[All commits (`{span}`)]({REPO}/compare/{span})")
    crates = crate_links(releases)
    if 0 < len(crates) <= 2:
        parts.append("**Rust crates** " + ", ".join(crates))
    return " · ".join(parts)


def cell(value):
    return value.replace("|", r"\|")


def setup_rows(decisions):
    rows = defaultdict(list)
    before = set()
    for impact, change in decisions:
        if impact not in release_changes.IMPACTS:
            continue
        setup = change["Custom"]["Setup"]
        rows[setup].append(release_changes.summary(change))
        if impact == "before":
            before.add(setup)
    return rows, before


def impact_table(decisions, complete):
    rows, before = setup_rows(decisions)
    if not rows:
        return []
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


def bullet(body):
    # Keep continuation lines inside the list item, including fenced examples.
    return "- " + indent(body.strip("\n"), "  ").removeprefix("  ")


def bullet_section(heading, entries):
    if not entries:
        return []
    return [heading, "", *map(bullet, entries), ""]


def instructions(decisions):
    headings = {key: title for key, (_, title) in release_changes.IMPACTS.items()}
    headings["check"] = "Check before upgrading"
    groups = defaultdict(list)
    for impact, change in decisions:
        if impact in headings:
            step = change["Custom"].get("Action") or change["Body"]
            groups[impact].append(step)

    lines = []
    for key, title in headings.items():
        lines.extend(bullet_section(f"### {title}", dict.fromkeys(groups[key])))
    return lines


def operator_steps(changes, previous, version):
    decisions = [(release_changes.impact_for(c), c) for c in changes]
    complete = all(impact not in {None, "check"} for impact, _ in decisions)
    steps = instructions(decisions)
    if not steps:
        return drop_in_message(previous, version, changes) if complete else []
    return [*impact_table(decisions, complete), "## What you need to do", "", *steps]


def notices(changes, lead):
    messages = [release_changes.notice_for(c) for c in changes]
    if any(c["Kind"] == "Security" for c in changes):
        messages.append("Upgrade promptly for the security fixes in this release.")
    return dict.fromkeys(m for m in messages if m and m != lead)


def alerts(version, changes, lead):
    urgent = any(c["Kind"] in release_changes.URGENT for c in changes)
    lines = ["> [!CAUTION]" if urgent else "> [!IMPORTANT]"]
    for message in notices(changes, lead):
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


def details(title, entries):
    return [
        "",
        "<details>",
        f"<summary><strong>{html.escape(title)} ({len(entries)})</strong></summary>",
        "",
        *map(bullet, entries),
        "",
        "</details>",
    ]


def full_changelog(changes):
    groups = defaultdict(list)
    for change in changes:
        groups[release_changes.area_for(change)].append(change["Body"])

    lines = ["## Full changelog"]
    for key, title in release_changes.AREAS.items():
        if entries := groups.get(key):
            lines.extend(details(title, entries))
    return lines


def current_changes(changes):
    # Only setup and integration instructions carry over to stable. In
    # particular, release candidates have their own deadlines and cutoffs.
    current = [c for c in changes if Path(c["Filename"]).parent.name == "unreleased"]
    if not current:
        raise SystemExit("No pending zebrad fragments to preview.")
    return current


def render(version, previous, changes, releases):
    current = current_changes(changes)
    if previous == "v0.0.0":
        previous = ""
    lead, notable = release_changes.highlights(current)
    lines = [f"# Zebra {version}", "", lead, "", links(version, previous, releases), ""]
    lines.extend(alerts(version, current, lead))
    lines.extend(upgrade_path(previous, current))
    lines.extend(operator_steps(changes, previous, version))
    lines.extend(bullet_section("## Notable changes", notable))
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
