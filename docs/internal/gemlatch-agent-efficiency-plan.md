# GemLatch Agent 工作效率提升方案

**版本基线**：v0.7.2，提交 7ec75c7（2026-12-17）  
**性质**：面向工程实施的研究与路线图  
**目标**：在安全和交付质量不下降的前提下，缩短主 Agent、GemLatch 与 Gemini Worker 完成可验收任务的总时间和人工活跃时间，争取让适合并行的工作流接近 10 倍，并以真实、可复现的实验判断能否达到。

## 执行摘要

GemLatch 已具备蜂群并发、DAG、断点恢复、任务隔离、批次上下文、结构化 MCP 结果、主 Agent 批次工具和阶段指标。早期验收建议曾将批次上下文、批次 MCP 编排、结构化结果列为未来缺口，这些已经在 v0.7.1/v0.7.2 落地。本方案从当前版本继续向前，不重复规划已有功能。

十倍不能靠把并发值设为 8，也不能靠减少本地 MCP handler 的几毫秒。总效率还取决于任务依赖关键路径、浏览器和模型等待、主 Agent 推理往返、人工处理、失败重试、合并与验收。GemLatch 可直接改善的高潜方向是组合工具、上下文精准装载、子任务接续、增量验证和证据回传。真实 Gemini Web 等待、Google 限流和人工审批需要管理和度量，不能算成网关本身的提速。

本方案的主线是把 Agent 做代码工作时的闭环从“找工具、试参数、反复读文件、手工轮询、重新验证”压缩为“给足够证据、一次提交工作、按状态变化接续、复用经过证明的结果”。

## 当前能力盘点

| 能力 | v0.7.2 已有内容 | 后续工作的起点 |
| --- | --- | --- |
| 蜂群与隔离 | Task Bus 最多 8 项活跃任务；Manifest v2 DAG、互斥组、读写权限；隔离 worktree、固定 base HEAD、task_id 强校验 | 提升 ready queue 与关键路径调度质量，不盲目加大并发 |
| 主 Agent 批次控制 | 宿主 MCP 有 batch_submit/status/wait/cancel，后台调度、状态 token 长轮询及本机来源限制 | 控制面已存在，重点降低轮次并优化增量结果消费 |
| 结构化响应 | JSON 对象通过 structuredContent 返回且保留兼容文本；任务和批次工具已覆盖 | 为关键稳定接口补 output schema 和 CI 响应校验 |
| 批次上下文 | defaults.context_files 和单任务覆盖已校验；worker 领取任务时复用脱敏、路径检查与预算 | 从“指定已知文件”发展到“按任务找到相关证据” |
| 代码读取 | workspace_snapshot、code_outline、code_search、batch_read、git_diff，支持预算、行号、哈希和预检 | 把常见只读序列合成一次有界查询，保留原子工具 |
| 验收与恢复 | safe_patch 快照和 verify；delegate acceptance gate 可重试；工作区变化使旧检查 stale | 测量重复验收后再决定验证缓存或增量检查 |
| 指标 | 有排队、CDP 派发、生成、MCP 调用次数/时间、验收和总时长 | 增加 Agent 轮次、返回字节、人工活跃时间、返工原因与验证复用率 |
| 宿主配置 | install-rule 支持 Antigravity、Claude、Cursor、按需 Skill；Codex 有本机 MCP 调用验证，尚无安装器目标 | 精简常驻规则，补 Codex 官方配置核验及正式安装支持 |

代码依据为 src/tools/mod.rs、src/tools/batch_tools.rs、src/tools/args.rs、src/delegate/batch.rs、src/tools/read.rs、src/metrics.rs 和 docs/internal/gemlatch-swarm-benchmark-and-verification.md。

## 主要机会

### 一次组合调用替代多轮只读调查

当前 Agent 通常需要自己安排 snapshot、outline、search、batch_read。每次 MCP 返回后都要开启模型推理并决定下一步。对代码导航而言，本地 handler 耗时不是主要成本，主要成本是推理往返和中间结果占用的上下文。

