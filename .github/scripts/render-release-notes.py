#!/usr/bin/env python3
"""Render operator notes from the same fragments Changie batches for zebrad."""

import argparse
import html
import json
import re
import subprocess
import tempfile
from collections import defaultdict
from pathlib import Path

REPO = "https://github.com/ZcashFoundation/zebra"
AREAS = {
    "Security": "Security Advisories",
    "network-upgrade": "Network Upgrade",
    "breaking": "Breaking Operator Changes",
    "mining": "Mining & Block Templates",
    "rpc-grpc": "RPC, gRPC & Wallet Interfaces",
    "network-mempool": "Networking, Sync & Mempool",
    "observability": "Observability, Metrics & Logging",
    "state": "Verification, State & Consensus",
    "build-packaging": "Install, Containers & Dependencies",
    "node": "Node Operations",
}
URGENT = {"Security", "network-upgrade"}
BREAKING = {"breaking", "Removed"}
IMPACTS = {
    "before": ("No, change setup first", "Change setup first"),
    "integration": ("Yes, then update integrations", "Update integrations"),
}
INSTALL = "[replace your `zebrad` binary or Docker image](https://zebra.zfnd.org/user/install.html)"


def line(text):
    return " ".join(text.split())


def collect(version):
    # Changie's header template exposes the parsed, ordered fragments before
    # the normal batch consumes them. No second YAML parser or release record.
    args = ["changie", "batch", f"v{version}", "-j", "zebrad", "--dry-run"]
    if "-" not in version:
        for directory in sorted(Path(".changes/rc").glob(f"{version}-rc.*")):
            args.extend(["--include", f"rc/{directory.name}"])
    with tempfile.NamedTemporaryFile(
        mode="w", dir=".changes/unreleased", suffix=".tpl"
    ) as template:
        template.write("{{ list .PreviousVersion .Changes | mustToJson }}")
        template.flush()
        args.extend(["--header-path", Path(template.name).name])
        output = subprocess.check_output(args, text=True)
    previous, changes = json.loads(output.split("\n", 2)[1])
    for change in changes or []:
        change["Body"] = line(change["Body"])
        change["Custom"] = {k: line(v) for k, v in (change["Custom"] or {}).items()}
    return previous, changes or []


def support(version):
    source = Path("zebrad/src/components/sync/end_of_support.rs").read_text()
    height = re.search(
        r"^pub const EOS_HEIGHT: Height = Height\(([0-9_]+)\);", source, re.MULTILINE
    )
    if not height:
        raise SystemExit(
            "Could not read the last supported Mainnet block from EOS_HEIGHT."
        )
    days = re.search(
        r"^pub const EOS_WARN_DAYS: u32 = ([0-9_]+);", source, re.MULTILINE
    )
    notice = f"Zebra {version} stops on Mainnet after block **{int(height[1]):,}**. Upgrade again before then."
    if days:
        notice += f" Zebra starts warning about {int(days[1])} days before the cutoff."
    return notice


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


def summary(change):
    # Omit trailing PR links from the decision table and introductory text.
    return re.sub(r"\s*\(\[#\d+\]\([^)]+\)\)$", "", change["Body"])


def impact_for(change):
    meta = change["Custom"]
    impact = meta.get("Impact")
    setup, action = meta.get("Setup"), meta.get("Action")
    if impact in IMPACTS:
        return impact if setup and action else "check"
    if setup or action or change["Kind"] in BREAKING:
        return "check"
    return "none" if impact == "none" else None


def impact_table(rows, before, complete):
    lines = [
        "## Impact by role",
        "",
        "| Setup | Replace and restart? | Summary |",
        "|---|---|---|",
    ]
    # A setup that also needs a client update still cannot restart first.
    for setup in sorted(rows, key=lambda name: name not in before):
        answer, _ = IMPACTS["before" if setup in before else "integration"]
        text = " ".join(dict.fromkeys(rows[setup]))
        lines.append(f"| **{cell(setup)}** | **{answer}** | {cell(text)} |")
    lines.append("")
    if complete:
        lines.extend([f"If none of these steps apply, {INSTALL} and restart.", ""])
    return lines


def drop_in_message(previous, version, changes):
    if not previous or "-" in previous or "-" in version:
        return []
    if any(c["Kind"] in URGENT for c in changes):
        return []
    return [
        f"Confirmed drop-in upgrade from {previous}. Replace your `zebrad` binary or Docker image and restart.",
        "",
    ]


def instructions(actions):
    headings = {key: title for key, (_, title) in IMPACTS.items()}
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
        impact = impact_for(change)
        if impact in IMPACTS:
            rows[meta["Setup"]].append(summary(change))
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


def custom_values(changes, field):
    return [c["Custom"][field] for c in changes if c["Custom"].get(field)]


def highlights(changes):
    choices = custom_values(changes, "Highlight") or [
        summary(c)
        for c in changes
        if not c["Custom"].get("Action") and c["Kind"] not in BREAKING
    ]
    if not choices:
        return summary(changes[0]), []
    lead, *others = dict.fromkeys(choices)
    return lead, others[:5]


def notice_for(change):
    if notice := change["Custom"].get("Notice"):
        return notice
    if change["Kind"] == "network-upgrade":
        return summary(change)
    return None


def alerts(version, changes, lead):
    kinds = {c["Kind"] for c in changes}
    messages = [notice_for(c) for c in changes]
    if "Security" in kinds:
        messages.append("Upgrade promptly for the security fixes in this release.")

    lines = ["> [!CAUTION]" if kinds & URGENT else "> [!IMPORTANT]"]
    for message in dict.fromkeys(messages):
        if message and message != lead:
            lines.extend([f"> {message}", ">"])
    return [*lines, f"> {support(version)}", ""]


def upgrade_path(previous, changes):
    paths = custom_values(changes, "Upgrade")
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


def area_for(change):
    kind = change["Kind"]
    if kind in URGENT:
        return kind
    area = change["Custom"].get("Area", "node")
    if kind in BREAKING and area == "node":
        return "breaking"
    return area if area in AREAS else "node"


def full_changelog(changes):
    groups = defaultdict(list)
    for change in changes:
        groups[area_for(change)].append(change["Body"])

    lines = ["## Full changelog"]
    for key, title in AREAS.items():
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
    lead, notable = highlights(current)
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
    prior, fragments = collect(args.version)
    plan = (
        [row.split("\t") for row in args.plan.read_text().splitlines() if row]
        if args.plan
        else []
    )
    print(render(args.version, prior, fragments, plan), end="")
