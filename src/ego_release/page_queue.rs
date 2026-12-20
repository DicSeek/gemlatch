use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::time::Duration;

use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use crate::ego_bridge::run_state_in_space;
use crate::gemini_dom::{extract_nonce_result, parse_sentinel};
use crate::redact::TextKind;
use crate::runtime_state::{unix_now, write_json};
use crate::task_bus::{McpHeartbeat, ReportStatus, TaskRecord, TaskStatus};

use super::{coordination_root, gateway_has_no_active_tasks, log_page_cleanup, try_space_lock};

const DEFAULT_REVIEW_SEC: u64 = 30 * 60;
const MAX_WAIT_SEC: u64 = 24 * 60 * 60;
const MAX_REPLY_BYTES: usize = 128 * 1024;

#[derive(Clone, Debug, Deserialize, Serialize)]
pub(crate) struct PendingPage {
    pub(crate) task_id: String,
    pub(crate) space: String,
    pub(crate) target: String,
    pub(crate) url: String,
    pub(crate) probe: String,
    pub(crate) report: PathBuf,
    pub(crate) workspace: Option<PathBuf>,
    pub(crate) timed_out: bool,
    pub(crate) patch: Option<PathBuf>,
    pub(crate) acceptance_passed: bool,
    pub(crate) reason: String,
    pub(crate) created: u64,
}

impl PendingPage {
    pub(crate) fn stamp(mut self) -> Self {
        self.created = unix_now();
        self
    }

    fn log(&self, value: Value) {
        log_page_cleanup(
            Some(&self.report),
            self.workspace.as_deref(),
            &self.task_id,
            Ok(value),
        );
    }
}

fn queue_dir(port: u16) -> PathBuf {
    coordination_root()
        .join("ego-page-reviews")
        .join(port.to_string())
}

fn record_path(directory: &Path, task: &PendingPage) -> PathBuf {
    let key = crate::read_output::sha256_hex(task.task_id.as_bytes());
    directory.join(format!("{key}.json"))
}

pub(crate) fn defer_page(port: u16, task: &PendingPage) -> io::Result<()> {
    let directory = crate::runtime_state::make_directory(&queue_dir(port))?;
    enqueue(&directory, task)
}

fn enqueue(directory: &Path, task: &PendingPage) -> io::Result<()> {
    let path = record_path(directory, task);
    if path.exists() {
        return Ok(());
    }
    write_json(&path, task)
}

fn records(directory: &Path) -> io::Result<Vec<(PathBuf, PendingPage)>> {
    let entries = match fs::read_dir(directory) {
        Ok(entries) => entries,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(vec![]),
        Err(error) => return Err(error),
    };
    let mut records = Vec::new();
    for entry in entries {
        let entry = entry?;
        let path = entry.path();
        if path.extension().is_some_and(|ext| ext == "json") {
            let metadata = match entry.metadata() {
                Ok(metadata) => metadata,
                Err(error) if error.kind() == io::ErrorKind::NotFound => continue,
                Err(error) => return Err(error),
            };
            if !metadata.file_type().is_file() || metadata.len() > 256 * 1024 {
                return Err(io::Error::other("invalid ego page review record"));
            }
            let bytes = match fs::read(&path) {
                Ok(bytes) => bytes,
                Err(error) if error.kind() == io::ErrorKind::NotFound => continue,
                Err(error) => return Err(error),
            };
            let record: PendingPage = serde_json::from_slice(&bytes)?;
            if record_path(directory, &record) != path {
                return Err(io::Error::other(
                    "ego page review record has wrong identity",
                ));
            }
            records.push((path, record));
        }
    }
    Ok(records)
}

pub(super) fn has_pending_space(port: u16, space: &str) -> io::Result<bool> {
    Ok(records(&queue_dir(port))?
        .iter()
        .any(|(_, task)| task.space == space))
}

#[derive(Deserialize)]
struct Snapshot {
    task: TaskRecord,
    mcp_heartbeat: McpHeartbeat,
}

async fn snapshot(port: u16, task_id: &str) -> Result<Snapshot, String> {
    crate::local_http::get_json(
        port,
        &format!("/local/tasks/{task_id}"),
        Duration::from_secs(4),
    )
    .await
    .map_err(|error| error.to_string())
}

