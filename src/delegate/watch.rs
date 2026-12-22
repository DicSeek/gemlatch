use std::io::Write;
use std::time::{Duration, Instant};

use serde_json::{Value, json};

use crate::cdp::{CdpClient, list_recovery_targets};
use crate::gemini_dom::{DomSelectors, PageProbe, page_probe_script};
use crate::local_http::get_json;
use crate::runtime_state::validate_task_id;
use crate::task_bus::{BrowserRecovery, result_delimiters, task_notification_marker};

use super::watch_notifications::{DesktopNotification, desktop_notification};
use super::{gemini_tab_urls_match, is_specific_gemini_chat_url};

const TAB_PROBE_INTERVAL: Duration = Duration::from_secs(5);
const TAB_PROBE_TIMEOUT: Duration = Duration::from_secs(4);
const REPORT_GRACE: Duration = Duration::from_secs(15);
const NOTIFICATION_GRACE: Duration = Duration::from_secs(6);

pub async fn run_task_notify(port: u16, task_id: &str, callback: &str) -> i32 {
    match notify(port, task_id, callback).await {
        Ok(()) => 0,
        Err(error) => {
            eprintln!("gemlatch task notify: {error}");
            1
        }
    }
}

async fn notify(
    port: u16,
    task_id: &str,
    callback: &str,
) -> Result<(), Box<dyn std::error::Error>> {
    validate_task_id(task_id)?;
    let uri: axum::http::Uri = callback.parse()?;
    let host = uri.host().unwrap_or_default();
    crate::local_http::validate_loopback_host(host)?;
    if uri.scheme_str() != Some("http") {
        return Err("callback must use loopback HTTP".into());
    }
    let callback_port = uri.port_u16().unwrap_or(80);
    let path = uri.path_and_query().map_or("/", |path| path.as_str());
    let mut seq = 0;
    let mut previous = None;
    loop {
        let route = format!("/local/tasks/{task_id}/wait?after_seq={seq}&timeout_ms=25000");
        let snapshot = get_json::<Value>(port, &route, Duration::from_secs(30)).await?;
        seq = snapshot["seq"].as_u64().unwrap_or(seq);
        let terminal = snapshot["activity"] == "terminal";
        let kind = if snapshot["task"]["status"] == "rate_limited"
            || snapshot["activity"] == "rate_limited"
        {
            Some("rate_limited")
        } else if terminal {
            Some("terminal")
        } else if snapshot["activity"] == "interrupted" {
            Some("interrupted")
        } else {
            None
        };
        if let Some(kind) = kind.filter(|kind| Some(*kind) != previous || terminal) {
            let task_seq = snapshot["task"]["seq"].as_u64().unwrap_or(seq);
            let event = json!({
                "event_id": format!("{task_id}:{task_seq}:{kind}"),
                "task_id": task_id,
                "event": kind,
                "terminal": terminal,
                "status": snapshot["task"]["status"],
                "seq": task_seq,
            });
            let response = crate::local_http::request_raw(
                callback_port,
                "POST",
                path,
                Some(&event.to_string()),
                Duration::from_secs(5),
            )
            .await?;
            if !(200..300).contains(&response.status) {
                return Err(format!("callback returned HTTP {}", response.status).into());
            }
        }
        if terminal {
            return Ok(());
        }
        previous = kind;
    }
}

pub async fn run_task_watch(port: u16, task_id: &str) -> i32 {
    watch(port, task_id, false, false).await
}

pub async fn run_task_watch_live(port: u16, task_id: &str, browser_notifications: bool) -> i32 {
    watch(port, task_id, true, browser_notifications).await
}

