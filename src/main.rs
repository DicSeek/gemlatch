use std::io;
use std::net::{Ipv4Addr, SocketAddr};
use std::path::{Path, PathBuf};
use std::sync::Arc;

use clap::Parser;
use gemlatch::delegate::{
    BatchCliOptions, DelegateError, DelegateErrorKind, DelegateOptions, DoctorFormat,
    DoctorOptions, OutputFormat, TaskSubmitOptions, emit_error_json, parse_web_model_candidates,
    run_batch_cancel, run_batch_status, run_delegate, run_delegate_batch, run_delegate_worker,
    run_doctor, run_probe_cdp, run_task_cancel, run_task_models, run_task_status, run_task_submit,
    run_wait, run_workspace_get, run_workspace_set,
};
use gemlatch::exec::AllowlistExecutor;
use gemlatch::guard::ExecutionGuard;
use gemlatch::install_rule::{InstallRuleOptions, run_install_rule};
use gemlatch::tools::{AgentTools, McpServer, ToolOptions, tool_definitions_with_options};
use tokio_util::sync::CancellationToken;

#[path = "main/auth.rs"]
mod auth;
#[path = "main/browser.rs"]
mod browser;
#[path = "main/cli.rs"]
mod cli;
#[path = "main/managed.rs"]
mod managed;
#[path = "main/server.rs"]
mod server;
#[cfg(test)]
#[path = "main/tests.rs"]
mod tests;
#[path = "main/visual.rs"]
mod visual;

use auth::*;
use cli::*;
use server::*;

type AppResult<T> = Result<T, Box<dyn std::error::Error + Send + Sync>>;
const KEY_LENGTH: usize = 43;
const MAX_MCP_BODY_BYTES: usize = 16 * 1024 * 1024;

async fn run_chat_delete(args: ChatDeleteArgs) -> i32 {
    let raw = match (args.chat_id, args.url) {
        (Some(id), _) => id,
        (None, Some(url)) => match gemlatch::chat_cleanup::parse_chat_id_from_url(&url) {
            Some(id) => id,
            None => {
                println!(
                    "{}",
                    serde_json::json!({
                        "ok": false,
                        "deleted": false,
                        "reason": "invalid_url",
                        "detail": "expected https://gemini.google.com/app/<id>"
                    })
                );
                return 1;
            }
        },
        (None, None) => {
            println!(
                "{}",
                serde_json::json!({
                    "ok": false,
                    "deleted": false,
                    "reason": "missing_chat_id",
                    "detail": "pass --chat-id <id> or --url <gemini chat url>"
                })
            );
            return 1;
        }
    };
    let chat_id = raw.trim().to_owned();
    if !gemlatch::chat_cleanup::is_valid_chat_id(&chat_id) {
        println!(
            "{}",
            serde_json::json!({
                "ok": false,
                "deleted": false,
                "chat_id": chat_id,
                "reason": "invalid_chat_id",
                "detail": "expected the /app/<id> path segment"
            })
        );
        return 1;
    }
    if !args.force {
        match gemlatch::chat_cleanup::gateway_has_no_active_tasks(args.port).await {
            Ok(true) => {}
            Ok(false) => {
                println!(
                    "{}",
                    serde_json::json!({
                        "ok": false,
                        "deleted": false,
                        "chat_id": chat_id,
                        "reason": "active_task",
                        "detail": "another delegate task is active; pass --force to override"
                    })
                );
                return 1;
            }
            Err(err) => {
                println!(
                    "{}",
                    serde_json::json!({
                        "ok": false,
                        "deleted": false,
                        "chat_id": chat_id,
                        "reason": "gateway_unavailable",
                        "detail": format!("{err}; pass --force to override")
                    })
                );
                return 1;
            }
        }
    }
    let options = gemlatch::chat_cleanup::DeleteChatOptions {
        reset_tab_id: args.reset_tab_id,
    };
    match gemlatch::chat_cleanup::delete_chat(args.cdp_port, &chat_id, options).await {
        Ok(result) => {
            println!("{}", gemlatch::chat_cleanup::result_json(&result));
            if result.deleted { 0 } else { 1 }
        }
        Err(err) => {
            println!(
                "{}",
                serde_json::json!({
                    "ok": false,
                    "deleted": false,
                    "chat_id": chat_id,
                    "reason": "delete_failed",
                    "detail": err
                })
            );
            1
        }
    }
}

