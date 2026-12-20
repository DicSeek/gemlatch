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

pub(crate) struct Reservation {
    path: PathBuf,
    slot: Slot,
}

impl Reservation {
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
        let lock = if only_task.is_some() {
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
        let probe = run_state_in_space(
            &slot.space,
            "inspectSlot",
            json!({"targetId": slot.target, "inspectOnly": lock.is_none()}),
            Duration::from_secs(10),
        )
        .await;
        if !probe.is_ok_and(|value| value["gone"] == true) {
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
    async fn four_reserved_pages_limit_admission_until_a_slot_is_released() {
        use axum::{Json, Router, routing::get};
        let ids = ["t_11", "t_22", "t_33", "t_44", "t_55"];
        let app =
            Router::new()
                .route(
                    "/health",
                    get(move || async move {
                        Json(json!({"active_task_ids":ids,"max_global_workers":4}))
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
        for task_id in &ids[..4] {
            let space = format!("test-{task_id}");
            reserve(port, task_id, space.clone())
                .await
                .unwrap()
                .bind(&format!("ego://{space}/target-{task_id}"))
                .unwrap();
        }
        assert_eq!(count(port).unwrap(), 4);
        assert!(
            reserve(port, ids[4], "test-extra".to_owned())
                .await
                .is_err()
        );
        release_closed(port, ids[0]);
        reserve(port, ids[4], "test-extra".to_owned())
            .await
            .unwrap();
        assert_eq!(count(port).unwrap(), 4);
        for id in ids {
            release_closed(port, id);
        }
        assert_eq!(count(port).unwrap(), 0);
        server.abort();
    }
}
