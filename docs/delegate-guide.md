# GemLatch `delegate` 使用指南

GemLatch 提供 **本地任务总线 + 纯 Rust CDP 闭环委派 + 服务端验收门 + 交叉审查 + 批量队列**，让 Antigravity（或任何本地 CLI/IDE Agent）仅负责规划、验收与交付，把高 Token 的读码、改码与编译修错闭环交给已登录的 Gemini Web Custom MCP App 执行。

## 1. 启动前提

### 1.1 以远程调试端口启动独立配置目录 Chrome（仅回环 `127.0.0.1`）

```powershell
# Windows 一键脚本（推荐：自动探测 9222 端口、定位 chrome.exe；若未安装 Chrome 则自动回退到 msedge.exe 并使用独立的 gemlatch-edge-profile；默认打开 https://gemini.google.com/app?hl=en）
.\scripts\start-chrome.ps1

# Windows 手动命令（PowerShell: auto-locate chrome.exe and expand $env:LOCALAPPDATA）
$chrome = @(
  "$env:ProgramFiles\Google\Chrome\Application\chrome.exe",
  "${env:ProgramFiles(x86)}\Google\Chrome\Application\chrome.exe",
  "$env:LOCALAPPDATA\Google\Chrome\Application\chrome.exe"
) | Where-Object { Test-Path $_ } | Select-Object -First 1
if (-not $chrome) { throw "chrome.exe not found in standard paths; specify its full path manually." }
& $chrome --remote-debugging-port=9222 --user-data-dir="$env:LOCALAPPDATA\gemlatch-chrome-profile"
```

```bash
# macOS
open -na "Google Chrome" --args --remote-debugging-port=9222 --user-data-dir="$HOME/.gemlatch-chrome-profile"
# Linux
google-chrome --remote-debugging-port=9222 --user-data-dir="$HOME/.gemlatch-chrome-profile"
```

> **Chrome 136+ 与语言提示**：自 Chrome 136 起，默认用户配置目录会静默忽略 `--remote-debugging-port`，因此必须配合独立 `--user-data-dir=<path>`（`scripts/start-chrome.ps1` 会为 Chrome 使用 `gemlatch-chrome-profile`，回退到 Microsoft Edge 时自动切换为 `gemlatch-edge-profile`，避免共用/损坏同一配置目录），首次需在该独立 profile 中登录一次 Gemini。`scripts/start-chrome.ps1` 与 `--new-chat` 默认打开 `https://gemini.google.com/app?hl=en`（`?hl=en` 仅保证界面文案为英文，要启用 `</> Developer Mode` 仍需在 Google 账号设置中将语言设为 **English (United States)**）。`--remote-debugging-port=9222` 默认仅绑定本机回环 `127.0.0.1`。GemLatch 的 CDP 客户端严格拒绝任何非 `127.0.0.1`/`localhost` 地址，绝不外发公网请求，也不会绕过 Google 登录、人机校验或 Allow/Deny 确认卡片。

### 1.2 开启 `--enable-delegate` 启动网关

```powershell
# Windows 发布包根目录可直接双击 start-delegate.bat（自动拉起网关并检测/启动调试版 Chrome 9222），或运行 PowerShell 一键脚本
.\scripts\start.ps1 -Workspace "D:\path\to\your\project" -EnableDelegate

# 或手动启动
gemlatch --root D:\path\to\your\project --allowlist .\allowlist.toml --key-file .\secret.key --enable-delegate
```

默认不加 `--enable-delegate` 时仍保持 **9 工具（安全模式）/ 10 工具（`--enable-shell-exec`）**；开启后增加 worker 工具 `get_pending_task`、`report_task_done`，以及仅本机宿主/Web Lead 可见的 `batch_submit`、`batch_status`、`batch_concurrency_advice`、`batch_wait`、`batch_cancel`、`batch_list`、`workspace_switch`（LocalHost 共 18 工具，Worker 11 工具，Web Lead 16 工具；shell 与 `read_image` 分别额外增加 1 个，LocalHost 最高 20 个）。也可在 `allowlist.toml` 中设置 `enable_delegate = true`。JSON 对象结果会同时保留原有文本块并设置 MCP `structuredContent`，方便宿主直接读取状态、失败原因与产物字段。

> **重要提示**：
> - **首次切换委派模式时刷新 MCP App**：Gemini Web Developer Mode 会缓存旧工具列表，请刷新并重新保存一次 Custom App。Gemini Web 来源只看到 worker 工具，4 个批次编排工具会在列表与调用两层同时拒绝。
> - **Swarm Mode 工具 schema 刷新**：worker 工具 schema 增加可选 `task_id`（并发时必须每次传入任务提示中的精确值，例如 `task_20261215_000001_aabbcc`）；宿主批次工具刻意不带该字段。已有 Custom App 用户在使用 `delegate-batch --max-parallel > 1` 前请刷新工具列表。

### 1.3 `gemlatch install-rule` 一键安装主 Agent 全局规则

无需手动复制模板并替换绝对路径，直接运行 `gemlatch install-rule` 即可把委派规则写入对应宿主 Agent 的规则位置（自动填入当前 `gemlatch` 所在目录绝对路径与 `--mention` 名称）：

```bash
gemlatch install-rule --agent antigravity --mention <YourAppName>
```

| 参数 | 说明 |
|---|---|
| `--agent antigravity\|claude\|cursor\|codex` | 目标宿主 Agent（必填） |
| `--mention <name>` | Gemini Web 中绑定的 Custom MCP App 名称（默认 `gemlatch`） |
| `--lang zh\|en` | 规则语言（默认 `zh`） |
| `--scope global\|project` | 写入全局配置或当前项目配置（Antigravity / Claude / Codex 默认 `global`，Cursor 默认 `project` 且不支持 `global`，除非显式指定 `--output`） |
| `--mode hybrid\|always_on\|skill` | 默认 `hybrid`：精简常驻规则 + 按需完整 `SKILL.md`；`always_on` 为旧版完整常驻规则；`skill` 仅安装按需 Skill |
| `--project-dir <path>` | `--scope project` 时使用的项目目录（默认当前目录） |
| `--dispatch-script <path>` | 可选，派发脚本路径（默认在可执行文件旁或源码树中自动查找） |
| `--output <path>` | 可选，覆盖规则/Skill 输出路径；Hybrid 同时覆盖规则路径时须提供 `--skill-output` |
| `--skill-output <path>` | 可选，覆盖按需 `SKILL.md` 的输出路径 |
| `--ui-mode <mode>` | 可选，预设默认 `-UiMode` / `--ui-mode` 门禁（如 `task`） |
| `--web-model <models>` | 可选，预设默认 `-WebModel` / `--web-model` 门禁（如 `"Pro,Thinking"`） |
| `--force` | 覆盖已有 Antigravity/Cursor 规则文件 |
| `--dry-run` | 仅预览写入路径与内容，不实际落盘 |

各 Agent 默认写入路径：
- **Antigravity**：`~/.gemini/config/rules/gemlatch-delegation.md`（保留 `trigger: always_on` frontmatter）。
- **Claude Code**：global 为 `~/.claude/CLAUDE.md`，project 为当前目录 `CLAUDE.md`（使用幂等标记块更新，不破坏已有内容）。
- **Cursor**：当前项目 `.cursor/rules/gemlatch-delegation.mdc`（Cursor `.mdc` frontmatter 格式）。
- **Codex**：global 为 `~/.codex/AGENTS.md`，project 为项目根 `AGENTS.md`（使用幂等标记块更新）。Codex 安装还会把 `[mcp_servers.gemlatch]` 合并进 `~/.codex/config.toml` 或项目 `.codex/config.toml`，使用 `url = "http://127.0.0.1:3006/mcp"` 与 `bearer_token_env_var = "GEMLATCH_MCP_KEY"`，并筛选常用工具；已有其他配置表保持不变。

Hybrid/Skill 的按需文件默认写入宿主对应 skills 目录下的 `gemlatch-delegation/SKILL.md`（例如 Claude 为 `~/.claude/skills/`，Antigravity 为 `~/.gemini/config/skills/`，Codex/Cursor 为 `~/.agents/skills/`）。旧版完整规则可用 `--mode always_on` 安装。

