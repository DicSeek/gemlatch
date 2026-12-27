# GemLatch v0.8.2

## 简体中文

本补丁版在 `v0.8.1` 基础上新增网页端 DOM 异常统一脱敏落盘（与 OrchRuntime / OrchTrail 诊断监控体系打通），并包含 Worker MCP Schema 精简与 `Neon` `Connecting` 卡顿自愈修复。

- **网页端 DOM 异常统一落盘（`errors.jsonl` v1）**：新增 `src/error_log.rs`，将选择器缺失、CDP 页面探测失败、DOM JavaScript 执行异常及阻塞审批卡片统一按 `schema_version = 1` 脱敏（路径替换为 `<LOCAL_PATH>` / `<HOME>`，凭据与精确密钥替换为 `[REDACTED]`）追加落盘；受 OrchRuntime 调度时自动跟随 `ORCH_ERROR_LOG_PATH`，独立 Release 运行时写入 `<gemlatch_root>/.runtime/errors.jsonl`，并严格拒绝 UNC、`..`、符号链接与 Windows 重解析点。
- **Worker Schema 精简与 `Neon` `Connecting` 自愈（#55、#63）**：精简 Worker 角色暴露的 MCP Schema 体积，并在委派回合遇到 `Neon` 长时间卡在 `Connecting` 状态时自动执行恢复。

下载时按平台选择 Windows x86_64、Linux x86_64 或 macOS Apple Silicon 压缩包，解压前请使用 `SHA256SUMS.txt` 校验。

## English

This patch release adds unified, redacted local DOM error logging for OrchRuntime/OrchTrail peripheral diagnostics alongside worker MCP schema slimming and `Neon` `Connecting` turn auto-recovery.

- **Unified DOM error logging (`errors.jsonl` v1)**: Adds `src/error_log.rs` (`schema_version = 1`, `source = "gemlatch"`) across selector validation, CDP page probing, DOM JavaScript exception classification, and blocking approval detection. Honors `ORCH_ERROR_LOG_PATH` / `GEMLATCH_ERROR_LOG_PATH` when orchestrated or writes to `<gemlatch_root>/.runtime/errors.jsonl` in standalone release runs, enforcing symlink/reparse-point rejection and path/secret redaction.
- **Worker schema slimming & `Neon` `Connecting` recovery (#55, #63)**: Slims worker MCP tool schemas and automatically recovers wedged `Neon` `Connecting` turns during delegated sessions.

Choose the Windows x86_64, Linux x86_64 or macOS Apple Silicon archive, and verify it against `SHA256SUMS.txt` before extracting.

[Full changelog](https://github.com/DicSeek/gemlatch/blob/v0.8.2/CHANGELOG.md) · [Compare with v0.8.1](https://github.com/DicSeek/gemlatch/compare/v0.8.1...v0.8.2)
