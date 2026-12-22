use std::collections::BTreeMap;
use std::fs;
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, RwLock};
use std::time::Duration;

use crate::clock::{SecondsFormat, Utc};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use tempfile::NamedTempFile;
use thiserror::Error;
use tokio::sync::watch;

use crate::guard::truncate_utf8;
use crate::redact::{Redactor, TextKind};
use crate::runtime_state::ManagedTaskRequest;
use crate::sandbox::{SandboxError, SandboxPath};
use crate::write_fence::WriteFence;

const TASKS_PATH: &str = ".mcp-trash/tasks.json";
const MAX_TASK_HISTORY: usize = 20;
const MAX_RECENT_TOOLS: usize = 16;
const MAX_REPORT_SUMMARY_BYTES: usize = 8 * 1024;
const MAX_PROMPT_BYTES: usize = 64 * 1024;
pub fn prompt_omitted_bytes(prompt: &str) -> usize {
    if prompt.len() <= MAX_PROMPT_BYTES {
        return 0;
    }
    prompt.len() - prompt.floor_char_boundary(MAX_PROMPT_BYTES - "\n[prompt truncated]".len())
}
pub const DEFAULT_ACCEPTANCE_TIMEOUT_SEC: u64 = 180;
pub const MAX_ACCEPTANCE_TIMEOUT_SEC: u64 = 600;
pub const DEFAULT_MAX_ACCEPTANCE_RETRIES: u32 = 3;
pub const MAX_ACCEPTANCE_RETRIES_LIMIT: u32 = 10;
pub const MAX_CONCURRENT_TASKS: usize = 8;

fn default_acceptance_timeout_sec() -> u64 {
    DEFAULT_ACCEPTANCE_TIMEOUT_SEC
}

fn default_max_acceptance_retries() -> u32 {
    DEFAULT_MAX_ACCEPTANCE_RETRIES
}

