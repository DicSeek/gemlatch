[简体中文](README.zh-CN.md) | **English**

# GemLatch

[![CI](https://github.com/DicSeek/gemlatch/actions/workflows/ci.yml/badge.svg)](https://github.com/DicSeek/gemlatch/actions/workflows/ci.yml)
[![Latest Release](https://img.shields.io/github/v/release/DicSeek/gemlatch?sort=semver)](https://github.com/DicSeek/gemlatch/releases/latest)
[![License: GPL v3](https://img.shields.io/badge/License-GPLv3-blue.svg)](LICENSE)

Use Gemini Web to read, edit and test a local project through MCP. Claude Code, Cursor, Codex and Antigravity can also delegate work to up to eight concurrent Gemini Web workers.

## What’s new in v0.8.0

- **Web Lead** lets you dispatch tasks from Gemini Web and review worker results. It is off by default. To opt in, enable both `--enable-delegate` and `--enable-web-lead` and configure separate Lead and Worker endpoints.
- **Precise code context** lets you request a method such as `src/service.rs#Client::run` or a range such as `src/service.rs:20-60`. File previews flag omitted lines so you know when to continue reading.
- **Batch coordination** supports idempotent submission, incremental waits and paginated results. Merge checks flag conflicts that appear only when multiple changes are combined.

Upgrading from v0.7.x? Refresh the tools in your MCP client. If a saved cursor expires, restart that query. [Downloads and release notes](https://github.com/DicSeek/gemlatch/releases/tag/v0.8.0) · [Tool reference](docs/reference.md) · [Changelog](CHANGELOG.md)

<p align="center">
  <img src="docs/images/demo-2-subagent-split.gif" alt="GemLatch subagent delegation demo" width="820">
</p>
<p align="center">
  <img src="docs/images/quota-comparison.png" alt="GemLatch quota comparison and dual-mode architecture" width="820">
</p>

## Prerequisites

GemLatch relies on Google's official Custom MCP Apps / Gemini Apps Developer Mode ([gemini.google.com/devmode](https://gemini.google.com/devmode)). **The main prerequisite is an English interface**: set your Google Account language to **English (United States)** and reload Gemini Web before looking for Developer Mode.

Also check the account setup:

1. **Use a personal Google account** (Google Workspace business/education accounts are not supported).
2. **Enable Gemini Apps Activity / History.**

Google also requires a **public HTTPS Streamable HTTP** endpoint (MCP `2025-03-26`–`2025-11-25`) — direct `localhost` URLs and legacy SSE are not accepted, so pair GemLatch with an HTTPS tunnel (`ngrok` recommended, or `cloudflared`). Optional `delegate` mode additionally requires Chrome launched with `--remote-debugging-port=9222` and a separate `--user-data-dir` (required since Chrome 136).

(Availability reference: US region and age 18+ may affect access. Check whether Developer Mode is actually available for your account; the language setting alone does not guarantee access.)

## Installation

Download the archive for your platform from [GitHub Releases](https://github.com/DicSeek/gemlatch/releases/latest), extract it, and run:

```bash
# Linux / macOS — auto-creates ./secret.key (0600) on first run; Windows users can double-click start.bat
./gemlatch --root /path/to/your/project --allowlist ./allowlist.toml --key-file ./secret.key
```

For Windows PowerShell scripts (`start.ps1` / `stop.ps1` / `rotate-key.ps1`), building from source (`Rust 1.96+`), and tunnel setup, see [docs/setup.md](docs/setup.md).

## Quick Start

1. **Expose the gateway over HTTPS**: start `gemlatch` (port `3006`) and run `ngrok http 127.0.0.1:3006` (or `cloudflared tunnel --url http://127.0.0.1:3006`), then combine your domain with the auto-generated 43-char key in `./secret.key` (or `.runtime/secret.key` when using Windows `start.bat` / `scripts/start.ps1`): `https://<your-domain>/mcp/<key>`.
2. **Open Developer Mode in Gemini Web**: switch your Google account language to English (US), open [gemini.google.com](https://gemini.google.com), and click `</> Developer Mode` in the sidebar under **Preferences**.
3. **Register the Custom MCP App**: paste your full `https://.../mcp/<key>` URL, select `Streamable HTTP`, and save — in the **Worker (Gemini Web)** view, confirm **9 tools** by default (`10` with `--enable-shell-exec`, `11` with `--enable-delegate`, and up to `13` with `--enable-shell-exec` and `--enable-read-image`). With `--enable-delegate`, a **Web Lead** endpoint (`/mcp/lead/<lead_key>`, opt-in via `--enable-web-lead`) exposes **16/17/18 tools** (orchestration + lead tools, worker claim tools hidden), and a verified loopback **LocalHost** (`http://127.0.0.1:3006/mcp/<key>`) sees all **18/19/20 tools** (worker + orchestration + lead).
4. **Run your first local Coding Agent task**: open a new Gemini Web chat, mention `@<Your App Name>` once (not needed on follow-up turns in the same chat), and ask Gemini to inspect your repo with `workspace_snapshot` or `code_outline`. Mutating tools trigger Gemini's native **Allow / Deny** card.
5. **Run your first subagent task (optional)**: start with `--enable-delegate`, launch Chrome with `--remote-debugging-port=9222 --user-data-dir=<dir>` (signed in to Gemini), and run `gemlatch delegate --task-file task.md --mention <AppName> --new-chat --format json`.
6. **Wire up your host agent for automatic delegation**: run `gemlatch install-rule --agent antigravity --mention <AppName>` (also supports `claude` / `cursor` / `codex`). Hybrid mode is the default: it writes a concise resident routing rule plus the full on-demand `gemlatch-delegation` skill. Codex installs also merge `[mcp_servers.gemlatch]` into `~/.codex/config.toml` (or `.codex/config.toml` for project scope) using `url = "http://127.0.0.1:3006/mcp"` and `bearer_token_env_var = "GEMLATCH_MCP_KEY"`. Then **start a new chat** in your host agent. Use `--mode always_on` for the legacy full rule or `--mode skill` for skill-only installs.

> [!IMPORTANT]
> - **You must mention `@<Your App Name>` to invoke MCP tools**: in Gemini Web, include `@<Your App Name>` (the exact Custom MCP App name you registered in Developer Mode) in the **first message of every new chat** to activate GemLatch tools; follow-up turns in the same chat do not need `@`. In `delegate` / `install-rule`, pass the same name without `@` via `--mention <AppName>`.
> - **Host-agent auto-delegation requires installing the rule + opening a new chat**: after running Step 6 (`gemlatch install-rule`), open a new conversation in Antigravity, Claude Code, or Cursor for automatic delegation to take effect.
> - **Minimal resident context:** default `--mode hybrid` keeps only when-to-use, shortest-path, and safety guidance always loaded, with the full dispatch/recovery manual in an on-demand `SKILL.md`. `--mode always_on` keeps the legacy full rule and `--mode skill` installs only the on-demand skill.

> **Troubleshooting**: For Mode 1 (Local Coding Agent), run `gemlatch doctor --skip-cdp` to check the local gateway (on Windows, run `.\scripts\verify-public.ps1 -FullSmoke` to verify the public HTTPS tunnel); for Mode 2 (`--enable-delegate`), run `gemlatch doctor` for an end-to-end check.

## Two Modes

### Local Coding Agent (Default Safe Mode)

Chat with Gemini Web about your local repo over official Streamable HTTP MCP with zero browser automation. The default mode exposes **9 sandboxed tools** under `--root`, including `code_context`, file creation with `safe_patch` (`create: true`), allowlisted commands with `scoped_exec`, and atomic snapshot restoration with `rollback_last`. Use `gemlatch workspace set <dir>` to switch projects without a restart. See [docs/reference.md](docs/reference.md).

- **Protocol-safe secret redaction** runs by default in v0.6.0 and is configured under `[redaction]` in `allowlist.toml`. Read tools refuse to open sensitive files such as `.env*`, `id_rsa*`, `*.pem`, and `*.key` by default. `safe_patch` rejects writes that introduce `[REDACTED` placeholders.
- **Write fences** in `safe_patch` enforce `allowed_write_globs` and `forbidden_paths`. For **optimistic concurrency**, pass the 16 hex digits from a `batch_read` `sha256:<16hex>` header as `expected_sha256` to reject stale edits before the batch writes.
- **External read-only roots** configured with `--read-root <alias=DIR>` now cover `workspace_snapshot`, `code_outline`, `code_search`, and `batch_read`. Clients that render MCP `ImageContent` can also use `--enable-read-image` to opt in to `read_image` for these roots.
- **Declaration ranges** in `code_outline` show 1-based `Lstart-Lend` lines for Rust and TS/TSX using pure Rust parsers with zero C dependencies. `git_diff` adds a budgeted **`[SYMBOL SUMMARY]`** that flags public API changes.
- **Deterministic preflight** with `workspace_snapshot(include_preflight=true)` checks Git state, project manifests and lockfiles, and CI workflow triggers without invoking a shell.

### Subagent Delegation (`--enable-delegate`)

This mode adds worker tools `get_pending_task` and `report_task_done`, host-only orchestration tools `batch_submit`, `batch_status`, `batch_wait`, and `batch_cancel`, plus loopback Chrome CDP delegation from Claude Code, Cursor, Codex, or Antigravity. JSON-object tool results retain their text block and also expose MCP `structuredContent`. `gemlatch delegate --attach <FILE>` sends local images, PDFs, or documents directly to Gemini Web. The signed-in browser handles credentials. A sign-in block, CAPTCHA, or visible Allow/Deny card immediately returns `needs_human` (exit code `4`). Run `gemlatch doctor` to check the gateway, delegation, Chrome CDP, and Gemini Web readiness. See [docs/delegate-guide.md](docs/delegate-guide.md).

- **Task-mode reasoning selection (`--task-reasoning auto|everyday|deep`)** chooses between `Everyday help` (`Hydrogen`) and `Deeper analysis` (`Neon`) automatically from task text or explicitly per task / batch item, verifying the active Task mode and model before inserting the prompt (fail-closed exit code `13` on mismatch).
- **Acceptance retries** run once per task and `acceptance_attempt` (default `1`). After a fix, send the returned `next_acceptance_attempt` as `acceptance_attempt`. Read-only `recon` and `review` tasks accept descriptive criteria only.
- **Worktree isolation** uses `--isolate` to create a clean `git worktree` outside the repository from `HEAD` or `--base-ref`. Use `--export-patch-only` to export a patch or `--share-cargo-target` to reuse the original Cargo build directory. When the task commits changes, the report includes `isolation_branch`, `commit_sha`, and a `git cherry-pick` command. Failed-task patches are saved under `.runtime/<port>/reports/`.
- **One-time Gemini tool approval**: a confirmed approval card on the original managed task reports `approval_waiting`. Use `gemlatch task status <task-id>` to see the tool, scope, choices and card ID. Only after the user selects a choice for that exact card, call `gemlatch task approval <task-id> --allow-once <card-id>` or `--deny <card-id>`. The original task stays within its existing deadline and worktree throughout.
- **ego page cleanup** closes eligible agent-created tabs immediately and keeps pending reviews across gateway restarts. The gateway checks the queue every 30 minutes (`GEMLATCH_EGO_REVIEW_INTERVAL_SEC`), skips the browser when the queue is empty, and preserves pages after 24 hours without verified delivery. Late verified replies are saved alongside the original report as `.late-reply.json`. The original task status and conversation history are preserved.
- **Detached execution** with `--detach` returns a task ID and worker PID. `gemlatch wait <task_id>` reads the report over loopback with `0` host tokens spent waiting. The gateway recovers orphaned leases after a crash.
- **Per-task write fences** from `--allow-write` and `--forbid-write` further constrain `safe_patch` alongside the gateway's write fences.
- **Global model cooldowns** persist across workspaces. A rate-limited dispatch returns `rate_limited` (exit code `15`) with `retry_after_sec`.
- **Hardened `@mention` v2 & Windows Edge fallback**: split prompt preparation/submission with `mention_chip` verification and `selectors.toml` overrides; `scripts/start-chrome.ps1` defaults to `https://gemini.google.com/app?hl=en` and falls back to Microsoft Edge (`gemlatch-edge-profile`) when Chrome is absent.

### Swarm Mode (`v0.7.0` — Up to 8 Concurrent Workers)

Scale a **single local GemLatch gateway and one `/mcp/<key>` endpoint** into a bounded multi-worker swarm without extra tunnels or cross-task interference (sequential `--max-parallel 1` remains default):

- **Incremental standalone concurrency (`gemlatch delegate --concurrent`)**: launch multiple independent background delegations from Antigravity / Claude Code / Cursor in parallel and **react immediately as soon as any single task finishes** while remaining workers keep running (concurrent writes require `--isolate`; incompatible with `--force`, `--continue`, and `--tab-url`).
- **Declarative DAG batch swarm (`gemlatch delegate-batch --max-parallel 1..=8`)**: Manifest v2 supports `depends_on` DAG scheduling, `exclusive_group` mutual exclusion, `access: "read_only" | "write"` separation, `allow_write` overlap preflight, and a pinned shared `base_head` SHA across isolated write worktrees.
- **Bounded batch context and stage metrics**: `defaults.context_files` and per-item `context_files` are resolved and boundary-checked in each task workspace. The default context budget is 24 KiB (`GEMLATCH_CONTEXT_FILES_BYTES` overrides it within the global response cap), supports `path:start-end` and `path#symbol` anchors, and adds opt-in `auto_context` for associated tests and key configuration. Reports/checkpoints record queue, CDP dispatch, generation, MCP count/time and bytes, worktree preparation, acceptance, verification-cache hits, rate-limit retries, merge-preflight time, and wall time.
- **Host-only MCP batch orchestration**: local host agents can submit an inline manifest with `idempotency_key`, wait with `batch_wait` (`wake_on="terminal"` by default or `"any_change"`), inspect bounded completed results, request read-only `batch_concurrency_advice`, and cancel without exposing these tools to Gemini Web origins. With MCP Progress support `batch_wait` sends 10-second heartbeats and permits 60–90 second waits; hosts without Progress automatically fall back to 14 seconds. Terminal results include compact handoffs, report/patch handles, and a `merge_readiness` conflict matrix.
- **Zero-bleed isolation across every layer**:
  - **Per-task MCP routing**: delegated worker tools require the exact `task_id`, including read-only calls in single-task mode. The ID binds tool calls, heartbeats, write fences and cancellation to that task's workspace. Host batch tools remain unscoped by worker ID.
  - **Enforced worktree write-root containment**: isolated workers cannot write outside their assigned worktree even when the gateway runs with `--unrestricted-fs`.
  - **Cross-process CDP tab leasing & UI dispatch lock (`cdp_lease`)**: automatically leases idle `/app` tabs or opens fresh tabs via `/json/new`; serializes only the brief foreground setup + stagger (`GEMLATCH_SWARM_STAGGER_MS`, default `2000ms`), then runs all tabs and MCP calls in true parallel with per-task sessions (`.mcp-trash/delegate-sessions/<task_id>.json`).
  - **Checkpoints, `--resume`, and non-replay protection**: durable checkpoints under `.runtime/<port>/batches/<batch_id>.json` (v2 manifests `>=64 KiB` spill to hash-verified `<sha256>.manifest`), `send_state_unknown` non-replay safety, and instant batch pause on rate limit (`15`), CAPTCHA, login, or Allow/Deny card (`4`).

```bash
# Incremental parallel tasks (each exits and wakes the host agent as soon as it finishes)
gemlatch delegate --task-file .gemlatch/recon-a.md --template recon --task-reasoning everyday --concurrent --format json
gemlatch delegate --task-file .gemlatch/review-b.md --template review --task-reasoning deep --concurrent --format json

# Declarative DAG batch swarm (up to 8 concurrent workers) with checkpoints & resume
gemlatch delegate-batch --batch-file .gemlatch/batch.json --max-parallel 4 --format json
gemlatch delegate-batch --resume <batch-id> --format json
gemlatch task batch-status --summary
gemlatch task batch-status <batch-id>
gemlatch task batch-cancel <batch-id> --abort-inflight
```

> [!IMPORTANT]
> - **Refresh Custom App once for Swarm Mode**: because worker tool schemas advertise optional `task_id`, existing Gemini Web Custom MCP App users must refresh and re-save their Custom App once in Developer Mode before using `--concurrent` or `--max-parallel > 1`.
> - **Reproducible efficiency evidence**: use `scripts/swarm_benchmark.py --provider real-gemini` for a fixed four-task 1/2/4-way run, or `scripts/paired_benchmark.py` for the 15 frozen paired fixtures with ABAB/ABBA interleaving and raw versus externally-unblocked speedups. `scripts/metrics_harness.py` merges only allowlisted numeric Layer A/B metrics and never exports prompts, source, paths, or credentials. Mock-CDP results validate the measurement pipeline only and are never reported as real Gemini speedup.
> - **Platform Concurrency & Risk Notice**: `1..=8` (default `1`) is GemLatch's local engineering cap (recommended `4–6` for read-only Hydrogen tasks, `2–4` for isolated writes, `2–3` for Neon). Google does not guarantee or permit any specific multi-tab concurrency number; platform limits vary dynamically, and any rate limit (`15`), CAPTCHA, login prompt, or Allow/Deny card (`4`) immediately pauses new batch dispatches for human handling.

### Web Lead Mode (`v0.8.0` — Dual-Lead Coexistence, Opt-in)

Let Gemini Web itself (e.g. `@MY-Lead` in your regular browser) act as an independent **Lead orchestrator** that reads/edits the repo and schedules Swarm batches alongside local hosts (Antigravity / Claude Code / Codex) with **zero config breakage**.

- **Safe-by-default**: disabled unless you explicitly pass `--enable-web-lead` (requires `--enable-delegate`). When disabled, `/mcp/lead/*` always returns HTTP `404` and behavior matches `v0.7.2`.
- **Three-role physical isolation (Dual Endpoint + Dual 256-bit Keys)**:
  - **`LocalHost`** (`http://127.0.0.1:3006/mcp/{secret_key}`): loopback + local-header verified. All tools including worker + orchestration + lead (**18/19/20 tools**). Zero config changes.
  - **`WebLead`** (`https://<tunnel>/mcp/lead/{lead_key}`, regular browser `@MY-Lead`): separate 256-bit `lead.key` (URL saved to `.runtime/current-lead-mcp-url.txt`). Read-only tools work without `task_id` during active swarms (or pass an active `task_id` for read-only worktree passthrough); write/exec tools run on the main repo when all active workers are isolated; includes `batch_submit`, `batch_status`, `batch_concurrency_advice`, `batch_wait` (`wake_on="terminal"` by default; 90s maximum with Progress heartbeats, 14s fallback), `batch_cancel`, `batch_list`, and `workspace_switch` (**16/17/18 tools**). Worker claim/report tools (`get_pending_task`, `report_task_done`) are hidden and hard-rejected.
  - **`Worker`** (`https://<tunnel>/mcp/{secret_key}`, `Chrome-GemLatch` CDP 9222 `@MY`): strictly restricted to read/write + `get_pending_task` / `report_task_done` (**11/12/13 tools**). All `batch_*` and `workspace_switch` tools are hidden and hard-rejected, and an anti-recursion guard rejects `depth >= 1` or active worker `task_id` on `batch_submit`.
- **Shared global concurrency & cross-project scheduling**: `--max-global-workers <1..=8>` (default `4`) bounds active workers across `LocalHost` batches, `WebLead` batches, and standalone `--concurrent` tasks. `batch_submit` supports optional top-level/per-item `workspace_root` (requires `--unrestricted-fs` or allowed root policy) and stamps `origin` (`local_host` | `web_lead`).

```powershell
# Windows: enable both delegate and Web Lead mode (writes .runtime/current-lead-mcp-url.txt)
.\scripts\start.ps1 -Workspace "D:\path\to\your\project" -EnableDelegate -EnableWebLead -MaxGlobalWorkers 4
# Or manual CLI:
gemlatch --root /path/to/your/project --enable-delegate --enable-web-lead --max-global-workers 4
```

See [docs/delegate-guide.md](docs/delegate-guide.md) for browser isolation setup (`@MY-Lead` vs `@MY`), `batch_list`, `workspace_switch`, and `gemlatch doctor` Web Lead diagnostics.

## Documentation

| Document | Description |
|---|---|
| [docs/setup.md](docs/setup.md) | Prebuilt archives, source builds, Windows scripts, ngrok/cloudflared, Gemini Web connection, testing, and troubleshooting |
| [docs/reference.md](docs/reference.md) | Dual-mode architecture, 9 default and 10 opt-in tools, `allowlist.toml` and `extra_read_roots`, secret redaction, write fences, compare-and-swap (CAS), symbol summaries, and preflight |
| [docs/delegate-guide.md](docs/delegate-guide.md) | Chrome 136 CDP setup, `--ui-mode` and `--web-model` gates, acceptance, cross-review, batch queues, `--isolate`, `--detach` and `wait`, exit codes including `15`, and `selectors.toml` |
| [docs/internal/cdp-findings.md](docs/internal/cdp-findings.md) | Internal developer reference: Chrome CDP contract and DOM selector baseline |
| [examples/README.md](examples/README.md) | Multi-language `allowlist` variants, host-agent rules, and dispatch script templates |
| [CHANGELOG.md](CHANGELOG.md) | Release history and version-by-version changes |

## Ecosystem

| Project | Role |
|---|---|
| GemLatch | Single-binary MCP gateway for local coding and multimodal Gemini Web delegation. |
| OrchRuntime | SQLite-backed DAG scheduling for concurrent Codex and GemLatch tasks. [DicSeek/orch-runtime](https://github.com/DicSeek/orch-runtime) |
| tracejit | Deterministic repository preflight, encrypted traces, and release compliance gates. [DicSeek/tracejit](https://github.com/DicSeek/tracejit) |
| mergetx | Rust declaration-level three-way merges, Cargo validation, and atomic Git ref updates. [DicSeek/mergetx](https://github.com/DicSeek/mergetx) |

## License

GNU GPLv3 (`GPL-3.0-only`) — see [LICENSE](LICENSE).


### v0.6.6 recovery and limits

Isolated tasks preserve verified private binary recovery patches before cleanup and deliver the complete scoped result as one commit. A retained worktree is reported explicitly; inspect `artifact_status`, `retained_worktree` and `preservation_error` before cleanup. `/health` and `gemlatch doctor` expose interrupted rollback and managed recovery diagnostics. A pending rollback blocks other writes; retry `rollback_last` with the recorded snapshot ID to compensate first, then explicitly retry the rollback.

Only one gateway may own a canonical workspace at a time, including across ports. Input, queue and persistence budgets fail with controlled errors while keeping valid stored state. See [recovery and resource limits](docs/reference.md#v066-recovery-and-resource-policy) and the [delegate guide](docs/delegate-guide.md) for deadlines, private artifact retention and recovery operations.