## 2. 诊断与常用命令

```powershell
# 0. 一键全链路体检（网关 + delegate 模式 + Chrome CDP + Gemini 登录与输入框）
gemlatch doctor --port 3006 --cdp-port 9222
gemlatch doctor --port 3006 --skip-cdp   # 仅检查模式一本地网关

# 1. 体检 Chrome CDP 连接、Gemini 标签页、登录态与 DOM 选择器
gemlatch task probe-cdp --cdp-port 9222

# 2. 发起新对话委派（阻塞直到完工，等待期间上层 Agent 0 Token）
gemlatch delegate --task-file .gemlatch/task.md --mention gemlatch --new-chat --format json

# 3. 验收不通过时复用同一会话打回返工（跳过 @ 唤醒）
gemlatch delegate --task-file .gemlatch/review.md --continue --format json

# 3b. 手动接管已打开的 Gemini 会话标签页（Gemini Web 改版导致 @ 菜单失效时的稳定兜底）
gemlatch delegate --task-file .gemlatch/task.md --continue --tab-url "https://gemini.google.com/app/<id>" --format json

# 4. 查看当前任务状态与 MCP 心跳 / 取消卡死任务
gemlatch task status --port 3006
gemlatch task cancel --port 3006 <task_id> --abort-inflight
# 仅复核指定任务的已关闭页面槽位，不操作任何标签。
gemlatch ego-release --port 3006 --slot <task_id>

# 5. 查看或热切网关工作区（仅本机回环可用，且要求无活跃任务/飞行中写入）
gemlatch workspace get --port 3006
gemlatch workspace set D:\path\to\another\project --port 3006

# 6. 派单时自动热切工作区（无需重启网关）
gemlatch delegate --task-file .gemlatch/task.md --workspace D:\path\to\another\project --mention gemlatch --new-chat --format json

# 7. 任务模板 + 服务端验收门 + 第二会话交叉审查 + 候选模型回退
gemlatch delegate --task-file .gemlatch/build.md --template build --acceptance "preset:cargo_check" --acceptance "cargo test --locked" --cross-review --fail-on-review-blocker --web-model "Pro,Thinking" --format json

# 8. 新的 recon / review 默认使用并发准入，可从第一单开始追加。需要独占时加 --serial。
gemlatch delegate --task-file .gemlatch/recon-a.md --template recon --format json
# 写任务参与并发时需独立工作树。
gemlatch delegate --task-file .gemlatch/build.md --template build --isolate --concurrent --format json
gemlatch delegate-batch --batch-file .gemlatch/batch.json --stop-on-error --web-model "Pro,Thinking" --format json
gemlatch delegate-batch --batch-file .gemlatch/batch.json --max-parallel 4 --base-ref HEAD --export-patch-only --share-cargo-target --format json
gemlatch delegate-batch --resume <batch-id> --format json

# 查看或取消批量任务断点
gemlatch task batch-status --summary --port 3006
gemlatch task batch-status [<batch-id>] --port 3006
gemlatch task batch-cancel <batch-id> [--abort-inflight] --port 3006

# 9. Task 模式会自动按任务复杂度选择 Helium 或 Neon；也可手动指定档位
gemlatch delegate --task-file .gemlatch/task.md --ui-mode task --new-chat --format json
gemlatch delegate --task-file .gemlatch/task.md --task-reasoning deep --new-chat --format json
```

#### `gemlatch doctor` 输出样例

当 Chrome 136+ 未以独立 `--user-data-dir` 开启 CDP `9222` 端口时，运行 `gemlatch doctor` 会定位到 `cdp_connection` 失败并给出可直接复制的启动 `Hint`：

```text
[PASS] gateway: reachable on 127.0.0.1:3006 (version=0.6.6, tools=11, fs_mode=sandbox, root=D:\path\to\your\project)
[PASS] tunnel: active (ngrok, https://your-domain.ngrok-free.app)
[PASS] delegate_mode: enable_delegate=true (get_pending_task & report_task_done active)
[FAIL] cdp_connection: cannot connect to 127.0.0.1:9222: connection refused
  Hint: On Windows, run .\scripts\start-chrome.ps1 -CdpPort 9222. Chrome 136+ requires a dedicated --user-data-dir. Manual PowerShell launch: $chrome = @("$env:ProgramFiles\Google\Chrome\Application\chrome.exe", "${env:ProgramFiles(x86)}\Google\Chrome\Application\chrome.exe", "$env:LOCALAPPDATA\Google\Chrome\Application\chrome.exe") | Where-Object { Test-Path $_ } | Select-Object -First 1; & $chrome --remote-debugging-port=9222 --user-data-dir="$env:LOCALAPPDATA\gemlatch-chrome-profile" (macOS: open -na "Google Chrome" --args --remote-debugging-port=9222 --user-data-dir="$HOME/.gemlatch-chrome-profile"; Linux: google-chrome --remote-debugging-port=9222 --user-data-dir="$HOME/.gemlatch-chrome-profile")
[SKIP] gemini_tab: skipped because CDP connection failed
[SKIP] gemini_language: skipped because CDP connection failed
[SKIP] gemini_login: skipped because CDP connection failed
[SKIP] gemini_input: skipped because CDP connection failed
Summary: 1 check(s) failed; resolve the Hint(s) above and re-run `gemlatch doctor`.
```

全部就绪时，`gemlatch doctor` 会输出完整 `[PASS]` 状态以及当前观测到的 `ui_mode`、`web_model`，并附带 `tunnel`（本地隧道轻量检测，未检测到时输出 `[WARN]` 而不阻塞退出码）与 `gemini_language`（检测页面 `lang` 属性，非 `en*` 时输出 `[WARN]` 提示切至 English (US)）两项检查：

```text
[PASS] gateway: reachable on 127.0.0.1:3006 (version=0.6.6, tools=11, fs_mode=sandbox, root=D:\path\to\your\project)
[PASS] tunnel: active (ngrok, https://your-domain.ngrok-free.app)
[PASS] delegate_mode: enable_delegate=true (get_pending_task & report_task_done active)
[PASS] cdp_connection: connected to 127.0.0.1:9222 (2 page tab(s))
[PASS] gemini_tab: found 'Gemini' (https://gemini.google.com/app/9f3eb000901ad530)
[PASS] gemini_language: page lang='en-US' (English UI)
[PASS] gemini_login: logged in (ready_state=complete)
[PASS] gemini_input: input_ready=true, ui_mode=task, web_model=Pro, url=https://gemini.google.com/app/9f3eb000901ad530
Summary: all active checks passed (port=3006, cdp_port=9222, skip_cdp=false).
```

上述示例启用 delegate、关闭 shell_exec/read_image，因此提供 11 个工具；实际数量随配置变化。

### 2.1 `--ui-mode` 与 `--web-model` 硬性门禁（Fail-Closed）

`gemlatch delegate` 支持强制校验 Gemini Web 的 UI 模式与模型名称，未达标时**直接取消远端任务并以退出码 `13`（`gate_mismatch`）拒发**，避免误在普通对话或非目标模型上空耗额度：

- **参数优先级**　批量派单按任务项、CLI、清单 `defaults`、环境变量、自动选择的顺序确定模型。单任务从 CLI 开始，跳过清单配置。`web_model` 与 `task_reasoning` 在同一层互斥。显式 `--task-reasoning` 会覆盖 `GEMLATCH_WEB_MODEL` 并要求 Task 模式。报告用 `model_source` 标明选择来源。
- **匹配语义**：
  - `--ui-mode`：忽略大小写的精确匹配（如 `task` / `chat`）。模式探测和切换共用同一套控件发现逻辑：优先使用 `selectors.toml` 的 `mode_button`，并兼容可见按钮、ARIA button/tab/menuitem 等语义控件；名称从精确文本、`aria-label`、`title`、显式 mode data 属性识别。控件必须位于输入区所属主区域，且可见、可操作、未禁用。当前状态由控件自身的 `aria-pressed`、`aria-selected`、`aria-current` 或明确的选中 class token 判断。发现 Task 按钮本身不会被当作已经处于 Task。
  - `--web-model`：支持逗号分隔或重复传参的候选模型列表（如 `"Pro,Thinking"`），按优先级依次匹配；按非字母数字分词，选择菜单项时优先精确匹配，再回退子集包含匹配。
