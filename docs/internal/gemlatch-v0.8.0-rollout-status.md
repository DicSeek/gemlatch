# GemLatch v0.8.0 增量落地与发布证据

审计基线：`feat/v0.8.0-web-lead-mode`，`45af23be79fd4cbd9945d37913dd574e068bb24d`，另含 37 个已跟踪文件的改动和 8 个未跟踪文件。**当前结论：增量实现已通过最终 Windows 本机整合验收；真实 Gemini、实际宿主和端到端 A/B 尚未验证，未发布稳定版。** 本页只列经过核实的结果；未验证不等于失败，也不等于通过。

## 2026-12-18 独立验收后的复测

Windows 本机候选包已完成构建、解压、启动脚本检查和隔离 HTTP/MCP 冒烟。以下记录更新了前一轮的测试计数。

| 项目 | 复测结果 |
| --- | --- |
| Rust | 13 个目标合计 473 通过，0 失败，1 项模拟基准默认忽略。保留当前宿主注入的 Git 配置，缓存测试自行隔离环境。 |
| 额外验收 | 隔离副本复跑原 8 个边界用例，8 个通过。与仓库回归有重叠，不计入上行。 |
| 工具与合并 | 限定名在检索与领单首包中指向相同实现，多文件锚点独立，200 行截断有明确提示。累计冲突退出直接候选，单项快进关系仍保留。 |
| 其他检查 | Rust 1.96 兼容性、严格 Clippy、fmt、Python 38 项、Node 三组、PowerShell 两个宿主各 8 种组合及反例均通过。 |
| 发布准备 | 增补中英文发布说明，按工作流核对标题和版本号。当前包来自含未提交变更的工作区，回执标记为 `source_dirty=true`，只供本地验证。 |

正式发布须从包含全部新增文件的干净提交重新构建，并通过发布工作流的跨平台、依赖和归档回执检查。未进行真实 Gemini 或实际宿主联调，未创建标签、推送或发布。

## 上一轮六阶段矩阵

| 阶段 | 状态 | 已核实证据 / 尚缺验收 |
| --- | --- | --- |
| 0 固定基线 | 通过（Windows 离线） | 在隔离 Git 克隆中恢复全部 45 个原始文件，核对 SHA-256 和 Git 状态，成功离线重建；未改动活动工作树或暂存区。单签出 HEAD 不能复原该基线。 |
| 1 启动与派发 | 重点验收通过 | Windows `delegate_bus` 12/12，包括 8 种能力开关在实际本机 loopback 网关上的工具契约。PowerShell 就绪检查另通过 8 种组合及反例。浏览器链路在 Mock CDP 上扩展前 34/34，扩展后重点 12/12；后者覆盖发送后切换、错误／空白会话、草稿、旧生成、确认丢失和受控附件上传。最终 Delegate E2E 37/37，包含两项审批回归、紧凑回执的暂停／续跑，以及精确任务的确认丢失后在新对话重新绑定。真实宿主与 Gemini 不在此范围。 |
| 2 验收与合并 | 重点验收通过 | `delegate_bus` 已通过被 Git 忽略的 Cargo 输入回归，覆盖补丁验证和任务报告两条路径；另通过 2 项缓存单测和 1 项精确任务领取确认单测。2 项 Git 合并回归覆盖跨仓库、真实分叉 HEAD、过期与冲突识别，以及索引不变。验证结果缓存维持默认关闭。 |
| 3 MCP 结果完整性 | 重点验收通过 | `code_context` 新增 5 项及既有 3 项回归通过，覆盖 65 命中续取、显式行范围、旧游标失效及 260 文件扫描限制回执。批次最新 8 项重点回归通过，覆盖预算／分页、首次领取、实际本机增量与快照失效且不改检查点、并发提交／重启／取消，以及跨工作区健康等待。最终 Swarm 套件 26 项通过，1 项基准默认忽略并另行手动验证。 |
| 4 测量可信度 | 本机与模拟证据通过 | Windows Python 38/38（脚本 24、Swarm 汇总 5、发布回执 9）；15 个固定样本本机 Git 预检通过。Node 三组浏览器夹具通过（探针含 18 个审批卡与指纹场景、模式／模型、应用提及）。Rust 遥测单测和报告持久化重点验收通过；本机 Mock Worker 调用数、字节、工作树准备阶段与报告完成对账。 |
| 5 单变量实验 | 仅有隔离探针 | `code_context` 在两类等价输出的 Windows Debug 本机合成查询上做了配对探针。两个版本每类各 12 次、逻辑 JSON 与字节量相同，原始样本见[探针记录](gemlatch-code-context-probe.md)。另有 4/4 本机模拟批次、16/16 任务完成；有／无首包上下文分别独立计数 12／16 次 Worker 调用（3／4 次每任务），请求／响应字节和工作树准备耗时非零并可对账。各并发档仅一个样本，不推算真实 Gemini 或 Release 性能，也不宣称提速。 |

