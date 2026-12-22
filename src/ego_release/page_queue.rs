use std::fs;
use std::io::{self, Read};
use std::path::{Path, PathBuf};
use std::time::Duration;

use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use crate::ego_bridge::run_state_in_space;
use crate::gemini_dom::{extract_nonce_result, parse_sentinel};
use crate::redact::TextKind;
use crate::runtime_state::{unix_now, write_atomic, write_json};
use crate::task_bus::{McpHeartbeat, ReportStatus, TaskRecord, TaskStatus};

use super::{coordination_root, log_page_cleanup, try_space_lock};

const DEFAULT_REVIEW_SEC: u64 = 30 * 60;
const MAX_WAIT_SEC: u64 = 24 * 60 * 60;
const MAX_REPLY_BYTES: usize = 128 * 1024;
const MAX_PATCH_BYTES: u64 = 8 * 1024 * 1024;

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
    #[serde(default)]
    pub(crate) terminal_approval: bool,
    #[serde(default)]
    pub(crate) delete_chat_on_close: bool,
    pub(crate) patch: Option<PathBuf>,
    #[serde(default)]
    pub(crate) patch_required: bool,
    #[serde(default)]
    pub(crate) patch_sha256: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) commit: Option<CommitReceipt>,
    pub(crate) acceptance_passed: bool,
    pub(crate) reason: String,
    pub(crate) created: u64,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
pub(crate) struct CommitReceipt {
    pub(crate) repo: PathBuf,
    pub(crate) sha: String,
}

impl CommitReceipt {
    pub(crate) async fn verified(&self, task_id: &str) -> bool {
        crate::delegate::worktree::retained_commit_matches(&self.repo, task_id, &self.sha).await
    }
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

fn record_path(directory: &Path, task_id: &str) -> PathBuf {
    let key = crate::read_output::sha256_hex(task_id.as_bytes());
    directory.join(format!("{key}.json"))
}

pub(crate) fn defer_page(port: u16, task: &PendingPage) -> io::Result<()> {
    let directory = crate::runtime_state::make_directory(&queue_dir(port))?;
    enqueue(&directory, task)
}

fn enqueue(directory: &Path, task: &PendingPage) -> io::Result<()> {
    let path = record_path(directory, &task.task_id);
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
            if record_path(directory, &record.task_id) != path {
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
    delegate_report: Option<SavedReportPath>,
}

#[derive(Deserialize)]
struct SavedReportPath {
    report_path: Option<PathBuf>,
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

fn read_patch(path: &Path) -> io::Result<Vec<u8>> {
    let file = fs::File::open(path)?;
    if !file.metadata()?.is_file() {
        return Err(io::Error::other("patch must be a regular file"));
    }
    let mut bytes = Vec::new();
    file.take(MAX_PATCH_BYTES + 1).read_to_end(&mut bytes)?;
    if bytes.is_empty() || bytes.len() as u64 > MAX_PATCH_BYTES {
        return Err(io::Error::other("patch must be between 1 byte and 8 MiB"));
    }
    Ok(bytes)
}

#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct DeliveryPatch {
    pub(crate) path: PathBuf,
    pub(crate) sha256: String,
}

impl DeliveryPatch {
    pub(crate) fn intact(&self) -> bool {
        read_patch(&self.path)
            .is_ok_and(|bytes| crate::read_output::sha256_hex(&bytes) == self.sha256)
    }
}

fn matched_workspace(
    recorded: Option<&Path>,
    actual: Option<&Path>,
) -> Result<PathBuf, &'static str> {
    let canonical_dir = |path: &Path| fs::canonicalize(path).ok().filter(|p| p.is_dir());
    let recorded = recorded.and_then(canonical_dir);
    actual
        .and_then(canonical_dir)
        .filter(|path| Some(path) == recorded.as_ref())
        .ok_or("task workspace no longer matches the recorded workspace")
}

async fn patch_git(root: &Path, index: &Path, args: &[&str]) -> Result<Vec<u8>, &'static str> {
    let mut command = crate::git_diff::git(root);
    command
        .env("GIT_INDEX_FILE", index)
        .args(args)
        .kill_on_drop(true);
    let output = tokio::time::timeout(Duration::from_secs(15), command.output())
        .await
        .map_err(|_| "Git patch operation timed out")?
        .map_err(|_| "could not start Git patch operation")?;
    output
        .status
        .success()
        .then_some(output.stdout)
        .ok_or("Git could not process the delivery patch")
}

