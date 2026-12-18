#!/usr/bin/env python3
"""Run a paired ABAB/ABBA GemLatch benchmark without fabricating measurements.

The script freezes 15 representative fixtures and orchestrates an external
runner. The runner receives GEMLATCH_BENCHMARK_REQUEST pointing to a temporary
JSON request containing the fixture and variant label, and must print one JSON
object with at least:

    {"duration_ms": 1234, "success": true}

Optional numeric fields are external_blocking_ms, human_active_ms,
quality_score, and rework_count. Missing observations are null, not zero.
For adjusted speedups, provide confirmed, non-overlapping external blocking
(including a measured zero). Raw speedups remain inclusive. The default one
block per fixture is ABAB; a second block is ABBA.
"""

from __future__ import annotations

import argparse
import datetime as dt
import json
import math
import os
from pathlib import Path
import subprocess
import sys
import tempfile
import time
from typing import Any


REQUEST_SCHEMA_VERSION = 1
SCHEMA_VERSION = 2

TASK_FIXTURE_REVISION = "45af23be79fd4cbd9945d37913dd574e068bb24d"
REVIEW_BASE_REVISION = "7ec75c798082b49abcfc8beefa1fe33463bb328b"

FIXTURES: tuple[dict[str, Any], ...] = (
    {
        "id": "nav_symbol_trace",
        "category": "code_navigation",
        "prompt": (
            "Trace authenticate_mcp from both MCP route registrations through authenticate_mcp_with_limit, "
            "including how the verified request role reaches dispatch. Give exact path:line evidence for "
            "implementation, both route registrations and the relevant integration tests."
        ),
        "acceptance": (
            "Cites src/main/auth.rs, src/main/server.rs and both authentication/isolation tests by exact "
            "location."
        ),
        "sample": {
            "kind": "source",
            "revision": TASK_FIXTURE_REVISION,
            "anchor": "authenticate_mcp",
            "paths": ["src/main/auth.rs", "src/main/server.rs", "src/main/tests.rs"],
        },
    },
    {
        "id": "nav_cross_file_chain",
        "category": "code_navigation",
        "prompt": (
            "Trace the HTTP error for a task submission with an empty or whitespace-only prompt. Identify "
            "TaskBus::validate_submission, the managed service's TaskBusError::InvalidInput mapping, and "
            "the final HTTP status and JSON shape. Return exact path:line evidence."
        ),
        "acceptance": (
            "Identifies submission validation, the service mapping and final bad-request JSON shape."
        ),
        "sample": {
            "kind": "source",
            "revision": TASK_FIXTURE_REVISION,
            "anchor": "validate_submission",
            "paths": ["src/task_bus.rs", "src/main/managed.rs", "src/main/server.rs"],
        },
    },
    {
        "id": "nav_config_consumer",
        "category": "code_navigation",
        "prompt": (
            "Trace TASK_INPUT_BYTES from its default to CLI prompt loading and MCP task-report validation. "
            "Identify both call sites and their error behavior, with exact path:line evidence."
        ),
        "acceptance": (
            "Cites the constant, both enforcement points and the related file-budget test; does not invent "
            "an environment override."
        ),
        "sample": {
            "kind": "source",
            "revision": TASK_FIXTURE_REVISION,
            "anchor": "TASK_INPUT_BYTES",
            "paths": ["src/budgets.rs", "src/main/cli.rs", "src/tools/exec_delegate.rs", "src/task_bus.rs"],
        },
    },
    {
        "id": "nav_test_mapping",
        "category": "code_navigation",
        "prompt": (
            "Map batch_wait from the MCP wrapper to the local wait route and checkpoint change log. Cite "
            "the direct tests for token expiry/resync and route behavior, and distinguish branches without "
            "direct test evidence."
        ),
        "acceptance": (
            "Cites the wrapper, route, change-log logic and test definitions. Each reported coverage gap "
            "points to a concrete branch."
        ),
        "sample": {
            "kind": "source",
            "revision": TASK_FIXTURE_REVISION,
            "anchor": "async fn wait(",
            "paths": [
                "src/tools/batch_tools.rs",
                "src/main/managed.rs",
                "src/runtime_state.rs",
                "src/tools/tests.rs",
            ],
        },
    },
    {
        "id": "nav_dependency_boundary",
        "category": "code_navigation",
        "prompt": (
            "Trace SandboxPath::resolve_existing_readable and resolve_for_write from file MCP tools into "
            "canonical filesystem-path handling. Cite checks for repository boundaries versus external "
            "read roots and list the tests covering both."
        ),
        "acceptance": (
            "Cites tool call sites, sandbox resolution, and tests; no claim that write access extends to "
            "read mounts."
        ),
        "sample": {
            "kind": "source",
            "revision": TASK_FIXTURE_REVISION,
            "anchor": "resolve_existing_readable",
            "paths": ["src/sandbox.rs", "src/tools/read.rs", "src/tools/patch.rs"],
        },
    },
    {
        "id": "review_security_boundary",
        "category": "parallel_review",
        "prompt": (
            "Defensively review the pinned diff in src/main/auth.rs and src/local_request.rs for "
            "authorization separation and accidental information disclosure. Report only actionable "
            "findings backed by exact locations, or explicitly report none."
        ),
        "acceptance": (
            "Each finding cites a changed location, impact and least-invasive remediation; no exploit "
            "development or live requests."
        ),
        "sample": {
            "kind": "diff",
            "revision": TASK_FIXTURE_REVISION,
            "anchor": "authenticate_mcp",
            "paths": ["src/main/auth.rs", "src/local_request.rs"],
            "comparison_base": REVIEW_BASE_REVISION,
        },
    },
    {
        "id": "review_concurrency",
        "category": "parallel_review",
        "prompt": (
            "Review the pinned diffs in src/runtime_state.rs and src/delegate/batch.rs for races in "
            "persisted state and notification ordering. Prioritize lost updates, stale leases and "
            "duplicate dispatch indications."
        ),
        "acceptance": (
            "Every finding explains a concrete interleaving and a minimal fix; no speculation without "
            "source evidence."
        ),
        "sample": {
            "kind": "diff",
            "revision": TASK_FIXTURE_REVISION,
            "anchor": "batch_state_token",
            "paths": ["src/runtime_state.rs", "src/delegate/batch.rs"],
            "comparison_base": REVIEW_BASE_REVISION,
        },
    },
    {
        "id": "review_error_handling",
        "category": "parallel_review",
        "prompt": (
            "Review the pinned changes in src/main/managed.rs and src/tools/batch_tools.rs for dropped "
            "failures, ambiguous retry outcomes and invalid recovery hints. Include the caller-visible "
            "failure mode."
        ),
        "acceptance": (
            "Reports only source-backed defects with observable effects and exact changed lines."
        ),
        "sample": {
            "kind": "diff",
            "revision": TASK_FIXTURE_REVISION,
            "anchor": "async fn wait(",
            "paths": ["src/main/managed.rs", "src/tools/batch_tools.rs"],
            "comparison_base": REVIEW_BASE_REVISION,
        },
    },
    {
        "id": "review_performance",
        "category": "parallel_review",
        "prompt": (
            "Review the pinned changes in src/tools/batch_tools.rs and src/runtime_state.rs for repeated "
            "history scans, redundant serialization and work done per pending item. Distinguish measured "
            "evidence from asymptotic reasoning."
        ),
        "acceptance": (
            "Every finding gives a measurable hypothesis or work bound and quotes exact locations; no "
            "invented timings."
        ),
        "sample": {
            "kind": "diff",
            "revision": TASK_FIXTURE_REVISION,
            "anchor": "async fn enrich(",
            "paths": ["src/tools/batch_tools.rs", "src/runtime_state.rs"],
            "comparison_base": REVIEW_BASE_REVISION,
        },
    },
    {
        "id": "review_compatibility",
        "category": "parallel_review",
        "prompt": (
            "Review the pinned changes to src/install_rule.rs, scripts/start.ps1 and src/tools/mod.rs for "
            "changed host discovery, legacy CLI behavior or response contracts. Name the precise consumer "
            "of each affected contract."
        ),
        "acceptance": (
            "Reports source-backed compatibility breaks or none, plus contracts and regression tests "
            "affected."
        ),
        "sample": {
            "kind": "diff",
            "revision": TASK_FIXTURE_REVISION,
            "anchor": "mcp",
            "paths": ["src/install_rule.rs", "scripts/start.ps1", "src/tools/mod.rs"],
            "comparison_base": REVIEW_BASE_REVISION,
        },
    },
    {
        "id": "rust_validation",
        "category": "isolated_rust_write",
        "prompt": (
            "In src/budgets.rs, make check_bytes return InvalidInput when its resource label is empty or "
            "whitespace-only. Preserve exact-limit and over-limit behavior and the existing diagnostic for "
            "valid labels. Add focused tests."
        ),
        "acceptance": (
            "An empty-label test fails on the pinned baseline, exact-limit passes, over-limit remains "
            "InvalidData; only src/budgets.rs changes."
        ),
        "sample": {
            "kind": "isolated_write",
            "revision": TASK_FIXTURE_REVISION,
            "anchor": "pub fn check_bytes",
            "paths": ["src/budgets.rs"],
            "allowed_write_paths": ["src/budgets.rs"],
            "test_argv": ["cargo", "test", "--offline", "--locked", "--lib", "budgets::tests"],
        },
    },
    {
        "id": "rust_edge_case",
        "category": "isolated_rust_write",
        "prompt": (
            "In src/budgets.rs, avoid overflow when read_file is given usize::MAX. A finite regular file "
            "should read normally; preserve the existing one-byte over-limit detection for finite budgets, "
            "with regression tests."
        ),
        "acceptance": (
            "A finite file under usize::MAX can be read, and a one-byte-over-limit read is rejected. Only "
            "src/budgets.rs changes."
        ),
        "sample": {
            "kind": "isolated_write",
            "revision": TASK_FIXTURE_REVISION,
            "anchor": "pub fn read_file",
            "paths": ["src/budgets.rs"],
            "allowed_write_paths": ["src/budgets.rs"],
            "test_argv": ["cargo", "test", "--offline", "--locked", "--lib", "budgets::tests"],
        },
    },
    {
        "id": "rust_test_extension",
        "category": "isolated_rust_write",
        "prompt": (
            "Extend existing truncate_utf8 tests in src/guard.rs to cover a zero-byte budget, a budget "
            "cutting a multibyte hint, and an exact-fit input. Do not change production code."
        ),
        "acceptance": (
            "Tests assert valid UTF-8 and exact expected strings and pass twice without sleeps or "
            "environment mutation."
        ),
        "sample": {
            "kind": "isolated_write",
            "revision": TASK_FIXTURE_REVISION,
            "anchor": "pub fn truncate_utf8",
            "paths": ["src/guard.rs"],
            "allowed_write_paths": ["src/guard.rs"],
            "test_argv": ["cargo", "test", "--offline", "--locked", "--lib", "guard::tests"],
        },
    },
    {
        "id": "rust_module_refactor",
        "category": "isolated_rust_write",
        "prompt": (
            "In src/read_output.rs, extract the duplicated complete-row rendering used to calculate the "
            "first-row minimum and to append rows in render. Preserve every emitted byte including UTF-8 "
            "characters and CRLF handling."
        ),
        "acceptance": (
            "Existing read-output tests stay green; add one test covering a non-ASCII complete row with "
            "CRLF input and assert emitted bytes."
        ),
        "sample": {
            "kind": "isolated_write",
            "revision": TASK_FIXTURE_REVISION,
            "anchor": "fn render(",
            "paths": ["src/read_output.rs"],
            "allowed_write_paths": ["src/read_output.rs"],
            "test_argv": ["cargo", "test", "--offline", "--locked", "--lib", "read_output::tests"],
        },
    },
    {
        "id": "rust_error_mapping",
        "category": "isolated_rust_write",
        "prompt": (
            "In src/budgets.rs, distinguish a JSON output limit rejection as io::ErrorKind::InvalidData, "
            "preserving its resource_limit text. Do not reclassify unrelated serde serialization errors. "
            "Add tests for both paths."
        ),
        "acceptance": (
            "Focused tests demonstrate typed output-limit error and separate non-limit serialization "
            "error. No API signature changes."
        ),
        "sample": {
            "kind": "isolated_write",
            "revision": TASK_FIXTURE_REVISION,
            "anchor": "pub fn encode_json",
            "paths": ["src/budgets.rs"],
            "allowed_write_paths": ["src/budgets.rs"],
            "test_argv": ["cargo", "test", "--offline", "--locked", "--lib", "budgets::tests"],
        },
    },
)


