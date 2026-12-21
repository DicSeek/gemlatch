use std::io;
use std::path::PathBuf;

use clap::{Args, Parser, Subcommand, ValueEnum};
use gemlatch::delegate::MAX_COMPACT_REPORT_BYTES;
use gemlatch::delegate::TaskReasoning;
use gemlatch::install_rule::{RuleAgent, RuleLanguage, RuleMode, RuleScope};
use gemlatch::task_bus::{
    DEFAULT_ACCEPTANCE_TIMEOUT_SEC, DEFAULT_MAX_ACCEPTANCE_RETRIES, TaskTemplate,
};

use super::AppResult;

#[derive(Parser)]
#[command(
    about = "Turn Gemini Web into a local Coding Agent & Antigravity Subagent — loopback-only Streamable HTTP MCP gateway & delegate CLI",
    version,
    subcommand_negates_reqs = true
)]
pub(super) struct Cli {
    #[command(subcommand)]
    pub(super) command: Option<Commands>,
    #[arg(long, value_parser = parse_root)]
    pub(super) root: Option<PathBuf>,
    #[arg(long, default_value = "127.0.0.1")]
    pub(super) host: String,
    #[arg(long, default_value_t = 3006)]
    pub(super) port: u16,
    /// Defaults to allowlist.toml alongside the executable, not in the workspace.
    #[arg(long)]
    pub(super) allowlist: Option<PathBuf>,
    /// Defaults to secret.key alongside the executable, not in the workspace.
    /// Required to be passed explicitly by local launch scripts.
    #[arg(long)]
    pub(super) key_file: Option<PathBuf>,
    /// Opt into unrestricted shell_exec. Off by default (safe-by-default).
    #[arg(long)]
    pub(super) enable_shell_exec: bool,
    /// Opt into delegation task bus tools (get_pending_task, report_task_done).
    #[arg(long)]
    pub(super) enable_delegate: bool,
    /// Opt into unrestricted filesystem mode (cross-directory/absolute access;
    /// allowlist.toml and secret.key remain protected). Off by default.
    #[arg(long)]
    pub(super) unrestricted_fs: bool,
    /// Opt into the `read_image` MCP tool for inspecting PNG/JPEG/WebP/GIF images. Off by default.
    #[arg(long)]
    pub(super) enable_read_image: bool,
    /// Repeatable extra read-only root directory for `read_image` (`DIR` or `alias=DIR`).
    #[arg(long = "read-root", value_name = "DIR_OR_ALIAS_EQ_DIR")]
    pub(super) read_roots: Vec<String>,
    /// Allow broad `extra_read_roots` (filesystem/drive/UNC roots or `$HOME`). Off by default.
    #[arg(long)]
    pub(super) allow_broad_read_root: bool,
    /// Disable pattern-based text redaction for this gateway invocation.
    #[arg(long)]
    pub(super) no_redact: bool,
    #[arg(long)]
    pub(super) rotate_key: bool,
    /// Opt into the Web Lead MCP endpoint (`/mcp/lead/{lead_key}`). Off by default (safe-by-default).
    #[arg(long)]
    pub(super) enable_web_lead: bool,
    /// Defaults to lead.key alongside secret.key (or the executable), not in the workspace.
    #[arg(long)]
    pub(super) lead_key_file: Option<PathBuf>,
    /// Rotate lead.key before starting the gateway.
    #[arg(long)]
    pub(super) rotate_lead_key: bool,
    /// Maximum concurrent global workers allowed across batches (1..=8).
    #[arg(long, default_value_t = 4)]
    pub(super) max_global_workers: usize,
}

pub(super) fn parse_read_root_arg(raw: &str) -> Result<gemlatch::sandbox::ReadRootSpec, String> {
    if raw.is_empty() {
        return Err("--read-root value cannot be empty".into());
    }
    let eq_pos = raw.find('=');
    let sep_pos = raw.find(['/', '\\']);
    if let Some(eq) = eq_pos
        && sep_pos.is_none_or(|sep| eq < sep)
    {
        let alias = &raw[..eq];
        let dir = &raw[eq + 1..];
        if alias.is_empty() || dir.is_empty() {
            return Err(format!("invalid --read-root '{raw}': expected alias=DIR"));
        }
        return Ok(gemlatch::sandbox::ReadRootSpec {
            alias: Some(alias.to_owned()),
            path: PathBuf::from(dir),
        });
    }
    Ok(gemlatch::sandbox::ReadRootSpec {
        alias: None,
        path: PathBuf::from(raw),
    })
}

