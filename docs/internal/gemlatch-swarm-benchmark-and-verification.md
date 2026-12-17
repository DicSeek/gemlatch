# GemLatch 蜂群优化落地与验证记录

基线为 `main` 的 `68e6195`（`v0.7.0`）。本记录区分三类证据：

1. 本地自动化测试与 loopback/HTTP 协议测试；
2. 模拟 CDP（`mock-cdp`）的测量管线结果；
3. 尚未在本环境执行的真实 Gemini Web、Claude Code、Codex、Antigravity 在线验收。

## 已落地内容

| 方案项 | 实现 |
|---|---|
| 批次上下文 | `defaults.context_files` 提供默认值，单项 `context_files` 覆盖，显式空数组禁用默认值。派发前按有效任务工作区做遍历、规范路径和符号链接边界检查；领取任务时继续复用单任务的敏感文件检查、脱敏和字节预算。任务工作区会规范化为绝对路径，避免清单相对目录与 worker 工作区不一致。 |
| 结构化结果 | JSON 对象结果继续保留原文本 `content`，并在 MCP `CallToolResult.structuredContent` 提供同一对象；JSON 错误保留 `isError=true` 与结构化 `error`。任务领取/回报、shell 结果和批次工具都覆盖。 |
| 主 Agent 批次编排 | `--enable-delegate` 增加宿主机可用的 `batch_submit`、`batch_status`、`batch_wait`、`batch_cancel`。提交先持久化清单/checkpoint，再派生隐藏后台调度器并立即返回收据；等待通过网关批次变更通知长轮询状态 token；状态响应含计数、逐项状态/失败、产物路径、分阶段指标和有预算的已完成结果预览。管理提交/等待入口仍只绑定 loopback。 |
| 宿主隔离 | 以 Gemini Web `Origin` 请求的客户端在 `tools/list` 中看不到四个批次工具，调用时也会被拒绝；worker 只保留任务工具。MCP 提交不接受 `task_file`、任意本地附件或原始 shell 验收命令，验收只允许操作者配置的 `preset:<name>`，避免绕过 safe-by-default。 |
| 分阶段指标 | `TaskMetrics` 与批次检查点/报告记录队列等待、CDP 派发、生成、MCP 调用数与累计耗时、验收耗时和任务总耗时；批次报告另记汇总与墙钟时间。心跳对成功和失败调用都累计工具耗时，旧 checkpoint/报告通过 `serde(default)` 兼容。 |
| 可复现基准 | `scripts/swarm_benchmark.py` 固定临时 Git 仓库、4 项任务、验收命令和 1/2/4 路重复；必须显式声明 `real-gemini` 或 `mock-cdp`，并记录源码 revision、中位数、P95、成功率、人工介入和每成功任务调用数。仓库另有 ignored mock 基准，用固定驱动验证同一测量路径及上下文调用对照。 |
| `task_id` 指引 | worker 工具描述和缺失错误加入真实格式示例 `task_id="task_20261215_000001_aabbcc"`；仍要求每次显式传递，不引入隐式当前任务。宿主批次工具故意不带 `task_id`。 |

## 计时边界

- `queue_wait_ms`：从本次批调度器启动到该任务 worker 开始执行；等待依赖和互斥组的时间也计入。并行任务会重叠，因此各项之和可以大于批次墙钟时间。
- `cdp_dispatch_wait_ms`：从选标签页/租约开始，经过 UI dispatch lock、连接、发送准备和发送后错峰释放，到发送阶段结束。它不是纯锁等待；名称保留给现有调度阶段，但解读时需包含准备与错峰。
- `generation_ms`：从发送及错峰结束到任务监控返回，减去已记录的验收总时长。它仍包含模型回合内执行的 MCP 工具工作，不是纯模型 token 流时间。
- `mcp_tool_calls` / `mcp_tool_time_ms`：任务绑定的 MCP 调用总数与累计 guard 耗时，成功和失败都计入。`report_task_done` 的 guard 可包含同步验收，因此该阶段与 `generation_ms` 可能重叠，不能把所有阶段机械相加。
- `acceptance_ms`：所有 `AcceptanceAttempt.total_duration_ms` 之和。
- `total_ms`：单任务 `queue_wait_ms` 加执行阶段时间；批次的 `task_total_ms` 是逐项汇总，`wall_total_ms`/报告 `duration_ms` 才是批次墙钟时间。

## 模拟 CDP 结果

原始机器可读结果：`docs/internal/gemlatch-swarm-benchmark-mock.json`。

运行条件：

- provider：`mock-cdp`；
- 4 项固定写入任务，固定 `git grep` 验收；
- 1/2/4 路各运行 3 次；
- `GEMLATCH_SWARM_STAGGER_MS=200`（仅用于缩短 mock 管线运行，不是默认 2000 ms 的真实浏览器结果）；
- 源码 revision：`68e619546be9dff637c0fa27f9b729f61cbeb435`，运行记录标记 `dirty=true`（本次改动尚未提交）。

| 并发 | 墙钟中位数 (ms) | 墙钟 P95 (ms) | 成功率 | 人工介入 | MCP 调用/成功任务 |
|---:|---:|---:|---:|---:|---:|
| 1 | 18894 | 19025 | 100% | 0 | 3.0 |
| 2 | 17435 | 18341 | 100% | 0 | 3.0 |
| 4 | 15346 | 15740 | 100% | 0 | 3.0 |