BLOCK_ORDERS = {
    "ABAB": ("base", "candidate", "base", "candidate"),
    "ABBA": ("base", "candidate", "candidate", "base"),
}


def order_for_block(block: int) -> list[str]:
    """Use the documented ABAB and ABBA blocks, alternating by zero-based index."""
    return list(BLOCK_ORDERS["ABAB" if block % 2 == 0 else "ABBA"])


def _number(value: Any, *, positive: bool = False) -> float | None:
    if isinstance(value, bool) or not isinstance(value, (float, int)):
        return None
    try:
        number = float(value)
    except OverflowError:
        return None
    if math.isfinite(number) and (number > 0 if positive else number >= 0):
        return number
    return None


OPTIONAL_METRICS = ("human_active_ms", "quality_score", "rework_count", "external_blocking_ms")


def normalize_runner_result(raw: Any) -> dict[str, Any]:
    if not isinstance(raw, dict):
        raise ValueError("runner result must be a JSON object")
    duration = _number(raw.get("duration_ms"), positive=True)
    if duration is None:
        raise ValueError("runner result requires positive duration_ms")
    success = raw.get("success")
    if not isinstance(success, bool):
        raise ValueError("runner result requires boolean success")
    observed = {key: _number(raw.get(key)) for key in OPTIONAL_METRICS}
    external = observed["external_blocking_ms"]
    adjusted = duration - external if external is not None else None
    adjusted_reason = None
    if adjusted is None:
        adjusted_reason = "external_blocking_unobserved"
    elif adjusted <= 0:
        adjusted = None
        adjusted_reason = "nonpositive_adjusted_duration"
    return {
        "duration_ms": duration,
        "duration_source": "runner",
        "adjusted_duration_ms": adjusted,
        "adjusted_unavailable_reason": adjusted_reason,
        "success": success,
        "error_category": None if success else "reported_failure",
        **observed,
    }


