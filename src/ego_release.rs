//! Automatic release of the ego task space after delegate work ends.
//!
//! In ego-driver mode every delegate state runs in its own short-lived
//! `ego-browser` process, so the task space stays under agent ownership after
//! the delegate finishes; the user then sees the space as occupied until they
//! manually take it back. This module schedules a detached one-shot release
//! (`task.finish`) once the gateway reports no active tasks, so the space
//! returns to the user automatically while the working Gemini tab stays open.
//!
//! Safety rules:
//! - Only releases when the driver actually is the ego task-space driver.
//! - Skips while any delegate task is active on the gateway (the active-task
//!   check and the `finish` run are not atomic; the runner re-checks ownership
//!   and a claimed-back space simply re-claims on the next state, so a lost
//!   race degrades to a harmless extra claim, not a broken delegate).
//! - Never touches a space the user is controlling (`user_in_control`).
//! - `GEMLATCH_EGO_RELEASE=0` disables scheduling and workers entirely.

use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::Duration;

use crate::clock::{SecondsFormat, Utc};

/// Grace period between the delegate report and the release: lets the gateway
/// finalize the task and gives the host agent a head start on follow-ups.
pub const DEFAULT_RELEASE_DELAY_SEC: u64 = 10;

const RELEASE_ATTEMPTS: u32 = 120;
const RELEASE_RETRY_DELAY_SEC: u64 = 60;

pub struct ReleaseSchedule {
    pub delay_sec: u64,
    pub cdp_port: u16,
    pub port: u16,
    pub log_file: Option<PathBuf>,
}

fn append_log(log_file: Option<&Path>, message: &str) {
    let Some(log_file) = log_file else {
        return;
    };
    if let Some(parent) = log_file.parent()
        && !parent.as_os_str().is_empty()
    {
        let _ = std::fs::create_dir_all(parent);
    }
    let line = format!(
        "[{}] ego_release: {}\n",
        Utc::now().to_rfc3339_opts(SecondsFormat::Millis, true),
        message
    );
    if let Ok(mut file) = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(log_file)
    {
        use std::io::Write;
        let _ = file.write_all(line.as_bytes());
    }
}

pub(crate) fn log_page_cleanup(
    report_path: &Path,
    task_id: &str,
    result: Result<serde_json::Value, String>,
) {
    let log = report_path.to_str().and_then(cleanup_log_from_report);
    let outcome = match result {
        Ok(value) => value.to_string(),
        Err(error) => format!("failed: {error}"),
    };
    append_log(
        log.as_deref(),
        &format!("task={task_id} page_cleanup={outcome}"),
    );
}

fn spawn_detached_self(args: &[String]) -> std::io::Result<()> {
    let exe = std::env::current_exe()?;
    let mut cmd = Command::new(exe);
    cmd.args(args)
        .env("GEMLATCH_EGO_SPACE", crate::ego_bridge::ego_space_name())
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        const DETACHED_PROCESS: u32 = 0x0000_0008;
        const CREATE_NEW_PROCESS_GROUP: u32 = 0x0000_0200;
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        cmd.creation_flags(DETACHED_PROCESS | CREATE_NEW_PROCESS_GROUP | CREATE_NO_WINDOW);
    }
    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;
        cmd.process_group(0);
    }
    cmd.spawn().map(|_| ())
}

/// Verify against the gateway that no delegate task is active.
async fn gateway_has_no_active_tasks(port: u16) -> Result<bool, String> {
    #[derive(serde::Deserialize)]
    struct Health {
        #[serde(default)]
        active_task_ids: Vec<String>,
        #[serde(default)]
        in_flight_calls: usize,
    }
    match crate::local_http::get_json::<Health>(port, "/health", Duration::from_secs(2)).await {
        Ok(h) => Ok(h.active_task_ids.is_empty() && h.in_flight_calls == 0),
        Err(e) => Err(format!("gateway health unavailable: {e}")),
    }
}

/// Derive the shared cleanup log path from the standard report path
/// (`<workspace>/.mcp-trash/reports/<task_id>.json`), independent of the
/// chat-cleanup module so the ego driver stays self-contained.
fn cleanup_log_from_report(report_path: &str) -> Option<PathBuf> {
    let reports_dir = Path::new(report_path).parent()?;
    let trash_dir = reports_dir.parent()?;
    if trash_dir.file_name().and_then(|name| name.to_str()) != Some(".mcp-trash") {
        return None;
    }
    Some(trash_dir.join("cleanup.log"))
}

/// Schedule the detached release when this delegate ended under the ego
/// driver. Called on every delegate terminal path (report or error); safe to
/// call for CDP-mode runs, which it filters out via the driver probe.
pub async fn maybe_schedule_after_delegate(port: u16, cdp_port: u16, report_path: Option<&str>) {
    if !crate::ego_bridge::ego_release_enabled() {
        return;
    }
    if !matches!(
        crate::ego_bridge::resolve_driver(cdp_port).await,
        crate::ego_bridge::ResolvedDriver::Ego
    ) {
        return;
    }
    let log_file = report_path.and_then(cleanup_log_from_report);
    let schedule = ReleaseSchedule {
        delay_sec: DEFAULT_RELEASE_DELAY_SEC,
        cdp_port,
        port,
        log_file,
    };
    let _ = schedule_release(&schedule);
}

