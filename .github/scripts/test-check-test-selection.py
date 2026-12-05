#!/usr/bin/env python3
"""Tests for check-test-selection.py, with `cargo nextest list` replaced by fixtures."""

import contextlib
import importlib.util
import io
import os
import tempfile
import unittest
from pathlib import Path

SCRIPT = Path(__file__).with_name("check-test-selection.py")

os.environ.setdefault("TEST_FEATURES", "default-release-binaries")
os.environ.setdefault("INDEXER_TEST_FILTER", "test(/indexer/)")
spec = importlib.util.spec_from_file_location("check_test_selection", SCRIPT)
check = importlib.util.module_from_spec(spec)
spec.loader.exec_module(check)

NEXTEST_CONFIG = """
[profile.ci]
default-filter = 'not test(/^stateful::/) and not test(/^integration::zcashd_compat::/)'

[profile.manual-only]
default-filter = 'test(=stateful::manual)'
"""

TESTS_UNIT = """
jobs:
  unit-tests:
    steps:
      - run: cargo nextest run --profile ci --cargo-profile ci-test --locked --features "$TEST_FEATURES" --run-ignored=all
      - run: cargo nextest run --profile ci --cargo-profile ci-test --locked -p zebra-state --features indexer -E "$INDEXER_TEST_FILTER"
      - run: cargo nextest run --profile check-no-git-dependencies --locked --run-ignored=only
"""

GCP = """
jobs:
  stateful:
    with:
      test_variables: "NEXTEST_FILTER=test(=stateful::sync_${{ inputs.network == 'Mainnet' && 'mainnet' || 'testnet' }})"
  rpc:
    with:
      test_variables: "NEXTEST_FILTER=test(=stateful::rpc)"
"""

COMPAT_WORKFLOW = "jobs:\n  compat:\n    steps:\n      - run: make compat-test-regtest\n"
COMPAT_MAKEFILE = "compat-test-regtest:\n\tcargo nextest run --profile zcashd-compat-integration --run-ignored=only\n"

# Each test's `#[ignore]` state and the profiles whose default filter matches it.
TESTS = {
    "unit::fast": (False, {"ci"}),
    "stateful::sync_mainnet": (True, set()),
    "stateful::sync_testnet": (True, set()),
    "stateful::rpc": (True, set()),
    "stateful::manual": (True, {"manual-only"}),
    "integration::zcashd_compat::ignored": (True, {"zcashd-compat-integration"}),
}


def fake_list_tests(tests: dict[str, tuple[bool, set[str]]]):
    def list_tests(profile: str, run_ignored: str, _args: list[str]):
        policy = {"all": lambda _: True, "only": bool, "default": lambda ignored: not ignored}
        return {
            ("zebrad::zebrad-tests", name): profile in profiles and policy[run_ignored](ignored)
            for name, (ignored, profiles) in tests.items()
        }

    return list_tests


class CheckTestSelection(unittest.TestCase):
    def setUp(self):
        self.root = tempfile.TemporaryDirectory()
        self.addCleanup(self.root.cleanup)
        self.previous_directory = os.getcwd()
        os.chdir(self.root.name)
        self.addCleanup(os.chdir, self.previous_directory)
        self.write(".config/nextest.toml", NEXTEST_CONFIG)
        self.write(".github/workflows/tests-unit.yml", TESTS_UNIT)
        self.write(".github/workflows/zfnd-ci-integration-tests-gcp.yml", GCP)
        self.write(".github/workflows/zcashd-compat-regtest.yml", COMPAT_WORKFLOW)
        self.write("make/zcashd-compat.mk", COMPAT_MAKEFILE)
        self.tests = dict(TESTS)

    def write(self, path: str, content: str) -> None:
        Path(path).parent.mkdir(parents=True, exist_ok=True)
        Path(path).write_text(content)

    def run_check(self) -> tuple[int, str]:
        check.list_tests = fake_list_tests(self.tests)
        stderr = io.StringIO()
        with contextlib.redirect_stdout(io.StringIO()), contextlib.redirect_stderr(stderr):
            status = check.main()
        return status, stderr.getvalue()

    def test_passes_when_every_test_has_a_home(self):
        self.assertEqual(self.run_check(), (0, ""))

    def test_fails_on_a_test_that_no_run_selects(self):
        self.tests["e2e::unscheduled"] = (True, set())
        status, errors = self.run_check()
        self.assertEqual(status, 1)
        self.assertIn("e2e::unscheduled", errors)

    def test_applies_each_runs_ignored_test_policy(self):
        # The weekly suite runs with `--run-ignored=only`, so it skips this test.
        self.tests["integration::zcashd_compat::not_ignored"] = (False, {"zcashd-compat-integration"})
        status, errors = self.run_check()
        self.assertEqual(status, 1)
        self.assertIn("integration::zcashd_compat::not_ignored", errors)

    def test_ignores_commented_out_selectors(self):
        self.write(".github/workflows/zfnd-ci-integration-tests-gcp.yml", GCP.replace(
            '      test_variables: "NEXTEST_FILTER=test(=stateful::rpc)"',
            '      # test_variables: "NEXTEST_FILTER=test(=stateful::rpc)"',
        ))
        status, errors = self.run_check()
        self.assertEqual(status, 1)
        self.assertIn("zebrad::zebrad-tests: stateful::rpc", errors)

    def test_fails_on_a_selector_that_names_no_test(self):
        self.write(".github/workflows/zfnd-ci-integration-tests-gcp.yml", GCP.replace(
            "stateful::rpc)", "stateful::rpcc)"
        ))
        status, errors = self.run_check()
        self.assertEqual(status, 1)
        self.assertIn("stateful::rpcc", errors)

    def test_fails_on_a_templated_selector_that_names_no_test(self):
        self.write(".github/workflows/zfnd-ci-integration-tests-gcp.yml", GCP.replace(
            "stateful::sync_${{", "stateful::synk_${{"
        ))
        status, errors = self.run_check()
        self.assertEqual(status, 1)
        self.assertIn("stateful::synk_", errors)
        self.assertIn("stateful::sync_mainnet", errors)

    def test_fails_when_a_workflow_stops_invoking_a_run(self):
        self.write(".github/workflows/zcashd-compat-regtest.yml", COMPAT_WORKFLOW.replace(
            "compat-test-regtest", "compat-test-smoke"
        ))
        status, errors = self.run_check()
        self.assertEqual(status, 1)
        self.assertIn("make compat-test-regtest", errors)
        self.assertIn("integration::zcashd_compat::ignored", errors)

    def test_manual_only_may_name_a_test_outside_the_builds(self):
        self.write(".config/nextest.toml", NEXTEST_CONFIG.replace(
            "test(=stateful::manual)", "test(=stateful::manual) or test(=stateful::feature_gated)"
        ))
        self.assertEqual(self.run_check(), (0, ""))


if __name__ == "__main__":
    unittest.main()
