use std::time::Duration;

use futures_util::stream::{self, StreamExt};
use serde_json::{Value, json};

use rmcp::model::CallToolRequestParams;
use tokio_util::sync::CancellationToken;

use super::args::{
    BatchCancelArgs, BatchConcurrencyAdviceArgs, BatchListArgs, BatchStatusArgs, BatchSubmitArgs,
    BatchWaitArgs, WorkspaceSwitchArgs,
};
use super::{ProgressReporter, TOOL_RESPONSE_BYTES, ToolOutput};
use crate::guard::truncate_utf8;
use crate::local_http::{get_json, post_json};
use crate::local_request::RequestRole;
use crate::runtime_state::validate_batch_id;

const BATCH_PAGE_ITEMS: usize = 64;
const DETAIL_FETCH_PARALLEL: usize = 8;
const DETAIL_FETCH_BUDGET: Duration = Duration::from_secs(3);
const RECORD_PREVIEW_BYTES: usize = 8 * 1024;
const MERGE_PREVIEW_BYTES: usize = 16 * 1024;

#[derive(Default)]
struct SnapshotOptions {
    offset: usize,
    delta: Option<WaitDelta>,
}

struct WaitDelta {
    changes: Vec<usize>,
    resync_required: bool,
    timed_out: bool,
    wake_on: &'static str,
    suggested_timeout_ms: u64,
}

pub(super) async fn call(
    port: Option<u16>,
    role: RequestRole,
    request: CallToolRequestParams,
    cancel: CancellationToken,
    progress: Option<ProgressReporter>,
) -> ToolOutput {
    let Some(port) = port else {
        return failure(
            "batch orchestration is unavailable because this MCP server has no local gateway port configured",
        );
    };
    let origin_str = match role {
        RequestRole::WebLead => "web_lead",
        _ => "local_host",
    };
    let result = match request.name.as_ref() {
        "batch_submit" => {
            submit(
                port,
                origin_str,
                super::arguments(request.arguments),
                cancel,
            )
            .await
        }
        "batch_status" => status(port, super::arguments(request.arguments), cancel).await,
        "batch_concurrency_advice" => {
            concurrency_advice(port, super::arguments(request.arguments), cancel).await
        }
        "batch_wait" => wait(port, super::arguments(request.arguments), cancel, progress).await,
        "batch_cancel" => {
            let cancel_token = cancel.clone();
            cancel_batch(
                port,
                origin_str,
                super::arguments(request.arguments),
                cancel_token,
            )
            .await
        }
        "batch_list" => list_batches(port, super::arguments(request.arguments), cancel).await,
        _ => return failure("unknown batch tool"),
    };
    match result {
        Ok(value) => ToolOutput::json(value.to_string()),
        Err(message) => failure(&message),
    }
}

async fn concurrency_advice(
    port: u16,
    args: Result<BatchConcurrencyAdviceArgs, rmcp::ErrorData>,
    cancel: CancellationToken,
) -> Result<serde_json::Value, String> {
    let args = args.map_err(|error| error.message.to_string())?;
    let body = serde_json::json!({
        "manifest": args.manifest,
        "max_parallel": args.max_parallel,
        "base_ref": args.base_ref,
        "workspace_root": args.workspace_root,
    });
    let mut value = with_cancel(
        &cancel,
        post_json::<serde_json::Value>(
            port,
            "/local/batches:advice",
            &body,
            Duration::from_secs(10),
        ),
    )
    .await?;
    value["ok"] = true.into();
    value["message"] =
        "Read-only concurrency advice; no manifest or batch state was changed.".into();
    Ok(value)
}

pub(super) async fn call_workspace_switch(
    port: Option<u16>,
    request: CallToolRequestParams,
    cancel: CancellationToken,
) -> ToolOutput {
    let Some(port) = port else {
        return failure(
            "workspace_switch is unavailable because this MCP server has no local gateway port configured",
        );
    };
    let args: WorkspaceSwitchArgs = match super::arguments(request.arguments) {
        Ok(args) => args,
        Err(error) => return failure(&error.message),
    };
    if args.root.trim().is_empty() {
        return failure("root must not be empty");
    }
    let result = with_cancel(
        &cancel,
        post_json::<serde_json::Value>(
            port,
            "/local/workspace",
            &serde_json::json!({ "root": args.root }),
            Duration::from_secs(10),
        ),
    )
    .await;
    match result {
        Ok(mut value) => {
            value["ok"] = true.into();
            ToolOutput::json(value.to_string())
        }
        Err(message) => failure(&message),
    }
}

fn failure(message: &str) -> ToolOutput {
    ToolOutput::json(serde_json::json!({"error": message}).to_string())
}

async fn with_cancel<T>(
    cancel: &CancellationToken,
    future: impl std::future::Future<Output = Result<T, crate::local_http::LocalHttpError>>,
) -> Result<T, String> {
    tokio::select! {
        biased;
        _ = cancel.cancelled() => Err("execution was cancelled".to_owned()),
        result = future => result.map_err(|error| error.to_string()),
    }
}