def median(values: list[float]) -> float | None:
    if not values:
        return None
    ordered = sorted(values)
    center = len(ordered) // 2
    if len(ordered) % 2:
        return ordered[center]
    left, right = ordered[center - 1], ordered[center]
    return left + (right - left) / 2


def nearest_rank(values: list[float], percentile: float) -> float | None:
    if not values:
        return None
    ordered = sorted(values)
    rank = max(1, math.ceil(percentile / 100.0 * len(ordered)))
    return ordered[min(rank, len(ordered)) - 1]


def paired_speedups(pair: dict[str, dict[str, Any]]) -> dict[str, float | None]:
    base = pair["base"]
    candidate = pair["candidate"]
    if not base.get("success") or not candidate.get("success"):
        return {"raw": None, "adjusted": None}

    def ratio(key: str) -> float | None:
        left = _number(base.get(key), positive=True)
        right = _number(candidate.get(key), positive=True)
        if left is None or right is None:
            return None
        return _number(left / right, positive=True)

    return {"raw": ratio("duration_ms"), "adjusted": ratio("adjusted_duration_ms")}


def _distribution(values: list[float]) -> dict[str, float | int | None]:
    return {
        "count": len(values),
        "sum": _number(sum(values)) if values else None,
        "median": median(values),
        "p90": nearest_rank(values, 90.0),
    }