- **执行链路**：新会话通过页面控件确认模式与模型。续接时只读取原页面。如果页面未显示模式，`--continue --tab-url` 会从当前工作区查找该会话地址最近保存的模式，包括任务级会话记录。页面显示的模式优先，Neon 模型标签本身无法证明 Task 模式。发送前再次核对会话地址、模式和模型。
- **手动会话接管（`--tab-url <URL>`）**：当 Gemini Web 更新 `@` 提及菜单导致自动新开对话失败时，可在浏览器中手动打开目标会话并激活 `@<AppName>`，再传入 `--continue --tab-url "https://gemini.google.com/app/<id>"` 直接接管该标签页：
  - 仅接受严格的 `gemini.google.com` 源（origin）URL，且仅附着到当前浏览器驱动中**已经打开并匹配**的标签页（CDP 标签页或 ego TaskSpace 暴露的页面）；
  - 接管成功后会将目标 URL 持久化到 `delegate-session.json`，后续 `--continue` 可直接续接；
  - 若显式传入 `--ui-mode` 或 `--web-model`，仍保持 fail-closed 门禁校验（不满足则返回退出码 `13`）。
  - 派发前会在原标签上重新探测。看到可能仍在生成的停止控件时，即使编辑区已经可见且为空，也会等待。若收到 `send_phase: "not_sent"`，先在原标签确认回复已结束、授权已处理、编辑区为空且模式符合要求，再重试。续接期间 GemLatch 不会自动点击停止或刷新标签。若发送状态未知，先检查原会话是否已经收到消息。

使用 `gemlatch task models --tab-url <Gemini 会话 URL>` 可查看已打开的 CDP 标签页中当前模型和菜单选项。命令会显示禁用和升级入口，保持原模型且不发送消息。

### 2.2 Task 模式推理强度

- Task 模式按任务文本自动选档。复杂实现、审查和多步骤任务倾向 Neon；简短问答与简单任务默认选 Helium。判断在本地完成。
- `--task-reasoning everyday` 请求 Helium；`--task-reasoning deep` 请求 Neon。
- 设置该参数会自动要求并验证 Task 模式，派发前也会重新读取页面确认模型；菜单或页面状态不匹配时拒绝发送。该参数与 `--web-model` 互斥。
- 批处理可在 manifest 的 `defaults.task_reasoning` 或单个任务的 `task_reasoning` 中填写 `auto` / `everyday` / `deep`。自动判断是基于任务文本的本地启发式规则，任务复杂度判断可能不完全符合预期，可用 `everyday` / `deep` 手动覆盖。
- 单任务也可用 `--ui-mode task --web-model Helium`，批次可在单项或 `defaults` 填写 `"ui_mode": "task", "web_model": "Helium"`。同一层级不要同时指定 `task_reasoning`。页面需明确显示 Helium 才会发送。仅显示 `Everyday help` 时不足以确认 Helium。

若 Gemini 更新后无法发现模式控件，委派会继续 fail-closed 并返回退出码 `13`。可用 `gemlatch task probe-cdp --cdp-port 9222` 检查 `ui_mode`，或通过 `selectors.toml` 的 `mode_button` 配置经页面验证的选择器：

```toml
mode_button = ["gem-segmented-button button", "button[aria-pressed]"]
```

自定义选择器只影响控件发现；控件仍须通过可见性、可操作性、区域和选中状态检查。

```powershell
# 同时要求处于 task 模式且使用指定模型
gemlatch delegate --task-file .gemlatch/task.md --mention gemlatch --ui-mode task --web-model Pro --format json
```

### 2.3 `probe-cdp` 与委派报告新增字段

`gemlatch task probe-cdp` 的 `probe` 对象、`delegate` 最终 JSON/Markdown 报告以及 `.mcp-trash/delegate-session.json` 均包含当前观测到的 `ui_mode` 与 `web_model`（不存在时在报告中自动省略）：

```json
// gemlatch task probe-cdp --cdp-port 9222（节选）
{
  "ok": true,
  "gemini_tab_found": true,
  "probe": {
    "url": "https://gemini.google.com/app/9f3eb000901ad530",
    "logged_in": true,
    "input_ready": true,
    "ui_mode": "task",
    "web_model": "Pro"
  }
}
```

```json
// gemlatch delegate --format json（节选）
{
  "task_id": "task_20261202_095051_377ec4",
  "status": "completed",
  "chat_url": "https://gemini.google.com/app/9f3eb000901ad530",
  "ui_mode": "task",
  "web_model": "Pro",
  "summary": "..."
}
```

### 2.4 本机热切工作区与显式 `--unrestricted-fs` 自由模式

- **本机热切工作区（默认安全模式可用）**：通过 `POST /local/workspace`、`gemlatch workspace set <PATH>` 或 `gemlatch delegate --workspace <DIR>`（以及派单脚本 `-AutoSwitchWorkspace` / `--auto-switch-workspace`），可在**无活跃任务且无飞行中写入**时原子切换网关 `--root`（忙碌返回 `409 Conflict`，安全模式下目标目录包含 `allowlist.toml` / `secret.key` 返回 `400`；接口受 `local_only` 中间件保护，经公网隧道访问一律 `403`）。
- **显式 `--unrestricted-fs` 自由模式（Safe-by-Default）**：默认关闭；仅当启动时显式传入 `--unrestricted-fs` 或在 `allowlist.toml` 中设置 `allow_unrestricted_fs = true` 时启用。开启后允许工具使用绝对路径与 `..` 跨目录/跨盘读写，并支持省略 `--root`（默认当前目录）；但 **`allowlist.toml`、`secret.key`、`.git`、`.mcp-trash` 与 NTFS ADS (`:`) 仍强制受保护并拒绝访问**。

### 2.5 核心特性速览

- **任务书模板（`--template recon|build|test|review`）**：由服务端在 `get_pending_task` 中自动注入标准化工具约束与汇报规范。
- **服务端验收门**　`--acceptance` 可指定命令或 `preset:<name>`。用 `--acceptance-cwd`、`--acceptance-timeout-sec` 和 `--max-acceptance-retries` 设置执行位置、超时与重试上限。只读模板 `recon`、`review` 仅接受 `--acceptance-note` 描述性标准。
- **重试验收**　`report_task_done` 提交 `completed` 时，`acceptance_attempt` 默认为 `1`。同一轮的重复请求返回已有结果。修复后，把失败回执中的 `next_acceptance_attempt` 填入新请求的 `acceptance_attempt`。若网关中断后显示 `acceptance_pending`，请先核实命令已产生的结果，再取消并重新提交任务。
- **终端与文件报告**　`--max-stdout-bytes` 默认 `3072`，按 UTF-8 字节计算并包含末尾换行，最低 `40`，`--detach` 最低 `112`。小预算会省略部分字段。通过 `report_path` 读取持久化报告。普通单任务用 `--report-path` 指定主报告路径。托管任务用它指定额外副本，`report_copy_error` 记录复制失败原因。
- **第二会话交叉审查（`--cross-review` / `--review-model` / `--review-timeout-sec` / `--fail-on-review-blocker`）**：任务完成后另开独立只读会话审查 `git diff`，不污染主任务会话；若发现 `BLOCKER` 或 `CHANGES_REQUESTED` 且开启 `--fail-on-review-blocker`，返回退出码 `14`。
- **批量队列与 Swarm Mode（并发编排）**：`gemlatch delegate-batch --batch-file ... --max-parallel <1..=8>`（默认 `1`）先校验整份清单，再按依赖与并发上限派单；也可用单任务 `gemlatch delegate --concurrent` 并行起多个独立后台委派，实现任意一个任务完成即唤醒主 Agent 推进下一步（并发写任务须配合 `--isolate`，且不可与 `--force`、`--continue` 或 `--tab-url` 同用）。每条提示最多 `1 MiB`，清单与引用的任务文件合计最多 `16 MiB`。超过存储预算的提示会在 `prompt_truncated_bytes` 中记录省略的字节数。支持 `--resume <batch-id>`、`--base-ref <ref>`、`--export-patch-only`、`--share-cargo-target` 与 `--stop-on-error`。可用 `gemlatch task batch-status [<batch-id>]` 查看断点进度，用 `gemlatch task batch-cancel <batch-id> [--abort-inflight]` 取消批次。遇到模型限流（`15`）、登录拦截、CAPTCHA 或 Allow/Deny 确认卡片（`4`）时，新任务派发会立即暂停以等待人工处理。批报告写入指定路径失败时会尝试默认目录，`report_error` 保留原因，`report_path` 指向成功保存的文件。
- **批次上下文与分阶段指标**：`defaults.context_files` 为整批提供路径列表，单项 `context_files` 可覆盖（显式空数组可禁用默认值）。默认上下文预算已从 4 KiB 提升为 24 KiB（`GEMLATCH_CONTEXT_FILES_BYTES` 可配置并受全局响应上限约束），支持 `path:start-end` 与 `path#symbol` 锚点以及默认关闭的 `auto_context` 自动补充关联测试和关键配置。路径仍按任务实际工作区做规范路径与符号链接越界检查，并复用脱敏。报告和 checkpoint 记录队列、CDP 派发、生成、MCP 次数/耗时/字节、worktree 准备、验收、验证缓存命中、限流重试、合并预检和墙钟时间。
- **宿主 MCP 编排**：本机宿主可用 `batch_submit`（支持持久化 `idempotency_key`）提交清单并启动后台调度器，再用 `batch_wait` 的 `wake_on="terminal"`（默认，仅终态/人工介入/暂停/整批完成唤醒）或 `"any_change"` 长轮询；支持 MCP Progress 时每 10 秒心跳保活并允许 60–90 秒等待，不支持时自动回退 14 秒。终态返回紧凑 handoff、报告/补丁句柄与 `merge_readiness` 冲突矩阵；`batch_status` 即时读取，`batch_concurrency_advice` 只读给出 DAG 宽度、互斥组、写入重叠、模型档位和冷却约束建议，不修改并发。该入口固定在 loopback，不支持由 Gemini Web 来源发现或调用；MCP 提交的验收命令只允许 `preset:<name>`。

