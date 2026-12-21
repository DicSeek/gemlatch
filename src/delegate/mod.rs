//! Orchestration for `gemlatch delegate` and `gemlatch task` subcommands.
pub mod advice;
pub mod attach;
mod batch;
pub mod cdp_lease;
mod doctor;
pub mod merge;
mod monitor;
mod receipt;
pub use receipt::{observe_interrupted_task, run_recover_receipt, verify_recovered_idle};
mod report;
mod review;
mod session;
mod watchdog;
pub(crate) use watchdog::report_mentions_tool_unavailable;
mod worker;
pub mod worktree;

#[cfg(test)]
mod tests;

pub use batch::{
    BatchCliOptions, BatchDefaults, BatchDelegateReport, BatchItemCompact, BatchManifest,
    BatchTaskItem, DEFAULT_MAX_PARALLEL, MAX_PARALLEL_LIMIT, PreparedBatchSubmission, StringOrVec,
    TaskAccess, aggregate_batch_exit_code, batch_exit_code_priority,
    parse_preset_acceptance_command, prepare_batch_submission, run_delegate_batch,
    serialize_bounded_batch_json,
};
pub use doctor::{DoctorCheck, DoctorCheckStatus, DoctorFormat, DoctorOptions, run_doctor};
pub use report::{DelegateReport, FullDelegateReport, serialize_bounded_json};
pub use report::{save_report_copy_result, update_managed_full_report};
pub use review::{CrossReviewSummary, parse_review_findings};
pub use session::{gemini_tab_urls_match, is_specific_gemini_chat_url};
pub use worker::{run_delegate_worker, run_wait};

use std::fs;
use std::path::{Path, PathBuf};
use std::time::Duration;

use serde_json::{Value, json};

use crate::cdp::{CdpClient, CdpTarget, list_targets};
use crate::gemini_dom::{DomSelectors, PageProbe, probe_page};
use crate::local_http::{get_json, post_json};
use crate::sandbox::strip_verbatim_prefix;
use crate::task_bus::{TaskStatus, TaskTemplate};

use report::emit_report;
use watchdog::execute_delegate_internal;

pub(crate) const GEMINI_APP_URL: &str = "https://gemini.google.com/app?hl=en";
pub const MAX_COMPACT_REPORT_BYTES: usize = 3 * 1024;

pub const EXIT_COMPLETED: i32 = 0;
pub const EXIT_LOCAL_ERROR: i32 = 1;
pub const EXIT_FAILED: i32 = 2;
pub const EXIT_NEEDS_INPUT: i32 = 3;
pub const EXIT_NEEDS_HUMAN: i32 = 4;
pub const EXIT_TIMED_OUT: i32 = 5;
pub const EXIT_CANCELLED: i32 = 6;
pub const EXIT_COMPLETED_UNREPORTED: i32 = 7;
pub const EXIT_GATEWAY_UNREACHABLE: i32 = 10;
pub const EXIT_WORKSPACE_CONFLICT: i32 = 11;
pub const EXIT_CDP_UNAVAILABLE: i32 = 12;
pub const EXIT_GATE_MISMATCH: i32 = 13;
pub const EXIT_REVIEW_REJECTED: i32 = 14;
pub const EXIT_RATE_LIMITED: i32 = 15;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DelegateErrorKind {
    RateLimited,
    LocalError,
    GatewayUnreachable,
    WorkspaceConflict,
    CdpUnavailable,
    GateMismatch,
}

impl DelegateErrorKind {
    pub fn exit_code(self) -> i32 {
        match self {
            Self::RateLimited => EXIT_RATE_LIMITED,
            Self::LocalError => EXIT_LOCAL_ERROR,
            Self::GatewayUnreachable => EXIT_GATEWAY_UNREACHABLE,
            Self::WorkspaceConflict => EXIT_WORKSPACE_CONFLICT,
            Self::CdpUnavailable => EXIT_CDP_UNAVAILABLE,
            Self::GateMismatch => EXIT_GATE_MISMATCH,
        }
    }

