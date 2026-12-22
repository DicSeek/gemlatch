use std::path::Path;
use std::time::Duration;

use serde_json::{Value, json};

use crate::cdp::{CdpClient, list_recovery_targets, list_targets};
use crate::gemini_dom::{DomSelectors, PageProbe, extract_nonce_result, probe_page_with_reply};
use crate::local_http::{get_json, post_json};
use crate::runtime_state::validate_task_id;
use crate::task_bus::{
    BrowserObservation, BrowserRecovery, DispatchPhase, FinalizeTaskRequest, TaskBus, TaskStatus,
};

use super::session::{TaskEnvelope, gemini_tab_urls_match, is_specific_gemini_chat_url};

pub async fn run_recover_receipt(
    port: u16,
    cdp_port: u16,
    ego_space: Option<String>,
    selectors: Option<&Path>,
    task_id: &str,
) -> i32 {
    let outcome = crate::ego_bridge::TASK_EGO_SPACE
        .scope(
            ego_space,
            recover_receipt(port, cdp_port, selectors, task_id),
        )
        .await;
    match outcome {
        Ok(receipt) => {
            println!("{receipt}");
            0
        }
        Err(error) => {
            eprintln!("gemlatch task recover-receipt: {error}");
            1
        }
    }
}

async fn recover_receipt(
    port: u16,
    cdp_port: u16,
    selectors: Option<&Path>,
    task_id: &str,
) -> Result<Value, Box<dyn std::error::Error>> {
    validate_task_id(task_id)?;
    let timeout = Duration::from_secs(4);
    let task: TaskEnvelope = get_json(port, &format!("/local/tasks/{task_id}"), timeout).await?;
    if !matches!(
        task.task.dispatch_phase,
        Some(DispatchPhase::Sending | DispatchPhase::SendStateUnknown | DispatchPhase::Sent)
    ) {
        return Err("this task has no recorded Send attempt".into());
    }
    if task.task.status == TaskStatus::CompletedUnreported
        && let Some(path) = task
            .delegate_report
            .as_ref()
            .and_then(|report| report.report_path.as_deref())
    {
        let full = Path::new(path);
        let late = full.with_extension("late-reply.json");
        for (file, key) in [(full, "web_reply_excerpt"), (late.as_path(), "result")] {
            if let Ok(Some(saved)) =
                crate::runtime_state::read_json::<Value>(file, crate::budgets::REPORT_BYTES)
                && saved["task_id"] == task_id
                && saved[key]
                    .as_str()
                    .is_some_and(|reply| !reply.trim().is_empty())
            {
                return Ok(json!({
                    "task_id": task_id, "status": task.task.status,
                    "reply_path": file, "reply_field": key,
                    "formal_receipt": false,
                    "chat_url": task.task.recovered_chat_url.as_ref()
                        .or_else(|| task.delegate_report.as_ref()?.chat_url.as_ref()),
                    "worker_claimed": task.task.claimed_at.is_some(),
                }));
            }
        }
    }
    let selectors = DomSelectors::load_optional(selectors)?;
    let (page, _, unreadable_tabs) =
        find_original_message(cdp_port, &selectors, task_id, None).await?;
    let chat_url = page.url;
    let _: Value = post_json(
        port,
        &format!("/local/tasks/{task_id}/dispatch"),
        &json!(DispatchPhase::Sent),
        timeout,
    )
    .await?;
    let current: TaskEnvelope = get_json(port, &format!("/local/tasks/{task_id}"), timeout).await?;
    Ok(json!({
        "task_id": task_id,
        "chat_url": chat_url,
        "dispatch_phase": current.task.dispatch_phase,
        "status": current.task.status,
        "worker_claimed": current.task.claimed_at.is_some(),
        "unreadable_tabs": unreadable_tabs
    }))
}

async fn find_original_message(
    cdp_port: u16,
    selectors: &DomSelectors,
    task_id: &str,
    recovery_uses_ego: Option<bool>,
) -> Result<(PageProbe, String, usize), String> {
    let timeout = Duration::from_secs(4);
    let targets = match recovery_uses_ego {
        Some(ego) => list_recovery_targets(cdp_port, ego, timeout).await,
        None => list_targets(cdp_port, timeout).await,
    }
    .map_err(|error| error.to_string())?;
    let mut matched: Option<(PageProbe, String)> = None;
    let mut unreadable_tabs = 0;
    for target in targets
        .iter()
        .filter(|target| target.target_type == "page" && is_specific_gemini_chat_url(&target.url))
    {
        let Some(socket) = &target.web_socket_debugger_url else {
            unreadable_tabs += 1;
            continue;
        };
        let probe = tokio::time::timeout(timeout, async {
            let client = CdpClient::connect(socket, timeout).await?;
            probe_page_with_reply(&client, selectors).await
        })
        .await;
        let Ok(Ok((probe, reply))) = probe else {
            unreadable_tabs += 1;
            continue;
        };
        if probe.last_user_task_id.as_deref() != Some(task_id)
            || !gemini_tab_urls_match(&probe.url, &target.url)
        {
            continue;
        }
        if matched
            .as_ref()
            .is_some_and(|(previous, _)| previous.url != probe.url)
        {
            return Err("the task ID appears in multiple Gemini conversations".into());
        }
        matched = Some((probe, reply));
    }
    let (page, reply) = matched.ok_or_else(|| {
        format!("the task ID was not found in the open Gemini conversations ({unreadable_tabs} unreadable tabs)")
    })?;
    Ok((page, reply, unreadable_tabs))
}