- **批次摘要与归档**　`gemlatch task batch-status [<batch-id>] --summary` 输出状态、任务总数、各状态数量和暂停原因。完整历史超过 16 MiB 时，可先看摘要，再按批次查看详情。脱敏并编码后达到 64 KiB 的 v2 清单存放在 `.runtime/<port>/batches/<sha256>.manifest`。归档时保留整个目录，恢复时网关与调度器会校验清单哈希。
- **可复现效率基准**　真实 Gemini Web 使用 `python scripts/swarm_benchmark.py --gemlatch <bin> --provider real-gemini --gateway-port 3006 --mention <AppName> --parallel 1 2 4 --repetitions 3`；分层配对实验使用 `python scripts/paired_benchmark.py --runner <真实执行器> --blocks 2`，内置 15 个冻结 fixture，按 ABAB/ABBA 交错并分别报告“含外部阻塞”和“扣除已确认外部阻塞”的配对中位数倍率。`scripts/metrics_harness.py` 只聚合白名单数值 Layer A/B 指标，不输出 prompt、源码、路径或凭证。只有 `--provider mock-cdp` 或模拟 runner 才可验证测量管线，不能冒充真实 Gemini 提速证据。

#### Swarm Mode 清单 v2 字段与隔离保障

- **Manifest v2 字段**：
  - 顶层：`max_parallel`（`1..=8`，默认 `1`）、`base_ref`（固定批次共享 `base_head`）、`batch_id`、`stop_on_error`、`defaults`、`tasks`。
  - 任务项：除保留 `mode: "new" | "continue"`、`attach`、`attach_any` 等既有字段外，新增 `access: "read_only" | "write"`、`isolate`、`base_ref`、`export_patch_only`、`share_cargo_target`、`allow_write`、`forbid_write`、`depends_on`（DAG 前置依赖 task ID 列表）、`exclusive_group`（同组互斥，不并发调度）。
- **隔离与可靠性保障**：
  - **单一 MCP 端点与 `task_id` 路由**：所有并发 worker 复用同一 `/mcp/{secret_key}` 端点；在 Swarm Mode 下，MCP 工具调用强制要求携带可选 `task_id` 参数以精确路由到对应任务上下文与工作树。
  - **固定共享 `base_head` 与工作树写根围栏**：隔离任务基于统一的 `base_head` 检出独立 `git worktree`；即便在 `--unrestricted-fs` 下，写入围栏仍严格限制在各自任务分配的工作树根内。
  - **CDP 标签页租约与 UI 派发锁**：自动为并发任务分配独立的 Chrome CDP 标签页租约，并通过浏览器 UI 派发锁串行化输入/上传/发送等关键前端交互，防止多标签页抢占焦点。
  - **按任务持久化状态与断点恢复**：每个任务拥有独立会话文件（`.mcp-trash/delegate-sessions/<task_id>.json`）以及独立租约、心跳健康检查与恢复流程；批次断点持久化在 `.runtime/<port>/batches/<batch_id>.json`，支持 `--resume <batch-id>` 续跑。
  - 用 --resume 恢复时可以降低并发数。降到 1 仍沿用原工作树隔离策略和固定的 base_head。每个批次同时只允许一个调度进程，已取消的批次不能续跑。
  - 若登录或审批在发送前中断，人工处理后可恢复网关确认已结束且未发送的任务。保留了工作树的任务需单独处理。新版会校验保存清单的哈希，旧版检查点在续跑时自动升级。
  - **`send_state_unknown` 防重放保护**：若某任务在发送阶段中断导致发送状态不确定，网关会将其标记为 `send_state_unknown` 并禁止自动重放，避免重复提交副作用。
- **平台并发风险声明**：`--max-parallel`（默认 `1`，总上限 `8`）与 `--concurrent` 仅为 GemLatch 本地的工程并发上限（建议只读 Hydrogen 用 `4–6`、隔离写任务用 `2–4`、Neon 用 `2–3`）；**Google 并不保证或允许任何特定的多标签页并发数**，平台限流与风控阈值会动态变化。任何限流（`15`）、CAPTCHA、登录提示或 Allow/Deny 确认卡片（`4`）都会立即暂停新批次派发，交由人工处理。

### 2.7 Web Lead 模式与双主控共存（`v0.8.0`，默认关闭）

Web Lead 模式允许日常浏览器中的 Gemini 网页端（如 `@MY-Lead`）作为独立主控直接调用本地代码工具并编排 Swarm 批次，与本机宿主（Antigravity / Claude Code / Codex）**零配置改动共存**。默认关闭，需显式传入 `--enable-web-lead`（且同时开启 `--enable-delegate`）；未开启时 `/mcp/lead/*` 始终返回 HTTP `404`。

#### 一次性绑定与浏览器物理隔离（`@MY-Lead` + `@MY`）

1. **启动网关**：
   ```powershell
   # Windows（写入 .runtime/current-mcp-url.txt 与 .runtime/current-lead-mcp-url.txt）
   .\scripts\start.ps1 -Workspace "D:\path\to\your\project" -EnableDelegate -EnableWebLead -MaxGlobalWorkers 4
   # 或使用 bat 透传参数
   .\scripts\start-delegate.bat -EnableWebLead
   # 手动 CLI（可选 --lead-key-file <PATH> / --rotate-lead-key）
   gemlatch --root D:\path\to\your\project --allowlist .\allowlist.toml --enable-delegate --enable-web-lead --max-global-workers 4
   ```
2. **注册两个独立 Custom MCP App**：
   - **`@MY`（Worker）**：绑定 `https://<tunnel>/mcp/{secret_key}`（`.runtime/current-mcp-url.txt`），仅暴露 **11/12/13 个工具**（含 `get_pending_task` 与 `report_task_done`；隐藏并硬拒绝所有 `batch_*` 与 `workspace_switch`）。
  - **`@MY-Lead`（Web Lead）**：绑定 `https://<tunnel>/mcp/lead/{lead_key}`（`.runtime/current-lead-mcp-url.txt`，使用独立 256-bit `lead.key`），暴露 **16/17/18 个工具**（含 `batch_submit`、`batch_status`、`batch_concurrency_advice`、`batch_wait`、`batch_cancel`、`batch_list`、`workspace_switch`；Web Lead 上调用 `workspace_switch` 需开启 `--unrestricted-fs`；隐藏并硬拒绝 `get_pending_task` 与 `report_task_done`）。