新增只读组合工具 **code_context**。入参指定问题、子路径、符号或文件、所需章节、字节预算及 continuation cursor。服务端按固定流程组合 Git 状态、符号目录、确定性文本匹配和有限文件片段。回执给出路径、行号、内容哈希、命中原因、截断状态与后续游标。模型可关闭任一部分。低置信度检索不得包装成事实，也不得默认塞入大批无关源码。

复用现有路径授权、敏感文件拒绝、脱敏、取消和响应预算。初版不引入向量数据库。目标是把代表性导航任务从 4–8 个自然语言工具往返降为 1–3 个，且路径/行号证据质量不降。read tools 保留，code_context 只负责更好地组合它们，不执行写入。

### 从指定文件预览发展到可审核的任务上下文

context_files 已解决调用者知道路径的情况，但只给出文件列表并不等于 worker 已获取任务所需知识。可增加 opt-in 自动上下文包，将相关符号、有限文件片段、测试入口、关联配置和 base HEAD 纳入任务投递。每段附路径、行号、哈希和选入原因。保留预算、脱敏、预览以及关闭自动检索的能力。

子任务完成时返回紧凑证据包：摘要、变更路径、符号差异、验收命令与结果、风险和未完成项、commit 或 patch 报告句柄。批次状态读取优先给增量与句柄，详细内容按需拿取，避免主 Agent 重新调查同一批改动。

### 精确、安全地减少重复验证

safe_patch verify 与服务器验收门已提供验证底座。先统计同一任务是否重复运行相同只读 preset。若重复成本明显，可对 preset 建立 workspace fingerprint，包含 Git base/diff、锁文件、preset 版本和工具链身份。只有完全一致才复用成功结果，并明确标注复用 receipt。任何写入、分支、锁文件、工具链或配置改变即失效。原始 shell 验收及有副作用的检查永不缓存。

先测量再实现。全量 cargo test 若本就只运行一次，缓存增加复杂度却没有收益。增量测试也不能宣称等价于完整 release 验收。

### 把并发安排给关键路径

现有 DAG 和状态变化等待可支持部分完成、部分接续。后续可在依赖已满足的 ready queue 中实验 duration-aware 排序，让预计关键路径较长的任务先启动。耗时样本不足时按 manifest 顺序，保证确定性。完成一项即让主 Agent 判断能否推进下游，而不是等待整批结束。

GEMLATCH_SWARM_STAGGER_MS 默认 2000ms，关系到 Chrome 前台派发稳定。先用真实计时计算派发占总耗时的比例，再决定是否调整。模拟基准不能单独证明降低错峰安全或有效。

### 批次提交需要调用方幂等键

当前 batch_submit 入参没有调用方幂等键。MCP 请求如果服务端已经落盘、客户端却在收到回执前超时，主 Agent 重试时可能重新创建一批工作，增加 Gemini 消耗和人工判断。为 batch_submit 增加 idempotency_key，并在运行目录持久化 key、规范化请求摘要与 batch_id。相同 key 和相同摘要返回原批次收据；相同 key 对应不同摘要直接拒绝；映射按保留策略过期。调度器仍以 checkpoint 作为唯一事实来源，不能用内存映射代替落盘。

幂等键只负责提交去重，不改变 send_state_unknown 的防重发规则。测试覆盖客户端超时重试、网关崩溃恢复、同 key 不同 manifest、不同 key 相同 manifest，以及旧客户端省略字段的兼容路径。

### 工具和规则按需提供

GemLatch 已支持按需 Skill。常驻规则保留何时使用、最短调用方式和安全边界。派单清单、拆解模板、限流恢复、失败恢复和报告说明放进 Skill。宿主侧将只读仓库分析、宿主批次编排和 Gemini worker 工具讲清楚，避免 Agent 把主机控制工具交给 Gemini Web worker。

Antigravity 官方文档写明 lazy tool loading 为默认，Eager 将完整工具定义放进模型声明，适合高频且节省发现步骤的工具。Claude Code 当前文档有 tool search、长调用后台化和 MCP Tasks，但支持受客户端版本、会话及协议能力约束。Codex 官方网页在本次环境返回 403，因此用本机 Codex CLI 0.178.0-alpha.5 核对可观察功能。该 CLI 的 codex mcp add 支持 Streamable HTTP URL、bearer token 环境变量和 OAuth 参数；features list 将 mcp_connection_sharing、mcp_lazy_stdio_startup、multi_agent_v2 与 code_mode_host 列为 stable，将 code_mode_tool_search 列为 under development。GemLatch 可优先适配稳定的 MCP URL、连接复用和显式工具筛选，把 code mode/tool search 作为可选实验能力，不依赖其稳定可用。