    pub fn reason(self) -> &'static str {
        match self {
            Self::RateLimited => "rate_limited",
            Self::LocalError => "local_error",
            Self::GatewayUnreachable => "gateway_unreachable",
            Self::WorkspaceConflict => "workspace_conflict",
            Self::CdpUnavailable => "cdp_unavailable",
            Self::GateMismatch => "gate_mismatch",
        }
    }
}

#[derive(Debug, Clone, thiserror::Error)]
#[error("{message}")]
pub struct DelegateError {
    pub kind: DelegateErrorKind,
    pub message: String,
    pub retry_after_sec: Option<u64>,
    pub send_phase: Option<String>,
}

impl DelegateError {
    pub fn new(kind: DelegateErrorKind, message: impl Into<String>) -> Self {
        Self {
            kind,
            message: message.into(),
            retry_after_sec: None,
            send_phase: None,
        }
    }

    pub fn with_send_phase(mut self, phase: impl Into<String>) -> Self {
        self.send_phase = Some(phase.into());
        self
    }
}

pub fn parse_web_model_candidates(values: &[String]) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    for raw in values {
        for part in raw.split(',') {
            let trimmed = part.trim();
            if !trimmed.is_empty()
                && !out
                    .iter()
                    .any(|existing| existing.eq_ignore_ascii_case(trimmed))
            {
                out.push(trimmed.to_owned());
            }
        }
    }
    out
}

fn environment_web_models() -> Vec<String> {
    std::env::var("GEMLATCH_WEB_MODEL")
        .map(|value| parse_web_model_candidates(&[value]))
        .unwrap_or_default()
}

pub fn exit_reason_for_code(code: i32) -> &'static str {
    match code {
        EXIT_COMPLETED => "completed",
        EXIT_FAILED => "failed",
        EXIT_NEEDS_INPUT => "needs_input",
        EXIT_NEEDS_HUMAN => "needs_human",
        EXIT_TIMED_OUT => "timed_out",
        EXIT_CANCELLED => "cancelled",
        EXIT_COMPLETED_UNREPORTED => "completed_unreported",
        EXIT_GATEWAY_UNREACHABLE => "gateway_unreachable",
        EXIT_WORKSPACE_CONFLICT => "workspace_conflict",
        EXIT_CDP_UNAVAILABLE => "cdp_unavailable",
        EXIT_GATE_MISMATCH => "gate_mismatch",
        EXIT_REVIEW_REJECTED => "review_rejected",
        EXIT_RATE_LIMITED => "rate_limited",
        _ => "local_error",
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub enum OutputFormat {
    Json,
    Markdown,
}

#[derive(
    Clone, Copy, Debug, PartialEq, Eq, clap::ValueEnum, serde::Serialize, serde::Deserialize,
)]
#[serde(rename_all = "kebab-case")]
pub enum TaskReasoning {
    Auto,
    Everyday,
    Deep,
}

impl TaskReasoning {
    pub fn web_model(self) -> &'static str {
        match self {
            Self::Auto | Self::Everyday => "Helium",
            Self::Deep => "Neon",
        }
    }

    pub fn resolve(self, prompt: &str) -> Self {
        if self != Self::Auto {
            return self;
        }

        let prompt = prompt.to_lowercase();
        let strong_signals = [
            "系统设计",
            "架构",
            "重构",
            "性能优化",
            "安全审计",
            "漏洞",
            "并发",
            "竞态",
            "根因",
            "深度审阅",
            "全面审查",
            "多模块",
            "分布式",
            "system design",
            "architecture",
            "refactor",
            "performance optimization",
            "security audit",
            "vulnerability",
            "concurrency",
            "race condition",
            "root cause",
            "deep review",
            "deep audit",
            "comprehensive audit",
            "深度审计",
            "全面审计",
            "comprehensive review",
            "distributed",
        ];
        let work_signals = [
            "实现",
            "新增",
            "修复",
            "迁移",
            "implement",
            "feature",
            "fix",
            "migration",
            "integrate",
        ];
        let strong_score = strong_signals
            .iter()
            .filter(|signal| prompt.contains(**signal))
            .count();
        let work_score = work_signals
            .iter()
            .filter(|signal| prompt.contains(**signal))
            .count();
        let structured_steps = prompt
            .lines()
            .filter(|line| {
                let line = line.trim_start();
                line.starts_with("- ")
                    || line.starts_with("* ")
                    || line.starts_with("1. ")
                    || line.starts_with("2. ")
                    || line.starts_with("3. ")
            })
            .count();
        let score = strong_score * 2
            + usize::from(prompt.chars().count() > 1_200)
            + usize::from(structured_steps >= 3)
            + usize::from(work_score >= 2);

        if score >= 2 {
            Self::Deep
        } else {
            Self::Everyday
        }
    }
}

