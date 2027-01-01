//! Safe, exact-id deletion of Gemini Web chat conversations via CDP.
//!
//! Safety rules:
//! - Only accepts a concrete Gemini `/app/<id>` conversation id (never a title or substring).
//! - Locates the sidebar row by `data-conversation-id="c_<id>"`, not by title.
//! - Refuses to delete while the chat tab is generating, shows an approval card, or has a draft.
//! - Verifies the localized delete-confirmation dialog before clicking the confirm button.
//! - Optionally navigates the delegate's own tab back to a blank new-chat page so the tab can be reused.

use std::time::Duration;

use serde::Serialize;
use serde_json::{Value, json};

use crate::cdp::{CdpClient, CdpTarget, list_targets};
use crate::gemini_dom::{DomSelectors, probe_page};

pub const GEMINI_NEW_CHAT_URL: &str = "https://gemini.google.com/app?hl=en";

#[derive(Clone, Debug, Default)]
pub struct DeleteChatOptions {
    /// If the tab with this CDP target id is showing the deleted chat, navigate it back to a
    /// blank new-chat page after deleting so the tab can be reused.
    pub reset_tab_id: Option<String>,
}

#[derive(Clone, Debug, Serialize)]
pub struct DeleteChatResult {
    pub ok: bool,
    pub deleted: bool,
    pub chat_id: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub title: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub detail: Option<String>,
}

impl DeleteChatResult {
    fn deleted(chat_id: &str, title: Option<String>) -> Self {
        Self {
            ok: true,
            deleted: true,
            chat_id: chat_id.to_owned(),
            title,
            reason: None,
            detail: None,
        }
    }

    fn skipped(chat_id: &str, reason: &str) -> Self {
        Self {
            ok: true,
            deleted: false,
            chat_id: chat_id.to_owned(),
            title: None,
            reason: Some(reason.to_owned()),
            detail: None,
        }
    }
}

pub fn is_valid_chat_id(id: &str) -> bool {
    (8..=64).contains(&id.len())
        && id
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '-')
}

/// Extract the conversation id from a `https://gemini.google.com/app/<id>` URL.
pub fn parse_chat_id_from_url(url: &str) -> Option<String> {
    let trimmed = url.trim();
    let no_frag = trimmed.split('#').next().unwrap_or(trimmed);
    let no_query = no_frag.split('?').next().unwrap_or(no_frag);
    let rest = no_query.strip_prefix("https://gemini.google.com/")?;
    let id = rest.strip_prefix("app/")?.trim_end_matches('/');
    if id.is_empty() || id.contains('/') {
        return None;
    }
    is_valid_chat_id(id).then(|| id.to_owned())
}

fn url_shows_chat(url: &str, chat_id: &str) -> bool {
    parse_chat_id_from_url(url).is_some_and(|id| id == chat_id)
}

async fn eval_json(cdp: &CdpClient, script: &str) -> Result<Value, String> {
    cdp.eval_json(script).await.map_err(|e| e.to_string())
}

fn parse_json_value(raw: Option<&Value>) -> Option<Value> {
    match raw {
        Some(Value::String(s)) => serde_json::from_str(s).ok(),
        Some(Value::Object(_)) => raw.cloned(),
        _ => None,
    }
}

