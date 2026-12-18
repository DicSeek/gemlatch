# GemLatch paired trial: frozen input and offline smoke

This protocol prepares the paired experiment in section 6.3 of the audit. The
offline checks below validate inputs and reporting. They do not measure Gemini,
product latency, quality, costs, or speedup.

## 1. Verify the task corpus

From the GemLatch repository root:

~~~powershell
python -B scripts/paired_benchmark.py --check-fixtures --pretty
python -B scripts/paired_benchmark.py --print-fixtures --pretty
~~~

`--check-fixtures` uses local Git objects only. A pass means every named source
and anchor was found and each review diff is nonempty. The 15 fixtures contain
five navigation tasks, five defensive review tasks, and five isolated Rust edits.
The fixture's `sample` gives its immutable task-repository revision and paths:

- **Navigation:** provide read-only access to the pinned source tree, with file
  and line citations evaluated against that revision.
- **Review:** use the bytes from
  `git diff --no-ext-diff --no-textconv <comparison_base> <revision> -- <paths>`.
  Give both variants the same diff and read-only pinned source tree.
- **Rust edit:** start each run from a new isolated copy of `revision`. Enforce
  `allowed_write_paths` and execute `test_argv` in that copy. Review the actual
  patch and test evidence; the filtered Cargo command by itself is not a rubric.

The task repository at `45af23be79fd4cbd9945d37913dd574e068bb24d` is a fixed
*input* to these tasks. It is not the dirty Neon **gateway A** used to run them.

## 2. Smoke-test locally, with no real Gemini runner

~~~powershell
python -B -m unittest discover -s scripts -p 'test_paired_benchmark.py'
python -B -m unittest discover -s scripts -p 'test_metrics_harness.py'
~~~

The paired CLI regression feeds a disposable deterministic Python runner
one fixture from each category. It verifies request schema v1, actual ABAB and
ABBA execution order, four valid pairs per fixture, and raw versus adjusted
reporting. Synthetic subprocess timings and fixture constants are not empirical
results. The harness regression keeps 1,100 ms batch wall time and 50 ms
merge preflight while still reporting five task calls with partial detail.

## 3. Run a real pilot only with a trusted, approved runner

1. Freeze the full Neon A source, including all relevant staged, unstaged,
   untracked and vetted generated build inputs. A clean checkout of HEAD is not
   a replacement for this baseline. Record its source-manifest and gateway
   binary hashes; omit credentials, browser data and runtime files. Freeze B
   from the same baseline with just one intended behavior change.
2. Pin the task-repository revision, model and model settings, application,
   runner version, host and gateway options, approval policy, timeout, concurrency
   and cache state. Reset task storage, worktree and conversation between samples.
   Report cold and warm experiments separately and record the observed block
   order. Do not let different variants share state or change unrelated settings.
3. Start with `nav_symbol_trace`, `review_concurrency` and
   `rust_test_extension`. Use `--fixture` for each selected ID,
   `--blocks 2` for ABAB then ABBA, and `--output` to save the report.
   An approved executable is required via `--runner`; this repository does not
   supply a real Gemini runner by default. With 15 fixtures, one ABAB block
   requires 60 executions and both blocks require 120.
4. The runner reads `GEMLATCH_BENCHMARK_REQUEST` and emits one JSON object with
   positive `duration_ms` and Boolean `success`. Define success using the
   fixture rubric and first-pass acceptance, not just process exit. Duration is
   end-to-end including approvals, retries and rework. Only report
   `external_blocking_ms` for confirmed non-overlapping delays (explicit
   measured zero is allowed). Leave uncollected quality, human active time
   and rework fields absent or null; do not make up zeros. Retain restricted
   per-run evidence separately rather than writing prompts, credentials or full
   responses into the summary.
5. Report phase A (gateway) and phase B (host) coverage distinctly. For gateway
   data, use `metrics_harness.py` to separate task samples from batch totals.
   Batch spans may overlap; use `wall_total_ms` for batch wall time and do not
   relabel observation or generation timers as pure model inference time.
   Report first-pass acceptance, evidence completeness, rework, operator time
   and blind quality before claiming a gain. Report both raw and valid adjusted
   paired medians, valid pair counts, failure reasons and all-attempt cost;
   retain the raw rows since a failed pair or unknown blocking is not a speedup.
   A measured improvement is a candidate only when quality and success do not
   regress. No sample size here is assumed sufficient for statistical significance.