#[derive(Subcommand)]
pub(super) enum Commands {
    /// Manage a local CloakBrowser instance for delegation.
    Browser {
        /// Dedicated directory for this instance and its persistent profile.
        #[arg(long, global = true)]
        instance_dir: Option<PathBuf>,
        #[command(subcommand)]
        action: BrowserAction,
    },
    /// Delegate a task to Gemini Web via local Chrome CDP and block until completion.
    Delegate(Box<DelegateArgs>),
    /// Wait for a delegated task and print its compact report.
    Wait {
        task_id: String,
        #[arg(long, default_value_t = 3006)]
        port: u16,
        #[arg(long, default_value_t = 600, value_parser = clap::value_parser!(u64).range(1..=86400))]
        timeout: u64,
        #[arg(long, value_enum, default_value_t = CliFormat::Json)]
        format: CliFormat,
    },
    #[command(hide = true)]
    DelegateWorker {
        #[arg(long)]
        task_id: String,
    },
    /// Execute a sequential batch queue of delegated tasks from a JSON manifest.
    DelegateBatch(DelegateBatchArgs),
    /// Manage delegated tasks or probe Chrome CDP connectivity.
    Task {
        #[command(subcommand)]
        action: TaskAction,
    },
    /// Inspect or hot-switch the active workspace root on a running local gateway.
    Workspace {
        #[command(subcommand)]
        action: WorkspaceAction,
    },
    /// Diagnose the local gateway, public tunnel, Chrome CDP, and Gemini Web readiness.
    Doctor(DoctorArgs),
    /// Install a GemLatch delegation rule for Antigravity, Claude Code, Cursor, or Codex.
    InstallRule(InstallRuleArgs),
    /// Safely manage Gemini Web chat conversations.
    Chat {
        #[command(subcommand)]
        action: ChatAction,
    },
    #[command(hide = true)]
    CleanupChat(CleanupChatArgs),
    #[command(hide = true)]
    EgoRelease(EgoReleaseArgs),
}

#[derive(Subcommand)]
pub(super) enum BrowserAction {
    /// Start the browser in the foreground and print its loopback CDP port when ready.
    Start {
        /// Path to the installed CloakBrowser Chromium executable.
        #[arg(long)]
        executable: Option<PathBuf>,
        /// Open a visible browser for sign-in or manual verification.
        #[arg(long)]
        headed: bool,
    },
    /// Print the browser status and CDP port as JSON.
    Status,
    /// Close the browser and save its profile.
    Stop,
}

#[derive(Args)]
pub(super) struct CleanupChatArgs {
    #[arg(long)]
    pub(super) chat_id: String,
    #[arg(long, default_value_t = 0)]
    pub(super) delay_sec: u64,
    #[arg(long, default_value_t = 9222)]
    pub(super) cdp_port: u16,
    #[arg(long, default_value_t = 3006)]
    pub(super) port: u16,
    #[arg(long)]
    pub(super) reset_tab_id: Option<String>,
    #[arg(long)]
    pub(super) session_file: Option<PathBuf>,
    #[arg(long)]
    pub(super) session_mtime_secs: Option<u64>,
    #[arg(long)]
    pub(super) log_file: Option<PathBuf>,
}

#[derive(Subcommand)]
pub(super) enum ChatAction {
    /// Delete one Gemini conversation by exact chat id or URL (never by title).
    Delete(ChatDeleteArgs),
}

#[derive(Args)]
pub(super) struct ChatDeleteArgs {
    /// Exact Gemini conversation id from https://gemini.google.com/app/<id>.
    #[arg(long, conflicts_with = "url")]
    pub(super) chat_id: Option<String>,
    /// Gemini conversation URL (https://gemini.google.com/app/<id>).
    #[arg(long, conflicts_with = "chat_id")]
    pub(super) url: Option<String>,
    /// Local Chrome DevTools Protocol (CDP) port.
    #[arg(long, default_value_t = 9222)]
    pub(super) cdp_port: u16,
    /// Local gemlatch gateway port (used for the active-task guard).
    #[arg(long, default_value_t = 3006)]
    pub(super) port: u16,
    /// Skip the active-task guard (busy/generating/draft checks still apply).
    #[arg(long)]
    pub(super) force: bool,
    /// After deletion, if this CDP tab id was showing the chat, navigate it back to a blank new chat.
    #[arg(long)]
    pub(super) reset_tab_id: Option<String>,
}

