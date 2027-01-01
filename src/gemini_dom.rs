//! Gemini Web DOM adapter layer, decoupled from raw CDP transport.
//! Supports external TOML selector overrides so UI updates need no recompilation.
use std::fs;
use std::path::{Path, PathBuf};
use std::time::Duration;

use serde::{Deserialize, Serialize};
use thiserror::Error;

use crate::cdp::{CdpClient, CdpError, CdpTarget};
use crate::delegate::{gemini_tab_urls_match, is_specific_gemini_chat_url};
use crate::task_bus::{ReportStatus, result_delimiters};

#[derive(Debug, Error)]
pub enum DomError {
    #[error("CDP error: {0}")]
    Cdp(#[from] CdpError),
    #[error("failed to load selectors TOML: {0}")]
    Selectors(String),
    #[error("Gemini Web input box not found or not ready")]
    InputNotFound,
    #[error("Gemini Web could not confirm selection of @{0}")]
    MentionNotSelected(String),
    #[error("Gemini Web submission is unconfirmed. Check the conversation before retrying.")]
    SendFailed,
    #[error("Gemini Web dispatch blocked before sending: {0}")]
    DispatchBlocked(&'static str),
    #[error("Gemini Web is showing an Allow/Deny approval card.")]
    ApprovalRequired {
        url: String,
        last_reply_preview: String,
    },
    #[error("failed to enforce Gemini Web UI mode '{expected}' (observed: {observed:?})")]
    UiModeMismatch {
        expected: String,
        observed: Option<String>,
    },
    #[error("failed to enforce Gemini Web model '{expected}' (observed: {observed:?})")]
    ModelMismatch {
        expected: String,
        observed: Option<String>,
    },
    #[error(
        "failed to select any requested Gemini Web model {requested:?} (available: {available:?}, observed: {observed:?})"
    )]
    ModelCandidatesMismatch {
        requested: Vec<String>,
        available: Vec<String>,
        observed: Option<String>,
    },
    #[error(
        "cannot verify requested Gemini Web model {requested:?}: this layout exposes no current-model label or selectable model options (UI mode: {ui_mode:?}). Task mode alone does not prove the model. Open a layout with a model picker or provide --selectors for visible model controls; no prompt was sent."
    )]
    ModelUnverifiable {
        requested: Vec<String>,
        ui_mode: Option<String>,
    },
    #[error("failed to attach files in Gemini Web: {0}")]
    AttachmentFailed(String),
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(default)]
pub struct DomSelectors {
    pub input: Vec<String>,
    pub send_button: Vec<String>,
    pub stop_button: Vec<String>,
    pub assistant_message: Vec<String>,
    pub mention_option: Vec<String>,
    pub mention_chip: Vec<String>,
    pub approval_button: Vec<String>,
    pub mode_button: Vec<String>,
    pub model_picker: Vec<String>,
    pub model_option: Vec<String>,
    pub upload_button: Vec<String>,
    pub upload_menu_item: Vec<String>,
    pub file_input: Vec<String>,
    pub attachment_preview: Vec<String>,
}

impl Default for DomSelectors {
    fn default() -> Self {
        Self {
            input: vec![
                "div.ql-editor[contenteditable=\"true\"]".into(),
                "rich-textarea [contenteditable=\"true\"]".into(),
                "div[role=\"textbox\"][contenteditable=\"true\"]".into(),
            ],
            send_button: vec![
                "button[aria-label=\"Send message\"]".into(),
                "button[aria-label=\"Send\"]".into(),
                "button[aria-label=\"发送消息\"]".into(),
                "button[aria-label=\"发送\"]".into(),
                "button[aria-label=\"提交\"]".into(),
                "button[data-test-id=\"send-button\"]".into(),
                "button.send-button".into(),
            ],
            stop_button: vec![
                "button[aria-label*=\"Stop\"]".into(),
                "button[aria-label*=\"停止\"]".into(),
                "button[data-test-id=\"stop-button\"]".into(),
                "button.stop-button".into(),
            ],
            assistant_message: vec![
                "message-content".into(),
                "[data-test-id=\"message-content\"]".into(),
                ".model-response-text".into(),
                "model-response".into(),
                "[data-test-id*=\"model-response\"]".into(),
            ],
            mention_option: vec![
                ".at-mentions-v2-item".into(),
                ".cdk-overlay-container [role=\"menuitem\"]".into(),
                ".cdk-overlay-container [role=\"option\"]".into(),
                "[role=\"option\"]".into(),
                "[role=\"menuitem\"]".into(),
                "mat-option".into(),
                ".mention-item".into(),
                "gem-menu-item".into(),
            ],
            mention_chip: vec![
                "[data-lexical-editor=\"true\"] strong[data-lexical-text=\"true\"]".into(),
                "[data-at-mention-chip=\"true\"]".into(),
                "[data-chip-raw-text]".into(),
                ".inline-chip-pill".into(),
                ".inline-chip".into(),
                "[contenteditable=\"false\"][data-mention]".into(),
                "[data-mention]".into(),
                "[contenteditable=\"false\"]".into(),
                "[class*=\"mention\"]".into(),
                "[class*=\"chip\"]".into(),
                "[aria-selected=\"true\"]".into(),
            ],
            approval_button: vec![
                "button[aria-label*=\"Allow\"]".into(),
                "button[aria-label*=\"允许\"]".into(),
                "button[data-test-id*=\"allow\"]".into(),
            ],
            mode_button: vec![
                "gem-segmented-button button".into(),
                "button[aria-pressed]".into(),
            ],
            model_picker: vec![
                "button[data-test-id=\"bard-mode-menu-button\"]".into(),
                "button[aria-label*=\"mode picker\"]".into(),
                "button[aria-label*=\"模式选择器\"]".into(),
                "button[aria-label*=\"模式选择\"]".into(),
                "button[aria-label*=\"模型选择\"]".into(),
            ],
            model_option: vec![
                "[role=\"menuitemradio\"]".into(),
                "gem-menu-item".into(),
                "[data-test-id^=\"bard-mode-option-\"]".into(),
                "[role=\"menuitem\"]".into(),
            ],
            upload_button: vec![
                "button[aria-label*=\"Upload & tools\"]".into(),
                "button[aria-label*=\"Upload\"]".into(),
                "button[aria-label*=\"Add files\"]".into(),
                "button[aria-label*=\"上传\"]".into(),
                "button[aria-label*=\"添加文件\"]".into(),
                "button[data-test-id=\"open-upload-menu-button\"]".into(),
                "button[data-test-id=\"local-images-files-uploader-button\"]".into(),
            ],
            upload_menu_item: vec![
                ".cdk-overlay-container gem-menu-item".into(),
                ".cdk-overlay-container [role=\"menuitem\"]".into(),
                "button[data-test-id=\"local-images-files-uploader-button\"]".into(),
                "gem-menu-item".into(),
                "[role=\"menuitem\"]".into(),
            ],
            file_input: vec![
                "input[type=\"file\"][name=\"Filedata\"]".into(),
                "images-files-uploader input[type=\"file\"]".into(),
                "input[type=\"file\"].hidden-file-input".into(),
                "input[type=\"file\"]".into(),
            ],
            attachment_preview: vec![
                "uploader-file-preview".into(),
                "[data-test-id*=\"file-preview\"]".into(),
                ".file-preview-chip".into(),
                "file-preview".into(),
                "gem-media-attachment".into(),
            ],
        }
    }
}

impl DomSelectors {
    pub fn load_optional(path: Option<&Path>) -> Result<Self, DomError> {
        let Some(path) = path else {
            return Ok(Self::default());
        };
        let raw = fs::read_to_string(path)
            .map_err(|e| DomError::Selectors(format!("{}: {e}", path.display())))?;
        toml::from_str(&raw).map_err(|e| DomError::Selectors(e.to_string()))
    }
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct PageProbe {
    pub url: String,
    #[serde(default)]
    pub page_lang: Option<String>,
    #[serde(default)]
    pub ready_state: String,
    pub logged_in: bool,
    pub login_redirect: bool,
    #[serde(default, alias = "captcha_or_rate_limit")]
    pub captcha_required: bool,
    #[serde(default)]
    pub rate_limited: bool,
    pub retry_after_sec: Option<u64>,
    pub input_ready: bool,
    /// Whether the visible input box holds no draft text.
    #[serde(default)]
    pub input_empty: bool,
    pub send_enabled: bool,
    pub generating: bool,
    #[serde(default)]
    pub connecting_to_app: Option<String>,
    pub approval_card_visible: bool,
    #[serde(default)]
    pub user_message_count: usize,
    #[serde(default)]
    pub last_user_task_id: Option<String>,
    pub reply_count: usize,
    pub last_reply_len: usize,
    #[serde(default)]
    pub last_reply_fingerprint: u32,
    pub last_reply_preview: String,
    #[serde(default)]
    pub ui_mode: Option<String>,
    #[serde(default)]
    pub web_model: Option<String>,
}

#[derive(Clone, Debug, Deserialize)]
pub struct SentinelDone {
    #[serde(default)]
    pub task_id: Option<String>,
    pub status: ReportStatus,
    pub summary: String,
    #[serde(default)]
    pub changed_files: Vec<String>,
    #[serde(default)]
    pub verification: Option<String>,
    #[serde(default)]
    pub blockers: Vec<String>,
    #[serde(default)]
    pub questions: Vec<String>,
    #[serde(default)]
    pub risk_points: Vec<String>,
}

pub fn parse_sentinel(reply_text: &str) -> Option<SentinelDone> {
    let mut fence: Option<&str> = None;
    let mut last_match = None;
    for line in reply_text.lines() {
        let trimmed = line.trim();
        if let Some(open) = fence {
            if trimmed.starts_with(open) {
                fence = None;
            }
            continue;
        }
        if trimmed.starts_with("```") {
            fence = Some("```");
            continue;
        }
        if trimmed.starts_with("~~~") {
            fence = Some("~~~");
            continue;
        }
        if let Some(json_part) = trimmed.strip_prefix("GEMLATCH_DONE:")
            && let Ok(parsed) = serde_json::from_str::<SentinelDone>(json_part.trim())
        {
            last_match = Some(parsed);
        }
    }
    last_match
}

pub(crate) fn extract_nonce_result<'a>(reply: &'a str, nonce: &str) -> Option<&'a str> {
    let (open, close) = result_delimiters(nonce);
    let (before, after_open) = reply.split_once(&open)?;
    let (result, after) = after_open.split_once(&close)?;
    let result = result.trim();
    if result.is_empty()
        || before.contains(&close)
        || result.contains(&open)
        || after.contains(&open)
        || after.contains(&close)
    {
        return None;
    }
    Some(result)
}

const VISIBILITY_HELPER: &str = r#"const isVis = (el) => {
    if (!el) return false;
    const r = el.getBoundingClientRect();
    const s = getComputedStyle(el);
    return r.width > 0 && r.height > 0 && s.visibility !== 'hidden' && s.display !== 'none';
};"#;
const PROBE_HELPERS: &str = include_str!("gemini_probe.js");

fn mention_probe_helpers() -> &'static str {
    PROBE_HELPERS
        .split_once("// === MENTION_HELPERS_START ===")
        .map(|(_, tail)| tail)
        .unwrap_or(PROBE_HELPERS)
}

pub async fn probe_page(cdp: &CdpClient, selectors: &DomSelectors) -> Result<PageProbe, DomError> {
    Ok(probe_page_inner(cdp, selectors, false).await?.0)
}

pub(crate) async fn probe_page_with_reply(
    cdp: &CdpClient,
    selectors: &DomSelectors,
) -> Result<(PageProbe, String), DomError> {
    probe_page_inner(cdp, selectors, true).await
}