/// Save only the reported files as a replay-verified patch under the original workspace lease.
pub async fn preserve_workspace_patch(
    lease_root: &Path,
    task_root: &Path,
    base: &str,
    files: &[String],
    destination: &Path,
    redactor: &crate::redact::Redactor,
) -> Result<DeliveryPatch, String> {
    let root = matched_workspace(Some(lease_root), Some(task_root))?;
    if !matches!(base.len(), 40 | 64) || !base.bytes().all(|byte| byte.is_ascii_hexdigit()) {
        return Err("invalid recorded task baseline".into());
    }
    if files.is_empty()
        || files.iter().any(|file| {
            let path = Path::new(file);
            path.as_os_str().is_empty()
                || path
                    .components()
                    .any(|part| !matches!(part, std::path::Component::Normal(_)))
                || redactor.is_sensitive_file(&root.join(path))
        })
    {
        return Err("reported files must be non-sensitive workspace paths".into());
    }
    let scratch = tempfile::tempdir().map_err(|error| error.to_string())?;
    let index = scratch.path().join("index");
    let patch = scratch.path().join("patch");
    let patch_path = patch.to_str().ok_or("patch path is not UTF-8")?;
    let head = patch_git(&root, &index, &["rev-parse", "HEAD"]).await?;
    if !String::from_utf8_lossy(&head)
        .trim()
        .eq_ignore_ascii_case(base)
    {
        return Err("the worktree HEAD changed since the task was submitted".into());
    }
    patch_git(&root, &index, &["read-tree", base]).await?;
    let mut add = vec!["--literal-pathspecs", "add", "-A", "--"];
    add.extend(files.iter().map(String::as_str));
    patch_git(&root, &index, &add).await?;
    let result = patch_git(&root, &index, &["write-tree"]).await?;
    let result = std::str::from_utf8(&result)
        .map_err(|_| "invalid result tree")?
        .trim();
    patch_git(
        &root,
        &index,
        &[
            "diff",
            "--cached",
            "--binary",
            "--no-renames",
            "--no-ext-diff",
            "--no-textconv",
            "--output",
            patch_path,
            base,
            "--",
        ],
    )
    .await?;
    let bytes = read_patch(&patch).map_err(|error| error.to_string())?;
    verify_patch(&root, base, result, &bytes, files).await?;
    write_atomic(destination, &bytes).map_err(|error| error.to_string())?;
    Ok(DeliveryPatch {
        path: destination.to_path_buf(),
        sha256: crate::read_output::sha256_hex(&bytes),
    })
}

/// Register a caller-supplied delivery patch after independently replaying it.
pub async fn register_patch(
    port: u16,
    task_id: &str,
    patch: &Path,
    base: &str,
    result: &str,
) -> Result<Value, String> {
    crate::runtime_state::validate_task_id(task_id).map_err(|error| error.to_string())?;
    if ![base, result]
        .iter()
        .all(|id| matches!(id.len(), 40 | 64) && id.bytes().all(|byte| byte.is_ascii_hexdigit()))
        || base.eq_ignore_ascii_case(result)
    {
        return Err("provide distinct full Git tree IDs for the base and result".into());
    }
    let path = record_path(&queue_dir(port), task_id);
    let load = || -> Result<PendingPage, String> {
        let bytes = fs::read(&path).map_err(|_| "no pending review for this task")?;
        let record: PendingPage =
            serde_json::from_slice(&bytes).map_err(|error| error.to_string())?;
        if record.task_id != task_id {
            return Err("review record belongs to a different task".into());
        }
        Ok(record)
    };
    let initial = load()?;
    let _lock = try_space_lock(&initial.space, true)
        .map_err(|error| error.to_string())?
        .ok_or("the task space is busy")?;
    let mut record = load()?;
    if record.space != initial.space
        || record.target != initial.target
        || unix_now().saturating_sub(record.created) >= MAX_WAIT_SEC
    {
        return Err("the original tab review has changed or expired".into());
    }
    let settled = snapshot(port, task_id).await?;
    if eligible(&record, &settled) != Err("verified_patch_missing") {
        return Err("the review is no longer waiting for a verified patch".into());
    }
    let root = matched_workspace(
        record.workspace.as_deref(),
        settled.task.execution_root.as_deref(),
    )?;
    let report = settled
        .task
        .report
        .as_ref()
        .ok_or("task report is missing")?;
    let patch_bytes = read_patch(patch).map_err(|error| error.to_string())?;
    verify_patch(&root, base, result, &patch_bytes, &report.changed_files).await?;
    let digest = crate::read_output::sha256_hex(&patch_bytes);
    let saved_patch = path.with_extension("patch");
    write_atomic(&saved_patch, &patch_bytes).map_err(|error| error.to_string())?;
    record.patch = Some(saved_patch);
    record.patch_sha256 = Some(digest.clone());
    record.reason = "verified_patch_registered".into();
    write_json(&path, &record).map_err(|error| error.to_string())?;
    Ok(json!({"task_id": task_id, "patch_sha256": digest, "queued_for_review": true}))
}

