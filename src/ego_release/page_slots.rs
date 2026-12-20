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

#[derive(Deserialize, Serialize)]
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
    if count(port).map_err(|error| error.to_string())? >= limit {
        super::review_pending_pages(port, None)
            .await
            .map_err(|error| error.to_string())?;
        review(port).await;
    }
    let lock_name = format!("ego page slots:{port}");
    let lock = loop {
        if let Some(lock) = try_space_lock(&lock_name, true).map_err(|error| error.to_string())? {
            break lock;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    };
    let existing = slots(port).map_err(|error| error.to_string())?;
    if existing.len() >= limit || existing.iter().any(|(_, slot)| slot.task_id == task_id) {
        return Err("ego page slots are full or already reserved; finish or resolve existing pages before dispatching".into());
    }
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
    drop(lock);
    Ok(Reservation { path, slot })
}

pub(crate) async fn review(port: u16) {
    let Ok(slots) = slots(port) else { return };
    for (path, slot) in slots {
        let response = get_json::<Value>(
            port,
            &format!("/local/tasks/{}", slot.task_id),
            Duration::from_secs(3),
        )
        .await;
        let done = match response {
            Ok(task) => !matches!(
                task["task"]["status"].as_str(),
                None | Some("pending" | "claimed" | "running")
            ),
            Err(crate::local_http::LocalHttpError::HttpStatus { status: 404, .. }) => {
                unix_now().saturating_sub(slot.created) > 60
            }
            Err(_) => false,
        };
        if !done {
            continue;
        }
        let Ok(Some(_lock)) = try_space_lock(&slot.space, true) else {
            continue;
        };
        let probe = run_state_in_space(
            &slot.space,
            "inspectSlot",
            json!({"targetId": slot.target}),
            Duration::from_secs(10),
        )
        .await;
        if probe.is_ok_and(|value| value["gone"] == true) {
            let _ = fs::remove_file(path);
        }
    }
}

pub(crate) fn release_closed(port: u16, task_id: &str) {
    if validate_task_id(task_id).is_ok() {
        let _ = fs::remove_file(directory(port).join(format!("{task_id}.json")));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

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