async fn probe_page_inner(
    cdp: &CdpClient,
    selectors: &DomSelectors,
    include_reply: bool,
) -> Result<(PageProbe, String), DomError> {
    let sel_json = serde_json::to_string(selectors).unwrap_or_else(|_| "{}".into());
    let full_reply = if include_reply { "lastText" } else { "null" };
    let script = format!(
        r#"(() => {{
            {VISIBILITY_HELPER}
            {PROBE_HELPERS}
            const sel = {sel_json};
            const firstVis = (list) => {{
                for (const q of list || []) {{
                    for (const n of document.querySelectorAll(q)) {{ if (isVis(n)) return n; }}
                }}
                return null;
            }};
            const url = location.href || '';
            const lowerUrl = url.toLowerCase();
            const loginRedirect = lowerUrl.includes('accounts.google.com') || lowerUrl.includes('servicelogin');
            const hasCaptchaFrame = !!document.querySelector('iframe[src*="recaptcha"],iframe[src*="hcaptcha"],iframe[src*="challenges.cloudflare.com"]');
            const isSorryUrl = lowerUrl.includes('/sorry/');
            const alertNodes = Array.from(document.querySelectorAll('[role="alert"],[role="dialog"],snack-bar-container,.captcha-container'))
                .filter(n => isVis(n) && !n.closest('model-response,message-content,user-query'));
            const alertText = alertNodes.map(n => (n.innerText || '').toLowerCase()).join(' ');
            const captcha = isSorryUrl || hasCaptchaFrame || /unusual traffic|verify (?:that )?you are human|人机验证/.test(alertText);
            const rateLimited = /too many requests|rate[- ]limit|usage limit|reached (?:your|the) .*limit|limit for .* reached|请求过于频繁|超出.{{0,12}}(?:限额|限制)|达到.{{0,12}}(?:上限|限额)/.test(alertText);
            let retryAfter = 0;
            if (rateLimited) {{
                const timing = alertText.match(/(?:try again in|retry (?:in|after)|wait|请等待|后重试)\s*(.*)/)?.[1] || alertText;
                for (const match of timing.matchAll(/(\d+)\s*(hours?|hrs?|h\b|minutes?|mins?|m\b|seconds?|secs?|s\b|小时|分钟|分|秒)/g)) {{
                    const unit = match[2];
                    retryAfter += Number(match[1]) * (/^h|小时/.test(unit) ? 3600 : /^m|分/.test(unit) ? 60 : 1);
                }}
                if (!retryAfter) {{
                    const clock = timing.match(/\b(\d+):(\d\d)(?::(\d\d))?\b/);
                    if (clock) retryAfter = clock[3]
                        ? Number(clock[1]) * 3600 + Number(clock[2]) * 60 + Number(clock[3])
                        : Number(clock[1]) * 60 + Number(clock[2]);
                }}
            }}
            const input = firstVis(sel.input);
            // Guests get a composer too. The link in Google's header bar can be zero-size.
            const guest = !!document.querySelector('#gb a[href^="https://accounts.google.com/ServiceLogin"]');
            const sendBtn = firstVis(sel.send_button);
            const sendEnabled = !!(sendBtn && !sendBtn.disabled && sendBtn.getAttribute('aria-disabled') !== 'true');
            const stopBtn = firstVis(sel.stop_button);
            const connectingToApp = stopBtn ? detectConnectingApp(document, isVis) : null;
            const approvalVisible = hasVisibleApprovalCard(document, sel.approval_button || [], isVis);
            // When the Chrome window is minimized or hidden, the latest `div.markdown.animate`
            // can keep `height: 0` while its `textContent` already holds the finished reply
            // (`innerText` is empty for zero-height nodes). Fall back to zero-size nodes and
            // `textContent` so read-only nonce tasks still settle in background windows.
            const replies = collectReplyNodes(document, sel.assistant_message);
            const lastText = readReplyText(replies.at(-1));
            const trimmedText = lastText.trim();
            const replyCount = replies.length;
            const userMessages = Array.from(document.querySelectorAll('user-query,[data-test-id="user-query"]'))
                .filter(n => !n.parentElement?.closest('user-query,[data-test-id="user-query"]'));
            const lastUserText = userMessages.at(-1)?.innerText || '';
            const lastUserTaskId = lastUserText.match(/task_id="(task_[a-z0-9_]+)"/i)?.[1] || null;
            const modeControls = findModeControls(sel.mode_button, input);
            const activeMode = modeControls.find(control => control.active
                && (control.sameInputRegion || control.sameMain || control.fallbackPair));
            const uiMode = activeMode ? activeMode.mode : null;
            const webModel = currentWebModel(document, sel.model_picker, sel.model_option, isVis);
            return {{
                url,
                page_lang: (() => {{ const l = document.documentElement && document.documentElement.lang ? String(document.documentElement.lang).trim() : ''; return l.length > 0 ? l : null; }})(),
                ready_state: document.readyState || '',
                logged_in: !loginRedirect && !guest && !!input,
                login_redirect: loginRedirect,
                captcha_required: captcha,
                rate_limited: rateLimited,
                retry_after_sec: rateLimited && retryAfter > 0 ? Math.min(86400, retryAfter) : null,
                input_ready: !!input,
                input_empty: !input || (input.innerText || '').trim().length === 0,
                send_enabled: sendEnabled,
                generating: !!stopBtn,
                connecting_to_app: connectingToApp,
                approval_card_visible: approvalVisible,
                user_message_count: userMessages.length,
                last_user_task_id: lastUserTaskId,
                reply_count: replyCount,
                last_reply_len: trimmedText.length,
                last_reply_fingerprint: replyFingerprint(lastText),
                last_reply_preview: trimmedText.slice(-240),
                last_reply: {full_reply},
                ui_mode: uiMode,
                web_model: webModel,
            }};
        }})()"#
    );
    let mut val = cdp.eval_json(&script).await?;
    let reply = match val.get_mut("last_reply").map(serde_json::Value::take) {
        Some(serde_json::Value::String(reply)) => reply,
        _ => String::new(),
    };
    let probe = serde_json::from_value(val)
        .map_err(|err| CdpError::Protocol(format!("invalid page probe response: {err}")))?;
    Ok((probe, reply))
}

pub(crate) async fn probe_unblocked_page(
    cdp: &CdpClient,
    selectors: &DomSelectors,
) -> Result<PageProbe, DomError> {
    let probe = probe_page(cdp, selectors).await?;
    if probe.approval_card_visible {
        return Err(DomError::ApprovalRequired {
            url: probe.url,
            last_reply_preview: probe.last_reply_preview,
        });
    }
    Ok(probe)
}

pub async fn read_last_reply(
    cdp: &CdpClient,
    selectors: &DomSelectors,
) -> Result<String, DomError> {
    let sel_json =
        serde_json::to_string(&selectors.assistant_message).unwrap_or_else(|_| "[]".into());
    let reply_helpers = &PROBE_HELPERS[PROBE_HELPERS.find("function readReplyText(").unwrap()
        ..PROBE_HELPERS.find("function modelControlText(").unwrap()];
    let script = format!(
        r#"(() => {{
            {reply_helpers}
            return readReplyText(collectReplyNodes(document, {sel_json}).at(-1));
        }})()"#
    );
    let val = cdp.eval_json(&script).await?;
    Ok(val.as_str().unwrap_or("").to_owned())
}

pub async fn send_prompt(
    cdp: &CdpClient,
    selectors: &DomSelectors,
    mention: Option<&str>,
    text: &str,
) -> Result<(), DomError> {
    submit_once(cdp, selectors, mention, text).await
}

pub(crate) async fn send_follow_up(
    cdp: &CdpClient,
    selectors: &DomSelectors,
    text: &str,
    expected_url: &str,
) -> Result<(), DomError> {
    let prepared = prepare_prompt(cdp, selectors, None, text, Some(expected_url)).await?;
    submit_prepared_prompt(cdp, selectors, &prepared)
        .await
        .map(|_| ())
}

pub(crate) async fn click_stop_and_wait_idle(
    cdp: &CdpClient,
    selectors: &DomSelectors,
    expected_url: &str,
    timeout: Duration,
) -> Result<PageProbe, DomError> {
    let before = probe_unblocked_page(cdp, selectors).await?;
    if !gemini_tab_urls_match(&before.url, expected_url) {
        return Err(DomError::DispatchBlocked("target conversation changed"));
    }
    if !before.generating {
        return Ok(before);
    }
    let stop_sel = serde_json::to_string(&selectors.stop_button).unwrap_or_else(|_| "[]".into());
    let approval_sel =
        serde_json::to_string(&selectors.approval_button).unwrap_or_else(|_| "[]".into());
    let expected_url_json = serde_json::to_string(expected_url).expect("URL can be encoded");
    let approval_helpers =
        &PROBE_HELPERS[..PROBE_HELPERS.find("function replyFingerprint(").unwrap()];
    let script = format!(
        r#"(() => {{
            {VISIBILITY_HELPER}
            {approval_helpers}
            const actual = new URL(location.href);
            const expected = new URL({expected_url_json});
            const path = u => u.pathname.replace(/\/+$/, '');
            if (actual.origin !== expected.origin || path(actual) !== path(expected)) return false;
            if (hasVisibleApprovalCard(document, {approval_sel}, isVis)) return false;
            for (const q of {stop_sel}) {{
                for (const stopEl of document.querySelectorAll(q)) {{
                    if (isVis(stopEl) && !stopEl.disabled && stopEl.getAttribute('aria-disabled') !== 'true') {{
                        stopEl.click();
                        return true;
                    }}
                }}
            }}
            return false;
        }})()"#
    );
    let _ = cdp.eval_json(&script).await?;
    let deadline = tokio::time::Instant::now() + timeout;
    loop {
        tokio::time::sleep(Duration::from_millis(200)).await;
        let probe = probe_unblocked_page(cdp, selectors).await?;
        if !gemini_tab_urls_match(&probe.url, expected_url) {
            return Err(DomError::DispatchBlocked("target conversation changed"));
        }
        if !probe.generating && probe.input_ready {
            return Ok(probe);
        }
        if tokio::time::Instant::now() >= deadline {
            return Err(DomError::DispatchBlocked(
                "stop button did not settle generation before follow-up",
            ));
        }
    }
}

async fn submit_once(
    cdp: &CdpClient,
    selectors: &DomSelectors,
    mention: Option<&str>,
    text: &str,
) -> Result<(), DomError> {
    let prepared = prepare_prompt(cdp, selectors, mention, text, None).await?;
    submit_prepared_prompt(cdp, selectors, &prepared)
        .await
        .map(|_| ())
}