async fn verify_patch(
    root: &Path,
    base: &str,
    result: &str,
    patch_bytes: &[u8],
    expected_files: &[String],
) -> Result<(), String> {
    let scratch = tempfile::tempdir().map_err(|error| error.to_string())?;
    let index = scratch.path().join("index");
    let source = scratch.path().join("delivery.patch");
    fs::write(&source, patch_bytes).map_err(|error| error.to_string())?;
    patch_git(root, &index, &["read-tree", base]).await?;
    patch_git(
        root,
        &index,
        &[
            "apply",
            "--cached",
            "--binary",
            "--",
            source.to_str().ok_or("patch path is not UTF-8")?,
        ],
    )
    .await?;
    let replayed = patch_git(root, &index, &["write-tree"]).await?;
    if !String::from_utf8_lossy(&replayed)
        .trim()
        .eq_ignore_ascii_case(result)
    {
        return Err("patch replay does not match the reported result tree".into());
    }
    let changed = patch_git(
        root,
        &index,
        &[
            "diff-tree",
            "--no-commit-id",
            "--name-only",
            "--no-renames",
            "-r",
            "-z",
            base,
            result,
        ],
    )
    .await?;
    let changed = std::str::from_utf8(&changed).map_err(|_| "patch paths must be UTF-8")?;
    let mut actual: Vec<&str> = changed.split_terminator('\0').collect();
    let mut expected: Vec<&str> = expected_files.iter().map(String::as_str).collect();
    actual.sort_unstable();
    expected.sort_unstable();
    expected.dedup();
    if actual.is_empty() || actual != expected {
        return Err("patch paths do not match the original task report".into());
    }
    Ok(())
}

pub(crate) fn terminal_approval(task: &TaskRecord) -> bool {
    task.status == TaskStatus::NeedsHuman
        && task.error_code.as_deref() == Some("approval_card")
        && !task
            .browser_observation
            .as_ref()
            .is_some_and(|observation| observation.user_in_control)
}

fn read_only_unreported(task: &TaskRecord) -> bool {
    task.status == TaskStatus::CompletedUnreported
        && task
            .template
            .is_some_and(crate::task_bus::TaskTemplate::is_read_only)
}

fn eligible(record: &PendingPage, snapshot: &Snapshot) -> Result<(), &'static str> {
    let task = &snapshot.task;
    if task.task_id != record.task_id
        || !(if record.timed_out {
            task.status == TaskStatus::TimedOut || read_only_unreported(task)
        } else if record.terminal_approval {
            terminal_approval(task)
        } else {
            task.status == TaskStatus::Completed
        })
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
        || task.report.as_ref().is_some_and(|report| {
            !report.questions.is_empty()
                || (!record.terminal_approval && !report.blockers.is_empty())
        })
    {
        return Err("continuation_or_status_changed");
    }
    if snapshot.mcp_heartbeat.in_flight_calls != 0
        || snapshot.mcp_heartbeat.acceptance_in_flight != 0
    {
        return Err("calls_in_flight");
    }
    if !record.report.is_file()
        || (!task.acceptance_commands.is_empty() && !record.acceptance_passed)
    {
        return Err("outcome_not_preserved");
    }
    if (record.patch_required || record.patch.is_some())
        && !record.patch.as_ref().is_some_and(|patch| {
            if !patch.is_file() {
                return false;
            }
            record.patch_sha256.as_ref().is_none_or(|sha| {
                read_patch(patch).is_ok_and(|bytes| crate::read_output::sha256_hex(&bytes) == *sha)
            })
        })
    {
        return Err("verified_patch_missing");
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
        return task
            .nonce
            .as_deref()
            .and_then(|nonce| extract_nonce_result(reply, nonce))
            .or_else(|| (read_only_unreported(task) && !reply.trim().is_empty()).then_some(reply));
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
                          "url": record.url, "probe": record.probe, "terminalApproval": record.terminal_approval});
    if record.delete_chat_on_close && !record.timed_out && !record.terminal_approval {
        crate::chat_cleanup::add_exact_history_cleanup(&mut args, &record.url);
    }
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
            &json!({"task_id":record.task_id,"result":result,
                "source":"gemini_web","formal_receipt":false}),
        )
        .map_err(|error| format!("cannot preserve late reply: {error}"))?;
        args["inspectOnly"] = json!(false);
        args["expectedReply"] = json!(reply);
    }
    let fresh = snapshot(port, &record.task_id).await?;
    if let Err(reason) = eligible(record, &fresh) {
        return Ok(json!({"closed":false,"reason":reason}));
    }
    if let Some(commit) = &record.commit
        && !commit.verified(&record.task_id).await
    {
        return Ok(json!({"closed":false,"reason":"verified_commit_missing"}));
    }
    run_state_in_space(
        &record.space,
        "closeFinished",
        args,
        Duration::from_secs(12),
    )
    .await
}