/// One-shot detached worker that hands the ego task space back to the user.
#[derive(Args)]
pub(super) struct EgoReleaseArgs {
    /// List reservations and their last recorded task/browser state.
    #[arg(long, conflicts_with_all = ["slot", "close_task"])]
    pub(super) slots: bool,
    /// Read the live state of exactly matched agent-owned slot targets.
    #[arg(long, requires = "slots")]
    pub(super) probe: bool,
    /// Review and close only an eligible, recorded GemLatch-owned task page.
    #[arg(long, value_name = "TASK_ID", conflicts_with = "slot")]
    pub(super) close_task: Option<String>,
    /// Reconcile only this task's slot without closing or handing back any browser page.
    #[arg(long, value_name = "TASK_ID")]
    pub(super) slot: Option<String>,
    #[arg(long, default_value_t = 0)]
    pub(super) delay_sec: u64,
    /// Local Chrome DevTools Protocol (CDP) port; used only for driver probing.
    #[arg(long, default_value_t = 9222)]
    pub(super) cdp_port: u16,
    /// Local gemlatch gateway port (used for the active-task guard).
    #[arg(long, default_value_t = 3006)]
    pub(super) port: u16,
    #[arg(long)]
    pub(super) log_file: Option<PathBuf>,
}

#[derive(Args)]
pub(super) struct InstallRuleArgs {
    #[arg(long, value_enum)]
    pub(super) agent: RuleAgent,
    /// Gemini Web tool mention, with or without a leading @.
    #[arg(long, default_value = "gemlatch")]
    pub(super) mention: String,
    #[arg(long, value_enum, default_value = "zh")]
    pub(super) lang: RuleLanguage,
    /// Defaults to global for Antigravity, Claude Code, and Codex; project for Cursor.
    #[arg(long, value_enum)]
    pub(super) scope: Option<RuleScope>,
    /// `hybrid` (default) installs a concise resident rule plus the full on-demand SKILL.md.
    /// `always_on` keeps the legacy full rule; `skill` installs only the on-demand skill.
    #[arg(long, value_enum, default_value_t = RuleMode::Hybrid)]
    pub(super) mode: RuleMode,
    /// Project directory for project scope (defaults to the working directory).
    #[arg(long)]
    pub(super) project_dir: Option<PathBuf>,
    /// Path to the dispatch script (auto-detected alongside the executable or in the source tree).
    #[arg(long)]
    pub(super) dispatch_script: Option<PathBuf>,
    #[arg(long)]
    pub(super) ui_mode: Option<String>,
    #[arg(long)]
    pub(super) web_model: Option<String>,
    /// Override the destination file.
    #[arg(long)]
    pub(super) output: Option<PathBuf>,
    /// Override the SKILL.md destination (required with --output in hybrid mode).
    #[arg(long)]
    pub(super) skill_output: Option<PathBuf>,
    /// Print the destination and rendered rule without writing.
    #[arg(long)]
    pub(super) dry_run: bool,
    /// Overwrite an existing Antigravity or Cursor rule.
    #[arg(long)]
    pub(super) force: bool,
}

#[derive(Clone, Copy, ValueEnum)]
pub(super) enum DoctorCliFormat {
    Text,
    Json,
}

#[derive(Args)]
pub(super) struct DoctorArgs {
    /// Local gemlatch gateway port.
    #[arg(long, default_value_t = 3006)]
    pub(super) port: u16,
    /// Local Chrome DevTools Protocol (CDP) port.
    #[arg(long, default_value_t = 9222)]
    pub(super) cdp_port: u16,
    /// Optional TOML file overriding built-in Gemini Web DOM selectors.
    #[arg(long)]
    pub(super) selectors: Option<PathBuf>,
    /// Output format on stdout.
    #[arg(long, value_enum, default_value_t = DoctorCliFormat::Text)]
    pub(super) format: DoctorCliFormat,
    /// Skip delegate and Chrome CDP checks (verify the Mode 1 gateway and tunnel).
    #[arg(long)]
    pub(super) skip_cdp: bool,
}