pub(crate) async fn prepare_prompt(
    cdp: &CdpClient,
    selectors: &DomSelectors,
    mention: Option<&str>,
    text: &str,
    expected_url: Option<&str>,
) -> Result<PreparedPrompt, DomError> {
    let before = probe_unblocked_page(cdp, selectors).await?;
    let expected_url = expected_url.unwrap_or(&before.url);
    guard_prompt_page(&before, expected_url, true)?;
    cdp.bring_to_front().await?;
    focus_input(cdp, selectors).await?;
    let focused = probe_unblocked_page(cdp, selectors).await?;
    guard_prompt_page(&focused, expected_url, true)?;

    if let Some(app_name) = mention.filter(|m| !m.trim().is_empty()) {
        let app_name = app_name.trim().trim_start_matches('@');
        if app_name.is_empty() {
            return Err(DomError::MentionNotSelected(format_mention_failure(
                app_name,
                "invalid_app_name",
                &[],
            )));
        }
        collapse_caret_to_end(cdp, selectors).await?;
        cdp.insert_text("@").await?;
        tokio::time::sleep(Duration::from_millis(250)).await;
        let mention_editor = probe_unblocked_page(cdp, selectors).await?;
        guard_prompt_page(&mention_editor, expected_url, false)?;
        collapse_caret_to_end(cdp, selectors).await?;
        cdp.insert_text(app_name).await?;

        let mut clicked = false;
        let mut auto_chipped = false;
        let mut menu_seen = false;
        let mut last_candidates: Vec<String> = Vec::new();
        let deadline = tokio::time::Instant::now() + Duration::from_secs(8);
        while tokio::time::Instant::now() < deadline {
            match find_mention_option(cdp, selectors, app_name, false).await? {
                MentionOptionLookup::MockConfirmed => {
                    clicked = true;
                    break;
                }
                MentionOptionLookup::Found { point, candidates } => {
                    menu_seen = true;
                    if !candidates.is_empty() {
                        last_candidates = candidates;
                    }
                    if let Some((x, y)) = point {
                        cdp.mouse_click(x, y).await?;
                    } else {
                        let _ = find_mention_option(cdp, selectors, app_name, true).await?;
                    }
                    clicked = true;
                    break;
                }
                MentionOptionLookup::NotFound {
                    menu_visible,
                    candidates,
                } => {
                    if menu_visible {
                        menu_seen = true;
                    }
                    if !candidates.is_empty() {
                        last_candidates = candidates;
                    }
                    // Gemini Web can auto-convert an exact @mention into a real inline chip
                    // on cold start or fast insertion without opening the Connectors popup.
                    if !menu_visible && mention_selected(cdp, selectors, app_name).await? {
                        auto_chipped = true;
                        clicked = true;
                        break;
                    }
                }
            }
            tokio::time::sleep(Duration::from_millis(150)).await;
        }
        if !clicked {
            let _ = cdp.press_key("Escape", "Escape", 27).await;
            let _ = clear_input(cdp, selectors).await;
            let stage = if menu_seen {
                "option_not_clicked"
            } else {
                "menu_not_found"
            };
            let detail = format_mention_failure(app_name, stage, &last_candidates);
            let message = if stage == "menu_not_found" {
                format!(
                    "{detail}; verify @{app_name} is enabled in Gemini Developer Mode, or activate it once manually and retry with --continue --tab-url"
                )
            } else {
                detail
            };
            return Err(DomError::MentionNotSelected(message));
        }
        let confirm_start = tokio::time::Instant::now();
        let deadline = confirm_start + Duration::from_millis(2500);
        let mut tried_dom_fallback = auto_chipped;
        while !mention_selected(cdp, selectors, app_name).await? {
            if tokio::time::Instant::now() >= deadline {
                let _ = cdp.press_key("Escape", "Escape", 27).await;
                let _ = clear_input(cdp, selectors).await;
                return Err(DomError::MentionNotSelected(format_mention_failure(
                    app_name,
                    "chip_not_confirmed",
                    &last_candidates,
                )));
            }
            if !tried_dom_fallback && confirm_start.elapsed() >= Duration::from_millis(700) {
                tried_dom_fallback = true;
                let _ = find_mention_option(cdp, selectors, app_name, true).await;
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
        tokio::time::sleep(Duration::from_millis(150)).await;
        let selected_editor = probe_unblocked_page(cdp, selectors).await?;
        guard_prompt_page(&selected_editor, expected_url, false)?;
        collapse_caret_to_end(cdp, selectors).await?;
        cdp.insert_text(" ").await?;
    }

    type_prompt(cdp, selectors, expected_url, text).await?;
    Ok(PreparedPrompt {
        url: expected_url.to_owned(),
        text: text.to_owned(),
        has_mention: mention.is_some_and(|name| !name.trim().is_empty()),
    })
}

async fn type_prompt(
    cdp: &CdpClient,
    selectors: &DomSelectors,
    expected_url: &str,
    text: &str,
) -> Result<(), DomError> {
    // Insert prompt text in UTF-8-safe chunks via CDP Input.insertText so Quill/Angular updates.
    let mut start = 0;
    while start < text.len() {
        let mut end = (start + 2048).min(text.len());
        while !text.is_char_boundary(end) {
            end -= 1;
        }
        // The editor can leave the caret short of the end, which would put the next chunk inside
        // the previous one. Re-check the page and require caret repositioning to succeed.
        if start > 0 {
            let current = probe_unblocked_page(cdp, selectors).await?;
            guard_prompt_page(&current, expected_url, false)?;
            collapse_caret_to_end_strict(cdp, selectors, &current.url).await?;
        }
        cdp.insert_text(&text[start..end]).await?;
        start = end;
    }
    Ok(())
}

pub(crate) struct PreparedPrompt {
    url: String,
    text: String,
    has_mention: bool,
}

fn guard_prompt_page(
    probe: &PageProbe,
    expected_url: &str,
    require_empty: bool,
) -> Result<(), DomError> {
    if !gemini_tab_urls_match(&probe.url, expected_url) {
        return Err(DomError::DispatchBlocked("target conversation changed"));
    }
    if probe.generating {
        return Err(DomError::DispatchBlocked(
            "a previous reply is still generating",
        ));
    }
    if !probe.input_ready {
        return Err(DomError::DispatchBlocked("the editor is not ready"));
    }
    if require_empty && !probe.input_empty {
        return Err(DomError::DispatchBlocked(
            "an unsent draft is present; it was left untouched",
        ));
    }
    Ok(())
}

pub(crate) fn same_or_created_conversation(before: &str, after: &str) -> bool {
    gemini_tab_urls_match(after, before)
        || (!is_specific_gemini_chat_url(before)
            && is_specific_gemini_chat_url(after)
            && after.split(['?', '#']).next().is_some_and(|after_path| {
                let before_path = before
                    .split(['?', '#'])
                    .next()
                    .unwrap_or("")
                    .trim_end_matches('/');
                !before_path.is_empty()
                    && after_path
                        .strip_prefix(before_path)
                        .is_some_and(|tail| tail.starts_with('/') && !tail[1..].contains('/'))
            }))
}

fn send_observed(before: &PageProbe, after: &PageProbe, prepared: &PreparedPrompt) -> bool {
    let same = gemini_tab_urls_match(&after.url, &before.url);
    let confirmed_new = same_or_created_conversation(&before.url, &after.url)
        && after
            .last_user_task_id
            .as_deref()
            .is_some_and(|id| prepared.text.contains(&format!("task_id=\"{id}\"")));
    (same || confirmed_new)
        && (after.user_message_count > before.user_message_count
            || after.reply_count > before.reply_count
            || (after.input_empty && after.generating && !before.generating))
}

pub(crate) async fn submit_prepared_prompt(
    cdp: &CdpClient,
    selectors: &DomSelectors,
    prepared: &PreparedPrompt,
) -> Result<String, DomError> {
    let mut before = probe_unblocked_page(cdp, selectors).await?;
    guard_prompt_page(&before, &prepared.url, false)?;
    if !before.send_enabled {
        tokio::time::sleep(Duration::from_millis(200)).await;
        before = probe_unblocked_page(cdp, selectors).await?;
        guard_prompt_page(&before, &prepared.url, false)?;
    }
    if !before.send_enabled {
        return Err(DomError::DispatchBlocked("the send button is disabled"));
    }
    if !click_send_button(cdp, selectors, prepared).await? {
        return Err(DomError::DispatchBlocked(
            "the conversation, editor text, or send readiness changed",
        ));
    }
    // Only convincing new-turn evidence confirms acceptance. Never press Enter or click again.
    let confirm_deadline = tokio::time::Instant::now() + Duration::from_secs(6);
    while tokio::time::Instant::now() < confirm_deadline {
        let after = probe_unblocked_page(cdp, selectors).await?;
        if send_observed(&before, &after, prepared) {
            return Ok(after.url);
        }
        tokio::time::sleep(Duration::from_millis(250)).await;
    }
    Err(DomError::SendFailed)
}

async fn focus_input(cdp: &CdpClient, selectors: &DomSelectors) -> Result<(), DomError> {
    let sel_json = serde_json::to_string(&selectors.input).unwrap_or_else(|_| "[]".into());
    let script = format!(
        r#"(() => {{
            {VISIBILITY_HELPER}
            for (const q of {sel_json}) {{
                for (const el of document.querySelectorAll(q)) {{
                    if (isVis(el)) {{ el.focus(); el.click(); return true; }}
                }}
            }}
            return false;
        }})()"#
    );
    let ok = cdp.eval_json(&script).await?.as_bool().unwrap_or(false);
    if ok {
        Ok(())
    } else {
        Err(DomError::InputNotFound)
    }
}

async fn clear_input(cdp: &CdpClient, selectors: &DomSelectors) -> Result<(), DomError> {
    let sel_json = serde_json::to_string(&selectors.input).unwrap_or_else(|_| "[]".into());
    let script = format!(
        r#"(() => {{
            {VISIBILITY_HELPER}
            for (const q of {sel_json}) {{
                for (const el of document.querySelectorAll(q)) {{
                    if (isVis(el)) {{
                        el.focus();
                        el.click();
                        if (typeof document.execCommand === 'function') {{
                            document.execCommand('selectAll', false, null);
                            document.execCommand('delete', false, null);
                        }}
                        return true;
                    }}
                }}
            }}
            return false;
        }})()"#
    );
    let _ = cdp.eval_json(&script).await?;
    if !input_is_empty(cdp, selectors).await? {
        let select_all_modifiers = if cfg!(target_os = "macos") { 4 } else { 2 };
        let ctrl_a_down = serde_json::json!({
            "type": "rawKeyDown",
            "modifiers": select_all_modifiers,
            "key": "a",
            "code": "KeyA",
            "windowsVirtualKeyCode": 65,
            "nativeVirtualKeyCode": 65,
        });
        let ctrl_a_up = serde_json::json!({
            "type": "keyUp",
            "modifiers": select_all_modifiers,
            "key": "a",
            "code": "KeyA",
            "windowsVirtualKeyCode": 65,
            "nativeVirtualKeyCode": 65,
        });
        let _ = cdp
            .call(
                "Input.dispatchKeyEvent",
                ctrl_a_down,
                Duration::from_secs(3),
            )
            .await;
        let _ = cdp
            .call("Input.dispatchKeyEvent", ctrl_a_up, Duration::from_secs(3))
            .await;
        let _ = cdp.press_key("Backspace", "Backspace", 8).await;
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    Ok(())
}

fn collapse_caret_script(selectors: &DomSelectors, expected_url: Option<&str>) -> String {
    let sel_json = serde_json::to_string(&selectors.input).unwrap_or_else(|_| "[]".into());
    let expected_json = serde_json::to_string(&expected_url).unwrap_or_else(|_| "null".into());
    format!(
        r#"(() => {{
            {VISIBILITY_HELPER}
            const expectedUrl = {expected_json};
            const strict = expectedUrl !== null;
            const urlOk = () => !strict || window.location?.href === expectedUrl;
            if (!urlOk()) return false;
            for (const q of {sel_json}) {{
                for (const el of document.querySelectorAll(q)) {{
                    if (!isVis(el)) continue;
                    const ready = () => el.isConnected && document.activeElement === el && urlOk();
                    if (strict && !el.isConnected) return false;
                    el.focus();
                    if (strict && !ready()) return false;
                    const sel = window.getSelection && window.getSelection();
                    if (!sel || !document.createRange) return !strict;
                    const range = document.createRange();
                    range.selectNodeContents(el);
                    range.collapse(false);
                    sel.removeAllRanges();
                    sel.addRange(range);
                    if (!strict) return true;
                    return (
                        ready() &&
                        sel.rangeCount === 1 &&
                        sel.isCollapsed === true &&
                        sel.anchorNode === el &&
                        typeof sel.anchorOffset === 'number' &&
                        sel.anchorOffset === el.childNodes?.length
                    );
                }}
            }}
            return false;
        }})()"#
    )
}

async fn collapse_caret_to_end(cdp: &CdpClient, selectors: &DomSelectors) -> Result<(), DomError> {
    let _ = cdp
        .eval_json(&collapse_caret_script(selectors, None))
        .await?;
    Ok(())
}

async fn collapse_caret_to_end_strict(
    cdp: &CdpClient,
    selectors: &DomSelectors,
    expected_url: &str,
) -> Result<(), DomError> {
    let moved = cdp
        .eval_json(&collapse_caret_script(selectors, Some(expected_url)))
        .await?;
    if moved.as_bool() != Some(true) {
        return Err(DomError::DispatchBlocked(
            "could not move caret to end of prompt editor",
        ));
    }
    Ok(())
}

enum MentionOptionLookup {
    MockConfirmed,
    Found {
        point: Option<(f64, f64)>,
        candidates: Vec<String>,
    },
    NotFound {
        menu_visible: bool,
        candidates: Vec<String>,
    },
}

fn sanitize_candidate_label(raw: &str) -> String {
    let cleaned: String = raw
        .chars()
        .filter(|c| !matches!(c, '\u{200B}'..='\u{200D}' | '\u{FEFF}') && !c.is_control())
        .collect();
    let collapsed = cleaned.split_whitespace().collect::<Vec<_>>().join(" ");
    collapsed.chars().take(60).collect()
}

fn format_mention_failure(app_name: &str, stage: &str, candidates: &[String]) -> String {
    let sanitized: Vec<String> = candidates
        .iter()
        .map(|c| sanitize_candidate_label(c))
        .filter(|c| !c.is_empty())
        .take(5)
        .collect();
    if sanitized.is_empty() {
        format!("{app_name} (stage={stage})")
    } else {
        format!(
            "{app_name} (stage={stage}, candidates=[{}])",
            sanitized.join(", ")
        )
    }
}

async fn find_mention_option(
    cdp: &CdpClient,
    selectors: &DomSelectors,
    app_name: &str,
    dom_click: bool,
) -> Result<MentionOptionLookup, DomError> {
    let sel_json = serde_json::to_string(&selectors.mention_option).unwrap_or_else(|_| "[]".into());
    let target_json =
        serde_json::to_string(&app_name.to_ascii_lowercase()).unwrap_or_else(|_| "\"\"".into());
    let click_flag = if dom_click { "true" } else { "false" };
    let helpers = mention_probe_helpers();
    let script = format!(
        r#"(() => {{
            {VISIBILITY_HELPER}
            {helpers}
            return findMentionOption({sel_json}, {target_json}, {click_flag});
        }})()"#
    );
    let val = cdp.eval_json(&script).await?;
    if let Some(flag) = val.as_bool() {
        return Ok(if flag {
            MentionOptionLookup::MockConfirmed
        } else {
            MentionOptionLookup::NotFound {
                menu_visible: false,
                candidates: Vec::new(),
            }
        });
    }
    let candidates: Vec<String> = val
        .get("candidates")
        .and_then(|v| v.as_array())
        .map(|arr| {
            arr.iter()
                .filter_map(|v| v.as_str().map(sanitize_candidate_label))
                .filter(|s| !s.is_empty())
                .take(5)
                .collect()
        })
        .unwrap_or_default();
    if val.get("found").and_then(|v| v.as_bool()).unwrap_or(false) {
        return Ok(MentionOptionLookup::Found {
            point: extract_point(&val),
            candidates,
        });
    }
    let menu_visible = val
        .get("menuVisible")
        .and_then(|v| v.as_bool())
        .unwrap_or(false);
    Ok(MentionOptionLookup::NotFound {
        menu_visible,
        candidates,
    })
}