pub(crate) fn retry(reason: &str) -> bool {
    matches!(
        reason,
        "generating"
            | "editor_not_idle"
            | "close_not_confirmed"
            | "page_not_settled_for_task"
            | "late_result_unconfirmed"
            | "calls_in_flight"
            | "reply_changed"
            | "verified_patch_missing"
            | "verified_commit_missing"
            | "retry_error"
    )
}

pub(super) fn pending_reason(port: u16, task_id: &str) -> io::Result<Option<String>> {
    let path = record_path(&queue_dir(port), task_id);
    match fs::read(path) {
        Ok(bytes) => Ok(Some(serde_json::from_slice::<PendingPage>(&bytes)?.reason)),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(error),
    }
}

pub(super) async fn review_saved_task_without_slot(port: u16, task_id: &str) -> io::Result<Value> {
    let state = snapshot(port, task_id).await.map_err(io::Error::other)?;
    let Some((space, target)) = state.task.browser_recovery.as_ref().and_then(|binding| {
        let (space, target) = binding
            .target_id
            .as_deref()?
            .strip_prefix("ego://")?
            .rsplit_once('/')?;
        (binding.ego_space.as_deref() == Some(space) && !target.is_empty())
            .then_some((space, target))
    }) else {
        return Ok(json!({"closed":false,"reason":"saved_delivery_binding_missing"}));
    };
    let Some(_space_lock) = try_space_lock(space, true)? else {
        return Ok(json!({"closed":false,"reason":"space_busy"}));
    };
    review_saved_delivery(port, task_id, space, target).await
}

