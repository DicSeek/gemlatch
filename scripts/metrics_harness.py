#!/usr/bin/env python3
"""Aggregate GemLatch Layer A and externally injected Layer B metrics safely.

The harness accepts task reports, batch reports, or arrays of them. It only
emits statistics for an explicit numeric allowlist. Prompts, source text,
commands, paths, credentials, task IDs, and unknown field names are never copied
to the output. Task observations and batch-level totals are kept separate so
cumulative task time cannot be mistaken for wall-clock batch time.
"""

from __future__ import annotations

import argparse
import json
import math
from pathlib import Path
import sys
from typing import Any


SCHEMA_VERSION = 1

LAYER_A_FIELDS = frozenset(
    {
        "queue_wait_ms",
        "cdp_dispatch_wait_ms",
        "generation_ms",
        "cdp_ui_lock_wait_ms",
        "cdp_connect_ms",
        "cdp_prepare_and_send_ms",
        "cdp_ui_lock_held_ms",
        "post_send_observation_ms",
        "task_submit_to_claim_ms",
        "task_submit_to_first_successful_tool_ms",
        "mcp_tool_calls",
        "mcp_tool_time_ms",
        "acceptance_ms",
        "worktree_prepare_ms",
        "rate_limit_events",
        "rate_limit_retries",
        "rate_limit_wait_ms",
        "verification_preset_attempts",
        "verification_cache_hits",
        "total_ms",
        "task_total_ms",
        "wall_total_ms",
        "mcp_request_bytes",
        "mcp_response_bytes",
        "merge_preflight_ms",
    }
)

LAYER_B_FIELDS = frozenset(
    {
        "agent_model_turns",
        "context_input_bytes",
        "human_active_ms",
        "rework_count",
        "quality_score",
        "host_rate_limit_wait_ms",
        "human_approval_wait_ms",
        "approval_wait_ms",
    }
)

ALLOWED_FIELDS = LAYER_A_FIELDS | LAYER_B_FIELDS
TASK_ONLY_FIELDS = frozenset({"task_submit_to_claim_ms", "task_submit_to_first_successful_tool_ms"})
BATCH_ONLY_FIELDS = frozenset({"merge_preflight_ms", "wall_total_ms", "task_total_ms"})


MetricRecord = dict[str, int | float]
Key = tuple[str | int, ...]


def _is_number(value: Any) -> bool:
    if not isinstance(value, (int, float)) or isinstance(value, bool) or value < 0:
        return False
    try:
        return math.isfinite(value)
    except OverflowError:
        return False


def _metric_record(value: Any, allowed: frozenset[str] = ALLOWED_FIELDS) -> MetricRecord:
    if not isinstance(value, dict):
        return {}
    record = {
        key: item
        for key, item in value.items()
        if key in allowed and _is_number(item)
    }
    # Preserve legacy host input naming without mixing it with gateway wait.
    if "host_rate_limit_wait_ms" in allowed and "rate_limit_wait_ms" not in allowed:
        legacy_wait = value.get("rate_limit_wait_ms")
        if _is_number(legacy_wait):
            record.setdefault("host_rate_limit_wait_ms", legacy_wait)
    return record


def _observations(value: dict[str, Any], allowed: frozenset[str]) -> MetricRecord:
    return {
        **_metric_record(value, allowed),
        **_metric_record(value.get("metrics"), allowed),
        **_metric_record(value.get("layer_b"), allowed & LAYER_B_FIELDS),
    }


def _identifier(value: Any) -> str | None:
    return value if isinstance(value, str) and value else None


def _item_alias(value: dict[str, Any]) -> Key | None:
    item_id = _identifier(value.get("id"))
    if item_id is not None:
        return ("item", item_id)
    index = value.get("index")
    if isinstance(index, int) and not isinstance(index, bool) and index >= 0:
        return ("index", index)
    return None