#[derive(Clone, Debug, serde::Serialize, serde::Deserialize)]
pub struct DelegateOptions {
    pub prompt: String,
    pub constraints: Vec<String>,
    pub acceptance_criteria: Vec<String>,
    pub acceptance_commands: Vec<String>,
    pub acceptance_cwd: Option<String>,
    pub acceptance_timeout_sec: u64,
    pub max_acceptance_retries: u32,
    pub template: Option<TaskTemplate>,
    pub context_files: Vec<String>,
    #[serde(default)]
    pub auto_context: bool,
    pub attachments: Vec<String>,
    pub attach_any: bool,
    pub review_feedback: Option<String>,
    pub port: u16,
    pub cdp_port: u16,
    pub mention: Option<String>,
    pub ui_mode: Option<String>,
    #[serde(default)]
    pub model_source: Option<String>,
    pub task_reasoning: Option<TaskReasoning>,
    pub web_model_candidates: Vec<String>,
    pub continue_chat: bool,
    #[serde(default)]
    pub tab_url: Option<String>,
    pub force: bool,
    pub timeout_sec: u64,
    pub approval_timeout_sec: u64,
    pub nudge_once: bool,
    pub allow_text_sentinel: bool,
    pub format: OutputFormat,
    pub selectors_path: Option<PathBuf>,
    pub workspace: Option<PathBuf>,
    pub report_path: Option<PathBuf>,
    pub max_stdout_bytes: usize,
    pub cross_review: bool,
    pub review_model_candidates: Vec<String>,
    pub review_timeout_sec: u64,
    pub fail_on_review_blocker: bool,
    pub persist_session: bool,
    #[serde(default)]
    pub cleanup_after_sec: u64,
    #[serde(default)]
    pub delete_chat_on_close: bool,
    pub batch_id: Option<String>,
    pub batch_index: Option<usize>,
    pub allowed_write_globs: Vec<String>,
    pub forbidden_paths: Vec<String>,
    pub managed: Option<crate::runtime_state::ManagedTaskRequest>,
    pub detach: bool,
    #[doc(hidden)]
    pub lease_owner: Option<String>,
    #[serde(default)]
    pub allow_concurrent: bool,
    #[serde(default)]
    pub require_task_id: bool,
    #[serde(default)]
    pub base_head: Option<String>,
    #[serde(default)]
    pub launch_stagger_ms: u64,
    #[serde(skip)]
    pub cancel_token: Option<tokio_util::sync::CancellationToken>,
    #[serde(skip)]
    pub dispatch_paused: Option<tokio_util::sync::CancellationToken>,
}

#[derive(Clone, Debug)]
pub struct TaskSubmitOptions {
    pub prompt: String,
    pub constraints: Vec<String>,
    pub acceptance_criteria: Vec<String>,
    pub acceptance_commands: Vec<String>,
    pub acceptance_cwd: Option<String>,
    pub acceptance_timeout_sec: u64,
    pub max_acceptance_retries: u32,
    pub template: Option<TaskTemplate>,
    pub context_files: Vec<String>,
    pub review_feedback: Option<String>,
    pub force: bool,
}
pub fn exit_code_for_status(status: TaskStatus) -> i32 {
    match status {
        TaskStatus::Completed => EXIT_COMPLETED,
        TaskStatus::Failed => EXIT_FAILED,
        TaskStatus::NeedsInput => EXIT_NEEDS_INPUT,
        TaskStatus::NeedsHuman => EXIT_NEEDS_HUMAN,
        TaskStatus::TimedOut => EXIT_TIMED_OUT,
        TaskStatus::RateLimited => EXIT_RATE_LIMITED,
        TaskStatus::Cancelled => EXIT_CANCELLED,
        TaskStatus::CompletedUnreported => EXIT_COMPLETED_UNREPORTED,
        TaskStatus::Pending | TaskStatus::Claimed | TaskStatus::Running => EXIT_LOCAL_ERROR,
    }
}