pub(super) async fn review_saved_delivery(
    port: u16,
    task_id: &str,
    space: &str,
    target: &str,
) -> io::Result<Value> {
    let state = snapshot(port, task_id).await.map_err(io::Error::other)?;
    let refused = |reason| Ok(json!({"closed":false,"reason":reason}));
    let Some(summary) = state.delegate_report else {
        return refused("saved_delegate_report_missing");
    };
    let Some(path) = summary.report_path else {
        return refused("saved_delegate_report_missing");
    };
    let Some(report) = crate::runtime_state::read_json::<crate::delegate::DelegateReport>(
        &path,
        crate::budgets::REPORT_BYTES,
    )
    .ok()
    .flatten() else {
        return refused("saved_report_unreadable");
    };
    let Some(binding) = state.task.browser_recovery.as_ref() else {
        return refused("saved_delivery_binding_missing");
    };
    if report.task_id != task_id || report.status != state.task.status {
        return refused("saved_delivery_binding_unverified");
    }
    let address = format!("ego://{space}/{target}");
    if state.task.mode != "new"
        || !(matches!(report.status, TaskStatus::Completed | TaskStatus::TimedOut)
            || read_only_unreported(&state.task))
        || state.task.dispatch_phase != Some(crate::task_bus::DispatchPhase::Sent)
        || report
            .send_phase
            .as_deref()
            .is_some_and(|phase| phase != "sent")
        || report.review.is_some()
        || report.report_copy_error.is_some()
        || report.report_copy_pending_since.is_some()
        || !report.blockers.is_empty()
        || !report.questions.is_empty()
        || binding.ego_space.as_deref() != Some(space)
        || binding.target_id.as_deref() != Some(address.as_str())
        || report
            .target_id
            .as_ref()
            .is_some_and(|target| target != &address)
    {
        return refused("saved_delivery_binding_unverified");
    }
    let url = match report
        .chat_url
        .clone()
        .or_else(|| state.task.recovered_chat_url.clone())
    {
        Some(url) => url,
        None => {
            let probe = run_state_in_space(
                space,
                "inspectTaskTarget",
                json!({
                    "targetId": target, "taskId": task_id, "watch": true,
                    "probe": crate::gemini_dom::page_probe_script(&binding.selectors, false)
                }),
                Duration::from_secs(10),
            )
            .await
            .map_err(io::Error::other)?;
            let Some(url) = probe["chat_url"].as_str() else {
                return refused("saved_delivery_binding_missing");
            };
            url.to_owned()
        }
    };
    if !crate::delegate::is_specific_gemini_chat_url(&url) {
        return refused("saved_delivery_binding_unverified");
    }
    let timed_out = report.status == TaskStatus::TimedOut || read_only_unreported(&state.task);
    if !timed_out
        && (report.formal_receipt != Some(true) || report.exit_code != 0 || report.partial_output)
    {
        return refused("saved_delivery_unverified");
    }
    let read_only = state
        .task
        .template
        .is_some_and(crate::task_bus::TaskTemplate::is_read_only);
    let mut commit = None;
    if let Some(isolation) = &report.isolation {
        if isolation.retained_worktree.is_some() || isolation.preservation_error.is_some() {
            return refused("saved_delivery_retained");
        }
        if isolation.artifact_status.as_deref() == Some("verified_commit")
            && let (Some(repo), Some(sha)) = (&isolation.delivery_repo_root, &isolation.commit_sha)
        {
            commit = Some(CommitReceipt {
                repo: repo.clone(),
                sha: sha.clone(),
            });
        }
    }
    let patch = report.cleanup_patch.filter(DeliveryPatch::intact);
    let record = PendingPage {
        task_id: task_id.into(),
        space: space.into(),
        target: target.into(),
        url,
        probe: crate::gemini_dom::page_probe_script(&binding.selectors, timed_out),
        report: path,
        workspace: state.task.execution_root.clone(),
        timed_out,
        terminal_approval: false,
        delete_chat_on_close: false,
        patch: patch.as_ref().map(|patch| patch.path.clone()),
        patch_required: commit.is_none() && !read_only,
        patch_sha256: patch.map(|patch| patch.sha256),
        commit,
        acceptance_passed: report.acceptance_passed == Some(true),
        reason: "saved_delivery_review".into(),
        created: unix_now(),
    };
    let outcome = review(port, &record).await.map_err(io::Error::other)?;
    record.log(json!({"stage":"saved_delivery_review","outcome":outcome}));
    Ok(outcome)
}

pub async fn recover_task_page(port: u16, task_id: &str) -> io::Result<Value> {
    crate::runtime_state::validate_task_id(task_id)?;
    let path = record_path(&queue_dir(port), task_id);
    let read = || -> io::Result<Option<PendingPage>> {
        match fs::read(&path) {
            Ok(bytes) => Ok(Some(serde_json::from_slice(&bytes)?)),
            Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(None),
            Err(error) => Err(error),
        }
    };
    let Some(record) = read()? else {
        return super::page_slots::review_missing_record(port, task_id).await;
    };
    let Some(_lock) = try_space_lock(&record.space, true)? else {
        return Ok(json!({"closed":false,"reason":"space_busy"}));
    };
    let Some(current) = read()?.filter(|item| {
        item.task_id == task_id
            && item.space == record.space
            && item.target == record.target
            && item.created == record.created
    }) else {
        return Ok(json!({"closed":false,"reason":"cleanup_record_changed"}));
    };
    let outcome = review(port, &current).await.map_err(io::Error::other)?;
    current.log(json!({"stage":"targeted_review","outcome":outcome}));
    if outcome["closed"] == true {
        fs::remove_file(path)?;
    }
    Ok(outcome)
}