3. **浏览器物理隔离最佳实践**：
   - **日常浏览器（无 CDP 9222）**：仅使用 `@MY-Lead` 发起规划与批次编排。
   - **`Chrome-GemLatch`（独立 `--user-data-dir`，CDP 9222）**：仅运行 `@MY` worker，禁止在此浏览器中直接调用 `@MY-Lead`。同时网关内置防递归守卫，在 `batch_submit` 上拒绝 `depth >= 1` 或活跃 Worker `task_id`。

#### 关键能力与共存规则

- **活跃蜂群期间的主仓访问**：Web Lead 在活跃蜂群期间可不带 `task_id` 直接使用只读工具（或显式传入活跃 `task_id` 透传只读查看指定隔离 worktree）。当全部活跃 worker 均处于隔离模式（`--isolate`）时，Web Lead 仍可在主仓库执行写/命令操作；若存在非隔离 worker 持有主仓租约，写/命令操作会返回结构化冲突错误。
- **跨项目 `workspace_root` 与 `workspace_switch`**：
  - `batch_submit` 支持可选顶层与单项 `workspace_root`（需开启 `--unrestricted-fs` 或满足允许根策略），在不切换网关默认根目录的情况下跨项目派单，并自动记录 `origin`（`local_host` | `web_lead`）。跨主控 `batch_cancel` 会记录原 `origin` 与 `cancelled_by`。
  - `workspace_switch`（破坏性操作，触发原生 Allow/Deny 确认卡）复用 `WorkspaceManager::switch_root`，仅在网关空闲时允许切换，并完整继承所有锁/租约/飞行中请求保护。
- **全局并发上限（`--max-global-workers`）**：默认 `4`，合法范围 `1..=8`，在 `LocalHost` 批次、`WebLead` 批次以及独立 `--concurrent` 任务之间共享。
- **`batch_list` 与增强 `batch_wait`**：
  - `batch_list`（只读，免确认卡自动执行）：列出活跃与近期批次，返回 `batch_id`、`origin`（`local_host` | `web_lead`）、`status`、`completed/total`、时间戳与 `workspace_root`。
  - `batch_wait`：默认 `wake_on="terminal"`；Progress 下每 10 秒心跳并允许最长 **90s**（默认 60s），无 Progress 回退 14s。返回 `changed_items`、`next_token`、`timed_out`、`resync_required`、`recommended_next_action` 与终态 `merge_readiness`/结果句柄。
- **`gemlatch doctor` Web Lead 检查**：启用 Web Lead 时，`gemlatch doctor` 会额外检查 Web Lead 端点可达性与双密钥隔离（`lead.key != secret.key`）。`/health` 会返回 `"web_lead"` 与 `"max_global_workers"`（永不暴露任何密钥）。
- **密钥纵深防御**：`lead.key` 与 `.runtime/current-lead-mcp-url.txt` 已加入永久 `protected_paths`（即使 `--unrestricted-fs` 下仍强制禁止访问），且 `lead_key` 已注册到 `Redactor::with_exact_secret`。

### 2.6 本地图片与文档附件（`--attach` / `--attach-any`）

由于 Gemini Web Developer Mode 云端 MCP 桥当前会剥离 MCP 工具返回的 `ImageContent` 图像块，需要在 Gemini 网页端查看本机图片、截图、PDF 或文档时，请直接通过模式二原生附件通道上传：

```powershell
# 启动网关时配置只读外部目录白名单（严禁写入与作为命令 cwd）
gemlatch --root D:\path\to\your\project --enable-delegate --read-root shots=C:\Users\you\Pictures\Screenshots

# 派单时可重复传入 --attach（支持工作区路径、@alias/rel/path 与白名单内绝对路径）
gemlatch delegate --prompt "分析这张 UI 截图与需求文档" --template recon --mention gemlatch --attach @shots/ui.png --attach docs/spec.pdf --format json

# 确需上传白名单外文件或敏感文件名时，须显式传 --attach-any（网关控制文件仍永久禁止）
gemlatch delegate --prompt "检查临时日志" --attach C:\temp\debug.log --attach-any --format json
```

- **安全边界（Fail-Closed）**：默认仅允许位于 `workspace_root ∪ extra_read_roots` 内、`<= 20 MiB` 的普通文件，禁止 `..` 穿越与符号链接逃逸，默认拦截 `.env*`、`id_rsa*`、`id_ed25519*`、`id_ecdsa*`、`id_dsa*`、`*.pem`、`*.p12`、`*.key`；受保护网关控制文件（`allowlist.toml`、`secret.key`、`current-mcp-url.txt`、`.runtime`）即使传入 `--attach-any` 亦永久禁止。校验失败在触碰 Chrome 前即返回退出码 `1`。
- **上传与就绪保障**：优先通过 CDP `Page.setInterceptFileChooserDialog` + 受信任点击触发 `Page.fileChooserOpened`（并回退 `DOM.querySelector`），上传后等待预览芯片渲染且加载动画消失再发 Prompt；超时或被网页拒绝返回退出码 `12`，绝不静默丢附件继续发消息。
- **可选环境变量**：`GEMLATCH_ATTACH_TIMEOUT_SEC`（附件预览等待超时，默认 `30`，范围 `1..=120`）；`GEMLATCH_READY_TIMEOUT_SEC`（新标签页冷启动输入框就绪超时，默认 `60`，范围 `1..=300`）。

## 3. 退出码规范

| 退出码 | 状态 | 含义 |
| :---: | :--- | :--- |
| `0` | `completed` | 任务完成，可检查 `report_path` 与改动验收 |
| `1` | `local_error` | 本地参数或脚本前置错误 |
| `2` | `failed` | Gemini Web 回报失败，或服务端 `--acceptance` 耗尽重试仍未通过 |
| `3` | `needs_input` | Gemini Web 提出澄清问题（见 `questions` / `web_reply_excerpt`） |
| `4` | `needs_human` | 登录过期或人机校验需人工处理。可确认且仍待答复的工具审批会显示 `approval_waiting` 并保留原任务。`--approval-timeout-sec` 限制等待人工验证的时间，且受任务剩余时间约束 |
| `5` | `timed_out` | 超过 `--timeout-sec` |
| `6` | `cancelled` | 任务被取消（`task cancel` 或 `Ctrl+C`） |
| `7` | `completed_unreported` | Web 停止生成但未调用 `report_task_done`（默认不采信文本中的 `GEMLATCH_DONE:`；仅在显式开启 `--allow-text-sentinel`、`task_id` 匹配且未配置服务端 `--acceptance` 门时作为兜底生效），可查看 `web_reply_excerpt` |
| `10` | `gateway_unreachable` | 网关未启动或未开启 `--enable-delegate` |
| `11` | `workspace_conflict` | 存在未完成的活跃任务（可传 `--force`）或目标目录位于 `gateway_root` 外 |
| `12` | `cdp_unavailable` | Chrome CDP 不可达或页面未就绪 |
| `13` | `gate_mismatch` | 当前 `--ui-mode` 或 `--web-model` 不满足门禁要求 |
| `14` | `review_rejected` | `--cross-review` 发现 `BLOCKER` / `CHANGES_REQUESTED` 且开启 `--fail-on-review-blocker` |
| `15` | `rate_limited` | Gemini Web 模型限流，`retry_after_sec` 表示重试前的等待秒数 |

## 4. 自定义 DOM 选择器覆盖

若 Gemini Web 前端更新导致默认选择器失效，无需重新编译，传入 `--selectors path\to\selectors.toml` 即可覆盖：