class _Collector:
    def __init__(self) -> None:
        self.batch: dict[Key, dict[str, tuple[tuple[int, int], int | float]]] = {}
        self.task: dict[Key, dict[str, tuple[tuple[int, int], int | float]]] = {}
        self.aliases: dict[Key, Key] = {}
        self.serial = 0

    def new_key(self) -> Key:
        self.serial += 1
        return ("anonymous", self.serial)

    @staticmethod
    def _put(
        rows: dict[Key, dict[str, tuple[tuple[int, int], int | float]]],
        identity: Key,
        record: MetricRecord,
        rank: tuple[int, int],
    ) -> None:
        existing = rows.setdefault(identity, {})
        for name, value in record.items():
            old = existing.get(name)
            if old is None or rank >= old[0]:
                existing[name] = (rank, value)

    def _bind_alias(self, alias: Key, full: Key) -> None:
        # A later checkpoint may reveal task_id for a previously queued item.
        previous = self.aliases.get(alias, alias)
        if previous == full:
            return
        if previous == alias and (provisional := self.task.pop(alias, None)) is not None:
            for name, (rank, value) in provisional.items():
                self._put(self.task, full, {name: value}, rank)
        self.aliases[alias] = full

    def collect_task(
        self,
        value: Any,
        allowed: frozenset[str],
        scope: Key | None = None,
        rank: tuple[int, int] = (-1, 0),
    ) -> None:
        if isinstance(value, list):
            for leaf in value:
                self.collect_task(leaf, allowed, scope, rank)
            return
        if not isinstance(value, dict):
            return
        nested = value.get("task")
        nested = nested if isinstance(nested, dict) else {}
        task_id = _identifier(value.get("task_id")) or _identifier(nested.get("task_id"))
        alias = _item_alias(value) or _item_alias(nested)
        if task_id is None and scope is None and nested:
            task_id = _identifier(nested.get("id"))
        scoped_alias = (*scope, *alias) if scope is not None and alias is not None else None
        if task_id is not None:
            identity: Key = ("task", task_id)
            if scoped_alias is not None:
                self._bind_alias(scoped_alias, identity)
        elif scoped_alias is not None:
            identity = self.aliases.get(scoped_alias, scoped_alias)
        elif alias is not None and alias[0] == "item":
            identity = ("task", alias[1])
        else:
            identity = self.new_key()

        record = _observations(nested, allowed)
        for detail in (nested.get("report"), value.get("delegate_report")):
            if isinstance(detail, dict):
                record.update(_observations(detail, allowed))
        record.update(_observations(value, allowed))
        if record or (allowed == ALLOWED_FIELDS and (scope is not None or task_id is not None)):
            self._put(self.task, identity, record, rank)

    def collect(self, value: Any, allowed: frozenset[str]) -> None:
        if isinstance(value, list):
            for entry in value:
                self.collect(entry, allowed)
            return
        if not isinstance(value, dict):
            return

        children = tuple(
            (key, value[key]) for key in ("items", "tasks", "results")
            if isinstance(value.get(key), (list, dict))
        )
        batch_id = _identifier(value.get("batch_id"))
        task_like = any(key in value for key in ("task_id", "task", "delegate_report"))
        is_batch = not task_like and (
            bool(children)
            or (batch_id is not None and any(
                key in value for key in ("metrics", "max_parallel", "summary", "duration_ms")
            ))
            or bool(BATCH_ONLY_FIELDS & _observations(value, allowed).keys())
        )
        if is_batch:
            scope = ("batch", batch_id) if batch_id is not None else self.new_key()
            revision = value.get("revision", -1)
            revision = revision if isinstance(revision, int) and not isinstance(revision, bool) else -1
            record = _observations(value, allowed)
            duration = value.get("duration_ms")
            if "wall_total_ms" in allowed and _is_number(duration):
                record.setdefault("wall_total_ms", duration)
            if record or (allowed == ALLOWED_FIELDS and batch_id is not None):
                self._put(self.batch, scope, record, (revision, 0))
            # Primary compact items own overlapping fields. Detailed results fill
            # gaps and add tasks not present in a truncated items preview.
            priorities = {"items": 2, "tasks": 1, "results": 0}
            for key, tasks in children:
                self.collect_task(tasks, allowed, scope, (revision, priorities[key]))
        else:
            self.collect_task(value, allowed)

        for key in ("reports", "runs", "batches"):
            collection = value.get(key)
            if isinstance(collection, (list, dict)):
                self.collect(collection, allowed)

    @staticmethod
    def records(
        rows: dict[Key, dict[str, tuple[tuple[int, int], int | float]]],
    ) -> list[MetricRecord]:
        return [{key: value for key, (_, value) in row.items()} for row in rows.values()]


def extract_records(document: Any) -> list[MetricRecord]:
    collector = _Collector()
    collector.collect(document, ALLOWED_FIELDS)
    return collector.records(collector.task) + collector.records(collector.batch)


def _median(values: list[int | float]) -> int | float:
    ordered = sorted(values)
    middle = len(ordered) // 2
    if len(ordered) % 2:
        return ordered[middle]
    left, right = ordered[middle - 1], ordered[middle]
    if isinstance(left, int) and isinstance(right, int):
        total = left + right
        return total // 2 if total % 2 == 0 else total / 2
    return left + (right - left) / 2


