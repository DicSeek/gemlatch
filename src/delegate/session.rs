use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::time::Duration;

use crate::clock::{SecondsFormat, Utc};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use tempfile::NamedTempFile;

use crate::cdp::{CdpClient, CdpTarget, close_tab, open_tab};
use crate::gemini_dom::{DomError, DomSelectors, probe_page};
use crate::local_http::{LocalHttpError, post_json};
use crate::runtime_state::validate_task_id;
use crate::task_bus::{McpHeartbeat, TaskRecord, TaskStatus};

use super::cdp_lease::{CdpTargetLease, CdpUiDispatchGuard};
use super::{DelegateError, DelegateErrorKind, GEMINI_APP_URL};

pub(super) const PAGE_BUDGET_BEFORE_OPEN: &str = "ego page budget reached before opening a tab";

const SESSION_REL_PATH: &str = ".mcp-trash/delegate-session.json";
const TASK_SESSIONS_DIR_REL: &str = ".mcp-trash/delegate-sessions";

#[derive(Clone, Debug, Default)]
pub(super) struct WebSessionMeta {
    pub(super) base_head: Option<String>,
    pub(super) model_source: Option<String>,
    pub(super) prompt_truncated_bytes: usize,
    pub(super) ui_mode: Option<String>,
    pub(super) web_model: Option<String>,
    pub(super) target_id: Option<String>,
    pub(super) send_phase: Option<String>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub(super) struct DelegateSession {
    pub(super) target_id: String,
    pub(super) chat_url: String,
    pub(super) mentioned_app: Option<String>,
    #[serde(default)]
    pub(super) ui_mode: Option<String>,
    #[serde(default)]
    pub(super) web_model: Option<String>,
    pub(super) updated_at: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(super) task_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(super) batch_id: Option<String>,
}

#[derive(Clone, Debug, Deserialize, serde::Serialize)]
pub(super) struct HealthResponse {
    #[serde(default)]
    pub(super) managed_recovery: Option<Value>,
    #[serde(default)]
    pub(super) snapshot_recovery: Option<Value>,
    #[serde(default)]
    pub(super) lease_error: Option<Value>,
    pub(super) status: String,
    #[serde(default)]
    pub(super) version: Option<String>,
    #[serde(default)]
    pub(super) tools: Option<usize>,
    pub(super) delegate: Option<bool>,
    #[serde(default)]
    pub(super) web_lead: Option<bool>,
    #[serde(default)]
    pub(super) max_global_workers: Option<usize>,
    #[serde(default)]
    pub(super) redaction: Option<bool>,
    pub(super) root: Option<String>,
    #[serde(default)]
    pub(super) fs_mode: Option<String>,
}

#[derive(Clone, Debug, Deserialize, serde::Serialize)]
pub(super) struct SubmitResponse {
    #[serde(default)]
    pub(super) base_head: Option<String>,
    #[serde(default)]
    pub(super) prompt_truncated_bytes: usize,
    pub(super) task_id: String,
    pub(super) seq: u64,
    #[serde(default)]
    pub(super) report_path: Option<PathBuf>,
    #[serde(default)]
    pub(super) root: Option<PathBuf>,
    #[serde(default)]
    pub(super) isolation_branch: Option<String>,
}

#[derive(Clone, Debug, Deserialize)]
pub(super) struct TaskEnvelope {
    pub(super) task: TaskRecord,
    pub(super) mcp_heartbeat: McpHeartbeat,
    pub(super) seq: u64,
    #[serde(default)]
    pub(super) delegate_report: Option<super::DelegateReport>,
    pub(super) ledger_summary: Option<String>,
}

pub(super) struct FinalizeRemoteInput<'a> {
    pub(super) status: TaskStatus,
    pub(super) summary: Option<&'a str>,
    pub(super) changed_files: &'a [String],
    pub(super) verification: Option<&'a str>,
    pub(super) blockers: &'a [String],
    pub(super) questions: &'a [String],
    pub(super) risk_points: &'a [String],
    pub(super) abort_inflight: bool,
    pub(super) approval_card: bool,
    pub(super) actual_model: Option<&'a str>,
    pub(super) error_code: Option<&'a str>,
    pub(super) duration_ms: Option<u64>,
    pub(super) approval_tool: Option<&'a str>,
}