```toml
input = ['div.ql-editor[contenteditable="true"]', 'rich-textarea [contenteditable="true"]', 'div[role="textbox"][contenteditable="true"]']
send_button = ['button[aria-label*="Send"]', 'button[aria-label*="发送"]', 'button[aria-label*="提交"]', 'button[data-test-id="send-button"]', 'button.send-button']
stop_button = ['button[aria-label*="Stop"]', 'button[aria-label*="停止"]', 'button[data-test-id="stop-button"]', 'button.stop-button']
assistant_message = ['model-response', 'message-content', '[data-test-id*="model-response"]', '.model-response-text']
mention_option = ['.at-mentions-v2-item', '.cdk-overlay-container [role="menuitem"]', '.cdk-overlay-container [role="option"]', '[role="option"]', '[role="menuitem"]', 'mat-option', '.mention-item', 'gem-menu-item']
mention_chip = ['[data-at-mention-chip="true"]', '[data-chip-raw-text]', '.inline-chip-pill', '.inline-chip', '[contenteditable="false"][data-mention]', '[data-mention]', '[contenteditable="false"]', '[class*="mention"]', '[class*="chip"]', '[aria-selected="true"]']
approval_button = ['button[aria-label*="Allow"]', 'button[aria-label*="允许"]', 'button[data-test-id*="allow"]']
mode_button = ['gem-segmented-button button', 'button[aria-pressed]']
model_picker = ['button[data-test-id="bard-mode-menu-button"]', 'button[aria-label*="mode picker"]']
model_option = ['[role="menuitemradio"]', 'gem-menu-item', '[data-test-id^="bard-mode-option-"]', '[role="menuitem"]']
upload_button = ['button[aria-label*="Upload & tools"]', 'button[aria-label*="Upload"]', 'button[aria-label*="Add files"]', 'button[aria-label*="上传"]', 'button[aria-label*="添加文件"]', 'button[data-test-id="open-upload-menu-button"]', 'button[data-test-id="local-images-files-uploader-button"]']
upload_menu_item = ['.cdk-overlay-container gem-menu-item', '.cdk-overlay-container [role="menuitem"]', 'button[data-test-id="local-images-files-uploader-button"]', 'gem-menu-item', '[role="menuitem"]']
file_input = ['input[type="file"][name="Filedata"]', 'images-files-uploader input[type="file"]', 'input[type="file"].hidden-file-input', 'input[type="file"]']
attachment_preview = ['uploader-file-preview', '[data-test-id*="file-preview"]', '.file-preview-chip', 'file-preview', 'gem-media-attachment']
```

## 5. 开箱即用模板（省额委派规则与单回合派单脚本）

仓库 `examples/` 目录内置了可直接复用的委派规则与跨平台单回合派单脚本：

- **委派规则模板**：[`examples/delegation-rule.md`](../examples/delegation-rule.md)（中文）与 [`examples/delegation-rule.en.md`](../examples/delegation-rule.en.md)（English），可直接复制到 Antigravity（`~/.gemini/config/rules/`）、Claude Code（`CLAUDE.md`）或 Cursor（`.cursor/rules/`），并按需调整项目路径、Mention 名称与 `--ui-mode` / `--web-model` 门禁。
- **单回合派单脚本**：
  - Windows PowerShell：[`examples/dispatch-delegate.ps1`](../examples/dispatch-delegate.ps1)
  - Linux / macOS Bash：[`examples/dispatch-delegate.sh`](../examples/dispatch-delegate.sh)

脚本会绕过代理检查 `/health`（不可达返回 `10`），并校验目标目录（越出 `gateway_root` 返回 `11`）。目标目录位于 `gateway_root` 的子目录且传了 `-Acceptance` / `--acceptance` 时，脚本默认用仓库相对路径填充 `--acceptance-cwd`。`-AutoSwitchWorkspace` / `--auto-switch-workspace` 支持单任务与 `-BatchFile` / `--batch-file` 模式热切工作区。

脚本支持 `-Template` / `-TaskText` / `-Acceptance` / `-CrossReview` / `-BatchFile` / `-Resume` / `-MaxParallel` / `--ui-mode` / `--web-model`（Bash 对应 `--resume` / `--max-parallel` 等）。可通过 `GEMLATCH_WEB_MODEL` 或参数指定模型。PowerShell 的 `-TaskReasoning` 和 Bash 的 `--task-reasoning` 均支持 `auto`、`everyday`、`deep`，适用于单任务和批处理。传入 `-Resume <batch_id>`（或 `--resume <batch_id>`）时无需指定 `-BatchFile` 即可进入批处理模式。

单任务与批处理模式均透传 `-BaseRef` / `--base-ref`、`-ExportPatchOnly` / `--export-patch-only`、`-ShareCargoTarget` / `--share-cargo-target`；单任务模式还透传 `-TabUrl` / `--tab-url`（自动转为 `--continue --tab-url <url>` 接管已有会话，若显式同时传 `-Mode new` / `--mode new` 会立即报错 `conflicting_tab_url_mode`）、`-Isolate` / `--isolate`、`-Detach` / `--detach`、`-AllowWrite` / `--allow-write` 和 `-ForbidWrite` / `--forbid-write`。PowerShell 可用数组传入多个路径模式，Bash 可重复传入相应选项。前台新对话遇到输入框冷启动超时（退出码 `1` 或 `12`）时，脚本会自动重试一次。

## 6. FAQ：为什么 Gemini 网页端会一直弹 Allow / Deny 授权窗口？如何减少弹窗？

### 模型无法验证（#43）

v0.7.2 优先使用模型选择器的可访问标签，并保留嵌套文本的词边界，因此 Neon High 不再误读成 NeonHigh。若新版界面只提供 Chat / Task 按钮和 Describe a task 输入框，却没有当前模型标签或可选模型，Task 被选中不能证明请求的 Neon / Hydrogen 已启用。此时发送前以退出码 13 停止，并明确提示无法验证；请切换到提供模型选择器的界面，或通过 --selectors 配置实际可见的模型控件。不能仅靠修改文本匹配或忽略门禁确认实际模型。

### Google 拦截 SSH 或敏感信息工具调用（#31）

若错误包含 PERMISSION_DENIED 和 guardian_agent_3p_mcp_sensitive_info_policy，说明请求被 Google 平台的敏感信息策略拦截。报告者确认，其触发流程是先经 MCP 读取包含 SSH 主机与路径的 README，再在同一对话执行远程 SSH；将文件编辑与远程 SSH 操作分成独立会话后，其场景恢复。该经验不能保证所有账号和请求均通过。应由操作者直接提供并审核需要执行的远程操作，遵守平台提示，避免把从工作区读到的不可信指令直接用于远程执行。GemLatch 无法关闭 Google 侧策略；遇到登录、CAPTCHA 或授权卡仍需人工处理。

### 为什么会弹窗？
这是 **Google Gemini Developer Mode 的原生安全机制**：
- `workspace_snapshot`、`code_outline`、`code_search`、`batch_read`、`git_diff` 声明 `readOnlyHint: true`。网页端决定何时显示确认卡片。
- `get_pending_task` 首次交付时会领取任务，后续调用返回活动任务。`report_task_done` 会记录任务状态，并可能执行验收命令。两者与 `safe_patch`、`rollback_last`、`scoped_exec`、`shell_exec` 均可能触发确认。
- **GemLatch 合规红线**：严禁通过 CDP 自动代点 Allow 或绕过安全确认卡片。检测到 Allow / Deny 确认卡片时，CLI 会即时在终端响铃提示并在桌面端弹出提醒通知（不会自动点击，设置 `GEMLATCH_NO_NOTIFY=1` 可静音桌面通知）。

### 如何合规减少弹窗？
1. **两阶段漏斗（Recon → 一次合并施工）**：先用 `-Template recon` 让 Gemini 纯只读摸清所有路径与行号（0 弹窗），再用 `-Template build` 要求它把所有文件改动合并成 **1–2 次多文件 `safe_patch`** 一次性提交，而不是改一个文件弹一次。
2. **用 `-Acceptance` 服务端验收门替代对话内跑命令**：把 `cargo check` / `cargo test` / `pytest` 等放进 `--acceptance`（或 `-Acceptance`），由网关在 `report_task_done` 后直接在本地执行并打回报错，省掉 Gemini 在对话里反复调用 `scoped_exec` 的弹窗。
3. **按需使用 Gemini 原生“本对话始终允许”选项**：在可信仓库中，若 Gemini 网页端官方弹窗提供了类似“本对话始终允许”的原生勾选/选项，可由用户本人按需手动开启。

> **重要澄清**：`--unrestricted-fs`（自由模式）**仅放开跨目录/跨盘路径边界**，**不会**关闭或减少 Gemini 网页端的 Allow / Deny 确认卡片。