fn normalize_key_path(path: &Path) -> PathBuf {
    let resolved = std::fs::canonicalize(path).unwrap_or_else(|_| {
        if let (Some(parent), Some(name)) = (path.parent(), path.file_name())
            && let Ok(canon_parent) = std::fs::canonicalize(parent)
        {
            return canon_parent.join(name);
        }
        std::path::absolute(path).unwrap_or_else(|_| path.to_path_buf())
    });
    gemlatch::sandbox::strip_verbatim_prefix(&resolved)
}

fn same_key_path(a: &Path, b: &Path) -> bool {
    let a = normalize_key_path(a);
    let b = normalize_key_path(b);
    #[cfg(windows)]
    {
        a.to_string_lossy()
            .eq_ignore_ascii_case(&b.to_string_lossy())
    }
    #[cfg(not(windows))]
    {
        a == b
    }
}

fn ensure_path_outside_root(root: &Path, target: &Path) -> AppResult<()> {
    if target.exists() {
        AllowlistExecutor::ensure_outside_root(root, target)?;
        return Ok(());
    }
    for ancestor in target.ancestors().skip(1) {
        if ancestor.exists() {
            AllowlistExecutor::ensure_outside_root(root, ancestor)?;
            return Ok(());
        }
    }
    Ok(())
}