impl<'a> FinalizeRemoteInput<'a> {
    pub(super) fn new(status: TaskStatus, summary: &'a str) -> Self {
        Self {
            status,
            summary: Some(summary),
            changed_files: &[],
            verification: None,
            blockers: &[],
            questions: &[],
            risk_points: &[],
            abort_inflight: false,
            approval_card: false,
            actual_model: None,
            error_code: None,
            duration_ms: None,
            approval_tool: None,
        }
    }
}

pub(super) fn classify_http_error(err: &LocalHttpError, context: &str) -> DelegateError {
    match err {
        LocalHttpError::HttpStatus { status: 413, .. } | LocalHttpError::ResourceLimit { .. } => {
            DelegateError::new(DelegateErrorKind::LocalError, format!("{context}: {err}"))
        }
        LocalHttpError::HttpStatus { status: 409, body } => DelegateError::new(
            DelegateErrorKind::WorkspaceConflict,
            format!("{context}: HTTP 409: {body}"),
        ),
        LocalHttpError::HttpStatus { status: 403, body } => DelegateError::new(
            DelegateErrorKind::GatewayUnreachable,
            format!("{context}: HTTP 403: {body}"),
        ),
        LocalHttpError::HttpStatus { status: 400, body } => DelegateError::new(
            DelegateErrorKind::LocalError,
            format!("{context}: HTTP 400: {body}"),
        ),
        _ => DelegateError::new(
            DelegateErrorKind::GatewayUnreachable,
            format!("{context}: {err}"),
        ),
    }
}

pub(super) fn classify_dom_error(err: DomError) -> DelegateError {
    if let DomError::ModelCandidatesMismatch { available, .. } = &err
        && let Some(label) = available
            .iter()
            .find(|label| crate::gemini_dom::has_model_limit_marker(label))
    {
        let clean = crate::gemini_dom::clean_limit_label(label);
        let mut error = DelegateError::new(
            DelegateErrorKind::RateLimited,
            format!("{err} (quota limit: {clean})"),
        )
        .with_send_phase("not_sent");
        error.retry_after_sec =
            crate::gemini_dom::model_limit_retry_after_sec(&clean, &jiff::ZonedDateTime::now());
        return error;
    }
    let kind = match &err {
        DomError::UiModeMismatch { .. }
        | DomError::ModelMismatch { .. }
        | DomError::ModelCandidatesMismatch { .. }
        | DomError::ModelUnverifiable { .. } => DelegateErrorKind::GateMismatch,
        DomError::Selectors(_) => DelegateErrorKind::LocalError,
        DomError::Cdp(_)
        | DomError::InputNotFound
        | DomError::MentionNotSelected(_)
        | DomError::SendFailed
        | DomError::DispatchBlocked(_)
        | DomError::ApprovalRequired { .. }
        | DomError::AttachmentFailed(_) => DelegateErrorKind::CdpUnavailable,
    };
    DelegateError::new(kind, err.to_string())
}

pub fn is_gemini_host_url(url: &str) -> bool {
    let trimmed = url.trim();
    let rest = trimmed
        .strip_prefix("https://")
        .or_else(|| trimmed.strip_prefix("http://"))
        .unwrap_or("");
    if rest.is_empty() {
        return false;
    }
    let authority = match rest.find(['/', '?', '#']) {
        Some(idx) => &rest[..idx],
        None => rest,
    };
    if authority.contains('@') {
        return false;
    }
    let host = authority.split(':').next().unwrap_or("");
    host.eq_ignore_ascii_case("gemini.google.com")
}