GemLatch 工具规模尚不大，是否需要延迟加载必须用任务对照测量 upfront schema token、发现轮次、工具误选率和成功率。Antigravity 可先测试常用 snapshot/code_context/batch_read eager、低频工具 lazy。其他宿主采用自身支持的筛选配置。

### 稳定结构化结果与事件接续

现有 structuredContent 已减少文本 JSON 解析。为稳定的批次回执与新 code_context 工具增加 outputSchema，并在 CI 验证实际响应即可，逐步迁移旧工具以避免声明与历史结果形状不符。

batch_wait 已基于状态 token 长轮询，最长 14 秒。MCP Tasks 可作为宿主支持时的扩展，但现有 batch ID + wait 必须保留。MCP 2025-11-25 规范将 Tasks 列为 experimental，并要求能力协商及请求方查询。Progress 适合仍在处理中的单次工具调用；后台批次已返回后则需 batch ID 接续，或者可选 Tasks 适配。

## 首批接口契约草案

组合读取工具先采用小而稳定的输入。下列字段是概念契约，最终命名应遵循仓库现有参数风格：

~~~json
{
  "query": "认证 API 的调用入口和相关测试",
  "subpath": "src",
  "include": ["workspace", "symbols", "matches", "fragments"],
  "paths": ["src/auth.rs", "tests/auth.rs"],
  "max_bytes": 24000,
  "cursor": null
}
~~~

回执必须让模型知道哪些内容是证据以及哪些内容没有返回：

~~~json
{
  "schema_version": 1,
  "workspace": {"base_head": "sha256-or-git-sha", "dirty": true},
  "sections": [
    {"kind": "symbol", "path": "src/auth.rs", "start_line": 18, "end_line": 72, "name": "authenticate"},
    {"kind": "match", "path": "tests/auth.rs", "line": 41, "text": "..."},
    {"kind": "fragment", "path": "src/auth.rs", "start_line": 18, "end_line": 46, "sha256_prefix": "...", "text": "..."}
  ],
  "omitted": [{"path": "src/session.rs", "reason": "budget"}],
  "truncated": true,
  "next_cursor": "..."
}
~~~

batch_wait 的增量回执沿用现有状态 token，增加 changed_items 和 next_token，使主 Agent 只处理自上次读取以来的变化。批次最终回执包含 summary、metrics、results、results_omitted、report_path，以及每个结果的 verification、changed_files、blockers、risk_points。详细报告和补丁保持句柄化读取，不把完整日志塞入每次状态调用。

验证 receipt 至少包含 workspace_fingerprint、preset、preset_version、toolchain_fingerprint、passed、duration_ms 和 created_at。只有完整指纹相等时才能返回 cached；回执必须显示 cache_hit 与原始运行时间，避免主 Agent 把缓存响应误认为刚刚执行。

## 从其他 Agent 借鉴什么

| 来源 | 已验证的设计方向 | GemLatch 应用 |
| --- | --- | --- |
| Claude Code | MCP tool search、远程长调用后台化、MCP Tasks、子代理独立上下文与摘要 | 以 batch ID/wait 为兼容路径；受支持时接 Tasks；避免长报告进入主上下文 |
| Codex | 独立子代理并行，主 Agent 负责合并与验证；MCP 配置支持工具筛选 | Manifest 声明依赖、独立性和验收；最小化 worker 工具；补正式 Codex 安装配置 |
| Antigravity | 默认 lazy loading，可选择 eager 工具、动态工具更新和权限控制 | 按宿主实验决定高频工具是否 eager；实测刷新和权限行为 |
| MCP 标准 | 输入 schema、structuredContent、outputSchema、progress、cancellation、Tasks capability | 优先稳定 schema 和取消；Tasks 作为可选扩展 |
| Anthropic 工具工程 | 真实任务、低噪声结果、token 效率、held-out 工具评测 | 构建非玩具评测集，比较逐项调用与 code_context 的质量、时间和成本 |

