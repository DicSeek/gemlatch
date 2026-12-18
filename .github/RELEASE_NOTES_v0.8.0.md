# GemLatch v0.8.0

## 简体中文

本版新增可选的 Web Lead 模式，支持在网页端派发隔离任务、等待批次完成和检查结果。原有 Worker 继续使用独立的领单与交付流程。升级后请刷新 MCP 客户端的工具列表。

- 默认关闭 Web Lead。需要时同时开启 `--enable-delegate` 和 `--enable-web-lead`，分别配置 Lead 与 Worker 端点。
- `code_context` 支持按路径、行范围、符号和正则表达式取证。限定方法名保留所属类型，多文件符号按各自路径匹配。短名有歧义时，请补充类型名或行号。
- 文件片段预览超过 200 行会标记截断。使用显式行范围继续读取。升级前的游标失效时请从第一页重查。
- 批次工具支持幂等提交、增量等待和分页。累计合并检查失败的任务会退出直接候选列表。合并前请复核目标分支和变更内容。
- Windows 启动检查按工具名称核对能力。续聊前会重新核对目标对话，发送确认丢失时避免自动重发。
- 验证缓存默认关闭。开启后仅对符合条件的只读 `git status --short` 验证复用成功结果。Cargo 构建与测试仍会执行。

下载时按平台选择 Windows x86_64、Linux x86_64 或 macOS Apple Silicon 压缩包。解压前请使用 `SHA256SUMS.txt` 校验。

## English

Web Lead can dispatch isolated tasks, wait for batches and inspect results from the web. Workers keep their own claim and reporting workflow. Refresh your MCP client's tool list after upgrading.

- Web Lead is off by default. Enable both `--enable-delegate` and `--enable-web-lead` and configure separate Lead and Worker endpoints.
- `code_context` supports paths, ranges, symbols and regular expressions. Qualified methods retain their owner. File-specific symbols stay paired with their paths. Supply a qualified name or line range for ambiguous names.
- File previews report truncation at 200 lines. Continue with an explicit range. Restart stale cursor queries after upgrading.
- Batch tools support idempotent submission, incremental waits and pagination. Cumulative merge failures are excluded from direct candidates. Check the target branch and review changes before merging.
- Windows startup checks verify tool names. Conversation identity is checked before continuation. Lost send confirmations no longer lead to automatic resends.
- Verification caching is off by default. Only eligible read-only `git status --short` successes may be reused. Cargo builds and tests run each time.

Choose the Windows x86_64, Linux x86_64 or macOS Apple Silicon archive. Verify it against `SHA256SUMS.txt` before extracting.

[Full changelog](https://github.com/DicSeek/gemlatch/blob/v0.8.0/CHANGELOG.md) · [Compare with v0.7.2](https://github.com/DicSeek/gemlatch/compare/v0.7.2...v0.8.0)