pub(super) async fn review_pending(port: u16, only_space: Option<&str>) -> io::Result<()> {
    let directory = queue_dir(port);
    let mut jobs = records(&directory)?;
    if let Some(space) = only_space {
        jobs.retain(|(_, item)| item.space == space);
    }
    if jobs.is_empty() {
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
        if !path.is_file() {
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
    super::page_slots::spawn_slot_review(port);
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
            super::page_slots::review(port).await;
            tokio::time::sleep(Duration::from_secs(delay)).await;
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn replay_requires_the_exact_tree_and_reported_paths() {
        let directory = tempfile::tempdir().unwrap();
        let root = directory.path();
        let git = |args: &[&str]| {
            let mut cmd = crate::git_diff::git(root);
            cmd.args(args);
            async move {
                let output = cmd.output().await.unwrap();
                assert!(output.status.success(), "{:?}", output.stderr);
                output.stdout
            }
        };
        git(&["init", "-q"]).await;
        let tracked = root.join("example.txt");
        fs::write(&tracked, "before\n").unwrap();
        git(&["add", "example.txt"]).await;
        let base = String::from_utf8(git(&["write-tree"]).await).unwrap();
        fs::write(&tracked, "after\n").unwrap();
        git(&["add", "example.txt"]).await;
        let result = String::from_utf8(git(&["write-tree"]).await).unwrap();
        let (base, result) = (base.trim(), result.trim());
        let patch = git(&["diff", "--binary", "--full-index", base, result]).await;
        let original_index = fs::read(root.join(".git").join("index")).unwrap();
        let expected = ["example.txt".to_owned()];

        assert_eq!(
            verify_patch(root, base, result, &patch, &expected).await,
            Ok(())
        );
        assert!(
            verify_patch(root, base, base, &patch, &expected)
                .await
                .is_err()
        );
        assert!(
            verify_patch(root, base, result, &patch, &["other.txt".into()])
                .await
                .is_err()
        );
        assert_eq!(
            fs::read(root.join(".git").join("index")).unwrap(),
            original_index
        );
        assert_eq!(fs::read_to_string(tracked).unwrap(), "after\n");
    }

    #[tokio::test]
    async fn managed_write_preserves_a_patch_for_the_same_workspace() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        let index = root.join("fixture-index");
        patch_git(root, &index, &["init", "-q"]).await.unwrap();
        fs::write(root.join("result.txt"), "before\n").unwrap();
        patch_git(root, &index, &["add", "--", "result.txt"])
            .await
            .unwrap();
        patch_git(
            root,
            &index,
            &[
                "-c",
                "user.name=QA",
                "-c",
                "user.email=qa@example.invalid",
                "-c",
                "commit.gpgsign=false",
                "commit",
                "-qm",
                "baseline",
            ],
        )
        .await
        .unwrap();
        let base = patch_git(root, &index, &["rev-parse", "HEAD"])
            .await
            .unwrap();
        let base = std::str::from_utf8(&base).unwrap().trim();
        let original_index = fs::read(&index).unwrap();
        fs::write(root.join("result.txt"), "after\n").unwrap();
        fs::write(root.join("other.txt"), "unrelated\n").unwrap();
        let task_root = fs::canonicalize(root).unwrap();
        let destination = root.join("delivery.patch");
        let redactor = crate::redact::Redactor::default();
        let files = ["result.txt".into()];
        let patch =
            preserve_workspace_patch(root, &task_root, base, &files, &destination, &redactor)
                .await
                .unwrap();
        assert!(patch.intact());
        let bytes = read_patch(&destination).unwrap();
        let bytes = std::str::from_utf8(&bytes).unwrap();
        assert!(bytes.contains("+after"));
        assert!(!bytes.contains("other.txt"));
        assert_eq!(fs::read(&index).unwrap(), original_index);
        assert!(!root.join(".git/index").exists());
        let other = tempfile::tempdir().unwrap();
        assert!(
            preserve_workspace_patch(root, other.path(), base, &files, &destination, &redactor,)
                .await
                .is_err()
        );
        assert!(
            preserve_workspace_patch(
                root,
                &task_root,
                base,
                &["result.txt".into(), "missing.txt".into()],
                &destination,
                &redactor,
            )
            .await
            .is_err()
        );
        fs::write(&destination, "damaged").unwrap();
        assert!(!patch.intact());
    }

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
            terminal_approval: false,
            delete_chat_on_close: false,
            patch: None,
            patch_required: false,
            commit: None,
            patch_sha256: None,
            acceptance_passed: false,
            reason: "generating".into(),
            created: 0,
        }
    }

    #[test]
    fn pending_identity_and_reason_survive_reload() {
        let directory = tempfile::tempdir().unwrap();
        let record = fixture().stamp();
        let path = record_path(directory.path(), &record.task_id);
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
        assert!(retry("verified_patch_missing"));
        assert!(!retry("space_not_agent_owned"));
        assert!(!retry("target_changed_or_unowned"));
        assert!(retry("page_not_settled_for_task"));
        assert!(!retry("task_target_mismatch"));
        assert_eq!(review_interval(None), 1_800);
        assert_eq!(review_interval(Some("10")), 10);
    }

    #[test]
    fn pending_write_requires_an_intact_delivery_patch() {
        let dir = tempfile::tempdir().unwrap();
        let bus = crate::task_bus::TaskBus::load(dir.path()).unwrap();
        let mut task = bus
            .submit_task(serde_json::from_value(json!({"prompt": "write"})).unwrap())
            .unwrap();
        let mut record = fixture().stamp();
        record.task_id = task.task_id.clone();
        record.timed_out = false;
        record.patch_required = true;
        record.report = dir.path().join("report.json");
        fs::write(&record.report, "{}").unwrap();
        task.status = TaskStatus::Completed;
        task.dispatch_phase = Some(crate::task_bus::DispatchPhase::Sent);
        let snapshot = Snapshot {
            task,
            mcp_heartbeat: McpHeartbeat::default(),
            delegate_report: None,
        };

        assert_eq!(eligible(&record, &snapshot), Err("verified_patch_missing"));
        let patch = dir.path().join("delivery.patch");
        fs::write(&patch, b"verified patch").unwrap();
        record.patch = Some(patch.clone());
        record.patch_sha256 = Some(crate::read_output::sha256_hex(b"verified patch"));
        assert_eq!(eligible(&record, &snapshot), Ok(()));
        fs::write(patch, b"changed").unwrap();
        assert_eq!(eligible(&record, &snapshot), Err("verified_patch_missing"));
    }

    #[test]
    fn only_terminal_approval_can_release_a_page() {
        let dir = tempfile::tempdir().unwrap();
        let bus = crate::task_bus::TaskBus::load(dir.path()).unwrap();
        let task = bus
            .submit_task(serde_json::from_value(json!({"prompt": "read"})).unwrap())
            .unwrap();
        let mut snapshot = Snapshot {
            task,
            mcp_heartbeat: McpHeartbeat::default(),
            delegate_report: None,
        };
        let mut record = fixture();
        record.task_id = snapshot.task.task_id.clone();
        record.timed_out = false;
        record.terminal_approval = true;
        record.report = dir.path().join("report.json");
        fs::write(&record.report, "{}").unwrap();
        snapshot.task.dispatch_phase = Some(crate::task_bus::DispatchPhase::Sent);
        snapshot.task.error_code = Some("approval_card".into());
        snapshot.task.status = TaskStatus::Running;
        assert_eq!(
            eligible(&record, &snapshot),
            Err("continuation_or_status_changed")
        );

        snapshot.task.status = TaskStatus::NeedsHuman;
        assert_eq!(eligible(&record, &snapshot), Ok(()));
        snapshot.mcp_heartbeat.in_flight_calls = 1;
        assert_eq!(eligible(&record, &snapshot), Err("calls_in_flight"));
        snapshot.mcp_heartbeat.in_flight_calls = 0;
        snapshot.task.error_code = Some("login_required".into());
        assert_eq!(
            eligible(&record, &snapshot),
            Err("continuation_or_status_changed")
        );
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

    #[test]
    fn unreported_read_only_reply_is_preserved_without_promoting_to_delivery() {
        let dir = tempfile::tempdir().unwrap();
        let bus = crate::task_bus::TaskBus::load(dir.path()).unwrap();
        let mut task = bus
            .submit_task(
                serde_json::from_value(json!({"prompt":"review", "template":"review"})).unwrap(),
            )
            .unwrap();
        task.status = TaskStatus::CompletedUnreported;
        assert_eq!(late_result(&task, "raw findings"), Some("raw findings"));
        assert_eq!(late_result(&task, " "), None);
        assert_eq!(task.status, TaskStatus::CompletedUnreported);
        task.template = Some(crate::task_bus::TaskTemplate::Build);
        assert_eq!(late_result(&task, "raw findings"), None);
    }
}