fn eligible(record: &PendingPage, snapshot: &Snapshot) -> Result<(), &'static str> {
    let task = &snapshot.task;
    if task.task_id != record.task_id
        || task.status
            != if record.timed_out {
                TaskStatus::TimedOut
            } else {
                TaskStatus::Completed
            }
        || task.dispatch_phase != Some(crate::task_bus::DispatchPhase::Sent)
        || task
            .recovered_chat_url
            .as_ref()
            .is_some_and(|url| url != &record.url)
        || task
            .browser_recovery
            .as_ref()
            .and_then(|binding| binding.ego_space.as_ref())
            .is_some_and(|space| space != &record.space)
        || task.worker_interrupted
        || task.acceptance_pending.is_some()
        || task
            .instructions
            .iter()
            .any(|instruction| instruction.delivered_at.is_none())
        || task
            .report
            .as_ref()
            .is_some_and(|report| !report.questions.is_empty() || !report.blockers.is_empty())
    {
        return Err("continuation_or_status_changed");
    }
    if snapshot.mcp_heartbeat.in_flight_calls != 0
        || snapshot.mcp_heartbeat.acceptance_in_flight != 0
    {
        return Err("calls_in_flight");
    }
    if !record.report.is_file()
        || record
            .patch
            .as_deref()
            .is_some_and(|patch| !patch.is_file())
        || (!task.acceptance_commands.is_empty() && !record.acceptance_passed)
    {
        return Err("outcome_not_preserved");
    }
    Ok(())
}

fn late_result<'a>(task: &TaskRecord, reply: &'a str) -> Option<&'a str> {
    if reply.len() > MAX_REPLY_BYTES {
        return None;
    }
    if task
        .template
        .is_some_and(crate::task_bus::TaskTemplate::is_read_only)
    {
        return extract_nonce_result(reply, task.nonce.as_deref()?);
    }
    let done = parse_sentinel(reply)?;
    (done.task_id.as_deref() == Some(task.task_id.as_str())
        && matches!(done.status, ReportStatus::Completed)
        && !done.summary.trim().is_empty()
        && done.blockers.is_empty()
        && done.questions.is_empty())
    .then_some(reply)
}

async fn review(port: u16, record: &PendingPage) -> Result<Value, String> {
    let settled = snapshot(port, &record.task_id).await?;
    if let Err(reason) = eligible(record, &settled) {
        return Ok(json!({"closed":false,"reason":reason}));
    }
    let mut args = json!({"targetId": record.target, "taskId": record.task_id,
                          "url": record.url, "probe": record.probe});
    if record.timed_out {
        args["inspectOnly"] = json!(true);
        let page = run_state_in_space(
            &record.space,
            "closeFinished",
            args.clone(),
            Duration::from_secs(12),
        )
        .await?;
        if page["reason"] != "reply_ready" {
            return Ok(page);
        }
        let Some(reply) = page["reply"].as_str() else {
            return Ok(json!({"closed":false,"reason":"late_result_unconfirmed"}));
        };
        let Some(result) = late_result(&settled.task, reply) else {
            return Ok(json!({"closed":false,"reason":"late_result_unconfirmed"}));
        };
        let artifact = record.report.with_extension("late-reply.json");
        let workspace: crate::delegate::attach::WorkspaceInfoResponse =
            crate::local_http::get_json(port, "/local/workspace", Duration::from_secs(4))
                .await
                .map_err(|error| error.to_string())?;
        let result = workspace
            .redactor()
            .map_err(|error| error.message)?
            .redact(TextKind::Source, result);
        write_json(
            &artifact,
            &json!({"task_id":record.task_id,"result":result}),
        )
        .map_err(|error| format!("cannot preserve late reply: {error}"))?;
        args["inspectOnly"] = json!(false);
        args["expectedReply"] = json!(reply);
    }
    let fresh = snapshot(port, &record.task_id).await?;
    if let Err(reason) = eligible(record, &fresh) {
        return Ok(json!({"closed":false,"reason":reason}));
    }
    run_state_in_space(
        &record.space,
        "closeFinished",
        args,
        Duration::from_secs(12),
    )
    .await
}

fn retry(reason: &str) -> bool {
    matches!(
        reason,
        "generating"
            | "editor_not_idle"
            | "late_result_unconfirmed"
            | "calls_in_flight"
            | "reply_changed"
            | "retry_error"
    )
}

pub(super) async fn review_pending(port: u16, only_space: Option<&str>) -> io::Result<()> {
    let directory = queue_dir(port);
    let mut jobs = records(&directory)?;
    if let Some(space) = only_space {
        jobs.retain(|(_, item)| item.space == space);
    }
    if jobs.is_empty() || gateway_has_no_active_tasks(port).await != Ok(true) {
        return Ok(());
    }
    if !crate::ego_bridge::ego_cli_installed() {
        return Ok(());
    }
    for (path, _) in jobs {
        let bytes = match fs::read(&path) {
            Ok(bytes) => bytes,
            Err(error) if error.kind() == io::ErrorKind::NotFound => continue,
            Err(error) => return Err(error),
        };
        let mut record: PendingPage = serde_json::from_slice(&bytes)?;
        let Some(_space_lock) = try_space_lock(&record.space, true)? else {
            continue;
        };
        if !path.is_file() || gateway_has_no_active_tasks(port).await != Ok(true) {
            continue;
        }
        let expired = unix_now().saturating_sub(record.created) >= MAX_WAIT_SEC;
        let outcome = if expired {
            json!({"closed":false,"reason":"review_window_expired"})
        } else {
            review(port, &record)
                .await
                .unwrap_or_else(|_| json!({"closed":false,"reason":"retry_error"}))
        };
        let reason = outcome["reason"].as_str().unwrap_or("closed");
        record.log(json!({"stage":"periodic_review","outcome":outcome}));
        if retry(reason) && !expired {
            record.reason = reason.to_owned();
            write_json(&path, &record)?;
            continue;
        }
        fs::remove_file(&path)?;
        if !has_pending_space(port, &record.space)?
            && gateway_has_no_active_tasks(port).await == Ok(true)
            && !matches!(
                reason,
                "space_not_agent_owned"
                    | "space_absent"
                    | "user_in_control"
                    | "target_or_owner_changed"
                    | "target_changed_or_unowned"
            )
        {
            let result =
                run_state_in_space(&record.space, "finish", json!({}), Duration::from_secs(12))
                    .await;
            record.log(json!({"stage":"auto_handback","released":result.ok().and_then(|v| v["released"].as_bool()).unwrap_or(false)}));
        }
    }
    Ok(())
}