pub fn exit_reason_for_status(status: TaskStatus) -> &'static str {
    exit_reason_for_code(exit_code_for_status(status))
}

#[derive(Clone, Debug, serde::Serialize)]
pub struct CdpTabInfo {
    pub id: String,
    pub title: String,
    pub url: String,
}

#[derive(Clone, Debug, serde::Serialize)]
pub struct CdpProbeResult {
    pub ok: bool,
    pub cdp_port: u16,
    pub page_tabs: usize,
    pub gemini_tab_found: bool,
    pub gemini_tab: Option<CdpTabInfo>,
    pub probe: Option<PageProbe>,
    pub error: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub hint: Option<String>,
}

pub async fn probe_cdp_status(
    cdp_port: u16,
    selectors_path: Option<&Path>,
) -> Result<CdpProbeResult, String> {
    let selectors = DomSelectors::load_optional(selectors_path).map_err(|err| err.to_string())?;
    let targets = match list_targets(cdp_port, Duration::from_secs(3)).await {
        Ok(t) => t,
        Err(err) => {
            return Ok(CdpProbeResult {
                ok: false,
                cdp_port,
                page_tabs: 0,
                gemini_tab_found: false,
                gemini_tab: None,
                probe: None,
                error: Some(err.to_string()),
                hint: Some(format!(
                    "Start Chrome with --remote-debugging-port={cdp_port} and a dedicated --user-data-dir (required since Chrome 136)"
                )),
            });
        }
    };
    let page_targets: Vec<&CdpTarget> =
        targets.iter().filter(|t| t.target_type == "page").collect();
    let gemini_tab = page_targets
        .iter()
        .find(|t| t.url.contains("gemini.google.com"))
        .copied();
    let mut probe_result: Option<PageProbe> = None;
    let mut probe_error: Option<String> = None;
    if let Some(tab) = gemini_tab
        && let Some(ws_url) = &tab.web_socket_debugger_url
    {
        match CdpClient::connect(ws_url, Duration::from_secs(5)).await {
            Ok(cdp) => match probe_page(&cdp, &selectors).await {
                Ok(probe) => probe_result = Some(probe),
                Err(err) => probe_error = Some(err.to_string()),
            },
            Err(err) => probe_error = Some(err.to_string()),
        }
    }
    Ok(CdpProbeResult {
        ok: probe_error.is_none(),
        cdp_port,
        page_tabs: page_targets.len(),
        gemini_tab_found: gemini_tab.is_some(),
        gemini_tab: gemini_tab.map(|t| CdpTabInfo {
            id: t.id.clone(),
            title: t.title.clone(),
            url: t.url.clone(),
        }),
        probe: probe_result,
        error: probe_error,
        hint: None,
    })
}

pub async fn run_probe_cdp(cdp_port: u16, selectors_path: Option<&Path>) -> i32 {
    match probe_cdp_status(cdp_port, selectors_path).await {
        Ok(res) => {
            println!("{}", serde_json::to_string_pretty(&res).unwrap_or_default());
            if res.ok { 0 } else { 1 }
        }
        Err(err) => {
            eprintln!("gemlatch task probe-cdp: {err}");
            1
        }
    }
}

pub async fn run_task_quota(port: u16, page: Option<(&str, &str)>) -> i32 {
    if let Some((space, target)) = page {
        return quota::read_visible_panel(space, target).await;
    }
    match get_json::<Value>(
        port,
        &crate::runtime_state::quota_path("quota"),
        Duration::from_secs(4),
    )
    .await
    {
        Ok(status) => {
            println!("{status}");
            0
        }
        Err(error) => {
            eprintln!("gemlatch task quota: {error}");
            1
        }
    }
}