#[derive(Subcommand)]
pub(super) enum WorkspaceAction {
    /// Show the current gateway workspace root and filesystem mode.
    Get {
        #[arg(long, default_value_t = 3006)]
        port: u16,
    },
    /// Hot-switch the gateway workspace root when no task or write is active.
    Set {
        path: PathBuf,
        #[arg(long, default_value_t = 3006)]
        port: u16,
    },
}

#[derive(Clone, Copy, ValueEnum)]
pub(super) enum CliFormat {
    Json,
    Markdown,
}

#[derive(Args)]
pub(super) struct DelegateArgs {
    /// Path to a markdown/text task specification file.
    #[arg(long, conflicts_with = "prompt")]
    pub(super) task_file: Option<PathBuf>,
    /// Inline task prompt.
    #[arg(long, conflicts_with = "task_file")]
    pub(super) prompt: Option<String>,
    /// Repeatable task constraint.
    #[arg(long = "constraint")]
    pub(super) constraints: Vec<String>,
    /// Repeatable server-side acceptance command (executed on report_task_done; supports preset:<name>).
    #[arg(long = "acceptance")]
    pub(super) acceptance_commands: Vec<String>,
    /// Repeatable plain-text acceptance note (passed to Web as acceptance_criteria).
    #[arg(long = "acceptance-note")]
    pub(super) acceptance_criteria: Vec<String>,
    /// Working directory for acceptance commands (relative to workspace root, or absolute in unrestricted mode).
    #[arg(long)]
    pub(super) acceptance_cwd: Option<String>,
    /// Per-command timeout in seconds for acceptance commands (default 180, max 600).
    #[arg(long, default_value_t = DEFAULT_ACCEPTANCE_TIMEOUT_SEC)]
    pub(super) acceptance_timeout_sec: u64,
    /// Maximum report_task_done attempts before acceptance gate marks task failed (default 3, range 1..=10).
    #[arg(long, default_value_t = DEFAULT_MAX_ACCEPTANCE_RETRIES)]
    pub(super) max_acceptance_retries: u32,
    /// Task template injecting standardized instructions into get_pending_task.
    #[arg(long, value_enum)]
    pub(super) template: Option<TaskTemplate>,
    /// Repeatable workspace-relative context file hint.
    #[arg(long = "context-file")]
    pub(super) context_files: Vec<String>,
    /// Repeatable file to attach natively to Gemini Web via CDP.
    #[arg(long = "attach", value_name = "FILE")]
    pub(super) attachments: Vec<String>,
    /// Allow attaching files outside workspace/read-roots or sensitive filenames (protected control files remain blocked).
    #[arg(long)]
    pub(super) attach_any: bool,
    /// Create a clean, repository-external worktree from HEAD (or --base-ref).
    /// Local uncommitted changes are absent from this checkout.
    #[arg(long)]
    pub(super) isolate: bool,
    /// Commit or reference from which to create the isolated worktree.
    #[arg(long, requires = "isolate")]
    pub(super) base_ref: Option<String>,
    /// Export the isolated changes as a patch instead of committing them.
    #[arg(long, requires = "isolate")]
    pub(super) export_patch_only: bool,
    /// Deliver the isolated changes as a verified Git commit with this Conventional Commits title.
    #[arg(long, requires = "isolate", conflicts_with = "export_patch_only")]
    pub(super) commit_title: Option<String>,
    /// Let isolated verification commands share the original Cargo target directory.
    #[arg(long, requires = "isolate")]
    pub(super) share_cargo_target: bool,
    /// Run the complete delegation in a background worker and return its ID.
    #[arg(long)]
    pub(super) detach: bool,
    /// Allow parallel delegation. New recon and review tasks already use this mode. Writes require --isolate.
    #[arg(long, conflicts_with_all = ["serial", "force", "continue_chat"])]
    pub(super) concurrent: bool,
    /// Use an exclusive lease for a new single-task delegation.
    #[arg(long)]
    pub(super) serial: bool,
    /// Repeatable allowed workspace-relative safe_patch glob for this task.
    #[arg(long = "allow-write")]
    pub(super) allowed_write_globs: Vec<String>,
    /// Repeatable forbidden workspace-relative safe_patch glob for this task.
    #[arg(long = "forbid-write")]
    pub(super) forbidden_paths: Vec<String>,
    /// Optional review feedback for --continue rework rounds.
    #[arg(long)]
    pub(super) review_feedback: Option<String>,
    /// Local gemlatch gateway port.
    #[arg(long, default_value_t = 3006)]
    pub(super) port: u16,
    /// Local Chrome DevTools Protocol (CDP) port.
    #[arg(long, default_value_t = 9222)]
    pub(super) cdp_port: u16,
    /// Custom MCP App name to @-mention in a new Gemini Web chat (or GEMLATCH_MENTION env).
    #[arg(long)]
    pub(super) mention: Option<String>,
    /// Required Gemini Web UI mode (e.g. "task" or "chat"; or GEMLATCH_UI_MODE env). Fails closed if unmet.
    #[arg(long)]
    pub(super) ui_mode: Option<String>,
    /// Required Gemini Web model name(s), comma-separated or repeatable (e.g. "Helium,Pro"; or GEMLATCH_WEB_MODEL env). Fails closed if none match.
    #[arg(long = "web-model")]
    pub(super) web_models: Vec<String>,
    /// Task reasoning preset (auto, everyday requests Helium, deep requests Neon).
    #[arg(long = "task-reasoning", value_enum, conflicts_with = "web_models")]
    pub(super) task_reasoning: Option<TaskReasoning>,
    /// Start a fresh Gemini Web chat (default).
    #[arg(long, conflicts_with = "continue_chat")]
    pub(super) new_chat: bool,
    /// Reuse the previous Gemini Web chat tab and skip @-mention.
    #[arg(long = "continue", conflicts_with = "new_chat")]
    pub(super) continue_chat: bool,
    /// Attach to an already-open Gemini Web tab matching this gemini.google.com URL (implies --continue and skips @-mention).
    #[arg(long = "tab-url", conflicts_with = "new_chat")]
    pub(super) tab_url: Option<String>,
    /// Cancel any currently active task before submitting this one.
    #[arg(long)]
    pub(super) force: bool,
    /// Overall delegation timeout in seconds.
    #[arg(long, default_value_t = 600)]
    pub(super) timeout_sec: u64,
    /// After a completed task, safely delete this chat after the given delay (seconds).
    /// Only the exact conversation id recorded by this run is eligible; 0 disables.
    #[arg(long, default_value_t = 0)]
    pub(super) cleanup_after_sec: u64,
    /// Delete the new Gemini conversation just before closing its task-owned ego tab.
    #[arg(long, requires = "new_chat", conflicts_with_all = ["continue_chat", "tab_url", "cleanup_after_sec", "cross_review"])]
    pub(super) delete_chat_on_close: bool,
    /// Maximum seconds to wait for manual browser verification, within the task timeout.
    #[arg(long, default_value_t = 180)]
    pub(super) approval_timeout_sec: u64,
    /// Disable the one-time report_task_done reminder for write tasks.
    #[arg(long)]
    pub(super) no_nudge: bool,
    /// Opt into parsing a matching-task_id GEMLATCH_DONE text sentinel as fallback (blocked when acceptance_commands are configured).
    #[arg(long)]
    pub(super) allow_text_sentinel: bool,
    /// Output format on stdout.
    #[arg(long, value_enum, default_value_t = CliFormat::Json)]
    pub(super) format: CliFormat,
    /// Optional TOML file overriding built-in Gemini Web DOM selectors.
    #[arg(long)]
    pub(super) selectors: Option<PathBuf>,
    /// Optional target workspace directory; auto-switches gateway before delegating if different.
    #[arg(long)]
    pub(super) workspace: Option<PathBuf>,
    /// Optional path overriding full report JSON output (defaults to .mcp-trash/reports/<task_id>.json).
    #[arg(long)]
    pub(super) report_path: Option<PathBuf>,
    /// UTF-8 bytes including the newline. Minimum 40, or 112 with --detach.
    #[arg(long, default_value_t = MAX_COMPACT_REPORT_BYTES)]
    pub(super) max_stdout_bytes: usize,
    /// Run a second independent read-only Gemini Web session to cross-review changes.
    #[arg(long)]
    pub(super) cross_review: bool,
    /// Candidate model(s) for cross-review session (defaults to --web-model).
    #[arg(long = "review-model")]
    pub(super) review_models: Vec<String>,
    /// Timeout in seconds for cross-review session (default 300).
    #[arg(long, default_value_t = 300)]
    pub(super) review_timeout_sec: u64,
    /// Exit with code 14 if cross-review finds BLOCKER or CHANGES_REQUESTED.
    #[arg(long)]
    pub(super) fail_on_review_blocker: bool,
}

