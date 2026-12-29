# GemLatch v0.8.3

## 简体中文

本次更新修复了两个 Gemini Web 兼容性问题。

- **应用选择（#68、#69）**　在使用 Lexical 编辑器的页面上，点击应用后可能仍报 `stage=chip_not_confirmed`。现在会核对编辑器内加粗的完整 `@应用名`，普通输入的同名文字不会被当作已选中。
- **登录检查（#65）**　访客页面也可能显示输入框。`gemlatch doctor` 现在会检查 Google 页眉中的登录链接，减少误报。派单逻辑不变。

使用默认选择器的用户直接升级即可。如果你在 `selectors.toml` 中覆盖了 `mention_chip`，可删除这一项以恢复默认值，或参照[委派指南](https://github.com/DicSeek/gemlatch/blob/v0.8.3/docs/delegate-guide.md)更新列表。

请下载对应平台的压缩包，解压前使用 `SHA256SUMS.txt` 校验。

## English

- **App selection (#68, #69)** — Fixes `stage=chip_not_confirmed` after selecting an app in Gemini’s Lexical editor. The check requires the exact bold @name inside the editor. Plain typed text remains unconfirmed.
- **Login check (#65)** — `gemlatch doctor` now checks for the sign-in link in the Google header when a guest page shows a composer. Dispatch behavior is unchanged.

The new selector is enabled by default. If you override `mention_chip` in `selectors.toml`, remove that override to inherit the defaults or update it using the [guide](https://github.com/DicSeek/gemlatch/blob/v0.8.3/docs/delegate-guide.md).

Verify the archive for your platform against `SHA256SUMS.txt` before extracting.

Thanks to @bazhand for the login fix and @eliaukilig for the Lexical DOM report.

[Changelog](https://github.com/DicSeek/gemlatch/blob/v0.8.3/CHANGELOG.md) · [Compare with v0.8.2](https://github.com/DicSeek/gemlatch/compare/v0.8.2...v0.8.3)