def summarize_runs(runs: list[dict[str, Any]]) -> dict[str, Any]:
    def values(selected: list[dict[str, Any]], key: str) -> list[float]:
        return [value for run in selected if (value := _number(run.get(key))) is not None]

    def variant_summary(variant: str) -> dict[str, Any]:
        selected = [run for run in runs if run["variant"] == variant]
        successful = [run for run in selected if run["success"]]
        failed = [run for run in selected if not run["success"]]
        failures: dict[str, int] = {}
        for run in failed:
            reason = run.get("error_category") or "reported_failure"
            failures[reason] = failures.get(reason, 0) + 1
        observed = {key: values(selected, key) for key in OPTIONAL_METRICS}
        return {
            "runs": len(selected),
            "success_count": len(successful),
            "success_rate": len(successful) / len(selected) if selected else None,
            "failure_count": len(failed),
            "failure_reasons": failures,
            # Keep the original fields as the successful duration distributions.
            "duration_ms": _distribution(values(successful, "duration_ms")),
            "adjusted_duration_ms": _distribution(values(successful, "adjusted_duration_ms")),
            "all_attempt_duration_ms": _distribution(values(selected, "duration_ms")),
            "failed_attempt_duration_ms": _distribution(values(failed, "duration_ms")),
            "runner_elapsed_ms": _distribution(values(selected, "runner_elapsed_ms")),
            "human_active_ms_sum": _number(sum(observed["human_active_ms"])) if observed["human_active_ms"] else None,
            "human_active_ms_median": median(observed["human_active_ms"]),
            "external_blocking_ms_sum": (
                _number(sum(observed["external_blocking_ms"])) if observed["external_blocking_ms"] else None
            ),
            "quality_score_median": median(observed["quality_score"]),
            "rework_count_sum": _number(sum(observed["rework_count"])) if observed["rework_count"] else None,
            "optional_metric_coverage": {
                key: {
                    "observed_count": len(samples),
                    "missing_count": len(selected) - len(samples),
                    "missing_rate": (len(selected) - len(samples)) / len(selected) if selected else None,
                }
                for key, samples in observed.items()
            },
        }

    return {"base": variant_summary("base"), "candidate": variant_summary("candidate")}