fn split_gemini_url_parts(url: &str) -> Option<(&str, &str, &str, Option<&str>)> {
    if !is_gemini_host_url(url) {
        return None;
    }
    let trimmed = url.trim();
    let no_frag = trimmed.split('#').next().unwrap_or(trimmed);
    let (scheme, rest) = if let Some(r) = no_frag.strip_prefix("https://") {
        ("https", r)
    } else {
        ("http", no_frag.strip_prefix("http://")?)
    };
    let (authority, path_and_query) = match rest.find(['/', '?']) {
        Some(idx) => (&rest[..idx], &rest[idx..]),
        None => (rest, ""),
    };
    let (path_raw, query) = match path_and_query.split_once('?') {
        Some((p, q)) => (p, Some(q)),
        None => (path_and_query, None),
    };
    let norm_path = path_raw.trim_end_matches('/');
    Some((scheme, authority, norm_path, query))
}

fn non_hl_query_params(query: Option<&str>) -> Vec<&str> {
    let Some(q) = query else {
        return Vec::new();
    };
    let mut params: Vec<&str> = q
        .split('&')
        .filter(|p| !p.is_empty())
        .filter(|p| {
            let key = p.split('=').next().unwrap_or("");
            !key.eq_ignore_ascii_case("hl")
        })
        .collect();
    params.sort_unstable();
    params
}

pub fn gemini_tab_urls_match(candidate: &str, requested: &str) -> bool {
    let (Some((c_scheme, c_auth, c_path, c_query)), Some((r_scheme, r_auth, r_path, r_query))) = (
        split_gemini_url_parts(candidate),
        split_gemini_url_parts(requested),
    ) else {
        return false;
    };
    if c_scheme != r_scheme || !c_auth.eq_ignore_ascii_case(r_auth) || c_path != r_path {
        return false;
    }
    if r_query.is_none_or(str::is_empty) {
        return true;
    }
    non_hl_query_params(c_query) == non_hl_query_params(r_query)
}

pub fn is_specific_gemini_chat_url(url: &str) -> bool {
    let trimmed = url.trim();
    let rest = trimmed
        .strip_prefix("https://")
        .or_else(|| trimmed.strip_prefix("http://"))
        .unwrap_or("");
    if rest.is_empty() {
        return false;
    }
    let (authority, path_and_query) = match rest.find(['/', '?', '#']) {
        Some(idx) => (&rest[..idx], &rest[idx..]),
        None => (rest, ""),
    };
    let host = authority.split(':').next().unwrap_or("");
    if !host.eq_ignore_ascii_case("gemini.google.com") {
        return false;
    }
    let path = path_and_query.split(['?', '#']).next().unwrap_or("");
    let segments: Vec<&str> = path.split('/').filter(|s| !s.is_empty()).collect();
    match segments.as_slice() {
        ["app", id] => !id.is_empty(),
        ["u", user_idx, "app", id] => {
            !user_idx.is_empty() && user_idx.bytes().all(|b| b.is_ascii_digit()) && !id.is_empty()
        }
        _ => false,
    }
}

pub fn is_fresh_gemini_app_url(url: &str) -> bool {
    let trimmed = url.trim();
    let rest = trimmed
        .strip_prefix("https://")
        .or_else(|| trimmed.strip_prefix("http://"))
        .unwrap_or("");
    if rest.is_empty() {
        return false;
    }
    let (authority, path_and_query) = match rest.find(['/', '?', '#']) {
        Some(idx) => (&rest[..idx], &rest[idx..]),
        None => (rest, ""),
    };
    let host = authority.split(':').next().unwrap_or("");
    if !host.eq_ignore_ascii_case("gemini.google.com") {
        return false;
    }
    let path = path_and_query.split(['?', '#']).next().unwrap_or("");
    let segments: Vec<&str> = path.split('/').filter(|s| !s.is_empty()).collect();
    match segments.as_slice() {
        ["app"] => true,
        ["u", user_idx, "app"] => {
            !user_idx.is_empty() && user_idx.bytes().all(|b| b.is_ascii_digit())
        }
        _ => false,
    }
}

