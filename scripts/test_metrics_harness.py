from __future__ import annotations

import json
from pathlib import Path
import subprocess
import sys
import tempfile
import unittest

import metrics_harness


class MetricsHarnessTests(unittest.TestCase):
    def test_allowlist_never_emits_prompt_source_paths_or_credentials(self) -> None:
        document = {
            "prompt": "secret prompt text",
            "source": "fn secret() {}",
            "path": "C:/private/repo",
            "api_key": "credential-value",
            "metrics": {
                "generation_ms": 20,
                "human_active_ms": 3,
                "prompt": "nested secret",
                "credential": "nested credential",
                "unknown_number": 999,
            },
        }
        result = metrics_harness.aggregate(document)
        rendered = json.dumps(result)
        for secret in (
            "secret prompt",
            "fn secret",
            "C:/private",
            "credential-value",
            "unknown_number",
            "999",
        ):
            self.assertNotIn(secret, rendered)
        self.assertEqual(result["layer_a"]["generation_ms"]["sum"], 20)
        self.assertEqual(result["layer_b"]["human_active_ms"]["sum"], 3)

    def test_statistics_use_nearest_rank_p90_and_standard_median(self) -> None:
        document = [
            {"metrics": {"acceptance_ms": value}}
            for value in [10, 20, 30, 40, 50, 60, 70, 80, 90, 100]
        ]
        result = metrics_harness.aggregate(document)
        stats = result["layer_a"]["acceptance_ms"]
        self.assertEqual(stats["count"], 10)
        self.assertEqual(stats["sum"], 550)
        self.assertEqual(stats["median"], 55)
        self.assertEqual(stats["p90"], 90)
        self.assertEqual(stats["min"], 10)
        self.assertEqual(stats["max"], 100)

    def test_leaf_item_metrics_are_preferred_over_batch_aggregate(self) -> None:
        document = {
            "metrics": {"mcp_tool_calls": 99},
            "items": [
                {"metrics": {"mcp_tool_calls": 2}},
                {"metrics": {"mcp_tool_calls": 3}},
            ],
        }
        result = metrics_harness.aggregate(document)
        stats = result["layer_a"]["mcp_tool_calls"]
        self.assertEqual(stats["count"], 2)
        self.assertEqual(stats["sum"], 5)

    def test_batch_wall_and_preflight_survive_partial_results_without_double_counting(self) -> None:
        document = {
            "batch_id": "sensitive-batch-id",
            "metrics": {"wall_total_ms": 1100, "merge_preflight_ms": 50, "mcp_tool_calls": 5},
            "items": [
                {"id": "first", "task_id": "sensitive-worker-one", "metrics": {"mcp_tool_calls": 2}},
                {"id": "second", "task_id": "sensitive-worker-two", "metrics": {"mcp_tool_calls": 3}},
            ],
        }
        before = metrics_harness.aggregate(document)
        document["results"] = [
            {"id": "first", "task_id": "sensitive-worker-one",
             "metrics": {"mcp_tool_calls": 99, "acceptance_ms": 12}},
        ]
        after = metrics_harness.aggregate(document)
        for result in (before, after):
            self.assertEqual(result["task_record_count"], 2)
            self.assertEqual(result["batch_record_count"], 1)
            self.assertEqual(result["layer_a"]["mcp_tool_calls"]["sum"], 5)
            self.assertEqual(result["task_layer_a"]["mcp_tool_calls"]["count"], 2)
            self.assertEqual(result["batch_layer_a"]["mcp_tool_calls"]["count"], 1)
            self.assertEqual(result["batch_layer_a"]["wall_total_ms"]["sum"], 1100)
            self.assertEqual(result["batch_layer_a"]["merge_preflight_ms"]["sum"], 50)
            self.assertNotIn("wall_total_ms", result["task_layer_a"])
            self.assertNotIn("sensitive-", json.dumps(result))
        self.assertEqual(after["task_layer_a"]["acceptance_ms"]["sum"], 12)

    def test_detail_only_tasks_add_to_truncated_items_and_batch_item_ids_are_scoped(self) -> None:
        document = [
            {
                "batch_id": "one", "duration_ms": 30,
                "items": [{"id": "reused", "metrics": {"mcp_tool_calls": 2}}],
                "results": [
                    {"id": "reused", "task_id": "task-a", "metrics": {"mcp_tool_calls": 2}},
                    {"id": "extra", "task_id": "task-b", "metrics": {"mcp_tool_calls": 3}},
                ],
            },
            {"batch_id": "two", "duration_ms": 40,
             "items": [{"id": "reused", "metrics": {"mcp_tool_calls": 4}}]},
        ]
        result = metrics_harness.aggregate(document)
        self.assertEqual(result["task_record_count"], 3)
        self.assertEqual(result["task_layer_a"]["mcp_tool_calls"]["sum"], 9)
        self.assertEqual(result["batch_layer_a"]["wall_total_ms"]["sum"], 70)

    def test_newer_checkpoint_values_win_when_task_id_arrives_later(self) -> None:
        document = [
            {"batch_id": "one", "revision": 1, "metrics": {"wall_total_ms": 20},
             "items": [{"id": "item", "metrics": {"mcp_tool_calls": 1, "generation_ms": 2}}]},
            {"batch_id": "one", "revision": 2, "metrics": {"wall_total_ms": 40},
             "items": [{"id": "item", "task_id": "task-a", "metrics": {"mcp_tool_calls": 4}}]},
        ]
        for order in (document, list(reversed(document))):
            result = metrics_harness.aggregate(order)
            self.assertEqual(result["task_record_count"], 1)
            self.assertEqual(result["batch_record_count"], 1)
            self.assertEqual(result["task_layer_a"]["mcp_tool_calls"]["sum"], 4)
            self.assertEqual(result["task_layer_a"]["generation_ms"]["sum"], 2)
            self.assertEqual(result["batch_layer_a"]["wall_total_ms"]["sum"], 40)

    def test_external_layer_b_cannot_inject_layer_a_and_joins_by_task_id(self) -> None:
        result = metrics_harness.aggregate(
            {"task_id": "one", "metrics": {"mcp_tool_calls": 4}},
            {"task_id": "one", "metrics": {"mcp_tool_calls": 999, "human_active_ms": 0},
             "layer_b": {"quality_score": 4, "rework_count": None, "generation_ms": 999}},
        )
        self.assertEqual(result["task_record_count"], 1)
        self.assertEqual(result["layer_a"]["mcp_tool_calls"]["sum"], 4)
        self.assertNotIn("generation_ms", result["layer_a"])
        self.assertEqual(result["layer_b"]["human_active_ms"]["sum"], 0)
        self.assertEqual(result["layer_b"]["quality_score"]["count"], 1)
        self.assertNotIn("rework_count", result["layer_b"])

    def test_external_layer_b_is_injected_and_non_numeric_values_are_ignored(self) -> None:
        result = metrics_harness.aggregate(
            {"metrics": {"queue_wait_ms": 4}},
            {
                "human_active_ms": 1200,
                "agent_model_turns": 7,
                "prompt": "must not leak",
                "agent_model_turns_text": "7",
            },
        )
        self.assertEqual(result["layer_a"]["queue_wait_ms"]["sum"], 4)
        self.assertEqual(result["layer_b"]["human_active_ms"]["sum"], 1200)
        self.assertEqual(result["layer_b"]["agent_model_turns"]["sum"], 7)
        self.assertNotIn("must not leak", json.dumps(result))

    def test_gateway_stage_spans_and_legacy_host_wait_stay_distinct(self) -> None:
        result = metrics_harness.aggregate(
            {"batch_id": "one", "metrics": {"rate_limit_events": 1, "rate_limit_wait_ms": 12},
             "items": [
                 {"task_id": "a", "metrics": {"rate_limit_events": 1, "rate_limit_wait_ms": 12,
                  "cdp_ui_lock_wait_ms": 0, "cdp_connect_ms": 9, "cdp_prepare_and_send_ms": 8,
                  "cdp_ui_lock_held_ms": 11, "post_send_observation_ms": 3,
                  "task_submit_to_claim_ms": 7, "task_submit_to_first_successful_tool_ms": 14}},
                 {"task_id": "b", "metrics": {}},
             ]},
            {"task_id": "a", "metrics": {"rate_limit_wait_ms": 5}},
        )
        self.assertEqual(result["task_layer_a"]["rate_limit_wait_ms"]["sum"], 12)
        self.assertEqual(result["batch_layer_a"]["rate_limit_wait_ms"]["sum"], 12)
        self.assertEqual(result["task_layer_b"]["host_rate_limit_wait_ms"]["sum"], 5)
        self.assertNotIn("rate_limit_wait_ms", result["task_layer_b"])
        for field, expected in (
            ("cdp_ui_lock_wait_ms", 0), ("cdp_connect_ms", 9),
            ("cdp_prepare_and_send_ms", 8), ("cdp_ui_lock_held_ms", 11),
            ("post_send_observation_ms", 3), ("task_submit_to_claim_ms", 7),
            ("task_submit_to_first_successful_tool_ms", 14),
        ):
            self.assertEqual(result["task_layer_a"][field]["sum"], expected)
            self.assertEqual(result["layer_a_coverage"]["task"][field]["missing_rate"], 0.5)
        self.assertNotIn("task_submit_to_claim_ms", result["layer_a_coverage"]["batch"])

    def test_large_integer_bytes_are_not_rounded(self) -> None:
        result = metrics_harness.aggregate({"metrics": {"mcp_response_bytes": 2**53 + 1}})
        stats = result["task_layer_a"]["mcp_response_bytes"]
        self.assertEqual(stats["sum"], 2**53 + 1)
        self.assertEqual(stats["p90"], 2**53 + 1)

    def test_cli_round_trip_emits_only_aggregates(self) -> None:
        with tempfile.TemporaryDirectory() as directory:
            input_path = Path(directory) / "input.json"
            output_path = Path(directory) / "output.json"
            input_path.write_text(
                json.dumps({"metrics": {"generation_ms": 8}, "prompt": "private"}),
                encoding="utf-8",
            )
            completed = subprocess.run(
                [
                    sys.executable,
                    str(Path(__file__).with_name("metrics_harness.py")),
                    str(input_path),
                    "--output",
                    str(output_path),
                ],
                check=True,
                text=True,
                capture_output=True,
            )
            self.assertEqual(completed.stdout, "")
            result = json.loads(output_path.read_text(encoding="utf-8"))
            self.assertEqual(result["layer_a"]["generation_ms"]["sum"], 8)
            self.assertNotIn("private", output_path.read_text(encoding="utf-8"))


if __name__ == "__main__":
    unittest.main()