pub async fn run_task_models(
    cdp_port: u16,
    tab_url: Option<&str>,
    selectors_path: Option<&Path>,
) -> i32 {
    let result = async {
        let tab_url = tab_url.map(str::trim);
        if tab_url.is_some_and(|url| !session::is_gemini_host_url(url)) {
            return Err("--tab-url must identify a Gemini conversation".to_owned());
        }
        let selectors =
            DomSelectors::load_optional(selectors_path).map_err(|err| err.to_string())?;
        let _guard = cdp_lease::CdpUiDispatchGuard::acquire(cdp_port, Duration::from_secs(3))
            .await
            .map_err(|_| {
                "GemLatch is busy using the browser. Try again when it is idle.".to_owned()
            })?;
        let targets = list_targets(cdp_port, Duration::from_secs(3))
            .await
            .map_err(|err| err.to_string())?;
        let mut matches = targets.iter().filter(|target| {
            target.target_type == "page"
                && target.web_socket_debugger_url.is_some()
                && session::is_gemini_host_url(&target.url)
                && tab_url.is_none_or(|url| gemini_tab_urls_match(&target.url, url))
        });
        let tab = matches.next().ok_or("No matching open Gemini tab.")?;
        if matches.next().is_some() {
            return Err("Multiple Gemini tabs match. Use a specific --tab-url.".into());
        }
        let cdp = CdpClient::connect(
            tab.web_socket_debugger_url
                .as_deref()
                .expect("connected page target"),
            Duration::from_secs(4),
        )
        .await
        .map_err(|err| err.to_string())?;
        let before = probe_page(&cdp, &selectors)
            .await
            .map_err(|err| err.to_string())?;
        if !gemini_tab_urls_match(&before.url, &tab.url) {
            return Err("The Gemini conversation changed during inspection.".into());
        }
        let (options, status) = if before.login_redirect
            || before.captcha_required
            || before.approval_card_visible
            || before.generating
            || !before.input_ready
        {
            (Vec::new(), "page_blocked")
        } else {
            let options =
                crate::gemini_dom::inspect_bound_model_options(&cdp, &selectors, &before.url)
                    .await
                    .map_err(|err| err.to_string())?;
            let after = probe_page(&cdp, &selectors)
                .await
                .map_err(|err| err.to_string())?;
            if after.url != before.url || after.web_model != before.web_model {
                return Err(
                    "The Gemini conversation or selected model changed during inspection.".into(),
                );
            }
            let status = if options.is_empty() {
                "menu_unavailable"
            } else {
                "listed"
            };
            (options, status)
        };
        Ok(json!({ "current_model": before.web_model, "menu_status": status, "models": options }))
    }
    .await;
    match result {
        Ok(result) => {
            println!("{result:#}");
            EXIT_COMPLETED
        }
        Err(err) => {
            eprintln!("gemlatch task models: {err}");
            EXIT_CDP_UNAVAILABLE
        }
    }
}

mod quota;

pub async fn run_task_status(port: u16, task_id: Option<&str>) -> i32 {
    let path = match task_id {
        Some(id) => format!("/local/tasks/{id}"),
        None => "/local/tasks".to_owned(),
    };
    match get_json::<Value>(port, &path, Duration::from_secs(5)).await {
        Ok(val) => {
            println!("{}", serde_json::to_string_pretty(&val).unwrap_or_default());
            0
        }
        Err(err) => {
            eprintln!("gemlatch task status: {err}");
            1
        }
    }
}

pub async fn run_task_append(port: u16, task_id: &str, instruction: &str) -> i32 {
    if let Err(error) = crate::runtime_state::validate_task_id(task_id) {
        eprintln!("gemlatch task append: {error}");
        return 1;
    }
    let path = format!("/local/tasks/{task_id}/instructions");
    match post_json::<Value>(
        port,
        &path,
        &serde_json::json!(instruction),
        Duration::from_secs(5),
    )
    .await
    {
        Ok(receipt) => {
            println!("{receipt}");
            0
        }
        Err(error) => {
            eprintln!("gemlatch task append: {error}");
            1
        }
    }
}

pub async fn run_task_cancel(port: u16, task_id: &str, abort_inflight: bool) -> i32 {
    let path = format!("/local/tasks/{task_id}/cancel");
    match post_json::<Value>(
        port,
        &path,
        &json!({ "abort_inflight": abort_inflight }),
        Duration::from_secs(5),
    )
    .await
    {
        Ok(val) => {
            println!("{}", serde_json::to_string_pretty(&val).unwrap_or_default());
            0
        }
        Err(err) => {
            eprintln!("gemlatch task cancel: {err}");
            1
        }
    }
}

