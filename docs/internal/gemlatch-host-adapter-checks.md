# GemLatch host adapter checks

## Config generation, not host installation

Hybrid mode emits a short resident rule and an on-demand `gemlatch-delegation`
skill. The full instructions explain tool discovery, cancel, progress and
fallback in Chinese and English. Codex project-scope preview:

~~~powershell
gemlatch install-rule --agent codex --scope project --project-dir <temporary-project> --mode hybrid --dry-run
~~~

For a new `mcp_servers.gemlatch` entry, the generated Codex adapter uses only
loopback and a bearer-token environment variable. Its exact default list is
`workspace_snapshot`, `code_context`, `batch_submit`, `batch_status` and
`batch_wait`. It does not grant `batch_cancel`, `batch_list`,
`batch_concurrency_advice`, shell, filesystem write tools, or worker-only tools.
`--output` renders to explicit destinations without creating a Codex MCP entry.
Never point a test install at a real profile.

An existing valid GemLatch table is user-owned and stays byte-identical on
reinstall, including transport, optional tools, an empty whitelist or the
absence of a whitelist. The last two are different: no explicit whitelist
does not prove the host will expose no tools. Check actual discovery. A dry run
prints only the newly generated GemLatch block, or notes that the existing
entry stays unchanged. It does not print unrelated settings or credentials.

## Optional tools, status and fallback

| Check | Expected behavior |
| --- | --- |
| Discovery | Inspect the active host's actual GemLatch tool inventory before dispatch. Missing tools or denied permissions are not equivalent to gateway failure. |
| Bounded wait | Use `batch_wait` with terminal wake. Pass `next_token` as `after_token`; use `batch_status` to resynchronize when `resync_required` is true. A healthy `continue_wait` keeps waiting on the same batch. |
| Progress | Expect notifications only if the host passes an MCP progress token. Otherwise rely on the bounded wait's next token and final response. Do not assume transport or UI displays progress merely because the gateway supports it. |
| Opt-in cancel | If the owner wants MCP cancellation, explicitly add only `batch_cancel` to the approved allowlist; don't expand other tools as a side effect. Cancellation needs the known batch ID and the user's direction. Do not abort in-flight tasks by default. |
| Local CLI | Only if separately available and authorized, `gemlatch task batch-status <batch-id> --summary` checks status and `gemlatch task batch-cancel <batch-id>` cancels on request. Neither is a bypass for a host permission denial. |
| Failure or unsure submission | If the gateway is unreachable, stop and report. If a submit response is lost, check known state or retry the same semantic request with its original idempotency key. Do not duplicate dispatch or silently switch to the host model. |

## Verification boundary

- `cargo test --offline --locked --lib install_rule::tests` exercises template
  rendering, choice preservation and dry-run isolation with temporary project
  directories. It does not need a real Codex, Claude Code, Cursor, Antigravity
  or Gemini session.
- A future authorized client check should use a disposable local project and
  credentials, not the normal profile. In each intended host, confirm skill
  discovery, visible MCP inventory, a harmless loopback-only batch using
  mocks, progress with and without notifications, status after a controlled
  cancel, and the stop/next action when the mock gateway is unavailable.
  Keep the generated profile separate from any user-installed configuration.
- A passing template test or mock gateway test is not proof of real host
  discovery, notification display, CLI launch or service behavior.
