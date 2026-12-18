# GemLatch code_context local paired probe

This is a deterministic Windows Debug loopback probe, not a Gemini A/B experiment or a release-performance claim. The compared executable behaviors differ only in the proposed `src/tools/read.rs` changes.

## Setup

- A: audited HEAD `45af23be79fd4cbd9945d37913dd574e068bb24d` plus the exact original 37 tracked edits and 8 untracked files. Those 45 SHA-256 preimages and Git status were verified in a detached local clone, with the active checkout/index unchanged.
- B: A plus the search-only candidate. Both used `cargo build --locked --offline --bin gemlatch --jobs 2` in the dev/debug profile.
- Toolchain: Windows-11-10.0.22631-SP0; rustc 1.100.0 (0ef1bc386 2026-11-09); cargo 1.100.0 (3acc79c0c 2026-11-05); git version 2.54.0.windows.1; Python 3.13.0.
- Executable SHA-256: A `83e0e75b6bbeceb8ccbedef566bb0144cebd5a2f4f3e0b070acb8d14c8f9064c`; B `70a707955f84edd71643269fc0914f7300321c31f00eb44959002a7366c77a42`.
- Both gateways listened only on loopback on separate ephemeral ports; no delegation, shell, Web Lead, browser, or external account was used. Separate identical synthetic Git workspaces prevented workspace-lock contention. The timed requests used `patterns=["needle"]`, `symbols=["wanted"]` and `include=["workspace","symbols","matches"]`. The explicit-file query anchored one file; the small-tree query searched its 25-file directory.
- One warm-up per version per cohort. Then six blocks alternating ABBA and BAAB. Wall time starts immediately before connecting and ends at receipt of the response body, excluding JSON decoding. Text bytes are the UTF-8 tool text; HTTP body bytes include the JSON-RPC envelope but not headers.

## Equivalent-output timing cohorts

| Cohort | A successful / attempted | B successful / attempted | A median (ms) | B median (ms) | Tool text bytes A / B | HTTP body bytes A / B |
|---|---:|---:|---:|---:|---:|---:|
| Explicit file | 12 / 12 | 12 / 12 | 255.631 | 106.814 | 879 / 879 | 1988 / 1988 |
| 25-file tree | 12 / 12 | 12 / 12 | 292.516 | 137.819 | 881 / 881 | 1992 / 1992 |

Each A/B response in a timed cohort had the same logical JSON and byte counts. No failed or timed-out measurements were omitted.

| Cohort | Block | Sequence | Success flags | Raw wall times in sequence (ms) |
|---|---:|---|---|---|
| Explicit file | 1 | ABBA | 1, 1, 1, 1 | 316.2692, 118.1963, 107.1268, 303.0783 |
| Explicit file | 2 | BAAB | 1, 1, 1, 1 | 103.2198, 259.0405, 251.7137, 109.3964 |
| Explicit file | 3 | ABBA | 1, 1, 1, 1 | 252.5344, 100.3280, 106.5004, 276.5515 |
| Explicit file | 4 | BAAB | 1, 1, 1, 1 | 101.5277, 233.0751, 257.5589, 122.7091 |
| Explicit file | 5 | ABBA | 1, 1, 1, 1 | 240.9790, 129.5098, 137.4914, 255.3849 |
| Explicit file | 6 | BAAB | 1, 1, 1, 1 | 96.6763, 255.7962, 255.4650, 101.5971 |
| 25-file tree | 1 | ABBA | 1, 1, 1, 1 | 324.4456, 125.1659, 141.9760, 340.5734 |
| 25-file tree | 2 | BAAB | 1, 1, 1, 1 | 140.3751, 291.3219, 305.6594, 125.7819 |
| 25-file tree | 3 | ABBA | 1, 1, 1, 1 | 281.8782, 135.2628, 145.5503, 276.7480 |
| 25-file tree | 4 | BAAB | 1, 1, 1, 1 | 142.2229, 286.4699, 265.6557, 142.8852 |
| 25-file tree | 5 | ABBA | 1, 1, 1, 1 | 303.9273, 106.0608, 147.3467, 293.7093 |
| 25-file tree | 6 | BAAB | 1, 1, 1, 1 | 111.7329, 276.3933, 307.1273, 131.4680 |

## Correctness-only cohorts (not timed comparisons)

- 65 matching lines: A returned 40 across 4 pages and indicated no terminal truncation; B returned all 65 across 5 pages, in order, without duplication.
- Explicit lines 2–2: A returned match lines 1, 2 and 3 with fragment 2–2; B returned only match line 2 and the same fragment.
- B rejected a previously issued cursor after a matching line was inserted and instructed restarting without a cursor.
- A B-only 260-file symbol query reported `scan_limit` and no continuation; narrowing to the final file found the target.

The corrected 40-versus-65 query returns more evidence, so it is excluded from timing comparisons. This probe does not establish real Gemini/model speed, release-profile performance, an individual cause for the combined code changes, or a general performance multiplier.
