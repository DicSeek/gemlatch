[简体中文](README.zh-CN.md) | **English**

# GemLatch

[![CI](https://github.com/DicSeek/gemlatch/actions/workflows/ci.yml/badge.svg)](https://github.com/DicSeek/gemlatch/actions/workflows/ci.yml)
[![Releases](https://img.shields.io/github/v/release/DicSeek/gemlatch?sort=semver)](https://github.com/DicSeek/gemlatch/releases)
[![License: GPL v3](https://img.shields.io/badge/License-GPLv3-blue.svg)](LICENSE)

**Save 80%–90% of host-agent quota · `0` tokens while waiting · Up to `8` parallel Gemini Web workers.**

GemLatch is a single-binary Rust MCP gateway (`Streamable HTTP`) with zero browser plugins, sandboxed patches, and atomic rollback. Use it in two ways:
- **Direct in Gemini Web**: connect Gemini Web straight to a local project to read, search, patch, verify, and roll back code.
- **Host Agent Delegation (optional)**: let **Claude Code**, **Cursor**, **Codex**, or **Antigravity** offload heavy read/edit/verify loops to Gemini Web asynchronously via loopback Chrome CDP.

<p align="center">
  <img src="docs/images/quota-comparison.png" alt="Save 80%-90% main-agent quota on multi-file tasks with GemLatch" width="820">
</p>
<p align="center">
  <img src="docs/images/demo-2-subagent-split.gif" alt="GemLatch subagent delegation live demo" width="820">
</p>

## Requirements

- **Google Account**: personal Google account set to **English (United States)** with **Gemini Apps Activity / History** enabled and access to [gemini.google.com/devmode](https://gemini.google.com/devmode) (availability depends on Google account/region eligibility).
- **HTTPS Tunnel**: `ngrok` (recommended — free static domain) or `cloudflared` on `PATH` (or beside the binary on Windows).
- **Delegation Only (optional)**: Chrome (or Edge on Windows) launched with loopback `--remote-debugging-port=9222` and a dedicated `--user-data-dir=<dir>`.

## Quick Start (3 Steps)

For a headless CloakBrowser instance, see the [browser manager guide](examples/README.md#cloakbrowser-manager).

To watch the original Gemini tab and Windows notifications together, see the [notification watcher CLI](packaging/windows-notifications/README.md).

GemLatch keeps Gemini conversation history when it closes its own completed tabs.
With the ego driver, add `--new-chat --delete-chat-on-close` to a delegate command to delete only that task's conversation before closing its tab. The task must have a saved result, and the tab must still be bound to the original conversation.

1. **Download & start the gateway + HTTPS tunnel**
   Get a prebuilt archive from [GitHub Releases](https://github.com/DicSeek/gemlatch/releases) and extract it to a dedicated folder **outside** your project repo (Windows users can double-click `start.bat`):
   ```bash
   ./gemlatch --root /path/to/your/project --allowlist ./allowlist.toml --key-file ./secret.key
   # In a second terminal (recommended: ngrok static domain; or cloudflared):
   ngrok http 127.0.0.1:3006
   ```
   Combine your HTTPS domain with the auto-generated key in `./secret.key` (`.runtime/secret.key` on Windows scripts): `https://<domain>/mcp/<key>`. Treat the full URL as a password.

2. **Bind in Gemini Web Developer Mode**
   Open [gemini.google.com/devmode](https://gemini.google.com/devmode), add a Custom App with `https://<domain>/mcp/<key>`, choose `Streamable HTTP`, and save.

3. **Choose how to work**
   - **Direct in Gemini Web (local project)**: open a new chat and mention `@<AppName>` to inspect or edit your repo. If Gemini says the app is unmounted in an existing chat, start your follow-up with `@<AppName>` using the name you entered during setup. Writes trigger Gemini's native **Allow / Deny** card.
   - **Host Agent Delegation (optional)**: restart with `--enable-delegate` (Windows: `start-delegate.bat`), launch Chrome with `--remote-debugging-port=9222 --user-data-dir=<dir>` (Windows: `.\scripts\start-chrome.ps1`), refresh your Custom App tools in Developer Mode, run:
     ```bash
     gemlatch install-rule --agent claude --mention "YOUR_APP_NAME"
     ```
     (also supports `antigravity`, `cursor`, `codex`), then start a new chat in your host agent.

### First-Run Read-Only Check

Verify the gateway before making edits:
```bash
gemlatch doctor --port 3006 --skip-cdp
# Or with delegation enabled:
gemlatch doctor --port 3006 --cdp-port 9222
```
Then open a new Gemini Web chat and send:
```text
@<AppName> Use workspace_snapshot and batch_read to summarize this repository's top-level layout and README without editing any files.
```
A healthy setup returns real files from your repo with no write-approval popup.

## For AI Agents: Install, Configure & Update

Hand this prompt directly to an AI coding agent; it references the exact checklist below and [docs/setup.md](docs/setup.md):

```text
Follow the "For AI Agents: Install, Configure & Update" section of GemLatch's README.md (and docs/setup.md if needed) to install, configure, or safely update GemLatch on this machine.
Rules:
1. Detect OS/arch, check https://github.com/DicSeek/gemlatch/releases (do not assume an unreleased tag exists), download the matching archive + SHA256SUMS.txt, and verify SHA-256 before extracting.
2. Keep GemLatch in a dedicated directory outside the target repo with least-privilege defaults (allow_shell_exec = false, enable_delegate = false). Ask for explicit approval before enabling elevated flags, installing host rules, or overwriting custom allowlist.toml.
3. For updates: locate the existing install, wait for active tasks/calls/leases to finish (never kill running tasks), back up the binary and allowlist.toml, preserve runtime state/keys/tunnel/Chrome profile/chats, replace, verify --version and doctor, and roll back on failure.
4. Never print secrets or full /mcp/<key> URLs. Pause and ask me for any Google sign-in, CAPTCHA/2FA, Developer Mode binding, or Allow/Deny approval card.
```

### 1. Platforms, Archives & SHA-256 Verification

Check [GitHub Releases](https://github.com/DicSeek/gemlatch/releases) for published tags (build artifacts are also tracked in [GitHub Actions](https://github.com/DicSeek/gemlatch/actions)):

| Platform | Architecture | Release Archive | Included Entry |
|---|---|---|---|
| Windows | `x86_64` | `gemlatch-<tag>-windows-x86_64.zip` | `gemlatch.exe`, `start.bat`, `start-delegate.bat`, `scripts/*.ps1`, `allowlist.toml` |
| Linux | `x86_64` (musl static) | `gemlatch-<tag>-linux-x86_64.tar.gz` | `gemlatch`, `allowlist.toml` |
| macOS | `aarch64` (Apple Silicon) | `gemlatch-<tag>-macos-aarch64.tar.gz` | `gemlatch`, `allowlist.toml` |

Download the archive and `SHA256SUMS.txt`, then verify before extracting:
```bash
# Linux
sha256sum -c SHA256SUMS.txt --ignore-missing
# macOS (compare output against SHA256SUMS.txt)
shasum -a 256 "gemlatch-<tag>-macos-aarch64.tar.gz"
```
```powershell
# Windows (compare output against SHA256SUMS.txt)
Get-FileHash ".\gemlatch-<tag>-windows-x86_64.zip" -Algorithm SHA256
```

### 2. Clean Directory, Least-Privilege Config & Checks

- Extract into a dedicated directory (e.g., `<install-dir>`) **outside** the target repository. Startup fails closed if `--allowlist` is inside `--root`.
- Keep the shipped [allowlist.toml](allowlist.toml) defaults (`allow_shell_exec = false`, `enable_delegate = false`, read-only `cargo_check`/`git_readonly`, redaction enabled) unless the user approves opt-ins (`--enable-delegate`, `--enable-shell-exec`, `--enable-web-lead`, `--unrestricted-fs`).
- Start the loopback gateway (`127.0.0.1:3006`) and tunnel (`ngrok` or `cloudflared`). Do **not** print `secret.key`, `lead.key`, or full `/mcp/<key>` URLs in terminal logs or chat — tell the user which local file holds the URL so they can bind it in `gemini.google.com/devmode`.
- Verify installation:
  ```bash
  gemlatch --version
  gemlatch doctor --port 3006 --skip-cdp
  ```
  (Use `gemlatch doctor --port 3006 --cdp-port 9222` when delegation is enabled.)

### 3. Safe Update & Rollback

1. **Identify existing install**: locate the current `gemlatch` binary, active `allowlist.toml`, key path (`./secret.key` or `.runtime/secret.key`), and record `gemlatch --version`.
2. **Wait for idle**: verify no active tasks, tool calls, or leases remain before touching files:
   ```bash
   curl http://127.0.0.1:3006/health
   gemlatch task batch-status --summary --port 3006
   ```
   Check that `active_task_ids` and `active_leases` are empty and `in_flight_calls` is zero. Pause new dispatches and let current work finish.
3. **Back up**: copy the current `gemlatch` (`gemlatch.exe`) binary and active `allowlist.toml` to a backup folder.
4. **Preserve state**: keep `.runtime/` (`secret.key`, `lead.key`, `ngrok-domain.txt`, `last-workspace.txt`, batch checkpoints), standalone `secret.key`/`lead.key`, `.mcp-trash/`, tunnel config, Chrome `--user-data-dir`, and existing Gemini chats intact.
5. **Replace & verify**: verify `SHA256SUMS.txt` on the new archive, replace the binary (and shipped Windows scripts if unused/unmodified) once the gateway is idle/stopped cleanly, restart with the same flags, and run:
   ```bash
   gemlatch --version
   gemlatch doctor --port 3006 --skip-cdp
   ```
   If upgrading across tool-schema changes (e.g., `v0.7.x` -> `v0.8.x`), remind the user to refresh the Custom App once in Developer Mode.
6. **Roll back on failure**: if startup, `--version`, or `doctor` fails, restore the backed-up binary and `allowlist.toml`, restart, and re-run `gemlatch doctor`.

### 4. Human-Only Steps & Required Approvals

The user handles:
- Google account sign-in, 2FA, and CAPTCHA challenges.
- Enabling English (US) account language and binding/refreshing the Custom App in [gemini.google.com/devmode](https://gemini.google.com/devmode).
- Review the tool and scope on each write-confirmation card. For a managed task, use `gemlatch task status TASK_ID` to see the exact card. After the user explicitly approves, run `gemlatch task approval TASK_ID --allow-once CARD_ID`. Use `--deny CARD_ID` for a rejection. Continue waiting on the same task.

Agents must ask for explicit user approval before:
- Enabling `--enable-shell-exec`, `--enable-delegate`, `--enable-web-lead`, or `--unrestricted-fs`.
- Running `gemlatch install-rule` or overwriting a customized `allowlist.toml`.

## Deliver an isolated task as a Git commit

```bash
gemlatch delegate --isolate --commit-title "fix(ui): 修复列表滚动" --prompt "Fix list scrolling and run the targeted tests."
```

Use the reported `commit_sha` to inspect or test the delivered tree in a separate checkout. GemLatch keeps it reachable at `refs/gemlatch/deliveries/TASK_ID`. If the worker commits itself, use one commit based on the pinned base with the requested title. If the worker leaves the changes in the isolated checkout, GemLatch creates the commit after acceptance. A failed check or unexpected files leave the checkout available for inspection. The caller can cherry-pick the verified commit. Batch callers set `commit_title` on each isolated write task.

## Common Issues

| Symptom | Likely Cause & Fix |
|---|---|
| `</> Developer Mode` not visible | Set Google account language to **English (United States)**, enable Gemini Apps Activity, reload Gemini Web (eligibility still depends on Google). |
| Tool count mismatch or missing `task_id` | Refresh and re-save your Custom App in Developer Mode; check `gemlatch doctor --port 3006 --skip-cdp` (Windows: `.\scripts\verify-public.ps1 -FullSmoke`). |
| Gateway refuses to start (`allowlist` error) | Move `allowlist.toml` and `secret.key` outside `--root` into GemLatch's own directory. |
| Tunnel `HTTP 429` or `cloudflared` conflict | Switch to `ngrok` free static domain, check whether a cloudflared config is interfering, or try `-TunnelProtocol http2` on Windows. |
| CDP `9222` unreachable (Chrome 136+) | Launch Chrome with a dedicated `--user-data-dir=<dir>` (default profile ignores `--remote-debugging-port`), sign in once, and check `gemlatch task probe-cdp --cdp-port 9222`. |
| Delegation pauses for login / CAPTCHA / Allow-Deny | Complete sign-in or verification in the browser. For a managed tool approval, follow the one-time approval flow above. |

## Documentation

| Document | Contents |
|---|---|
| [docs/setup.md](docs/setup.md) | Full prerequisites, Windows scripts, ngrok/cloudflared, source builds, Codex MCP config, and troubleshooting |
| [docs/delegate-guide.md](docs/delegate-guide.md) | Chrome 136 CDP, Swarm Mode (`--concurrent` & DAG batches), Web Lead Mode, `--attach`, exit codes, and Allow/Deny FAQ |
| [docs/reference.md](docs/reference.md) | Architecture, complete tool & 3-role permission matrix, `allowlist.toml`, secret redaction, CAS, and recovery limits |
| [examples/README.md](examples/README.md) | Multi-language `allowlist` presets, host-agent rules, and dispatch script templates |
| [CHANGELOG.md](CHANGELOG.md) | Version history and upgrade notes ([Releases](https://github.com/DicSeek/gemlatch/releases) · [Actions](https://github.com/DicSeek/gemlatch/actions)) |

## Contributing

Issues and pull requests are welcome at [DicSeek/gemlatch](https://github.com/DicSeek/gemlatch). Before opening a PR, run `cargo fmt --all -- --check`, `cargo clippy --workspace --all-targets -- -D warnings`, and `cargo test --workspace`, and keep [LICENSE](LICENSE) and [NOTICE](NOTICE) intact.

## License & Copyright

Licensed under GNU GPLv3 (`GPL-3.0-only`) — see [LICENSE](LICENSE). Historical MIT copyright notices for contributions up through `v0.5.1` are preserved in [NOTICE](NOTICE).
