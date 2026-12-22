use std::fs;
use std::io;
use std::path::PathBuf;
use std::time::Duration;

use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use crate::ego_bridge::run_state_in_space;
use crate::local_http::get_json;
use crate::runtime_state::{make_directory, unix_now, validate_task_id, write_json};

use super::{coordination_root, try_space_lock};

const SLOT_REVIEW_INTERVAL: Duration = Duration::from_secs(15);

#[derive(Deserialize, PartialEq, Serialize)]
struct Slot {
    task_id: String,
    space: String,
    target: Option<String>,
    created: u64,
}

fn directory(port: u16) -> PathBuf {
    coordination_root()
        .join("ego-page-slots")
        .join(port.to_string())
}

fn slots(port: u16) -> io::Result<Vec<(PathBuf, Slot)>> {
    let entries = match fs::read_dir(directory(port)) {
        Ok(entries) => entries,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(error) => return Err(error),
    };
    let mut slots = Vec::new();
    for entry in entries {
        let path = entry?.path();
        if path.extension().is_none_or(|extension| extension != "json") {
            continue;
        }
        match fs::read(&path) {
            Ok(bytes) => {
                let slot: Slot = serde_json::from_slice(&bytes)?;
                validate_task_id(&slot.task_id)?;
                if path != directory(port).join(format!("{}.json", slot.task_id)) {
                    return Err(io::Error::other("ego page slot has the wrong identity"));
                }
                slots.push((path, slot));
            }
            Err(error) if error.kind() == io::ErrorKind::NotFound => {}
            Err(error) => return Err(error),
        }
    }
    Ok(slots)
}

pub fn count(port: u16) -> io::Result<usize> {
    slots(port).map(|slots| slots.len())
}

fn slot_probe_args(slot: &Slot, task: &Value) -> Option<Value> {
    let target = slot.target.as_deref()?;
    let recovery = serde_json::from_value::<crate::task_bus::BrowserRecovery>(
        task["task"]["browser_recovery"].clone(),
    )
    .ok()?;
    let address = format!("ego://{}/{target}", slot.space);
    if recovery.ego_space.as_deref() != Some(slot.space.as_str())
        || recovery
            .target_id
            .as_ref()
            .is_some_and(|target| target != &address)
    {
        return None;
    }
    let url = if let Some(recovered) = task["task"]["recovered_chat_url"].as_str() {
        recovered
    } else {
        let report = &task["delegate_report"];
        if report["task_id"].as_str()? != slot.task_id || report["target_id"].as_str()? != address {
            return None;
        }
        report["chat_url"].as_str()?
    };
    crate::delegate::is_specific_gemini_chat_url(url).then(|| {
        json!({"targetId":target,"taskId":slot.task_id,"url":url,
            "probe":crate::gemini_dom::page_probe_script(&recovery.selectors, false)})
    })
}

pub async fn status(port: u16, probe_browser: bool) -> io::Result<Vec<Value>> {
    let mut result = Vec::new();
    for (_, slot) in slots(port)? {
        let task = get_json::<Value>(
            port,
            &format!("/local/tasks/{}", slot.task_id),
            Duration::from_secs(3),
        )
        .await
        .ok();
        let pending = super::page_queue::pending_reason(port, &slot.task_id)?;
        let reason = if slot.target.is_none() {
            "target_not_bound"
        } else if let Some(reason) = pending.as_deref() {
            reason
        } else if let Some(task) = task.as_ref() {
            if !slot_task_terminal(task) {
                "active_or_unsettled"
            } else {
                match task["task"]["status"].as_str() {
                    Some("completed_unreported") => "formal_receipt_missing",
                    Some("timed_out") => "timed_out_without_cleanup_record",
                    Some("needs_human") => "human_action_or_review_required",
                    _ => "terminal_slot_awaiting_review",
                }
            }
        } else {
            "task_status_unavailable"
        };
        let generating = task
            .as_ref()
            .and_then(|task| task["task"]["browser_observation"]["generating"].as_bool());
        let browser = if probe_browser
            && let Some(args) = task.as_ref().and_then(|task| slot_probe_args(&slot, task))
        {
            Some(
                run_state_in_space(
                    &slot.space,
                    "inspectTaskTarget",
                    args,
                    Duration::from_secs(10),
                )
                .await
                .unwrap_or_else(|_| json!({"generating":null,"reason":"probe_unavailable"})),
            )
        } else {
            probe_browser.then(|| json!({"generating":null,"reason":"probe_binding_unavailable"}))
        };
        result.push(json!({
            "task_id":slot.task_id,"space":slot.space,"target_id":slot.target,
            "task_status":task.as_ref().and_then(|data| data["task"]["status"].as_str()),
            "last_observed_generating":generating,"reason":reason,"current_page":browser
        }));
    }
    Ok(result)
}