async fn submit(
    port: u16,
    origin_str: &str,
    args: Result<BatchSubmitArgs, rmcp::ErrorData>,
    cancel: CancellationToken,
) -> Result<serde_json::Value, String> {
    let args = args.map_err(|error| error.message.to_string())?;
    if args.depth.unwrap_or(0) >= 1
        || args
            .caller_task_id
            .as_deref()
            .is_some_and(|s| !s.trim().is_empty())
        || args
            .task_id
            .as_deref()
            .is_some_and(|s| !s.trim().is_empty())
    {
        return Ok(serde_json::json!({
            "ok": false,
            "error": "recursion_blocked",
            "message": "nested batch submission from a delegated task is blocked",
        }));
    }
    let body = serde_json::json!({
        "manifest": args.manifest,
        "max_parallel": args.max_parallel,
        "base_ref": args.base_ref,
        "stop_on_error": args.stop_on_error,
        "cdp_port": args.cdp_port,
        "idempotency_key": args.idempotency_key,
        "origin": origin_str,
        "workspace_root": args.workspace_root,
        "caller_task_id": args.caller_task_id,
        "depth": args.depth,
    });
    let mut value = with_cancel(
        &cancel,
        post_json::<serde_json::Value>(
            port,
            "/local/batches:submit",
            &body,
            Duration::from_secs(15),
        ),
    )
    .await?;
    if value.get("next_token").is_none()
        && let Some(token) = value.get("token").cloned()
    {
        value["next_token"] = token;
    }
    if value.get("origin").is_none() || value["origin"].is_null() {
        value["origin"] = origin_str.into();
    }
    value["ok"] = true.into();
    value["message"] =
        "Batch accepted and queued. Use batch_wait with the returned batch_id.".into();
    Ok(value)
}

async fn list_batches(
    port: u16,
    args: Result<BatchListArgs, rmcp::ErrorData>,
    cancel: CancellationToken,
) -> Result<serde_json::Value, String> {
    let args = args.map_err(|error| error.message.to_string())?;
    let limit = args.limit.unwrap_or(20).clamp(1, 100);
    let status_filter = args
        .status
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty());
    let origin_filter = args
        .origin
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty());
    if let Some(origin) = origin_filter
        && !matches!(origin, "local_host" | "web_lead")
    {
        return Err("origin filter must be 'local_host' or 'web_lead'".into());
    }
    let summaries = with_cancel(
        &cancel,
        get_json::<Vec<serde_json::Value>>(
            port,
            "/local/batches?summary=true",
            Duration::from_secs(5),
        ),
    )
    .await?;
    let mut filtered: Vec<serde_json::Value> = summaries
        .into_iter()
        .filter(|item| {
            if let Some(expected) = status_filter
                && item["status"].as_str() != Some(expected)
            {
                return false;
            }
            if let Some(expected) = origin_filter {
                let actual = item
                    .get("origin")
                    .and_then(serde_json::Value::as_str)
                    .unwrap_or("local_host");
                if actual != expected {
                    return false;
                }
            }
            true
        })
        .collect();
    filtered.sort_by(|a, b| {
        let a_ts = a["updated_at"].as_str().unwrap_or("");
        let b_ts = b["updated_at"].as_str().unwrap_or("");
        b_ts.cmp(a_ts)
    });
    let total_batches = filtered.len();
    filtered.truncate(limit);
    let batches: Vec<serde_json::Value> = filtered
        .into_iter()
        .map(|item| {
            let by_status = item.get("by_status").and_then(serde_json::Value::as_object);
            let count = |keys: &[&str]| -> u64 {
                keys.iter()
                    .filter_map(|k| {
                        by_status
                            .and_then(|map| map.get(*k))
                            .and_then(serde_json::Value::as_u64)
                    })
                    .sum()
            };
            let completed = count(&["completed", "succeeded"]);
            let running = count(&["running", "preparing", "sending", "sent"]);
            let failed = count(&["failed", "timed_out", "error"]);
            let queued = count(&["queued", "pending"]);
            let paused = count(&["paused"]);
            let cancelled = count(&["cancelled"]);
            let origin = item
                .get("origin")
                .filter(|v| !v.is_null())
                .cloned()
                .unwrap_or_else(|| serde_json::json!("local_host"));
            serde_json::json!({
                "batch_id": item["batch_id"],
                "origin": origin,
                "status": item["status"],
                "completed": completed,
                "total": item["total"],
                "running": running,
                "failed": failed,
                "queued": queued,
                "paused": paused,
                "cancelled": cancelled,
                "created_at": item["created_at"],
                "updated_at": item["updated_at"],
                "workspace_root": item["workspace_root"],
                "max_parallel": item["max_parallel"],
                "paused_reason": item["paused_reason"],
                "report_path": item["report_path"],
            })
        })
        .collect();
    let returned = batches.len();
    Ok(serde_json::json!({
        "ok": true,
        "batches": batches,
        "total_batches": total_batches,
        "returned": returned,
    }))
}

async fn status(
    port: u16,
    args: Result<BatchStatusArgs, rmcp::ErrorData>,
    cancel: CancellationToken,
) -> Result<serde_json::Value, String> {
    let args = args.map_err(|error| error.message.to_string())?;
    validate_batch_id(&args.batch_id)
        .map_err(|error| format!("invalid batch_id '{}': {error}", args.batch_id))?;
    snapshot(
        port,
        &args.batch_id,
        args.include_results.unwrap_or(true),
        args.page_cursor.as_deref(),
        &cancel,
    )
    .await
}

