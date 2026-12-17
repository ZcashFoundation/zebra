"""Read the release inputs and interpret the operator guidance in Changie fragments."""

import json
import re
import subprocess
import tempfile
from pathlib import Path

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
    changes = changes or []
    for change in changes:
        change["Custom"] = {k: line(v) for k, v in (change["Custom"] or {}).items()}
    return previous, changes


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


def summary(change):
    # Omit trailing PR links from the decision table and introductory text.
    first_paragraph = change["Body"].partition("\n\n")[0]
    return re.sub(r"\s*\(\[#\d+\]\([^)]+\)\)$", "", line(first_paragraph))


def impact_for(change):
    meta = change["Custom"]
    impact = meta.get("Impact")
    setup, action = meta.get("Setup"), meta.get("Action")
    if impact in IMPACTS:
        return impact if setup and action else "check"
    if setup or action:
        return "check"
    if change["Kind"] in BREAKING:
        return "check"
    return "none" if impact == "none" else None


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
    if change["Kind"] == "network-upgrade" and impact_for(change) not in IMPACTS:
        return summary(change)
    return None


def area_for(change):
    kind = change["Kind"]
    if kind in URGENT:
        return kind
    area = change["Custom"].get("Area", "node")
    if kind in BREAKING and area == "node":
        return "breaking"
    return area if area in AREAS else "node"