async fn mention_selected(
    cdp: &CdpClient,
    selectors: &DomSelectors,
    app_name: &str,
) -> Result<bool, DomError> {
    let inputs = serde_json::to_string(&selectors.input).unwrap_or_else(|_| "[]".into());
    let chips = serde_json::to_string(&selectors.mention_chip).unwrap_or_else(|_| "[]".into());
    let target = serde_json::to_string(&app_name.to_lowercase()).unwrap_or_else(|_| "\"\"".into());
    let helpers = mention_probe_helpers();
    let script = format!(
        r#"(() => {{
            {VISIBILITY_HELPER}
            {helpers}
            const chips={chips};
            return isMentionChipSelected({inputs}, chips, {target});
        }})()"#
    );
    Ok(cdp.eval_json(&script).await?.as_bool().unwrap_or(false))
}

async fn click_send_button(
    cdp: &CdpClient,
    selectors: &DomSelectors,
    prepared: &PreparedPrompt,
) -> Result<bool, DomError> {
    let sel_json = serde_json::json!({
        "input": selectors.input,
        "stop_button": selectors.stop_button,
        "send_button": selectors.send_button,
    });
    let expected_url = serde_json::to_string(&prepared.url).expect("URL can be encoded");
    let expected_text = serde_json::to_string(&prepared.text).expect("prompt can be encoded");
    let has_mention = prepared.has_mention;
    let script = format!(
        r#"(() => {{
            {VISIBILITY_HELPER}
            const isUsableSend = (btn) => {{
                if (!isVis(btn)) return false;
                if (btn.disabled || btn.getAttribute('aria-disabled') === 'true') return false;
                const st = getComputedStyle(btn);
                if (st.pointerEvents === 'none' || parseFloat(st.opacity) === 0) return false;
                if (btn.closest && btn.closest('bard-sidenav, side-navigation-content, nav, [role="navigation"], conversation-list, [data-test-id="all-conversations"], [role="dialog"], .cdk-overlay-pane')) return false;
                const label = btn.getAttribute('aria-label') || '';
                if (/^more options/i.test(label) || /更多选项/.test(label)) return false;
                return true;
            }};
            const sel = {sel_json};
            const actual = new URL(location.href);
            const expected = new URL({expected_url});
            const path = u => u.pathname.replace(/\/+$/, '');
            const args = u => JSON.stringify(Array.from(u.searchParams)
                .filter(([key]) => key.toLowerCase() !== 'hl').map(pair => JSON.stringify(pair)).sort());
            if (actual.origin !== expected.origin || path(actual) !== path(expected)
                || (expected.search && args(actual) !== args(expected))) return false;
            const visible = list => {{
                for (const q of list) {{
                    for (const el of document.querySelectorAll(q)) {{ if (isVis(el)) return el; }}
                }}
                return null;
            }};
            if (visible(sel.stop_button)) return false;
            const input = visible(sel.input);
            if (!input) return false;
            const normal = s => s.replace(/\r\n/g, '\n').replace(/\u00a0/g, ' ').trim();
            const text = normal(input.innerText || '');
            const prompt = normal({expected_text});
            if (!prompt || (text !== prompt && (!{has_mention} || !text.endsWith(' ' + prompt)))) return false;
            const ir = input.getBoundingClientRect();
            const candidates = [];
            const seen = new Set();
            for (const q of sel.send_button) {{
                for (const btn of document.querySelectorAll(q)) {{
                    if (seen.has(btn) || !isUsableSend(btn)) continue;
                    seen.add(btn);
                    const r = btn.getBoundingClientRect();
                    let score = candidates.length;
                    if (ir) {{
                        const dy = Math.abs((r.top + r.height / 2) - (ir.top + ir.height / 2));
                        const dx = Math.abs((r.left + r.width / 2) - ir.right);
                        score = dy + dx;
                    }}
                    candidates.push({{ btn, score, order: candidates.length }});
                }}
            }}
            if (!candidates.length) return false;
            candidates.sort((a, b) => a.score - b.score || a.order - b.order);
            candidates[0].btn.click();
            return true;
        }})()"#
    );
    cdp.eval_json(&script)
        .await?
        .as_bool()
        .ok_or_else(|| CdpError::Protocol("invalid send button response".into()).into())
}

async fn input_is_empty(cdp: &CdpClient, selectors: &DomSelectors) -> Result<bool, DomError> {
    let sel_json = serde_json::to_string(&selectors.input).unwrap_or_else(|_| "[]".into());
    let script = format!(
        r#"(() => {{
            {VISIBILITY_HELPER}
            for (const q of {sel_json}) {{
                for (const el of document.querySelectorAll(q)) {{
                    if (isVis(el)) return (el.innerText || '').trim().length === 0;
                }}
            }}
            return false;
        }})()"#
    );
    cdp.eval_json(&script)
        .await?
        .as_bool()
        .ok_or_else(|| CdpError::Protocol("invalid input confirmation response".into()).into())
}

fn normalized_tokens(text: &str) -> Vec<String> {
    text.split(|c: char| !c.is_alphanumeric())
        .filter(|tok| !tok.is_empty())
        .map(|tok| tok.to_ascii_lowercase())
        .collect()
}

pub fn ui_mode_matches(observed: Option<&str>, expected: &str) -> bool {
    let exp = expected.trim();
    if exp.is_empty() {
        return true;
    }
    observed.is_some_and(|obs| obs.trim().eq_ignore_ascii_case(exp))
}

fn canonical_model_name(text: &str) -> Option<&'static str> {
    let tokens = normalized_tokens(text);
    if tokens
        .iter()
        .any(|t| matches!(t.as_str(), "hydrogen" | "氢" | "氫"))
    {
        return Some("Hydrogen");
    }
    if tokens.iter().any(|t| matches!(t.as_str(), "helium" | "氦")) {
        return Some("Helium");
    }
    let lower = text.to_lowercase();
    if lower.contains("更深入的分析")
        || lower.contains("更深入分析")
        || lower.contains("深入分析")
        || lower.contains("deeper analysis")
        || lower.contains("neon")
    {
        return Some("Neon");
    }
    if lower.contains("代码和复杂工作")
        || lower.contains("code & complex work")
        || lower.contains("carbon")
    {
        return Some("Carbon");
    }
    let first = lower
        .lines()
        .map(|line| line.trim())
        .find(|line| !line.is_empty())
        .unwrap_or("");
    if first == "自动"
        || first == "auto"
        || lower.contains("根据需求调整回答")
        || lower.contains("adapts to your needs")
    {
        return Some("Auto");
    }
    None
}

pub fn web_model_matches(observed: Option<&str>, expected: &str) -> bool {
    let exp_tokens = normalized_tokens(expected);
    if exp_tokens.is_empty() {
        return true;
    }
    let Some(obs) = observed else {
        return false;
    };
    let obs_tokens = normalized_tokens(obs);
    let direct = exp_tokens
        .iter()
        .all(|needle| obs_tokens.iter().any(|hay| hay == needle));
    if direct {
        return true;
    }
    match (canonical_model_name(expected), canonical_model_name(obs)) {
        (Some(a), Some(b)) => a.eq_ignore_ascii_case(b),
        _ => false,
    }
}

async fn locate_mode_button_point(
    cdp: &CdpClient,
    selectors: &DomSelectors,
    expected_mode: &str,
    dom_click: bool,
) -> Result<Option<(f64, f64)>, DomError> {
    let sel_json = serde_json::to_string(&selectors.mode_button).unwrap_or_else(|_| "[]".into());
    let target_json = serde_json::to_string(&expected_mode.trim().to_ascii_lowercase())
        .unwrap_or_else(|_| "\"\"".into());
    let click_flag = if dom_click { "true" } else { "false" };
    let script = format!(
        r#"(() => {{
            {VISIBILITY_HELPER}
            {PROBE_HELPERS}
            const target = {target_json};
            const input = document.querySelector('div[role="textbox"][contenteditable="true"],rich-textarea [contenteditable="true"],div.ql-editor[contenteditable="true"]');
            const candidate = findModeControls({sel_json}, input).find(control => control.mode === target
                && (control.sameInputRegion || control.sameMain || control.fallbackPair));
            if (!candidate) return null;
            const b = candidate.el;
            if (typeof b.scrollIntoView === 'function') b.scrollIntoView({{ block: 'center', inline: 'center' }});
            const r = b.getBoundingClientRect();
            if ({click_flag}) b.click();
            return {{ x: r.left + r.width / 2, y: r.top + r.height / 2, w: r.width, h: r.height }};
        }})()"#
    );
    let val = cdp.eval_json(&script).await?;
    Ok(extract_point(&val))
}

async fn locate_model_picker_point(
    cdp: &CdpClient,
    selectors: &DomSelectors,
    dom_click: bool,
) -> Result<Option<(f64, f64)>, DomError> {
    let sel_json = serde_json::to_string(&selectors.model_picker).unwrap_or_else(|_| "[]".into());
    let click_flag = if dom_click { "true" } else { "false" };
    let script = format!(
        r#"(() => {{
            {VISIBILITY_HELPER}
            for (const q of {sel_json}) {{
                for (const b of document.querySelectorAll(q)) {{
                    if (!isVis(b)) continue;
                    const r = b.getBoundingClientRect();
                    if ({click_flag}) b.click();
                    return {{ x: r.left + r.width / 2, y: r.top + r.height / 2, w: r.width, h: r.height }};
                }}
            }}
            return null;
        }})()"#
    );
    let val = cdp.eval_json(&script).await?;
    Ok(extract_point(&val))
}

const DISABLED_OPTION_HELPER: &str = r#"const isDisabledOption = (el) => {
    if (!el) return true;
    const limitLabel = String(el.innerText || el.getAttribute('aria-label') || '').toLowerCase();
    if (/limit resets|用量限额重置时间|限额重置时间|额度将于.*重置/.test(limitLabel)) return true;
    if (el.disabled === true || el.hasAttribute('disabled')) return true;
    if (el.getAttribute('aria-disabled') === 'true') return true;
    if (el.classList && (el.classList.contains('mat-mdc-menu-item-disabled') || el.classList.contains('disabled'))) return true;
    if (el.closest && el.closest('[hidden], [aria-hidden="true"], [inert]')) return true;
    const inner = el.querySelector ? el.querySelector('button, [role="menuitemradio"], [role="menuitem"]') : null;
    if (inner) {
        if (inner.disabled === true || inner.hasAttribute('disabled')) return true;
        if (inner.getAttribute('aria-disabled') === 'true') return true;
        if (inner.classList && (inner.classList.contains('mat-mdc-menu-item-disabled') || inner.classList.contains('disabled'))) return true;
    }
    return false;
};"#;

async fn locate_model_option_point(
    cdp: &CdpClient,
    selectors: &DomSelectors,
    expected_model: &str,
    dom_click: bool,
) -> Result<Option<(f64, f64)>, DomError> {
    let sel_json = serde_json::to_string(&selectors.model_option).unwrap_or_else(|_| "[]".into());
    let tokens_json =
        serde_json::to_string(&normalized_tokens(expected_model)).unwrap_or_else(|_| "[]".into());
    let expected_canon_json =
        serde_json::to_string(&canonical_model_name(expected_model).map(str::to_lowercase))
            .unwrap_or_else(|_| "null".into());
    let click_flag = if dom_click { "true" } else { "false" };
    let script = format!(
        r#"(() => {{
            {VISIBILITY_HELPER}
            {DISABLED_OPTION_HELPER}
            const needles = {tokens_json};
            const expectedCanon = {expected_canon_json};
            if (!needles.length && !expectedCanon) return null;
            const tokenize = (s) => (s || '').toLowerCase().split(/[^\p{{L}}\p{{N}}]+/u).filter(Boolean);
            const canonicalModel = (text) => {{
                const t = String(text || '').toLowerCase();
                const tokens = tokenize(t);
                if (tokens.some(token => ['hydrogen', '氢', '氫'].includes(token))) return 'hydrogen';
                if (tokens.some(token => ['helium', '氦'].includes(token))) return 'helium';
                if (t.includes('更深入的分析') || t.includes('更深入分析') || t.includes('深入分析') || t.includes('deeper analysis') || t.includes('neon')) return 'neon';
                if (t.includes('代码和复杂工作') || t.includes('code & complex work') || t.includes('carbon')) return 'carbon';
                const first = t.split(/\r?\n/).map(s => s.trim()).find(Boolean) || '';
                if (first === '自动' || first === 'auto' || t.includes('根据需求调整回答') || t.includes('adapts to your needs')) return 'auto';
                return null;
            }};
            const visOptions = [];
            for (const q of {sel_json}) {{
                for (const el of document.querySelectorAll(q)) {{
                    if (!isVis(el) || isDisabledOption(el)) continue;
                    const st = getComputedStyle(el);
                    if (st.opacity === '0' || st.pointerEvents === 'none') continue;
                    const text = [el.innerText, el.getAttribute('aria-label'), el.getAttribute('title'), el.getAttribute('data-tooltip')]
                        .filter(Boolean).join(String.fromCharCode(10));
                    visOptions.push({{ el, toks: tokenize(text), text }});
                }}
            }}
            // Match by visible localized labels only. Never rely on data-mode-id or other generated IDs.
            const byCanon = visOptions.find(({{ text }}) => {{
                const canon = canonicalModel(text);
                return !!(expectedCanon && canon && canon === expectedCanon);
            }});
            const exact = visOptions.find(({{ toks }}) => toks.length === needles.length && needles.every((n, i) => toks[i] === n));
            const matched = byCanon || exact || visOptions.find(({{ toks }}) => needles.length > 0 && needles.every(n => toks.includes(n)));
            if (matched) {{
                if (typeof matched.el.scrollIntoView === 'function') {{
                    matched.el.scrollIntoView({{ block: 'center', inline: 'center' }});
                }}
                const r = matched.el.getBoundingClientRect();
                if ({click_flag}) matched.el.click();
                return {{ x: r.left + r.width / 2, y: r.top + r.height / 2, w: r.width, h: r.height }};
            }}
            return null;
        }})()"#
    );
    let val = cdp.eval_json(&script).await?;
    Ok(extract_point(&val))
}