pub(super) fn maybe_update_session_chat_url(
    persist_session: bool,
    workspace_root: Option<&Path>,
    session: &mut DelegateSession,
    last_saved_url: &mut String,
    candidate_url: &str,
    task_scoped: Option<&str>,
) {
    if !is_specific_gemini_chat_url(candidate_url) || candidate_url == *last_saved_url {
        return;
    }
    session.chat_url = candidate_url.to_owned();
    session.updated_at = Utc::now().to_rfc3339_opts(SecondsFormat::Millis, true);
    if persist_session && let Some(root) = workspace_root {
        let _ = match task_scoped {
            Some(task_id) => save_session_for_task(root, task_id, session),
            None => save_session(root, session),
        };
    }
    *last_saved_url = candidate_url.to_owned();
}

async fn idle_tab_input_is_empty(cdp: &CdpClient, selectors: &DomSelectors) -> bool {
    let sel_json = serde_json::to_string(&selectors.input).unwrap_or_else(|_| "[]".into());
    let script = format!(
        r#"(() => {{
            const isVis = (el) => {{
                if (!el) return false;
                const st = getComputedStyle(el);
                if (st.display === 'none' || st.visibility === 'hidden' || st.opacity === '0') return false;
                const r = el.getBoundingClientRect();
                return r.width > 0 && r.height > 0;
            }};
            for (const q of {sel_json}) {{
                for (const el of document.querySelectorAll(q)) {{
                    if (isVis(el)) return (el.innerText || '').trim().length === 0;
                }}
            }}
            return false;
        }})()"#
    );
    tokio::time::timeout(Duration::from_secs(2), cdp.eval_json(&script))
        .await
        .ok()
        .and_then(Result::ok)
        .and_then(|v| v.as_bool())
        .unwrap_or(false)
}