fn build_release_args(schedule: &ReleaseSchedule) -> Vec<String> {
    [
        "ego-release".to_owned(),
        "--delay-sec".to_owned(),
        schedule.delay_sec.to_string(),
        "--cdp-port".to_owned(),
        schedule.cdp_port.to_string(),
        "--port".to_owned(),
        schedule.port.to_string(),
    ]
    .into_iter()
    .chain(
        schedule
            .log_file
            .iter()
            .flat_map(|path| ["--log-file".to_owned(), path.display().to_string()]),
    )
    .collect()
}

/// Spawn a detached, cross-platform one-shot release worker. Stdio is nulled so
/// the parent CLI can return immediately.
pub fn schedule_release(schedule: &ReleaseSchedule) -> std::io::Result<()> {
    let args = build_release_args(schedule);
    spawn_detached_self(&args)
}

/// One-shot release worker: wait out the grace period, wait for a quiet
/// gateway (bounded retries), then hand the ego task space back to the user.
pub async fn run_release_worker(
    delay_sec: u64,
    cdp_port: u16,
    port: u16,
    log_file: Option<&Path>,
) -> i32 {
    if delay_sec > 0 {
        tokio::time::sleep(Duration::from_secs(delay_sec)).await;
    }
    if !crate::ego_bridge::ego_release_enabled() {
        append_log(log_file, "skip reason=disabled");
        return 0;
    }
    let mut quiet = false;
    for attempt in 0..RELEASE_ATTEMPTS {
        match gateway_has_no_active_tasks(port).await {
            Ok(true) => {
                quiet = true;
                break;
            }
            Ok(false) => {
                if attempt + 1 == RELEASE_ATTEMPTS {
                    append_log(log_file, "skip reason=active_task");
                    return 0;
                }
            }
            Err(err) => {
                if attempt + 1 == RELEASE_ATTEMPTS {
                    append_log(
                        log_file,
                        &format!("skip reason=gateway_unavailable detail={err}"),
                    );
                    return 0;
                }
            }
        }
        tokio::time::sleep(Duration::from_secs(RELEASE_RETRY_DELAY_SEC)).await;
    }
    if !quiet {
        return 0;
    }
    if !matches!(
        crate::ego_bridge::resolve_driver(cdp_port).await,
        crate::ego_bridge::ResolvedDriver::Ego
    ) {
        append_log(log_file, "skip reason=driver_not_ego");
        return 0;
    }
    match crate::ego_bridge::release_space().await {
        Ok(value) => {
            let released = value
                .get("released")
                .and_then(serde_json::Value::as_bool)
                .unwrap_or(false);
            let reason = value
                .get("reason")
                .and_then(serde_json::Value::as_str)
                .unwrap_or_default();
            let msg = if released {
                "released".to_owned()
            } else {
                format!(
                    "skip reason={}",
                    if reason.is_empty() { "unknown" } else { reason }
                )
            };
            append_log(log_file, &msg);
            if released { 0 } else { 1 }
        }
        Err(err) => {
            append_log(log_file, &format!("failed detail={err}"));
            1
        }
    }
}

/// Gateway startup self-heal: if a previous gateway crashed mid-delegate, the
/// task space stays agent-owned forever. After startup (and managed-task
/// recovery) has settled, release it when no task is active.
pub fn spawn_startup_check(port: u16) {
    tokio::spawn(async move {
        tokio::time::sleep(Duration::from_secs(15)).await;
        if !crate::ego_bridge::ego_release_enabled() {
            return;
        }
        if crate::ego_bridge::driver_mode() == "cdp" || !crate::ego_bridge::ego_cli_installed() {
            return;
        }
        let quiet = gateway_has_no_active_tasks(port).await == Ok(true);
        if !quiet {
            return;
        }
        match crate::ego_bridge::release_space().await {
            Ok(value) => {
                let released = value
                    .get("released")
                    .and_then(serde_json::Value::as_bool)
                    .unwrap_or(false);
                if released {
                    eprintln!("ego-release: startup check released the task space");
                }
            }
            Err(err) => eprintln!("ego-release: startup check skipped ({err})"),
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cleanup_log_derived_only_from_mcp_trash_reports() {
        assert_eq!(
            cleanup_log_from_report("F:/ws/.mcp-trash/reports/task-1.json"),
            Some(PathBuf::from("F:/ws/.mcp-trash/cleanup.log"))
        );
        assert_eq!(cleanup_log_from_report("F:/ws/other/task-1.json"), None);
        assert_eq!(cleanup_log_from_report("task-1.json"), None);
    }

    #[test]
    fn schedule_args_include_ports_and_optional_log() {
        let with_log = ReleaseSchedule {
            delay_sec: 3,
            cdp_port: 9222,
            port: 3006,
            log_file: Some(PathBuf::from("F:/tmp/cleanup.log")),
        };
        let args = build_release_args(&with_log);
        assert_eq!(args.len(), 9);
        assert_eq!(args[0], "ego-release");
        assert!(args.contains(&"F:/tmp/cleanup.log".to_owned()));

        let without_log = ReleaseSchedule {
            log_file: None,
            ..with_log
        };
        assert_eq!(build_release_args(&without_log).len(), 7);
    }
}