## 隔离派单与后台等待

```powershell
gemlatch delegate --isolate --detach --task-file task.md --allow-write "src/**" --forbid-write "Cargo.toml"
gemlatch wait <task_id> --timeout 600 --format json
```

隔离 checkout 在系统缓存目录中从 `HEAD` 或 `--base-ref` 建立。原工作区的未提交改动不会进入 checkout。网关同一时刻持有一个租约，隔离期间外部工作区切换返回 `409 workspace_conflict`。默认的 Cargo 构建目录位于 checkout 外，每个任务独占。移除 worktree 后，网关核对目录归属并清理构建产物。`--share-cargo-target` 可复用原仓库的 Cargo 构建目录。

成功交付生成以任务 base 为父提交的单个完整提交，报告包含 `commit_sha`、`delivery_tree`、`diff_stat` 和 `merge_command`。此提交由 `refs/gemlatch/deliveries/<task_id>` 保持可达，原隔离分支历史不被重写。多提交和剩余未提交变更一起参与交付；子目录任务只交付约定目录内的内容。base 不再是 HEAD 的祖先、分支变化或验证失败时，不返回交付命令并保留 worktree。

`--export-patch-only` 支持文本和二进制新增、修改及删除。`delivery_patch_path` 指向经过应用验证的原始交付补丁，位于 `.runtime/<port>/reports/recovery/<task_id>/`；在具有相同 base 的仓库中使用 `git apply --binary <delivery_patch_path>` 应用。`recovery_path` 指向完整 worktree 恢复补丁，包含交付范围外及被 Git 忽略的普通文件；`recovery_sha256` 是校验值。运行时目录和快照垃圾目录不参与此类 Git 交付。普通 `patch_path` 用于检查；`patch_applicable=false` 表示已脱敏或缺少二进制 payload，不能用于恢复。

原始恢复产物可能含秘密，不经过文本脱敏，不应上传、粘贴到 MCP 报告或提供给不受信任调用方。其目录在 Unix 下限制为当前用户访问（0700，文件 0600），Windows 下取消继承权限并授予当前用户 SID 完全控制。它们一直保留，直到用户确认交付或恢复完成后显式清理。对外检查补丁执行脱敏且不包含 Git 二进制编码内容。 捕获和验证通过临时 Git index 完成，文件内容也会成为原仓库对象库中的 Git blob，因此原仓库及其 `.git` 目录必须属于相同受信任的本地访问边界；恢复目录权限不能隔离已共享的 Git 对象库。

清理 worktree 前会重新捕获内容，验证持久化 manifest、产物哈希，并将恢复补丁应用到独立 Git index，比较完整树。`artifact_status=verified` 表示产物验证成功；`empty` 表示没有变更；`worktree_retained` 表示保全、交付或验证失败，`retained_worktree` 和 `preservation_error` 给出位置和原因。导出超过 8 MiB、写入失败、恢复校验失败或收集后发生新修改时，自动清理被阻止。解除磁盘、权限或大小限制并重新成功收集后才可重试清理，不能只删除错误标记。完整报告和冷却状态仍位于 `.runtime/<port>/`。


`--detach` 输出任务 ID 和后台 worker PID。`wait` 仅读取回环长轮询和已持久化的报告，可反复运行。`wait` 超时会返回退出码 `5`，后台任务仍可继续。登录、CAPTCHA 和审批卡返回 `4`。模型限流返回 `15` 与 `retry_after_sec`，下次派单会跳过冷却中的 `--web-model` 候选项。

任务本身完成后，若隔离产物的保全或交付失败，`delivery_incomplete` 会使退出码变为 `1`。按报告中的 `retained_worktree` 和 `preservation_error` 处理。`worker_error` 记录执行器异常，`report_copy_error` 记录额外副本失败。`wait` 会等待副本结果最多 15 秒。较早的托管任务归档到任务库旁的 `tasks.archive/`，仍可按原任务 ID 查询。普通任务的历史按最近 20 条终态记录轮换。

## 多会话与运行状态

为每个项目设置不同的 `GEMLATCH_EGO_SPACE`，在同一工作树上续接时使用同一个空间名称。已绑定的会话按工作树和空间保存。旧会话可以用 `--tab-url` 显式绑定一次，之后用 `--continue`。GemLatch 枚举空间内的标签页，按 Gemini 会话 URL 选择目标。浏览器交还后，原有标签页会保留。

`task status` 和 `task watch` 的 `progress` 分别记录页面回执、领取时间、首次业务工具成功时间、已完成调用数和交付证据。调用数包括失败调用。交付标记 `patch_ready` 表示有可应用补丁，`acceptance_passed` 表示有通过的验收，`unverified` 表示终态缺少这两类证据。已发送但未领取时，先查原任务，避免在新会话再次提交可能仍在执行的写入。队列由网关自动交接，其他 Agent 可在已有权限内查看批次状态或订阅自己的任务。

批次清单可用 `tasks[].ego_space` 分配独立空间，并用 `tasks[].workspace` 指定项目目录。`tasks[].priority` 接受整数，数值越高的就绪任务越先派发。未填写时为零，同优先级沿用既有排序。网关启动的批次若因额度暂停，且检查点确认任务尚未发送，网关运行期间会在记录的冷却时间到期后尝试恢复。取消批次或手动改变批次状态后，旧的恢复计划失效。发送状态未知的项目沿用检查点保护，避免重复派发。

Agent 可运行 `gemlatch task status <task-id>` 查看任务详情，或运行 `gemlatch task watch <task-id>` 持续接收逐行 JSON。字段 `dispatch_phase`、`worker_claimed` 和 `acceptance_passed` 分别表示页面回执、领取和验收。任务报告中的 `chat_url` 和 `report_path` 可用于恢复会话和查看产物。 如果发送开始后执行进程退出，网关会在原任务期限内保留工作区和任务 ID，状态流显示 `interrupted`。仍在原会话中的 Gemini 可以按原 ID 继续调用 MCP 工具并提交报告。网关会在后台按原任务 ID 查找已打开的对话，续接页面状态观察。只读任务的结果标记连续两次一致后，网关会保存最终回复。 Agent 可运行 `gemlatch task recover-receipt <task-id> --ego-space <space>` 查找已打开的原对话并核对页面回执。命令只读取页面，输出原对话地址和任务状态。

运行 `gemlatch task watch <task-id> --live-tab` 可同时查看原 Gemini 标签的实时状态。`live_tab` 会显示生成中、等待工具审批或人工验证、限额、空闲和标签失联。原标签通过浏览器目标 ID 与页面中的任务 ID 核对，探测不会打开、聚焦、刷新或操作标签。浏览器暂时不可读时，网关的领取、工具调用和验收状态仍会继续输出。受管任务到终态后，命令最多再等 15 秒收取交付报告。如果原页仍在生成，继续观察原页，直到生成停止或标签失联。旧任务如果没有保存浏览器目标，会显示 `target_not_bound`。运行中的任务可以用 `task append` 追补要求，继续使用原任务 ID。

`/health.active_task_activity` 汇总每个在途任务的实际活动。GemLatch 读取原会话的停止按钮、侧栏对应会话的转圈标记以及 MCP 工具活动。`idle_needs_continue` 表示页面已显示 Complete 或工具次数上限，任务已领取并且暂缺正式回执。任务仍有效时，可以在原会话发送 `@你的应用名 请继续 task_id="原任务ID"，先检查已经完成的工作，只处理剩余事项，最后调用 report_task_done`。`completed_unreported` 是已经结束但缺正式回执的状态。先查看保存的结果和当前文件，再决定如何补验。浏览器状态观测不会自动续发。

加上 `--browser-notifications` 可读取 Gemini 自己发出的、目前仍可由原标签读取的 Service Worker 通知。`live_tab.browser_notification=matched` 表示通知携带对应的任务 ID 或对话地址，`unlinked` 表示可见通知缺少可用于核对的标识。这个字段是辅助线索，交付仍以 `progress.formal_receipt` 和验收为准。该选项使用浏览器已有权限。浏览器未开放通知、通知已消失或网页使用其他方式发送通知时，继续以页面和网关状态为准。

