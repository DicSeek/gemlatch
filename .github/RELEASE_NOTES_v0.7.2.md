# GemLatch v0.7.2

## 简体中文

修复 v0.7.1 发布后收到的启动、后台回复和模型识别问题。

- **Windows 启动超时（#42）**：健康检查正确计算全部六个委派与批次工具，默认委派模式的 14 个工具可通过检查。E2E 诊断同步修复。
- **后台标签页漏读（#41）**：读取最新回复节点，即使旧回复可见而最新回复为零尺寸。innerText 为空或缺少完整结果结束标记时，读取已经完整的 textContent。页面探测与最终提取共用实现。
- **Neon High 识别（#43）**：优先读取可访问的当前模型标签，并保留嵌套文本节点间的空格，避免误读为 NeonHigh。
- **Task 界面无模型证据（#43）**：发送前以退出码 13 停止并提示如何恢复模型选择器或配置选择器。Task 已选中不能证明 Neon 已启用。
- 新增后台回复、模型标签、无模型证据和 Windows 工具数回归测试；打包后检查实际解压出的启动脚本。
- **SSH 风控（#31）**：补充报告者确认的会话隔离处理方式；Google 侧策略仍由平台控制。

#34、#35、#36 的授权注解、mention 草稿与长对话修复继续包含在本版本。下载后请校验 SHA256SUMS.txt；升级后建议刷新并重新保存 Custom MCP App。

## English

- Fix Windows delegate startup and diagnostics rejecting the correct count of 14 tools (#42).
- Read the latest background reply and recover complete nonce results from textContent when innerText is empty or incomplete. Share the reader across page probes and final extraction (#41).
- Prefer accessible current-model labels and preserve nested label word boundaries, fixing Neon High detection (#43).
- Explain unverifiable models before sending when the Task composer exposes no model evidence; retain exit code 13 and require a verifiable model picker (#43).
- Add regression coverage and check the startup script extracted from the final Windows archive.
- Document the reporter-confirmed Google sensitive-information policy limitation and separate-session guidance (#31).

Includes the v0.7.1 fixes for #34, #35 and #36. Verify downloads against SHA256SUMS.txt and refresh your Custom MCP App after upgrading.