#[derive(Debug, Error)]
pub enum TaskBusError {
    #[error(transparent)]
    Sandbox(#[from] SandboxError),
    #[error(transparent)]
    Io(#[from] io::Error),
    #[error(transparent)]
    Json(#[from] serde_json::Error),
    #[error("task storage must not be a symbolic link: {0}")]
    UnsafeStorage(PathBuf),
    #[error("an active task is already running: {0}")]
    Conflict(String),
    #[error("task not found: {0}")]
    NotFound(String),
    #[error("invalid task request: {0}")]
    InvalidInput(String),
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TaskStatus {
    #[default]
    Pending,
    Claimed,
    Running,
    Completed,
    Failed,
    NeedsInput,
    CompletedUnreported,
    NeedsHuman,
    Cancelled,
    TimedOut,
    RateLimited,
}

impl TaskStatus {
    pub fn is_terminal(self) -> bool {
        !matches!(self, Self::Pending | Self::Claimed | Self::Running)
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum ReportStatus {
    Completed,
    Failed,
    NeedsInput,
}

impl From<ReportStatus> for TaskStatus {
    fn from(value: ReportStatus) -> Self {
        match value {
            ReportStatus::Completed => TaskStatus::Completed,
            ReportStatus::Failed => TaskStatus::Failed,
            ReportStatus::NeedsInput => TaskStatus::NeedsInput,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize, clap::ValueEnum)]
#[serde(rename_all = "snake_case")]
pub enum TaskTemplate {
    Recon,
    Build,
    Test,
    Review,
}

impl TaskTemplate {
    pub fn is_read_only(self) -> bool {
        matches!(self, Self::Recon | Self::Review)
    }

    pub fn instructions(self) -> &'static str {
        match self {
            Self::Recon => {
                "TEMPLATE [recon]: Strictly read-only (do NOT write files or run mutating commands; avoid Allow prompts). Return exact file_path:line_number references, key symbol signatures, call chains, and risk points."
            }
            Self::Build => {
                "TEMPLATE [build]: Read all relevant files first, then batch edits into minimal (1-2) multi-file safe_patch calls. Stay strictly within directory boundaries; do NOT run git commit/push. Ensure acceptance commands pass before submitting and populate risk_points."
            }
            Self::Test => {
                "TEMPLATE [test]: Focus on test coverage, edge cases, and deterministic tests. Batch test file writes; do NOT weaken assertions or alter unrelated production logic."
            }
            Self::Review => {
                "TEMPLATE [review]: Strictly read-only review using git_diff/batch_read/code_search. Categorize findings as BLOCKER / WARNING / NIT and conclude with APPROVE or CHANGES_REQUESTED."
            }
        }
    }
}

pub(crate) fn result_delimiters(nonce: &str) -> (String, String) {
    (
        format!("[[[GL_RESULT_{nonce}]]]"),
        format!("[[[END_GL_RESULT_{nonce}]]]"),
    )
}

pub(crate) fn task_notification_marker(task_id: &str) -> String {
    format!("[[[GL_TASK_{task_id}]]]")
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct AcceptanceCommandResult {
    pub command: String,
    pub passed: bool,
    pub exit_code: Option<i32>,
    pub timed_out: bool,
    pub duration_ms: u64,
    pub output_tail: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub verification: Option<crate::verification_cache::VerificationReceipt>,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct AcceptanceAttempt {
    pub attempt: u32,
    pub timestamp: String,
    pub passed: bool,
    pub total_duration_ms: u64,
    pub results: Vec<AcceptanceCommandResult>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct TaskReport {
    pub status: ReportStatus,
    pub summary: String,
    #[serde(default)]
    pub changed_files: Vec<String>,
    pub verification: Option<String>,
    #[serde(default)]
    pub blockers: Vec<String>,
    #[serde(default)]
    pub questions: Vec<String>,
    #[serde(default)]
    pub risk_points: Vec<String>,
    #[serde(default)]
    pub acceptance_passed: Option<bool>,
    pub reported_at: String,
    /// None denotes a legacy record whose provenance was not persisted.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub formal_receipt: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub symbol_summary: Option<String>,
}

#[derive(Clone, Debug)]
pub struct ReportSubmission {
    pub status: ReportStatus,
    pub summary: String,
    pub changed_files: Vec<String>,
    pub verification: Option<String>,
    pub blockers: Vec<String>,
    pub questions: Vec<String>,
    pub risk_points: Vec<String>,
    pub acceptance_passed: Option<bool>,
    pub symbol_summary: Option<String>,
}

#[derive(Clone, Debug)]
pub struct AcceptanceRecordInput {
    pub total_duration_ms: u64,
    pub results: Vec<AcceptanceCommandResult>,
    pub summary: String,
    pub changed_files: Vec<String>,
    pub verification: Option<String>,
    pub blockers: Vec<String>,
    pub questions: Vec<String>,
    pub risk_points: Vec<String>,
    pub symbol_summary: Option<String>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DispatchPhase {
    Preparing,
    Sending,
    NotSent,
    SendStateUnknown,
    Sent,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct BrowserRecovery {
    pub cdp_port: u16,
    pub ego_space: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub target_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub mentioned_app: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub chat_url: Option<String>,
    pub selectors: crate::gemini_dom::DomSelectors,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct BrowserObservation {
    pub generating: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub response_activity: Option<crate::gemini_dom::ResponseActivity>,
    pub user_in_control: bool,
    pub model: Option<String>,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub approval_waiting: bool,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub captcha_waiting: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub approval: Option<PendingApproval>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct PendingApproval {
    pub card: crate::gemini_dom::ApprovalCard,
    pub target_id: String,
    pub url: String,
    pub completed_calls: u64,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ApprovalAction {
    AllowOnce,
    Deny,
    AlwaysAllow,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ApprovalDecision {
    pub card_id: String,
    pub action: ApprovalAction,
    pub outcome: String,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct TaskInstruction {
    pub index: usize,
    pub text: String,
    pub queued_at: String,
    pub delivered_at: Option<String>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct TaskRecord {
    pub task_id: String,
    pub mode: String,
    pub status: TaskStatus,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub dispatch_phase: Option<DispatchPhase>,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub worker_interrupted: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub browser_recovery: Option<BrowserRecovery>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub recovered_chat_url: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub browser_observation: Option<BrowserObservation>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub approval_decisions: Vec<ApprovalDecision>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub execution_root: Option<PathBuf>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub instructions: Vec<TaskInstruction>,
    pub prompt: String,
    #[serde(default)]
    pub prompt_redactions: usize,
    #[serde(default)]
    pub constraints: Vec<String>,
    #[serde(default)]
    pub acceptance_criteria: Vec<String>,
    #[serde(default)]
    pub acceptance_commands: Vec<String>,
    #[serde(default)]
    pub acceptance_cwd: Option<String>,
    #[serde(default = "default_acceptance_timeout_sec")]
    pub acceptance_timeout_sec: u64,
    #[serde(default = "default_max_acceptance_retries")]
    pub max_acceptance_retries: u32,
    #[serde(default)]
    pub acceptance_attempts: u32,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub acceptance_pending: Option<u32>,
    #[serde(default)]
    pub prompt_truncated_bytes: usize,
    #[serde(default)]
    pub acceptance_history: Vec<AcceptanceAttempt>,
    #[serde(default)]
    pub template: Option<TaskTemplate>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub nonce: Option<String>,
    #[serde(default)]
    pub context_files: Vec<String>,
    #[serde(default)]
    pub auto_context: bool,
    #[serde(default)]
    pub allowed_write_globs: Vec<String>,
    #[serde(default)]
    pub forbidden_paths: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub isolation_branch: Option<String>,
    #[serde(default)]
    pub managed: bool,
    pub review_feedback: Option<String>,
    pub base_head: Option<String>,
    #[serde(default)]
    pub batch_id: Option<String>,
    #[serde(default)]
    pub batch_index: Option<usize>,
    #[serde(default)]
    pub require_task_id: bool,
    #[serde(default)]
    pub depth: u32,
    pub created_at: String,
    pub claimed_at: Option<String>,
    pub updated_at: String,
    pub completed_at: Option<String>,
    pub report: Option<TaskReport>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub actual_model: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error_code: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub duration_ms: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub approval_tool: Option<String>,
    #[serde(default)]
    pub seq: u64,
}

#[derive(Clone, Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SubmitTaskRequest {
    pub prompt: String,
    #[serde(default)]
    pub mode: Option<String>,
    #[serde(default)]
    pub constraints: Vec<String>,
    #[serde(default)]
    pub acceptance_criteria: Vec<String>,
    #[serde(default)]
    pub acceptance_commands: Vec<String>,
    #[serde(default)]
    pub acceptance_cwd: Option<String>,
    #[serde(default)]
    pub acceptance_timeout_sec: Option<u64>,
    #[serde(default)]
    pub max_acceptance_retries: Option<u32>,
    #[serde(default)]
    pub template: Option<TaskTemplate>,
    #[serde(default)]
    pub context_files: Vec<String>,
    #[serde(default)]
    pub auto_context: bool,
    #[serde(default)]
    pub allowed_write_globs: Vec<String>,
    #[serde(default)]
    pub forbidden_paths: Vec<String>,
    #[serde(default)]
    pub managed: Option<ManagedTaskRequest>,
    #[serde(default)]
    pub lease_owner: Option<String>,
    #[serde(default)]
    pub workspace_root: Option<PathBuf>,
    #[serde(default)]
    pub review_feedback: Option<String>,
    #[serde(default)]
    pub base_head: Option<String>,
    #[serde(default)]
    pub batch_id: Option<String>,
    #[serde(default)]
    pub batch_index: Option<usize>,
    #[serde(default)]
    pub allow_concurrent: bool,
    #[serde(default)]
    pub require_task_id: bool,
    #[serde(default)]
    pub depth: u32,
    #[serde(default)]
    pub wait_for_global_slot: bool,
    #[serde(default)]
    pub force: bool,
}

#[derive(Clone, Debug, Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CancelTaskRequest {
    #[serde(default)]
    pub abort_inflight: bool,
}

#[derive(Clone, Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct FinalizeTaskRequest {
    pub status: TaskStatus,
    #[serde(default)]
    pub summary: Option<String>,
    #[serde(default)]
    pub changed_files: Vec<String>,
    #[serde(default)]
    pub verification: Option<String>,
    #[serde(default)]
    pub blockers: Vec<String>,
    #[serde(default)]
    pub questions: Vec<String>,
    #[serde(default)]
    pub risk_points: Vec<String>,
    #[serde(default)]
    pub abort_inflight: bool,
    #[serde(default)]
    pub approval_card: bool,
    #[serde(default)]
    pub actual_model: Option<String>,
    #[serde(default)]
    pub error_code: Option<String>,
    #[serde(default)]
    pub duration_ms: Option<u64>,
    #[serde(default)]
    pub approval_tool: Option<String>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct ToolTrace {
    pub tool: String,
    pub ok: bool,
    pub duration_ms: u64,
    pub timestamp: String,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct McpHeartbeat {
    pub in_flight_calls: usize,
    #[serde(default)]
    pub completed_calls: u64,
    #[serde(default)]
    pub total_tool_duration_ms: u64,
    #[serde(default)]
    pub mcp_request_bytes: u64,
    #[serde(default)]
    pub mcp_response_bytes: u64,
    #[serde(default)]
    pub acceptance_in_flight: usize,
    #[serde(default)]
    pub acceptance_started_unix: u64,
    pub total_calls_for_task: u64,
    pub last_tool_name: Option<String>,
    pub last_activity_at: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub first_successful_business_tool_at: Option<String>,
    pub recent_tools: Vec<ToolTrace>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct TaskSnapshot {
    pub task: TaskRecord,
    pub mcp_heartbeat: McpHeartbeat,
    pub seq: u64,
}

impl McpHeartbeat {
    pub(crate) fn recent_activity(&self, window: Duration) -> bool {
        self.last_activity_at
            .as_deref()
            .and_then(|timestamp| crate::clock::DateTime::parse_from_rfc3339(timestamp).ok())
            .is_some_and(|timestamp| {
                Utc::now()
                    .signed_duration_since(timestamp.with_timezone(&Utc))
                    .to_std()
                    .is_ok_and(|elapsed| elapsed < window)
            })
    }
}

impl TaskSnapshot {
    pub fn activity(&self) -> &'static str {
        task_activity(&self.task, Some(&self.mcp_heartbeat))
    }
}

fn task_activity(task: &TaskRecord, heartbeat: Option<&McpHeartbeat>) -> &'static str {
    if task.status.is_terminal() {
        return "terminal";
    }
    if heartbeat.is_some_and(|hb| hb.acceptance_in_flight > 0) {
        return "acceptance_running";
    }
    if heartbeat.is_some_and(|hb| hb.in_flight_calls > 0) {
        return "tool_running";
    }
    if let Some(browser) = &task.browser_observation {
        if browser.user_in_control {
            return "user_in_control";
        }
        if browser.approval_waiting {
            return "approval_waiting";
        }
        if browser.captcha_waiting {
            return "captcha_waiting";
        }
        if let Some(page) = &browser.response_activity {
            if page.generating() {
                return "generating";
            }
            if (page.turn_complete || page.tool_limit)
                && task.dispatch_phase == Some(DispatchPhase::Sent)
                && task.claimed_at.is_some()
                && task
                    .report
                    .as_ref()
                    .and_then(|report| report.formal_receipt)
                    != Some(true)
                && !heartbeat.is_some_and(|hb| hb.recent_activity(Duration::from_secs(15)))
            {
                return "idle_needs_continue";
            }
        } else if browser.generating && !task.worker_interrupted {
            return "generating";
        }
    }
    if task.worker_interrupted {
        return "interrupted";
    }
    if task.claimed_at.is_some() {
        return "claimed";
    }
    match task.dispatch_phase {
        Some(DispatchPhase::Preparing) => "preparing",
        Some(DispatchPhase::Sending) => "sending",
        Some(DispatchPhase::SendStateUnknown) => "awaiting_page_receipt",
        Some(DispatchPhase::NotSent) => "not_sent",
        Some(DispatchPhase::Sent) => "awaiting_claim",
        None => "pending",
    }
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
#[serde(default)]
struct TaskStoreData {
    tasks: Vec<TaskRecord>,
    #[serde(default)]
    notification_seq: u64,
}

impl TaskStoreData {
    fn notification_seq(&self) -> u64 {
        self.tasks
            .iter()
            .map(|task| task.seq)
            .max()
            .unwrap_or(0)
            .max(self.notification_seq)
    }
}

// Active tasks and managed recovery references are never evicted by history retention.
// Managed records are archived separately, with stable task-ID lookups.
fn trim_history(data: &mut TaskStoreData) {
    let mut excess = data
        .tasks
        .iter()
        .filter(|t| !t.managed && t.status.is_terminal())
        .count()
        .saturating_sub(MAX_TASK_HISTORY);
    data.tasks.retain(|t| {
        if !t.managed && t.status.is_terminal() && excess > 0 {
            excess -= 1;
            false
        } else {
            true
        }
    });
}

fn active_tasks_require_explicit_id(data: &TaskStoreData) -> bool {
    let mut count = 0usize;
    for task in &data.tasks {
        if !task.status.is_terminal() {
            if task.require_task_id {
                return true;
            }
            count += 1;
            if count > 1 {
                return true;
            }
        }
    }
    false
}

struct BusState {
    data: TaskStoreData,
    heartbeats: BTreeMap<String, McpHeartbeat>,
    total_in_flight: usize,
    seq: u64,
}

pub struct TaskBus {
    sandbox: SandboxPath,
    state: Mutex<BusState>,
    writer: Mutex<()>,
    notify_tx: watch::Sender<u64>,
    redactor: RwLock<Arc<Redactor>>,
    global_storage: Option<PathBuf>,
}

impl TaskBus {
    pub fn load(root: impl AsRef<Path>) -> Result<Self, TaskBusError> {
        let sandbox = SandboxPath::new(root)?;
        let path = storage_path(&sandbox)?;
        let mut data = match crate::budgets::read_file(&path, crate::budgets::TASK_STORE_BYTES) {
            Ok(bytes) => serde_json::from_slice::<TaskStoreData>(&bytes)?,
            Err(error) if error.kind() == io::ErrorKind::NotFound => TaskStoreData::default(),
            Err(error) => return Err(error.into()),
        };
        trim_history(&mut data);
        let initial_seq = data.notification_seq();
        let (notify_tx, _) = watch::channel(initial_seq);
        Ok(Self {
            sandbox,
            writer: Mutex::new(()),
            state: Mutex::new(BusState {
                data,
                heartbeats: BTreeMap::new(),
                total_in_flight: 0,
                seq: initial_seq,
            }),
            notify_tx,
            redactor: RwLock::new(Arc::new(Redactor::default())),
            global_storage: None,
        })
    }

    /// Opens the gateway store, using pre-upgrade workspace history on first use.
    pub fn with_global_storage(mut self, path: PathBuf) -> Result<Self, TaskBusError> {
        if let Some(data) = read_store(&path)? {
            let guard = self.state.get_mut().expect("task bus mutex poisoned");
            guard.data = data;
            guard.seq = guard.data.notification_seq();
            self.notify_tx.send_replace(guard.seq);
        }
        self.global_storage = Some(path);
        Ok(self)
    }

    pub fn with_unrestricted(mut self, enabled: bool) -> Self {
        self.sandbox = self.sandbox.clone().with_unrestricted(enabled);
        self
    }

    pub fn with_redactor(self, redactor: Arc<Redactor>) -> Self {
        self.set_redactor(redactor);
        self
    }

    pub fn set_redactor(&self, redactor: Arc<Redactor>) {
        *self.redactor.write().expect("task redaction lock poisoned") = redactor;
    }

    fn redactor(&self) -> Arc<Redactor> {
        self.redactor
            .read()
            .expect("task redaction lock poisoned")
            .clone()
    }

    pub fn write_fence_for_task(&self, task_id: &str) -> Result<WriteFence, TaskBusError> {
        let guard = self.state.lock().expect("task bus mutex poisoned");
        let task = guard
            .data
            .tasks
            .iter()
            .rev()
            .find(|task| task.task_id == task_id)
            .ok_or_else(|| TaskBusError::NotFound(task_id.to_owned()))?;
        task_write_fence(&task.allowed_write_globs, &task.forbidden_paths)
    }

    pub fn active_write_fence(&self) -> Result<WriteFence, TaskBusError> {
        let guard = self.state.lock().expect("task bus mutex poisoned");
        if active_tasks_require_explicit_id(&guard.data) {
            return Err(TaskBusError::InvalidInput(
                "task_id is required while concurrent tasks are active".into(),
            ));
        }
        match guard
            .data
            .tasks
            .iter()
            .rev()
            .find(|task| !task.status.is_terminal())
        {
            Some(task) => task_write_fence(&task.allowed_write_globs, &task.forbidden_paths),
            None => Ok(WriteFence::default()),
        }
    }

    pub fn check_mutation_for_task(
        &self,
        task_id: Option<&str>,
        isolation_branch: Option<&str>,
    ) -> Result<(), &'static str> {
        let guard = self.state.lock().expect("task bus mutex poisoned");
        if let Some(id) = task_id {
            let active = guard
                .data
                .tasks
                .iter()
                .rev()
                .find(|task| task.task_id == id && !task.status.is_terminal());
            if let Some(branch) = isolation_branch {
                return match active {
                    Some(task)
                        if task.isolation_branch.as_deref() == Some(branch)
                            && !task.template.is_some_and(TaskTemplate::is_read_only) =>
                    {
                        Ok(())
                    }
                    _ => Err("isolated workspace is awaiting review or cleanup"),
                };
            }
            let Some(task) = active else {
                return Err("task is no longer active");
            };
            if task.template.is_some_and(TaskTemplate::is_read_only) {
                return Err(
                    "read-only delegated tasks cannot mutate the workspace or run mutating commands",
                );
            }
            return Ok(());
        }
        if active_tasks_require_explicit_id(&guard.data) {
            return Err("task_id is required while concurrent tasks are active");
        }
        let active = guard
            .data
            .tasks
            .iter()
            .rev()
            .find(|task| !task.status.is_terminal());
        if let Some(branch) = isolation_branch {
            return match active {
                Some(task)
                    if task.isolation_branch.as_deref() == Some(branch)
                        && !task.template.is_some_and(TaskTemplate::is_read_only) =>
                {
                    Ok(())
                }
                _ => Err("isolated workspace is awaiting review or cleanup"),
            };
        }
        if active.is_some_and(|task| task.template.is_some_and(TaskTemplate::is_read_only)) {
            return Err(
                "read-only delegated tasks cannot mutate the workspace or run mutating commands",
            );
        }
        Ok(())
    }

    pub(crate) fn check_mutation(
        &self,
        isolation_branch: Option<&str>,
    ) -> Result<(), &'static str> {
        self.check_mutation_for_task(None, isolation_branch)
    }

    pub fn subscribe(&self) -> watch::Receiver<u64> {
        self.notify_tx.subscribe()
    }

    pub fn check_web_lead_main_mutation(&self) -> Result<(), Vec<String>> {
        let guard = self.state.lock().expect("task bus mutex poisoned");
        let conflicting: Vec<String> = guard
            .data
            .tasks
            .iter()
            .filter(|task| !task.status.is_terminal() && task.isolation_branch.is_none())
            .map(|task| task.task_id.clone())
            .collect();
        if conflicting.is_empty() {
            Ok(())
        } else {
            Err(conflicting)
        }
    }

    pub fn check_mutation_for_lead_main(&self) -> Result<(), Vec<String>> {
        self.check_web_lead_main_mutation()
    }

    fn report_summary(&self, text: &str) -> String {
        let (safe, _) = self.redactor().redact_counted(TextKind::Source, text);
        truncate_utf8(&safe, MAX_REPORT_SUMMARY_BYTES, "\n[summary truncated]")
    }

    fn archive_path(&self, task_id: &str) -> Result<PathBuf, TaskBusError> {
        let store = match &self.global_storage {
            Some(path) => path.clone(),
            None => storage_path(&self.sandbox)?,
        };
        let dir = store.with_extension("archive");
        if fs::symlink_metadata(&dir).is_ok_and(|m| m.file_type().is_symlink()) {
            return Err(TaskBusError::UnsafeStorage(dir));
        }
        Ok(dir.join(format!(
            "{}.json",
            crate::read_output::sha256_hex(task_id.as_bytes())
        )))
    }

    fn archived(&self, task_id: &str) -> Result<TaskRecord, TaskBusError> {
        let path = self.archive_path(task_id)?;
        let bytes = match crate::budgets::read_file(&path, crate::budgets::TASK_STORE_BYTES) {
            Ok(bytes) => bytes,
            Err(e) if e.kind() == io::ErrorKind::NotFound => {
                return Err(TaskBusError::NotFound(task_id.into()));
            }
            Err(e) => return Err(e.into()),
        };
        let record: TaskRecord = serde_json::from_slice(&bytes)?;
        if record.task_id != task_id || !record.status.is_terminal() {
            return Err(TaskBusError::UnsafeStorage(path));
        }
        Ok(record)
    }

    // Writers hold the writer lock from reading the previous version to publication.
    // Readers and heartbeat completions can still use the old state during disk I/O.
    fn publish(
        &self,
        mut data: TaskStoreData,
        seq: u64,
        update: impl FnOnce(&mut BTreeMap<String, McpHeartbeat>),
    ) -> Result<(), TaskBusError> {
        data.notification_seq = seq;
        self.persist(&mut data)?;
        let mut state = self.state.lock().expect("task bus mutex poisoned");
        let BusState {
            data: state_data,
            heartbeats,
            seq: state_seq,
            ..
        } = &mut *state;
        *state_data = data;
        *state_seq = seq;
        heartbeats.retain(|id, _| state_data.tasks.iter().any(|t| t.task_id == *id));
        update(heartbeats);
        self.notify_tx.send_replace(seq);
        Ok(())
    }

    fn persist(&self, data: &mut TaskStoreData) -> Result<(), TaskBusError> {
        let redactor = self.redactor();
        // Write immutable history first. The original store remains authoritative until
        // its atomic replacement, so an interrupted migration can simply retry.
        let mut keep_from = data.tasks.len();
        let mut hot_bytes = 0usize;
        for (index, task) in data.tasks.iter().enumerate().rev() {
            let size = serde_json::to_vec(task)?.len();
            if index + 1 < data.tasks.len()
                && task.status.is_terminal()
                && (hot_bytes.saturating_add(size) > 4 * 1024 * 1024
                    || data.tasks.len() - index > MAX_TASK_HISTORY + 1)
            {
                break;
            }
            hot_bytes = hot_bytes.saturating_add(size);
            keep_from = index;
        }
        if keep_from > 0 {
            for task in &data.tasks[..keep_from] {
                if !task.status.is_terminal() {
                    continue;
                }
                let path = self.archive_path(&task.task_id)?;
                fs::create_dir_all(path.parent().expect("archive parent"))?;
                let mut safe = task.clone();
                Self::redact_task(&redactor, &mut safe);
                crate::runtime_state::write_atomic(
                    &path,
                    &crate::budgets::encode_json(&safe, crate::budgets::TASK_STORE_BYTES)?,
                )?;
            }
            let mut index = 0;
            data.tasks.retain(|task| {
                let keep = index >= keep_from || !task.status.is_terminal();
                index += 1;
                keep
            });
        }
        let mut safe = data.clone();
        for task in &mut safe.tasks {
            Self::redact_task(&redactor, task);
        }
        let bytes = crate::budgets::encode_json(&safe, crate::budgets::TASK_STORE_BYTES)?;
        if let Some(path) = &self.global_storage {
            crate::runtime_state::write_atomic(path, &bytes)?;
            Ok(())
        } else {
            persist_store(&self.sandbox, &bytes)
        }
    }

    pub fn submit_task(&self, req: SubmitTaskRequest) -> Result<TaskRecord, TaskBusError> {
        self.submit_task_at(req, &self.sandbox, None, None)
    }

    pub fn submit_task_at(
        &self,
        req: SubmitTaskRequest,
        sandbox: &SandboxPath,
        id: Option<String>,
        isolation_branch: Option<String>,
    ) -> Result<TaskRecord, TaskBusError> {
        self.submit_checked(req, sandbox, id, isolation_branch, |_| Ok(()))
    }

    pub fn validate_submission(
        req: &SubmitTaskRequest,
    ) -> Result<(u64, u32, String), TaskBusError> {
        if req.allow_concurrent && req.force {
            return Err(TaskBusError::InvalidInput(
                "force cannot be combined with allow_concurrent".into(),
            ));
        }
        task_write_fence(&req.allowed_write_globs, &req.forbidden_paths)?;
        if req.template.is_some_and(TaskTemplate::is_read_only)
            && (!req.allowed_write_globs.is_empty() || !req.forbidden_paths.is_empty())
        {
            return Err(TaskBusError::InvalidInput(
                "read-only task templates cannot configure write rules".into(),
            ));
        }
        if req.template.is_some_and(TaskTemplate::is_read_only)
            && !req.acceptance_commands.is_empty()
        {
            return Err(TaskBusError::InvalidInput(
                "read-only task templates cannot run acceptance commands".into(),
            ));
        }
        if req.prompt.trim().is_empty() {
            return Err(TaskBusError::InvalidInput(
                "prompt must not be empty".into(),
            ));
        }
        if req.acceptance_commands.len() > 16 {
            return Err(TaskBusError::InvalidInput(
                "at most 16 acceptance commands are allowed".into(),
            ));
        }
        for cmd in &req.acceptance_commands {
            if cmd.trim().is_empty() || cmd.contains('\0') {
                return Err(TaskBusError::InvalidInput(
                    "acceptance_commands must not be empty or contain NUL".into(),
                ));
            }
        }
        let acceptance_timeout_sec = match req.acceptance_timeout_sec {
            Some(0) => {
                return Err(TaskBusError::InvalidInput(
                    "acceptance_timeout_sec must be between 1 and 600".into(),
                ));
            }
            Some(sec) => sec.min(MAX_ACCEPTANCE_TIMEOUT_SEC),
            None => DEFAULT_ACCEPTANCE_TIMEOUT_SEC,
        };
        let max_acceptance_retries = match req.max_acceptance_retries {
            Some(n) if !(1..=MAX_ACCEPTANCE_RETRIES_LIMIT).contains(&n) => {
                return Err(TaskBusError::InvalidInput(format!(
                    "max_acceptance_retries must be between 1 and {MAX_ACCEPTANCE_RETRIES_LIMIT}"
                )));
            }
            Some(n) => n,
            None => DEFAULT_MAX_ACCEPTANCE_RETRIES,
        };
        let mode = match req.mode.as_deref().unwrap_or("new") {
            "new" => "new".to_owned(),
            "continue" => "continue".to_owned(),
            other => {
                return Err(TaskBusError::InvalidInput(format!(
                    "unsupported mode '{other}'; expected 'new' or 'continue'"
                )));
            }
        };

        Ok((acceptance_timeout_sec, max_acceptance_retries, mode))
    }

    pub fn submit_checked(
        &self,
        req: SubmitTaskRequest,
        sandbox: &SandboxPath,
        id: Option<String>,
        isolation_branch: Option<String>,
        check: impl FnOnce(&TaskRecord) -> Result<(), TaskBusError>,
    ) -> Result<TaskRecord, TaskBusError> {
        let (acceptance_timeout_sec, max_acceptance_retries, mode) =
            Self::validate_submission(&req)?;
        if let Some(ref cwd) = req.acceptance_cwd {
            crate::shell::resolve_cwd_with_sandbox(sandbox, Some(cwd)).map_err(|err| {
                TaskBusError::InvalidInput(format!("invalid acceptance_cwd '{cwd}': {err}"))
            })?;
        }
        let _writer = self.writer.lock().expect("task writer mutex poisoned");
        let guard = self.state.lock().expect("task bus mutex poisoned");
        let mut next_data = guard.data.clone();
        let timestamp = now();
        let mut next_seq = guard.seq;
        drop(guard);

        let active_count = next_data
            .tasks
            .iter()
            .filter(|task| !task.status.is_terminal())
            .count();
        if req.allow_concurrent {
            if active_count >= MAX_CONCURRENT_TASKS {
                return Err(TaskBusError::Conflict(format!(
                    "maximum concurrent active tasks ({MAX_CONCURRENT_TASKS}) reached"
                )));
            }
        } else if active_count > 0 {
            if !req.force {
                let active_id = next_data
                    .tasks
                    .iter()
                    .rev()
                    .find(|task| !task.status.is_terminal())
                    .expect("active task exists")
                    .task_id
                    .clone();
                return Err(TaskBusError::Conflict(active_id));
            }
            for active in next_data
                .tasks
                .iter_mut()
                .filter(|task| !task.status.is_terminal())
            {
                next_seq = next_seq.saturating_add(1);
                active.acceptance_pending = None;
                active.status = TaskStatus::Cancelled;
                active.updated_at = timestamp.clone();
                active.completed_at = Some(timestamp.clone());
                active.seq = next_seq;
            }
        }

        next_seq = next_seq.saturating_add(1);
        let (safe_prompt, prompt_redactions) = self
            .redactor()
            .redact_counted(TextKind::Source, &req.prompt);
        let prompt = truncate_utf8(&safe_prompt, MAX_PROMPT_BYTES, "\n[prompt truncated]");
        let record = TaskRecord {
            task_id: id.unwrap_or_else(generate_task_id),
            mode,
            status: TaskStatus::Pending,
            dispatch_phase: None,
            worker_interrupted: false,
            browser_recovery: None,
            recovered_chat_url: None,
            browser_observation: None,
            approval_decisions: Vec::new(),
            execution_root: Some(sandbox.root().to_path_buf()),
            instructions: Vec::new(),
            prompt_redactions,
            constraints: req.constraints,
            acceptance_criteria: req.acceptance_criteria,
            acceptance_commands: req.acceptance_commands,
            acceptance_cwd: req.acceptance_cwd,
            acceptance_timeout_sec,
            max_acceptance_retries,
            acceptance_attempts: 0,
            acceptance_pending: None,
            prompt_truncated_bytes: prompt_omitted_bytes(&safe_prompt),
            prompt,
            acceptance_history: Vec::new(),
            template: req.template,
            nonce: req
                .template
                .filter(|t| t.is_read_only())
                .map(|_| generate_nonce()),
            context_files: req.context_files,
            auto_context: req.auto_context,
            allowed_write_globs: req.allowed_write_globs,
            forbidden_paths: req.forbidden_paths,
            isolation_branch,
            managed: req.managed.is_some(),
            review_feedback: req.review_feedback,
            base_head: req.base_head,
            batch_id: req.batch_id,
            batch_index: req.batch_index,
            require_task_id: req.require_task_id,
            depth: req.depth,
            created_at: timestamp.clone(),
            claimed_at: None,
            updated_at: timestamp,
            completed_at: None,
            report: None,
            actual_model: None,
            error_code: None,
            duration_ms: None,
            approval_tool: None,
            seq: next_seq,
        };
        // Reserve room for up to ten rounds of escaped command tails and the final report.
        if serde_json::to_vec(&record)?.len() > 1024 * 1024
            || serde_json::to_vec(&record.acceptance_commands)?.len() > 128 * 1024
        {
            return Err(TaskBusError::InvalidInput("task exceeds 1 MiB or commands exceed 128 KiB; shorten inputs to reserve completion space".into()));
        }
        check(&record)?;
        next_data.tasks.push(record.clone());
        trim_history(&mut next_data);

        let inserted_id = record.task_id.clone();
        self.publish(next_data, next_seq, move |heartbeats| {
            heartbeats.insert(inserted_id, McpHeartbeat::default());
        })?;
        Ok(record)
    }
    pub fn claim_pending_task(
        &self,
        task_id: Option<&str>,
    ) -> Result<Option<TaskRecord>, TaskBusError> {
        self.claim_prepared(task_id, |task| Ok(task.clone()))
    }

    pub(crate) fn claim_prepared<T>(
        &self,
        task_id: Option<&str>,
        prepare: impl FnOnce(&TaskRecord) -> Result<T, TaskBusError>,
    ) -> Result<Option<T>, TaskBusError> {
        let mut record =
            {
                let guard = self.state.lock().expect("task bus mutex poisoned");
                if task_id.is_none() && active_tasks_require_explicit_id(&guard.data) {
                    return Err(TaskBusError::InvalidInput(
                        "task_id is required while concurrent tasks are active".into(),
                    ));
                }
                let Some(task) =
                    guard.data.tasks.iter().rev().find(|t| {
                        !t.status.is_terminal() && task_id.is_none_or(|id| t.task_id == id)
                    })
                else {
                    return Ok(None);
                };
                task.clone()
            };
        let version = record.seq;
        let pending = record.status == TaskStatus::Pending;
        let needs_nonce =
            record.nonce.is_none() && record.template.is_some_and(TaskTemplate::is_read_only);
        if pending {
            record.status = TaskStatus::Claimed;
            record.claimed_at = Some(now());
        }
        if needs_nonce {
            record.nonce = Some(generate_nonce());
        }
        let mut has_instructions = false;
        let delivered_at = now();
        for instruction in &mut record.instructions {
            if instruction.delivered_at.is_none() {
                instruction.delivered_at = Some(delivered_at.clone());
                has_instructions = true;
            }
        }
        if pending || needs_nonce || has_instructions {
            record.updated_at = now();
            record.seq = version.saturating_add(1);
        }
        let prepared = prepare(&record)?;
        let _writer = self.writer.lock().expect("task writer mutex poisoned");
        let guard = self.state.lock().expect("task bus mutex poisoned");
        let Some(index) = guard.data.tasks.iter().rposition(|task| {
            task.task_id == record.task_id && task.seq == version && !task.status.is_terminal()
        }) else {
            return Err(TaskBusError::Conflict(
                "task changed during claim; retry get_pending_task".into(),
            ));
        };
        if pending || needs_nonce || has_instructions {
            let mut next = guard.data.clone();
            record.seq = guard.seq.saturating_add(1);
            record.dispatch_phase = guard.data.tasks[index].dispatch_phase;
            record.browser_observation = guard.data.tasks[index].browser_observation.clone();
            record.approval_decisions = guard.data.tasks[index].approval_decisions.clone();
            next.tasks[index] = record;
            let seq = guard.seq.saturating_add(1);
            drop(guard);
            self.publish(next, seq, |_| {})?;
        }
        Ok(Some(prepared))
    }

    pub fn begin_acceptance(
        &self,
        id: &str,
        attempt: u32,
    ) -> Result<AcceptanceGuard<'_>, TaskBusError> {
        let _writer = self.writer.lock().expect("task writer mutex poisoned");
        let guard = self.state.lock().expect("task bus mutex poisoned");
        let mut data = guard.data.clone();
        let task = data
            .tasks
            .iter_mut()
            .find(|t| t.task_id == id)
            .ok_or_else(|| TaskBusError::NotFound(id.into()))?;
        if task
            .instructions
            .iter()
            .any(|item| item.delivered_at.is_none())
        {
            return Err(TaskBusError::Conflict("call get_pending_task with the same task ID to read appended instructions before acceptance".into()));
        }
        if task.status.is_terminal()
            || task.acceptance_attempts + 1 != attempt
            || attempt > task.max_acceptance_retries
            || task.acceptance_pending.is_some()
        {
            return Err(TaskBusError::Conflict(format!(
                "acceptance attempt {attempt} unavailable or awaiting confirmation. Inspect the task and command effects. If the worker was interrupted, cancel the task and submit a new one after checking the results."
            )));
        }
        task.acceptance_pending = Some(attempt);
        task.updated_at = now();
        let seq = guard.seq.saturating_add(1);
        task.seq = seq;
        drop(guard);
        let hb_id = id.to_owned();
        self.publish(data, seq, move |heartbeats| {
            let heartbeat = heartbeats.entry(hb_id).or_default();
            heartbeat.acceptance_in_flight = 1;
            heartbeat.acceptance_started_unix = crate::runtime_state::unix_now();
        })?;
        Ok(AcceptanceGuard {
            bus: self,
            id: id.to_owned(),
        })
    }

    pub fn report_task_done(
        &self,
        task_id: &str,
        submission: ReportSubmission,
    ) -> Result<TaskRecord, TaskBusError> {
        let ReportSubmission {
            status,
            summary,
            changed_files,
            verification,
            blockers,
            questions,
            risk_points,
            acceptance_passed,
            symbol_summary,
        } = submission;
        let _writer = self.writer.lock().expect("task writer mutex poisoned");
        let guard = self.state.lock().expect("task bus mutex poisoned");
        let mut next_data = guard.data.clone();
        let index = next_data
            .tasks
            .iter()
            .rposition(|task| task.task_id == task_id)
            .ok_or_else(|| TaskBusError::NotFound(task_id.to_owned()))?;
        let target_status: TaskStatus = status.into();
        let current = next_data.tasks[index].status;
        if current == target_status {
            return Ok(next_data.tasks[index].clone());
        }
        if current.is_terminal() {
            return Err(TaskBusError::Conflict(format!(
                "task {task_id} is already finalized with status {current:?}"
            )));
        }
        let timestamp = now();
        let next_seq = guard.seq.saturating_add(1);
        let task = &mut next_data.tasks[index];
        if status == ReportStatus::Completed
            && task
                .instructions
                .iter()
                .any(|item| item.delivered_at.is_none())
        {
            return Err(TaskBusError::Conflict("call get_pending_task with the same task ID to read appended instructions before reporting completion".into()));
        }
        task.status = target_status;
        task.acceptance_pending = None;
        task.updated_at = timestamp.clone();
        task.completed_at = Some(timestamp.clone());
        task.seq = next_seq;
        task.report = Some(TaskReport {
            status,
            summary: self.report_summary(&summary),
            changed_files,
            verification,
            blockers,
            questions,
            risk_points,
            acceptance_passed,
            symbol_summary,
            reported_at: timestamp,
            formal_receipt: Some(true),
        });
        let record = task.clone();
        drop(guard);
        self.publish(next_data, next_seq, |_| {})?;
        Ok(record)
    }

    pub fn record_acceptance_pass_and_complete(
        &self,
        task_id: &str,
        input: AcceptanceRecordInput,
    ) -> Result<TaskRecord, TaskBusError> {
        let AcceptanceRecordInput {
            total_duration_ms,
            results,
            summary,
            changed_files,
            verification,
            blockers,
            questions,
            risk_points,
            symbol_summary,
        } = input;
        let _writer = self.writer.lock().expect("task writer mutex poisoned");
        let guard = self.state.lock().expect("task bus mutex poisoned");
        let mut next_data = guard.data.clone();
        let index = next_data
            .tasks
            .iter()
            .rposition(|task| task.task_id == task_id)
            .ok_or_else(|| TaskBusError::NotFound(task_id.to_owned()))?;
        let current = next_data.tasks[index].status;
        if current == TaskStatus::Completed {
            return Ok(next_data.tasks[index].clone());
        }
        if current.is_terminal() {
            return Err(TaskBusError::Conflict(format!(
                "task {task_id} is already finalized with status {current:?}"
            )));
        }
        let timestamp = now();
        let next_seq = guard.seq.saturating_add(1);
        let task = &mut next_data.tasks[index];
        task.acceptance_pending = None;
        task.acceptance_attempts = task.acceptance_attempts.saturating_add(1);
        task.acceptance_history.push(AcceptanceAttempt {
            attempt: task.acceptance_attempts,
            timestamp: timestamp.clone(),
            passed: true,
            total_duration_ms,
            results,
        });
        task.status = TaskStatus::Completed;
        task.updated_at = timestamp.clone();
        task.completed_at = Some(timestamp.clone());
        task.seq = next_seq;
        task.report = Some(TaskReport {
            status: ReportStatus::Completed,
            summary: self.report_summary(&summary),
            changed_files,
            verification,
            blockers,
            questions,
            risk_points,
            acceptance_passed: Some(true),
            symbol_summary,
            reported_at: timestamp,
            formal_receipt: Some(true),
        });
        let record = task.clone();
        drop(guard);
        self.publish(next_data, next_seq, |_| {})?;
        Ok(record)
    }

    pub fn record_acceptance_failure(
        &self,
        task_id: &str,
        input: AcceptanceRecordInput,
    ) -> Result<(TaskRecord, bool, u32), TaskBusError> {
        let AcceptanceRecordInput {
            total_duration_ms,
            results,
            summary,
            changed_files,
            verification,
            mut blockers,
            questions,
            risk_points,
            symbol_summary,
        } = input;
        let _writer = self.writer.lock().expect("task writer mutex poisoned");
        let guard = self.state.lock().expect("task bus mutex poisoned");
        let mut next_data = guard.data.clone();
        let index = next_data
            .tasks
            .iter()
            .rposition(|task| task.task_id == task_id)
            .ok_or_else(|| TaskBusError::NotFound(task_id.to_owned()))?;
        let current = next_data.tasks[index].status;
        if current.is_terminal() {
            return Err(TaskBusError::Conflict(format!(
                "task {task_id} is already finalized with status {current:?}"
            )));
        }
        let timestamp = now();
        let next_seq = guard.seq.saturating_add(1);
        let task = &mut next_data.tasks[index];
        task.acceptance_pending = None;
        task.acceptance_attempts = task.acceptance_attempts.saturating_add(1);
        let attempt_num = task.acceptance_attempts;
        let exhausted = attempt_num >= task.max_acceptance_retries;
        let failed_summary: Vec<String> = results
            .iter()
            .filter(|r| !r.passed)
            .map(|r| {
                if r.timed_out {
                    format!("{} (timed out after {}ms)", r.command, r.duration_ms)
                } else {
                    format!("{} (exit={:?})", r.command, r.exit_code)
                }
            })
            .collect();
        task.acceptance_history.push(AcceptanceAttempt {
            attempt: attempt_num,
            timestamp: timestamp.clone(),
            passed: false,
            total_duration_ms,
            results,
        });
        task.updated_at = timestamp.clone();
        task.seq = next_seq;
        if exhausted {
            task.status = TaskStatus::Failed;
            task.completed_at = Some(timestamp.clone());
            blockers.push(format!(
                "Acceptance gate failed {attempt_num}/{} times: {}",
                task.max_acceptance_retries,
                failed_summary.join("; ")
            ));
            task.report = Some(TaskReport {
                status: ReportStatus::Failed,
                summary: self.report_summary(&summary),
                changed_files,
                verification,
                blockers,
                questions,
                risk_points,
                acceptance_passed: Some(false),
                symbol_summary,
                reported_at: timestamp,
                formal_receipt: Some(true),
            });
        } else if task.status != TaskStatus::Running {
            task.status = TaskStatus::Running;
        }
        let record = task.clone();
        drop(guard);
        self.publish(next_data, next_seq, |_| {})?;
        Ok((record, exhausted, attempt_num))
    }

    pub fn cancel_task(&self, task_id: &str) -> Result<TaskRecord, TaskBusError> {
        self.cancel_with_transition(task_id)
            .map(|(record, _)| record)
    }

    pub fn cancel_with_transition(
        &self,
        task_id: &str,
    ) -> Result<(TaskRecord, bool), TaskBusError> {
        let _writer = self.writer.lock().expect("task writer mutex poisoned");
        let guard = self.state.lock().expect("task bus mutex poisoned");
        let mut next_data = guard.data.clone();
        let Some(index) = next_data
            .tasks
            .iter()
            .rposition(|task| task.task_id == task_id)
        else {
            drop(guard);
            return self.archived(task_id).map(|record| (record, false));
        };
        if next_data.tasks[index].status.is_terminal() {
            return Ok((next_data.tasks[index].clone(), false));
        }
        let timestamp = now();
        let next_seq = guard.seq.saturating_add(1);
        let task = &mut next_data.tasks[index];
        task.status = TaskStatus::Cancelled;
        task.acceptance_pending = None;
        task.updated_at = timestamp.clone();
        task.completed_at = Some(timestamp);
        task.seq = next_seq;
        let record = task.clone();
        drop(guard);
        self.publish(next_data, next_seq, |_| {})?;
        Ok((record, true))
    }

    pub fn finalize_task(
        &self,
        task_id: &str,
        req: FinalizeTaskRequest,
    ) -> Result<TaskRecord, TaskBusError> {
        self.finalize_with_transition(task_id, req)
            .map(|(record, _)| record)
    }

    pub fn finalize_with_transition(
        &self,
        task_id: &str,
        req: FinalizeTaskRequest,
    ) -> Result<(TaskRecord, bool), TaskBusError> {
        if !req.status.is_terminal() {
            return Err(TaskBusError::InvalidInput(format!(
                "finalize status must be terminal, got {:?}",
                req.status
            )));
        }
        let _writer = self.writer.lock().expect("task writer mutex poisoned");
        let guard = self.state.lock().expect("task bus mutex poisoned");
        let mut next_data = guard.data.clone();
        let Some(index) = next_data
            .tasks
            .iter()
            .rposition(|task| task.task_id == task_id)
        else {
            drop(guard);
            return self.archived(task_id).map(|record| (record, false));
        };
        let current = next_data.tasks[index].status;
        if current.is_terminal() {
            return Ok((next_data.tasks[index].clone(), false));
        }
        let timestamp = now();
        let next_seq = guard.seq.saturating_add(1);
        let task = &mut next_data.tasks[index];
        let unclaimed_completion = task.managed
            && task.claimed_at.is_none()
            && matches!(
                req.status,
                TaskStatus::Completed | TaskStatus::CompletedUnreported
            );
        task.status = if unclaimed_completion {
            TaskStatus::Failed
        } else {
            req.status
        };
        task.acceptance_pending = None;
        task.updated_at = timestamp.clone();
        task.completed_at = Some(timestamp.clone());
        task.seq = next_seq;
        if req.actual_model.is_some() {
            task.actual_model = req.actual_model;
        }
        if req.error_code.is_some() {
            task.error_code = req.error_code;
        }
        if unclaimed_completion {
            task.error_code = Some("task_not_claimed".into());
        }
        if req.duration_ms.is_some() {
            task.duration_ms = req.duration_ms;
        }
        if req.approval_tool.is_some() {
            task.approval_tool = req.approval_tool;
        }
        if req.summary.is_some()
            || !req.changed_files.is_empty()
            || req.verification.is_some()
            || !req.blockers.is_empty()
            || !req.questions.is_empty()
            || !req.risk_points.is_empty()
        {
            let report_status = match task.status {
                TaskStatus::Completed | TaskStatus::CompletedUnreported => ReportStatus::Completed,
                TaskStatus::NeedsInput => ReportStatus::NeedsInput,
                _ => ReportStatus::Failed,
            };
            task.report = Some(TaskReport {
                status: report_status,
                summary: self.report_summary(req.summary.as_deref().unwrap_or("")),
                changed_files: req.changed_files,
                verification: req.verification,
                blockers: req.blockers,
                questions: req.questions,
                risk_points: req.risk_points,
                acceptance_passed: None,
                symbol_summary: None,
                reported_at: timestamp,
                formal_receipt: Some(false),
            });
        }
        if crate::budgets::encode_json(&task.report, crate::budgets::TASK_INPUT_BYTES).is_err() {
            return Err(TaskBusError::InvalidInput(
                "final report exceeds 1 MiB after encoding; shorten the report".into(),
            ));
        }
        let record = task.clone();
        drop(guard);
        self.publish(next_data, next_seq, |_| {})?;
        Ok((record, true))
    }

    /// Backfill execution telemetry onto an active or already-terminal task record
    /// without altering its terminal status or existing non-empty fields.
    pub fn record_telemetry(
        &self,
        task_id: &str,
        actual_model: Option<String>,
        error_code: Option<String>,
        duration_ms: Option<u64>,
        approval_tool: Option<String>,
    ) -> Result<Option<TaskRecord>, TaskBusError> {
        let _writer = self.writer.lock().expect("task writer mutex poisoned");
        let guard = self.state.lock().expect("task bus mutex poisoned");
        let mut next_data = guard.data.clone();
        let Some(index) = next_data
            .tasks
            .iter()
            .rposition(|task| task.task_id == task_id)
        else {
            return Ok(None);
        };
        let task = &mut next_data.tasks[index];
        let mut changed = false;
        if task.actual_model.is_none() && actual_model.is_some() {
            task.actual_model = actual_model;
            changed = true;
        }
        if task.error_code.is_none() && error_code.is_some() {
            task.error_code = error_code;
            changed = true;
        }
        if task.duration_ms.is_none() && duration_ms.is_some() {
            task.duration_ms = duration_ms;
            changed = true;
        }
        if task.approval_tool.is_none() && approval_tool.is_some() {
            task.approval_tool = approval_tool;
            changed = true;
        }
        if !changed {
            return Ok(Some(task.clone()));
        }
        let next_seq = guard.seq.saturating_add(1);
        task.seq = next_seq;
        let record = task.clone();
        drop(guard);
        self.publish(next_data, next_seq, |_| {})?;
        Ok(Some(record))
    }

    pub fn get_task(&self, task_id: &str) -> Result<TaskSnapshot, TaskBusError> {
        let guard = self.state.lock().expect("task bus mutex poisoned");
        let seq = guard.seq;
        if let Some(task) = guard.data.tasks.iter().rev().find(|t| t.task_id == task_id) {
            return Ok(TaskSnapshot {
                task: task.clone(),
                mcp_heartbeat: guard.heartbeats.get(task_id).cloned().unwrap_or_default(),
                seq,
            });
        }
        drop(guard);
        Ok(TaskSnapshot {
            task: self.archived(task_id)?,
            mcp_heartbeat: McpHeartbeat::default(),
            seq,
        })
    }

    pub fn recent_task_summaries(&self) -> Vec<serde_json::Value> {
        let guard = self.state.lock().expect("task bus mutex poisoned");
        guard
            .data
            .tasks
            .iter()
            .rev()
            .map(|task| {
                let heartbeat = guard.heartbeats.get(&task.task_id);
                serde_json::json!({
                    "task_id": task.task_id,
                    "status": task.status,
                    "activity": task_activity(task, heartbeat),
                    "dispatch_phase": task.dispatch_phase,
                    "created_at": task.created_at,
                })
            })
            .collect()
    }

    pub fn latest_task(&self) -> Option<TaskSnapshot> {
        let guard = self.state.lock().expect("task bus mutex poisoned");
        let task = guard.data.tasks.last().cloned()?;
        let mcp_heartbeat = guard
            .heartbeats
            .get(&task.task_id)
            .cloned()
            .unwrap_or_default();
        Some(TaskSnapshot {
            task,
            mcp_heartbeat,
            seq: guard.seq,
        })
    }

    pub fn public_snapshot(&self, mut snapshot: TaskSnapshot) -> TaskSnapshot {
        Self::redact_task(&self.redactor(), &mut snapshot.task);
        snapshot
    }

    fn redact_task(redactor: &Redactor, task: &mut TaskRecord) {
        task.prompt = redactor.redact(TextKind::Source, &task.prompt);
        for instruction in &mut task.instructions {
            instruction.text = redactor.redact(TextKind::Source, &instruction.text);
        }
        redactor.redact_list(TextKind::Source, &mut task.constraints);
        redactor.redact_list(TextKind::Source, &mut task.acceptance_criteria);
        redactor.redact_list(TextKind::Output, &mut task.acceptance_commands);
        redactor.redact_list(TextKind::Source, &mut task.context_files);
        if let Some(feedback) = &mut task.review_feedback {
            *feedback = redactor.redact(TextKind::Source, feedback);
        }
        if let Some(report) = &mut task.report {
            report.summary = redactor.redact(TextKind::Source, &report.summary);
            redactor.redact_list(TextKind::Source, &mut report.changed_files);
            redactor.redact_list(TextKind::Source, &mut report.blockers);
            redactor.redact_list(TextKind::Source, &mut report.questions);
            redactor.redact_list(TextKind::Source, &mut report.risk_points);
            if let Some(value) = &mut report.verification {
                *value = redactor.redact(TextKind::Output, value);
            }
            if let Some(value) = &mut report.symbol_summary {
                *value = redactor.redact(TextKind::Source, value);
            }
        }
        for attempt in &mut task.acceptance_history {
            for result in &mut attempt.results {
                let kind = crate::redact::text_kind_for_command(&result.command);
                result.command = redactor.redact(kind, &result.command);
                result.output_tail = redactor.redact(kind, &result.output_tail);
            }
        }
    }

    pub async fn wait_for_change(
        &self,
        task_id: &str,
        after_seq: u64,
        timeout: Duration,
    ) -> Result<TaskSnapshot, TaskBusError> {
        let mut rx = self.notify_tx.subscribe();
        let deadline = tokio::time::Instant::now() + timeout;
        loop {
            let snapshot = self.get_task(task_id)?;
            if snapshot.task.status.is_terminal() || snapshot.seq != after_seq {
                return Ok(snapshot);
            }
            let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
            if remaining.is_zero() {
                return Ok(snapshot);
            }
            match tokio::time::timeout(remaining, rx.changed()).await {
                Ok(Ok(())) => continue,
                Ok(Err(_)) | Err(_) => return self.get_task(task_id),
            }
        }
    }

    pub fn on_tool_start(&self, tool_name: &str) -> Option<String> {
        self.start_tool(tool_name, None)
    }

    pub(crate) fn start_tool(&self, tool_name: &str, requested: Option<&str>) -> Option<String> {
        let _writer = self.writer.lock().expect("task writer mutex poisoned");
        let mut guard = self.state.lock().expect("task bus mutex poisoned");
        guard.total_in_flight += 1;
        let index = match requested {
            Some(id) => {
                let idx = guard.data.tasks.iter().rposition(|t| t.task_id == id)?;
                if guard.data.tasks[idx].status.is_terminal() {
                    return None;
                }
                idx
            }
            None => {
                if active_tasks_require_explicit_id(&guard.data) {
                    return None;
                }
                guard
                    .data
                    .tasks
                    .iter()
                    .rposition(|t| !t.status.is_terminal())?
            }
        };
        let task = &guard.data.tasks[index];
        let task_id = task.task_id.clone();
        let promote = task.status == TaskStatus::Claimed
            && !matches!(tool_name, "get_pending_task" | "report_task_done");
        let timestamp = now();
        let heartbeat = guard.heartbeats.entry(task_id.clone()).or_default();
        heartbeat.in_flight_calls += 1;
        heartbeat.last_tool_name = Some(tool_name.to_owned());
        heartbeat.last_activity_at = Some(timestamp.clone());
        heartbeat.total_calls_for_task = heartbeat.total_calls_for_task.saturating_add(1);
        if promote {
            let next_seq = guard.seq.saturating_add(1);
            let mut next = guard.data.clone();
            drop(guard);
            if let Some(active) = next.tasks.iter_mut().rev().find(|t| t.task_id == task_id) {
                active.status = TaskStatus::Running;
                active.updated_at = timestamp;
                active.seq = next_seq;
            }
            if let Err(error) = self.publish(next, next_seq, |_| {}) {
                eprintln!("could not persist running state: {error}");
            }
        }
        Some(task_id)
    }

    pub fn on_tool_finish(&self, tool_name: &str, ok: bool, duration_ms: u64) {
        self.finish_tool(self.active_task_id().as_deref(), tool_name, ok, duration_ms);
    }

    pub(crate) fn finish_tool(
        &self,
        task_id: Option<&str>,
        tool_name: &str,
        ok: bool,
        duration_ms: u64,
    ) {
        self.finish_tool_io(task_id, tool_name, ok, duration_ms, 0, 0);
    }

    pub(crate) fn finish_tool_io(
        &self,
        task_id: Option<&str>,
        tool_name: &str,
        ok: bool,
        duration_ms: u64,
        request_bytes: u64,
        response_bytes: u64,
    ) {
        let mut guard = self.state.lock().expect("task bus mutex poisoned");
        guard.total_in_flight = guard.total_in_flight.saturating_sub(1);
        let Some(id) = task_id else {
            return;
        };
        let Some(heartbeat) = guard.heartbeats.get_mut(id) else {
            return;
        };
        let timestamp = now();
        heartbeat.in_flight_calls = heartbeat.in_flight_calls.saturating_sub(1);
        heartbeat.completed_calls = heartbeat.completed_calls.saturating_add(1);
        heartbeat.total_tool_duration_ms =
            heartbeat.total_tool_duration_ms.saturating_add(duration_ms);
        heartbeat.mcp_request_bytes = heartbeat.mcp_request_bytes.saturating_add(request_bytes);
        heartbeat.mcp_response_bytes = heartbeat.mcp_response_bytes.saturating_add(response_bytes);
        heartbeat.last_tool_name = Some(tool_name.to_owned());
        heartbeat.last_activity_at = Some(timestamp.clone());
        if ok && !matches!(tool_name, "get_pending_task" | "report_task_done") {
            heartbeat
                .first_successful_business_tool_at
                .get_or_insert_with(|| timestamp.clone());
        }
        heartbeat.recent_tools.push(ToolTrace {
            tool: tool_name.to_owned(),
            ok,
            duration_ms,
            timestamp,
        });
        let excess = heartbeat
            .recent_tools
            .len()
            .saturating_sub(MAX_RECENT_TOOLS);
        heartbeat.recent_tools.drain(..excess);
    }

    pub fn append_instruction(
        &self,
        task_id: &str,
        text: &str,
        validate: impl FnOnce(&TaskRecord) -> Result<(), TaskBusError>,
    ) -> Result<TaskInstruction, TaskBusError> {
        const MAX_INSTRUCTIONS: usize = 16;
        const MAX_BYTES: usize = 4096;
        let text = text.trim();
        if text.is_empty() || text.len() > MAX_BYTES {
            return Err(TaskBusError::InvalidInput(
                "instruction must contain 1–4096 UTF-8 bytes".into(),
            ));
        }
        let text = self.redactor().redact(TextKind::Source, text);
        let _writer = self.writer.lock().expect("task writer mutex poisoned");
        let state = self.state.lock().expect("task bus mutex poisoned");
        let mut data = state.data.clone();
        let seq = state.seq.saturating_add(1);
        drop(state);
        let task = data
            .tasks
            .iter_mut()
            .find(|task| task.task_id == task_id)
            .ok_or_else(|| TaskBusError::NotFound(task_id.into()))?;
        if task.status.is_terminal() {
            return Err(TaskBusError::Conflict("task already ended".into()));
        }
        if task.acceptance_pending.is_some() {
            return Err(TaskBusError::Conflict(
                "acceptance is already running".into(),
            ));
        }
        if task.instructions.len() >= MAX_INSTRUCTIONS {
            return Err(TaskBusError::InvalidInput(
                "task already has 16 appended instructions".into(),
            ));
        }
        let instruction = TaskInstruction {
            index: task.instructions.len() + 1,
            text,
            queued_at: now(),
            delivered_at: None,
        };
        task.instructions.push(instruction.clone());
        validate(task)?;
        task.updated_at = instruction.queued_at.clone();
        task.seq = seq;
        self.publish(data, seq, |_| {})?;
        Ok(instruction)
    }

    pub fn record_dispatch_phase(
        &self,
        task_id: &str,
        phase: DispatchPhase,
    ) -> Result<(), TaskBusError> {
        self.update_task_observation(task_id, |task| {
            if task.status.is_terminal()
                && matches!(phase, DispatchPhase::Preparing | DispatchPhase::Sending)
            {
                return Err(TaskBusError::Conflict("task ended before sending".into()));
            }
            if task.dispatch_phase == Some(phase)
                || (task.status.is_terminal() && phase != DispatchPhase::Sent)
            {
                return Ok(false);
            }
            let valid = matches!(
                (task.dispatch_phase, phase),
                (None, DispatchPhase::Preparing)
                    | (
                        Some(DispatchPhase::Preparing),
                        DispatchPhase::Sending | DispatchPhase::NotSent
                    )
                    | (
                        Some(DispatchPhase::Sending),
                        DispatchPhase::NotSent
                            | DispatchPhase::SendStateUnknown
                            | DispatchPhase::Sent
                    )
                    | (Some(DispatchPhase::SendStateUnknown), DispatchPhase::Sent)
            );
            if !valid {
                return Err(TaskBusError::InvalidInput(
                    "invalid dispatch phase transition".into(),
                ));
            }
            task.dispatch_phase = Some(phase);
            Ok(true)
        })
    }

    /// Retain a task whose original prompt might already be in Gemini.
    /// The browser worker is gone, but MCP calls for the original ID still work.
    pub fn record_worker_interruption(&self, task_id: &str) -> Result<(), TaskBusError> {
        self.update_task_observation(task_id, |task| {
            if task.status.is_terminal() || task.worker_interrupted {
                return Ok(false);
            }
            task.worker_interrupted = true;
            task.browser_observation = None;
            if task.dispatch_phase == Some(DispatchPhase::Sending) {
                task.dispatch_phase = Some(DispatchPhase::SendStateUnknown);
            }
            Ok(true)
        })
    }

    pub fn bind_browser_recovery(
        &self,
        task_id: &str,
        binding: BrowserRecovery,
    ) -> Result<(), TaskBusError> {
        self.update_task_observation(task_id, |task| {
            if !task.managed
                || task.status.is_terminal()
                || task.dispatch_phase != Some(DispatchPhase::Preparing)
            {
                return Err(TaskBusError::Conflict(
                    "browser recovery must be bound before Send".into(),
                ));
            }
            if let Some(url) = binding.chat_url.as_ref() {
                if !crate::delegate::is_specific_gemini_chat_url(url) {
                    return Err(TaskBusError::Conflict(
                        "invalid browser recovery conversation".into(),
                    ));
                }
                task.recovered_chat_url = Some(url.clone());
            }
            task.browser_recovery = Some(binding);
            Ok(true)
        })
    }

    pub fn confirm_browser_chat(
        &self,
        task_id: &str,
        target_id: &str,
        url: &str,
    ) -> Result<(), TaskBusError> {
        self.update_task_observation(task_id, |task| {
            let matches_binding = task
                .browser_recovery
                .as_ref()
                .and_then(|binding| binding.target_id.as_deref())
                == Some(target_id);
            if !matches_binding
                || task.status.is_terminal()
                || !matches!(
                    task.dispatch_phase,
                    Some(
                        DispatchPhase::Sent
                            | DispatchPhase::Sending
                            | DispatchPhase::SendStateUnknown
                    )
                )
                || !crate::delegate::is_specific_gemini_chat_url(url)
                || task
                    .recovered_chat_url
                    .as_ref()
                    .is_some_and(|previous| !crate::delegate::gemini_tab_urls_match(previous, url))
            {
                return Err(TaskBusError::Conflict(
                    "browser conversation does not match the active binding".into(),
                ));
            }
            if task.recovered_chat_url.as_deref() == Some(url) {
                return Ok(false);
            }
            task.recovered_chat_url = Some(url.to_owned());
            Ok(true)
        })
    }

    pub(crate) fn record_recovered_chat(
        &self,
        task_id: &str,
        url: &str,
    ) -> Result<(), TaskBusError> {
        self.update_task_observation(task_id, |task| {
            if task.recovered_chat_url.as_deref() == Some(url) {
                return Ok(false);
            }
            task.recovered_chat_url = Some(url.to_owned());
            Ok(true)
        })
    }

    pub fn record_browser_observation(
        &self,
        task_id: &str,
        mut observation: BrowserObservation,
    ) -> Result<(), TaskBusError> {
        observation.model = observation.model.map(|model| {
            truncate_utf8(&self.redactor().redact(TextKind::Source, &model), 128, "…")
        });
        if let Some(approval) = &mut observation.approval {
            approval.card.visible_scope = approval.card.visible_scope.as_deref().map(|scope| {
                truncate_utf8(&self.redactor().redact(TextKind::Source, scope), 240, "…")
            });
        }
        self.update_task_observation(task_id, |task| {
            if task.status.is_terminal() || task.browser_observation.as_ref() == Some(&observation)
            {
                return Ok(false);
            }
            task.browser_observation = Some(observation);
            Ok(true)
        })
    }

    pub(crate) fn clear_interrupted_browser_observation(
        &self,
        task_id: &str,
    ) -> Result<(), TaskBusError> {
        self.update_task_observation(task_id, |task| {
            Ok(task.worker_interrupted
                && !task.status.is_terminal()
                && task.browser_observation.take().is_some())
        })
    }

    pub fn reserve_approval(
        &self,
        task_id: &str,
        pending: &PendingApproval,
        action: ApprovalAction,
    ) -> Result<bool, TaskBusError> {
        let mut reserved = false;
        self.update_task_observation(task_id, |task| {
            if task
                .approval_decisions
                .iter()
                .any(|decision| decision.card_id == pending.card.card_id)
            {
                return Ok(false);
            }
            if task.status.is_terminal()
                || task.claimed_at.is_none()
                || task.worker_interrupted
                || task.acceptance_pending.is_some()
                || task.dispatch_phase != Some(DispatchPhase::Sent)
                || task.approval_decisions.len() >= 32
                || task
                    .browser_observation
                    .as_ref()
                    .and_then(|browser| browser.approval.as_ref())
                    != Some(pending)
            {
                return Err(TaskBusError::Conflict(
                    "approval no longer belongs to an active task".into(),
                ));
            }
            task.approval_decisions.push(ApprovalDecision {
                card_id: pending.card.card_id.clone(),
                action,
                outcome: "reserved".into(),
            });
            reserved = true;
            Ok(true)
        })?;
        Ok(reserved)
    }

    pub fn record_approval_outcome(
        &self,
        task_id: &str,
        card_id: &str,
        outcome: &str,
    ) -> Result<(), TaskBusError> {
        self.update_task_observation(task_id, |task| {
            let Some(decision) = task
                .approval_decisions
                .iter_mut()
                .find(|decision| decision.card_id == card_id && decision.outcome == "reserved")
            else {
                return Ok(false);
            };
            decision.outcome = outcome.to_owned();
            Ok(true)
        })
    }

    fn update_task_observation(
        &self,
        task_id: &str,
        update: impl FnOnce(&mut TaskRecord) -> Result<bool, TaskBusError>,
    ) -> Result<(), TaskBusError> {
        let _writer = self.writer.lock().expect("task writer mutex poisoned");
        let state = self.state.lock().expect("task bus mutex poisoned");
        let mut data = state.data.clone();
        let seq = state.seq.saturating_add(1);
        drop(state);
        let task = data
            .tasks
            .iter_mut()
            .find(|task| task.task_id == task_id)
            .ok_or_else(|| TaskBusError::NotFound(task_id.into()))?;
        if update(task)? {
            // Observations wake status readers without invalidating prepared MCP claims.
            task.updated_at = now();
            self.publish(data, seq, |_| {})?;
        }
        Ok(())
    }

    pub fn active_task_id(&self) -> Option<String> {
        let guard = self.state.lock().expect("task bus mutex poisoned");
        guard
            .data
            .tasks
            .iter()
            .rev()
            .find(|task| !task.status.is_terminal())
            .map(|task| task.task_id.clone())
    }

    pub fn active_task_ids(&self) -> Vec<String> {
        let guard = self.state.lock().expect("task bus mutex poisoned");
        guard
            .data
            .tasks
            .iter()
            .filter(|task| !task.status.is_terminal())
            .map(|task| task.task_id.clone())
            .collect()
    }

    pub fn active_task_activity(&self) -> BTreeMap<String, &'static str> {
        let guard = self.state.lock().expect("task bus mutex poisoned");
        guard
            .data
            .tasks
            .iter()
            .filter(|task| !task.status.is_terminal())
            .map(|task| {
                let heartbeat = guard.heartbeats.get(&task.task_id);
                (task.task_id.clone(), task_activity(task, heartbeat))
            })
            .collect()
    }

    pub fn active_task_count(&self) -> usize {
        let guard = self.state.lock().expect("task bus mutex poisoned");
        guard
            .data
            .tasks
            .iter()
            .filter(|task| !task.status.is_terminal())
            .count()
    }

    pub fn requires_explicit_task_id(&self) -> bool {
        let guard = self.state.lock().expect("task bus mutex poisoned");
        active_tasks_require_explicit_id(&guard.data)
    }

    pub fn in_flight_calls(&self) -> usize {
        self.state
            .lock()
            .expect("task bus mutex poisoned")
            .total_in_flight
    }

    pub fn in_flight_calls_for_task(&self, task_id: &str) -> usize {
        let guard = self.state.lock().expect("task bus mutex poisoned");
        guard
            .heartbeats
            .get(task_id)
            .map_or(0, |hb| hb.in_flight_calls)
    }
}

#[must_use]
pub struct AcceptanceGuard<'a> {
    bus: &'a TaskBus,
    id: String,
}
impl Drop for AcceptanceGuard<'_> {
    fn drop(&mut self) {
        let mut guard = self.bus.state.lock().expect("task bus mutex poisoned");
        if guard.data.tasks.iter().any(|t| t.task_id == self.id) {
            let heartbeat = guard.heartbeats.entry(self.id.clone()).or_default();
            heartbeat.acceptance_in_flight = 0;
            heartbeat.acceptance_started_unix = 0;
        }
    }
}
fn task_write_fence(allowed: &[String], forbidden: &[String]) -> Result<WriteFence, TaskBusError> {
    WriteFence::new(allowed.iter().cloned(), forbidden.iter().cloned())
        .map_err(|error| TaskBusError::InvalidInput(error.to_string()))
}

fn storage_path(sandbox: &SandboxPath) -> Result<PathBuf, TaskBusError> {
    for path in [
        sandbox.root().join(".mcp-trash"),
        sandbox.root().join(TASKS_PATH),
    ] {
        if fs::symlink_metadata(&path).is_ok_and(|meta| meta.file_type().is_symlink()) {
            return Err(TaskBusError::UnsafeStorage(path));
        }
    }
    Ok(sandbox.resolve_for_write(TASKS_PATH)?)
}

fn read_store(path: &Path) -> Result<Option<TaskStoreData>, TaskBusError> {
    match fs::symlink_metadata(path) {
        Ok(meta) if meta.file_type().is_file() => Ok(Some(serde_json::from_slice(
            &crate::budgets::read_file(path, crate::budgets::TASK_STORE_BYTES)?,
        )?)),
        Ok(_) => Err(TaskBusError::UnsafeStorage(path.to_path_buf())),
        Err(err) if err.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(err) => Err(err.into()),
    }
}

fn persist_store(sandbox: &SandboxPath, bytes: &[u8]) -> Result<(), TaskBusError> {
    let path = storage_path(sandbox)?;
    let parent = path.parent().expect("tasks path has a parent");
    fs::create_dir_all(parent)?;
    let path = storage_path(sandbox)?;
    let mut temporary = NamedTempFile::new_in(path.parent().expect("tasks parent"))?;
    temporary.write_all(bytes)?;
    temporary.as_file().sync_all()?;
    if storage_path(sandbox)? != path {
        return Err(TaskBusError::UnsafeStorage(path));
    }
    temporary.persist(&path).map_err(|error| error.error)?;
    Ok(())
}

fn generate_task_id() -> String {
    let mut bytes = [0u8; 3];
    rand::fill(&mut bytes);
    format!(
        "task_{}_{:02x}{:02x}{:02x}",
        Utc::now().format("%Y%m%d_%H%M%S"),
        bytes[0],
        bytes[1],
        bytes[2]
    )
}

fn generate_nonce() -> String {
    let mut bytes = [0u8; 8];
    rand::fill(&mut bytes);
    format!("{:016x}", u64::from_be_bytes(bytes))
}

fn now() -> String {
    Utc::now().to_rfc3339_opts(SecondsFormat::Millis, true)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Arc;
    use tempfile::tempdir;

    fn sample_req(prompt: &str, force: bool) -> SubmitTaskRequest {
        SubmitTaskRequest {
            prompt: prompt.into(),
            mode: None,
            constraints: vec!["no unwrap".into()],
            acceptance_criteria: vec!["cargo test passes".into()],
            acceptance_commands: vec![],
            acceptance_cwd: None,
            acceptance_timeout_sec: None,
            max_acceptance_retries: None,
            template: None,
            context_files: vec!["src/main.rs".into()],
            auto_context: false,
            allowed_write_globs: vec![],
            forbidden_paths: vec![],
            managed: None,
            lease_owner: None,
            workspace_root: None,
            review_feedback: None,
            base_head: Some("abc1234".into()),
            batch_id: None,
            batch_index: None,
            allow_concurrent: false,
            require_task_id: false,
            depth: 0,
            wait_for_global_slot: false,
            force,
        }
    }

    #[test]
    fn managed_web_completion_requires_a_claim_and_preserves_receipt_provenance() {
        let temp = tempdir().unwrap();
        let bus = TaskBus::load(temp.path()).unwrap();
        let mut request = sample_req("Inspect a fixture", true);
        request.managed = Some(Default::default());
        request.template = Some(TaskTemplate::Recon);
        let finalize = || {
            serde_json::from_value(serde_json::json!({
                "status": "completed",
                "summary": "A result from the Web page"
            }))
            .unwrap()
        };
        let unclaimed = bus.submit_task(request.clone()).unwrap();
        let rejected = bus.finalize_task(&unclaimed.task_id, finalize()).unwrap();
        assert_eq!(rejected.status, TaskStatus::Failed);
        assert_eq!(rejected.error_code.as_deref(), Some("task_not_claimed"));
        assert_eq!(rejected.report.unwrap().formal_receipt, Some(false));

        let claimed = bus.submit_task(request).unwrap();
        bus.claim_pending_task(Some(&claimed.task_id))
            .unwrap()
            .unwrap();
        let completed = bus.finalize_task(&claimed.task_id, finalize()).unwrap();
        assert_eq!(completed.status, TaskStatus::Completed);
        assert_eq!(completed.report.unwrap().formal_receipt, Some(false));
    }

    #[test]
    fn browser_receipt_does_not_invalidate_an_in_flight_worker_claim() {
        let temp = tempdir().unwrap();
        let bus = TaskBus::load(temp.path()).unwrap();
        let id = bus
            .submit_task(sample_req("receipt and claim race", false))
            .unwrap()
            .task_id;
        bus.record_dispatch_phase(&id, DispatchPhase::Preparing)
            .unwrap();
        bus.record_dispatch_phase(&id, DispatchPhase::Sending)
            .unwrap();

        bus.claim_prepared(Some(&id), |_| {
            bus.record_dispatch_phase(&id, DispatchPhase::Sent)
        })
        .unwrap()
        .unwrap();

        let task = bus.get_task(&id).unwrap().task;
        assert_eq!(task.dispatch_phase, Some(DispatchPhase::Sent));
        assert!(task.claimed_at.is_some());
    }

    #[test]
    fn appended_instruction_waits_for_worker_fetch_after_restart() {
        let temp = tempdir().unwrap();
        let bus = TaskBus::load(temp.path()).unwrap();
        let task = bus.submit_task(sample_req("initial", false)).unwrap();
        bus.claim_pending_task(Some(&task.task_id)).unwrap();
        let appended = bus
            .append_instruction(&task.task_id, "add Android screenshot", |_| Ok(()))
            .unwrap();
        assert!(appended.delivered_at.is_none());
        assert!(bus.begin_acceptance(&task.task_id, 1).is_err());
        drop(bus);

        let bus = TaskBus::load(temp.path()).unwrap();
        let pending = bus.get_task(&task.task_id).unwrap().task;
        assert!(pending.instructions[0].delivered_at.is_none());
        let fetched = bus
            .claim_pending_task(Some(&task.task_id))
            .unwrap()
            .unwrap();
        assert_eq!(fetched.instructions[0].text, "add Android screenshot");
        assert!(
            bus.get_task(&task.task_id).unwrap().task.instructions[0]
                .delivered_at
                .is_some()
        );
    }

    #[test]
    fn uncertain_dispatch_survives_restart_and_only_advances_to_confirmed() {
        let temp = tempdir().unwrap();
        let bus = TaskBus::load(temp.path()).unwrap();
        let id = bus
            .submit_task(sample_req("late receipt", false))
            .unwrap()
            .task_id;
        for phase in [
            DispatchPhase::Preparing,
            DispatchPhase::Sending,
            DispatchPhase::SendStateUnknown,
        ] {
            bus.record_dispatch_phase(&id, phase).unwrap();
        }
        let unknown = bus.get_task(&id).unwrap();
        assert_eq!(unknown.activity(), "awaiting_page_receipt");
        drop(bus);

        let bus = TaskBus::load(temp.path()).unwrap();
        assert_eq!(
            bus.get_task(&id).unwrap().task.dispatch_phase,
            unknown.task.dispatch_phase
        );
        assert!(
            bus.record_dispatch_phase(&id, DispatchPhase::Sending)
                .is_err()
        );
        bus.record_dispatch_phase(&id, DispatchPhase::Sent).unwrap();
        let sent = bus.get_task(&id).unwrap();
        assert_eq!(sent.activity(), "awaiting_claim");
        assert!(sent.seq > unknown.seq);
        assert!(sent.task.claimed_at.is_none());
    }

    #[test]
    fn restart_keeps_running_sequence_and_pending_acceptance_and_can_read_archived_tasks() {
        let temp = tempdir().unwrap();
        let bus = TaskBus::load(temp.path()).unwrap();
        let mut ids = Vec::new();
        for _ in 0..24 {
            let mut req = sample_req("archive", false);
            req.managed = Some(Default::default());
            let id = bus.submit_task(req).unwrap().task_id;
            bus.cancel_task(&id).unwrap();
            ids.push(id);
        }
        assert!(bus.archive_path(&ids[0]).unwrap().is_file());
        let mut req = sample_req("active", false);
        req.acceptance_commands.push("echo running".into());
        let id = bus.submit_task(req).unwrap().task_id;
        bus.claim_pending_task(Some(&id)).unwrap();
        bus.on_tool_start("code_search");
        let seq = bus.get_task(&id).unwrap().seq;
        assert_eq!(
            bus.get_task(&ids[23])
                .unwrap()
                .mcp_heartbeat
                .total_calls_for_task,
            0
        );
        bus.on_tool_finish("code_search", true, 1);
        drop(bus);
        let bus = TaskBus::load(temp.path()).unwrap();
        assert_eq!(
            bus.get_task(&ids[0]).unwrap().task.status,
            TaskStatus::Cancelled
        );
        assert!(!bus.cancel_with_transition(&ids[0]).unwrap().1);
        let current = bus.get_task(&id).unwrap();
        assert_eq!(current.task.status, TaskStatus::Running);
        assert_eq!(current.seq, seq);
        drop(bus.begin_acceptance(&id, 1).unwrap());
        drop(bus);
        let bus = TaskBus::load(temp.path()).unwrap();
        assert_eq!(bus.get_task(&id).unwrap().task.acceptance_pending, Some(1));
        assert!(bus.begin_acceptance(&id, 1).is_err());
    }

    #[test]
    fn oversized_persist_keeps_previous_valid_store() {
        let temp = tempdir().unwrap();
        let bus = TaskBus::load(temp.path()).unwrap();
        bus.submit_task(sample_req("first", false)).unwrap();
        let before = fs::read(temp.path().join(TASKS_PATH)).unwrap();
        let mut request = sample_req("second", true);
        request.constraints = vec!["x".repeat(crate::budgets::TASK_STORE_BYTES + 1)];
        assert!(bus.submit_task(request).is_err());
        assert_eq!(fs::read(temp.path().join(TASKS_PATH)).unwrap(), before);
        assert_eq!(
            TaskBus::load(temp.path())
                .unwrap()
                .latest_task()
                .unwrap()
                .task
                .prompt,
            "first"
        );
    }

    #[test]
    fn read_only_result_nonce_is_unique_and_survives_claim_and_reload() {
        let temp = tempdir().unwrap();
        let bus = TaskBus::load(temp.path()).unwrap();
        let mut recon = sample_req("Recon", false);
        recon.template = Some(TaskTemplate::Recon);
        let first = bus.submit_task(recon).unwrap();
        let nonce = first.nonce.as_deref().unwrap();
        assert_eq!(nonce.len(), 16);
        assert!(nonce.bytes().all(|b| b.is_ascii_hexdigit()));
        let claimed = bus
            .claim_pending_task(Some(&first.task_id))
            .unwrap()
            .unwrap();
        assert_eq!(claimed.nonce, first.nonce);
        let reloaded = TaskBus::load(temp.path()).unwrap();
        let reclaimed = reloaded
            .claim_pending_task(Some(&first.task_id))
            .unwrap()
            .unwrap();
        assert_eq!(reclaimed.nonce, first.nonce);

        let mut review = sample_req("Review", true);
        review.template = Some(TaskTemplate::Review);
        let second = reloaded.submit_task(review).unwrap().nonce.unwrap();
        assert_eq!(second.len(), 16);
        assert_ne!(second, nonce);

        let mut build = sample_req("Build", true);
        build.template = Some(TaskTemplate::Build);
        assert!(reloaded.submit_task(build).unwrap().nonce.is_none());
    }

    #[test]
    fn readonly_templates_block_mutation_until_terminal() {
        let temp = tempdir().unwrap();
        let bus = TaskBus::load(temp.path()).unwrap();
        for template in [TaskTemplate::Recon, TaskTemplate::Review] {
            let mut request = sample_req("Read-only task", false);
            request.template = Some(template);
            let task = bus.submit_task(request).unwrap();
            assert_eq!(
                bus.check_mutation(None),
                Err(
                    "read-only delegated tasks cannot mutate the workspace or run mutating commands"
                )
            );
            bus.claim_pending_task(Some(&task.task_id)).unwrap();
            assert!(bus.check_mutation(None).is_err());
            bus.finalize_task(
                &task.task_id,
                FinalizeTaskRequest {
                    status: TaskStatus::Completed,
                    summary: None,
                    changed_files: vec![],
                    verification: None,
                    blockers: vec![],
                    questions: vec![],
                    risk_points: vec![],
                    abort_inflight: false,
                    approval_card: false,
                    actual_model: None,
                    error_code: None,
                    duration_ms: None,
                    approval_tool: None,
                },
            )
            .unwrap();
            assert_eq!(bus.check_mutation(None), Ok(()));
        }
        assert_eq!(bus.check_mutation(None), Ok(()));
    }

    #[test]
    fn readonly_templates_reject_write_fence_configuration() {
        let temp = tempdir().unwrap();
        let bus = TaskBus::load(temp.path()).unwrap();
        for template in [TaskTemplate::Recon, TaskTemplate::Review] {
            let mut allowed = sample_req("Read-only task", false);
            allowed.template = Some(template);
            allowed.allowed_write_globs.push("src/**".into());
            assert!(matches!(
                bus.submit_task(allowed),
                Err(TaskBusError::InvalidInput(_))
            ));

            let mut forbidden = sample_req("Read-only task", false);
            forbidden.template = Some(template);
            forbidden.forbidden_paths.push("secrets/**".into());
            assert!(matches!(
                bus.submit_task(forbidden),
                Err(TaskBusError::InvalidInput(_))
            ));
        }
        let mut invalid_acceptance = sample_req("Read-only task", false);
        invalid_acceptance.template = Some(TaskTemplate::Recon);
        invalid_acceptance
            .acceptance_commands
            .push("cargo test".into());
        assert!(bus.submit_task(invalid_acceptance).is_err());
    }

    #[test]
    fn interrupted_tasks_distinguish_a_finished_turn_from_tool_work() {
        let temp = tempdir().unwrap();
        let bus = TaskBus::load(temp.path()).unwrap();
        let id = bus
            .submit_task(sample_req("Continue original task", false))
            .unwrap()
            .task_id;
        for phase in [
            DispatchPhase::Preparing,
            DispatchPhase::Sending,
            DispatchPhase::Sent,
        ] {
            bus.record_dispatch_phase(&id, phase).unwrap();
        }
        bus.claim_pending_task(Some(&id)).unwrap();
        bus.record_worker_interruption(&id).unwrap();
        assert_eq!(bus.get_task(&id).unwrap().activity(), "interrupted");

        let mut observation = BrowserObservation {
            response_activity: Some(crate::gemini_dom::ResponseActivity {
                sidebar_generating: Some(true),
                turn_complete: true,
                ..Default::default()
            }),
            ..Default::default()
        };
        bus.record_browser_observation(&id, observation.clone())
            .unwrap();
        assert_eq!(bus.active_task_activity()[&id], "generating");

        observation
            .response_activity
            .as_mut()
            .unwrap()
            .sidebar_generating = Some(false);
        bus.record_browser_observation(&id, observation).unwrap();
        assert_eq!(bus.active_task_activity()[&id], "idle_needs_continue");
        let mut snapshot = bus.get_task(&id).unwrap();
        snapshot.mcp_heartbeat.in_flight_calls = 1;
        assert_eq!(snapshot.activity(), "tool_running");
        snapshot.mcp_heartbeat.in_flight_calls = 0;
        snapshot.mcp_heartbeat.last_activity_at = Some(Utc::now().to_rfc3339());
        assert_eq!(snapshot.activity(), "interrupted");
        snapshot.task.status = TaskStatus::Completed;
        assert_eq!(snapshot.activity(), "terminal");

        bus.clear_interrupted_browser_observation(&id).unwrap();
        assert_eq!(bus.active_task_activity()[&id], "interrupted");
    }

    #[test]
    fn one_time_approval_survives_restart_and_cannot_reopen_terminal_task() {
        let temp = tempdir().unwrap();
        let bus = TaskBus::load(temp.path()).unwrap();
        let id = bus.submit_task(sample_req("Build", false)).unwrap().task_id;
        for phase in [
            DispatchPhase::Preparing,
            DispatchPhase::Sending,
            DispatchPhase::Sent,
        ] {
            bus.record_dispatch_phase(&id, phase).unwrap();
        }
        bus.claim_pending_task(Some(&id)).unwrap();
        let pending = PendingApproval {
            card: crate::gemini_dom::ApprovalCard {
                app: None,
                card_id: "5560643e-04ff-4040-b2bf-1552acc2bf93".into(),
                tool: "shell_exec".into(),
                visible_scope: Some("fixture".into()),
                options: vec!["allow_once".into(), "deny".into(), "always_allow".into()],
            },
            target_id: "ego://fixture/target".into(),
            url: "https://gemini.google.com/app/fixture".into(),
            completed_calls: 0,
        };
        bus.record_browser_observation(
            &id,
            BrowserObservation {
                generating: false,
                response_activity: None,
                user_in_control: false,
                model: None,
                approval_waiting: true,
                captcha_waiting: false,
                approval: Some(pending.clone()),
            },
        )
        .unwrap();
        assert_eq!(bus.get_task(&id).unwrap().activity(), "approval_waiting");
        assert!(
            bus.reserve_approval(&id, &pending, ApprovalAction::AllowOnce)
                .unwrap()
        );
        drop(bus);
        let bus = TaskBus::load(temp.path()).unwrap();
        assert!(
            !bus.reserve_approval(&id, &pending, ApprovalAction::AllowOnce)
                .unwrap()
        );
        assert!(
            !bus.reserve_approval(&id, &pending, ApprovalAction::Deny)
                .unwrap()
        );
        assert_eq!(
            bus.get_task(&id).unwrap().task.approval_decisions[0].outcome,
            "reserved"
        );
        bus.record_approval_outcome(&id, &pending.card.card_id, "allow_once_clicked")
            .unwrap();
        bus.finalize_task(
            &id,
            serde_json::from_str(r#"{"status":"timed_out"}"#).unwrap(),
        )
        .unwrap();
        let mut stale = pending;
        stale.card.card_id = "new-card".into();
        assert!(
            bus.reserve_approval(&id, &stale, ApprovalAction::AllowOnce)
                .is_err()
        );
        assert_eq!(bus.get_task(&id).unwrap().task.status, TaskStatus::TimedOut);
    }

    #[test]
    fn approval_card_cannot_overwrite_concurrent_completion() {
        let temp = tempdir().unwrap();
        let bus = TaskBus::load(temp.path()).unwrap();
        let id = bus.submit_task(sample_req("Build", false)).unwrap().task_id;
        for (request, expected) in [
            (r#"{"status":"completed"}"#, TaskStatus::Completed),
            (r#"{"status":"needs_human"}"#, TaskStatus::Completed),
            (
                r#"{"status":"needs_human","approval_card":true,"summary":"Allow/Deny card"}"#,
                TaskStatus::Completed,
            ),
            (r#"{"status":"completed"}"#, TaskStatus::Completed),
        ] {
            let finalized = bus
                .finalize_task(&id, serde_json::from_str(request).unwrap())
                .unwrap();
            assert_eq!(finalized.status, expected);
        }
        assert!(bus.active_task_id().is_none());
    }

    #[tokio::test]
    async fn submit_claim_report_wakes_waiter_immediately() {
        let temp = tempdir().unwrap();
        let bus = Arc::new(TaskBus::load(temp.path()).unwrap());
        let created = bus
            .submit_task(sample_req("Implement feature", false))
            .unwrap();
        assert_eq!(created.status, TaskStatus::Pending);
        assert_eq!(
            bus.active_task_id().as_deref(),
            Some(created.task_id.as_str())
        );

        let claimed = bus
            .claim_pending_task(Some(&created.task_id))
            .unwrap()
            .unwrap();
        assert_eq!(claimed.status, TaskStatus::Claimed);
        assert!(claimed.claimed_at.is_some());

        let waiter_bus = bus.clone();
        let task_id = created.task_id.clone();
        let seq = claimed.seq;
        let waiter = tokio::spawn(async move {
            waiter_bus
                .wait_for_change(&task_id, seq, Duration::from_secs(5))
                .await
        });

        tokio::time::sleep(Duration::from_millis(20)).await;
        let started = tokio::time::Instant::now();
        bus.report_task_done(
            &created.task_id,
            ReportSubmission {
                status: ReportStatus::Completed,
                summary: "All done".into(),
                changed_files: vec!["src/lib.rs".into()],
                verification: Some("cargo check ok".into()),
                blockers: vec![],
                questions: vec![],
                risk_points: vec![],
                acceptance_passed: None,
                symbol_summary: None,
            },
        )
        .unwrap();

        let snap = waiter.await.unwrap().unwrap();
        // The waiter must be woken by the report rather than by its 5s poll deadline. Keep the
        // bound well below that deadline but leave room for loaded CI runners.
        assert!(started.elapsed() < Duration::from_secs(2));
        assert_eq!(snap.task.status, TaskStatus::Completed);
        assert_eq!(snap.task.report.unwrap().summary, "All done");
    }

    #[test]
    fn conflict_and_force_override_work() {
        let temp = tempdir().unwrap();
        let bus = TaskBus::load(temp.path()).unwrap();
        let first = bus.submit_task(sample_req("First", false)).unwrap();
        let err = bus.submit_task(sample_req("Second", false)).unwrap_err();
        assert!(matches!(err, TaskBusError::Conflict(id) if id == first.task_id));

        let second = bus.submit_task(sample_req("Second", true)).unwrap();
        assert_ne!(second.task_id, first.task_id);
        let old = bus.get_task(&first.task_id).unwrap();
        assert_eq!(old.task.status, TaskStatus::Cancelled);
        assert_eq!(
            bus.active_task_id().as_deref(),
            Some(second.task_id.as_str())
        );
    }

    #[test]
    fn corrupt_tasks_json_fails_closed() {
        let temp = tempdir().unwrap();
        fs::create_dir_all(temp.path().join(".mcp-trash")).unwrap();
        fs::write(temp.path().join(TASKS_PATH), "{not-valid-json").unwrap();
        assert!(TaskBus::load(temp.path()).is_err());
        assert_eq!(
            fs::read_to_string(temp.path().join(TASKS_PATH)).unwrap(),
            "{not-valid-json"
        );
    }

    #[test]
    fn heartbeat_tracks_inflight_and_promotes_claimed_to_running() {
        let temp = tempdir().unwrap();
        let bus = TaskBus::load(temp.path()).unwrap();
        let task = bus.submit_task(sample_req("Analyze", false)).unwrap();
        bus.claim_pending_task(None).unwrap();
        bus.on_tool_start("code_search");
        assert_eq!(bus.in_flight_calls(), 1);
        let snap = bus.get_task(&task.task_id).unwrap();
        assert_eq!(snap.task.status, TaskStatus::Running);
        assert_eq!(snap.mcp_heartbeat.total_calls_for_task, 1);
        bus.on_tool_finish("code_search", true, 42);
        assert_eq!(bus.in_flight_calls(), 0);
        let snap = bus.get_task(&task.task_id).unwrap();
        assert_eq!(snap.mcp_heartbeat.recent_tools.len(), 1);
        assert_eq!(snap.mcp_heartbeat.recent_tools[0].tool, "code_search");
        assert_eq!(snap.mcp_heartbeat.total_tool_duration_ms, 42);
        bus.on_tool_start("safe_patch");
        bus.on_tool_finish("safe_patch", false, 8);
        let snap = bus.get_task(&task.task_id).unwrap();
        assert_eq!(snap.mcp_heartbeat.completed_calls, 2);
        assert_eq!(snap.mcp_heartbeat.total_tool_duration_ms, 50);
    }

    #[test]
    fn heartbeat_records_first_successful_business_tool_not_lifecycle_or_failure() {
        let root = tempdir().unwrap();
        let bus = TaskBus::load(root.path()).unwrap();
        let task = bus.submit_task(sample_req("Analyze", false)).unwrap();
        bus.claim_pending_task(None).unwrap();
        for (tool, ok) in [
            ("get_pending_task", true),
            ("code_search", false),
            ("report_task_done", true),
        ] {
            bus.start_tool(tool, Some(&task.task_id));
            bus.finish_tool(Some(&task.task_id), tool, ok, 1);
        }
        let read_heartbeat = || bus.get_task(&task.task_id).unwrap().mcp_heartbeat;
        assert!(read_heartbeat().first_successful_business_tool_at.is_none());
        bus.start_tool("batch_read", Some(&task.task_id));
        bus.finish_tool(Some(&task.task_id), "batch_read", true, 1);
        let first = read_heartbeat().first_successful_business_tool_at;
        assert!(first.is_some());
        bus.start_tool("code_search", Some(&task.task_id));
        bus.finish_tool(Some(&task.task_id), "code_search", true, 1);
        let heartbeat = read_heartbeat();
        assert_eq!(heartbeat.first_successful_business_tool_at, first);
        assert_eq!(heartbeat.completed_calls, 5);
    }

    #[test]
    fn legacy_tasks_json_deserializes_with_serde_defaults() {
        let temp = tempdir().unwrap();
        fs::create_dir_all(temp.path().join(".mcp-trash")).unwrap();
        let legacy = serde_json::json!({
            "tasks": [{
                "task_id": "task_legacy_1",
                "mode": "new",
                "status": "completed",
                "prompt": "Legacy prompt",
                "constraints": [],
                "acceptance_criteria": ["old note"],
                "context_files": [],
                "review_feedback": null,
                "base_head": null,
                "created_at": "2026-01-01T00:00:00Z",
                "claimed_at": null,
                "updated_at": "2026-01-01T00:00:00Z",
                "completed_at": "2026-01-01T00:01:00Z",
                "report": {
                    "status": "completed",
                    "summary": "Done",
                    "changed_files": [],
                    "verification": null,
                    "blockers": [],
                    "questions": [],
                    "reported_at": "2026-01-01T00:01:00Z"
                },
                "seq": 1
            }]
        });
        fs::write(
            temp.path().join(TASKS_PATH),
            serde_json::to_string_pretty(&legacy).unwrap(),
        )
        .unwrap();
        let bus = TaskBus::load(temp.path()).unwrap();
        let snap = bus.get_task("task_legacy_1").unwrap();
        assert_eq!(
            snap.task.acceptance_timeout_sec,
            DEFAULT_ACCEPTANCE_TIMEOUT_SEC
        );
        assert_eq!(
            snap.task.max_acceptance_retries,
            DEFAULT_MAX_ACCEPTANCE_RETRIES
        );
        assert!(snap.task.acceptance_commands.is_empty());
        assert!(snap.task.template.is_none());
        let rep = snap.task.report.unwrap();
        assert!(rep.risk_points.is_empty());
        assert!(rep.acceptance_passed.is_none());
    }

    #[test]
    fn acceptance_cwd_validation_enforces_sandbox_and_unrestricted_mode() {
        let temp = tempdir().unwrap();
        let root = temp.path().join("root");
        let sub = root.join("sub");
        let outside = temp.path().join("outside");
        fs::create_dir_all(&sub).unwrap();
        fs::create_dir_all(&outside).unwrap();

        let sandbox_bus = TaskBus::load(&root).unwrap();
        let mut bad_rel = sample_req("bad cwd", false);
        bad_rel.acceptance_cwd = Some("../outside".into());
        assert!(matches!(
            sandbox_bus.submit_task(bad_rel),
            Err(TaskBusError::InvalidInput(_))
        ));

        let mut missing = sample_req("missing cwd", false);
        missing.acceptance_cwd = Some("nope".into());
        assert!(matches!(
            sandbox_bus.submit_task(missing),
            Err(TaskBusError::InvalidInput(_))
        ));

        let mut good = sample_req("good cwd", true);
        good.acceptance_cwd = Some("sub".into());
        assert!(sandbox_bus.submit_task(good).is_ok());

        let unrestricted_bus = TaskBus::load(&root).unwrap().with_unrestricted(true);
        let mut abs = sample_req("abs cwd", true);
        abs.acceptance_cwd = Some(outside.display().to_string());
        assert!(unrestricted_bus.submit_task(abs).is_ok());
    }

    #[test]
    fn result_delimiters_avoid_html_angle_brackets() {
        let (open, close) = result_delimiters("9ca1047b3875d62e");
        assert_eq!(open, "[[[GL_RESULT_9ca1047b3875d62e]]]");
        assert_eq!(close, "[[[END_GL_RESULT_9ca1047b3875d62e]]]");
        assert!(!open.contains('<') && !open.contains('>'));
        assert!(!close.contains('<') && !close.contains('>'));
    }

    #[test]
    fn concurrent_submission_limits_and_single_task_conflict_rules() {
        let temp = tempdir().unwrap();
        let bus = TaskBus::load(temp.path()).unwrap();

        let mut bad = sample_req("bad", true);
        bad.allow_concurrent = true;
        assert!(matches!(
            bus.submit_task(bad),
            Err(TaskBusError::InvalidInput(_))
        ));

        let mut ids = Vec::new();
        for i in 0..MAX_CONCURRENT_TASKS {
            let mut req = sample_req(&format!("task {i}"), false);
            req.allow_concurrent = true;
            ids.push(bus.submit_task(req).unwrap().task_id);
        }
        assert_eq!(bus.active_task_count(), MAX_CONCURRENT_TASKS);
        assert_eq!(bus.active_task_ids(), ids);

        let mut overflow = sample_req("overflow", false);
        overflow.allow_concurrent = true;
        assert!(matches!(
            bus.submit_task(overflow),
            Err(TaskBusError::Conflict(_))
        ));

        // Default single-task submission still conflicts while active tasks exist.
        assert!(matches!(
            bus.submit_task(sample_req("single", false)),
            Err(TaskBusError::Conflict(_))
        ));

        // Force single-task submission cancels all active tasks.
        let forced = bus.submit_task(sample_req("forced", true)).unwrap();
        assert_eq!(bus.active_task_ids(), vec![forced.task_id]);
        for id in ids {
            assert_eq!(
                bus.get_task(&id).unwrap().task.status,
                TaskStatus::Cancelled
            );
        }
    }

    #[test]
    fn concurrent_tasks_are_isolated_across_lifecycle_and_fail_closed_without_task_id() {
        let temp = tempdir().unwrap();
        let bus = TaskBus::load(temp.path()).unwrap();
        let sandbox = SandboxPath::new(temp.path()).unwrap();

        let mut req_a = sample_req("Task A", false);
        req_a.allow_concurrent = true;
        req_a.allowed_write_globs = vec!["src/a.rs".into()];
        req_a.acceptance_commands = vec!["echo a".into()];
        let task_a = bus
            .submit_task_at(
                req_a,
                &sandbox,
                Some("t_aaaa".into()),
                Some("gemlatch/t_aaaa".into()),
            )
            .unwrap();

        let mut req_b = sample_req("Task B", false);
        req_b.allow_concurrent = true;
        req_b.template = Some(TaskTemplate::Recon);
        let task_b = bus
            .submit_task_at(req_b, &sandbox, Some("t_bbbb".into()), None)
            .unwrap();

        assert!(bus.requires_explicit_task_id());
        // Omitting task_id fails closed while multiple tasks are active.
        assert!(matches!(
            bus.claim_pending_task(None),
            Err(TaskBusError::InvalidInput(_))
        ));
        assert!(matches!(
            bus.active_write_fence(),
            Err(TaskBusError::InvalidInput(_))
        ));
        assert_eq!(
            bus.check_mutation(None),
            Err("task_id is required while concurrent tasks are active")
        );
        assert_eq!(bus.start_tool("code_search", None), None);
        bus.finish_tool(None, "code_search", true, 1);
        assert_eq!(bus.in_flight_calls(), 0);

        // Explicit task_id operations remain strictly isolated.
        assert_eq!(
            bus.claim_pending_task(Some(&task_a.task_id))
                .unwrap()
                .unwrap()
                .status,
            TaskStatus::Claimed
        );
        assert_eq!(
            bus.claim_pending_task(Some(&task_b.task_id))
                .unwrap()
                .unwrap()
                .status,
            TaskStatus::Claimed
        );

        assert!(bus.write_fence_for_task(&task_a.task_id).is_ok());
        assert!(matches!(
            bus.write_fence_for_task("t_missing"),
            Err(TaskBusError::NotFound(_))
        ));

        assert_eq!(
            bus.check_mutation_for_task(Some(&task_a.task_id), Some("gemlatch/t_aaaa")),
            Ok(())
        );
        assert!(
            bus.check_mutation_for_task(Some(&task_a.task_id), Some("gemlatch/other"))
                .is_err()
        );
        assert!(
            bus.check_mutation_for_task(Some(&task_b.task_id), None)
                .is_err()
        );

        // Tool start/finish and acceptance guard are isolated per task_id.
        assert_eq!(
            bus.start_tool("safe_patch", Some(&task_a.task_id)),
            Some(task_a.task_id.clone())
        );
        assert_eq!(bus.in_flight_calls_for_task(&task_a.task_id), 1);
        assert_eq!(bus.in_flight_calls_for_task(&task_b.task_id), 0);
        assert_eq!(
            bus.get_task(&task_a.task_id).unwrap().task.status,
            TaskStatus::Running
        );
        assert_eq!(
            bus.get_task(&task_b.task_id).unwrap().task.status,
            TaskStatus::Claimed
        );

        let guard_a = bus.begin_acceptance(&task_a.task_id, 1).unwrap();
        assert_eq!(
            bus.get_task(&task_a.task_id)
                .unwrap()
                .mcp_heartbeat
                .acceptance_in_flight,
            1
        );
        assert_eq!(
            bus.get_task(&task_b.task_id)
                .unwrap()
                .mcp_heartbeat
                .acceptance_in_flight,
            0
        );
        drop(guard_a);
        assert_eq!(
            bus.get_task(&task_a.task_id)
                .unwrap()
                .mcp_heartbeat
                .acceptance_in_flight,
            0
        );

        bus.finish_tool(Some(&task_a.task_id), "safe_patch", true, 12);
        assert_eq!(bus.in_flight_calls_for_task(&task_a.task_id), 0);
        assert_eq!(
            bus.get_task(&task_a.task_id)
                .unwrap()
                .mcp_heartbeat
                .completed_calls,
            1
        );
        assert_eq!(
            bus.get_task(&task_b.task_id)
                .unwrap()
                .mcp_heartbeat
                .completed_calls,
            0
        );

        // Non-last task finalization works even when another task is last.
        let (done_a, changed_a) = bus
            .finalize_with_transition(
                &task_a.task_id,
                serde_json::from_str(r#"{"status":"completed"}"#).unwrap(),
            )
            .unwrap();
        assert!(changed_a);
        assert_eq!(done_a.status, TaskStatus::Completed);
        let (override_a, changed_override) = bus
            .finalize_with_transition(
                &task_a.task_id,
                serde_json::from_str(r#"{"status":"needs_human","approval_card":true}"#).unwrap(),
            )
            .unwrap();
        assert!(!changed_override);
        assert_eq!(override_a.status, TaskStatus::Completed);

        // Cancel remaining task B.
        let (cancelled_b, changed_b) = bus.cancel_with_transition(&task_b.task_id).unwrap();
        assert!(changed_b);
        assert_eq!(cancelled_b.status, TaskStatus::Cancelled);
        assert_eq!(bus.active_task_count(), 0);
    }

    #[test]
    fn require_task_id_flag_enforces_explicit_id_even_for_single_task() {
        let temp = tempdir().unwrap();
        let bus = TaskBus::load(temp.path()).unwrap();
        let mut req = sample_req("Explicit ID only", false);
        req.require_task_id = true;
        let task = bus.submit_task(req).unwrap();

        assert!(bus.requires_explicit_task_id());
        assert!(matches!(
            bus.claim_pending_task(None),
            Err(TaskBusError::InvalidInput(_))
        ));
        assert!(matches!(
            bus.active_write_fence(),
            Err(TaskBusError::InvalidInput(_))
        ));
        assert_eq!(
            bus.check_mutation(None),
            Err("task_id is required while concurrent tasks are active")
        );
        assert_eq!(bus.start_tool("code_search", None), None);
        bus.finish_tool(None, "code_search", true, 1);

        assert!(
            bus.claim_pending_task(Some(&task.task_id))
                .unwrap()
                .is_some()
        );
        assert_eq!(
            bus.start_tool("code_search", Some(&task.task_id)),
            Some(task.task_id.clone())
        );
        bus.finish_tool(Some(&task.task_id), "code_search", true, 5);
        assert_eq!(bus.in_flight_calls(), 0);
    }

    #[test]
    fn check_web_lead_main_mutation_allows_idle_and_isolated_only() {
        let temp = tempdir().unwrap();
        let sandbox = SandboxPath::new(temp.path()).unwrap();
        let bus = TaskBus::load(temp.path()).unwrap();

        assert_eq!(bus.check_web_lead_main_mutation(), Ok(()));
        assert_eq!(bus.check_mutation_for_lead_main(), Ok(()));

        let mut isolated_req = sample_req("Isolated task", false);
        isolated_req.allow_concurrent = true;
        isolated_req.depth = 2;
        let isolated = bus
            .submit_task_at(
                isolated_req,
                &sandbox,
                Some("t_iso".into()),
                Some("gemlatch/t_iso".into()),
            )
            .unwrap();
        assert_eq!(isolated.depth, 2);
        assert_eq!(bus.check_web_lead_main_mutation(), Ok(()));
        assert_eq!(bus.check_mutation_for_lead_main(), Ok(()));

        let mut non_iso_req = sample_req("Non-isolated task", false);
        non_iso_req.allow_concurrent = true;
        let non_iso = bus
            .submit_task_at(non_iso_req, &sandbox, Some("t_main".into()), None)
            .unwrap();
        assert_eq!(non_iso.depth, 0);
        assert_eq!(
            bus.check_web_lead_main_mutation(),
            Err(vec!["t_main".to_owned()])
        );
        assert_eq!(
            bus.check_mutation_for_lead_main(),
            Err(vec!["t_main".to_owned()])
        );

        let (done, changed) = bus.cancel_with_transition(&non_iso.task_id).unwrap();
        assert!(changed);
        assert!(done.status.is_terminal());
        assert_eq!(bus.check_web_lead_main_mutation(), Ok(()));
    }

    #[tokio::test]
    async fn subscribe_wakes_on_terminal_transition() {
        let temp = tempdir().unwrap();
        let bus = TaskBus::load(temp.path()).unwrap();
        let task = bus.submit_task(sample_req("Watch me", false)).unwrap();
        let mut rx = bus.subscribe();
        let initial = *rx.borrow_and_update();

        let (cancelled, changed) = bus.cancel_with_transition(&task.task_id).unwrap();
        assert!(changed);
        assert_eq!(cancelled.status, TaskStatus::Cancelled);

        tokio::time::timeout(Duration::from_secs(2), rx.changed())
            .await
            .expect("subscribe should wake promptly")
            .expect("sender should stay alive");
        assert!(*rx.borrow() > initial);
    }

    #[test]
    fn task_record_depth_defaults_to_zero() {
        let temp = tempdir().unwrap();
        let bus = TaskBus::load(temp.path()).unwrap();
        let task = bus.submit_task(sample_req("Depth default", false)).unwrap();
        let mut value = serde_json::to_value(&task).unwrap();
        value.as_object_mut().unwrap().remove("depth");
        let parsed: TaskRecord = serde_json::from_value(value).unwrap();
        assert_eq!(parsed.depth, 0);
    }

    #[test]
    fn task_record_persists_telemetry_and_keeps_legacy_defaults() {
        let temp = tempdir().unwrap();
        let bus = TaskBus::load(temp.path()).unwrap();
        let task = bus
            .submit_task(sample_req("Telemetry task", false))
            .unwrap();
        bus.claim_pending_task(Some(&task.task_id)).unwrap();
        let finalized = bus
            .finalize_task(
                &task.task_id,
                FinalizeTaskRequest {
                    status: TaskStatus::NeedsHuman,
                    summary: Some("Gemini Web approval card (tool: report task done).".into()),
                    changed_files: vec![],
                    verification: None,
                    blockers: vec![],
                    questions: vec![],
                    risk_points: vec![],
                    abort_inflight: false,
                    approval_card: true,
                    actual_model: Some("Neon".into()),
                    error_code: Some("approval_card".into()),
                    duration_ms: Some(12345),
                    approval_tool: Some("report task done".into()),
                },
            )
            .unwrap();
        assert_eq!(finalized.actual_model.as_deref(), Some("Neon"));
        assert_eq!(finalized.error_code.as_deref(), Some("approval_card"));
        assert_eq!(finalized.duration_ms, Some(12345));
        assert_eq!(finalized.approval_tool.as_deref(), Some("report task done"));

        let backfilled = bus
            .record_telemetry(
                &task.task_id,
                Some("Hydrogen".into()),
                Some("ignored".into()),
                Some(999),
                Some("other".into()),
            )
            .unwrap()
            .unwrap();
        assert_eq!(backfilled.actual_model.as_deref(), Some("Neon"));
        assert_eq!(backfilled.error_code.as_deref(), Some("approval_card"));
        assert_eq!(backfilled.duration_ms, Some(12345));
        assert_eq!(
            backfilled.approval_tool.as_deref(),
            Some("report task done")
        );

        let mut legacy = serde_json::to_value(&backfilled).unwrap();
        for key in ["actual_model", "error_code", "duration_ms", "approval_tool"] {
            legacy.as_object_mut().unwrap().remove(key);
        }
        let parsed: TaskRecord = serde_json::from_value(legacy).unwrap();
        assert_eq!(parsed.actual_model, None);
        assert_eq!(parsed.error_code, None);
        assert_eq!(parsed.duration_ms, None);
        assert_eq!(parsed.approval_tool, None);
    }
}