#[allow(clippy::too_many_arguments)]
pub(super) async fn select_or_open_leased_tab(
    cdp_port: u16,
    targets: &[CdpTarget],
    session: Option<&DelegateSession>,
    reuse_session: Option<&DelegateSession>,
    continue_chat: bool,
    tab_url: Option<&str>,
    selectors: &DomSelectors,
    task_id: &str,
    batch_id: Option<&str>,
    ttl_sec: u64,
    ui_lock_timeout: Duration,
) -> Result<(CdpTarget, bool, bool, CdpTargetLease), String> {
    let pages: Vec<&CdpTarget> = targets
        .iter()
        .filter(|t| t.target_type == "page" && t.web_socket_debugger_url.is_some())
        .collect();
    if let Some(requested_url) = tab_url {
        let mut matched_any = false;
        let matches: Vec<_> = pages
            .iter()
            .filter(|t| gemini_tab_urls_match(&t.url, requested_url))
            .collect();
        if matches.len() > 1 {
            return Err("multiple tabs match --tab-url; keep one tab for that conversation".into());
        }
        for found in matches {
            matched_any = true;
            match CdpTargetLease::try_acquire(cdp_port, &found.id, task_id, batch_id, ttl_sec) {
                Ok(Some(lease)) => return Ok(((*found).clone(), true, false, lease)),
                Ok(None) => continue,
                Err(err) => return Err(format!("failed to acquire CDP target lease: {err}")),
            }
        }
        if matched_any {
            return Err(
                "target tab matching --tab-url is currently leased by another active worker".into(),
            );
        }
        return Err(
            "no open Gemini tab matched --tab-url; open the exact conversation in the connected browser and retry".into(),
        );
    }
    if continue_chat {
        let mut matched_any = false;
        if let Some(sess) = session.filter(|sess| is_specific_gemini_chat_url(&sess.chat_url)) {
            let mut matches: Vec<_> = pages
                .iter()
                .copied()
                .filter(|tab| gemini_tab_urls_match(&tab.url, &sess.chat_url))
                .collect();
            // A target id is only a preference among tabs with the correct conversation.
            matches.sort_by_key(|tab| tab.id != sess.target_id);
            if matches.len() > 1 && matches.iter().any(|tab| tab.id.starts_with("ego://")) {
                if matches[0].id != sess.target_id {
                    return Err("multiple ego tabs match the previous conversation and the saved target is absent".into());
                }
                matches.truncate(1);
            }
            for found in matches {
                matched_any = true;
                match CdpTargetLease::try_acquire(cdp_port, &found.id, task_id, batch_id, ttl_sec) {
                    Ok(Some(lease)) => return Ok((found.clone(), true, false, lease)),
                    Ok(None) => continue,
                    Err(err) => return Err(format!("failed to acquire CDP target lease: {err}")),
                }
            }
        }
        return Err(if matched_any {
            "target tab for --continue is currently leased by another active worker".into()
        } else {
            "no matching previous delegate session conversation found for --continue; start a fresh chat with --new-chat".into()
        });
    }
    // Reuse an already-hydrated idle fresh `/app` landing tab when available to avoid
    // cold-booting heavy Gemini landing pages and piling up orphan tabs.
    for candidate in pages.iter().filter(|t| is_fresh_gemini_app_url(&t.url)) {
        let Some(ws_url) = candidate.web_socket_debugger_url.as_deref() else {
            continue;
        };
        let lease = match CdpTargetLease::try_acquire(
            cdp_port,
            &candidate.id,
            task_id,
            batch_id,
            ttl_sec,
        ) {
            Ok(Some(lease)) => lease,
            Ok(None) => continue,
            Err(err) => return Err(format!("failed to acquire CDP target lease: {err}")),
        };
        let Ok(cdp) = CdpClient::connect(ws_url, Duration::from_secs(2)).await else {
            drop(lease);
            continue;
        };
        let Ok(Ok(probe)) =
            tokio::time::timeout(Duration::from_secs(2), probe_page(&cdp, selectors)).await
        else {
            drop(lease);
            continue;
        };
        let url_ok = probe.url.is_empty() || is_fresh_gemini_app_url(&probe.url);
        if url_ok
            && probe.input_ready
            && probe.reply_count == 0
            && !probe.generating
            && !probe.approval_card_visible
            && !probe.login_redirect
            && !probe.captcha_required
            && !probe.rate_limited
            && idle_tab_input_is_empty(&cdp, selectors).await
        {
            return Ok(((*candidate).clone(), false, false, lease));
        }
        drop(lease);
    }
    // For a fresh chat, reuse the previous delegate session tab (navigating it back to
    // a blank /app page) instead of piling up a new tab per dispatch. Only reuse it
    // when it is idle and has no draft typed by the user.
    if let Some(sess) = reuse_session
        && let Some(found) = pages.iter().find(|t| {
            !t.id.starts_with("ego://")
                && (t.id == sess.target_id
                    || (!sess.chat_url.is_empty() && gemini_tab_urls_match(&t.url, &sess.chat_url)))
        })
        && let Ok(Some(lease)) =
            CdpTargetLease::try_acquire(cdp_port, &found.id, task_id, batch_id, ttl_sec)
    {
        let reusable = if let Some(ws_url) = found.web_socket_debugger_url.as_deref()
            && let Ok(cdp) = CdpClient::connect(ws_url, Duration::from_secs(2)).await
            && let Ok(Ok(probe)) =
                tokio::time::timeout(Duration::from_secs(2), probe_page(&cdp, selectors)).await
        {
            !probe.generating
                && !probe.approval_card_visible
                && !probe.login_redirect
                && !probe.captcha_required
                && !probe.rate_limited
                && idle_tab_input_is_empty(&cdp, selectors).await
                && cdp.navigate(GEMINI_APP_URL).await.is_ok()
        } else {
            false
        };
        if reusable {
            let mut reused = (*found).clone();
            reused.url = GEMINI_APP_URL.to_string();
            return Ok((reused, false, false, lease));
        }
        drop(lease);
    }
    let _ui_guard = CdpUiDispatchGuard::acquire(cdp_port, ui_lock_timeout)
        .await
        .map_err(|e| format!("failed to acquire CDP UI dispatch lock: {e}"))?;
    for attempt in 0..crate::task_bus::MAX_CONCURRENT_TASKS {
        let tab = match open_tab(cdp_port, GEMINI_APP_URL, Duration::from_secs(5)).await {
            Ok(tab) => tab,
            Err(crate::cdp::CdpError::EgoPageBudget) if attempt == 0 => {
                return Err(PAGE_BUDGET_BEFORE_OPEN.into());
            }
            Err(error) => return Err(format!("failed to open Gemini tab via CDP: {error}")),
        };
        match CdpTargetLease::try_acquire(cdp_port, &tab.id, task_id, batch_id, ttl_sec) {
            Ok(Some(lease)) => return Ok((tab, false, true, lease)),
            Ok(None) => {
                // Another concurrent worker observed and leased this fresh `/app` tab
                // before our `open_tab` response returned; preserve that worker's tab
                // and open a fresh one for this task.
                continue;
            }
            Err(err) => {
                let _ = close_tab(cdp_port, &tab.id, Duration::from_secs(2)).await;
                return Err(format!("failed to lease newly opened Gemini tab: {err}"));
            }
        }
    }
    Err("newly opened Gemini tab could not be leased".into())
}