async fn watch(port: u16, task_id: &str, live_tab: bool, browser_notifications: bool) -> i32 {
    if let Err(error) = validate_task_id(task_id) {
        eprintln!("gemlatch task watch: {error}");
        return 1;
    }
    let mut after_seq = 0;
    let mut previous = Value::Null;
    let mut tab_reading = Value::Null;
    let mut desktop_reading: Option<DesktopNotification> = None;
    let mut web_matched = false;
    let mut chat_url = None;
    let mut next_probe = Instant::now();
    let mut terminal_since = None;
    loop {
        let path = format!("/local/tasks/{task_id}/wait?after_seq={after_seq}&timeout_ms=2000");
        let snapshot = match get_json::<Value>(port, &path, Duration::from_secs(5)).await {
            Ok(snapshot) => snapshot,
            Err(error) => {
                eprintln!("gemlatch task watch: {error}");
                return 1;
            }
        };
        let task = &snapshot["task"];
        let terminal = snapshot["activity"] == "terminal";
        let first_terminal = terminal && terminal_since.is_none();
        if first_terminal {
            terminal_since = Some(Instant::now());
        }
        after_seq = snapshot["seq"].as_u64().unwrap_or(after_seq);
        let mut event = json!({
            "task_id": task_id,
            "seq": after_seq,
            "status": task["status"],
            "activity": snapshot["activity"],
            "dispatch_phase": task["dispatch_phase"],
            "browser": task["browser_observation"],
            "worker_claimed": snapshot["worker_claimed"],
            "acceptance_passed": snapshot["acceptance_passed"],
            "progress": snapshot["progress"],
            "delegate_report": snapshot["delegate_report"],
        });
        if live_tab {
            event["formal_receipt"] = task["report"]["formal_receipt"].clone();
            if first_terminal || Instant::now() >= next_probe {
                let marker = browser_notifications.then(|| {
                    if let Some(nonce) = task["nonce"].as_str() {
                        result_delimiters(nonce).0
                    } else {
                        task_notification_marker(task_id)
                    }
                });
                let web_probe = read_original_tab(
                    &snapshot,
                    task_id,
                    chat_url.as_deref(),
                    browser_notifications,
                    marker.as_deref(),
                );
                if browser_notifications {
                    let created_at = task["created_at"]
                        .as_str()
                        .and_then(|value| value.parse().ok());
                    let (tab, desktop) =
                        tokio::join!(web_probe, desktop_notification(marker.clone(), created_at),);
                    tab_reading = tab;
                    if !desktop_reading
                        .as_ref()
                        .is_some_and(DesktopNotification::matched)
                        || desktop.matched()
                    {
                        desktop_reading = Some(desktop);
                    }
                    web_matched |= tab_reading["browser_notification"] == "matched";
                } else {
                    tab_reading = web_probe.await;
                }
                if let Some(url) = tab_reading["chat_url"].as_str() {
                    chat_url.get_or_insert_with(|| url.to_owned());
                }
                next_probe = Instant::now() + TAB_PROBE_INTERVAL;
            }
            event["live_tab"] = tab_reading.clone();
        }
        if browser_notifications {
            let mut matched_sources = Vec::new();
            if web_matched {
                matched_sources.push("web");
            }
            if desktop_reading
                .as_ref()
                .is_some_and(DesktopNotification::matched)
            {
                matched_sources.push("windows");
            }
            event["notifications"] = json!({
                "matched_sources": matched_sources,
                "web": tab_reading["browser_notification"].as_str().unwrap_or("unavailable"),
                "windows": desktop_reading,
            });
        }
        if event != previous {
            let mut out = std::io::stdout().lock();
            if writeln!(out, "{event}").and_then(|_| out.flush()).is_err() {
                return 1;
            }
            previous = event;
        }
        if let Some(since) = terminal_since {
            let waiting_for_report = live_tab
                && task["managed"] == true
                && snapshot["delegate_report"].is_null()
                && since.elapsed() < REPORT_GRACE;
            let waiting_for_page = live_tab && tab_reading["reason"] == "generating";
            let waiting_for_notification = browser_notifications
                && !web_matched
                && (desktop_reading
                    .as_ref()
                    .is_some_and(DesktopNotification::awaiting_match)
                    || matches!(
                        tab_reading["browser_notification"].as_str(),
                        Some("none" | "unlinked")
                    ))
                && !desktop_reading
                    .as_ref()
                    .is_some_and(DesktopNotification::matched)
                && since.elapsed() < NOTIFICATION_GRACE;
            if !waiting_for_report && !waiting_for_page && !waiting_for_notification {
                return 0;
            }
            // The gateway returns terminal snapshots immediately.
            let delay = if waiting_for_report {
                Duration::from_millis(400)
            } else {
                TAB_PROBE_INTERVAL
            };
            tokio::time::sleep(delay).await;
        }
    }
}