fn extract_point(val: &serde_json::Value) -> Option<(f64, f64)> {
    let obj = val.as_object()?;
    let x = obj.get("x")?.as_f64()?;
    let y = obj.get("y")?.as_f64()?;
    let w = obj.get("w").and_then(|v| v.as_f64()).unwrap_or(0.0);
    let h = obj.get("h").and_then(|v| v.as_f64()).unwrap_or(0.0);
    if w > 0.0 && h > 0.0 {
        Some((x, y))
    } else {
        None
    }
}

pub async fn ensure_ui_mode(
    cdp: &CdpClient,
    selectors: &DomSelectors,
    expected_mode: &str,
) -> Result<String, DomError> {
    let initial = probe_unblocked_page(cdp, selectors).await?;
    if ui_mode_matches(initial.ui_mode.as_deref(), expected_mode) {
        return Ok(initial.ui_mode.unwrap_or_else(|| expected_mode.to_owned()));
    }
    cdp.bring_to_front().await?;
    for attempt in 0..2 {
        let dom_click = attempt == 1;
        if let Some((x, y)) =
            locate_mode_button_point(cdp, selectors, expected_mode, dom_click).await?
            && !dom_click
        {
            cdp.mouse_click(x, y).await?;
        }
        let deadline = tokio::time::Instant::now() + Duration::from_millis(1800);
        while tokio::time::Instant::now() < deadline {
            tokio::time::sleep(Duration::from_millis(200)).await;
            let probe = probe_unblocked_page(cdp, selectors).await?;
            if ui_mode_matches(probe.ui_mode.as_deref(), expected_mode) {
                tokio::time::sleep(Duration::from_millis(250)).await;
                return Ok(probe.ui_mode.unwrap_or_else(|| expected_mode.to_owned()));
            }
        }
    }
    let final_probe = probe_unblocked_page(cdp, selectors).await?;
    Err(DomError::UiModeMismatch {
        expected: expected_mode.to_owned(),
        observed: final_probe.ui_mode,
    })
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ModelOptionState {
    pub label: String,
    pub disabled: bool,
}

pub async fn ensure_web_model(
    cdp: &CdpClient,
    selectors: &DomSelectors,
    expected_model: &str,
) -> Result<String, DomError> {
    ensure_web_model_candidates(cdp, selectors, &[expected_model.to_owned()])
        .await
        .map_err(|err| match err {
            DomError::ModelCandidatesMismatch { observed, .. } => DomError::ModelMismatch {
                expected: expected_model.to_owned(),
                observed,
            },
            other => other,
        })
}

pub async fn list_visible_model_option_states(
    cdp: &CdpClient,
    selectors: &DomSelectors,
) -> Result<Vec<ModelOptionState>, DomError> {
    let sel_json = serde_json::to_string(&selectors.model_option).unwrap_or_else(|_| "[]".into());
    let script = format!(
        r#"(() => {{
            {VISIBILITY_HELPER}
            {DISABLED_OPTION_HELPER}
            const out = [];
            const seen = new Set();
            for (const q of {sel_json}) {{
                for (const el of document.querySelectorAll(q)) {{
                    if (!isVis(el)) continue;
                    const label = (el.innerText || el.getAttribute('aria-label') || '').trim().replace(/\s+/g, ' ');
                    if (label && !seen.has(label)) {{
                        seen.add(label);
                        out.push({{ label, disabled: isDisabledOption(el) }});
                    }}
                }}
            }}
            return out;
        }})()"#
    );
    let val = cdp.eval_json(&script).await?;
    Ok(val
        .as_array()
        .map(|arr| {
            arr.iter()
                .filter_map(|v| {
                    if let Some(s) = v.as_str() {
                        let label = s.trim();
                        (!label.is_empty()).then(|| ModelOptionState {
                            label: label.to_owned(),
                            disabled: false,
                        })
                    } else if let Some(obj) = v.as_object() {
                        let label = obj.get("label")?.as_str()?.trim();
                        if label.is_empty() {
                            return None;
                        }
                        let disabled = obj
                            .get("disabled")
                            .and_then(|d| d.as_bool())
                            .unwrap_or(false);
                        Some(ModelOptionState {
                            label: label.to_owned(),
                            disabled,
                        })
                    } else {
                        None
                    }
                })
                .collect()
        })
        .unwrap_or_default())
}

pub async fn list_visible_model_options(
    cdp: &CdpClient,
    selectors: &DomSelectors,
) -> Result<Vec<String>, DomError> {
    Ok(list_visible_model_option_states(cdp, selectors)
        .await?
        .into_iter()
        .map(|opt| opt.label)
        .collect())
}

pub fn pick_matching_candidates<'a>(
    candidates: &'a [String],
    available_options: &[String],
) -> Vec<&'a str> {
    candidates
        .iter()
        .filter_map(|cand| {
            available_options
                .iter()
                .any(|opt| web_model_matches(Some(opt.as_str()), cand))
                .then_some(cand.as_str())
        })
        .collect()
}

pub fn pick_matching_candidate<'a>(
    candidates: &'a [String],
    available_options: &[String],
) -> Option<&'a str> {
    pick_matching_candidates(candidates, available_options)
        .into_iter()
        .next()
}

pub fn pick_selectable_candidates<'a>(
    candidates: &'a [String],
    options: &[ModelOptionState],
) -> Vec<&'a str> {
    let selectable: Vec<String> = options
        .iter()
        .filter(|opt| !opt.disabled)
        .map(|opt| opt.label.clone())
        .collect();
    pick_matching_candidates(candidates, &selectable)
}

async fn open_model_picker_options(
    cdp: &CdpClient,
    selectors: &DomSelectors,
) -> Result<Vec<ModelOptionState>, DomError> {
    let existing = list_visible_model_option_states(cdp, selectors).await?;
    if !existing.is_empty() {
        return Ok(existing);
    }
    for attempt in 0..2 {
        let dom_click = attempt == 1;
        if let Some((px, py)) = locate_model_picker_point(cdp, selectors, dom_click).await?
            && !dom_click
        {
            cdp.mouse_click(px, py).await?;
        }
        let opt_deadline = tokio::time::Instant::now() + Duration::from_millis(2500);
        while tokio::time::Instant::now() < opt_deadline {
            tokio::time::sleep(Duration::from_millis(150)).await;
            let states = list_visible_model_option_states(cdp, selectors).await?;
            if !states.is_empty() {
                return Ok(states);
            }
        }
        let _ = cdp.press_key("Escape", "Escape", 27).await;
        tokio::time::sleep(Duration::from_millis(250)).await;
    }
    Ok(Vec::new())
}

async fn wait_settled_model_option_point(
    cdp: &CdpClient,
    selectors: &DomSelectors,
    expected_model: &str,
    deadline: tokio::time::Instant,
) -> Result<Option<(f64, f64)>, DomError> {
    let mut prev: Option<(f64, f64)> = None;
    while tokio::time::Instant::now() < deadline {
        if let Some((x, y)) =
            locate_model_option_point(cdp, selectors, expected_model, false).await?
        {
            if let Some((px, py)) = prev
                && (x - px).abs() <= 2.0
                && (y - py).abs() <= 2.0
            {
                return Ok(Some((x, y)));
            }
            prev = Some((x, y));
            tokio::time::sleep(Duration::from_millis(80)).await;
        } else {
            prev = None;
            tokio::time::sleep(Duration::from_millis(120)).await;
        }
    }
    Ok(None)
}

pub async fn ensure_web_model_candidates(
    cdp: &CdpClient,
    selectors: &DomSelectors,
    candidates: &[String],
) -> Result<String, DomError> {
    let Some(first) = candidates.first() else {
        return Ok(String::new());
    };
    let initial = probe_unblocked_page(cdp, selectors).await?;
    if web_model_matches(initial.web_model.as_deref(), first) {
        return Ok(initial.web_model.unwrap_or_else(|| first.clone()));
    }
    cdp.bring_to_front().await?;
    let option_states = open_model_picker_options(cdp, selectors).await?;
    let last_available: Vec<String> = option_states.iter().map(|o| o.label.clone()).collect();
    let matching_candidates = pick_selectable_candidates(candidates, &option_states);
    let mut menu_open = !option_states.is_empty();

    for chosen in matching_candidates {
        let current = probe_unblocked_page(cdp, selectors).await?;
        if web_model_matches(current.web_model.as_deref(), chosen) {
            if menu_open {
                let _ = cdp.press_key("Escape", "Escape", 27).await;
                tokio::time::sleep(Duration::from_millis(150)).await;
            }
            return Ok(current.web_model.unwrap_or_else(|| chosen.to_owned()));
        }

        for attempt in 0..2 {
            if !menu_open {
                let reopened = open_model_picker_options(cdp, selectors).await?;
                menu_open = !reopened.is_empty();
                if !menu_open {
                    continue;
                }
            }
            let opt_deadline = tokio::time::Instant::now() + Duration::from_millis(2000);
            let point =
                wait_settled_model_option_point(cdp, selectors, chosen, opt_deadline).await?;
            if let Some((ox, oy)) = point {
                cdp.mouse_click(ox, oy).await?;
                let verify_deadline = tokio::time::Instant::now()
                    + Duration::from_millis(if attempt == 0 { 1500 } else { 2000 });
                while tokio::time::Instant::now() < verify_deadline {
                    tokio::time::sleep(Duration::from_millis(150)).await;
                    let probe = probe_unblocked_page(cdp, selectors).await?;
                    if web_model_matches(probe.web_model.as_deref(), chosen) {
                        tokio::time::sleep(Duration::from_millis(250)).await;
                        return Ok(probe.web_model.unwrap_or_else(|| chosen.to_owned()));
                    }
                }
            }
            let _ = cdp.press_key("Escape", "Escape", 27).await;
            menu_open = false;
            tokio::time::sleep(Duration::from_millis(250)).await;
        }
    }

    if menu_open {
        let _ = cdp.press_key("Escape", "Escape", 27).await;
    }
    let final_probe = probe_unblocked_page(cdp, selectors).await?;
    if !last_available.is_empty()
        && let Some(already) = candidates
            .iter()
            .find(|cand| web_model_matches(final_probe.web_model.as_deref(), cand))
    {
        return Ok(final_probe.web_model.unwrap_or_else(|| already.clone()));
    }
    if final_probe.web_model.is_none() && last_available.is_empty() {
        return Err(DomError::ModelUnverifiable {
            requested: candidates.to_vec(),
            ui_mode: final_probe.ui_mode,
        });
    }
    Err(DomError::ModelCandidatesMismatch {
        requested: candidates.to_vec(),
        available: last_available,
        observed: final_probe.web_model,
    })
}

pub(crate) fn has_model_limit_marker(text: &str) -> bool {
    let lower = text.to_lowercase();
    [
        "limit resets",
        "limit reached",
        "用量限额重置时间",
        "限额重置时间",
        "已达到上限",
        "达到上限",
        "额度将于",
        "重置时间",
    ]
    .iter()
    .any(|marker| lower.contains(marker))
}

pub fn clean_limit_label(label: &str) -> String {
    label.split_whitespace().collect::<Vec<_>>().join(" ")
}

/// Open the Gemini model picker, read the visible option states, and close it again.
pub async fn inspect_model_option_states(
    cdp: &CdpClient,
    selectors: &DomSelectors,
) -> Result<Vec<ModelOptionState>, DomError> {
    let _ = cdp.bring_to_front().await;
    let states = open_model_picker_options(cdp, selectors).await?;
    let _ = cdp.press_key("Escape", "Escape", 27).await;
    tokio::time::sleep(Duration::from_millis(120)).await;
    Ok(states)
}