pub(super) async fn cancel_remote(
    port: u16,
    task_id: &str,
    abort_inflight: bool,
) -> Result<(), String> {
    post_json::<Value>(
        port,
        &format!("/local/tasks/{task_id}/cancel"),
        &json!({ "abort_inflight": abort_inflight }),
        Duration::from_secs(3),
    )
    .await
    .map(|_| ())
    .map_err(|e| e.to_string())
}

pub(super) async fn finalize_remote(
    port: u16,
    task_id: &str,
    input: FinalizeRemoteInput<'_>,
) -> Result<TaskStatus, String> {
    Box::pin(confirm_remote(port, task_id, input)).await
}

async fn confirm_remote(
    port: u16,
    task_id: &str,
    input: FinalizeRemoteInput<'_>,
) -> Result<TaskStatus, String> {
    let mut payload = json!({
        "status": input.status,
        "summary": input.summary,
        "changed_files": input.changed_files,
        "verification": input.verification,
        "blockers": input.blockers,
        "questions": input.questions,
        "risk_points": input.risk_points,
        "abort_inflight": input.abort_inflight,
    });
    if input.approval_card {
        payload["approval_card"] = Value::Bool(true);
    }
    if let Some(model) = input.actual_model {
        payload["actual_model"] = Value::String(model.to_owned());
    }
    if let Some(code) = input.error_code {
        payload["error_code"] = Value::String(code.to_owned());
    }
    if let Some(ms) = input.duration_ms {
        payload["duration_ms"] = json!(ms);
    }
    if let Some(tool) = input.approval_tool {
        payload["approval_tool"] = Value::String(tool.to_owned());
    }
    #[derive(Deserialize)]
    struct Confirmation {
        task_id: String,
        status: TaskStatus,
        seq: u64,
    }
    let path = format!("/local/tasks/{task_id}");
    let limit = Duration::from_secs(3);
    for attempt in 0..2 {
        let posted =
            post_json::<Confirmation>(port, &format!("{path}/finalize"), &payload, limit).await;
        if let Ok(confirmation) = &posted
            && confirmation.task_id == task_id
            && confirmation.status.is_terminal()
            && confirmation.seq > 0
        {
            return Ok(confirmation.status);
        }
        let snapshot = crate::local_http::get_json::<TaskEnvelope>(port, &path, limit)
            .await
            .map_err(|e| format!("finalization unconfirmed for {task_id}: {e}"))?;
        if snapshot.task.task_id != task_id {
            return Err("finalization returned another task ID".into());
        }
        if snapshot.task.status.is_terminal() {
            return Ok(snapshot.task.status);
        }
        if attempt == 1
            || matches!(
                posted,
                Err(LocalHttpError::HttpStatus {
                    status: 400..=499,
                    ..
                })
            )
        {
            break;
        }
    }
    Err(format!(
        "finalization unconfirmed for {task_id}. Check the task status before retrying."
    ))
}

pub(super) fn named_ego_session() -> bool {
    crate::ego_bridge::driver_mode() != "cdp"
        && crate::ego_bridge::ego_space_name() != crate::ego_bridge::DEFAULT_EGO_SPACE
}

