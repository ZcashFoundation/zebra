#!/usr/bin/env python3
"""Check that every Nextest test is selected by some CI run, and every selector names a test.

A test is selected when one of these selects it:

- a workflow run listed in `RUNS`, with the same profile, build, and filter
- an exact `test(=name)` selector in a workflow, such as a GCP stateful job
- the `manual-only` profile, which lists the tests that only run by hand

The inventory is every test in the `RUNS` builds. A test that only compiles
under other features is outside it, so list it in `manual-only` with the
features it needs.

Usage: check-test-selection.py [cargo nextest list arguments...]

The arguments select the Cargo build profile, for example
`--cargo-profile ci-test --locked`. `TEST_FEATURES` and `INDEXER_TEST_FILTER`
come from the environment of the unit test job in tests-unit.yml.
"""

import itertools
import json
import os
import re
import subprocess
import sys
import tomllib
from collections.abc import Collection
from typing import NamedTuple
from pathlib import Path

FEATURES = ["--features", os.environ["TEST_FEATURES"]]


class Run(NamedTuple):
    """A workflow run that selects tests through a profile's default filter."""

    profile: str
    home: str
    # `--run-ignored` value, build, and filter arguments, matching the run's command.
    run_ignored: str
    args: list[str]
    # The files that must invoke the run, with text from each invoking command.
    invocations: list[tuple[str, str]]


RUNS = [
    Run(
        "ci", "PRs and merge queue (tests-unit.yml)", "all", FEATURES,
        [(".github/workflows/tests-unit.yml", '--profile ci --cargo-profile ci-test --locked --features "$TEST_FEATURES" --run-ignored=all')],
    ),
    Run(
        "ci", "PRs and merge queue (tests-unit.yml, indexer)", "default",
        ["-p", "zebra-state", "--features", "indexer", "-E", os.environ["INDEXER_TEST_FILTER"]],
        [(".github/workflows/tests-unit.yml", '--profile ci --cargo-profile ci-test --locked -p zebra-state --features indexer -E "$INDEXER_TEST_FILTER"')],
    ),
    Run(
        "check-no-git-dependencies", "release PRs (tests-unit.yml)", "only", FEATURES,
        [(".github/workflows/tests-unit.yml", "--profile check-no-git-dependencies --locked --run-ignored=only")],
    ),
    # The weekly suite builds with default features. `TEST_FEATURES` is a
    # superset, so listing it here avoids a second build.
    Run(
        "zcashd-compat-integration", "weekly (zcashd-compat-regtest.yml)", "only",
        [*FEATURES, "-p", "zebrad", "--test", "zebrad-tests"],
        [
            (".github/workflows/zcashd-compat-regtest.yml", "make compat-test-regtest"),
            ("make/zcashd-compat.mk", "--profile zcashd-compat-integration"),
        ],
    ),
    Run(
        "manual-only", "manual only (manual-only profile)", "all", FEATURES,
        [(".config/nextest.toml", "[profile.manual-only]")],
    ),
]

# A selector name may embed workflow expressions, such as
# `sync_to_mandatory_checkpoint_${{ ... && 'mainnet' || 'testnet' }}`.
EXACT_SELECTOR = re.compile(r"\btest\(\s*=\s*((?:[A-Za-z0-9_:]|\$\{\{.*?\}\})+)\s*\)")
EXPRESSION = re.compile(r"\$\{\{(.*?)\}\}")
QUOTED = re.compile(r"'([A-Za-z0-9_]*)'")
WORKFLOWS = Path(".github/workflows")
NEXTEST_CONFIG = Path(".config/nextest.toml")


def list_tests(profile: str, run_ignored: str, list_args: list[str]) -> dict[tuple[str, str], bool]:
    """Return every test as `(binary, name)`, mapped to whether `profile` selects it.

    Nextest leaves out binaries that a profile's filter excludes by package.
    """
    output = subprocess.check_output(
        [
            "cargo", "nextest", "list", "--profile", profile, f"--run-ignored={run_ignored}",
            "--message-format", "json", *list_args,
        ]
    )
    return {
        (binary, name): case["filter-match"]["status"] == "matches"
        for binary, suite in json.loads(output)["rust-suites"].items()
        for name, case in suite["testcases"].items()
    }


def expand(selector: str) -> list[str]:
    """Return the names a selector can take, using the quoted literals in each expression."""
    parts = EXPRESSION.split(selector)
    choices = [
        QUOTED.findall(part) if index % 2 else [part] for index, part in enumerate(parts)
    ]
    return ["".join(combination) for combination in itertools.product(*choices)]


def config_selectors() -> set[str]:
    """Return the exact selectors in the Nextest config.

    `manual-only` may name tests outside the inventory, such as feature-gated
    ones. A misspelled entry still fails, because its test stays unselected.
    """
    with NEXTEST_CONFIG.open("rb") as config_file:
        profiles = tomllib.load(config_file)["profile"]
    profiles.pop("manual-only", None)
    expressions = []
    for profile in profiles.values():
        expressions.append(profile.get("default-filter", ""))
        expressions.extend(override.get("filter", "") for override in profile.get("overrides", []))
    return {name for expression in expressions for name in EXACT_SELECTOR.findall(expression)}