async fn wait(
    port: u16,
    args: Result<BatchWaitArgs, rmcp::ErrorData>,
    cancel: CancellationToken,
    progress: Option<ProgressReporter>,
) -> Result<serde_json::Value, String> {
    let args = args.map_err(|error| error.message.to_string())?;
    validate_batch_id(&args.batch_id)
        .map_err(|error| format!("invalid batch_id '{}': {error}", args.batch_id))?;
    if let Some(token) = args.after_token.as_deref()
        && !token.is_empty()
        && !(token.len() == 64 && token.bytes().all(|byte| byte.is_ascii_hexdigit()))
    {
        return Err(
            "after_token must be the 64-digit state token returned by batch_status or batch_wait"
                .into(),
        );
    }
    let wake_on = args.wake_on.unwrap_or_default();
    let has_progress = progress.is_some();
    let max_timeout = if has_progress { 90_000 } else { 14_000 };
    let default_timeout = if has_progress { 60_000 } else { 14_000 };
    let timeout_ms = args
        .timeout_ms
        .unwrap_or(default_timeout)
        .clamp(100, max_timeout);
    let mut path = format!(
        "/local/batches/{}/wait?timeout_ms={timeout_ms}&wake_on={}",
        args.batch_id,
        wake_on.as_str()
    );
    if let Some(token) = args
        .after_token
        .as_deref()
        .filter(|token| !token.is_empty())
    {
        path.push_str("&after_token=");
        path.push_str(token);
    }
    let raw = wait_with_progress(
        port,
        &path,
        &cancel,
        progress.as_ref(),
        timeout_ms.saturating_add(3_000),
    )
    .await?;
    let checkpoint = raw
        .get("checkpoint")
        .cloned()
        .ok_or_else(|| "gateway batch wait response omitted the checkpoint".to_owned())?;
    let token = raw
        .get("token")
        .and_then(serde_json::Value::as_str)
        .ok_or_else(|| "gateway batch wait response omitted its state token".to_owned())?
        .to_owned();
    let checkpoint_path = raw
        .get("checkpoint_path")
        .cloned()
        .unwrap_or(serde_json::Value::Null);
    let delta = WaitDelta {
        changes: raw["changed_items"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(|index| usize::try_from(index.as_u64()?).ok())
            .collect(),
        resync_required: raw["resync_required"].as_bool().unwrap_or(true),
        timed_out: raw["timed_out"].as_bool().unwrap_or(false),
        wake_on: wake_on.as_str(),
        suggested_timeout_ms: default_timeout,
    };
    enrich(
        port,
        &checkpoint,
        &token,
        true,
        &checkpoint_path,
        SnapshotOptions {
            offset: 0,
            delta: Some(delta),
        },
        &cancel,
    )
    .await
}

async fn wait_with_progress(
    port: u16,
    path: &str,
    cancel: &CancellationToken,
    progress: Option<&ProgressReporter>,
    http_timeout_ms: u64,
) -> Result<serde_json::Value, String> {
    let request = get_json::<serde_json::Value>(port, path, Duration::from_millis(http_timeout_ms));
    let Some(progress) = progress else {
        return with_cancel(cancel, request).await;
    };
    tokio::pin!(request);
    let started = tokio::time::Instant::now();
    let mut heartbeat = tokio::time::interval(Duration::from_secs(10));
    heartbeat.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    heartbeat.tick().await;
    loop {
        tokio::select! {
            biased;
            _ = cancel.cancelled() => return Err("execution was cancelled".to_owned()),
            result = &mut request => return result.map_err(|error| error.to_string()),
            _ = heartbeat.tick() => {
                progress
                    .notify(
                        started.elapsed().as_secs_f64().max(1.0),
                        "batch_wait active; awaiting terminal or attention state",
                    )
                    .await;
            }
        }
    }
}

fn recommended_next_action(status: &str) -> &'static str {
    if matches!(
        status,
        "completed" | "partial" | "failed" | "aborted" | "cancelled"
    ) {
        "inspect_results"
    } else if status == "paused" {
        "yield_to_user"
    } else {
        "continue_wait"
    }
}

async fn cancel_batch(
    port: u16,
    origin_str: &str,
    args: Result<BatchCancelArgs, rmcp::ErrorData>,
    cancel: CancellationToken,
) -> Result<serde_json::Value, String> {
    let args = args.map_err(|error| error.message.to_string())?;
    validate_batch_id(&args.batch_id)
        .map_err(|error| format!("invalid batch_id '{}': {error}", args.batch_id))?;
    let mut value = with_cancel(
        &cancel,
        post_json::<serde_json::Value>(
            port,
            &format!("/local/batches/{}/cancel", args.batch_id),
            &serde_json::json!({
                "abort_inflight": args.abort_inflight.unwrap_or(false),
                "cancelled_by": origin_str,
            }),
            Duration::from_secs(15),
        ),
    )
    .await?;
    let snapshot = snapshot(port, &args.batch_id, true, None, &cancel).await?;
    let batch_origin = value
        .get("origin")
        .filter(|v| !v.is_null())
        .cloned()
        .or_else(|| snapshot.get("origin").filter(|v| !v.is_null()).cloned())
        .unwrap_or_else(|| serde_json::json!("local_host"));
    value["origin"] = batch_origin;
    value["cancelled_by"] = origin_str.into();
    value["batch"] = snapshot;
    value["ok"] = true.into();
    Ok(value)
}

