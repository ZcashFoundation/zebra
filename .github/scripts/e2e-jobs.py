#!/usr/bin/env python3
"""Print the reader job matrices for .github/workflows/tests-e2e.yml.

The End-to-End Tests workflow has one job per builder module, and one matrix
entry per reader test. This script lists the `e2e` tests with the features of
the `test-tier` cargo alias, prints each reader module's matrix as a GitHub
output, and fails on an `e2e` test whose module has no job.

Run it from the repository root. See
docs/decisions/testing/0005-test-architecture-refactor.md.
"""

import hashlib
import json
import pathlib
import re
import subprocess
import sys
import tomllib
from collections import Counter

# Each builder module holds one test and has its own job.
BUILDERS = {
    "mainnet::build::checkpoint",
    "mainnet::build::tip",
    "mainnet::build::lwd_cache",
    "testnet::build::checkpoint",
    "testnet::build::tip",
}
# Each reader module has a job whose matrix runs one test per entry, keyed by
# the `list-tests` output that holds the matrix.
READERS = {
    "mainnet::checkpoint": "mainnet-checkpoint",
    "mainnet::tip": "mainnet-tip",
    "mainnet::tip_lwd": "mainnet-tip-lwd",
    "testnet::checkpoint": "testnet-checkpoint",
    "testnet::tip": "testnet-tip",
}


def list_e2e_tests():
    with open(".cargo/config.toml", "rb") as config_file:
        alias = tomllib.load(config_file)["alias"]["test-tier"]
    output = subprocess.check_output([
        "cargo", "nextest", "list", "--locked", "--cargo-profile", "ci-test",
        "--message-format", "json", "--features", alias[alias.index("--features") + 1],
        "-p", "zebrad", "--test", "zebrad-tests", "--profile", "e2e", "--run-ignored", "only",
    ])
    return [
        name
        for suite in json.loads(output)["rust-suites"].values()
        for name, case in suite["testcases"].items()
        if case["filter-match"]["status"] == "matches"
    ]


def test_module(test):
    return test.removeprefix("e2e::").rsplit("::", 1)[0]


def job_id(test):
    """A GCE-safe name for the test's instance and disk.

    The deploy workflow adds 26 characters to it, and GCE names stop at 63.
    `generate-checkpoints-<network>` must stay unshortened, because
    checkpoint-update.yml downloads the artifact by that name.
    """
    parts = test.split("::")
    network, name = parts[1], parts[-1]
    job = f"{name.replace('_', '-')}-{network}"
    if len(job) > 34:
        digest = hashlib.sha256(test.encode()).hexdigest()[:8]
        job = f"{job[:25].rstrip('-')}-{digest}"
    return job


def e2e_jobs(tests):
    """The reader matrices, and the errors that stop a test from getting a job."""
    matrices = {output: [] for output in READERS.values()}
    errors = []
    for test in sorted(tests):
        module = test_module(test)
        if module in READERS:
            matrices[READERS[module]].append({
                "test": test,
                "id": job_id(test),
                # A reader named `*sync_update` saves the disk it synced to the tip,
                # so the next run of the other readers starts closer to the tip.
                "saves": test.endswith("sync_update"),
            })
        elif module not in BUILDERS:
            errors.append(f"{test}: its module has no job in tests-e2e.yml")
    return matrices, errors + id_errors(matrices) + builder_errors(tests)


def builder_errors(tests):
    """Builders select a whole module, so each builder module must hold one test."""
    counts = Counter(test_module(test) for test in tests)
    return [
        f"e2e::{module}: a builder module must hold one test, found {counts[module]}"
        for module in sorted(BUILDERS)
        if counts[module] != 1
    ]


def id_errors(matrices):
    """A reader's ID names its instance and disk, so it must not match another job's ID."""
    workflow = pathlib.Path(".github/workflows/tests-e2e.yml").read_text()
    ids = re.findall(r"^\s+test_id: ([\w-]+)$", workflow, re.MULTILINE)
    ids += [entry["id"] for entries in matrices.values() for entry in entries]
    return [
        f"{id}: two e2e jobs have this ID, so rename a test"
        for id in sorted({id for id in ids if ids.count(id) > 1})
    ]


def main():
    matrices, errors = e2e_jobs(list_e2e_tests())
    if errors:
        sys.exit("\n".join(errors))
    for output, entries in matrices.items():
        print(f"{output}: {[entry['test'] for entry in entries]}", file=sys.stderr)
        print(f"{output}={json.dumps(entries)}")


if __name__ == "__main__":
    main()