impl DelegateArgs {
    pub(super) fn allows_concurrent(&self) -> bool {
        self.concurrent
            || (!self.serial
                && !self.force
                && !self.continue_chat
                && self.tab_url.is_none()
                && self.template.is_some_and(TaskTemplate::is_read_only))
    }
}

#[derive(Args)]
pub(super) struct DelegateBatchArgs {
    /// Path to JSON batch manifest file.
    #[arg(long, required_unless_present = "resume", conflicts_with = "resume")]
    pub(super) batch_file: Option<PathBuf>,
    /// Resume an existing batch from its persisted gateway checkpoint.
    #[arg(long, conflicts_with = "batch_file")]
    pub(super) resume: Option<String>,
    /// Maximum number of concurrent workers (1..=8, default 1).
    #[arg(long)]
    pub(super) max_parallel: Option<usize>,
    /// Commit or reference from which to pin the shared base_head for isolated tasks.
    #[arg(long)]
    pub(super) base_ref: Option<String>,
    /// Export isolated task changes as patches instead of committing them.
    #[arg(long)]
    pub(super) export_patch_only: bool,
    /// Let isolated verification commands share the original Cargo target directory.
    #[arg(long)]
    pub(super) share_cargo_target: bool,
    /// Local gemlatch gateway port.
    #[arg(long, default_value_t = 3006)]
    pub(super) port: u16,
    /// Local Chrome DevTools Protocol (CDP) port.
    #[arg(long, default_value_t = 9222)]
    pub(super) cdp_port: u16,
    /// Custom MCP App name to @-mention in a new Gemini Web chat (or GEMLATCH_MENTION env).
    #[arg(long)]
    pub(super) mention: Option<String>,
    /// Default Gemini Web UI mode (or GEMLATCH_UI_MODE env).
    #[arg(long)]
    pub(super) ui_mode: Option<String>,
    /// Default candidate Gemini Web model(s), comma-separated or repeatable (or GEMLATCH_WEB_MODEL env).
    #[arg(long = "web-model")]
    pub(super) web_models: Vec<String>,
    /// Default Task reasoning preset. For Helium, use --web-model Helium or a manifest web_model.
    #[arg(long = "task-reasoning", value_enum, conflicts_with = "web_models")]
    pub(super) task_reasoning: Option<TaskReasoning>,
    /// Stop queue on general task failure (blocking errors always abort).
    #[arg(long)]
    pub(super) stop_on_error: bool,
    /// UTF-8 bytes including the newline. Minimum 40.
    #[arg(long, default_value_t = MAX_COMPACT_REPORT_BYTES)]
    pub(super) max_stdout_bytes: usize,
    /// Optional path overriding full batch report JSON output.
    #[arg(long)]
    pub(super) report_path: Option<PathBuf>,
    /// Output format on stdout.
    #[arg(long, value_enum, default_value_t = CliFormat::Json)]
    pub(super) format: CliFormat,
    /// Optional TOML file overriding built-in Gemini Web DOM selectors.
    #[arg(long)]
    pub(super) selectors: Option<PathBuf>,
}