pub(crate) struct Reservation {
    path: PathBuf,
    slot: Slot,
}

impl Reservation {
    pub(crate) fn release_unopened(self, port: u16) {
        if let Ok(Some(_lock)) = try_space_lock(&format!("ego page slots:{port}"), true)
            && self.slot.target.is_none()
            && still_reserved(&self.path, &self.slot)
        {
            let _ = fs::remove_file(self.path);
        }
    }

    pub(crate) fn bind(mut self, address: &str) -> io::Result<()> {
        let (space, target) = address
            .strip_prefix("ego://")
            .and_then(|value| value.rsplit_once('/'))
            .filter(|(space, target)| *space == self.slot.space && !target.is_empty())
            .ok_or_else(|| io::Error::other("ego target does not match its reserved space"))?;
        debug_assert_eq!(space, self.slot.space);
        self.slot.target = Some(target.to_owned());
        write_json(&self.path, &self.slot)
    }
}

pub(crate) async fn reserve(
    port: u16,
    task_id: &str,
    space: String,
) -> Result<Reservation, String> {
    validate_task_id(task_id).map_err(|error| error.to_string())?;
    #[derive(Deserialize)]
    struct Health {
        active_task_ids: Vec<String>,
        max_global_workers: usize,
    }
    let health = get_json::<Health>(port, "/health", Duration::from_secs(4))
        .await
        .map_err(|error| error.to_string())?;
    let limit = health.max_global_workers.max(1);
    if !health.active_task_ids.iter().any(|id| id == task_id) {
        return Err("task is no longer active".into());
    }
    let lock_name = format!("ego page slots:{port}");
    for after_review in [false, true] {
        let lock = loop {
            if let Some(lock) =
                try_space_lock(&lock_name, true).map_err(|error| error.to_string())?
            {
                break lock;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        };
        let existing = slots(port).map_err(|error| error.to_string())?;
        if existing.iter().any(|(_, slot)| slot.task_id == task_id) {
            return Err("task already has an ego page slot".into());
        }
        if existing.len() < limit {
            let slot = Slot {
                task_id: task_id.into(),
                space,
                target: None,
                created: unix_now(),
            };
            let path = make_directory(&directory(port))
                .map_err(|error| error.to_string())?
                .join(format!("{task_id}.json"));
            write_json(&path, &slot).map_err(|error| error.to_string())?;
            return Ok(Reservation { path, slot });
        }
        drop(lock);
        if !after_review {
            super::review_pending_pages(port, None)
                .await
                .map_err(|error| error.to_string())?;
            review(port).await;
        }
    }
    Err("ego page slots are full; finish or resolve existing pages before dispatching".into())
}

fn still_reserved(path: &std::path::Path, expected: &Slot) -> bool {
    fs::read(path)
        .ok()
        .and_then(|bytes| serde_json::from_slice::<Slot>(&bytes).ok())
        .is_some_and(|current| current == *expected)
}

fn slot_task_terminal(task: &Value) -> bool {
    task["task"]["status"]
        .as_str()
        .and_then(|status| {
            serde_json::from_value::<crate::task_bus::TaskStatus>(json!(status)).ok()
        })
        .is_some_and(crate::task_bus::TaskStatus::is_terminal)
        && task["task"]["acceptance_pending"].is_null()
        && task["mcp_heartbeat"]["in_flight_calls"].as_u64() == Some(0)
        && task["mcp_heartbeat"]["acceptance_in_flight"].as_u64() == Some(0)
}

fn unclaimed_timeout_without_binding(task: &Value) -> bool {
    task["task"]["status"] == "timed_out"
        && task["worker_claimed"] == false
        && task["task"]["dispatch_phase"].is_null()
        && task["task"]["browser_recovery"].is_null()
        && task["task"]["recovered_chat_url"].is_null()
        && task["delegate_report"]["target_id"].is_null()
        && task["delegate_report"]["chat_url"].is_null()
        && task["delegate_report"]["send_phase"].is_null()
}

fn never_sent(task: &Value) -> bool {
    task["task"]["status"] == "failed"
        && task["worker_claimed"] == false
        && (task["task"]["dispatch_phase"] == "not_sent"
            || (task["task"]["dispatch_phase"].is_null()
                && task["task"]["browser_recovery"].is_null()
                && task["delegate_report"]["send_phase"] == "not_sent"))
}

pub(super) async fn review_missing_record(port: u16, task_id: &str) -> io::Result<Value> {
    let Some((path, slot)) = slots(port)?
        .into_iter()
        .find(|(_, slot)| slot.task_id == task_id)
    else {
        return super::page_queue::review_saved_task_without_slot(port, task_id).await;
    };
    let Some(target) = slot.target.as_deref() else {
        return Ok(json!({"closed":false,"reason":"target_not_bound"}));
    };
    let Some(_space) = try_space_lock(&slot.space, true)? else {
        return Ok(json!({"closed":false,"reason":"space_busy"}));
    };
    if !still_reserved(&path, &slot) {
        return Ok(json!({"closed":false,"reason":"slot_changed"}));
    }
    if super::page_queue::pending_reason(port, task_id)?.is_some() {
        return Ok(json!({"closed":false,"reason":"cleanup_record_available"}));
    }
    let outcome =
        super::page_queue::review_saved_delivery(port, task_id, &slot.space, target).await?;
    if outcome["closed"] == true
        && let Some(_admission) = try_space_lock(&format!("ego page slots:{port}"), true)?
        && still_reserved(&path, &slot)
    {
        fs::remove_file(path)?;
    }
    Ok(outcome)
}

pub(crate) async fn review(port: u16) {
    review_matching(port, None).await;
}

/// Reconcile one reservation using read-only browser inspection.
pub async fn reconcile_slot(port: u16, task_id: &str) -> io::Result<bool> {
    validate_task_id(task_id)?;
    review_matching(port, Some(task_id)).await;
    Ok(!directory(port)
        .join(format!("{task_id}.json"))
        .try_exists()?)
}

async fn review_matching(port: u16, only_task: Option<&str>) {
    let Ok(slots) = slots(port) else { return };
    for (path, slot) in slots {
        if only_task.is_some_and(|task_id| task_id != slot.task_id) {
            continue;
        }
        let response = get_json::<Value>(
            port,
            &format!("/local/tasks/{}", slot.task_id),
            Duration::from_secs(3),
        )
        .await;
        // A timeout without a recorded send can still have opened a page.
        // Only a live, different task marker can exclude an unbound candidate.
        let can_exclude_other_task_pages = response.as_ref().is_ok_and(|task| {
            never_sent(task) || (slot.target.is_none() && unclaimed_timeout_without_binding(task))
        });
        let done = match response {
            Ok(task) => slot_task_terminal(&task),
            Err(crate::local_http::LocalHttpError::HttpStatus { status: 404, .. }) => {
                unix_now().saturating_sub(slot.created) > 60
            }
            Err(_) => false,
        };
        if !done {
            continue;
        }
        let lock = if only_task.is_some() && slot.target.is_some() {
            None
        } else {
            match try_space_lock(&slot.space, true) {
                Ok(lock) => lock,
                Err(_) => continue,
            }
        };
        if lock.is_none() && slot.target.is_none() {
            continue;
        }
        if !still_reserved(&path, &slot) {
            continue;
        }
        // An unbound reservation may have stopped before opening a tab. In a
        // shared space, account for sibling targets without touching their pages.
        let sibling_targets = if slot.target.is_none() {
            let Ok(current) = self::slots(port) else {
                continue;
            };
            current
                .into_iter()
                .map(|(_, other)| other)
                .filter(|other| other.space == slot.space && other.task_id != slot.task_id)
                .filter_map(|other| other.target)
                .collect::<Vec<_>>()
        } else {
            Vec::new()
        };
        let probe = run_state_in_space(
            &slot.space,
            "inspectSlot",
            json!({"targetId": slot.target, "inspectOnly": only_task.is_some() || lock.is_none() || !sibling_targets.is_empty(),
                "siblingTargets": sibling_targets, "unsubmittedTask": can_exclude_other_task_pages.then_some(&slot.task_id),
                "probe": can_exclude_other_task_pages.then(|| crate::gemini_dom::page_probe_script(&Default::default(), false))}),
            Duration::from_secs(10),
        )
        .await;
        if !probe.is_ok_and(|value| value["gone"] == true) {
            drop(lock);
            if only_task.is_none()
                && slot.target.is_some()
                && super::page_queue::pending_reason(port, &slot.task_id)
                    .is_ok_and(|reason| reason.is_none())
            {
                let _ = review_missing_record(port, &slot.task_id).await;
            }
            continue;
        }
        let Ok(Some(_admission_lock)) = try_space_lock(&format!("ego page slots:{port}"), true)
        else {
            continue;
        };
        if still_reserved(&path, &slot) {
            let _ = fs::remove_file(path);
        }
    }
}

pub(super) fn spawn_slot_review(port: u16) {
    tokio::spawn(async move {
        let mut tick = tokio::time::interval(SLOT_REVIEW_INTERVAL);
        tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        loop {
            tick.tick().await;
            review(port).await;
        }
    });
}

pub(crate) fn release_closed(port: u16, task_id: &str) {
    if validate_task_id(task_id).is_ok() {
        let _ = fs::remove_file(directory(port).join(format!("{task_id}.json")));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn slot_probe_accepts_a_report_only_for_the_exact_reserved_target() {
        let slot = Slot {
            task_id: "t_probe".into(),
            space: "space".into(),
            target: Some("page".into()),
            created: 1,
        };
        let mut snapshot = json!({
            "task":{"browser_recovery":{
                "cdp_port":9222,"ego_space":"space","target_id":"ego://space/page",
                "selectors":crate::gemini_dom::DomSelectors::default()
            }},
            "delegate_report":{
                "task_id":"t_probe","target_id":"ego://space/page","chat_url":"https://gemini.google.com/app/chat"
            }
        });
        let args = slot_probe_args(&slot, &snapshot).unwrap();
        assert_eq!(args["targetId"], "page");
        assert_eq!(args["url"], "https://gemini.google.com/app/chat");
        snapshot["delegate_report"]["target_id"] = json!("ego://space/new-page");
        assert!(slot_probe_args(&slot, &snapshot).is_none());
        snapshot["task"]["recovered_chat_url"] = json!("https://gemini.google.com/app/recovered");
        assert_eq!(
            slot_probe_args(&slot, &snapshot).unwrap()["url"],
            "https://gemini.google.com/app/recovered"
        );
        snapshot["task"]["browser_recovery"]["target_id"] = json!("ego://space/new-page");
        assert!(slot_probe_args(&slot, &snapshot).is_none());
    }

    #[test]
    fn only_tasks_with_no_outstanding_work_can_reconcile_slots() {
        let mut task = json!({
            "task": {"status":"running","browser_observation":{"approval_waiting":true}},
            "mcp_heartbeat":{"in_flight_calls":0,"acceptance_in_flight":0}
        });
        assert!(!slot_task_terminal(&task));
        task["task"]["status"] = json!("needs_input");
        assert!(slot_task_terminal(&task));
        task["mcp_heartbeat"]["in_flight_calls"] = json!(1);
        assert!(!slot_task_terminal(&task));
        task["mcp_heartbeat"]["in_flight_calls"] = json!(0);
        task["task"]["acceptance_pending"] = json!({"started_at":1});
        assert!(!slot_task_terminal(&task));
    }

    #[test]
    fn unbound_timeout_with_no_dispatch_evidence_can_exclude_other_tasks() {
        let mut task = json!({"task":{"status":"timed_out"},"worker_claimed":false});
        assert!(unclaimed_timeout_without_binding(&task));
        task["task"]["dispatch_phase"] = json!("send_state_unknown");
        assert!(!unclaimed_timeout_without_binding(&task));
        task["task"]["dispatch_phase"] = Value::Null;
        task["delegate_report"]["target_id"] = json!("ego://space/page");
        assert!(!unclaimed_timeout_without_binding(&task));
        task["delegate_report"]["target_id"] = Value::Null;
        task["worker_claimed"] = json!(true);
        assert!(!unclaimed_timeout_without_binding(&task));
    }

    #[test]
    fn legacy_unsent_failure_needs_an_explicit_report_and_no_browser_binding() {
        let mut task = json!({
            "task": {"status":"failed"},
            "worker_claimed": false,
            "delegate_report": {"send_phase":"not_sent"},
        });
        assert!(never_sent(&task));
        task["task"]["browser_recovery"] = json!({"target_id":"ego://space/page"});
        assert!(!never_sent(&task));
        task["task"]["dispatch_phase"] = json!("not_sent");
        assert!(never_sent(&task));
        task["worker_claimed"] = json!(true);
        assert!(!never_sent(&task));
        task["worker_claimed"] = json!(false);
        task["task"]["dispatch_phase"] = json!("send_state_unknown");
        assert!(!never_sent(&task));
    }

    #[test]
    fn an_old_review_cannot_delete_a_rebound_slot() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("slot.json");
        let mut slot = Slot {
            task_id: "t_review".into(),
            space: "space".into(),
            target: None,
            created: 1,
        };
        write_json(&path, &slot).unwrap();
        assert!(still_reserved(&path, &slot));
        let mut rebound = fs::read(&path)
            .map(|bytes| serde_json::from_slice::<Slot>(&bytes).unwrap())
            .unwrap();
        rebound.target = Some("new-target".into());
        write_json(&path, &rebound).unwrap();
        assert!(!still_reserved(&path, &slot));
        slot.target = rebound.target;
        assert!(still_reserved(&path, &slot));
    }

    #[tokio::test]
    async fn eight_reserved_pages_refill_out_of_order_and_return_to_zero() {
        use axum::{Json, Router, routing::get};
        let ids: [String; 16] = std::array::from_fn(|index| format!("t_{index:02x}"));
        let eligible = ids.clone();
        let app = Router::new()
            .route(
                "/health",
                get(move || async move {
                    Json(json!({"active_task_ids":eligible,"max_global_workers":8}))
                }),
            )
            .route(
                "/local/tasks/{id}",
                get(|| async { Json(json!({"task":{"status":"running"}})) }),
            );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        assert_eq!(count(port).unwrap(), 0);
        for task_id in &ids[..8] {
            let space = format!("test-{task_id}");
            reserve(port, task_id, space.clone())
                .await
                .unwrap()
                .bind(&format!("ego://{space}/target-{task_id}"))
                .unwrap();
        }
        assert_eq!(count(port).unwrap(), 8);
        assert!(
            reserve(port, &ids[8], "test-extra".to_owned())
                .await
                .is_err()
        );
        for (next, finished) in [5, 0, 7, 2, 4, 1, 6, 3].into_iter().enumerate() {
            release_closed(port, &ids[finished]);
            let task_id = &ids[8 + next];
            let space = format!("test-{task_id}");
            reserve(port, task_id, space.clone())
                .await
                .unwrap()
                .bind(&format!("ego://{space}/target-{task_id}"))
                .unwrap();
            assert_eq!(count(port).unwrap(), 8);
        }
        for id in &ids[8..] {
            release_closed(port, id);
        }
        assert_eq!(count(port).unwrap(), 0);
        server.abort();
    }
}