async fn run(cli: Cli) -> AppResult<()> {
    if !(1..=gemlatch::task_bus::MAX_CONCURRENT_TASKS).contains(&cli.max_global_workers) {
        return Err(io::Error::other(format!(
            "--max-global-workers must be between 1 and {}",
            gemlatch::task_bus::MAX_CONCURRENT_TASKS
        ))
        .into());
    }
    if cli.enable_web_lead && !cli.enable_delegate {
        return Err(io::Error::other("--enable-web-lead requires --enable-delegate").into());
    }
    let root = match cli.root {
        Some(path) => {
            if path.as_os_str().is_empty() || !path.is_dir() {
                return Err(
                    io::Error::other("--root must be a non-empty existing directory").into(),
                );
            }
            path
        }
        None if cli.unrestricted_fs => std::env::current_dir()?,
        None => {
            return Err(io::Error::other("--root must be a non-empty existing directory").into());
        }
    };
    if !matches!(cli.host.as_str(), "127.0.0.1" | "localhost") {
        return Err(io::Error::other("--host must be exactly 127.0.0.1 or localhost").into());
    }
    let exe_dir = std::env::current_exe()?
        .parent()
        .ok_or_else(|| io::Error::other("executable has no parent directory"))?
        .to_path_buf();
    let allowlist = std::fs::canonicalize(match cli.allowlist {
        Some(path) => path,
        None => exe_dir.join("allowlist.toml"),
    })?;
    let key_file = std::path::absolute(match cli.key_file {
        Some(path) => path,
        None => exe_dir.join("secret.key"),
    })?;
    let lead_key_file = std::path::absolute(match cli.lead_key_file {
        Some(path) => path,
        None => key_file.parent().unwrap_or(&exe_dir).join("lead.key"),
    })?;
    if cli.enable_web_lead || cli.rotate_lead_key {
        if same_key_path(&lead_key_file, &key_file) {
            return Err(io::Error::other(
                "--lead-key-file must not point to the same path as --key-file",
            )
            .into());
        }
        if !cli.unrestricted_fs {
            ensure_path_outside_root(&root, &lead_key_file)?;
        }
    }
    let cli_read_roots = cli
        .read_roots
        .iter()
        .map(|raw| parse_read_root_arg(raw))
        .collect::<Result<Vec<_>, _>>()
        .map_err(io::Error::other)?;
    let mut protected_paths = vec![allowlist.clone(), key_file.clone(), lead_key_file.clone()];
    for base in [&allowlist, &key_file, &lead_key_file] {
        if let Some(parent) = base.parent() {
            protected_paths.push(parent.join("current-mcp-url.txt"));
            protected_paths.push(parent.join("current-lead-mcp-url.txt"));
            protected_paths.push(parent.join(".runtime"));
        }
    }
    // Safe-by-default: shell_exec, delegate, read_image, and unrestricted_fs are on only when allowlist or CLI opts in.
    let tools = AgentTools::new_with_read_options(
        &root,
        &allowlist,
        cli.unrestricted_fs,
        protected_paths.clone(),
        cli_read_roots.clone(),
        cli.allow_broad_read_root,
    )?;
    let unrestricted_fs = tools.is_unrestricted();
    let allow_shell_exec = tools.allow_shell_exec() || cli.enable_shell_exec;
    let enable_delegate = tools.enable_delegate() || cli.enable_delegate;
    let allow_read_image = tools.allow_read_image() || cli.enable_read_image;
    let tools = tools
        .with_shell_exec(allow_shell_exec)
        .with_read_image(allow_read_image)
        .with_delegate(enable_delegate)?;
    let tool_options = ToolOptions {
        allow_shell_exec,
        enable_delegate,
        allow_read_image,
    };
    let listener = tokio::net::TcpListener::bind((Ipv4Addr::LOCALHOST, cli.port)).await?;
    let address = listener.local_addr()?;
    let key = load_key(&key_file, cli.rotate_key)?;
    let mut redaction_keys = vec![key.as_str().to_owned()];
    let lead_key = if cli.enable_web_lead {
        let lead = load_key(&lead_key_file, cli.rotate_lead_key)?;
        if lead.matches(key.as_str()) {
            return Err(
                io::Error::other("lead.key must not have the same value as secret.key").into(),
            );
        }
        redaction_keys.push(lead.as_str().to_owned());
        Some(lead)
    } else if cli.rotate_lead_key {
        let rotated = load_key(&lead_key_file, true)?;
        if rotated.matches(key.as_str()) {
            return Err(io::Error::other(
                "rotated lead.key must not have the same value as secret.key",
            )
            .into());
        }
        redaction_keys.push(rotated.as_str().to_owned());
        None
    } else {
        None
    };
    let redaction_refs: Vec<&str> = redaction_keys.iter().map(String::as_str).collect();
    let tools = tools.with_redaction_secrets(cli.no_redact, &redaction_refs)?;
    let runtime = if enable_delegate {
        let parent = allowlist.parent().expect("absolute allowlist path");
        Some(Arc::new(gemlatch::runtime_state::RuntimeState::open(
            parent,
            address.port(),
        )?))
    } else {
        None
    };
    let tools = if let Some(runtime) = &runtime {
        tools.with_global_task_store(runtime.tasks_path())?
    } else {
        tools
    };
    let shutdown = CancellationToken::new();
    let guard = ExecutionGuard::new();
    let shared_tools = Arc::new(std::sync::RwLock::new(Arc::new(tools)));
    let task_tools = Arc::new(std::sync::RwLock::new(std::collections::HashMap::new()));
    let workspace_lock = gemlatch::runtime_state::WorkspaceLock::acquire(
        shared_tools.read().expect("tools").root(),
    )?;
    let manager = Arc::new(WorkspaceManager {
        workspace_lock: std::sync::Mutex::new(std::collections::HashMap::from([(
            shared_tools.read().expect("tools").root().to_path_buf(),
            workspace_lock,
        )])),
        current: shared_tools.clone(),
        task_tools: task_tools.clone(),
        submit_lock: tokio::sync::Mutex::new(()),
        switch_lock: tokio::sync::Mutex::new(()),
        allowlist_path: allowlist,
        key_file_path: key_file,
        lead_key_file_path: lead_key_file,
        allow_shell_exec,
        enable_delegate,
        enable_web_lead: cli.enable_web_lead,
        max_global_workers: cli.max_global_workers,
        allow_read_image,
        unrestricted_fs,
        protected_paths,
        cli_read_roots,
        allow_broad_read_root: cli.allow_broad_read_root,
        no_redact: cli.no_redact,
        redaction_keys,
        runtime,
    });
    let server =
        McpServer::from_shared_with_registry(shared_tools, task_tools, guard.clone(), tool_options)
            .with_local_port(address.port());
    manager.resume_managed_workspace().await?;
    manager.monitor_managed_tasks(guard.clone(), shutdown.clone());
    // Self-heal a task space left agent-owned by a crashed gateway; runs after
    // managed-task recovery so resumed tasks keep the space they hold.
    gemlatch::ego_release::spawn_startup_check(address.port());
    let router = app(
        server,
        manager,
        key,
        lead_key,
        address.port(),
        shutdown.clone(),
    );
    if unrestricted_fs {
        eprintln!(
            "WARNING: gemlatch --unrestricted-fs is ENABLED (absolute/cross-directory filesystem access; allowlist.toml and secret.key remain protected)"
        );
    }
    eprintln!(
        "gemlatch listening on {address}; tools={}; shell_exec={}; delegate={}; fs_mode={}; stateless Streamable HTTP; private path redacted",
        tool_definitions_with_options(tool_options).len(),
        if allow_shell_exec {
            "enabled"
        } else {
            "disabled"
        },
        if enable_delegate {
            "enabled"
        } else {
            "disabled"
        },
        if unrestricted_fs {
            "unrestricted"
        } else {
            "sandbox"
        },
    );
    axum::serve(
        listener,
        router.into_make_service_with_connect_info::<SocketAddr>(),
    )
    .with_graceful_shutdown(async move {
        let _ = tokio::signal::ctrl_c().await;
        guard.cancel_all();
        shutdown.cancel();
    })
    .await?;
    Ok(())
}