Anthropic 公布的 Programmatic Tool Calling 收益来自其 API、模型和评测任务，不代表 GemLatch 能达到相同百分比。可借鉴“由确定性服务端组合查询，只把最终证据交给模型”，但必须本项目独立测量。

## 目标架构

~~~mermaid
flowchart LR
  A[Claude Code / Codex / Antigravity] --> D[短常驻规则与按需 Skill]
  A --> E[只读 code_context]
  A -->|batch_submit / wait / cancel| B[GemLatch MCP]
  B --> C[Task Bus 与 DAG Scheduler]
  C --> F[隔离 Gemini Web Workers]
  F --> G[验收与证据收集]
  G --> C
  C -->|状态变更与报告句柄| B
  B -->|结构化摘要| A
  H[固定评测集与 trace] --> C
~~~

## 实施阶段与验收门

| 阶段 | 交付 | 验收门槛 | 量级估算 |
| --- | --- | --- | --- |
| 0 指标 | trace 补模型往返、响应字节、人工分钟、返工、重复验收、成本、外部阻塞 | 能重建 wall time，历史报告兼容，无原始源码/凭证采集 | 3–5 人日 |
| 1 code_context | 有界组合查询、来源路径/行号/hash、可选章节、预算与游标 | 代表任务调用往返 p50 降至少 30%，证据质量不降 | 5–8 人日 |
| 2 结果接续 | 增量状态和紧凑 handoff，详情通过句柄分页 | 主 Agent 重复调查下降 30%，遗漏可用 cursor 补取 | 3–5 人日 |
| 3 验收复用 | 只读 preset fingerprint/cache receipt | stale 命中为 0，实际节省超过指纹成本，shell 不缓存 | 4–8 人日 |
| 4 关键路径 | DAG ready queue duration-aware 排序与确定性兜底 | 长短混合批次 wall p50 改善，成功率、限流、恢复不恶化 | 4–7 人日 |
| 5 宿主兼容 | 关键 outputSchema、可选 Tasks、Codex 安装、三宿主矩阵 | 发现、结果、刷新、取消、权限实测通过；旧客户端可回退 | 5–10 人日 |
| 6 并发建议 | 先展示并发建议与理由，后提供可关闭的自动档 | 真实账号下质量非劣、限流不升、wall p50 改善，每档至少 20 批跨时段样本 | 5–9 人日 |

工期只表示工程量级，真实账号、不同宿主和人工确认的排队时间需另计。

### 阶段 0：统一计量口径

现有 TaskMetrics 记录 queue、CDP dispatch、generation、MCP 次数与耗时、acceptance 和 total。generation 中包含模型回合的工具工作，report_task_done guard 也可能与 acceptance 重叠，所以各阶段不能简单相加。本阶段要定义 span 父子关系，并以可重建的 wall-clock 为真值。添加自然语言模型轮次、MCP 请求/响应字节、上下文实际使用率、人工活跃分钟、返工分类、验收复用、限流与审批等待。默认仅本机脱敏汇总，导出须显式 opt-in。

### 阶段 1：只读 code_context

输入可选工作区状态、符号摘要、query hits 和指定文件片段。服务端只读、有界、确定性执行，并保留各部分来源。输出包含 workspace/base HEAD、路径、行号、哈希、来源类型和截断状态。超预算用稳定 cursor 接续。写入继续由模型审阅后调用 safe_patch，组合读取工具不能写仓库。

只有固定任务集证明调用轮次减少、证据命中率提高、输出无过量后，才将其写入宿主默认 Skill 或规则。第一阶段门是往返 p50 至少下降 30%，首次正确定位提升，独立评审质量不降。

### 阶段 2–4：结果接续、复用验证和关键路径

批次结果加自上次状态 token 以来的 delta，提供变更项与报告句柄。先统计同一工作区的重复 preset，再依据严格 fingerprint 添加缓存。对 DAG 排序先用确定性 tie-break，样本不足时保持 manifest 顺序。用长短任务混合、有依赖与部分失败的固定场景评测。保持断点恢复、send_state_unknown 防重放和 worktree 围栏。