/// Delete one Gemini conversation selected strictly by its exact chat id.
pub async fn delete_chat(
    cdp_port: u16,
    chat_id: &str,
    options: DeleteChatOptions,
) -> Result<DeleteChatResult, String> {
    if !is_valid_chat_id(chat_id) {
        return Err("invalid Gemini chat id (expected the /app/<id> path segment)".into());
    }
    let targets = list_targets(cdp_port, Duration::from_secs(3))
        .await
        .map_err(|e| format!("Chrome CDP on 127.0.0.1:{cdp_port} unavailable: {e}"))?;
    let pages: Vec<&CdpTarget> = targets
        .iter()
        .filter(|t| {
            t.target_type == "page"
                && t.web_socket_debugger_url.is_some()
                && t.url.starts_with("https://gemini.google.com/")
        })
        .collect();
    if pages.is_empty() {
        return Err(
            "no open Gemini tab; open a Gemini tab in the debug browser before deleting a chat"
                .into(),
        );
    }

    // Refuse to delete a conversation that is actively generating, waiting on approval, or
    // holds an unsent draft in any open tab.
    if let Some(chat_tab) = pages.iter().find(|t| url_shows_chat(&t.url, chat_id))
        && let Some(ws_url) = chat_tab.web_socket_debugger_url.as_deref()
        && let Ok(cdp) = CdpClient::connect(ws_url, Duration::from_secs(2)).await
        && let Ok(Ok(probe)) = tokio::time::timeout(
            Duration::from_secs(4),
            probe_page(&cdp, &DomSelectors::default()),
        )
        .await
    {
        if probe.generating {
            return Ok(DeleteChatResult::skipped(chat_id, "chat_is_generating"));
        }
        if probe.approval_card_visible {
            return Ok(DeleteChatResult::skipped(chat_id, "approval_card_visible"));
        }
        if probe.login_redirect || probe.captcha_required {
            return Err("Gemini tab is not ready (login redirect or captcha)".into());
        }
        if !probe.input_empty {
            return Ok(DeleteChatResult::skipped(chat_id, "draft_in_input"));
        }
    }

    let page = pages
        .iter()
        .find(|t| url_shows_chat(&t.url, chat_id))
        .or_else(|| {
            options
                .reset_tab_id
                .as_deref()
                .and_then(|id| pages.iter().find(|t| t.id == id))
        })
        .or_else(|| pages.iter().find(|t| t.url.contains("/app")))
        .or_else(|| pages.first())
        .expect("pages is non-empty");
    let ws_url = page
        .web_socket_debugger_url
        .as_deref()
        .ok_or_else(|| "selected Gemini tab has no CDP WebSocket URL".to_owned())?;
    let cdp = CdpClient::connect(ws_url, Duration::from_secs(3))
        .await
        .map_err(|e| format!("CDP connect failed: {e}"))?;

    let cid_json = serde_json::to_string(&format!("c_{chat_id}")).unwrap_or_else(|_| "\"\"".into());

    // Find the exact sidebar row by conversation id (opening the sidebar if needed).
    let find_item = format!(
        r#"(() => {{
            const cid = {cid_json};
            const itemSel = 'gem-nav-list-item[data-test-id="conversation"][data-conversation-id="' + cid + '"]';
            const item = document.querySelector(itemSel);
            if (item) {{
                item.scrollIntoView({{ block: 'center' }});
                return JSON.stringify({{ state: 'found', title: (item.innerText || '').replace(/\s+/g, ' ').trim().slice(0, 120) }});
            }}
            const btn = [...document.querySelectorAll('button')].find(b => {{
                const aria = b.getAttribute('aria-label') || '';
                return /open sidebar|open navigation|expand sidebar|展开侧边|打开侧边|打开边栏|展开边栏|显示边栏|开启边栏|显示侧边|展开导航/i.test(aria)
                    && b.getBoundingClientRect().width > 0;
            }});
            if (btn) {{ btn.click(); return JSON.stringify({{ state: 'opened_sidebar' }}); }}
            return JSON.stringify({{ state: 'missing' }});
        }})()"#
    );
    let mut title: Option<String> = None;
    let mut found = false;
    for _ in 0..24 {
        let val = eval_json(&cdp, &find_item).await?;
        if let Some(obj) = parse_json_value(Some(&val))
            && let Some(state) = obj.get("state").and_then(Value::as_str)
            && state == "found"
        {
            title = obj
                .get("title")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|t| !t.is_empty())
                .map(str::to_owned);
            found = true;
            break;
        }
        tokio::time::sleep(Duration::from_millis(250)).await;
    }
    if !found {
        return Ok(DeleteChatResult::skipped(
            chat_id,
            "conversation_not_found_in_sidebar",
        ));
    }

    // Open this row's actions menu.
    let click_actions = format!(
        r#"(() => {{
            const cid = {cid_json};
            const item = document.querySelector('gem-nav-list-item[data-test-id="conversation"][data-conversation-id="' + cid + '"]');
            if (!item) return 'missing';
            item.scrollIntoView({{ block: 'center' }});
            const btn = item.querySelector('gem-icon-button[data-test-id="actions-menu-button"] button, button[data-test-id="actions-menu-button"], gem-conversation-actions-menu-button button, button[aria-label*="更多选项"], button[aria-label*="More options"]');
            if (!btn) return 'no_menu_button';
            btn.click();
            return 'ok';
        }})()"#
    );
    let action_state = eval_json(&cdp, &click_actions)
        .await?
        .as_str()
        .unwrap_or("")
        .to_owned();
    if action_state != "ok" {
        return Ok(DeleteChatResult::skipped(
            chat_id,
            if action_state == "missing" {
                "conversation_disappeared"
            } else {
                "actions_menu_button_not_found"
            },
        ));
    }

    // Locate and click the delete menu item (by stable data-test-id, not localized text).
    let click_delete_button = r#"(() => {
        const btns = [...document.querySelectorAll('.cdk-overlay-pane button[data-test-id="delete-button"]')]
            .filter(b => b.getBoundingClientRect().width > 0 && b.getBoundingClientRect().height > 0);
        const b = btns[btns.length - 1];
        if (!b) return false;
        b.click();
        return true;
    })()"#;
    let mut delete_clicked = false;
    for _ in 0..20 {
        if eval_json(&cdp, click_delete_button).await?.as_bool() == Some(true) {
            delete_clicked = true;
            break;
        }
        tokio::time::sleep(Duration::from_millis(200)).await;
    }
    if !delete_clicked {
        let _ = cdp.press_key("Escape", "Escape", 27).await;
        return Ok(DeleteChatResult::skipped(
            chat_id,
            "delete_menu_item_not_found",
        ));
    }

    // Inspect the confirmation dialog before clicking.
    let find_dialog = r#"(() => {
        const dialogs = [...document.querySelectorAll('mat-dialog-container, [role="dialog"]')]
            .filter(d => d.getBoundingClientRect().width > 0 && d.getBoundingClientRect().height > 0);
        const d = dialogs[dialogs.length - 1];
        if (!d) return null;
        const text = (d.innerText || '').replace(/\s+/g, ' ').trim();
        const confirm = [...d.querySelectorAll('button')].find(b => /^(删除|Delete|刪除)$/.test((b.innerText || '').trim()));
        if (!confirm) return JSON.stringify({ text, has_confirm: false });
        const r = confirm.getBoundingClientRect();
        return JSON.stringify({ text, has_confirm: true, x: r.left + r.width / 2, y: r.top + r.height / 2 });
    })()"#;
    let mut dialog_click: Option<(f64, f64)> = None;
    let mut dialog_text = String::new();
    for _ in 0..20 {
        let val = eval_json(&cdp, find_dialog).await?;
        if let Some(obj) = parse_json_value(Some(&val)) {
            dialog_text = obj
                .get("text")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_owned();
            if obj.get("has_confirm").and_then(Value::as_bool) == Some(true)
                && let (Some(x), Some(y)) = (
                    obj.get("x").and_then(Value::as_f64),
                    obj.get("y").and_then(Value::as_f64),
                )
            {
                dialog_click = Some((x, y));
                break;
            }
        }
        tokio::time::sleep(Duration::from_millis(200)).await;
    }
    let Some((cx, cy)) = dialog_click else {
        let _ = cdp.press_key("Escape", "Escape", 27).await;
        return Err(format!(
            "delete confirmation dialog was not recognized; aborted without confirming (dialog: {dialog_text:?})"
        ));
    };
    let lower_dialog = dialog_text.to_lowercase();
    let is_delete_dialog = lower_dialog.contains("delete chat")
        || lower_dialog.contains("delete conversation")
        || dialog_text.contains("删除对话")
        || dialog_text.contains("刪除對話")
        || dialog_text.contains("删除此对话");
    if !is_delete_dialog {
        let _ = cdp.press_key("Escape", "Escape", 27).await;
        return Err(format!(
            "unexpected confirmation dialog; aborted without confirming (dialog: {dialog_text:?})"
        ));
    }
    let click_confirm = r#"(() => {
        const dialogs = [...document.querySelectorAll('mat-dialog-container, [role="dialog"]')]
            .filter(d => d.getBoundingClientRect().width > 0 && d.getBoundingClientRect().height > 0);
        const d = dialogs[dialogs.length - 1];
        if (!d) return false;
        const confirm = [...d.querySelectorAll('button')].find(b => /^(删除|Delete|刪除)$/.test((b.innerText || '').trim()));
        if (!confirm) return false;
        confirm.click();
        return true;
    })()"#;
    let _ = eval_json(&cdp, click_confirm).await?;

    // Verify the exact sidebar row disappeared.
    let check_gone = format!(
        r#"(() => {{
            const cid = {cid_json};
            return document.querySelector('gem-nav-list-item[data-test-id="conversation"][data-conversation-id="' + cid + '"]') ? false : true;
        }})()"#
    );
    let mut gone = false;
    for _ in 0..15 {
        tokio::time::sleep(Duration::from_millis(200)).await;
        if eval_json(&cdp, &check_gone).await?.as_bool() == Some(true) {
            gone = true;
            break;
        }
    }
    if !gone {
        // Fallback: some layouts require a trusted pointer click on the confirmation button.
        let _ = cdp.mouse_click(cx, cy).await;
        for _ in 0..20 {
            tokio::time::sleep(Duration::from_millis(200)).await;
            if eval_json(&cdp, &check_gone).await?.as_bool() == Some(true) {
                gone = true;
                break;
            }
        }
    }
    if !gone {
        return Err(
            "delete was confirmed but the conversation is still present in the sidebar; verify manually"
                .into(),
        );
    }

    // Optionally reset the delegate's own tab back to a blank new-chat page for reuse.
    if let Some(reset_id) = options.reset_tab_id.as_deref() {
        if page.id == reset_id && url_shows_chat(&page.url, chat_id) {
            let _ = cdp.navigate(GEMINI_NEW_CHAT_URL).await;
        } else if let Ok(latest) = list_targets(cdp_port, Duration::from_secs(2)).await
            && let Some(tab) = latest
                .iter()
                .find(|t| t.id == reset_id && url_shows_chat(&t.url, chat_id))
            && let Some(ws) = tab.web_socket_debugger_url.as_deref()
            && let Ok(tab_cdp) = CdpClient::connect(ws, Duration::from_secs(2)).await
        {
            let _ = tab_cdp.navigate(GEMINI_NEW_CHAT_URL).await;
        }
    }

    Ok(DeleteChatResult::deleted(chat_id, title))
}