async fn snapshot(
    port: u16,
    batch_id: &str,
    include_results: bool,
    page_cursor: Option<&str>,
    cancel: &CancellationToken,
) -> Result<serde_json::Value, String> {
    let raw = with_cancel(
        cancel,
        get_json::<serde_json::Value>(
            port,
            &format!("/local/batches/{batch_id}/wait?timeout_ms=0"),
            Duration::from_secs(5),
        ),
    )
    .await?;
    let checkpoint = raw
        .get("checkpoint")
        .cloned()
        .ok_or_else(|| "gateway batch status response omitted the checkpoint".to_owned())?;
    let token = raw
        .get("token")
        .and_then(serde_json::Value::as_str)
        .ok_or_else(|| "gateway batch status response omitted its state token".to_owned())?;
    let checkpoint_path = raw
        .get("checkpoint_path")
        .cloned()
        .unwrap_or(serde_json::Value::Null);
    let offset = status_page_offset(page_cursor, token, &checkpoint)?;
    enrich(
        port,
        &checkpoint,
        token,
        include_results,
        &checkpoint_path,
        SnapshotOptions {
            offset,
            delta: None,
        },
        cancel,
    )
    .await
}

async fn enrich(
    port: u16,
    checkpoint: &serde_json::Value,
    token: &str,
    include_results: bool,
    checkpoint_path: &serde_json::Value,
    options: SnapshotOptions,
    cancel: &CancellationToken,
) -> Result<serde_json::Value, String> {
    let items = checkpoint
        .get("items")
        .and_then(serde_json::Value::as_array)
        .cloned()
        .unwrap_or_default();
    let mut succeeded = 0usize;
    let mut failed = 0usize;
    let mut skipped = 0usize;
    let mut running = 0usize;
    let mut queued = 0usize;
    let mut paused = 0usize;
    let mut cancelled = 0usize;
    for item in &items {
        let status = item["status"].as_str().unwrap_or("");
        let exit_code = item["exit_code"].as_i64();
        if status == "skipped" {
            skipped += 1;
        } else if status == "cancelled" {
            cancelled += 1;
        } else if status == "paused" {
            paused += 1;
        } else if exit_code == Some(0) {
            succeeded += 1;
        } else if exit_code.is_some() {
            failed += 1;
        } else if matches!(status, "running" | "preparing" | "sending" | "sent") {
            running += 1;
        } else {
            queued += 1;
        }
    }
    let mut batch_metrics = crate::metrics::BatchMetrics::default();
    for item in &items {
        if let Some(metrics) = item.get("metrics")
            && let Ok(metrics) =
                serde_json::from_value::<crate::metrics::TaskMetrics>(metrics.clone())
        {
            batch_metrics.add(&metrics);
        }
    }
    if let Some(merge_preflight_ms) = checkpoint["merge_readiness"]["merge_preflight_ms"].as_u64() {
        batch_metrics.merge_preflight_ms = merge_preflight_ms;
    }
    let metrics = serde_json::to_value(batch_metrics).unwrap_or(serde_json::Value::Null);

    let page_end = options
        .offset
        .saturating_add(BATCH_PAGE_ITEMS)
        .min(items.len());
    let page = &items[options.offset..page_end];
    let include_detail = |i: usize, item: &Value| -> bool {
        include_results
            && item["task_id"].as_str().is_some_and(|id| !id.is_empty())
            && !item["exit_code"].is_null()
            && options.delta.as_ref().is_none_or(|delta| {
                // Preserve the complete terminal handoff for existing wait
                // clients even if only the top-level status just changed.
                recommended_next_action(checkpoint["status"].as_str().unwrap_or(""))
                    == "inspect_results"
                    || delta.resync_required
                    || delta.changes.contains(&i)
            })
    };
    let total_results = items
        .iter()
        .enumerate()
        .skip(options.offset)
        .filter(|(i, item)| include_detail(*i, item))
        .count();
    let targets = page
        .iter()
        .enumerate()
        .filter_map(|(i, item)| {
            let task_id = item["task_id"].as_str()?;
            include_detail(options.offset + i, item).then(|| (task_id.to_owned(), item.clone()))
        })
        .collect::<Vec<_>>();
    let requested_previews = targets.len();
    let fetches =
        stream::iter(targets.into_iter().map(|(task_id, item)| async move {
            task_result(port, &task_id, &item, cancel).await
        }))
        .buffer_unordered(DETAIL_FETCH_PARALLEL);
    let deadline = tokio::time::Instant::now() + DETAIL_FETCH_BUDGET;
    let mut results = Vec::new();
    tokio::pin!(fetches);
    while let Ok(Some(result)) = tokio::time::timeout_at(deadline, fetches.next()).await {
        if let Ok(result) = result {
            results.push(bound_record(result, false));
        }
    }
    results.sort_by_key(|result| result["index"].as_u64());
    let omitted = total_results.saturating_sub(results.len());
    let unavailable = requested_previews.saturating_sub(results.len());
    let origin = checkpoint
        .get("origin")
        .filter(|v| !v.is_null())
        .cloned()
        .unwrap_or_else(|| serde_json::json!("local_host"));
    let batch_status = checkpoint["status"].clone();
    let payload = serde_json::json!({
        "ok": true,
        "batch_id": checkpoint["batch_id"],
        "origin": origin,
        "status": batch_status,
        "revision": checkpoint["revision"],
        "updated_at": checkpoint["updated_at"],
        "max_parallel": checkpoint["max_parallel"],
        "paused_reason": checkpoint["paused_reason"],
        "report_path": checkpoint["report_path"],
        "merge_readiness": checkpoint["merge_readiness"],
        "checkpoint_path": checkpoint_path,
        "completed_count": succeeded,
        "running_count": running,
        "failed_count": failed,
        "metrics": metrics,
        "summary": {
            "total": items.len(),
            "succeeded": succeeded,
            "failed": failed,
            "skipped": skipped,
            "running": running,
            "queued": queued,
            "paused": paused,
            "cancelled": cancelled,
        },
        "items": page.iter().cloned().map(|v| bound_record(v, false)).collect::<Vec<_>>(),
        "results": results,
        "results_omitted": omitted,
        "items_omitted": items.len().saturating_sub(page_end),
        "next_token": token,
    });
    let mut payload = payload;
    if unavailable > 0 {
        payload["results_unavailable"] = unavailable.into();
        payload["results_recovery"] =
            "Retry this batch_status page or inspect the task_id/report_path from items.".into();
    }
    if let Some(delta) = options.delta.as_ref() {
        let changed = delta
            .changes
            .iter()
            .filter_map(|idx| items.get(*idx).cloned());
        // Initial sync and history gaps already carry the item snapshot. Only
        // repeat the identity and status of those items in the change list.
        payload["changed_items"] = json!(
            changed
                .map(|v| bound_record(v, delta.resync_required))
                .collect::<Vec<_>>()
        );
        payload["changed_items_omitted"] = 0.into();
        payload["resync_required"] = delta.resync_required.into();
        payload["timed_out"] = delta.timed_out.into();
        payload["wake_on"] = delta.wake_on.into();
        let action = recommended_next_action(checkpoint["status"].as_str().unwrap_or(""));
        payload["recommended_next_action"] = action.into();
        if action == "continue_wait" {
            payload["suggested_timeout_ms"] = delta.suggested_timeout_ms.into();
        }
    }
    Ok(trim_payload_to_budget(payload, options.offset))
}