/// Read-only preflight: check existing Gemini app tabs for the requested model(s) being
/// disabled with a quota-reset label. Returns the limit label when every requested candidate
/// is unavailable due to quota, so callers can stop *before* opening a tab or creating a chat.
pub async fn detect_preflight_model_limit(
    targets: &[CdpTarget],
    selectors: &DomSelectors,
    candidates: &[String],
) -> Option<String> {
    if candidates.is_empty() {
        return None;
    }
    let pages: Vec<&CdpTarget> = targets
        .iter()
        .filter(|t| {
            t.target_type == "page"
                && t.web_socket_debugger_url.is_some()
                && t.url.starts_with("https://gemini.google.com/")
                && t.url.contains("/app")
        })
        .collect();
    for page in pages {
        let Some(ws_url) = page.web_socket_debugger_url.as_deref() else {
            continue;
        };
        let Ok(cdp) = CdpClient::connect(ws_url, Duration::from_secs(2)).await else {
            continue;
        };
        let Ok(Ok(probe)) =
            tokio::time::timeout(Duration::from_secs(3), probe_page(&cdp, selectors)).await
        else {
            continue;
        };
        if probe.login_redirect || probe.captcha_required || probe.generating || !probe.input_ready
        {
            continue;
        }
        let Ok(Ok(states)) = tokio::time::timeout(
            Duration::from_secs(8),
            inspect_model_option_states(&cdp, selectors),
        )
        .await
        else {
            continue;
        };
        if states.is_empty() {
            // Fallback when the model picker is not mounted (for example in Task mode):
            // inspect visible quota banners on this ready tab.
            if let Ok(val) = cdp
                .eval_json(
                    r#"(() => {
                        const nodes = [...document.querySelectorAll('.inline-upgrade-banner-row, .inline-upgrade-banner-text, .ai-credits-input-plate-indicator, [role="alert"]')]
                            .filter(el => el.getBoundingClientRect().width > 0 && el.getBoundingClientRect().height > 0);
                        for (const n of nodes) {
                            const text = (n.innerText || '').replace(/\s+/g, ' ').trim();
                            if (/(limit resets|limit reached|用量限额重置时间|已达到上限|达到上限|额度将于|重置时间|try again in)/i.test(text)) {
                                return text.slice(0, 200);
                            }
                        }
                        return null;
                    })()"#,
                )
                .await
                && let Some(text) = val.as_str()
                && !text.trim().is_empty()
            {
                return Some(clean_limit_label(text));
            }
            continue;
        }
        if !pick_selectable_candidates(candidates, &states).is_empty() {
            return None;
        }
        let limit_label = states
            .iter()
            .filter(|opt| {
                opt.disabled
                    && candidates
                        .iter()
                        .any(|c| web_model_matches(Some(opt.label.as_str()), c))
            })
            .map(|opt| opt.label.as_str())
            .find(|label| has_model_limit_marker(label));
        if let Some(label) = limit_label {
            return Some(clean_limit_label(label));
        }
        return None;
    }
    None
}

#[derive(Clone, Debug, Default, Deserialize)]
struct AttachmentStatus {
    #[serde(default)]
    preview_count: usize,
    #[serde(default)]
    loading: bool,
    #[serde(default)]
    images_ready: bool,
    #[serde(default)]
    upload_error: String,
}

fn resolve_attach_timeout_secs() -> u64 {
    std::env::var("GEMLATCH_ATTACH_TIMEOUT_SEC")
        .ok()
        .and_then(|v| v.trim().parse::<u64>().ok())
        .unwrap_or(30)
        .clamp(1, 120)
}

async fn locate_upload_button_point(
    cdp: &CdpClient,
    selectors: &DomSelectors,
) -> Result<Option<(f64, f64)>, DomError> {
    let sel_json = serde_json::to_string(&selectors.upload_button).unwrap_or_else(|_| "[]".into());
    let script = format!(
        r#"(() => {{
            {VISIBILITY_HELPER}
            for (const q of {sel_json}) {{
                for (const b of document.querySelectorAll(q)) {{
                    if (!isVis(b)) continue;
                    const r = b.getBoundingClientRect();
                    if (r.width > 10 && r.height > 10) {{
                        return {{ x: r.left + r.width / 2, y: r.top + r.height / 2, w: r.width, h: r.height }};
                    }}
                }}
            }}
            return null;
        }})()"#
    );
    let val = cdp.eval_json(&script).await?;
    Ok(extract_point(&val))
}

async fn locate_upload_menu_item_point(
    cdp: &CdpClient,
    selectors: &DomSelectors,
) -> Result<Option<(f64, f64)>, DomError> {
    let sel_json =
        serde_json::to_string(&selectors.upload_menu_item).unwrap_or_else(|_| "[]".into());
    let script = format!(
        r#"(() => {{
            {VISIBILITY_HELPER}
            const isLocalUpload = (el) => {{
                if ((el.getAttribute('data-test-id') || '') === 'local-images-files-uploader-button') return true;
                const text = ((el.innerText || '') + ' ' + (el.getAttribute('aria-label') || '')).toLowerCase();
                if (text.includes('upload files') || text.includes('upload file') || text.includes('from computer') || text.includes('上传文件') || text.includes('从电脑上传')) {{
                    return true;
                }}
                if (text.includes('上传') && !text.includes('drive') && !text.includes('云端硬盘') && !text.includes('more uploads') && !text.includes('github') && !text.includes('code')) {{
                    return true;
                }}
                return false;
            }};
            for (const q of {sel_json}) {{
                for (const el of document.querySelectorAll(q)) {{
                    if (!isVis(el)) continue;
                    const r = el.getBoundingClientRect();
                    if (r.width <= 20 || r.height <= 20) continue;
                    if (isLocalUpload(el)) {{
                        return {{ x: r.left + r.width / 2, y: r.top + r.height / 2, w: r.width, h: r.height }};
                    }}
                }}
            }}
            return null;
        }})()"#
    );
    let val = cdp.eval_json(&script).await?;
    Ok(extract_point(&val))
}

async fn probe_attachment_status(
    cdp: &CdpClient,
    selectors: &DomSelectors,
) -> Result<AttachmentStatus, DomError> {
    let preview_json =
        serde_json::to_string(&selectors.attachment_preview).unwrap_or_else(|_| "[]".into());
    let script = format!(
        r#"(() => {{
            {VISIBILITY_HELPER}
            const previewSelectors = {preview_json};
            const scope = document.querySelector('input-area-v2, .input-area-container') || document;
            let matched = [];
            for (const q of previewSelectors) {{
                const nodes = Array.from(scope.querySelectorAll(q)).filter(isVis);
                if (nodes.length > 0) {{
                    matched = nodes;
                    break;
                }}
            }}
            if (matched.length === 0 && scope !== document) {{
                for (const q of previewSelectors) {{
                    const nodes = Array.from(document.querySelectorAll(q)).filter(isVis);
                    if (nodes.length > 0) {{
                        matched = nodes;
                        break;
                    }}
                }}
            }}
            const spinnerSel = 'mat-spinner, mat-progress-spinner, mat-progress-bar, [role="progressbar"], .loading-spinner';
            let loading = Array.from(scope.querySelectorAll(spinnerSel)).some(isVis);
            if (!loading) {{
                for (const node of matched) {{
                    if (Array.from(node.querySelectorAll(spinnerSel)).some(isVis)) {{
                        loading = true;
                        break;
                    }}
                }}
            }}
            let images_ready = true;
            for (const node of matched) {{
                for (const img of node.querySelectorAll('img')) {{
                    if (!isVis(img)) continue;
                    if (!img.complete || img.naturalWidth <= 0) {{
                        images_ready = false;
                        break;
                    }}
                }}
                if (!images_ready) break;
            }}
            let upload_error = '';
            const quota = Array.from(document.querySelectorAll('freemium-file-upload-quota-exceeded-disclaimer')).find(isVis);
            if (quota) {{
                upload_error = (quota.innerText || 'file upload quota exceeded').trim();
            }} else {{
                const errKeywords = ['failed', 'error', 'unsupported', 'too large', "can't upload", 'cannot upload', 'limit', 'exceeded', '失败', '不支持', '过大', '上限'];
                for (const el of document.querySelectorAll('snack-bar-container, [role="alert"]')) {{
                    if (!isVis(el) || el.closest('model-response, message-content, user-query')) continue;
                    const txt = (el.innerText || '').trim();
                    const lower = txt.toLowerCase();
                    if (errKeywords.some(kw => lower.includes(kw))) {{
                        upload_error = txt;
                        break;
                    }}
                }}
            }}
            return {{
                preview_count: matched.length,
                loading,
                images_ready,
                upload_error,
            }};
        }})()"#
    );
    let val = cdp.eval_json(&script).await?;
    serde_json::from_value(val)
        .map_err(|e| DomError::AttachmentFailed(format!("invalid attachment status response: {e}")))
}

pub async fn attach_files(
    cdp: &CdpClient,
    selectors: &DomSelectors,
    files: &[PathBuf],
) -> Result<(), DomError> {
    attach_files_bound(cdp, selectors, files, None).await
}

async fn check_attachment_target(
    cdp: &CdpClient,
    selectors: &DomSelectors,
    expected_url: Option<&str>,
) -> Result<(), DomError> {
    let probe = probe_unblocked_page(cdp, selectors).await?;
    if let Some(url) = expected_url {
        guard_prompt_page(&probe, url, false)?;
    }
    Ok(())
}