def summarize_fixture(
    fixture_id: str,
    runs: list[dict[str, Any]],
) -> dict[str, Any]:
    ordered = sorted(
        runs,
        key=lambda run: (run["block"], run["position"]),
    )
    blocks: dict[int, dict[int, dict[str, Any]]] = {}
    for run in ordered:
        block = blocks.setdefault(run["block"], {})
        if run["position"] in block:
            raise ValueError("duplicate sample position within benchmark block")
        block[run["position"]] = run

    pair_rows = []
    raw_speedups: list[float] = []
    adjusted_speedups: list[float] = []
    for block_id, block in blocks.items():
        for start in (0, 2):
            first, second = block.get(start), block.get(start + 1)
            if first is None or second is None:
                continue
            pair = {first["variant"]: first, second["variant"]: second}
            if set(pair) != {"base", "candidate"}:
                continue
            speedups = paired_speedups(pair)
            if speedups["raw"] is not None:
                raw_speedups.append(speedups["raw"])
            if speedups["adjusted"] is not None:
                adjusted_speedups.append(speedups["adjusted"])
            pair_rows.append(
                {
                    "pair": len(pair_rows) + 1,
                    "block": block_id,
                    "positions": [start, start + 1],
                    "base_duration_ms": pair["base"].get("duration_ms"),
                    "candidate_duration_ms": pair["candidate"].get("duration_ms"),
                    "base_adjusted_duration_ms": pair["base"].get("adjusted_duration_ms"),
                    "candidate_adjusted_duration_ms": pair["candidate"].get("adjusted_duration_ms"),
                    "raw_speedup": speedups["raw"],
                    "adjusted_speedup": speedups["adjusted"],
                }
            )
    return {
        "fixture_id": fixture_id,
        "pair_count": len(pair_rows),
        "valid_raw_pairs": len(raw_speedups),
        "valid_adjusted_pairs": len(adjusted_speedups),
        "block_orders": [
            {"block": block_id, "variants": [run["variant"] for _, run in sorted(block.items())]}
            for block_id, block in blocks.items()
        ],
        "samples": ordered,
        "raw_pair_median_speedup": median(raw_speedups),
        "adjusted_pair_median_speedup": median(adjusted_speedups),
        "pairs": pair_rows,
        "runs": summarize_runs(runs),
    }