### 阶段 5–6：按宿主增强与自适应并发

Claude、Codex、Antigravity 分别以实际版本测试工具发现、结构化响应、取消、刷新和权限。未测通的客户端功能只列作探索项。并发建议先仅返回可并行任务、建议数和理由，由调用方选值。积累足够 real-gemini 数据后再启用 opt-in 自动选择。8 是容量上限，不代表最佳并发。Google 限流或 CDP 派发竞争加剧时应退让。

## 十倍目标与评测方法

定义任务时间：

**T = T_human + T_agent_reasoning + T_tool_roundtrips + T_gemini + T_queue + T_verify + T_rework**

GemLatch 主要影响工具往返、上下文准备和返工，不能消除 Gemini 生成、平台冷却或人工审批。独立任务并行时的下限由最长关键路径、派发及整合决定。

| 目标 | 适用范围 | 解释 |
| --- | --- | --- |
| 子流程 10x | 代码导航等调用密集工作 | 单独报告模型轮次/检索等待，力争 4–8 次只读往返降为 1–2 次；不宣称项目整体快十倍 |
| 潜在吞吐 5–8x | 6–8 个独立、少依赖且验收明确的任务 | 真实 Gemini 多批次、质量非劣且限流不升后才能报告 |
| 组合工作流 2–4x | 并行子任务加串行整合/验收 | 按端到端 wall p50 和人工时间相对串行基线报告 |
| 普通混合工作目标 | 常见编码请求 | 首轮达到 p50 快 2 倍、人工活跃时间降 30%、工具往返少一半，再依据生产样本逐步挑战 5x 与 10x |

只有质量非劣、样本充足、任务口径固定时才报告倍数。speedup = 基线 wall-clock 中位数 / 候选版 wall-clock 中位数。报告 p50/p90/p95、人工分钟、成功率、成本、返工、限流。整体倍率按预先定义的真实工作流权重计算。探索期至少 30 项，结论性评估使用 50 项以上 held-out 样本；样本不足标为探索性结果。

### 仓库已有基准

docs/internal/gemlatch-swarm-benchmark-mock.json 中四项固定写入任务各档运行 3 次：1 路 p50 17.959 秒、2 路 11.286 秒、4 路 10.442 秒。mock CDP 下 4 路比 1 路约快 1.72 倍，成功率均为 100%，每档只有三次且派发错峰 200ms。P95 是最近秩样本最大值。它证明本地测量和调度管线工作，不能代表真实 Gemini，不是十倍证据。

基准记录源自 v0.7.0 期间提交且标注 dirty。该文件是仓库内可复核的 mock 数据，优先于早期聊天摘要中的其他模拟数值。后续运行需绑定源 revision、provider 和完整配置。

.mcp-trash/reports 中的旧报告混合不同任务、测试和诊断来源，不能直接作为正式优化前基线。gemlatch-swarm-benchmark-and-verification.md 记载了 v0.7.1 时的 Codex 调用验证、Claude MCP 握手及 Antigravity 尚未实际调用状态，不能直接代表 v0.7.2 宿主验证。

正式评测冻结三类任务：代码导航；并行安全/测试/性能审查；隔离写任务。基线和候选版用相同输入、Git commit、模型、机器、MCP 宿主、验收和超时策略。分别报告模型与平台等待、人类审批、worker 时间，展示包含和扣除已确认外部阻塞的口径。保存结构化 trace、盲评和失败类别。

## KPI 与风险控制

KPI：Agent 往返数、首次有效修改前调用数、context 证据命中率与未使用字节、首次通过率、验收通过率、返工轮次、独立评审、端到端 p50/p90、人工活跃分钟、Gemini 等待/限流、验证缓存命中和每成功交付成本。