pub(crate) async fn attach_files_bound(
    cdp: &CdpClient,
    selectors: &DomSelectors,
    files: &[PathBuf],
    expected_url: Option<&str>,
) -> Result<(), DomError> {
    if files.is_empty() {
        return Ok(());
    }
    let mut file_strings = Vec::with_capacity(files.len());
    for p in files {
        let stripped = crate::sandbox::strip_verbatim_prefix(p);
        let s = stripped.to_str().ok_or_else(|| {
            DomError::AttachmentFailed(format!(
                "attachment path is not valid UTF-8: {}",
                stripped.display()
            ))
        })?;
        file_strings.push(s.to_owned());
    }

    check_attachment_target(cdp, selectors, expected_url).await?;
    cdp.bring_to_front().await?;
    let baseline_preview_count = probe_attachment_status(cdp, selectors).await?.preview_count;

    let _ = cdp
        .call("Page.enable", serde_json::json!({}), Duration::from_secs(3))
        .await;
    let _ = cdp
        .call("DOM.enable", serde_json::json!({}), Duration::from_secs(3))
        .await;

    let mut attached = false;
    let mut events_rx = cdp.subscribe_events();
    let _ = cdp.set_intercept_file_chooser_dialog(true).await;

    let primary_res: Result<Option<i64>, DomError> = async {
        let Some((bx, by)) = locate_upload_button_point(cdp, selectors).await? else {
            return Ok(None);
        };
        check_attachment_target(cdp, selectors, expected_url).await?;
        cdp.click_point(bx, by).await?;
        let mut chooser = cdp
            .wait_for_event(
                &mut events_rx,
                "Page.fileChooserOpened",
                Duration::from_millis(700),
            )
            .await
            .ok();
        if chooser.is_none() {
            let menu_deadline = tokio::time::Instant::now() + Duration::from_secs(2);
            let mut clicked_menu = false;
            while tokio::time::Instant::now() < menu_deadline {
                if let Some((mx, my)) = locate_upload_menu_item_point(cdp, selectors).await? {
                    check_attachment_target(cdp, selectors, expected_url).await?;
                    cdp.click_point(mx, my).await?;
                    clicked_menu = true;
                    break;
                }
                tokio::time::sleep(Duration::from_millis(150)).await;
            }
            if clicked_menu {
                chooser = cdp
                    .wait_for_event(
                        &mut events_rx,
                        "Page.fileChooserOpened",
                        Duration::from_secs(5),
                    )
                    .await
                    .ok();
                if chooser.is_none() {
                    let _ = cdp.press_key("Escape", "Escape", 27).await;
                }
            } else {
                let _ = cdp.press_key("Escape", "Escape", 27).await;
            }
        }
        Ok(chooser.and_then(|params| {
            params
                .get("backendNodeId")
                .and_then(serde_json::Value::as_i64)
        }))
    }
    .await;

    let _ = cdp.set_intercept_file_chooser_dialog(false).await;

    if let Some(backend_node_id) = primary_res? {
        check_attachment_target(cdp, selectors, expected_url).await?;
        cdp.set_file_input_files_by_backend_node(backend_node_id, &file_strings)
            .await
            .map_err(|e| {
                DomError::AttachmentFailed(format!(
                    "DOM.setFileInputFiles (backendNodeId={backend_node_id}) failed: {e}"
                ))
            })?;
        attached = true;
    }

    if !attached {
        for sel in &selectors.file_input {
            if let Some(node_id) = cdp.query_selector_node_id(sel).await? {
                check_attachment_target(cdp, selectors, expected_url).await?;
                cdp.set_file_input_files_by_node(node_id, &file_strings)
                    .await
                    .map_err(|e| {
                        DomError::AttachmentFailed(format!(
                            "DOM.setFileInputFiles (nodeId={node_id}) failed: {e}"
                        ))
                    })?;
                attached = true;
                break;
            }
        }
    }

    if !attached {
        return Err(DomError::AttachmentFailed(
            "could not locate Gemini Web upload button, file chooser, or file input element".into(),
        ));
    }

    let timeout_secs = resolve_attach_timeout_secs();
    let deadline = tokio::time::Instant::now() + Duration::from_secs(timeout_secs);
    let expected_count = baseline_preview_count + files.len();

    loop {
        let status = probe_attachment_status(cdp, selectors).await?;
        if !status.upload_error.is_empty() {
            return Err(DomError::AttachmentFailed(format!(
                "Gemini Web rejected attachment: {}",
                status.upload_error
            )));
        }
        if status.preview_count >= expected_count && !status.loading && status.images_ready {
            return Ok(());
        }
        if tokio::time::Instant::now() >= deadline {
            return Err(DomError::AttachmentFailed(format!(
                "timed out after {timeout_secs}s waiting for {} attachment preview(s) (baseline={baseline_preview_count}, observed_preview_count={}, loading={}, images_ready={})",
                files.len(),
                status.preview_count,
                status.loading,
                status.images_ready
            )));
        }
        tokio::time::sleep(Duration::from_millis(250)).await;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn send_confirmation_requires_new_turn_and_exact_task_on_navigation() {
        let before = PageProbe {
            url: "https://gemini.google.com/app".into(),
            user_message_count: 1,
            reply_count: 1,
            ..Default::default()
        };
        let mut after = before.clone();
        let prepared = PreparedPrompt {
            url: before.url.clone(),
            text: "Call task_id=\"task_expected\"".into(),
            has_mention: false,
        };
        after.input_empty = true;
        assert!(
            !send_observed(&before, &after, &prepared),
            "cleared input alone is not evidence"
        );
        let generating = PageProbe {
            generating: true,
            ..before.clone()
        };
        after.generating = true;
        assert!(
            !send_observed(&generating, &after, &prepared),
            "old generation cannot confirm a new send"
        );
        after.url = "https://gemini.google.com/app/created".into();
        after.user_message_count += 1;
        after.last_user_task_id = Some("task_unrelated".into());
        assert!(!send_observed(&before, &after, &prepared));
        after.last_user_task_id = Some("task_expected".into());
        assert!(send_observed(&before, &after, &prepared));
        let bound = PageProbe {
            url: "https://gemini.google.com/app/other".into(),
            ..before
        };
        assert!(
            !send_observed(&bound, &after, &prepared),
            "a bound chat may not switch to a different chat"
        );
    }

    #[tokio::test]
    async fn long_prompt_rechecks_page_and_moves_caret_before_each_later_chunk() {
        use futures_util::{SinkExt, StreamExt};
        use tokio_tungstenite::tungstenite::Message;

        async fn run_with(
            caret_reply: bool,
            probe_url: &'static str,
            prompt: &str,
        ) -> (Result<(), DomError>, Vec<String>, String) {
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let addr = listener.local_addr().unwrap();
            let calls = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
            let inserted = std::sync::Arc::new(std::sync::Mutex::new(String::new()));
            let log = calls.clone();
            let text_log = inserted.clone();
            tokio::spawn(async move {
                let (stream, _) = listener.accept().await.unwrap();
                let mut ws = tokio_tungstenite::accept_async(stream).await.unwrap();
                while let Some(Ok(Message::Text(text))) = ws.next().await {
                    let req: serde_json::Value = serde_json::from_str(&text).unwrap();
                    let id = req["id"].as_u64().unwrap();
                    let method = req["method"].as_str().unwrap_or("");
                    let result = if method == "Input.insertText" {
                        let chunk = req["params"]["text"].as_str().unwrap_or("");
                        text_log.lock().unwrap().push_str(chunk);
                        log.lock().unwrap().push(format!("insert:{}", chunk.len()));
                        serde_json::json!({})
                    } else {
                        let expr = req["params"]["expression"].as_str().unwrap_or("");
                        if expr.contains("selectNodeContents") {
                            log.lock().unwrap().push("caret".into());
                            serde_json::json!({
                                "result": { "type": "boolean", "value": caret_reply }
                            })
                        } else {
                            log.lock().unwrap().push("probe".into());
                            let probe = serde_json::to_value(PageProbe {
                                url: probe_url.into(),
                                logged_in: true,
                                input_ready: true,
                                send_enabled: true,
                                ..Default::default()
                            })
                            .unwrap();
                            serde_json::json!({ "result": { "type": "object", "value": probe } })
                        }
                    };
                    let reply = serde_json::json!({ "id": id, "result": result });
                    ws.send(Message::Text(reply.to_string().into()))
                        .await
                        .unwrap();
                }
            });
            let cdp = CdpClient::connect(&format!("ws://{addr}"), Duration::from_secs(5))
                .await
                .unwrap();
            let res = type_prompt(
                &cdp,
                &DomSelectors::default(),
                "https://gemini.google.com/app",
                prompt,
            )
            .await;
            let recorded = calls.lock().unwrap().clone();
            let content = inserted.lock().unwrap().clone();
            (res, recorded, content)
        }

        let prompt = "a".repeat(2500);
        let (ok, calls, content) = run_with(true, "https://gemini.google.com/app", &prompt).await;
        assert!(ok.is_ok(), "unexpected error: {ok:?}");
        assert_eq!(calls, vec!["insert:2048", "probe", "caret", "insert:452"]);
        assert_eq!(content, prompt);

        let multibyte = format!(
            "{}\u{1f600}{}\u{1f600}tail",
            "a".repeat(2047),
            "b".repeat(2043)
        );
        let (ok, calls, content) =
            run_with(true, "https://gemini.google.com/app", &multibyte).await;
        assert!(ok.is_ok(), "unexpected error: {ok:?}");
        assert_eq!(
            calls,
            vec![
                "insert:2047",
                "probe",
                "caret",
                "insert:2047",
                "probe",
                "caret",
                "insert:8",
            ]
        );
        assert_eq!(content, multibyte);

        let (caret_failed, calls, _) =
            run_with(false, "https://gemini.google.com/app", &prompt).await;
        assert!(matches!(caret_failed, Err(DomError::DispatchBlocked(_))));
        assert_eq!(calls, vec!["insert:2048", "probe", "caret"]);

        let (navigated, calls, _) =
            run_with(true, "https://gemini.google.com/app/other", &prompt).await;
        assert!(matches!(navigated, Err(DomError::DispatchBlocked(_))));
        assert_eq!(calls, vec!["insert:2048", "probe"]);
    }

    #[test]
    fn collapse_caret_script_requires_selection_and_collapses_to_end() {
        let strict_script = collapse_caret_script(
            &DomSelectors::default(),
            Some("https://gemini.google.com/app"),
        );
        let best_effort_script = collapse_caret_script(&DomSelectors::default(), None);
        let harness = format!(
            r#"
            const assert = (ok, msg) => {{ if (!ok) throw new Error(msg); }};
            const runStrict = () => ({strict_script});
            const runBestEffort = () => ({best_effort_script});
            const makeEl = (overrides = {{}}) => ({{
                isConnected: true,
                focused: false,
                childNodes: [{{}}, {{}}, {{}}],
                offsetParent: {{}},
                getBoundingClientRect: () => ({{ width: 100, height: 40 }}),
                getClientRects: () => [{{ width: 100, height: 40 }}],
                focus() {{ this.focused = true; globalThis.document.activeElement = this; }},
                ...overrides,
            }});
            globalThis.getComputedStyle = () => ({{ display: 'block', visibility: 'visible', opacity: '1' }});
            let el = makeEl();
            let added = null;
            let removed = false;
            const makeSel = (overrides = {{}}) => ({{
                rangeCount: 1,
                isCollapsed: true,
                anchorNode: el,
                anchorOffset: el.childNodes ? el.childNodes.length : 0,
                removeAllRanges() {{ removed = true; }},
                addRange(r) {{ added = r; }},
                ...overrides,
            }});
            const reset = (url = 'https://gemini.google.com/app', sel = makeSel()) => {{
                added = null;
                removed = false;
                globalThis.document = {{
                    activeElement: null,
                    querySelectorAll: () => [el],
                    createRange: () => ({{
                        selected: null, collapsed: null,
                        selectNodeContents(node) {{ this.selected = node; }},
                        collapse(toStart) {{ this.collapsed = toStart; }},
                    }}),
                }};
                globalThis.window = {{
                    location: {{ href: url }},
                    getSelection: () => sel,
                }};
            }};

            // Happy path
            el = makeEl(); reset();
            assert(runStrict() === true, 'expected true with visible connected editor, focus and collapsed selection at end');
            assert(el.focused && removed && added && added.selected === el && added.collapsed === false, 'expected range collapsed to end');

            // Best effort keeps mention behavior without Selection API or strict checks
            el = makeEl(); reset('https://gemini.google.com/app/other', null);
            assert(runBestEffort() === true && el.focused, 'expected best-effort mode to succeed without selection API');
            el = makeEl(); reset('https://gemini.google.com/app/other', makeSel({{ anchorOffset: 0, rangeCount: 0 }}));
            assert(runBestEffort() === true && el.focused && removed && added && added.collapsed === false, 'expected best-effort mode to collapse caret without strict checks');

            // Detached editor (must not focus or mutate selection)
            el = makeEl({{ isConnected: false }}); reset();
            assert(runStrict() === false && !el.focused && !removed && !added, 'expected false for detached editor');

            // Ignored focus (both null and another element)
            el = makeEl({{ focus() {{}} }}); reset();
            assert(runStrict() === false, 'expected false when focus is a no-op with null activeElement');
            el = makeEl({{ focus() {{ globalThis.document.activeElement = {{}}; }} }}); reset();
            assert(runStrict() === false, 'expected false when focus moves to another element');

            // Focus lost during addRange
            el = makeEl(); reset(undefined, makeSel({{ addRange(r) {{ added = r; globalThis.document.activeElement = {{}}; }} }}));
            assert(runStrict() === false, 'expected false when focus is lost during addRange');

            for (const invalid of [
                {{ rangeCount: 0 }},
                {{ rangeCount: 2 }},
                {{ isCollapsed: false }},
                {{ anchorOffset: 0 }},
                {{ anchorOffset: undefined }},
                {{ anchorNode: el.childNodes[0] }},
            ]) {{
                reset(undefined, makeSel(invalid));
                assert(runStrict() === false, 'accepted invalid selection: ' + Object.keys(invalid));
            }}
            el = makeEl({{ childNodes: undefined }}); reset();
            assert(runStrict() === false, 'expected false when childNodes is missing');

            // Live range mutated by addRange to offset 0 of 3
            el = makeEl();
            reset(undefined, makeSel({{
                addRange(r) {{
                    added = r;
                    this.anchorOffset = 0;
                }},
            }}));
            assert(runStrict() === false, 'expected false when addRange leaves anchorOffset at 0 of 3');

            // Missing Selection API
            el = makeEl(); reset(undefined, null);
            assert(runStrict() === false, 'expected false when selection API is missing');

            // Conversation switched during focus (must not mutate selection)
            el = makeEl({{ focus() {{ globalThis.document.activeElement = this; globalThis.window.location.href = 'https://gemini.google.com/app/other'; }} }}); reset();
            assert(runStrict() === false && !removed && !added, 'expected false and no selection mutation when location changes during focus');

            // Conversation switched during addRange
            el = makeEl(); reset(undefined, makeSel({{ addRange(r) {{ added = r; globalThis.window.location.href = 'https://gemini.google.com/app/other'; }} }}));
            assert(runStrict() === false, 'expected false when location changes during addRange');

            // Conversation already wrong before focus (must not focus or mutate selection)
            el = makeEl(); reset('https://gemini.google.com/app/other');
            assert(runStrict() === false && !el.focused && !removed && !added, 'expected false with no focus or selection mutation on wrong URL');

            // No visible editor
            el = makeEl(); reset();
            globalThis.document.querySelectorAll = () => [];
            assert(runStrict() === false, 'expected false when no visible editor exists');
            "#
        );
        use std::io::Write;
        use std::process::{Command, Stdio};

        // Keep the generated fixture off the Windows command line.
        let mut child = match Command::new("node")
            .arg("-")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
        {
            Ok(child) => child,
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
                eprintln!("Node.js unavailable; skipping JS behavioral check.");
                return;
            }
            Err(err) => panic!("failed to run node: {err}"),
        };
        child
            .stdin
            .take()
            .expect("stdin piped")
            .write_all(harness.as_bytes())
            .expect("failed to write JS harness to node stdin");
        let out = child.wait_with_output().expect("failed to wait on node");
        assert!(
            out.status.success(),
            "node failed: {}",
            String::from_utf8_lossy(&out.stderr)
        );
    }

    #[test]
    fn parses_sentinel_line_from_reply() {
        let reply = "Summary of changes.\nGEMLATCH_DONE: {\"status\":\"completed\",\"summary\":\"Fixed bug\",\"changed_files\":[\"src/lib.rs\"],\"risk_points\":[\"Needs manual smoke check\"]}";
        let parsed = parse_sentinel(reply).unwrap();
        assert_eq!(parsed.status, ReportStatus::Completed);
        assert_eq!(parsed.summary, "Fixed bug");
        assert_eq!(parsed.changed_files, vec!["src/lib.rs"]);
        assert_eq!(parsed.risk_points, vec!["Needs manual smoke check"]);
    }

    #[test]
    fn parse_sentinel_ignores_fenced_code_blocks() {
        let inside_only = "Example:\n```json\nGEMLATCH_DONE: {\"status\":\"completed\",\"summary\":\"Fake\"}\n```\nDone.";
        assert!(parse_sentinel(inside_only).is_none());

        let tilde_only = "Example:\n~~~\nGEMLATCH_DONE: {\"status\":\"completed\",\"summary\":\"Fake tilde\"}\n~~~\n";
        assert!(parse_sentinel(tilde_only).is_none());

        let real_after_fence = "```text\nGEMLATCH_DONE: {\"status\":\"failed\",\"summary\":\"Fake\"}\n```\nGEMLATCH_DONE: {\"status\":\"completed\",\"summary\":\"Real\",\"risk_points\":[\"r1\"]}";
        let parsed = parse_sentinel(real_after_fence).unwrap();
        assert_eq!(parsed.status, ReportStatus::Completed);
        assert_eq!(parsed.summary, "Real");
        assert_eq!(parsed.risk_points, vec!["r1"]);
    }

    #[test]
    fn nonce_result_requires_an_exact_ordered_pair_and_nonempty_content() {
        let nonce = "9ca1047b3875d62e";
        let (open, close) = result_delimiters(nonce);
        let reply = format!("Start\n{open}\n# Findings\nsrc/lib.rs:12\n{close}\nEnd");
        assert_eq!(
            extract_nonce_result(&reply, nonce),
            Some("# Findings\nsrc/lib.rs:12")
        );
        for invalid in [
            format!("{close} findings {open}"),
            format!("{open} findings"),
            format!("{open} \n {close}"),
            format!("{open} {open} findings {close}"),
            format!("{close} {open} findings {close}"),
            format!("{open} findings {close} {close}"),
            format!("{open} findings {close} {open}"),
            reply.replace("9ca1047b3875d62e", "9ca1047b3875d62f"),
        ] {
            assert_eq!(extract_nonce_result(&invalid, nonce), None, "{invalid}");
        }
    }

    #[test]
    fn matches_ui_mode_and_web_model_tokens_strictly() {
        assert!(ui_mode_matches(Some("task"), "Task"));
        assert!(!ui_mode_matches(Some("chat"), "Task"));
        assert!(!ui_mode_matches(None, "task"));

        assert!(web_model_matches(Some("Helium"), "Helium"));
        assert!(web_model_matches(
            Some("Everyday help Helium New"),
            "helium"
        ));
        assert!(!web_model_matches(
            Some("Everyday help Helium New"),
            "Hydrogen"
        ));
        assert!(web_model_matches(Some("Hydrogen"), "Hydrogen"));
        assert!(web_model_matches(
            Some("Everyday help 4 Hydrogen"),
            "hydrogen"
        ));
        assert!(web_model_matches(Some("4 Hydrogen"), "4 hydrogen"));
        assert!(web_model_matches(Some("深度思考 · Pro"), "深度思考"));
        assert!(!web_model_matches(Some("Neon"), "Hydrogen"));
        assert!(!web_model_matches(Some("Neon Medium"), "Hydrogen"));
        assert!(!web_model_matches(None, "Hydrogen"));
    }

    #[test]
    fn default_send_button_selectors_are_specific() {
        let selectors = DomSelectors::default().send_button;
        assert!(selectors.iter().any(|s| s.contains("Send message")));
        assert!(!selectors.iter().any(|s| s.contains("aria-label*=\"Send\"")));
        assert!(!selectors.iter().any(|s| s.contains("aria-label*=\"发送\"")));
    }

    #[test]
    fn localized_model_labels_match_without_dom_ids() {
        assert_eq!(canonical_model_name("Neon"), Some("Neon"));
        assert_eq!(
            canonical_model_name("更深入的分析\n用量限额重置时间：12月17日 19:18"),
            Some("Neon")
        );
        assert_eq!(canonical_model_name("Deeper analysis 4 Neon"), Some("Neon"));
        assert_eq!(canonical_model_name("日常帮助"), None);
        assert_eq!(canonical_model_name("日常帮助 氦"), Some("Helium"));
        assert_eq!(canonical_model_name("日常帮助 氢"), Some("Hydrogen"));
        assert_eq!(canonical_model_name("自动"), Some("Auto"));
        assert_eq!(canonical_model_name("代码和复杂工作"), Some("Carbon"));
        assert!(web_model_matches(Some("更深入的分析"), "Neon"));
        assert!(!web_model_matches(Some("更深入的分析"), "Hydrogen"));
        assert!(web_model_matches(Some("自动"), "Auto"));
        assert!(!web_model_matches(Some("日常帮助"), "Neon"));
        assert!(!web_model_matches(Some("日常帮助"), "Helium"));
        assert!(web_model_matches(Some("日常帮助 氦"), "Helium"));
        assert!(web_model_matches(Some("日常幫助 氦"), "Helium"));
        assert!(web_model_matches(Some("Everyday help Helium"), "氦"));
        assert!(web_model_matches(Some("日常帮助 氢"), "Hydrogen"));
        assert!(web_model_matches(Some("日常幫助 氫"), "Hydrogen"));
        assert!(web_model_matches(Some("Everyday help Hydrogen"), "氢"));
    }

    #[test]
    fn picks_highest_priority_matching_candidate_model() {
        let candidates = vec!["Hydrogen".into(), "Pro".into(), "Thinking".into()];
        let available1 = vec!["Flash".into(), "Pro".into(), "Hydrogen".into()];
        assert_eq!(
            pick_matching_candidate(&candidates, &available1),
            Some("Hydrogen")
        );

        let available2 = vec!["Flash".into(), "Thinking".into(), "Pro".into()];
        assert_eq!(
            pick_matching_candidate(&candidates, &available2),
            Some("Pro")
        );

        let available3 = vec!["Flash".into(), "Neon".into()];
        assert_eq!(pick_matching_candidate(&candidates, &available3), None);
    }

    #[test]
    fn selectors_toml_supports_attachment_fields_and_legacy_files() {
        let dir = tempfile::tempdir().unwrap();
        let legacy = dir.path().join("legacy.toml");
        fs::write(&legacy, "input = ['div.custom-input']\n").unwrap();
        let parsed_legacy = DomSelectors::load_optional(Some(&legacy)).unwrap();
        assert_eq!(parsed_legacy.input, vec!["div.custom-input"]);
        assert!(!parsed_legacy.upload_button.is_empty());
        assert!(!parsed_legacy.upload_menu_item.is_empty());
        assert!(!parsed_legacy.file_input.is_empty());
        assert!(!parsed_legacy.attachment_preview.is_empty());

        let custom = dir.path().join("custom.toml");
        fs::write(
            &custom,
            r#"
upload_button = ["button.my-upload"]
upload_menu_item = [".my-menu-item"]
file_input = ["input.my-file"]
attachment_preview = [".my-preview"]
"#,
        )
        .unwrap();
        let parsed_custom = DomSelectors::load_optional(Some(&custom)).unwrap();
        assert_eq!(parsed_custom.upload_button, vec!["button.my-upload"]);
        assert_eq!(parsed_custom.upload_menu_item, vec![".my-menu-item"]);
        assert_eq!(parsed_custom.file_input, vec!["input.my-file"]);
        assert_eq!(parsed_custom.attachment_preview, vec![".my-preview"]);
    }

    #[test]
    fn assistant_message_prefers_message_content_and_sentinel_ignores_trailing_chrome() {
        let selectors = DomSelectors::default();
        let mc_idx = selectors
            .assistant_message
            .iter()
            .position(|s| s == "message-content")
            .expect("message-content selector present");
        let mr_idx = selectors
            .assistant_message
            .iter()
            .position(|s| s == "model-response")
            .expect("model-response selector present");
        assert!(mc_idx < mr_idx);

        let reply = "Summary\nGEMLATCH_DONE: {\"task_id\":\"t_123\",\"status\":\"completed\",\"summary\":\"Recon ok\"}\n<<>>\nComplete";
        let parsed = parse_sentinel(reply).expect("sentinel parsed despite trailing chrome");
        assert_eq!(parsed.task_id.as_deref(), Some("t_123"));
        assert_eq!(parsed.status, ReportStatus::Completed);
        assert_eq!(parsed.summary, "Recon ok");
    }

    #[test]
    fn pick_selectable_candidates_skips_disabled_and_falls_back() {
        let candidates = vec!["Carbon".into(), "Neon".into(), "Hydrogen".into()];
        let options = vec![
            ModelOptionState {
                label: "Code & complex work 4 Carbon".into(),
                disabled: true,
            },
            ModelOptionState {
                label: "Neon".into(),
                disabled: false,
            },
            ModelOptionState {
                label: "Hydrogen".into(),
                disabled: false,
            },
        ];
        assert_eq!(
            pick_selectable_candidates(&candidates, &options),
            vec!["Neon", "Hydrogen"]
        );
    }

    #[test]
    fn selectors_toml_supports_mention_chip_defaults_legacy_and_custom() {
        let defaults = DomSelectors::default();
        assert!(
            defaults
                .mention_option
                .iter()
                .any(|s| s == ".at-mentions-v2-item")
        );
        assert!(
            defaults
                .mention_option
                .iter()
                .any(|s| s == ".cdk-overlay-container [role=\"menuitem\"]")
        );
        assert!(
            defaults
                .mention_chip
                .iter()
                .any(|s| s == "[data-at-mention-chip=\"true\"]")
        );
        assert!(
            defaults
                .mention_chip
                .iter()
                .any(|s| s == "[data-chip-raw-text]")
        );
        assert!(
            defaults
                .mention_chip
                .iter()
                .any(|s| s == ".inline-chip-pill")
        );

        let fixture: serde_json::Value =
            serde_json::from_str(include_str!("../tests/fixtures/gemini-mention-v2.json")).unwrap();
        assert_eq!(
            fixture["mentionChipSelectors"],
            serde_json::json!(defaults.mention_chip)
        );

        let dir = tempfile::tempdir().unwrap();
        let legacy = dir.path().join("legacy_mention.toml");
        fs::write(&legacy, "mention_option = ['.legacy-opt']\n").unwrap();
        let parsed_legacy = DomSelectors::load_optional(Some(&legacy)).unwrap();
        assert_eq!(parsed_legacy.mention_option, vec![".legacy-opt"]);
        assert_eq!(parsed_legacy.mention_chip, defaults.mention_chip);

        let custom = dir.path().join("custom_mention.toml");
        fs::write(
            &custom,
            "mention_chip = ['[data-custom-chip]', '.custom-pill']\n",
        )
        .unwrap();
        let parsed_custom = DomSelectors::load_optional(Some(&custom)).unwrap();
        assert_eq!(
            parsed_custom.mention_chip,
            vec!["[data-custom-chip]", ".custom-pill"]
        );
    }

    #[test]
    fn mention_failure_diagnostic_preserves_prefix_and_sanitizes_candidates() {
        let long_label = format!("  \u{FEFF}Connector\t\n{}\u{0007}  ", "X".repeat(80));
        let candidates = vec![
            "MY".into(),
            long_label,
            "Drive".into(),
            "Gmail".into(),
            "Calendar".into(),
            "IgnoredSixth".into(),
        ];
        let err = DomError::MentionNotSelected(format_mention_failure(
            "Gemlatch",
            "option_not_clicked",
            &candidates,
        ));
        let msg = err.to_string();
        assert!(
            msg.starts_with("Gemini Web could not confirm selection of @Gemlatch"),
            "{msg}"
        );
        assert!(msg.contains("stage=option_not_clicked"), "{msg}");
        assert!(msg.contains("MY"), "{msg}");
        assert!(msg.contains("Calendar"), "{msg}");
        assert!(!msg.contains("IgnoredSixth"), "{msg}");
        assert!(!msg.contains('\u{FEFF}'), "{msg}");
        assert!(!msg.contains('\u{0007}'), "{msg}");
        let second = sanitize_candidate_label(&candidates[1]);
        assert_eq!(second.chars().count(), 60);

        let empty_err =
            DomError::MentionNotSelected(format_mention_failure("MY", "menu_not_found", &[]));
        assert_eq!(
            empty_err.to_string(),
            "Gemini Web could not confirm selection of @MY (stage=menu_not_found)"
        );
    }
}
