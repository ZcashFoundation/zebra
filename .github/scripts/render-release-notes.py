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


def operator_steps(changes, previous, version):
    rows = defaultdict(list)
    before = set()
    actions = defaultdict(list)
    unknown = []
    complete = True
    for change in changes:
        meta = change["Custom"]
        impact = meta.get("Impact")
        setup = meta.get("Setup")
        action = meta.get("Action")
        if action and setup and impact in IMPACTS:
            rows[setup].append(summary(change))
            if impact == "before":
                before.add(setup)
            actions[impact].append(action)
        elif (
            action
            or setup
            or impact in IMPACTS
            or change["Kind"] in {"breaking", "Removed"}
        ):
            unknown.append(action or change["Body"])
            complete = False
        elif impact != "none":
            complete = False

    lines = []
    if rows:
        lines.extend(
            [
                "## Impact by role",
                "",
                "| Setup | Replace and restart? | Summary |",
                "|---|---|---|",
            ]
        )
        # A setup that also needs a client update still cannot restart first.
        for setup in sorted(rows, key=lambda name: name not in before):
            answer, _ = IMPACTS["before" if setup in before else "integration"]
            text = " ".join(dict.fromkeys(rows[setup]))
            lines.append(f"| **{cell(setup)}** | **{answer}** | {cell(text)} |")
        lines.append("")
        if complete:
            lines.extend([f"If none of these steps apply, {INSTALL} and restart.", ""])
    elif (
        complete
        and previous
        and "-" not in previous
        and "-" not in version
        and all(c["Kind"] not in {"Security", "network-upgrade"} for c in changes)
    ):
        lines.extend(
            [
                f"Confirmed drop-in upgrade from {previous}. Replace your `zebrad` binary or Docker image and restart.",
                "",
            ]
        )

    if rows or unknown:
        lines.extend(["## What you need to do", ""])
        for impact, (_, heading) in IMPACTS.items():
            if actions[impact]:
                lines.extend([f"### {heading}", ""])
                lines.extend(f"- {step}" for step in dict.fromkeys(actions[impact]))
                lines.append("")
        if unknown:
            lines.extend(["### Check before upgrading", ""])
            lines.extend(f"- {step}" for step in dict.fromkeys(unknown))
            lines.append("")
    return lines


def render(version, previous, changes, releases):
    # Only setup and integration instructions carry over to stable. In
    # particular, release candidates have their own deadlines and cutoffs.
    current = [c for c in changes if Path(c["Filename"]).parent.name == "unreleased"]
    if not current:
        raise SystemExit("No pending zebrad fragments to preview.")
    if previous == "v0.0.0":
        previous = ""
    kinds = {c["Kind"] for c in current}
    alerts = []
    paths = []
    highlights = []
    groups = defaultdict(list)
    for change in current:
        kind, meta, body = change["Kind"], change["Custom"], change["Body"]
        if meta.get("Notice"):
            alerts.append(meta["Notice"])
        elif kind == "network-upgrade":
            alerts.append(summary(change))
        if meta.get("Upgrade"):
            paths.append(meta["Upgrade"])
        if meta.get("Highlight"):
            highlights.append(meta["Highlight"])
        area = meta.get("Area", "node")
        if kind in {"network-upgrade", "Security"}:
            area = kind
        elif kind in {"breaking", "Removed"} and area == "node":
            area = "breaking"
        groups[area if area in AREAS else "node"].append(body)

    if "Security" in kinds:
        alerts.append("Upgrade promptly for the security fixes in this release.")
    if not highlights:
        highlights = [
            summary(c)
            for c in current
            if not c["Custom"].get("Action")
            and c["Kind"] not in {"breaking", "Removed"}
        ]
    lead = highlights[0] if highlights else summary(current[0])
    lines = [f"# Zebra {version}", "", lead, "", links(version, previous, releases), ""]
    urgent = kinds & {"Security", "network-upgrade"}
    lines.append("> [!CAUTION]" if urgent else "> [!IMPORTANT]")
    for message in dict.fromkeys(alerts):
        if message != lead:
            lines.extend([f"> {message}", ">"])
    lines.extend([f"> {support(version)}", ""])
    if previous and not paths:
        link = f"[{previous}]({REPO}/releases/tag/{previous})"
        if "-rc." in previous:
            paths.append(
                f"If you skipped release candidates, check {link} and earlier candidates for additional upgrade steps."
            )
        else:
            paths.append(
                f"If you run a version older than {link}, check the intervening releases for upgrade steps."
            )
    if paths:
        lines.extend(["**Upgrade path**", "", " ".join(dict.fromkeys(paths)), ""])

    lines.extend(operator_steps(changes, previous, version))
    notable = list(dict.fromkeys(h for h in highlights if h != lead))[:5]
    if notable:
        lines.extend(["## Notable changes", "", *(f"- {h}" for h in notable), ""])
    lines.append("## Full changelog")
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