3 次样本的最近秩 P95 等于最大值。模拟任务含真实 loopback 网关、工作树创建、MCP 路由和验收进程，但浏览器交互由 mock 代替；因此这里的墙钟数只证明测量与报告管线可复现，**不构成真实 Gemini Web 的并发收益证据**。

上下文对照在同一 mock 驱动、同一 4 项任务和 1 路下进行：

- 带 `context_files` 预览：3.0 次 MCP 调用/成功任务（领取、补丁、回报）；
- 无预览基线由固定驱动显式调用一次 `batch_read` 重建上下文：4.0 次 MCP 调用/成功任务；
- 每成功任务少 1 次调用。该差值由固定 mock 驱动定义，只验证“上下文进入领取结果并替代一次补读”的管线，不代表真实模型的最优搜索路径。

## 自动化验证

已运行：

- `cargo test --locked --lib --quiet`：214 项通过；
- `cargo test --locked --test delegate_bus --quiet`：10 项通过；
- `cargo test --locked --test swarm_e2e --test delegate_e2e --test delegate_bus --quiet --no-fail-fast`：`delegate_e2e` 32 项通过，`delegate_bus` 10 项通过，`swarm_e2e` 18 项通过、1 项 ignored mock 基准；
- 单独运行 ignored mock 基准：3 个并发档位 × 3 次 + 1 次无上下文对照通过，结果写入上述 JSON；
- `cargo fmt --all -- --check` 与 `git diff --check` 在交付前执行。

覆盖的新增场景包括：默认/覆盖/空上下文、路径越界与符号链接逃逸、领取时的脱敏预览、旧字段兼容、结构化成功/错误结果、提交后后台持久化运行、长轮询 token、状态结果摘要、取消与在途中止、Gemini Web 来源隐藏及拒绝，以及每任务 MCP 耗时累计。

## v0.7.1 验收补充（2026-12-17）

最新正式 [Release v0.7.1](https://github.com/DicSeek/gemlatch/releases/tag/v0.7.1) 已包含中英文更新说明、三个平台安装包及校验文件，源码基线为 106f1bb。

- Windows 正式发布包：下载 ZIP 的 SHA-256 与 SHA256SUMS.txt 及 GitHub 资产摘要一致，为 32039bd56c5b03aaddb6c6a411e75b31ec37b5108cbe4d9c9e02b3ff5a75d2da。解压后的程序及健康检查均报告 0.7.1。Linux/macOS 包未在本机执行。
- 使用该发布包启动隔离网关：本地发现 14 个工具，带 X-Forwarded-For 的请求只发现 10 个 worker 工具；get_pending_task 的 idempotentHint=true。
- 源码构建网关：转发请求直接调用批次工具被拒绝；batch_status 同时返回文本及 structuredContent。批次提交后后台运行，无 CDP 时记录 cdp_unavailable:12 并暂停；等待返回状态变更，取消后为 cancelled。这验证失败与取消路径，未证明真实 Gemini 任务成功。
- Codex CLI：通过临时 MCP 配置连接隔离网关，实际调用 workspace_snapshot 和 batch_status 并读取取消状态；工作区仅含合成文件。
- Claude Code：真实客户端完成 HTTP MCP 握手和工具调用，识别版本 0.7.1、协议 2025-11-25。现有模型中继返回 403/unrecognized_model，故模型端由本地脚本化 Anthropic SSE 响应驱动；只证明客户端与网关互通。
- Antigravity：已确认本机安装和 HTTP MCP 配置支持，尚未完成实际客户端连接与工具调用。

源码复验：格式、Clippy、完整 Rust 测试（379 通过、1 项忽略）、Python 基准单测（5 通过）、HTTP smoke、发布收据及 JS fixtures 均通过；被忽略的 mock 基准另行显式运行通过。Mock 结果不代表真实 Gemini 性能。

本轮结束时没有可连接的 Chrome CDP 或运行中的测试网关。真实 Gemini、Custom App 刷新后行为及 Antigravity 实际调用仍待在线验收，不能标记为全部通过。

## 原始真实环境验收清单

以下保留原始验收范围；部分宿主的已完成项目与限制以上述补充为准：

1. 在 Claude Code、Codex、Antigravity 中分别连接当前网关，确认工具发现、`structuredContent` 读取、错误处理和额外解析调用数为零或可解释。
2. 确认 Gemini Web Custom MCP App 刷新后只看到 worker 工具，且直接调用批次工具被拒绝。
3. 使用真实、已登录且界面稳定的 Gemini Web 执行：

   ```bash
   python scripts/swarm_benchmark.py \
     --gemlatch target/release/gemlatch \
     --provider real-gemini \
     --parallel 1 2 4 \
     --repetitions 3
   ```

   将结果与 mock 文件分开保存；只有该次运行能用于判断真实端到端成功率、限流/人工介入和相对串行表现。
4. 根据真实阶段数据再决定是否降低默认 2000 ms 派发错峰。调整前必须同时复验发送串线、标签页租约、429/限额恢复和 `send_state_unknown` 不重放。