/// Verify against the gateway that no delegate task is active. Returns Ok(true) when safe.
pub async fn gateway_has_no_active_tasks(port: u16) -> Result<bool, String> {
    #[derive(serde::Deserialize)]
    struct Health {
        #[serde(default)]
        active_task_ids: Vec<String>,
    }
    match crate::local_http::get_json::<Health>(port, "/health", Duration::from_secs(2)).await {
        Ok(h) => Ok(h.active_task_ids.is_empty()),
        Err(e) => Err(format!("gateway health unavailable: {e}")),
    }
}

/// Emit a compact JSON summary used by `gemlatch chat delete`.
pub fn result_json(result: &DeleteChatResult) -> String {
    if let Ok(v) = serde_json::to_value(result) {
        return v.to_string();
    }
    json!({
        "ok": result.ok,
        "deleted": result.deleted,
        "chat_id": result.chat_id,
    })
    .to_string()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_chat_id_only_from_gemini_app_url() {
        assert_eq!(
            parse_chat_id_from_url("https://gemini.google.com/app/053406fa022f87e6?hl=en"),
            Some("053406fa022f87e6".into())
        );
        assert_eq!(
            parse_chat_id_from_url("https://gemini.google.com/app/053406fa022f87e6#top"),
            Some("053406fa022f87e6".into())
        );
        assert_eq!(
            parse_chat_id_from_url("https://gemini.google.com/usage"),
            None
        );
        assert_eq!(
            parse_chat_id_from_url("https://evil.example/app/053406fa022f87e6"),
            None
        );
        assert_eq!(
            parse_chat_id_from_url("http://gemini.google.com/app/053406fa022f87e6"),
            None
        );
        assert!(!is_valid_chat_id("../other"));
        assert!(!is_valid_chat_id("short"));
    }

    #[test]
    fn result_json_omits_absent_optional_fields() {
        let res = DeleteChatResult::skipped("053406fa022f87e6", "draft_in_input");
        let parsed: Value = serde_json::from_str(&result_json(&res)).unwrap();
        assert_eq!(parsed["ok"], true);
        assert_eq!(parsed["deleted"], false);
        assert_eq!(parsed["reason"], "draft_in_input");
        assert!(parsed.get("title").is_none());
        assert!(parsed.get("detail").is_none());
    }
}