pub async fn run_batch_status(port: u16, batch_id: Option<&str>, summary: bool) -> i32 {
    let mut path = match batch_id {
        Some(id) => {
            if let Err(err) = crate::runtime_state::validate_batch_id(id) {
                eprintln!("gemlatch task batch-status: {err}");
                return 1;
            }
            format!("/local/batches/{id}")
        }
        None => "/local/batches".to_owned(),
    };
    if summary {
        path.push_str("?summary=true");
    }
    match get_json::<Value>(port, &path, Duration::from_secs(5)).await {
        Ok(mut val) if summary => {
            // Older gateways ignore the query and send the entire checkpoint.
            // Only print the summary fields, including on mixed-version installs.
            let records = match &mut val {
                Value::Array(records) => records.as_mut_slice(),
                record => std::slice::from_mut(record),
            };
            for record in records {
                use crate::runtime_state::{BatchCheckpoint, BatchSummary};
                let summary = if record.get("items").is_some() {
                    serde_json::from_value::<BatchCheckpoint>(record.take()).map(BatchSummary::from)
                } else {
                    serde_json::from_value::<BatchSummary>(record.take())
                };
                match summary.and_then(serde_json::to_value) {
                    Ok(value) => *record = value,
                    Err(err) => {
                        eprintln!("gemlatch task batch-status: invalid summary: {err}");
                        return 1;
                    }
                }
            }
            println!("{}", serde_json::to_string_pretty(&val).unwrap_or_default());
            0
        }
        Ok(val) => {
            println!("{}", serde_json::to_string_pretty(&val).unwrap_or_default());
            0
        }
        Err(err) => {
            eprintln!("gemlatch task batch-status: {err}");
            1
        }
    }
}

pub async fn run_batch_submit(
    port: u16,
    cdp_port: u16,
    batch_file: &std::path::Path,
    idempotency_key: Option<&str>,
    priority: i32,
) -> i32 {
    let manifest = match crate::budgets::read_file(batch_file, crate::budgets::TASK_INPUT_BYTES)
        .and_then(|bytes| serde_json::from_slice::<Value>(&bytes).map_err(std::io::Error::from))
    {
        Ok(manifest) => manifest,
        Err(error) => {
            eprintln!("gemlatch task batch-submit: {error}");
            return 1;
        }
    };
    let body = json!({
        "manifest": manifest,
        "idempotency_key": idempotency_key,
        "quota_account": crate::runtime_state::quota_scope(),
        "priority": priority,
        "cdp_port": cdp_port,
    });
    match post_json::<Value>(
        port,
        "/local/batches:submit",
        &body,
        Duration::from_secs(30),
    )
    .await
    {
        Ok(receipt) => {
            println!("{receipt}");
            0
        }
        Err(error) => {
            eprintln!("gemlatch task batch-submit: {error}");
            1
        }
    }
}

pub async fn run_batch_control(
    port: u16,
    batch_id: &str,
    action: &str,
    priority: Option<i32>,
) -> i32 {
    if let Err(error) = crate::runtime_state::validate_batch_id(batch_id) {
        eprintln!("gemlatch task batch-{action}: {error}");
        return 1;
    }
    let mut body = json!({"action": action});
    if let Some(priority) = priority {
        body["priority"] = json!(priority);
    }
    let path = format!("/local/batches/{batch_id}/control");
    match post_json::<Value>(port, &path, &body, Duration::from_secs(5)).await {
        Ok(receipt) => {
            println!("{receipt}");
            0
        }
        Err(error) => {
            eprintln!("gemlatch task batch-{action}: {error}");
            1
        }
    }
}

pub async fn run_resume_acceptance(port: u16, task_id: &str, summary: &str) -> i32 {
    if let Err(error) = crate::runtime_state::validate_task_id(task_id) {
        eprintln!("gemlatch task resume-acceptance: {error}");
        return 1;
    }
    let path = format!("/local/tasks/{task_id}/resume-acceptance");
    match post_json::<Value>(port, &path, &json!(summary), Duration::from_secs(3600)).await {
        Ok(receipt) => {
            println!("{receipt}");
            if receipt["acceptance"]["passed"] == true {
                0
            } else {
                1
            }
        }
        Err(error) => {
            eprintln!("gemlatch task resume-acceptance: {error}");
            1
        }
    }
}