pub async fn verify_recovered_idle(
    task_id: &str,
    binding: &BrowserRecovery,
    chat_url: &str,
) -> Result<(), String> {
    crate::ego_bridge::TASK_EGO_SPACE
        .scope(binding.ego_space.clone(), async {
            let (page, _, _) = tokio::time::timeout(
                Duration::from_secs(25),
                find_original_message(
                    binding.cdp_port,
                    &binding.selectors,
                    task_id,
                    Some(binding.ego_space.is_some()),
                ),
            )
            .await
            .map_err(|_| "timed out checking the original Gemini page")??;
            if !super::session::gemini_tab_urls_match(&page.url, chat_url)
                || page.generating
                || page.approval_card_visible
                || page.rate_limited
                || page.captcha_required
                || page.login_redirect
                || page.reply_count == 0
            {
                return Err(
                    "the original Gemini page still needs to finish or requires attention".into(),
                );
            }
            Ok(())
        })
        .await
}

pub async fn observe_interrupted_task(
    bus: std::sync::Arc<TaskBus>,
    task_id: String,
    binding: BrowserRecovery,
) {
    crate::ego_bridge::TASK_EGO_SPACE
        .scope(binding.ego_space.clone(), async {
            let mut previous_result = None;
            let mut previous_idle = None;
            loop {
                let Ok(snapshot) = bus.get_task(&task_id) else {
                    return;
                };
                if snapshot.task.status.is_terminal() || !snapshot.task.worker_interrupted {
                    return;
                }
                let observed = tokio::time::timeout(
                    Duration::from_secs(25),
                    find_original_message(
                        binding.cdp_port,
                        &binding.selectors,
                        &task_id,
                        Some(binding.ego_space.is_some()),
                    ),
                )
                .await;
                if let Ok(Ok((page, reply, _))) = observed {
                    if snapshot
                        .task
                        .recovered_chat_url
                        .as_deref()
                        .is_some_and(|url| !gemini_tab_urls_match(&page.url, url))
                    {
                        previous_idle = None;
                        previous_result = None;
                        let _ = bus.clear_interrupted_browser_observation(&task_id);
                        tokio::time::sleep(Duration::from_secs(2)).await;
                        continue;
                    }
                    let _ = bus.record_dispatch_phase(&task_id, DispatchPhase::Sent);
                    let _ = bus.record_recovered_chat(&task_id, &page.url);
                    let mut activity = page.response_activity.clone().filter(|_| {
                        !page.login_redirect
                            && !page.rate_limited
                            && !page.captcha_required
                            && !page.approval_card_visible
                    });
                    if let Some(evidence) = activity.as_mut()
                        && (!page.input_ready || !page.input_empty)
                    {
                        evidence.turn_complete = false;
                        evidence.tool_limit = false;
                    }
                    if let Some(evidence) = activity.as_mut().filter(|evidence| {
                        !evidence.generating() && (evidence.turn_complete || evidence.tool_limit)
                    }) {
                        let sample = evidence.clone();
                        if previous_idle.as_ref() != Some(&sample) {
                            evidence.turn_complete = false;
                            evidence.tool_limit = false;
                        }
                        previous_idle = Some(sample);
                    } else {
                        previous_idle = None;
                    }
                    let _ = bus.record_browser_observation(
                        &task_id,
                        BrowserObservation {
                            generating: page.generating,
                            response_activity: activity,
                            user_in_control: false,
                            model: page.web_model.clone(),
                            approval_waiting: page.approval_card_visible,
                            captcha_waiting: page.captcha_required,
                            approval: None,
                        },
                    );
                    let result = snapshot
                        .task
                        .nonce
                        .as_deref()
                        .filter(|_| {
                            !page.generating
                                && !page.approval_card_visible
                                && !page.rate_limited
                                && !page.captcha_required
                                && !page.login_redirect
                        })
                        .and_then(|nonce| extract_nonce_result(&reply, nonce))
                        .map(|result| (page.url, result.to_owned()));
                    if let Some((url, text)) = result.as_ref()
                        && previous_result.as_ref() == Some(&(url.clone(), text.clone()))
                    {
                        let _ = bus.finalize_task(
                            &task_id,
                            FinalizeTaskRequest {
                                status: TaskStatus::Completed,
                                summary: Some(text.clone()),
                                changed_files: vec![],
                                verification: None,
                                blockers: vec![],
                                questions: vec![],
                                risk_points: vec![],
                                abort_inflight: false,
                                approval_card: false,
                                actual_model: page.web_model,
                                error_code: None,
                                duration_ms: None,
                                approval_tool: None,
                            },
                        );
                        return;
                    }
                    previous_result = result;
                } else {
                    previous_idle = None;
                    previous_result = None;
                    let _ = bus.clear_interrupted_browser_observation(&task_id);
                }
                tokio::time::sleep(Duration::from_secs(2)).await;
            }
        })
        .await;
}