fn status_page_offset(
    cursor: Option<&str>,
    token: &str,
    checkpoint: &Value,
) -> Result<usize, String> {
    let Some(cursor) = cursor else { return Ok(0) };
    let Some((expected, offset)) = cursor.split_once(':') else {
        return Err(
            "invalid page_cursor; use next_page_cursor from batch_status or batch_wait".into(),
        );
    };
    if expected != token {
        return Err("stale page_cursor; restart batch_status without a cursor".into());
    }
    let count = checkpoint["items"].as_array().map_or(0, Vec::len);
    offset
        .parse::<usize>()
        .ok()
        .filter(|offset| *offset < count)
        .ok_or_else(|| "invalid page_cursor offset".to_owned())
}

fn encoded_size(value: &Value) -> usize {
    serde_json::to_vec(value).map_or(usize::MAX, |encoded| encoded.len())
}

fn bound_record(value: Value, identity_only: bool) -> Value {
    if !identity_only && encoded_size(&value) <= RECORD_PREVIEW_BYTES {
        return value;
    }
    let mut preview = json!({
        "id": value["id"],
        "index": value["index"],
        "task_id": value["task_id"],
        "status": value["status"],
        "exit_code": value["exit_code"],
    });
    if identity_only {
        return preview;
    }
    preview["details_truncated"] = true.into();
    for key in [
        "error",
        "summary",
        "exit_reason",
        "report_path",
        "patch_path",
        "delivery_patch_path",
    ] {
        if let Some(s) = value[key].as_str() {
            preview[key] = truncate_utf8(s, 512, "...").into();
        }
    }
    if let Some(path) = value["report_handle"]["report_path"].as_str() {
        preview["report_handle"] = json!({
            "report_path": truncate_utf8(path, 512, "..."),
            "task_id": value["task_id"],
        });
    }
    preview
}

fn pop_array_element(payload: &mut Value, key: &str) -> Option<Value> {
    payload.get_mut(key).and_then(Value::as_array_mut)?.pop()
}

fn bump_counter(payload: &mut Value, key: &str, count: usize) {
    payload[key] = payload[key]
        .as_u64()
        .unwrap_or(0)
        .saturating_add(count as u64)
        .into();
}

fn trim_payload_to_budget(mut payload: Value, offset: usize) -> Value {
    if encoded_size(&payload["merge_readiness"]) > MERGE_PREVIEW_BYTES {
        let merge = &payload["merge_readiness"];
        payload["merge_readiness"] = json!({
            "available": merge["available"],
            "merge_preflight_ms": merge["merge_preflight_ms"],
            "task_count": merge["tasks"].as_array().map_or(0, Vec::len),
            "pair_count": merge["pairs"].as_array().map_or(0, Vec::len),
        });
        payload["merge_readiness_truncated"] = true.into();
        payload["merge_readiness_detail"] = json!({
            "local_http_path": format!(
                "/local/batches/{}?progress=true",
                payload["batch_id"].as_str().unwrap_or("")
            ),
            "checkpoint_path": payload["checkpoint_path"],
            "report_path": payload["report_path"],
        });
    }
    for key in ["paused_reason", "report_path", "checkpoint_path", "error"] {
        if let Some(s) = payload[key].as_str()
            && s.len() > 2048
        {
            payload[key] = truncate_utf8(s, 2048, "...").into();
            payload["metadata_truncated"] = true.into();
        }
    }
    let is_wait = payload.get("changed_items").is_some();
    loop {
        let remaining = payload["items_omitted"].as_u64().unwrap_or(0);
        let dropped_delta = payload["changed_items_omitted"].as_u64().unwrap_or(0);
        if remaining > 0 || dropped_delta > 0 {
            let returned = payload["items"].as_array().map_or(0, Vec::len);
            // Wait deltas need a complete status resync; status pages can resume
            // after their last fully returned item (including its report preview).
            let next = if is_wait { 0 } else { offset + returned };
            payload["next_page_cursor"] =
                format!("{}:{next}", payload["next_token"].as_str().unwrap_or("")).into();
        }
        if remaining > 0
            || dropped_delta > 0
            || payload["results_omitted"]
                .as_u64()
                .is_some_and(|count| count > 0)
            || payload["merge_readiness_truncated"] == true
            || payload["metadata_truncated"] == true
        {
            payload["truncated"] = true.into();
        }
        if encoded_size(&payload) <= TOOL_RESPONSE_BYTES {
            return payload;
        }
        // Keep at least one item on each status page, so a cursor always advances.
        if payload["items"]
            .as_array()
            .is_some_and(|items| items.len() > 1)
            && let Some(item) = pop_array_element(&mut payload, "items")
        {
            bump_counter(&mut payload, "items_omitted", 1);
            if let Some(results) = payload["results"].as_array_mut() {
                let before = results.len();
                results.retain(|result| result["index"] != item["index"]);
                let removed = before - results.len();
                bump_counter(&mut payload, "results_omitted", removed);
            }
            continue;
        }
        if pop_array_element(&mut payload, "changed_items").is_some() {
            bump_counter(&mut payload, "changed_items_omitted", 1);
            payload["resync_required"] = true.into();
            continue;
        }
        // With bounded metadata, merge and per-record previews this is an
        // invariant failure, not an apparently successful partial response.
        return json!({
            "ok": false,
            "error": "batch response exceeds the configured tool byte budget",
            "batch_id": payload["batch_id"],
            "status": payload["status"],
            "next_token": payload["next_token"],
        });
    }
}