pub async fn run_task_watch(port: u16, task_id: &str) -> i32 {
    use std::io::Write;
    if let Err(error) = crate::runtime_state::validate_task_id(task_id) {
        eprintln!("gemlatch task watch: {error}");
        return 1;
    }
    let mut after_seq = 0;
    let mut previous = Value::Null;
    loop {
        let path = format!("/local/tasks/{task_id}/wait?after_seq={after_seq}&timeout_ms=2000");
        let snapshot = match get_json::<Value>(port, &path, Duration::from_secs(5)).await {
            Ok(snapshot) => snapshot,
            Err(error) => {
                eprintln!("gemlatch task watch: {error}");
                return 1;
            }
        };
        let task = &snapshot["task"];
        after_seq = snapshot["seq"].as_u64().unwrap_or(after_seq);
        let event = json!({
            "task_id": task_id,
            "seq": after_seq,
            "status": task["status"],
            "activity": snapshot["activity"],
            "dispatch_phase": task["dispatch_phase"],
            "browser": task["browser_observation"],
            "worker_claimed": snapshot["worker_claimed"],
            "acceptance_passed": snapshot["acceptance_passed"],
            "progress": snapshot["progress"],
            "delegate_report": snapshot["delegate_report"],
        });
        if event != previous {
            if writeln!(std::io::stdout().lock(), "{event}").is_err() {
                return 1;
            }
            previous = event;
        }
        if snapshot["activity"] == "terminal" {
            return 0;
        }
    }
}

pub async fn run_batch_cancel(port: u16, batch_id: &str, abort_inflight: bool) -> i32 {
    if let Err(err) = crate::runtime_state::validate_batch_id(batch_id) {
        eprintln!("gemlatch task batch-cancel: {err}");
        return 1;
    }
    let path = format!("/local/batches/{batch_id}/cancel");
    match post_json::<Value>(
        port,
        &path,
        &json!({ "abort_inflight": abort_inflight }),
        Duration::from_secs(5),
    )
    .await
    {
        Ok(val) => {
            println!("{}", serde_json::to_string_pretty(&val).unwrap_or_default());
            0
        }
        Err(err) => {
            eprintln!("gemlatch task batch-cancel: {err}");
            1
        }
    }
}

pub async fn run_task_submit(port: u16, opts: TaskSubmitOptions) -> i32 {
    if opts.template.is_some_and(TaskTemplate::is_read_only) && !opts.acceptance_commands.is_empty()
    {
        eprintln!("read-only task templates cannot run acceptance commands");
        return EXIT_LOCAL_ERROR;
    }
    match post_json::<Value>(
        port,
        "/local/tasks",
        &json!({
            "prompt": opts.prompt,
            "constraints": opts.constraints,
            "acceptance_criteria": opts.acceptance_criteria,
            "acceptance_commands": opts.acceptance_commands,
            "acceptance_cwd": opts.acceptance_cwd,
            "acceptance_timeout_sec": opts.acceptance_timeout_sec,
            "max_acceptance_retries": opts.max_acceptance_retries,
            "template": opts.template,
            "context_files": opts.context_files,
            "review_feedback": opts.review_feedback,
            "force": opts.force,
        }),
        Duration::from_secs(5),
    )
    .await
    {
        Ok(val) => {
            println!("{}", serde_json::to_string_pretty(&val).unwrap_or_default());
            0
        }
        Err(err) => {
            eprintln!("gemlatch task submit: {err}");
            1
        }
    }
}

pub async fn run_workspace_get(port: u16) -> i32 {
    match get_json::<Value>(port, "/local/workspace", Duration::from_secs(5)).await {
        Ok(val) => {
            println!("{}", serde_json::to_string_pretty(&val).unwrap_or_default());
            0
        }
        Err(err) => {
            eprintln!("gemlatch workspace get: {err}");
            1
        }
    }
}