def _percentile_nearest_rank(values: list[int | float], percentile: float) -> int | float:
    ordered = sorted(values)
    rank = max(1, math.ceil(percentile / 100.0 * len(ordered)))
    return ordered[min(rank, len(ordered)) - 1]


def summarize_values(values: list[int | float]) -> dict[str, int | float | None]:
    total = sum(values)
    return {
        "count": len(values),
        "sum": total if isinstance(total, int) or math.isfinite(total) else None,
        "median": _median(values),
        "p90": _percentile_nearest_rank(values, 90.0),
        "min": min(values),
        "max": max(values),
    }


def aggregate(
    document: Any,
    layer_b_document: Any | None = None,
) -> dict[str, Any]:
    collector = _Collector()
    collector.collect(document, ALLOWED_FIELDS)
    if layer_b_document is not None:
        collector.collect(layer_b_document, LAYER_B_FIELDS)

    tasks = collector.records(collector.task)
    batches = collector.records(collector.batch)

    def summarize(rows: list[MetricRecord], allowed: frozenset[str]) -> dict[str, Any]:
        metrics: dict[str, list[int | float]] = {}
        for row in rows:
            for key, value in row.items():
                if key in allowed:
                    metrics.setdefault(key, []).append(value)
        return {key: summarize_values(values) for key, values in sorted(metrics.items())}

    task_a = summarize(tasks, LAYER_A_FIELDS)
    task_b = summarize(tasks, LAYER_B_FIELDS)
    batch_a = summarize(batches, LAYER_A_FIELDS)
    batch_b = summarize(batches, LAYER_B_FIELDS)
    def coverage(
        metrics: dict[str, Any], sample_count: int, allowed: frozenset[str],
    ) -> dict[str, Any]:
        return {
            key: {
                "observed_count": (observed := metrics.get(key, {}).get("count", 0)),
                "missing_count": sample_count - observed,
                "missing_rate": (sample_count - observed) / sample_count if sample_count else None,
            }
            for key in sorted(allowed)
        }

    return {
        "schema_version": SCHEMA_VERSION,
        "record_count": len(tasks) + len(batches),
        "task_record_count": len(tasks),
        "batch_record_count": len(batches),
        "task_layer_a": task_a,
        "task_layer_b": task_b,
        "batch_layer_a": batch_a,
        "batch_layer_b": batch_b,
        "layer_a_coverage": {
            "task": coverage(task_a, len(tasks), LAYER_A_FIELDS - BATCH_ONLY_FIELDS),
            "batch": coverage(batch_a, len(batches), LAYER_A_FIELDS - TASK_ONLY_FIELDS),
        },
        "layer_b_coverage": {
            "task": coverage(task_b, len(tasks), LAYER_B_FIELDS),
            "batch": coverage(batch_b, len(batches), LAYER_B_FIELDS),
        },
        # Compatibility view: no double counts. Task observations win for
        # overlapping keys, and batch-only data remains visible by fallback.
        "layer_a": {**batch_a, **task_a},
        "layer_b": {**batch_b, **task_b},
        "ignored_numeric_values": 0,
    }


def _load_json(path: str) -> Any:
    if path == "-":
        return json.load(sys.stdin)
    return json.loads(Path(path).read_text(encoding="utf-8"))


def main(argv: list[str] | None = None) -> int:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("input", nargs="?", default="-", help="JSON report path or - for stdin")
    parser.add_argument(
        "--layer-b",
        metavar="PATH",
        help="optional external host/session JSON containing numeric Layer B fields",
    )
    parser.add_argument("--output", type=Path, help="write JSON to this path instead of stdout")
    parser.add_argument("--pretty", action="store_true", help="pretty-print JSON")
    args = parser.parse_args(argv)

    try:
        document = _load_json(args.input)
        layer_b = _load_json(args.layer_b) if args.layer_b else None
        result = aggregate(document, layer_b)
        rendered = json.dumps(
            result,
            ensure_ascii=False,
            allow_nan=False,
            indent=2 if args.pretty else None,
            sort_keys=True,
        )
        if args.output:
            args.output.write_text(rendered + "\n", encoding="utf-8")
        else:
            print(rendered)
        return 0
    except (OSError, ValueError, TypeError) as error:
        print(f"metrics harness: {error}", file=sys.stderr)
        return 1


if __name__ == "__main__":
    raise SystemExit(main())