fn session_path(root: &Path) -> Option<PathBuf> {
    let trash = root.join(".mcp-trash");
    let file = if named_ego_session() {
        let space = crate::ego_bridge::ego_space_name();
        let digest = super::cdp_lease::sha256_hex(&space);
        trash.join(format!("delegate-session-{digest}.json"))
    } else {
        root.join(SESSION_REL_PATH)
    };
    for p in [&trash, &file] {
        if fs::symlink_metadata(p).is_ok_and(|m| m.file_type().is_symlink()) {
            return None;
        }
    }
    Some(file)
}

pub(super) fn load_session(root: &Path) -> Option<DelegateSession> {
    let path = session_path(root)?;
    serde_json::from_slice(&fs::read(path).ok()?).ok()
}

pub(super) fn save_session(root: &Path, session: &DelegateSession) -> Result<(), String> {
    let path = session_path(root).ok_or_else(|| "unsafe session storage path".to_owned())?;
    let parent = path.parent().ok_or_else(|| "missing parent".to_owned())?;
    fs::create_dir_all(parent).map_err(|e| e.to_string())?;
    let mut temp = NamedTempFile::new_in(parent).map_err(|e| e.to_string())?;
    temp.write_all(&serde_json::to_vec_pretty(session).map_err(|e| e.to_string())?)
        .map_err(|e| e.to_string())?;
    temp.as_file().sync_all().map_err(|e| e.to_string())?;
    temp.persist(&path).map_err(|e| e.error.to_string())?;
    Ok(())
}

fn task_session_path(root: &Path, task_id: &str) -> Result<PathBuf, String> {
    validate_task_id(task_id).map_err(|e| e.to_string())?;
    let trash = root.join(".mcp-trash");
    let sessions_dir = root.join(TASK_SESSIONS_DIR_REL);
    let file = sessions_dir.join(format!("{task_id}.json"));
    for p in [&trash, &sessions_dir, &file] {
        if fs::symlink_metadata(p).is_ok_and(|m| m.file_type().is_symlink()) {
            return Err("unsafe task session storage path".to_owned());
        }
    }
    Ok(file)
}

pub(super) fn load_session_for_task(root: &Path, task_id: &str) -> Option<DelegateSession> {
    let path = task_session_path(root, task_id).ok()?;
    let session: DelegateSession = serde_json::from_slice(&fs::read(path).ok()?).ok()?;
    is_gemini_host_url(&session.chat_url).then_some(session)
}

pub(super) fn load_session_for_chat(root: &Path, url: &str) -> Option<DelegateSession> {
    if !is_specific_gemini_chat_url(url) {
        return None;
    }
    let matches_chat = |session: &DelegateSession| gemini_tab_urls_match(&session.chat_url, url);
    let current = load_session(root).filter(matches_chat);
    let history = fs::read_dir(root.join(TASK_SESSIONS_DIR_REL))
        .into_iter()
        .flatten()
        .filter_map(Result::ok)
        .filter_map(|entry| {
            let name = entry.file_name();
            let task_id = name.to_str()?.strip_suffix(".json")?;
            load_session_for_task(root, task_id)
        })
        .filter(matches_chat);
    current
        .into_iter()
        .chain(history)
        .max_by_key(|session| session.updated_at.parse::<jiff::Timestamp>().ok())
}

pub(super) fn save_session_for_task(
    root: &Path,
    task_id: &str,
    session: &DelegateSession,
) -> Result<(), String> {
    if !is_gemini_host_url(&session.chat_url) {
        return Err("session chat_url must be on gemini.google.com".to_owned());
    }
    let path = task_session_path(root, task_id)?;
    let parent = path.parent().ok_or_else(|| "missing parent".to_owned())?;
    fs::create_dir_all(parent).map_err(|e| e.to_string())?;
    // Re-check after create_dir_all in case a component was replaced.
    let path = task_session_path(root, task_id)?;
    let mut temp = NamedTempFile::new_in(parent).map_err(|e| e.to_string())?;
    temp.write_all(&serde_json::to_vec_pretty(session).map_err(|e| e.to_string())?)
        .map_err(|e| e.to_string())?;
    temp.as_file().sync_all().map_err(|e| e.to_string())?;
    temp.persist(&path).map_err(|e| e.error.to_string())?;
    if named_ego_session() {
        save_session(root, session)?;
    }
    Ok(())
}