def analyze(fixture_runs: dict[str, list[dict[str, Any]]]) -> dict[str, Any]:
    fixtures = [
        summarize_fixture(fixture_id, runs)
        for fixture_id, runs in sorted(fixture_runs.items())
    ]
    raw_pairs = [
        pair["raw_speedup"]
        for fixture in fixtures
        for pair in fixture["pairs"]
        if pair["raw_speedup"] is not None
    ]
    adjusted_pairs = [
        pair["adjusted_speedup"]
        for fixture in fixtures
        for pair in fixture["pairs"]
        if pair["adjusted_speedup"] is not None
    ]
    raw_fixture_medians = [
        fixture["raw_pair_median_speedup"]
        for fixture in fixtures
        if fixture["raw_pair_median_speedup"] is not None
    ]
    adjusted_fixture_medians = [
        fixture["adjusted_pair_median_speedup"]
        for fixture in fixtures
        if fixture["adjusted_pair_median_speedup"] is not None
    ]
    return {
        "schema_version": SCHEMA_VERSION,
        "measurement_status": "measured",
        "pairing_rule": "adjacent positions (0,1) and (2,3) within each block",
        "configured_block_orders": BLOCK_ORDERS,
        "speedup_definition": "median(base_duration / candidate_duration)",
        "raw_includes_external_blocking": True,
        "adjusted_excludes_confirmed_external_blocking": True,
        "fixture_count": len(fixtures),
        "paired_speedup": {
            "raw_pair_median": median(raw_pairs),
            "adjusted_pair_median": median(adjusted_pairs),
            "raw_fixture_median": median(raw_fixture_medians),
            "adjusted_fixture_median": median(adjusted_fixture_medians),
            "valid_raw_pairs": len(raw_pairs),
            "valid_adjusted_pairs": len(adjusted_pairs),
        },
        "fixtures": fixtures,
    }


def run_one(
    runner: list[str],
    fixture: dict[str, Any],
    variant: str,
    block: int,
    position: int,
    timeout_sec: float,
) -> dict[str, Any]:
    request = {
        "schema_version": REQUEST_SCHEMA_VERSION,
        "fixture": fixture,
        "variant": variant,
        "block": block,
        "position": position,
    }
    identity = {"variant": variant, "block": block, "position": position}

    def failed(category: str, elapsed: float) -> dict[str, Any]:
        return {
            **identity,
            "duration_ms": elapsed,
            "duration_source": "observed_runner_elapsed",
            "runner_elapsed_ms": elapsed,
            "adjusted_duration_ms": None,
            "adjusted_unavailable_reason": "runner_failed",
            "success": False,
            "error_category": category,
            **dict.fromkeys(OPTIONAL_METRICS),
        }

    with tempfile.TemporaryDirectory(prefix="gemlatch-paired-request-") as directory:
        request_path = Path(directory) / "request.json"
        request_path.write_text(json.dumps(request), encoding="utf-8")
        environment = os.environ.copy()
        environment["GEMLATCH_BENCHMARK_REQUEST"] = str(request_path)
        environment["GEMLATCH_BENCHMARK_FIXTURE_ID"] = fixture["id"]
        environment["GEMLATCH_BENCHMARK_VARIANT"] = variant
        started = time.perf_counter()

        def elapsed_ms() -> float:
            return (time.perf_counter() - started) * 1000

        try:
            completed = subprocess.run(
                runner,
                check=False,
                text=True,
                encoding="utf-8",
                errors="replace",
                stdout=subprocess.PIPE,
                stderr=subprocess.PIPE,
                timeout=timeout_sec,
                env=environment,
            )
        except subprocess.TimeoutExpired:
            return failed("timeout", elapsed_ms())
        except OSError as error:
            return failed(type(error).__name__, elapsed_ms())
        elapsed = elapsed_ms()
    if completed.returncode != 0:
        return failed(f"exit_{completed.returncode}", elapsed)
    try:
        normalized = normalize_runner_result(json.loads(completed.stdout))
    except (ValueError, TypeError):
        return failed("invalid_runner_json", elapsed)
    return {**identity, "runner_elapsed_ms": elapsed, **normalized}