## 上一轮本机整合验收

- Rust：13 个目标合计 **463 项通过、0 失败、1 项默认忽略**。默认忽略的是 Mock 基准，另行手动运行通过（4 批、16 项任务），不重复计入 463 项。
- 严格 Clippy、Cargo 全量格式检查、隔离 HTTP/MCP 冒烟与 `git diff --check` 通过。冒烟未访问外部网络。已核对仍在上述分支和 HEAD，暂存区为空；未发布或推送。

## 可复核的本机证据

在合适的隔离副本或临时环境执行；以下不是对活动工作区的操作指示。

```powershell
# 0 / 5：单变量探针的 A、B 都在隔离克隆编译
cargo build --locked --offline --bin gemlatch --jobs 2

# 最终整合：完整 Rust、严格静态检查和隔离冒烟
cargo test --locked --offline --all-targets -- --test-threads=4
cargo fmt --all -- --check
cargo clippy --locked --offline --all-targets -- -D warnings
python -B tests/http_smoke.py --isolated --exe target/debug/gemlatch.exe --log <temp>
git diff --check

# 4：Python 两组测试和发布回执可这样复核
python -B -m unittest discover -s scripts -p 'test_*.py'
python -B -m unittest discover -s tests -p 'test_*.py'
python -B -m unittest discover -s tests -p 'release_receipts_test.py'
python -B scripts/paired_benchmark.py --check-fixtures --pretty

# 浏览器逻辑夹具，不启动 Chrome 或外部服务
node tests/gemini_probe_fixtures.js
node tests/gemini_mode_fixtures.js
node tests/gemini_mention_fixtures.js
```

- **宿主适配：** 19 项 Windows 离线隔离 Rust 测试通过，覆盖模板生成、原有权限白名单不变、预览不泄露既有配置和健康等待等说明；未访问或修改真实安装配置。另见[宿主检查](gemlatch-host-adapter-checks.md)。实际 Antigravity、Claude Code、Cursor、Codex 的工具显示、通知、取消和回退仍需经授权使用临时配置核对。
- **实验准备：** 固定了 15 个导航、审查和隔离写入样本，以及 ABAB／ABBA 顺序；三类样本均跑过合成 CLI 链路。详见[配对实验手册](gemlatch-paired-trial.md)。没有调用真实 Gemini，也没有真实 A/B 结果。

## 暂缓与发布门槛

- 最终整合的 Windows Rust（含 CLI 回归）、Python、JavaScript、PowerShell 与隔离 HTTP/MCP 检查均已通过。本机证据仍不能替代实际宿主、真实 Gemini 与端到端配对验收；未执行发布。
- 先取得正确性和端到端质量证据。首包上下文、锁缩短、target 池、预热、连接复用等均按单变量试验决定是否推广；有明确证据且成功率、质量不降，才考虑改默认值。
- 不根据隔离探针或单次任务直接提高并发、默认启用验收结果缓存、整体更换 CDP 驱动、引入大型索引或迁移数据库。真实账号、宿主、公网隧道与真实配对另行验收；不宣称节约额度或实际提速。