| 风险 | 控制 |
| --- | --- |
| 组合读取过量 | 用户可选章节、硬字节预算、证据来源和 cursor，复用 sandbox/redaction |
| 旧客户端不接受新结果 | 保留文本块，新 schema 逐工具启用，旧客户端回归 |
| 验收缓存错误命中 | 仅确定性只读 preset，fingerprint 严格，任何变化失效，shell 永不缓存 |
| 并发加剧限流 | 默认保守，建议值可见，冷却退让，实测通过后再提升 |
| 新规则导致工具误用 | 细节保留在 Skill，held-out 任务测发现和恢复 |
| 指标泄露项目内容 | 本机脱敏汇总，不收 prompt/源码/凭证，显式授权才导出 |

宿主批次工具继续只对已验证本地请求开放；worker 写入继续由 task_id 和隔离 worktree 约束。速度提升不能抵销安全或验收失败。

## 未来 30 天优先顺序

1. 补齐 Agent 往返、人工活跃时间、返工和重复验证的 trace，找出真实耗时占比。
2. 做只读 code_context MVP，用导航和审查任务证实工具往返下降且证据质量不减。
3. 让批次变化增量结果可以推进下一层依赖工作，统计主 Agent 重复调查。
4. 先统计同一工作树重复验证比例，再决定实现 fingerprint receipt。
5. 把长规则迁入按需 Skill，核验 Codex 官方配置并测 Antigravity lazy/eager。
6. 在真实 Gemini Web 做 1/2/4 路跨时段重复评测，再考虑并发建议器。

首轮工程完成门是：code_context 使自然语言 MCP 往返 p50 下降至少 30%，held-out 证据质量不降，重复验收和人工活跃分钟可以量化。之后按数据继续实施。

## 官方研究来源

- [MCP Tools 规范（2025-11-25）](https://modelcontextprotocol.io/specification/2025-11-25/server/tools)，工具 schema、annotations 与 structuredContent。
- [MCP Tasks（2025-11-25）](https://modelcontextprotocol.io/specification/2025-11-25/basic/utilities/tasks)，Tasks 标为 experimental，使用 capability negotiation 与 requestor polling。
- [MCP Progress](https://modelcontextprotocol.io/specification/2025-11-25/basic/utilities/progress)，单次请求进度通知。
- [MCP Cancellation](https://modelcontextprotocol.io/specification/2025-11-25/basic/utilities/cancellation)，在途请求取消。
- [Claude Code MCP](https://code.claude.com/docs/en/mcp)，在线文档包含工具搜索、远程长调用后台化与 Tasks，并说明 Tasks 的客户端/会话条件。
- [Claude Code 子代理](https://code.claude.com/docs/en/sub-agents)，独立上下文、背景运行与子代理配置。
- [Anthropic：Writing effective tools for AI agents](https://www.anthropic.com/engineering/writing-tools-for-agents)，真实任务、结果上下文、token 效率与 held-out 评测。
- [Anthropic：Code execution with MCP](https://www.anthropic.com/engineering/code-execution-with-mcp)，渐进加载工具、批量编排与减少送入模型的中间数据。
- [Anthropic：Advanced tool use](https://www.anthropic.com/engineering/advanced-tool-use)，工具搜索与代码驱动调用；文中数字是 Anthropic 特定环境结果。
- [Antigravity MCP](https://antigravity.google/docs/mcp/)，Lazy 默认、Eager 配置、动态工具更新与权限管理。
- [Codex 多 Agent 文档](https://learn.chatgpt.com/docs/agent-configuration/subagents) 与 [Codex 配置参考](https://developers.openai.com/codex/config-reference/)，本次研究中官方网页返回 403；MCP add/help 和 feature 状态另以本机 Codex CLI 0.178.0-alpha.5 核验。CLI 当前功能状态会演进，正式支持需固定版本重新验证。

## 仓库证据索引

- 工具路由与回执：src/tools/mod.rs、src/tools/batch_tools.rs、src/tools/args.rs。
- 代码读取：src/tools/read.rs、src/read_output.rs。
- DAG、Manifest、上下文和恢复：src/delegate/batch.rs、src/runtime_state.rs。
- 验收和耗时：src/tools/patch.rs、src/tools/exec_delegate.rs、src/metrics.rs、src/delegate/watchdog.rs。
- 基准和验证边界：scripts/swarm_benchmark.py、docs/internal/gemlatch-swarm-benchmark-and-verification.md、docs/internal/gemlatch-swarm-benchmark-mock.json。