async fn read_original_tab(
    snapshot: &Value,
    task_id: &str,
    observed_url: Option<&str>,
    browser_notifications: bool,
    result_marker: Option<&str>,
) -> Value {
    let task = &snapshot["task"];
    let Ok(binding) = serde_json::from_value::<BrowserRecovery>(task["browser_recovery"].clone())
    else {
        return unavailable("target_not_bound");
    };
    let Some(target) = binding
        .target_id
        .as_deref()
        .or_else(|| task["browser_observation"]["approval"]["target_id"].as_str())
        .or_else(|| snapshot["delegate_report"]["target_id"].as_str())
        .filter(|id| !id.is_empty())
    else {
        return unavailable("target_not_bound");
    };
    let chat_url = observed_url
        .or_else(|| task["recovered_chat_url"].as_str())
        .or_else(|| snapshot["delegate_report"]["chat_url"].as_str())
        .filter(|url| is_specific_gemini_chat_url(url));
    let probe = watch_probe_script(
        &binding.selectors,
        task_id,
        browser_notifications,
        result_marker,
    );
    let mut reading = if let Some(space) = binding.ego_space.as_deref() {
        let Some((target_space, raw_target)) = target
            .strip_prefix("ego://")
            .and_then(|id| id.rsplit_once('/'))
        else {
            return unavailable("target_binding_mismatch");
        };
        if target_space != space || raw_target.is_empty() {
            return unavailable("target_binding_mismatch");
        }
        crate::ego_bridge::run_state_in_space(
            space,
            "inspectTaskTarget",
            json!({
                "targetId": raw_target,
                "taskId": task_id,
                "url": chat_url,
                "watch": true,
                "probe": probe,
            }),
            TAB_PROBE_TIMEOUT,
        )
        .await
        .unwrap_or_else(|error| {
            if crate::ego_bridge::is_user_in_control_error(&error) {
                unavailable("user_in_control")
            } else {
                unavailable("probe_unavailable")
            }
        })
    } else {
        tokio::time::timeout(
            TAB_PROBE_TIMEOUT,
            read_cdp_tab(&binding, target, task_id, chat_url, &probe),
        )
        .await
        .unwrap_or_else(|_| unavailable("probe_unavailable"))
    };
    reading["target_id"] = json!(target);
    reading
}

fn watch_probe_script(
    selectors: &DomSelectors,
    task_id: &str,
    browser_notifications: bool,
    result_marker: Option<&str>,
) -> String {
    let probe = page_probe_script(selectors, false);
    if !browser_notifications {
        return probe;
    }
    let helper = include_str!("../gemini_notifications.js");
    let task_id = json!(task_id);
    let result_marker = json!(result_marker);
    format!(
        r#"(async () => {{
        {helper}
        const page = {probe};
        if (page?.last_user_task_id === {task_id} && !page.login_redirect && !page.captcha_required) {{
            const url = location.href;
            const result = await readGeminiNotifications(location, navigator.serviceWorker, globalThis.Notification?.permission, {task_id}, {result_marker});
            if (location.href === url) page.browser_notification = result;
        }}
        return page;
    }})()"#
    )
}

fn unavailable(reason: &str) -> Value {
    json!({ "reason": reason, "generating": null })
}

async fn read_cdp_tab(
    binding: &BrowserRecovery,
    target_id: &str,
    task_id: &str,
    chat_url: Option<&str>,
    probe: &str,
) -> Value {
    let Ok(targets) = list_recovery_targets(binding.cdp_port, false, TAB_PROBE_TIMEOUT).await
    else {
        return unavailable("probe_unavailable");
    };
    let Some(target) = targets
        .iter()
        .find(|tab| tab.id == target_id && tab.target_type == "page")
    else {
        return unavailable("target_absent");
    };
    if !is_specific_gemini_chat_url(&target.url)
        || chat_url.is_some_and(|url| !gemini_tab_urls_match(&target.url, url))
    {
        return unavailable("target_changed_or_unowned");
    }
    let Some(socket) = target.web_socket_debugger_url.as_deref() else {
        return unavailable("probe_unavailable");
    };
    let Ok(client) = CdpClient::connect(socket, TAB_PROBE_TIMEOUT).await else {
        return unavailable("probe_unavailable");
    };
    let Ok(mut raw) = client.eval_json(probe).await else {
        return unavailable("probe_unavailable");
    };
    let browser_notification = raw.get_mut("browser_notification").map(Value::take);
    let Ok(page) = serde_json::from_value::<PageProbe>(raw) else {
        return unavailable("probe_unavailable");
    };
    if !gemini_tab_urls_match(&page.url, &target.url)
        || page.last_user_task_id.as_deref() != Some(task_id)
    {
        return unavailable("task_target_mismatch");
    }
    let reason = if page.login_redirect {
        "login_required"
    } else if page.captcha_required {
        "verification_required"
    } else if page.rate_limited {
        "rate_limited"
    } else if page.approval_card_visible {
        "approval_visible"
    } else if page.generating {
        "generating"
    } else if !page.input_ready || !page.input_empty {
        "editor_not_idle"
    } else if page
        .response_activity
        .as_ref()
        .is_some_and(|activity| activity.tool_limit)
    {
        "tool_limit"
    } else if page
        .response_activity
        .as_ref()
        .is_some_and(|activity| activity.turn_complete)
    {
        "turn_complete"
    } else {
        "idle"
    };
    let mut reading =
        json!({ "reason": reason, "generating": page.generating, "chat_url": page.url });
    if let Some(activity) = page.response_activity {
        reading["response_activity"] = json!(activity);
    }
    if let Some(notification) = browser_notification {
        reading["browser_notification"] = notification;
    }
    reading
}