fn review_interval(raw: Option<&str>) -> u64 {
    raw.and_then(|text| text.trim().parse::<u64>().ok())
        .filter(|seconds| *seconds != 0)
        .map(|seconds| seconds.clamp(5, 24 * 60 * 60))
        .unwrap_or(DEFAULT_REVIEW_SEC)
}

pub(super) fn spawn_review(port: u16) {
    if !crate::ego_bridge::ego_release_enabled() || crate::ego_bridge::driver_mode() == "cdp" {
        return;
    }
    let delay = review_interval(
        std::env::var("GEMLATCH_EGO_REVIEW_INTERVAL_SEC")
            .ok()
            .as_deref(),
    );
    tokio::spawn(async move {
        tokio::time::sleep(Duration::from_secs(15)).await;
        loop {
            if let Err(error) = review_pending(port, None).await {
                eprintln!("ego page review failed: {error}");
            }
            tokio::time::sleep(Duration::from_secs(delay)).await;
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    fn fixture() -> PendingPage {
        PendingPage {
            task_id: "t_review".into(),
            space: "QA space".into(),
            target: "tab-42".into(),
            url: "https://gemini.google.com/app/conversation".into(),
            probe: "probe".into(),
            report: "report.json".into(),
            workspace: None,
            timed_out: true,
            patch: None,
            acceptance_passed: false,
            reason: "generating".into(),
            created: 0,
        }
    }

    #[test]
    fn pending_identity_and_reason_survive_reload() {
        let directory = tempfile::tempdir().unwrap();
        let record = fixture().stamp();
        let path = record_path(directory.path(), &record);
        enqueue(directory.path(), &record).unwrap();
        let mut duplicate = record.clone();
        duplicate.reason = "duplicate attempt".into();
        enqueue(directory.path(), &duplicate).unwrap();
        let mut pending = records(directory.path()).unwrap();
        assert_eq!(pending.len(), 1);
        let (loaded_path, mut loaded) = pending.pop().unwrap();
        assert_eq!(loaded_path, path);
        assert_eq!(loaded.target, "tab-42");
        assert_eq!(loaded.reason, "generating");
        loaded.reason = "editor_not_idle".into();
        write_json(&loaded_path, &loaded).unwrap();
        assert_eq!(
            records(directory.path()).unwrap()[0].1.reason,
            "editor_not_idle"
        );
        fs::remove_file(path).unwrap();
        assert!(records(directory.path()).unwrap().is_empty());
    }

    #[tokio::test]
    async fn empty_queue_returns_without_gateway_or_browser() {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        assert!(!queue_dir(port).exists());
        tokio::time::timeout(Duration::from_millis(100), review_pending(port, None))
            .await
            .unwrap()
            .unwrap();
        assert!(!queue_dir(port).exists());
    }

    #[test]
    fn keeps_unconfirmed_timeout_and_protects_user_takeover() {
        assert!(retry("generating"));
        assert!(retry("late_result_unconfirmed"));
        assert!(!retry("space_not_agent_owned"));
        assert!(!retry("target_changed_or_unowned"));
        assert!(!retry("page_not_settled_for_task"));
        assert_eq!(review_interval(None), 1_800);
        assert_eq!(review_interval(Some("10")), 10);
    }

    #[test]
    fn timeout_needs_its_own_final_receipt() {
        let dir = tempfile::tempdir().unwrap();
        let bus = crate::task_bus::TaskBus::load(dir.path()).unwrap();
        let task = bus
            .submit_task(
                serde_json::from_value(json!({"prompt":"read", "template":"review"})).unwrap(),
            )
            .unwrap();
        let (start, end) = crate::task_bus::result_delimiters(task.nonce.as_deref().unwrap());
        assert!(late_result(&task, &format!("{start} unfinished")).is_none());
        assert_eq!(
            late_result(&task, &format!("{start} delivered {end}")),
            Some("delivered")
        );
    }
}