async fn task_result(
    port: u16,
    task_id: &str,
    item: &serde_json::Value,
    cancel: &CancellationToken,
) -> Result<serde_json::Value, String> {
    let envelope = with_cancel(
        cancel,
        get_json::<serde_json::Value>(
            port,
            &format!("/local/tasks/{task_id}"),
            Duration::from_secs(3),
        ),
    )
    .await?;
    let report = envelope
        .get("delegate_report")
        .filter(|value| value.is_object())
        .or_else(|| {
            envelope
                .get("task")
                .and_then(|task| task.get("report"))
                .filter(|value| value.is_object())
        });
    let task_report = envelope
        .get("task")
        .and_then(|task| task.get("report"))
        .filter(|value| value.is_object());
    let text = |key: &str, limit: usize| {
        report
            .and_then(|report| report.get(key))
            .and_then(serde_json::Value::as_str)
            .map(|value| truncate_utf8(value, limit, "…"))
            .map(serde_json::Value::String)
            .unwrap_or(serde_json::Value::Null)
    };
    let list = |key: &str| {
        report
            .and_then(|report| report.get(key))
            .and_then(serde_json::Value::as_array)
            .map(|values| {
                values
                    .iter()
                    .take(16)
                    .filter_map(|value| value.as_str())
                    .map(|value| truncate_utf8(value, 512, "…"))
                    .collect::<Vec<_>>()
            })
            .unwrap_or_default()
    };
    let isolation = report.and_then(|report| report.get("isolation"));
    let artifact = |key: &str| {
        isolation
            .and_then(|isolation| isolation.get(key))
            .or_else(|| report.and_then(|report| report.get(key)))
            .cloned()
            .unwrap_or(serde_json::Value::Null)
    };
    let report_path = report
        .and_then(|report| report.get("report_path"))
        .or_else(|| task_report.and_then(|report| report.get("report_path")))
        .cloned()
        .unwrap_or(serde_json::Value::Null);
    let symbol_summary = task_report
        .and_then(|report| report.get("symbol_summary"))
        .or_else(|| report.and_then(|report| report.get("symbol_summary")))
        .and_then(serde_json::Value::as_str)
        .map(|value| truncate_utf8(value, 2048, "…"))
        .map(serde_json::Value::String)
        .unwrap_or(serde_json::Value::Null);
    Ok(serde_json::json!({
        "id": item["id"],
        "index": item["index"],
        "task_id": task_id,
        "status": item["status"],
        "exit_code": item["exit_code"],
        "exit_reason": item["exit_reason"],
        "summary": text("summary", 2048).as_str().map(str::to_owned).unwrap_or_else(|| {
            item["summary"].as_str().unwrap_or("").to_owned()
        }),
        "changed_files": list("changed_files"),
        "symbol_summary": symbol_summary,
        "patch_path": artifact("patch_path"),
        "delivery_patch_path": artifact("delivery_patch_path"),
        "report_handle": {
            "report_path": report_path,
            "task_id": task_id,
        },
        "verification": text("verification", 2048),
        "blockers": list("blockers"),
        "risk_points": list("risk_points"),
        "artifacts": {
            "report_path": report_path,
            "patch_path": artifact("patch_path"),
            "delivery_patch_path": artifact("delivery_patch_path"),
            "isolation_branch": isolation.and_then(|i| i.get("isolation_branch")).cloned()
                .unwrap_or_else(|| item["isolation_branch"].clone()),
            "commit_sha": isolation.and_then(|i| i.get("commit_sha")).cloned()
                .unwrap_or_else(|| item["commit_sha"].clone()),
            "retained_worktree": isolation.and_then(|i| i.get("retained_worktree")).cloned()
                .unwrap_or_else(|| item["retained_worktree"].clone()),
        },
        "metrics": item["metrics"].as_object().map(|_| item["metrics"].clone())
            .or_else(|| report.and_then(|r| r.get("metrics")).cloned())
            .unwrap_or(serde_json::Value::Null),
    }))
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[tokio::test]
    async fn enrich_counts_cancelled_metrics_path_and_bounds_whole_payload() {
        let mut items = Vec::new();
        items.push(json!({
            "id": "cancelled",
            "index": 0,
            "status": "cancelled",
            "exit_code": null,
            "metrics": {
                "mcp_tool_calls": 1,
                "mcp_tool_time_ms": 10
            }
        }));
        for index in 1..300 {
            items.push(json!({
                "id": format!("task-{index}"),
                "index": index,
                "status": "completed",
                "exit_code": 0,
                "summary": "x".repeat(512),
                "metrics": {
                    "mcp_tool_calls": 1,
                    "mcp_tool_time_ms": 10,
                    "generation_ms": 5
                }
            }));
        }
        let checkpoint = json!({
            "batch_id": "batch_budget",
            "status": "completed",
            "revision": 3,
            "updated_at": "2026-12-16T00:00:00Z",
            "max_parallel": 4,
            "paused_reason": null,
            "report_path": "/tmp/report.json",
            "merge_readiness": {
                "merge_preflight_ms": 37,
                "ready": true
            },
            "items": items
        });
        let checkpoint_path = json!("/tmp/batch_budget.json");
        let result = enrich(
            0,
            &checkpoint,
            &"a".repeat(64),
            false,
            &checkpoint_path,
            SnapshotOptions::default(),
            &CancellationToken::new(),
        )
        .await
        .unwrap();
        let encoded = serde_json::to_vec(&result).unwrap();
        assert!(
            encoded.len() <= TOOL_RESPONSE_BYTES,
            "len={} budget={TOOL_RESPONSE_BYTES}",
            encoded.len()
        );
        assert_eq!(result["checkpoint_path"], checkpoint_path);
        assert_eq!(result["summary"]["total"], 300);
        assert_eq!(result["summary"]["cancelled"], 1);
        assert_eq!(result["summary"]["queued"], 0);
        assert_eq!(result["origin"], "local_host");
        assert_eq!(result["completed_count"], 299);
        assert_eq!(result["running_count"], 0);
        assert_eq!(result["failed_count"], 0);
        assert_eq!(result["metrics"]["mcp_tool_calls"], 300);
        assert_eq!(result["metrics"]["mcp_tool_time_ms"], 3000);
        assert_eq!(result["metrics"]["merge_preflight_ms"], 37);
        assert!(result["items_omitted"].as_u64().unwrap() > 0);
        assert!(result["items"].as_array().unwrap().len() < 300);
    }

    #[tokio::test]
    async fn wait_response_shares_budget_and_status_cursor_retrieves_all_items() {
        use axum::extract::Query;
        use std::collections::{BTreeMap, BTreeSet};

        let token = "c".repeat(64);
        let items = (0..64)
            .map(|i| {
                json!({
                    "id": format!("item-{i}"),
                    "index": i,
                    "status": "completed",
                    "exit_code": 0,
                    "summary": "wide".repeat(1250),
                    "error": "long diagnostic".repeat(200),
                })
            })
            .collect::<Vec<_>>();
        let checkpoint = json!({
            "batch_id": "batch_page",
            "status": "running",
            "paused_reason": "overflow".repeat(1000),
            "merge_readiness": {
                "available": true,
                "pairs": (0..300).map(|_| json!({"reason": "large".repeat(500)})).collect::<Vec<_>>(),
                "merge_preflight_ms": 37
            },
            "items": items,
        });
        let initial = json!({
            "checkpoint": checkpoint,
            "token": token,
            "checkpoint_path": "checkpoint.json",
            "changed_items": (0..64).collect::<Vec<_>>(),
        });
        let route = axum::Router::new().route(
            "/local/batches/batch_page/wait",
            axum::routing::get(move |Query(query): Query<BTreeMap<String, String>>| {
                let mut value = initial.clone();
                async move {
                    if query.contains_key("after_token") {
                        value["resync_required"] = false.into();
                        value["timed_out"] = true.into();
                    } else {
                        value["resync_required"] = true.into();
                    }
                    axum::Json(value)
                }
            }),
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let handle = tokio::spawn(async move { axum::serve(listener, route).await.unwrap() });
        let cancellation = CancellationToken::new();
        let waited = |after_token: Option<String>| {
            wait(
                port,
                Ok(BatchWaitArgs {
                    batch_id: "batch_page".into(),
                    after_token,
                    timeout_ms: Some(100),
                    wake_on: None,
                }),
                cancellation.clone(),
                None,
            )
        };
        let first = waited(None).await.unwrap();
        assert!(encoded_size(&first) <= TOOL_RESPONSE_BYTES);
        assert_eq!(first["merge_readiness_truncated"], true);
        assert_eq!(first["merge_readiness"]["pair_count"], 300);
        assert_eq!(
            first["merge_readiness_detail"]["local_http_path"],
            "/local/batches/batch_page?progress=true"
        );
        assert_eq!(first["changed_items"].as_array().unwrap().len(), 64);
        assert!(first["changed_items"][0].get("summary").is_none());
        assert_eq!(first["next_page_cursor"], format!("{token}:0"));

        let delta = waited(Some("a".repeat(64))).await.unwrap();
        assert!(encoded_size(&delta) <= TOOL_RESPONSE_BYTES);
        assert_eq!(delta["timed_out"], true);
        assert_eq!(delta["recommended_next_action"], "continue_wait");
        assert_eq!(delta["suggested_timeout_ms"], 14_000);
        assert_eq!(delta["resync_required"], true);
        assert!(delta["changed_items_omitted"].as_u64().unwrap() > 0);

        let status_page = |page_cursor: Option<String>| {
            status(
                port,
                Ok(BatchStatusArgs {
                    batch_id: "batch_page".into(),
                    include_results: Some(false),
                    page_cursor,
                }),
                cancellation.clone(),
            )
        };
        let mut cursor = first["next_page_cursor"].as_str().map(str::to_owned);
        let mut seen = BTreeSet::new();
        for _ in 0..64 {
            let page = status_page(cursor.take()).await.unwrap();
            assert!(encoded_size(&page) <= TOOL_RESPONSE_BYTES);
            assert_eq!(page["summary"]["total"], 64);
            for item in page["items"].as_array().unwrap() {
                assert!(seen.insert(item["index"].as_u64().unwrap()));
            }
            cursor = page["next_page_cursor"].as_str().map(str::to_owned);
            if cursor.is_none() {
                break;
            }
        }
        assert_eq!(seen, (0..64).collect());
        let stale = status_page(Some(format!("{}:1", "d".repeat(64))))
            .await
            .unwrap_err();
        assert!(stale.contains("stale page_cursor"), "{stale}");

        handle.abort();
    }

    #[tokio::test]
    async fn wait_only_loads_new_terminal_previews() {
        use axum::extract::Path;
        use std::sync::{Arc, Mutex};

        let calls = Arc::new(Mutex::new(Vec::new()));
        let capture = calls.clone();
        let route = axum::Router::new().route(
            "/local/tasks/{id}",
            axum::routing::get(move |Path(id): Path<String>| {
                let capture = capture.clone();
                async move {
                    let available = id != "task_gone";
                    capture.lock().unwrap().push(id);
                    if available {
                        (
                            axum::http::StatusCode::OK,
                            axum::Json(json!({"delegate_report": {"summary": "done"}})),
                        )
                    } else {
                        (
                            axum::http::StatusCode::NOT_FOUND,
                            axum::Json(json!({"error": "fixture report missing"})),
                        )
                    }
                }
            }),
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let handle = tokio::spawn(async move { axum::serve(listener, route).await.unwrap() });
        let result = enrich(
            port,
            &json!({
                "batch_id": "batch_sparse",
                "status": "running",
                "items": [
                    {"id": "old", "index": 0, "task_id": "task_old", "status": "completed", "exit_code": 0},
                    {"id": "new", "index": 1, "task_id": "task_new", "status": "completed", "exit_code": 0},
                    {"id": "gone", "index": 2, "task_id": "task_gone", "status": "failed", "exit_code": 1},
                    {"id": "skipped", "index": 3, "task_id": null, "status": "skipped", "exit_code": 1}
                ]
            }),
            &"e".repeat(64),
            true,
            &json!("checkpoint.json"),
            SnapshotOptions {
                offset: 0,
                delta: Some(WaitDelta {
                    changes: vec![1, 2, 3],
                    resync_required: false,
                    timed_out: false,
                    wake_on: "terminal",
                    suggested_timeout_ms: 14_000,
                }),
            },
            &CancellationToken::new(),
        )
        .await
        .unwrap();
        assert_eq!(result["results"].as_array().unwrap().len(), 1);
        assert_eq!(result["results"][0]["id"], "new");
        assert_eq!(result["results_omitted"], 1);
        assert_eq!(result["results_unavailable"], 1);
        assert_eq!(result["truncated"], true);
        assert!(
            result["results_recovery"]
                .as_str()
                .unwrap()
                .contains("task_id")
        );
        assert!(result["next_page_cursor"].is_null());
        let mut requests = calls.lock().unwrap().clone();
        requests.sort();
        assert_eq!(requests, ["task_gone", "task_new"]);
        handle.abort();
    }

    #[tokio::test]
    async fn enrich_and_recommended_next_action_cover_origin_counts_and_states() {
        let checkpoint = json!({
            "batch_id": "batch_lead",
            "origin": "web_lead",
            "status": "running",
            "revision": 2,
            "updated_at": "2026-12-17T00:00:00Z",
            "max_parallel": 3,
            "paused_reason": null,
            "report_path": null,
            "items": [
                { "id": "a", "index": 0, "status": "completed", "exit_code": 0 },
                { "id": "b", "index": 1, "status": "running", "exit_code": null },
                { "id": "c", "index": 2, "status": "failed", "exit_code": 1 },
                { "id": "d", "index": 3, "status": "queued", "exit_code": null }
            ]
        });
        let result = enrich(
            0,
            &checkpoint,
            &"b".repeat(64),
            false,
            &json!("/tmp/batch_lead.json"),
            SnapshotOptions::default(),
            &CancellationToken::new(),
        )
        .await
        .unwrap();
        assert_eq!(result["origin"], "web_lead");
        assert_eq!(result["completed_count"], 1);
        assert_eq!(result["running_count"], 1);
        assert_eq!(result["failed_count"], 1);
        assert_eq!(result["summary"]["queued"], 1);

        assert_eq!(recommended_next_action("running"), "continue_wait");
        assert_eq!(recommended_next_action("queued"), "continue_wait");
        assert_eq!(recommended_next_action("paused"), "yield_to_user");
        for terminal in ["completed", "partial", "failed", "aborted", "cancelled"] {
            assert_eq!(recommended_next_action(terminal), "inspect_results");
        }
    }
}