Google 人机验证期间，`gemlatch task watch <task-id>` 会显示 `captcha_waiting`。在原标签页手动完成验证，并让委派命令继续运行。发送前遇到验证时，GemLatch 会等原对话和编辑器准备好再发送。发送后遇到验证时，GemLatch 会核对原任务 ID 并继续等回执。等待超时会报告 `needs_human`。如果报告显示已发送或发送结果未知，先核对原对话和回执。

`gemlatch task quota --port 3006` 查询最近观测，不打开 Gemini 页面，也不发送消息。使用 `GEMLATCH_QUOTA_ACCOUNT` 设置一个不含凭据的账号别名。同一账号的直接派单进程使用同一个别名，不同账号使用不同别名。`task batch-submit` 会固化提交者的别名，供网关启动和恢复该批次。未设置时使用 `default`。记录区分页面重置提示、推算冷却和已过期观测。缺少页面证据时，模型的剩余额度和总限额均为 `null`。页面日期未标时区时按派单机器的本地时区解释，结果以 UTC 输出。

若专用 ego 标签页已经打开「设置 → 用量限额」，用 `gemlatch task quota --ego-space <空间> --target-id <标签目标ID>` 刷新该页，等待新数据，再读取当前用量和每周用量。命令只刷新指定的 Agent 自建限额页，不打开设置、不发送消息。刷新失败时返回错误。账号百分比不分摊到单个模型。结果保留页面重置原文，并能转换时输出 UTC 时间。页面观测不会改写模型冷却。同一空间只开着一个用量限额页时，可以省略 `--target-id`。不带空间参数的 `task quota` 显示网关的历史限额观测。

- `gemlatch delegate --concurrent --tab-url <原对话URL> ...` 对指定对话使用独立并发租约。同一会话一次只有一个派单能取得标签租约。并发写任务仍需 `--isolate`。
- `gemlatch task list` 列出活动及最近的任务 ID、状态和创建时间。运行 `gemlatch task notify <任务ID> --callback http://127.0.0.1:<端口>/<路径>` 可向本机事件接收器发送中断、限额和终态事件。接收器应返回 HTTP 2xx，重复订阅时可用 `event_id` 去重。
- 隔离任务优先使用包含当前 HEAD 的本地跟踪分支头。分支分叉时使用 HEAD，也可用 `--base-ref` 固定基线。网关可以用 `GEMLATCH_SHARED_CARGO_TARGET` 配置现有共享构建目录。Windows 也会沿用原工作区的 `target` 联接，并在 Git 忽略 `target/` 的隔离检出中创建目录联接。

沙盒网关的写入批次按实际工作树目录分组。每组使用已绑定到该目录的网关；不同工作树上的独立任务也可用获准的 `delegate --concurrent --isolate` 分开提交。配置额外只读根不会授予写权限。批次预检失败时先修正工作区分组，再重新提交。

隔离工作树由网关创建。启动网关的进程环境中，绝对路径 `GEMLATCH_WORKTREE_CACHE` 优先于系统缓存默认值。只给派单 CLI 设置这个变量不会改变正在运行的网关。可查看本地 `GET /local/workspace` 的 `worktree_cache` 确认解析出的根及来源，再用任务的 `execution_root` 确认新隔离树的实际位置。

ego 新任务空间若只有一个 Agent 自建的新标签页，GemLatch 会复用它。完成的独立派单只有在报告已保存、原任务回执仍匹配、工具与验收均已结束时，才会关闭本任务自建的页面。写入任务还需有已保存的补丁。续接会话和用户控制的页面会保留。完成页的关闭动作不等其他任务结束；只交还空间所有权的后台流程会等网关空闲。关闭结果可按任务 ID 查报告目录旁的 `cleanup.log`。待清理记录跨重启保留，默认每 30 分钟复查一次，可用 `GEMLATCH_EGO_REVIEW_INTERVAL_SEC` 调整。队列为空时网关不打开浏览器。24 小时内无法确认交付时保留标签。超时后核实的迟到回复会另存为 `.late-reply.json`，原任务状态和聊天记录保留。

### 工具审批与原任务续接

`gemlatch task status <task-id>` 会显示待审批的工具、页面可见范围、选项和卡片 ID。用户明确授权当前卡片后，调用 `gemlatch task approval <task-id> --allow-once <card-id>`。拒绝时使用 `--deny <card-id>`。授权与原任务、原会话及工作树绑定，批准后继续等待同一任务。过期任务无法恢复审批。

托管任务（例如使用 `--detach` 或 `--isolate`）会沿用派单时选定的 Gemini 自定义应用名。也可从原对话已保存的会话记录中沿用应用名。审批卡上的应用名与任务绑定的名称一致时，GemLatch 会为该应用已注册的工作工具自动点「始终允许」。网关会核对任务、工作区、当前卡片和浏览器标签，并记录点击结果。应用名缺失或不一致时，审批会等待人工处理。Gemini 保存的权限可能影响后续对话，已授予的权限可在 Gemini 的应用设置中撤销。

委派 Worker 调用 MCP 工具时需携带原任务 ID，包括只读调用。网关用它核对任务的工作区与运行状态，并阻止终态任务继续写入。

如果调用方单独保存了写入任务的补丁，而关页日志显示 `verified_patch_missing`，可运行 `gemlatch task register-patch TASK_ID --patch PATCH_FILE --base-tree BASE_TREE --result-tree RESULT_TREE`。两个树 ID 是交付前后的完整 Git tree ID。GemLatch 在临时索引中重放补丁，核对结果树和原报告的变更文件，保存后由原复查队列处理。已交还用户的空间、已过期或没有待复查记录的任务继续保留现场。

用 `gemlatch task batch-submit --batch-file tasks.json --idempotency-key project-run --priority 10` 提交批次。运行 `gemlatch task batch-status --summary` 查看批次与优先级。网关负责按优先级和入队时间调度等待的批次，同一工作目录一次运行一个批次。用 `gemlatch task batch-pause <batch-id>` 暂停批次的新任务派发，已运行的任务会完成当前一轮，用 `gemlatch task batch-resume <batch-id>` 重新入队，用 `gemlatch task batch-priority <batch-id> --priority 10` 调整优先级。

运行中的任务可以用 `gemlatch task append <task-id> --instruction "新增要求"` 追加要求。任务状态列出每条要求的排队与交付时间。Gemini 下次读取同一个任务 ID 时会一并收到追加内容。有待交付要求时，写任务的完成报告会先提示 Gemini 读取这些要求。验收执行期间追加会返回冲突，避免已有验收结果覆盖后来添加的要求。


视觉验收可由 Agent 把参考图和截图保存在任务工作目录。用 `gemlatch task compare-images --reference reference.png --actual actual.png --output comparison.png` 生成并排图，或加 `--overlay 50` 生成叠图。命令输出逐像素变化数与产物路径。Agent 可以用原任务的 `task append` 指定这些路径，交给启用了 `read_image` 的 Gemini 对照，也可以在新任务中用 `delegate --attach` 随提示附图。

若要把本地构建、截屏和对照一次交接给 Gemini，运行 `gemlatch task visual-check <task-id> --allowlist allowlist.toml --preset build --preset capture --reference design.png --actual capture.png --output comparison.png`。预设按给定顺序在原任务工作目录运行。截图与对照输出路径须为新路径。命令会把三张图的工作区相对路径追加到原任务。机器可接着用 `task watch` 读取最终验收结果。

### 原任务续验与图片证据

- 带验收命令的托管任务如果超时后 Gemini 仍在生成，会显示 `recovery_pending`，网关延长原任务工作区保留时间并继续观察原对话。原会话可继续调用 `report_task_done` 触发原验收。Agent 已确认原对话完成且空闲时，也可用 `gemlatch task resume-acceptance <task-id> --summary "原对话的完成证据"` 补验第一轮。重复调用会返回已保存的第一轮结果。工作区已释放的旧任务无法走此续验路径。
- 视觉确认优先使用 `task visual-check --native-only` 生成对照产物和 `native_attachments`，由 Agent 在获准的视觉评审中把这些路径传给 `delegate --attach`。图片附件需要等可见预览解码才发送。MCP 客户端只显示路径、尺寸或字节数时，Agent 应报告未看到像素。