def uncommented(path: Path) -> str:
    """Return a file's text without comment lines, since a commented-out command doesn't run."""
    lines = path.read_text().splitlines()
    return "\n".join(line for line in lines if not line.lstrip().startswith("#"))


def missing_invocations(run: Run) -> list[str]:
    """Return the commands that should invoke `run` but are missing from their files."""
    return [
        f"{run.home}: `{text}` in {path}"
        for path, text in run.invocations
        if text not in uncommented(Path(path))
    ]


def workflow_selectors() -> dict[str, set[str]]:
    """Map each selector in the workflows to the workflow files that contain it."""
    selectors: dict[str, set[str]] = {}
    for workflow in sorted(WORKFLOWS.glob("*.yml")):
        for selector in EXACT_SELECTOR.findall(uncommented(workflow)):
            selectors.setdefault(selector, set()).add(workflow.name)
    return selectors


Test = tuple[str, str]


def profile_homes(list_args: list[str]) -> tuple[set[Test], dict[Test, set[str]]]:
    """Return every test as `(binary, name)`, and the runs that select each one."""
    inventory: set[Test] = set()
    homes: dict[Test, set[str]] = {}
    for run in RUNS:
        invoked = not missing_invocations(run)
        tests = list_tests(run.profile, run.run_ignored, [*list_args, *run.args])
        for test, selected in tests.items():
            inventory.add(test)
            if selected and invoked:
                homes.setdefault(test, set()).add(run.home)
    return inventory, homes


def resolve(selector: str, names: Collection[str]) -> list[str]:
    """Return the test names that a selector can select."""
    return [name for name in expand(selector) if name in names]


def is_missing(selector: str, names: Collection[str]) -> bool:
    # A templated selector only needs one alternative to exist, because
    # comparisons in its expression also contribute quoted literals.
    if "${{" in selector:
        return not resolve(selector, names)
    return selector not in names


def missing_selectors(names: Collection[str]) -> list[str]:
    """Return the selectors in the Nextest config and workflows that name no test."""
    missing = [name for name in config_selectors() if name not in names]
    missing += [selector for selector in workflow_selectors() if is_missing(selector, names)]
    return sorted(missing)


def add_workflow_homes(tests_by_name: dict[str, list[Test]], homes: dict[Test, set[str]]) -> None:
    """Add the workflows that select each test by name."""
    for selector, workflows in workflow_selectors().items():
        labels = {f"selected in {workflow}" for workflow in workflows}
        names = resolve(selector, tests_by_name)
        for test in itertools.chain.from_iterable(tests_by_name[name] for name in names):
            homes.setdefault(test, set()).update(labels)


def summarize(homes: dict[Test, set[str]], unselected_count: int) -> list[str]:
    counts: dict[str, int] = {}
    for test_homes in homes.values():
        # Count each test once, under PR CI when that runs it.
        home = min(test_homes, key=lambda home: (not home.startswith("PRs"), home))
        counts[home] = counts.get(home, 0) + 1
    summary = ["| Where the test runs | Tests |", "|---|---|"]
    summary += [f"| {home} | {count} |" for home, count in sorted(counts.items())]
    summary.append(f"| nowhere | {unselected_count} |")
    return summary


def write_summary(summary: list[str]) -> None:
    print("\n".join(summary))
    if summary_path := os.environ.get("GITHUB_STEP_SUMMARY"):
        with open(summary_path, "a") as summary_file:
            summary_file.write("### Test selection\n\n" + "\n".join(summary) + "\n")


def report_error(headline: str, lines: list[str]) -> None:
    if os.environ.get("GITHUB_ACTIONS"):
        headline = f"::error::{headline}"
    print(headline, *(f"  {line}" for line in lines), sep="\n", file=sys.stderr)


def main() -> int:
    inventory, homes = profile_homes(sys.argv[1:])
    tests_by_name: dict[str, list[Test]] = {}
    for test in inventory:
        tests_by_name.setdefault(test[1], []).append(test)

    add_workflow_homes(tests_by_name, homes)
    missing = missing_selectors(tests_by_name)
    unselected = sorted(inventory - homes.keys())
    write_summary(summarize(homes, len(unselected)))

    if missing:
        report_error(
            "These exact selectors in .config/nextest.toml or .github/workflows name no test:",
            missing,
        )
    if unselected:
        report_error(
            "No CI run selects these tests. Select them in a workflow, or list them in the "
            "`manual-only` profile in .config/nextest.toml:",
            [f"{binary}: {name}" for binary, name in unselected],
        )
    if uninvoked := [missing for run in RUNS for missing in missing_invocations(run)]:
        report_error(
            "These runs are no longer invoked. Update RUNS in "
            ".github/scripts/check-test-selection.py to match the workflows:",
            uninvoked,
        )
    return 1 if missing or unselected or uninvoked else 0


if __name__ == "__main__":
    sys.exit(main())