#[derive(Subcommand)]
pub(super) enum TaskAction {
    /// Show last observed Gemini quota information without opening the browser.
    Quota {
        #[arg(long, default_value_t = 3006)]
        port: u16,
        /// Refresh and read an already open Usage Limits page in this agent-owned ego space.
        #[arg(long)]
        ego_space: Option<String>,
        #[arg(long, requires = "ego_space")]
        target_id: Option<String>,
    },
    /// Probe Chrome CDP connection, Gemini tab, login status and DOM selectors.
    ProbeCdp {
        #[arg(long, default_value_t = 9222)]
        cdp_port: u16,
        #[arg(long)]
        selectors: Option<PathBuf>,
    },
    /// List the selected model and the model menu options on an open Gemini tab.
    Models {
        #[arg(long, default_value_t = 9222)]
        cdp_port: u16,
        #[arg(long)]
        tab_url: Option<String>,
        #[arg(long)]
        selectors: Option<PathBuf>,
    },
    /// List active and recent tasks as JSON.
    List {
        #[arg(long, default_value_t = 3006)]
        port: u16,
    },
    /// Inspect status and MCP heartbeat for a task (or the latest task).
    Status {
        #[arg(long, default_value_t = 3006)]
        port: u16,
        task_id: Option<String>,
    },
    /// Queue an instruction for the original task. Delivery occurs when the worker next fetches it.
    Append {
        #[arg(long, default_value_t = 3006)]
        port: u16,
        task_id: String,
        #[arg(long)]
        instruction: String,
    },
    /// Write a side-by-side comparison or overlay of two screenshots as PNG.
    CompareImages {
        #[arg(long)]
        reference: PathBuf,
        #[arg(long)]
        actual: PathBuf,
        #[arg(long)]
        output: PathBuf,
        /// Actual image opacity as a percentage. Omit to place images side by side.
        #[arg(long, value_parser = clap::value_parser!(u8).range(0..=100))]
        overlay: Option<u8>,
    },
    /// Run approved build and capture presets and request Gemini review on the original task.
    VisualCheck {
        task_id: String,
        #[arg(long, default_value_t = 3006)]
        port: u16,
        #[arg(long)]
        allowlist: PathBuf,
        /// Ordered allowlist preset names for build, launch and capture.
        #[arg(long, required = true)]
        preset: Vec<String>,
        #[arg(long)]
        reference: PathBuf,
        #[arg(long)]
        actual: PathBuf,
        #[arg(long)]
        output: PathBuf,
        /// Prepare native attachments without appending a request to the original task.
        #[arg(long)]
        native_only: bool,
    },
    /// Cancel an active task.
    Cancel {
        #[arg(long, default_value_t = 3006)]
        port: u16,
        task_id: String,
        #[arg(long)]
        abort_inflight: bool,
    },
    /// Inspect status of a batch checkpoint (or list all batch checkpoints).
    BatchStatus {
        #[arg(long, default_value_t = 3006)]
        port: u16,
        batch_id: Option<String>,
        /// Show counts by status without prompts or individual task reports.
        #[arg(long)]
        summary: bool,
    },
    /// Submit a batch manifest to the persistent local gateway queue.
    BatchSubmit {
        #[arg(long, default_value_t = 3006)]
        port: u16,
        #[arg(long, default_value_t = 9222)]
        cdp_port: u16,
        #[arg(long)]
        batch_file: PathBuf,
        #[arg(long)]
        idempotency_key: Option<String>,
        #[arg(long, default_value_t = 0, allow_hyphen_values = true)]
        priority: i32,
    },
    /// Pause queued work after the batch’s current tasks finish.
    BatchPause {
        #[arg(long, default_value_t = 3006)]
        port: u16,
        batch_id: String,
    },
    /// Put a manually paused batch back in the queue.
    BatchResume {
        #[arg(long, default_value_t = 3006)]
        port: u16,
        batch_id: String,
    },
    /// Set the priority of a waiting batch. Higher values run earlier.
    BatchPriority {
        #[arg(long, default_value_t = 3006)]
        port: u16,
        batch_id: String,
        #[arg(long, allow_hyphen_values = true)]
        priority: i32,
    },
    /// Verify a delivered Git patch and queue the original tab for cleanup.
    RegisterPatch {
        task_id: String,
        #[arg(long, default_value_t = 3006)]
        port: u16,
        #[arg(long)]
        patch: PathBuf,
        #[arg(long)]
        base_tree: String,
        #[arg(long)]
        result_tree: String,
    },
    /// Apply an explicitly authorized decision to one waiting Gemini card.
    Approval {
        task_id: String,
        #[arg(long, default_value_t = 3006)]
        port: u16,
        #[arg(
            long,
            conflicts_with = "deny",
            required_unless_present = "deny",
            value_name = "CARD_ID"
        )]
        allow_once: Option<String>,
        #[arg(
            long,
            conflicts_with = "allow_once",
            required_unless_present = "allow_once",
            value_name = "CARD_ID"
        )]
        deny: Option<String>,
    },
    /// Run or retrieve the first acceptance attempt on an idle recovered task.
    ResumeAcceptance {
        task_id: String,
        #[arg(long, default_value_t = 3006)]
        port: u16,
        /// Completion evidence from the original conversation.
        #[arg(long)]
        summary: String,
    },
    /// Locate the original Gemini message and confirm its receipt by task ID.
    RecoverReceipt {
        #[arg(long, default_value_t = 3006)]
        port: u16,
        #[arg(long, default_value_t = 9222)]
        cdp_port: u16,
        #[arg(long)]
        ego_space: Option<String>,
        #[arg(long)]
        selectors: Option<PathBuf>,
        task_id: String,
    },
    /// Stream task activity as newline-delimited JSON until completion.
    Watch {
        #[arg(long, default_value_t = 3006)]
        port: u16,
        /// Also read the original Gemini tab without opening or focusing a page.
        #[arg(long)]
        live_tab: bool,
        /// Read Gemini notifications from the original tab and Windows Notification Center.
        #[arg(long, requires = "live_tab")]
        browser_notifications: bool,
        task_id: String,
    },
    /// POST task completion, interruption and rate-limit events to a loopback listener.
    Notify {
        #[arg(long, default_value_t = 3006)]
        port: u16,
        #[arg(long)]
        callback: String,
        task_id: String,
    },
    /// Request Windows notification access from the packaged GemLatch CLI.
    NotificationAccess,
    /// Cancel active tasks belonging to a batch and mark its checkpoint cancelled.
    BatchCancel {
        #[arg(long, default_value_t = 3006)]
        port: u16,
        batch_id: String,
        #[arg(long)]
        abort_inflight: bool,
    },
    /// Submit a task directly to the local task bus without driving Chrome.
    Submit {
        #[arg(long, default_value_t = 3006)]
        port: u16,
        #[arg(long, conflicts_with = "prompt")]
        task_file: Option<PathBuf>,
        #[arg(long, conflicts_with = "task_file")]
        prompt: Option<String>,
        #[arg(long = "constraint")]
        constraints: Vec<String>,
        #[arg(long = "acceptance")]
        acceptance_commands: Vec<String>,
        #[arg(long = "acceptance-note")]
        acceptance_criteria: Vec<String>,
        #[arg(long)]
        acceptance_cwd: Option<String>,
        #[arg(long, default_value_t = DEFAULT_ACCEPTANCE_TIMEOUT_SEC)]
        acceptance_timeout_sec: u64,
        #[arg(long, default_value_t = DEFAULT_MAX_ACCEPTANCE_RETRIES)]
        max_acceptance_retries: u32,
        #[arg(long, value_enum)]
        template: Option<TaskTemplate>,
        #[arg(long = "context-file")]
        context_files: Vec<String>,
        #[arg(long)]
        review_feedback: Option<String>,
        #[arg(long)]
        force: bool,
    },
}

// Let an explicitly empty root reach run(), which reports it with exit(1)
// instead of clap's default PathBuf parser rejecting it with exit(2).
fn parse_root(value: &str) -> Result<PathBuf, std::convert::Infallible> {
    Ok(PathBuf::from(value))
}

pub(super) fn resolve_prompt(
    task_file: Option<PathBuf>,
    prompt: Option<String>,
) -> AppResult<String> {
    if let Some(path) = task_file {
        return Ok(String::from_utf8(gemlatch::budgets::read_file(
            &path,
            gemlatch::budgets::TASK_INPUT_BYTES,
        )?)?);
    }
    if let Some(text) = prompt {
        gemlatch::budgets::check_bytes(text.len(), gemlatch::budgets::TASK_INPUT_BYTES, "prompt")?;
        return Ok(text);
    }
    Err(io::Error::other("either --task-file or --prompt must be provided").into())
}