pub async fn run_workspace_set(port: u16, path: &Path) -> i32 {
    if path.as_os_str().is_empty() || !path.is_dir() {
        eprintln!(
            "gemlatch workspace set: path must be a non-empty existing directory: {}",
            path.display()
        );
        return 1;
    }
    let canonical = match fs::canonicalize(path) {
        Ok(p) => strip_verbatim_prefix(p),
        Err(err) => {
            eprintln!(
                "gemlatch workspace set: cannot resolve {}: {err}",
                path.display()
            );
            return 1;
        }
    };
    match post_json::<Value>(
        port,
        "/local/workspace",
        &json!({ "root": canonical.display().to_string() }),
        Duration::from_secs(5),
    )
    .await
    {
        Ok(val) => {
            println!("{}", serde_json::to_string_pretty(&val).unwrap_or_default());
            0
        }
        Err(err) => {
            eprintln!("gemlatch workspace set: {err}");
            1
        }
    }
}

pub fn emit_error_json(err: &DelegateError) -> String {
    let mut value = json!({
        "ok": false,
        "exit_code": err.kind.exit_code(),
        "reason": err.kind.reason(),
        "detail": err.message,
    });
    if let Some(retry) = err.retry_after_sec {
        value["retry_after_sec"] = retry.into();
    }
    if let Some(phase) = &err.send_phase {
        value["send_phase"] = phase.clone().into();
    }
    value.to_string()
}

pub async fn run_delegate(opts: DelegateOptions) -> i32 {
    let format = opts.format;
    let cleanup_after_sec = opts.cleanup_after_sec;
    let cleanup_port = opts.port;
    let cleanup_cdp_port = opts.cdp_port;
    let minimum = if opts.detach { 112 } else { 40 };
    if opts.max_stdout_bytes < minimum {
        eprintln!("--max-stdout-bytes must be at least {minimum} including the newline");
        return EXIT_LOCAL_ERROR;
    }
    let max_stdout_bytes = opts.max_stdout_bytes - 1;
    let result = if opts.managed.is_some() {
        Box::pin(worker::run_managed(opts)).await
    } else {
        Box::pin(execute_delegate_internal(opts)).await.map(Some)
    };
    // Hand the ego task space back to the user once this delegate's terminal
    // state is known (detached dispatchers return Ok(None); their worker
    // schedules the release instead). No-op unless the driver is ego.
    match result {
        Ok(Some(mut report)) => {
            watchdog::cleanup_finished_ego_page(cleanup_port, &mut report).await;
            if cleanup_after_sec > 0
                && report.status == crate::task_bus::TaskStatus::Completed
                && let Some(chat_url) = report.chat_url.as_deref()
                && let Some(chat_id) = crate::chat_cleanup::parse_chat_id_from_url(chat_url)
            {
                let (session_file, log_file) =
                    crate::chat_cleanup::workspace_cleanup_paths(report.report_path.as_deref());
                let session_mtime_secs = session_file
                    .as_deref()
                    .and_then(crate::chat_cleanup::file_mtime_secs);
                let schedule = crate::chat_cleanup::CleanupSchedule {
                    chat_id: &chat_id,
                    target_id: report.target_id.as_deref(),
                    delay_sec: cleanup_after_sec,
                    cdp_port: cleanup_cdp_port,
                    port: cleanup_port,
                    session_file: session_file.as_deref(),
                    session_mtime_secs,
                    log_file: log_file.as_deref(),
                };
                let _ = crate::chat_cleanup::schedule_cleanup(&schedule);
            }
            crate::ego_release::maybe_schedule_after_delegate(
                cleanup_port,
                cleanup_cdp_port,
                report.report_path.as_deref(),
            )
            .await;
            emit_report(&report, format, max_stdout_bytes);
            report.exit_code
        }
        Ok(None) => EXIT_COMPLETED,
        Err(err) => {
            crate::ego_release::maybe_schedule_after_delegate(cleanup_port, cleanup_cdp_port, None)
                .await;
            eprintln!("gemlatch delegate: {}", err.message);
            if format == OutputFormat::Json {
                let detail = emit_error_json(&err);
                if detail.len() <= max_stdout_bytes {
                    println!("{detail}");
                } else {
                    println!(
                        "{{\"exit_code\":{},\"truncated\":true}}",
                        err.kind.exit_code()
                    );
                }
            }
            err.kind.exit_code()
        }
    }
}
