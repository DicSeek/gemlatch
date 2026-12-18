from __future__ import annotations

import json
from pathlib import Path
import subprocess
import sys
import tempfile
import unittest
from unittest.mock import patch

import paired_benchmark


class PairedBenchmarkTests(unittest.TestCase):
    def test_fixture_set_is_frozen_at_fifteen_and_balanced(self) -> None:
        self.assertEqual(len(paired_benchmark.FIXTURES), 15)
        ids = [fixture["id"] for fixture in paired_benchmark.FIXTURES]
        self.assertEqual(len(ids), len(set(ids)))
        categories = [fixture["category"] for fixture in paired_benchmark.FIXTURES]
        for expected in (
            "code_navigation",
            "parallel_review",
            "isolated_rust_write",
        ):
            self.assertEqual(categories.count(expected), 5)

    def test_each_fixture_has_reproducible_samples_and_gates(self) -> None:
        for fixture in paired_benchmark.FIXTURES:
            with self.subTest(fixture=fixture["id"]):
                sample = fixture["sample"]
                self.assertRegex(sample["revision"], r"^[0-9a-f]{40}$")
                self.assertTrue(sample["anchor"])
                self.assertTrue(sample["paths"])
                if fixture["category"] == "parallel_review":
                    self.assertRegex(sample["comparison_base"], r"^[0-9a-f]{40}$")
                elif fixture["category"] == "isolated_rust_write":
                    self.assertEqual(sample["allowed_write_paths"], sample["paths"])
                    self.assertEqual(sample["test_argv"][:4], ["cargo", "test", "--offline", "--locked"])

    def test_abab_and_abba_orders_are_exact_and_balanced(self) -> None:
        abab = paired_benchmark.order_for_block(0)
        abba = paired_benchmark.order_for_block(1)
        self.assertEqual(abab, ["base", "candidate", "base", "candidate"])
        self.assertEqual(abba, ["base", "candidate", "candidate", "base"])
        self.assertEqual(paired_benchmark.order_for_block(2), abab)
        self.assertEqual(abab.count("base"), abba.count("base"))

    def test_pairing_computes_raw_and_adjusted_speedups(self) -> None:
        runs = [
            {
                "variant": "base",
                "block": 0,
                "position": 0,
                "duration_ms": 100.0,
                "external_blocking_ms": 40.0,
                "adjusted_duration_ms": 60.0,
                "success": True,
            },
            {
                "variant": "candidate",
                "block": 0,
                "position": 1,
                "duration_ms": 50.0,
                "external_blocking_ms": 10.0,
                "adjusted_duration_ms": 40.0,
                "success": True,
            },
            {
                "variant": "candidate",
                "block": 0,
                "position": 2,
                "duration_ms": 70.0,
                "external_blocking_ms": 0.0,
                "adjusted_duration_ms": 70.0,
                "success": True,
            },
            {
                "variant": "base",
                "block": 0,
                "position": 3,
                "duration_ms": 140.0,
                "external_blocking_ms": 0.0,
                "adjusted_duration_ms": 140.0,
                "success": True,
            },
        ]
        summary = paired_benchmark.summarize_fixture("fixture", runs)
        self.assertEqual(summary["pair_count"], 2)
        self.assertEqual(summary["raw_pair_median_speedup"], 2.0)
        self.assertAlmostEqual(summary["adjusted_pair_median_speedup"], 1.75)

    def test_failed_runs_never_count_as_fast_successes(self) -> None:
        runs = [
            {
                "variant": "base",
                "block": 0,
                "position": 0,
                "duration_ms": 100.0,
                "external_blocking_ms": 0.0,
                "adjusted_duration_ms": 100.0,
                "success": True,
            },
            {
                "variant": "candidate",
                "block": 0,
                "position": 1,
                "duration_ms": 1.0,
                "external_blocking_ms": 0.0,
                "adjusted_duration_ms": 1.0,
                "success": False,
            },
        ]
        summary = paired_benchmark.summarize_fixture("fixture", runs)
        self.assertIsNone(summary["raw_pair_median_speedup"])
        self.assertEqual(summary["runs"]["candidate"]["success_count"], 0)

    def test_unobserved_values_are_distinct_from_measured_zero(self) -> None:
        missing = paired_benchmark.normalize_runner_result({"duration_ms": 500, "success": True})
        zero = paired_benchmark.normalize_runner_result({
            "duration_ms": 500, "success": True,
            "external_blocking_ms": 0, "human_active_ms": 0,
            "quality_score": 0, "rework_count": 0,
        })
        self.assertIsNone(missing["adjusted_duration_ms"])
        self.assertEqual(missing["adjusted_unavailable_reason"], "external_blocking_unobserved")
        self.assertEqual(zero["adjusted_duration_ms"], 500)
        for key in paired_benchmark.OPTIONAL_METRICS:
            self.assertIsNone(missing[key])
            self.assertEqual(zero[key], 0)
        summary = paired_benchmark.summarize_runs([
            {"variant": "base", **missing}, {"variant": "base", **zero},
            {"variant": "candidate", **missing},
        ])
        self.assertEqual(summary["base"]["human_active_ms_sum"], 0)
        self.assertIsNone(summary["candidate"]["human_active_ms_sum"])
        coverage = summary["base"]["optional_metric_coverage"]["human_active_ms"]
        self.assertEqual(coverage, {"observed_count": 1, "missing_count": 1, "missing_rate": 0.5})

    def test_nonpositive_adjusted_duration_preserves_raw_sample(self) -> None:
        base = paired_benchmark.normalize_runner_result({
            "duration_ms": 500, "external_blocking_ms": 0, "success": True,
        })
        for blocking in (100, 150):
            candidate = paired_benchmark.normalize_runner_result({
                "duration_ms": 100, "external_blocking_ms": blocking, "success": True,
            })
            summary = paired_benchmark.summarize_fixture("fixture", [
                {"variant": "base", "block": 0, "position": 0, **base},
                {"variant": "candidate", "block": 0, "position": 1, **candidate},
            ])
            self.assertEqual(summary["raw_pair_median_speedup"], 5)
            self.assertIsNone(summary["adjusted_pair_median_speedup"])
            self.assertEqual(summary["samples"][1]["external_blocking_ms"], blocking)
            self.assertEqual(summary["samples"][1]["adjusted_unavailable_reason"],
                             "nonpositive_adjusted_duration")

    def test_partial_blocks_never_pair_across_block_boundaries(self) -> None:
        run = {"success": True, "duration_ms": 20, "adjusted_duration_ms": 20}
        result = paired_benchmark.summarize_fixture("fixture", [
            {"variant": "base", "block": 0, "position": 0, **run},
            {"variant": "candidate", "block": 1, "position": 1, **run},
            {"variant": "candidate", "block": 1, "position": 2, **run},
            {"variant": "base", "block": 1, "position": 3, **run},
        ])
        self.assertEqual(result["pair_count"], 1)
        self.assertEqual(result["pairs"][0]["positions"], [2, 3])
        self.assertEqual(result["pairs"][0]["block"], 1)

    def test_timeout_and_launcher_failure_record_elapsed_not_placeholder(self) -> None:
        fixture = paired_benchmark.FIXTURES[0]
        errors = [
            subprocess.TimeoutExpired("runner", timeout=1.25),
            FileNotFoundError("runner unavailable"),
            subprocess.CompletedProcess("runner", returncode=3, stdout="", stderr=""),
            subprocess.CompletedProcess("runner", returncode=0, stdout="not JSON", stderr=""),
        ]
        for failure in errors:
            with self.subTest(failure=failure), patch(
                "paired_benchmark.subprocess.run", side_effect=(
                    failure if isinstance(failure, Exception) else None
                ), return_value=failure,
            ), patch("paired_benchmark.time.perf_counter", side_effect=[10.0, 11.25]):
                run = paired_benchmark.run_one(["runner"], fixture, "base", 0, 0, 2)
            self.assertFalse(run["success"])
            self.assertEqual(run["duration_ms"], 1250)
            self.assertEqual(run["runner_elapsed_ms"], 1250)
            self.assertIsNone(run["adjusted_duration_ms"])
            self.assertIsNotNone(run["error_category"])

    def test_success_distribution_and_all_attempt_cost_are_separate(self) -> None:
        runs = [
            {"variant": "base", "success": False, "duration_ms": 50, "error_category": "timeout"},
            {"variant": "base", "success": False, "duration_ms": 100, "error_category": "exit_1"},
            {"variant": "base", "success": True, "duration_ms": 1500},
        ]
        stats = paired_benchmark.summarize_runs(runs)["base"]
        self.assertEqual(stats["duration_ms"]["median"], 1500)
        self.assertEqual(stats["all_attempt_duration_ms"]["median"], 100)
        self.assertEqual(stats["all_attempt_duration_ms"]["sum"], 1650)
        self.assertEqual(stats["failed_attempt_duration_ms"]["sum"], 150)
        self.assertEqual(stats["failure_reasons"], {"timeout": 1, "exit_1": 1})
        self.assertEqual(stats["success_rate"], 1 / 3)

    def test_print_fixtures_never_claims_measurements(self) -> None:
        completed = subprocess.run(
            [
                sys.executable,
                str(Path(__file__).with_name("paired_benchmark.py")),
                "--print-fixtures",
            ],
            check=True,
            text=True,
            capture_output=True,
        )
        payload = json.loads(completed.stdout)
        self.assertEqual(payload["measurement_status"], "not_measured")
        self.assertEqual(payload["fixture_count"], 15)
        self.assertNotIn("paired_speedup", payload)

    def test_fixture_preflight_failure_does_not_claim_a_measurement(self) -> None:
        with tempfile.TemporaryDirectory() as directory:
            result = subprocess.run(
                [sys.executable, str(Path(__file__).with_name("paired_benchmark.py")),
                 "--check-fixtures", "--repo", directory, "--fixture", "nav_symbol_trace"],
                check=False, text=True, capture_output=True,
            )
        self.assertEqual(result.returncode, 1)
        preflight = json.loads(result.stdout)
        self.assertEqual(preflight["measurement_status"], "not_measured")
        self.assertFalse(preflight["valid"])
        self.assertIn("missing tracked sample", preflight["errors"][0])

    def test_external_runner_contract_drives_abab_and_abba(self) -> None:
        with tempfile.TemporaryDirectory() as directory:
            runner = Path(directory) / "runner.py"
            runner.write_text(
                "import json, os\n"
                "req = json.load(open(os.environ['GEMLATCH_BENCHMARK_REQUEST'], encoding='utf-8'))\n"
                "assert req['schema_version'] == 1 and req['fixture']['sample']['paths']\n"
                "base = 100 if req['variant'] == 'base' else 50\n"
                "blocking = 20 if req['variant'] == 'base' else 0\n"
                "print(json.dumps({'duration_ms': base, 'external_blocking_ms': blocking, "
                "'adjusted_duration_ms': base - blocking, 'success': True, "
                "'human_active_ms': 5, 'quality_score': 4, 'rework_count': 0}))\n",
                encoding="utf-8",
            )
            output = Path(directory) / "result.json"
            subprocess.run(
                [
                    sys.executable,
                    str(Path(__file__).with_name("paired_benchmark.py")),
                    "--runner",
                    sys.executable,
                    "--runner-arg",
                    str(runner),
                    "--fixture",
                    "nav_symbol_trace",
                    "--fixture",
                    "review_concurrency",
                    "--fixture",
                    "rust_test_extension",
                    "--blocks",
                    "2",
                    "--output",
                    str(output),
                ],
                check=True,
            )
            result = json.loads(output.read_text(encoding="utf-8"))
            self.assertEqual(result["measurement_status"], "measured")
            self.assertEqual(result["fixture_count"], 3)
            self.assertEqual(result["paired_speedup"]["valid_raw_pairs"], 12)
            fixture = result["fixtures"][0]
            self.assertEqual(fixture["pair_count"], 4)
            self.assertEqual(fixture["block_orders"], [
                {"block": 0, "variants": ["base", "candidate", "base", "candidate"]},
                {"block": 1, "variants": ["base", "candidate", "candidate", "base"]},
            ])
            self.assertEqual(fixture["raw_pair_median_speedup"], 2.0)
            self.assertAlmostEqual(fixture["adjusted_pair_median_speedup"], 1.6)


if __name__ == "__main__":
    unittest.main()