#[cfg(windows)]
fn main() {
    // Delegation and cross-review can exceed Windows' default entry stack.
    match std::thread::Builder::new()
        .name("gemlatch".into())
        .stack_size(4 * 1024 * 1024)
        .spawn(run_main)
    {
        Ok(thread) => {
            if thread.join().is_err() {
                std::process::exit(1);
            }
        }
        Err(error) => {
            eprintln!("could not start GemLatch: {error}");
            std::process::exit(1);
        }
    }
}

#[cfg(not(windows))]
fn main() {
    run_main();
}

#[tokio::main]
async fn run_main() {
    let cli = Cli::parse();
    match cli.command {
        Some(Commands::Browser {
            instance_dir,
            action,
        }) => {
            let Some(instance_dir) = instance_dir else {
                eprintln!("gemlatch browser: --instance-dir is required");
                std::process::exit(2);
            };
            if let Err(error) = browser::run(&instance_dir, action).await {
                eprintln!("gemlatch browser: {error}");
                std::process::exit(1);
            }
        }
        Some(Commands::Wait {
            task_id,
            port,
            timeout,
            format,
        }) => {
            let format = match format {
                CliFormat::Json => OutputFormat::Json,
                CliFormat::Markdown => OutputFormat::Markdown,
            };
            std::process::exit(run_wait(port, &task_id, timeout, format).await);
        }
        Some(Commands::DelegateWorker { task_id }) => {
            #[cfg(windows)]
            {
                // A detached cross-review exceeds the Windows entry stack in a debug build.
                let runtime = tokio::runtime::Handle::current();
                let result = std::thread::Builder::new()
                    .stack_size(4 * 1024 * 1024)
                    .spawn(move || runtime.block_on(run_delegate_worker(&task_id)));
                let code = match result {
                    Ok(worker) => worker.join().unwrap_or(1),
                    Err(error) => {
                        eprintln!("could not start delegate worker thread: {error}");
                        1
                    }
                };
                std::process::exit(code);
            }
            #[cfg(not(windows))]
            std::process::exit(Box::pin(run_delegate_worker(&task_id)).await);
        }
        Some(Commands::Delegate(args)) => {
            let args = *args;
            if args.delete_chat_on_close && !args.new_chat {
                eprintln!("--delete-chat-on-close requires an explicit --new-chat");
                std::process::exit(2);
            }
            let allow_concurrent = args.allows_concurrent();
            let format = match args.format {
                CliFormat::Json => OutputFormat::Json,
                CliFormat::Markdown => OutputFormat::Markdown,
            };
            let prompt = match resolve_prompt(args.task_file, args.prompt) {
                Ok(p) => p,
                Err(error) => {
                    let err = DelegateError::new(DelegateErrorKind::LocalError, error.to_string());
                    eprintln!("gemlatch delegate: {}", err.message);
                    if format == OutputFormat::Json {
                        let detail = emit_error_json(&err);
                        if detail.len() < args.max_stdout_bytes {
                            println!("{detail}");
                        } else if args.max_stdout_bytes >= 40 {
                            println!("{{\"exit_code\":1,\"truncated\":true}}");
                        }
                    }
                    std::process::exit(1);
                }
            };
            let mention = args
                .mention
                .or_else(|| std::env::var("GEMLATCH_MENTION").ok());
            let ui_mode = args
                .ui_mode
                .or_else(|| std::env::var("GEMLATCH_UI_MODE").ok())
                .map(|s| s.trim().to_owned())
                .filter(|s| !s.is_empty());
            let web_model_candidates = parse_web_model_candidates(&args.web_models);
            let ui_mode = if args.task_reasoning.is_some() {
                Some("task".to_owned())
            } else {
                ui_mode
            };
            let review_model_candidates = parse_web_model_candidates(&args.review_models);
            if args.isolate {
                eprintln!(
                    "gemlatch isolate: the checkout uses {}; it excludes uncommitted workspace changes.",
                    args.base_ref.as_deref().unwrap_or("HEAD")
                );
            }
            let managed = (args.isolate || args.detach || args.delete_chat_on_close).then(|| {
                gemlatch::runtime_state::ManagedTaskRequest {
                    isolate: args.isolate,
                    base_ref: args.base_ref,
                    export_patch_only: args.export_patch_only,
                    commit_title: args.commit_title,
                    share_cargo_target: args.share_cargo_target,
                    timeout_sec: args
                        .timeout_sec
                        .saturating_add(if args.cross_review {
                            args.review_timeout_sec
                        } else {
                            0
                        })
                        .saturating_add(60),
                    worker_pid: (!args.detach).then(std::process::id),
                }
            });
            let launch_stagger_ms = if args.concurrent {
                std::env::var("GEMLATCH_SWARM_STAGGER_MS")
                    .ok()
                    .and_then(|v| v.parse().ok())
                    .unwrap_or(2000)
            } else {
                0
            };
            let code = Box::pin(run_delegate(DelegateOptions {
                prompt,
                constraints: args.constraints,
                acceptance_criteria: args.acceptance_criteria,
                acceptance_commands: args.acceptance_commands,
                acceptance_cwd: args.acceptance_cwd,
                acceptance_timeout_sec: args.acceptance_timeout_sec,
                max_acceptance_retries: args.max_acceptance_retries,
                template: args.template,
                context_files: args.context_files,
                auto_context: false,
                attachments: args.attachments,
                attach_any: args.attach_any,
                review_feedback: args.review_feedback,
                port: args.port,
                cdp_port: args.cdp_port,
                mention,
                ui_mode,
                model_source: None,
                task_reasoning: args.task_reasoning,
                web_model_candidates,
                continue_chat: args.continue_chat || args.tab_url.is_some(),
                tab_url: args.tab_url,
                force: args.force,
                timeout_sec: args.timeout_sec,
                approval_timeout_sec: args.approval_timeout_sec,
                nudge_once: !args.no_nudge,
                allow_text_sentinel: args.allow_text_sentinel,
                format,
                selectors_path: args.selectors,
                workspace: args.workspace,
                report_path: args.report_path,
                max_stdout_bytes: args.max_stdout_bytes,
                cross_review: args.cross_review,
                review_model_candidates,
                review_timeout_sec: args.review_timeout_sec,
                fail_on_review_blocker: args.fail_on_review_blocker,
                persist_session: true,
                cleanup_after_sec: args.cleanup_after_sec,
                delete_chat_on_close: args.delete_chat_on_close,
                batch_id: None,
                batch_index: None,
                managed,
                detach: args.detach,
                allowed_write_globs: args.allowed_write_globs,
                forbidden_paths: args.forbidden_paths,
                lease_owner: None,
                allow_concurrent,
                require_task_id: allow_concurrent,
                base_head: None,
                launch_stagger_ms,
                cancel_token: None,
                dispatch_paused: None,
            }))
            .await;
            std::process::exit(code);
        }
        Some(Commands::DelegateBatch(args)) => {
            let format = match args.format {
                CliFormat::Json => OutputFormat::Json,
                CliFormat::Markdown => OutputFormat::Markdown,
            };
            let mention = args
                .mention
                .or_else(|| std::env::var("GEMLATCH_MENTION").ok());
            let web_model_candidates = parse_web_model_candidates(&args.web_models);
            let code = Box::pin(run_delegate_batch(BatchCliOptions {
                batch_file: args.batch_file,
                resume: args.resume,
                max_parallel: args.max_parallel,
                base_ref: args.base_ref,
                export_patch_only: args.export_patch_only,
                share_cargo_target: args.share_cargo_target,
                port: args.port,
                cdp_port: args.cdp_port,
                mention,
                ui_mode: args.ui_mode,
                task_reasoning: args.task_reasoning,
                web_model_candidates,
                stop_on_error: args.stop_on_error,
                max_stdout_bytes: args.max_stdout_bytes,
                report_path: args.report_path,
                format,
                selectors_path: args.selectors,
            }))
            .await;
            std::process::exit(code);
        }
        Some(Commands::Workspace { action }) => {
            let code = match action {
                WorkspaceAction::Get { port } => run_workspace_get(port).await,
                WorkspaceAction::Set { path, port } => run_workspace_set(port, &path).await,
            };
            std::process::exit(code);
        }
        Some(Commands::Doctor(args)) => {
            let format = match args.format {
                DoctorCliFormat::Text => DoctorFormat::Text,
                DoctorCliFormat::Json => DoctorFormat::Json,
            };
            let code = Box::pin(run_doctor(DoctorOptions {
                port: args.port,
                cdp_port: args.cdp_port,
                selectors_path: args.selectors,
                format,
                skip_cdp: args.skip_cdp,
            }))
            .await;
            std::process::exit(code);
        }
        Some(Commands::Chat { action }) => match action {
            ChatAction::Delete(args) => std::process::exit(run_chat_delete(args).await),
        },
        Some(Commands::CleanupChat(args)) => {
            let code = gemlatch::chat_cleanup::run_cleanup_worker(
                &args.chat_id,
                args.delay_sec,
                args.cdp_port,
                args.port,
                args.reset_tab_id.as_deref(),
                args.session_file.as_deref(),
                args.session_mtime_secs,
                args.log_file.as_deref(),
            )
            .await;
            std::process::exit(code);
        }
        Some(Commands::InstallRule(args)) => {
            let code = run_install_rule(InstallRuleOptions {
                agent: args.agent,
                mention: args.mention,
                lang: args.lang,
                scope: args.scope,
                mode: args.mode,
                project_dir: args.project_dir,
                dispatch_script: args.dispatch_script,
                ui_mode: args.ui_mode,
                web_model: args.web_model,
                output: args.output,
                skill_output: args.skill_output,
                dry_run: args.dry_run,
                force: args.force,
            });
            std::process::exit(code);
        }
        Some(Commands::EgoRelease(args)) => {
            if args.slots {
                match gemlatch::ego_release::page_slots::status(args.port, args.probe).await {
                    Ok(slots) => println!("{}", serde_json::json!({ "slots": slots })),
                    Err(error) => {
                        eprintln!("ego slot listing failed: {error}");
                        std::process::exit(1);
                    }
                }
                return;
            }
            if let Some(task_id) = args.close_task {
                match gemlatch::ego_release::recover_task_page(args.port, &task_id).await {
                    Ok(outcome) => {
                        let absent =
                            gemlatch::ego_release::page_slots::reconcile_slot(args.port, &task_id)
                                .await
                                .ok();
                        println!(
                            "{}",
                            serde_json::json!({"task_id":task_id,"outcome":outcome,"slot_absent":absent})
                        );
                    }
                    Err(error) => {
                        eprintln!("ego task page review failed: {error}");
                        std::process::exit(1);
                    }
                }
                return;
            }
            if let Some(task_id) = args.slot {
                match gemlatch::ego_release::page_slots::reconcile_slot(args.port, &task_id).await {
                    Ok(absent) => println!(
                        "{}",
                        serde_json::json!({"task_id":task_id,"slot_absent":absent})
                    ),
                    Err(error) => {
                        eprintln!("ego slot review failed: {error}");
                        std::process::exit(1);
                    }
                }
                return;
            }
            std::process::exit(
                gemlatch::ego_release::run_release_worker(
                    args.delay_sec,
                    args.cdp_port,
                    args.port,
                    args.log_file.as_deref(),
                )
                .await,
            );
        }
        Some(Commands::Task { action }) => {
            let code = match action {
                TaskAction::ProbeCdp {
                    cdp_port,
                    selectors,
                } => run_probe_cdp(cdp_port, selectors.as_deref()).await,
                TaskAction::Quota {
                    port,
                    ego_space,
                    target_id,
                } => {
                    gemlatch::delegate::run_task_quota(
                        port,
                        ego_space
                            .as_deref()
                            .map(|space| (space, target_id.as_deref())),
                    )
                    .await
                }
                TaskAction::Models {
                    cdp_port,
                    tab_url,
                    selectors,
                } => run_task_models(cdp_port, tab_url.as_deref(), selectors.as_deref()).await,
                TaskAction::List { port } => gemlatch::delegate::run_task_list(port).await,
                TaskAction::Status { port, task_id } => {
                    run_task_status(port, task_id.as_deref()).await
                }
                TaskAction::Append {
                    port,
                    task_id,
                    instruction,
                } => gemlatch::delegate::run_task_append(port, &task_id, &instruction).await,
                TaskAction::CompareImages {
                    reference,
                    actual,
                    output,
                    overlay,
                } => match visual::compare(&reference, &actual, &output, overlay) {
                    Ok(receipt) => {
                        println!("{receipt}");
                        0
                    }
                    Err(error) => {
                        eprintln!("gemlatch task compare-images: {error}");
                        1
                    }
                },
                TaskAction::VisualCheck {
                    task_id,
                    port,
                    allowlist,
                    preset,
                    reference,
                    actual,
                    output,
                    native_only,
                } => {
                    match visual::review(
                        port,
                        &task_id,
                        &allowlist,
                        &preset,
                        [&reference, &actual, &output],
                        native_only,
                    )
                    .await
                    {
                        Ok(receipt) => {
                            println!("{receipt}");
                            0
                        }
                        Err(error) => {
                            eprintln!("gemlatch task visual-check: {error}");
                            1
                        }
                    }
                }
                TaskAction::Cancel {
                    port,
                    task_id,
                    abort_inflight,
                } => run_task_cancel(port, &task_id, abort_inflight).await,
                TaskAction::BatchStatus {
                    port,
                    batch_id,
                    summary,
                } => run_batch_status(port, batch_id.as_deref(), summary).await,
                TaskAction::BatchSubmit {
                    port,
                    cdp_port,
                    batch_file,
                    idempotency_key,
                    priority,
                } => {
                    gemlatch::delegate::run_batch_submit(
                        port,
                        cdp_port,
                        &batch_file,
                        idempotency_key.as_deref(),
                        priority,
                    )
                    .await
                }
                TaskAction::BatchPause { port, batch_id } => {
                    gemlatch::delegate::run_batch_control(port, &batch_id, "pause", None).await
                }
                TaskAction::BatchResume { port, batch_id } => {
                    gemlatch::delegate::run_batch_control(port, &batch_id, "resume", None).await
                }
                TaskAction::BatchPriority {
                    port,
                    batch_id,
                    priority,
                } => {
                    gemlatch::delegate::run_batch_control(
                        port,
                        &batch_id,
                        "priority",
                        Some(priority),
                    )
                    .await
                }
                TaskAction::RegisterPatch {
                    task_id,
                    port,
                    patch,
                    base_tree,
                    result_tree,
                } => {
                    match gemlatch::ego_release::register_patch(
                        port,
                        &task_id,
                        &patch,
                        &base_tree,
                        &result_tree,
                    )
                    .await
                    {
                        Ok(receipt) => {
                            println!("{receipt}");
                            0
                        }
                        Err(error) => {
                            eprintln!("gemlatch task register-patch: {error}");
                            1
                        }
                    }
                }
                TaskAction::Approval {
                    task_id,
                    port,
                    allow_once,
                    deny,
                } => {
                    let (card, action) = match (allow_once, deny) {
                        (Some(card), None) => (card, "allow_once"),
                        (None, Some(card)) => (card, "deny"),
                        _ => unreachable!("clap requires one approval decision"),
                    };
                    let request = serde_json::json!({"card_id":card,"action":action});
                    match gemlatch::local_http::post_json::<serde_json::Value>(
                        port,
                        &format!("/local/tasks/{task_id}/approval"),
                        &request,
                        std::time::Duration::from_secs(12),
                    )
                    .await
                    {
                        Ok(receipt) => {
                            println!("{receipt}");
                            if matches!(
                                receipt["approval"]["outcome"].as_str(),
                                Some("allow_once_clicked" | "deny_clicked")
                            ) {
                                0
                            } else {
                                1
                            }
                        }
                        Err(error) => {
                            eprintln!("gemlatch task approval: {error}");
                            1
                        }
                    }
                }
                TaskAction::ResumeAcceptance {
                    task_id,
                    port,
                    summary,
                } => gemlatch::delegate::run_resume_acceptance(port, &task_id, &summary).await,
                TaskAction::RecoverReceipt {
                    port,
                    cdp_port,
                    ego_space,
                    selectors,
                    task_id,
                } => {
                    gemlatch::delegate::run_recover_receipt(
                        port,
                        cdp_port,
                        ego_space,
                        selectors.as_deref(),
                        &task_id,
                    )
                    .await
                }
                TaskAction::Watch {
                    port,
                    live_tab,
                    browser_notifications,
                    task_id,
                } => {
                    if live_tab {
                        gemlatch::delegate::run_task_watch_live(
                            port,
                            &task_id,
                            browser_notifications,
                        )
                        .await
                    } else {
                        gemlatch::delegate::run_task_watch(port, &task_id).await
                    }
                }
                TaskAction::Notify {
                    port,
                    callback,
                    task_id,
                } => gemlatch::delegate::run_task_notify(port, &task_id, &callback).await,
                TaskAction::NotificationAccess => {
                    gemlatch::delegate::request_desktop_notification_access().await
                }
                TaskAction::BatchCancel {
                    port,
                    batch_id,
                    abort_inflight,
                } => run_batch_cancel(port, &batch_id, abort_inflight).await,
                TaskAction::Submit {
                    port,
                    task_file,
                    prompt,
                    constraints,
                    acceptance_commands,
                    acceptance_criteria,
                    acceptance_cwd,
                    acceptance_timeout_sec,
                    max_acceptance_retries,
                    template,
                    context_files,
                    review_feedback,
                    force,
                } => match resolve_prompt(task_file, prompt) {
                    Ok(p) => {
                        run_task_submit(
                            port,
                            TaskSubmitOptions {
                                prompt: p,
                                constraints,
                                acceptance_criteria,
                                acceptance_commands,
                                acceptance_cwd,
                                acceptance_timeout_sec,
                                max_acceptance_retries,
                                template,
                                context_files,
                                review_feedback,
                                force,
                            },
                        )
                        .await
                    }
                    Err(error) => {
                        eprintln!("gemlatch task submit: {error}");
                        1
                    }
                },
            };
            std::process::exit(code);
        }
        None => {
            if let Err(error) = run(cli).await {
                eprintln!("gemlatch: {error}");
                std::process::exit(1);
            }
        }
    }
}
