**简体中文** | [English](README.md)

# GemLatch

[![CI](https://github.com/DicSeek/gemlatch/actions/workflows/ci.yml/badge.svg)](https://github.com/DicSeek/gemlatch/actions/workflows/ci.yml)
[![Releases](https://img.shields.io/github/v/release/DicSeek/gemlatch?sort=semver)](https://github.com/DicSeek/gemlatch/releases)
[![License: GPL v3](https://img.shields.io/badge/License-GPLv3-blue.svg)](LICENSE)

**跨文件任务直省 80%–90% 主力额度 · 等待期 `0` Token · 最多 `8` 路并行打工。**

GemLatch 是单文件 Rust MCP 网关（`Streamable HTTP`），0 浏览器插件、沙箱改码、秒级回滚。支持两种用法：
- **直接在 Gemini 使用本地项目**：把 Gemini 网页端直连本地代码库，完成只读分析、改码、校验与回滚。
- **宿主 Agent 委派（可选）**：让 **Claude Code** / **Cursor** / **Codex** / **Antigravity** 通过本机回环 Chrome CDP 将高 Token 的读码、改码与验证闭环异步交给 Gemini 网页端。

<p align="center">
  <img src="docs/images/quota-comparison-zh.png" alt="GemLatch 跨文件任务直省 80%-90% 主力额度对比图" width="820">
</p>
<p align="center">
  <img src="docs/images/demo-2-subagent-split.gif" alt="GemLatch 子代理闭环委派演示" width="820">
</p>

## 使用前提

- **Google 账号**：个人账号语言设为 **English (United States)**，开启 **Gemini Apps Activity / History**，并能打开 [gemini.google.com/devmode](https://gemini.google.com/devmode)（具体入口是否开放取决于 Google 账号与地区）。
- **公网 HTTPS 隧道**：`ngrok`（推荐，免费固定域名）或 `cloudflared`（加入 `PATH`，Windows 也可放解压根目录）。
- **仅委派模式需要（可选）**：使用本机回环 `--remote-debugging-port=9222` 与独立 `--user-data-dir=<目录>` 启动 Chrome（Windows 自动回退 Edge）。

## 三步上手

需要运行 CloakBrowser 无头实例时，参见[浏览器管理说明](examples/README.md#cloakbrowser-manager)。

GemLatch 自动关闭已完成的自建标签时，默认保留 Gemini 历史会话。使用 ego 驱动时，可在委派命令中添加 `--new-chat --delete-chat-on-close`，成果保全并核对原会话后，先删除该单新建的会话再关页。

1. **下载启动网关与 HTTPS 隧道**
   前往 [GitHub Releases](https://github.com/DicSeek/gemlatch/releases) 下载对应平台包，解压到目标项目**之外**的独立目录（Windows 可直接双击 `start.bat`）：
   ```bash
   ./gemlatch --root /path/to/your/project --allowlist ./allowlist.toml --key-file ./secret.key
   # 新开终端暴露公网 HTTPS（推荐 ngrok 固定域名，也支持 cloudflared）：
   ngrok http 127.0.0.1:3006
   ```
   将公网域名与自动生成的密钥（手动运行在 `./secret.key`，Windows 脚本在 `.runtime/secret.key`）拼成 `https://<域名>/mcp/<密钥>`。请把完整 URL 当作密码保管。

2. **绑定 Gemini 网页端 Developer Mode**
   打开 [gemini.google.com/devmode](https://gemini.google.com/devmode)，新建 Custom App，填入 `https://<域名>/mcp/<密钥>`，协议选 `Streamable HTTP` 并保存。

3. **按需选择使用方式**
   - **直接在 Gemini 使用本地项目**：新开对话输入一次 `@<应用名>`（同一会话后续无需重复 `@`），直接让 Gemini 读码或改码；写操作会弹原生 **Allow / Deny** 确认卡。
   - **宿主 Agent 委派（可选）**：加 `--enable-delegate` 重启网关（Windows 双击 `start-delegate.bat`），用 `--remote-debugging-port=9222 --user-data-dir=<目录>` 启动 Chrome（Windows 运行 `.\scripts\start-chrome.ps1`），在 Developer Mode 刷新一次 Custom App 工具列表，再执行：
     ```bash
     gemlatch install-rule --agent claude --mention "YOUR_APP_NAME"
     ```
     （同样支持 `antigravity` / `cursor` / `codex`），随后在主 Agent **新开对话**即可生效。

### 首次只读验收示例

先用 `doctor` 确认本地网关与隧道正常：
```bash
gemlatch doctor --port 3006 --skip-cdp
# 若启用了委派模式：
gemlatch doctor --port 3006 --cdp-port 9222
```
随后在 Gemini 网页端新开对话，发送一条纯只读测试：
```text
@<应用名> 请只用 workspace_snapshot 和 batch_read 概括当前仓库的顶层目录结构和 README 要点，不要修改任何文件。
```
正常情况下会直接返回真实仓库内容，且不会弹出写入授权卡。

## 交给 Agent：安装、配置与更新

可直接把下面这段任务交给 AI 编程 Agent，它会按本节与 [docs/setup.md](docs/setup.md) 执行：

```text
请按 GemLatch 仓库 README.zh-CN.md 的「交给 Agent：安装、配置与更新」章节（必要时参考 docs/setup.md）在本机安装、配置或安全更新 GemLatch。
要求：
1. 识别本机系统与架构，检查 https://github.com/DicSeek/gemlatch/releases（不要假定未发布版本已成功），下载对应压缩包与 SHA256SUMS.txt，校验 SHA-256 后再解压。
2. 将 GemLatch 放在目标项目之外的独立目录，保持最小权限默认配置（allow_shell_exec = false、enable_delegate = false）。开启更高权限开关、写入宿主规则或覆盖自定义 allowlist.toml 前必须先征得我明确同意。
3. 若为更新：先识别现有安装，等待进行中的任务/调用/租约自然结束（禁止强杀正在运行的任务），备份可执行文件与实际 allowlist.toml，保留运行数据、密钥、隧道、Chrome 配置目录与现有对话，替换后校验 --version 与 doctor，失败则回滚。
4. 禁止输出密钥或完整 /mcp/<key> URL；Google 登录、验证码/2FA、Developer Mode 绑定及 Allow/Deny 确认卡一律暂停交给我亲自处理。
```

### 1. 平台架构与 `SHA256SUMS.txt` 校验

发布包位于 [GitHub Releases](https://github.com/DicSeek/gemlatch/releases)（构建流水线见 [GitHub Actions](https://github.com/DicSeek/gemlatch/actions)）：

| 平台 | 架构 | 发布包命名 | 包含入口 |
|---|---|---|---|
| Windows | `x86_64` | `gemlatch-<tag>-windows-x86_64.zip` | `gemlatch.exe`、`start.bat`、`start-delegate.bat`、`scripts/*.ps1`、`allowlist.toml` |
| Linux | `x86_64`（musl 静态） | `gemlatch-<tag>-linux-x86_64.tar.gz` | `gemlatch`、`allowlist.toml` |
| macOS | `aarch64`（Apple Silicon） | `gemlatch-<tag>-macos-aarch64.tar.gz` | `gemlatch`、`allowlist.toml` |

同时下载压缩包与 `SHA256SUMS.txt`，解压前校验摘要：
```bash
# Linux
sha256sum -c SHA256SUMS.txt --ignore-missing
# macOS（将输出与 SHA256SUMS.txt 比对）
shasum -a 256 "gemlatch-<tag>-macos-aarch64.tar.gz"
```
```powershell
# Windows（将输出与 SHA256SUMS.txt 核对）
Get-FileHash ".\gemlatch-<tag>-windows-x86_64.zip" -Algorithm SHA256
```

### 2. 独立目录、最小权限配置与检查

- 解压到目标项目**之外**的独立目录（如 `<install-dir>`）。若 `--allowlist` 位于 `--root` 内，网关会主动拒绝启动。
- 保持默认 [allowlist.toml](allowlist.toml) 的最小权限配置（`allow_shell_exec = false`、`enable_delegate = false`、仅内置只读校验预设并启用脱敏），未经用户明确同意不开启 `--enable-delegate`、`--enable-shell-exec`、`--enable-web-lead` 或 `--unrestricted-fs`。
- 启动回环网关（`127.0.0.1:3006`）与隧道（`ngrok` 或 `cloudflared`）。**不要**在终端或对话中打印 `secret.key`、`lead.key` 或完整 `/mcp/<key>` URL，仅告知本地文件路径由用户自行在 `gemini.google.com/devmode` 绑定。
- 安装后执行版本与健康检查：
  ```bash
  gemlatch --version
  gemlatch doctor --port 3006 --skip-cdp
  ```
  （启用委派模式时改用 `gemlatch doctor --port 3006 --cdp-port 9222`。）

### 3. 安全更新与回滚

1. **识别现有安装**：定位当前 `gemlatch` 可执行文件、实际使用的 `allowlist.toml`、密钥路径（`./secret.key` 或 `.runtime/secret.key`），并记录 `gemlatch --version`。
2. **等待空闲**：替换前确认没有进行中的任务、工具调用或隔离/CDP 租约：
   ```bash
   curl http://127.0.0.1:3006/health
   gemlatch task batch-status --summary --port 3006
   ```
   确认 `active_task_ids` 和 `active_leases` 为空，`in_flight_calls` 为零。暂停新派单，等当前任务自然结束。
3. **备份**：将旧版 `gemlatch`（`gemlatch.exe`）与当前生效的 `allowlist.toml` 备份到单独目录。
4. **保留状态**：原样保留 `.runtime/`（`secret.key`、`lead.key`、`ngrok-domain.txt`、`last-workspace.txt`、批次断点）、独立密钥文件、`.mcp-trash/`、隧道配置、Chrome `--user-data-dir` 与已有 Gemini 对话。
5. **替换并验证**：核验新版 `SHA256SUMS.txt`，待网关空闲并正常停机后替换可执行文件（以及未自定义的随包脚本），按原参数重启并验证：
   ```bash
   gemlatch --version
   gemlatch doctor --port 3006 --skip-cdp
   ```
   若跨版本涉及工具 schema 变更（如 `v0.7.x` 升至 `v0.8.x`），提醒用户在 Developer Mode 刷新一次 Custom App。
6. **失败回滚**：若启动、`--version` 或 `doctor` 异常，立刻恢复备份的旧版可执行文件与 `allowlist.toml`，重启后重跑 `gemlatch doctor` 确认恢复。

### 4. 需用户亲自处理与明确审批的事项

以下事项由用户处理：
- Google 账号登录、二次验证与验证码（CAPTCHA）。
- 设置账号语言为 English (US) 以及在 [gemini.google.com/devmode](https://gemini.google.com/devmode) 绑定或刷新 Custom App。
- 核对每张写入授权卡上的工具和范围。托管任务可用 `gemlatch task status TASK_ID` 查看卡片。用户明确同意后运行 `gemlatch task approval TASK_ID --allow-once CARD_ID`，明确拒绝则用 `--deny CARD_ID`。随后继续等待原任务。

以下变更必须先获得用户明确审批：
- 开启 `--enable-shell-exec`、`--enable-delegate`、`--enable-web-lead` 或 `--unrestricted-fs`。
- 执行 `gemlatch install-rule` 写入宿主规则，或覆盖用户修改过的 `allowlist.toml`。

## 监听原标签和 Windows 通知

运行 `gemlatch task watch TASK_ID --live-tab --browser-notifications` 查看原会话。Windows 上安装并授权[通知监听 CLI](packaging/windows-notifications/README.md)后，使用 `gemlatch-notify.exe` 执行同一命令，便可同时查看与原任务匹配的系统通知。任务交付仍以网关回执为准。

## 用 Git 提交交付隔离任务

```bash
gemlatch delegate --isolate --commit-title "fix(ui): 修复列表滚动" --prompt "修复列表滚动并运行相关测试。"
```

任务报告会返回 `commit_sha`。调用者可用它检出、验收或挑选提交。GemLatch 会保留 `refs/gemlatch/deliveries/TASK_ID` 引用。小G 自己提交时，从指定基点创建一条提交并使用指定标题。如果小G只修改了隔离工作树，GemLatch 会在验收通过后创建提交。验收失败或发现意外文件时保留工作树。批次可在每个隔离写任务中分别设置 `commit_title`。

## 常见失败定位

| 现象 | 常见原因与处理 |
|---|---|
| 看不到 `</> Developer Mode` | 检查个人 Google 账号语言是否为 **English (United States)**、已开启 Gemini Apps Activity 并刷新页面（开放范围仍以 Google 为准）。 |
| 工具数量不对或缺少 `task_id` | 在 Developer Mode 刷新并重新保存 Custom App；跑 `gemlatch doctor --port 3006 --skip-cdp`（Windows 可跑 `.\scripts\verify-public.ps1 -FullSmoke`）。 |
| 网关拒绝启动（`allowlist` 报错） | 将 `allowlist.toml` 与 `secret.key` 移出 `--root`，放在 GemLatch 独立目录。 |
| 隧道 `HTTP 429` 或 `cloudflared` 冲突 | 改用 `ngrok` 免费固定域名；若用 Quick Tunnel，排查 `~/.cloudflared/config.yml` 冲突或加 `-TunnelProtocol http2`。 |
| Chrome 136+ 无法连接 CDP `9222` | 必须指定独立 `--user-data-dir=<目录>`（默认目录会忽略调试端口）并登录一次 Gemini，用 `gemlatch task probe-cdp --cdp-port 9222` 核验。 |
| 委派停在登录 / 验证码 / 授权卡 | 登录和验证在浏览器中处理。托管任务的工具授权按上面的一次性审批流程走。 |

## 深入文档

| 文档 | 内容 |
|---|---|
| [docs/setup.md](docs/setup.md) | 完整前提条件、Windows 脚本、ngrok/cloudflared 配置、源码编译、Codex MCP 与排障 |
| [docs/delegate-guide.md](docs/delegate-guide.md) | Chrome 136 CDP、Swarm 蜂群（`--concurrent` 与 DAG 批次）、Web Lead 双主控、`--attach`、退出码与授权卡 FAQ |
| [docs/reference.md](docs/reference.md) | 架构原理、完整工具与三角色权限矩阵、`allowlist.toml`、密钥脱敏、CAS 与恢复策略 |
| [examples/README.md](examples/README.md) | 多语言 `allowlist` 模板、宿主 Agent 委派规则与派单脚本 |
| [CHANGELOG.md](CHANGELOG.md) | 版本更新日志与升级说明（[Releases](https://github.com/DicSeek/gemlatch/releases) · [Actions](https://github.com/DicSeek/gemlatch/actions)） |

## 参与贡献

欢迎在 [DicSeek/gemlatch](https://github.com/DicSeek/gemlatch) 提交 Issue 与 Pull Request。提交前请本地通过 `cargo fmt --all -- --check`、`cargo clippy --workspace --all-targets -- -D warnings` 与 `cargo test --workspace`，并保留 [LICENSE](LICENSE) 与 [NOTICE](NOTICE)。

## 开源协议与版权

本项目基于 GNU GPLv3（`GPL-3.0-only`）开源，详见 [LICENSE](LICENSE)。`v0.5.1` 及之前贡献的原始 MIT 版权声明保留于 [NOTICE](NOTICE)。
