use std::path::Path;
use std::time::Duration;

use serde_json::{Value, json};

use crate::cdp::{CdpClient, list_targets};
use crate::gemini_dom::{DomSelectors, probe_page};
use crate::local_http::{get_json, post_json};
use crate::runtime_state::validate_task_id;
use crate::task_bus::DispatchPhase;

use super::session::{TaskEnvelope, is_specific_gemini_chat_url};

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
    let selectors = DomSelectors::load_optional(selectors)?;
    let targets = list_targets(cdp_port, timeout).await?;
    let mut chat_url = None;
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
            probe_page(&client, &selectors).await
        })
        .await;
        let Ok(Ok(probe)) = probe else {
            unreadable_tabs += 1;
            continue;
        };
        if probe.last_user_task_id.as_deref() != Some(task_id)
            || !is_specific_gemini_chat_url(&probe.url)
        {
            continue;
        }
        if chat_url.as_ref().is_some_and(|url| url != &probe.url) {
            return Err("the task ID appears in multiple Gemini conversations".into());
        }
        chat_url = Some(probe.url);
    }
    let chat_url = chat_url.ok_or_else(|| {
        format!("the task ID was not found in the open Gemini conversations ({unreadable_tabs} unreadable tabs)")
    })?;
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