def validate_fixture_sources(repo: Path, fixtures: list[dict[str, Any]]) -> list[str]:
    """Check only tracked objects in the supplied local repo. Does not run tasks."""
    errors: list[str] = []

    def git(*args: str) -> subprocess.CompletedProcess[str]:
        return subprocess.run(
            ["git", "-C", str(repo), *args], check=False, capture_output=True,
            text=True, encoding="utf-8", errors="replace",
        )

    for fixture in fixtures:
        sample = fixture["sample"]
        revision = sample["revision"]
        anchor = sample["anchor"]
        found = False
        for path in sample["paths"]:
            blob = git("show", f"{revision}:{path}")
            if blob.returncode:
                errors.append(f"{fixture['id']}: missing tracked sample {path} at {revision}")
            else:
                found |= anchor in blob.stdout
        if not found:
            errors.append(f"{fixture['id']}: sample anchor not found: {anchor}")
        if sample["kind"] == "diff":
            review = git(
                "diff", "--quiet", "--no-ext-diff", "--no-textconv",
                sample["comparison_base"], revision, "--", *sample["paths"],
            )
            if review.returncode != 1:
                errors.append(f"{fixture['id']}: expected a nonempty pinned comparison diff")
    return errors


def main(argv: list[str] | None = None) -> int:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--runner", help="external executable that returns one JSON result")
    parser.add_argument(
        "--runner-arg",
        action="append",
        default=[],
        help="repeatable argument passed to the external runner",
    )
    parser.add_argument("--fixture", action="append", help="fixture id (repeatable)")
    parser.add_argument(
        "--blocks", type=int, default=1,
        help="four-run blocks per fixture, alternating ABAB/ABBA (default: 1, ABAB)",
    )
    parser.add_argument("--timeout-sec", type=float, default=1800.0)
    parser.add_argument("--output", type=Path)
    local_modes = parser.add_mutually_exclusive_group()
    local_modes.add_argument("--print-fixtures", action="store_true")
    local_modes.add_argument(
        "--check-fixtures", action="store_true",
        help="verify pinned source objects, anchors and nonempty review diffs without running tasks",
    )
    parser.add_argument("--repo", type=Path, default=Path.cwd(), help="local Git repository for --check-fixtures")
    parser.add_argument("--pretty", action="store_true")
    args = parser.parse_args(argv)

    fixture_by_id = {fixture["id"]: fixture for fixture in FIXTURES}
    if args.fixture:
        unknown = sorted(set(args.fixture) - set(fixture_by_id))
        if unknown:
            parser.error(f"unknown fixture id(s): {', '.join(unknown)}")
        selected = [fixture_by_id[fixture_id] for fixture_id in dict.fromkeys(args.fixture)]
    else:
        selected = list(FIXTURES)

    if args.check_fixtures:
        try:
            errors = validate_fixture_sources(args.repo, selected)
        except OSError as error:
            parser.exit(1, f"fixture preflight could not start Git: {error}\n")
        print(json.dumps({
            "schema_version": SCHEMA_VERSION,
            "measurement_status": "not_measured",
            "fixture_count": len(selected),
            "valid": not errors,
            "errors": errors,
        }, ensure_ascii=False, allow_nan=False, indent=2 if args.pretty else None))
        return int(bool(errors))
    if args.print_fixtures:
        rendered = json.dumps(
            {
                "schema_version": SCHEMA_VERSION,
                "measurement_status": "not_measured",
                "fixture_count": len(selected),
                "fixtures": selected,
            },
            ensure_ascii=False,
            allow_nan=False,
            indent=2 if args.pretty else None,
            sort_keys=True,
        )
        print(rendered)
        return 0
    if not args.runner:
        parser.error("--runner is required outside --print-fixtures and --check-fixtures")
    if args.blocks < 1:
        parser.error("--blocks must be at least 1")
    if _number(args.timeout_sec, positive=True) is None:
        parser.error("--timeout-sec must be finite and positive")

    runner = [args.runner, *args.runner_arg]
    fixture_runs: dict[str, list[dict[str, Any]]] = {}
    for fixture in selected:
        runs: list[dict[str, Any]] = []
        for block in range(args.blocks):
            for position, variant in enumerate(order_for_block(block)):
                runs.append(
                    run_one(
                        runner,
                        fixture,
                        variant,
                        block,
                        position,
                        args.timeout_sec,
                    )
                )
        fixture_runs[fixture["id"]] = runs

    result = analyze(fixture_runs)
    result["generated_at"] = dt.datetime.now(dt.timezone.utc).isoformat()
    result["variants"] = {"base": "base", "candidate": "candidate"}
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


if __name__ == "__main__":
    raise SystemExit(main())
