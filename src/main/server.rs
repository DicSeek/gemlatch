use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use axum::extract::{Path as AxumPath, Query, State};
use axum::http::StatusCode;
use axum::middleware;
use axum::routing::{get, post};
use axum::{Json, Router};
use gemlatch::exec::AllowlistExecutor;
use gemlatch::local_request::RequestRole;
use gemlatch::runtime_state::RuntimeState;
use gemlatch::sandbox::{ReadRootSpec, strip_verbatim_prefix};
use gemlatch::task_bus::{CancelTaskRequest, FinalizeTaskRequest, SubmitTaskRequest, TaskBusError};
use gemlatch::tools::{AgentTools, McpServer, tool_definitions_with_options};
use rmcp::transport::streamable_http_server::{
    StreamableHttpServerConfig, StreamableHttpService, session::local::LocalSessionManager,
};
use serde_json::{Value, json};
use tokio_util::sync::CancellationToken;

use super::MAX_MCP_BODY_BYTES;
use super::auth::{McpAuthState, SecretKey, authenticate_mcp, local_only};

#[derive(serde::Deserialize)]
struct WaitQuery {
    timeout_ms: Option<u64>,
    after_seq: Option<u64>,
}

pub(super) fn task_bus_status(error: &TaskBusError) -> StatusCode {
    match error {
        TaskBusError::Conflict(_) => StatusCode::CONFLICT,
        TaskBusError::NotFound(_) => StatusCode::NOT_FOUND,
        TaskBusError::InvalidInput(_) => StatusCode::BAD_REQUEST,
        _ => StatusCode::INTERNAL_SERVER_ERROR,
    }
}

#[derive(serde::Deserialize)]
struct SwitchWorkspaceRequest {
    root: String,
}

pub(super) struct WorkspaceManager {
    pub(super) workspace_lock: std::sync::Mutex<
        std::collections::HashMap<PathBuf, gemlatch::runtime_state::WorkspaceLock>,
    >,
    pub(super) current: Arc<std::sync::RwLock<Arc<AgentTools>>>,
    pub(super) task_tools: gemlatch::tools::TaskToolsRegistry,
    pub(super) submit_lock: tokio::sync::Mutex<()>,
    pub(super) switch_lock: tokio::sync::Mutex<()>,
    pub(super) allowlist_path: PathBuf,
    pub(super) key_file_path: PathBuf,
    pub(super) lead_key_file_path: PathBuf,
    pub(super) allow_shell_exec: bool,
    pub(super) enable_delegate: bool,
    pub(super) enable_web_lead: bool,
    pub(super) max_global_workers: usize,
    pub(super) allow_read_image: bool,
    pub(super) unrestricted_fs: bool,
    pub(super) protected_paths: Vec<PathBuf>,
    pub(super) cli_read_roots: Vec<ReadRootSpec>,
    pub(super) allow_broad_read_root: bool,
    pub(super) no_redact: bool,
    pub(super) runtime: Option<Arc<RuntimeState>>,
    pub(super) redaction_keys: Vec<String>,
}

impl WorkspaceManager {
    pub(super) fn claim_workspace(&self, root: &Path) -> std::io::Result<()> {
        let root = std::fs::canonicalize(root)?;
        let mut locks = self
            .workspace_lock
            .lock()
            .map_err(|_| std::io::Error::other("workspace lock poisoned"))?;
        if let std::collections::hash_map::Entry::Vacant(entry) = locks.entry(root) {
            let lock = gemlatch::runtime_state::WorkspaceLock::acquire(entry.key())?;
            entry.insert(lock);
        }
        Ok(())
    }

    pub(super) fn sync_workspace_locks(&self) -> std::io::Result<()> {
        let mut keep = std::collections::HashSet::new();
        keep.insert(self.current_tools().root().to_path_buf());
        if let Some(runtime) = &self.runtime {
            for lease in runtime.all_leases()? {
                if let Ok(orig) = std::fs::canonicalize(&lease.original_root) {
                    keep.insert(orig);
                }
                if lease.active_root.is_dir()
                    && let Ok(active) = std::fs::canonicalize(&lease.active_root)
                {
                    keep.insert(active);
                }
            }
        }
        let mut locks = self
            .workspace_lock
            .lock()
            .map_err(|_| std::io::Error::other("workspace lock poisoned"))?;
        locks.retain(|root, _| keep.contains(root));
        Ok(())
    }

    pub(super) fn current_tools(&self) -> Arc<AgentTools> {
        self.current
            .read()
            .expect("workspace RwLock poisoned")
            .clone()
    }

    pub(super) fn replace_tools(&self, tools: AgentTools) {
        let mut slot = self.current.write().expect("workspace RwLock poisoned");
        slot.retire();
        *slot = Arc::new(tools);
    }

    pub(super) fn build_tools(&self, root: &Path) -> super::AppResult<AgentTools> {
        let redaction_refs: Vec<&str> = self.redaction_keys.iter().map(String::as_str).collect();
        let tools = AgentTools::new_with_read_options(
            root,
            &self.allowlist_path,
            self.unrestricted_fs,
            self.protected_paths.clone(),
            self.cli_read_roots.clone(),
            self.allow_broad_read_root,
        )?
        .with_shell_exec(self.allow_shell_exec)
        .with_read_image(self.allow_read_image)
        .with_redaction_secrets(self.no_redact, &redaction_refs)?;
        if self.runtime.is_some()
            && let Some(bus) = self.current_tools().task_bus()
        {
            Ok(tools.with_task_bus(bus))
        } else {
            tools.with_delegate(self.enable_delegate)
        }
    }

    pub(super) async fn switch_root(
        &self,
        new_root: &Path,
    ) -> Result<Value, (StatusCode, Json<Value>)> {
        let _switch_guard = self.switch_lock.lock().await;
        let leases = self.all_managed_leases()?;
        if let Some(lease) = leases.first() {
            return Err(super::managed::workspace_conflict(format!(
                "workspace is leased to task {}",
                lease.task_id
            )));
        }
        let current = self.current_tools();
        if let Some(bus) = current.task_bus() {
            if bus.active_task_count() > 0 {
                let active_id = bus.active_task_id();
                return Err((
                    StatusCode::CONFLICT,
                    Json(json!({
                        "error": "workspace_busy",
                        "message": format!(
                            "cannot switch workspace while task {} is active",
                            active_id.as_deref().unwrap_or("unknown")
                        ),
                        "active_task_id": active_id,
                    })),
                ));
            }
            if bus.in_flight_calls() > 0 {
                return Err((
                    StatusCode::CONFLICT,
                    Json(json!({
                        "error": "workspace_busy",
                        "message": "cannot switch workspace while MCP tool calls are in flight",
                        "active_task_id": Value::Null,
                    })),
                ));
            }
        }
        if !self.task_tools.read().expect("task_tools lock").is_empty() {
            return Err(super::managed::workspace_conflict(
                "cannot switch workspace while concurrent tasks are registered",
            ));
        }
        let Ok(_mutation_guard) = current.mutation_lock().try_lock() else {
            return Err((
                StatusCode::CONFLICT,
                Json(json!({
                    "error": "workspace_busy",
                    "message": "cannot switch workspace while a tool operation is running",
                    "active_task_id": current.task_bus().and_then(|b| b.active_task_id()),
                })),
            ));
        };

        if new_root.as_os_str().is_empty() || !new_root.is_dir() {
            return Err((
                StatusCode::BAD_REQUEST,
                Json(json!({
                    "error": "invalid_root",
                    "message": "root must be a non-empty existing directory",
                })),
            ));
        }
        if !self.unrestricted_fs {
            if let Err(error) =
                AllowlistExecutor::ensure_outside_root(new_root, &self.allowlist_path)
            {
                return Err((
                    StatusCode::BAD_REQUEST,
                    Json(json!({
                        "error": "allowlist_inside_root",
                        "message": error.to_string(),
                    })),
                ));
            }
            if self.key_file_path.exists()
                && let Err(error) =
                    AllowlistExecutor::ensure_outside_root(new_root, &self.key_file_path)
            {
                return Err((
                    StatusCode::BAD_REQUEST,
                    Json(json!({
                        "error": "key_file_inside_root",
                        "message": format!("secret.key cannot reside inside --root in sandbox mode: {error}"),
                    })),
                ));
            }
            if self.lead_key_file_path.exists()
                && let Err(error) =
                    AllowlistExecutor::ensure_outside_root(new_root, &self.lead_key_file_path)
            {
                return Err((
                    StatusCode::BAD_REQUEST,
                    Json(json!({
                        "error": "lead_key_file_inside_root",
                        "message": format!("lead.key cannot reside inside --root in sandbox mode: {error}"),
                    })),
                ));
            }
        }
        let canonical_new_root = std::fs::canonicalize(new_root).map_err(|error| {
            (
                StatusCode::BAD_REQUEST,
                Json(json!({
                    "error": "invalid_root",
                    "message": format!("cannot resolve root {}: {error}", new_root.display()),
                })),
            )
        })?;
        for protected in &self.protected_paths {
            let resolved_protected = std::fs::canonicalize(protected).unwrap_or_else(|_| {
                protected
                    .parent()
                    .and_then(|parent| std::fs::canonicalize(parent).ok())
                    .and_then(|parent| protected.file_name().map(|name| parent.join(name)))
                    .unwrap_or_else(|| protected.clone())
            });
            if canonical_new_root.starts_with(&resolved_protected)
                || resolved_protected.starts_with(&canonical_new_root)
            {
                return Err((
                    StatusCode::BAD_REQUEST,
                    Json(json!({
                        "error": "protected_path",
                        "message": "root overlaps a protected gateway path",
                    })),
                ));
            }
        }

        self.claim_workspace(new_root)
            .map_err(|error| super::managed::workspace_conflict(error.to_string()))?;
        let previous_root = strip_verbatim_prefix(current.root()).display().to_string();
        let next_tools = self.build_tools(new_root).map_err(|error| {
            // A failed switch must not reserve the candidate workspace. Keep
            // the current root protected while releasing the temporary claim.
            let _ = self.sync_workspace_locks();
            (
                StatusCode::BAD_REQUEST,
                Json(json!({ "error": "workspace_init_failed", "message": error.to_string() })),
            )
        })?;
        let new_display = strip_verbatim_prefix(next_tools.root())
            .display()
            .to_string();
        self.replace_tools(next_tools);
        let _ = self.sync_workspace_locks();
        let fs_mode = if self.unrestricted_fs {
            "unrestricted"
        } else {
            "sandbox"
        };
        Ok(json!({
            "status": "ok",
            "previous_root": previous_root,
            "root": new_display,
            "fs_mode": fs_mode,
            "unrestricted_fs": self.unrestricted_fs,
        }))
    }
}

#[derive(Clone)]
pub(super) struct LocalAppState {
    pub(super) server: McpServer,
    pub(super) manager: Arc<WorkspaceManager>,
    pub(super) port: u16,
    pub(super) batch_scheduler_launches: Arc<Mutex<HashSet<String>>>,
}

pub(super) fn app(
    server: McpServer,
    manager: Arc<WorkspaceManager>,
    key: SecretKey,
    lead_key: Option<SecretKey>,
    port: u16,
    shutdown: CancellationToken,
) -> Router {
    app_with_max_mcp_body(
        server,
        manager,
        key,
        lead_key,
        port,
        shutdown,
        MAX_MCP_BODY_BYTES,
    )
}

pub(super) fn app_with_max_mcp_body(
    server: McpServer,
    manager: Arc<WorkspaceManager>,
    key: SecretKey,
    lead_key: Option<SecretKey>,
    port: u16,
    shutdown: CancellationToken,
    max_body_bytes: usize,
) -> Router {
    let allow_shell_exec = server.allow_shell_exec();
    let enable_delegate = server.enable_delegate();
    let allow_read_image = server.allow_read_image();
    let tool_names: Vec<_> = tool_definitions_with_options(server.tool_options())
        .into_iter()
        .map(|tool| tool.name.into_owned())
        .collect();
    let tool_count = tool_names.len();
    let make_config = || {
        StreamableHttpServerConfig::default()
            .with_legacy_session_mode(false)
            .with_json_response(true)
            .with_cancellation_token(shutdown.clone())
            .disable_allowed_hosts()
            .with_allowed_origins([
                "https://gemini.google.com:443".to_owned(),
                format!("http://127.0.0.1:{port}"),
                format!("http://localhost:{port}"),
            ])
            .enforce_origin_validation()
    };
    let guard = server.execution_guard();
    let local_state = LocalAppState {
        server: server.clone(),
        manager,
        port,
        batch_scheduler_launches: Arc::new(Mutex::new(HashSet::new())),
    };
    if port != 0 {
        tokio::spawn(super::managed::run_managed_batch_queue(
            local_state.clone(),
            shutdown.clone(),
        ));
    }
    let server_for_lead = server.clone();
    let server_for_service = server.clone();
    let service = StreamableHttpService::new(
        move || Ok(server_for_service.clone()),
        Arc::new(LocalSessionManager::default()),
        make_config(),
    );
    let server_for_bearer = server.clone();
    let bearer_service = StreamableHttpService::new(
        move || Ok(server_for_bearer.clone()),
        Arc::new(LocalSessionManager::default()),
        make_config(),
    );
    let mut mcp = Router::new()
        .route_service("/mcp", bearer_service)
        .route_service("/mcp/{secret_key}", service);
    let lead_key = lead_key.map(Arc::new);
    if lead_key.is_some() {
        let lead_server = server_for_lead.with_endpoint_role(RequestRole::WebLead);
        let lead_server_for_bearer = lead_server.clone();
        let lead_bearer_service = StreamableHttpService::new(
            move || Ok(lead_server_for_bearer.clone()),
            Arc::new(LocalSessionManager::default()),
            make_config(),
        );
        let lead_service = StreamableHttpService::new(
            move || Ok(lead_server.clone()),
            Arc::new(LocalSessionManager::default()),
            make_config(),
        );
        mcp = mcp
            .route_service("/mcp/lead", lead_bearer_service)
            .route_service("/mcp/lead/{lead_key}", lead_service);
    }
    let mcp = mcp.route_layer(middleware::from_fn_with_state(
        McpAuthState {
            key: Arc::new(key),
            lead_key,
            max_body_bytes,
        },
        authenticate_mcp,
    ));
    let local = Router::new()
        .route(
            "/health",
            get(move |State(state): State<LocalAppState>| async move {
                let tools = state.manager.current_tools();
                let bus = tools.task_bus();
                let root_display = strip_verbatim_prefix(tools.root()).display().to_string();
                let unrestricted_fs = tools.is_unrestricted();
                let fs_mode = if unrestricted_fs {
                    "unrestricted"
                } else {
                    "sandbox"
                };
                let all_leases = state.manager.all_managed_leases();
                let lease_error = all_leases.as_ref().err().map(|(_, body)| body.0.clone());
                let leases_vec = all_leases.unwrap_or_default();
                let active_leases: Vec<Value> = leases_vec
                    .iter()
                    .map(|lease| {
                        json!({
                            "task_id": lease.task_id,
                            "branch": lease.isolation.as_ref().map(|iso| iso.branch.as_str()),
                            "expires_at": lease.expires_at.to_rfc3339(),
                        })
                    })
                    .collect();
                let isolation_lease = leases_vec.into_iter().next().and_then(|lease| {
                    lease.isolation.map(|isolation| {
                        json!({
                            "task_id": lease.task_id,
                            "branch": isolation.branch,
                            "expires_at": lease.expires_at.to_rfc3339(),
                        })
                    })
                });
                let legacy_lease_active = state
                    .manager
                    .runtime
                    .as_ref()
                    .is_some_and(|r| r.legacy_lease().ok().flatten().is_some());
                let recovery_diagnostics = state
                    .manager
                    .runtime
                    .as_ref()
                    .map_or_else(Vec::new, |r| r.all_recovery_diagnostics().unwrap_or_default());
                Json(json!({
                    "status": "ok",
                    "version": env!("CARGO_PKG_VERSION"),
                    "tools": tool_count,
                    "tool_names": tool_names,
                    "shell_exec": allow_shell_exec,
                    "delegate": enable_delegate,
                    "web_lead": state.manager.enable_web_lead,
                    "max_global_workers": state.manager.max_global_workers,
                    "ego_page_slots": gemlatch::ego_release::page_slots::count(port).ok(),
                    "read_image": allow_read_image,
                    "redaction": tools.redactor().is_enabled(),
                    "snapshot_recovery": tools.recovery_status(),
                    "managed_recovery": state.manager.runtime.as_ref().map(|runtime| match runtime.recovery_diagnostic() {
                        Ok(value) => json!(value), Err(error) => json!({"status": "blocked", "reason": error.to_string()})
                    }),
                    "recovery_diagnostics": recovery_diagnostics,
                    "lease_error": lease_error,
                    "isolation_lease": isolation_lease,
                    "active_leases": active_leases,
                    "legacy_lease_active": legacy_lease_active,
                    "extra_read_roots_count": tools.read_roots().len(),
                    "root": root_display,
                    "fs_mode": fs_mode,
                    "unrestricted_fs": unrestricted_fs,
                    "active_task_id": bus.as_ref().and_then(|b| b.active_task_id()),
                    "active_task_ids": bus.as_ref().map_or_else(Vec::new, |b| b.active_task_ids()),
                    "active_task_activity": bus.as_ref().map_or_else(Default::default, |b| b.active_task_activity()),
                    "in_flight_calls": bus.as_ref().map_or(0, |b| b.in_flight_calls()),
                }))
            }),
        )
        .route(
            "/local/workspace",
            get(|State(state): State<LocalAppState>| async move {
                let tools = state.manager.current_tools();
                let root_display = strip_verbatim_prefix(tools.root()).display().to_string();
                let unrestricted_fs = tools.is_unrestricted();
                let fs_mode = if unrestricted_fs {
                    "unrestricted"
                } else {
                    "sandbox"
                };
                let read_roots: Vec<Value> = tools
                    .read_roots()
                    .iter()
                    .map(|rr| {
                        json!({
                            "alias": rr.alias,
                            "root": strip_verbatim_prefix(&rr.root).display().to_string(),
                        })
                    })
                    .collect();
                let protected_paths: Vec<String> = tools
                    .protected_paths()
                    .iter()
                    .map(|p| strip_verbatim_prefix(p).display().to_string())
                    .collect();
                Json(json!({
                    "root": root_display,
                    "fs_mode": fs_mode,
                    "unrestricted_fs": unrestricted_fs,
                    "read_roots": read_roots,
                    "worktree_cache": match gemlatch::delegate::worktree::cache_dir() {
                        Ok(path) => json!({
                            "root": strip_verbatim_prefix(path),
                            "source": if std::env::var_os("GEMLATCH_WORKTREE_CACHE").is_some() { "gateway_environment" } else { "platform_default" },
                        }),
                        Err(error) => json!({"error": error.to_string()}),
                    },
                    "protected_paths": protected_paths,
                    "redaction": tools.redaction_config(),
                    "redaction_key_file": (!state.manager.redaction_keys.is_empty()).then_some(&state.manager.key_file_path),
                }))
            })
            .post(
                |State(state): State<LocalAppState>, Json(req): Json<SwitchWorkspaceRequest>| async move {
                    match state.manager.switch_root(Path::new(&req.root)).await {
                        Ok(payload) => Ok(Json(payload)),
                        Err(err) => Err(err),
                    }
                },
            ),
        )
        .route(
            "/abort",
            post(move || {
                let guard = guard.clone();
                async move { Json(json!({"cancelled": guard.cancel_all()})) }
            }),
        )
        .route(
            "/local/tasks",
            post(|State(state): State<LocalAppState>, Json(req): Json<SubmitTaskRequest>| async move {
                state.manager.submit_task(req).await.map(Json)
            })
            .get(|State(state): State<LocalAppState>| async move {
                let srv = &state.server;
                let Some(bus) = srv.task_bus() else {
                    return Err((StatusCode::FORBIDDEN, Json(json!({ "error": "delegate mode is disabled; restart with --enable-delegate" }))));
                };
                Ok(Json(json!({
                    "active_task_id": bus.active_task_id(),
                    "active_task_ids": bus.active_task_ids(),
                    "active_task_activity": bus.active_task_activity(),
                    "in_flight_calls": bus.in_flight_calls(),
                    "tasks": bus.recent_task_summaries(),
                    "latest": bus.latest_task().map(|snapshot| bus.public_snapshot(snapshot)),
                    "ledger_summary": srv.ledger_summary(),
                })))
            }),
        )
        .route(
            "/local/tasks/{id}",
            get(|State(state): State<LocalAppState>, AxumPath(id): AxumPath<String>| async move {
                let srv = &state.server;
                let Some(bus) = srv.task_bus() else {
                    return Err((StatusCode::FORBIDDEN, Json(json!({ "error": "delegate mode is disabled; restart with --enable-delegate" }))));
                };
                match bus.get_task(&id) {
                    Ok(snapshot) => state.manager.task_response(bus.public_snapshot(snapshot), srv.ledger_summary()).map(Json),
                    Err(error) => Err((task_bus_status(&error), Json(json!({ "error": error.to_string() })))),
                }
            }),
        )
        .route(
            "/local/tasks/{id}/wait",
            get(|State(state): State<LocalAppState>, AxumPath(id): AxumPath<String>, Query(query): Query<WaitQuery>| async move {
                let srv = &state.server;
                let Some(bus) = srv.task_bus() else {
                    return Err((StatusCode::FORBIDDEN, Json(json!({ "error": "delegate mode is disabled; restart with --enable-delegate" }))));
                };
                let timeout_ms = query.timeout_ms.unwrap_or(25_000).min(30_000);
                let after_seq = query.after_seq.unwrap_or(0);
                match bus.wait_for_change(&id, after_seq, Duration::from_millis(timeout_ms)).await {
                    Ok(snapshot) => state.manager.task_response(bus.public_snapshot(snapshot), srv.ledger_summary()).map(Json),
                    Err(error) => Err((task_bus_status(&error), Json(json!({ "error": error.to_string() })))),
                }
            }),
        )
        .route(
            "/local/tasks/{id}/events",
            get(|State(state): State<LocalAppState>, AxumPath(id): AxumPath<String>| async move {
                use axum::response::sse::{Event, KeepAlive, Sse};
                let Some(bus) = state.server.task_bus() else {
                    return Err((StatusCode::FORBIDDEN, Json(json!({ "error": "delegate mode is disabled; restart with --enable-delegate" }))));
                };
                bus.get_task(&id).map_err(|error| (task_bus_status(&error), Json(json!({ "error": error.to_string() }))))?;
                let stream = futures_util::stream::unfold(
                    (bus, id, 0, Value::Null, false),
                    |(bus, id, mut seq, previous, terminal)| async move {
                        if terminal {
                            return None;
                        }
                        loop {
                            let snapshot = bus.wait_for_change(&id, seq, Duration::from_secs(2)).await.ok()?;
                            seq = snapshot.seq;
                            let terminal = snapshot.task.status.is_terminal();
                            let event = json!({
                                "task_id": id, "seq": seq, "status": snapshot.task.status,
                                "activity": snapshot.activity(), "dispatch_phase": snapshot.task.dispatch_phase,
                                "browser": snapshot.task.browser_observation,
                                "worker_claimed": snapshot.task.claimed_at.is_some(),
                                "acceptance_passed": snapshot.task.report.as_ref().and_then(|report| report.acceptance_passed),
                            });
                            if event != previous || terminal {
                                let message = Event::default().event("task").data(event.to_string());
                                return Some((Ok::<_, std::convert::Infallible>(message), (bus, id, seq, event, terminal)));
                            }
                        }
                    },
                );
                Ok(Sse::new(stream).keep_alive(KeepAlive::default()))
            }),
        )
        .route(
            "/local/tasks/{id}/instructions",
            post(|State(state): State<LocalAppState>, AxumPath(id): AxumPath<String>, Json(instruction): Json<String>| async move {
                let Some(bus) = state.server.task_bus() else {
                    return Err((StatusCode::FORBIDDEN, Json(json!({ "error": "delegate mode is disabled; restart with --enable-delegate" }))));
                };
                let tools = state.manager.task_tools.read().expect("task_tools lock")
                    .get(&id).cloned().unwrap_or_else(|| state.manager.current_tools());
                bus.append_instruction(&id, &instruction, |task| tools.task_payload(task, false).map(drop))
                    .map(Json)
                    .map_err(|error| (task_bus_status(&error), Json(json!({ "error": error.to_string() }))))
            }),
        )
        .route(
            "/local/tasks/{id}/browser",
            post(|State(state): State<LocalAppState>, AxumPath(id): AxumPath<String>, Json(observation): Json<gemlatch::task_bus::BrowserObservation>| async move {
                let Some(bus) = state.server.task_bus() else {
                    return Err((StatusCode::FORBIDDEN, Json(json!({ "error": "delegate mode is disabled; restart with --enable-delegate" }))));
                };
                bus.record_browser_observation(&id, observation)
                    .map(|()| Json(json!({"updated": true})))
                    .map_err(|error| (task_bus_status(&error), Json(json!({ "error": error.to_string() }))))
            }),
        )
        .route(
            "/local/tasks/{id}/browser-recovery",
            post(|State(state): State<LocalAppState>, AxumPath(id): AxumPath<String>, Json(binding): Json<gemlatch::task_bus::BrowserRecovery>| async move {
                let Some(bus) = state.server.task_bus() else {
                    return Err((StatusCode::FORBIDDEN, Json(json!({"error": "delegate mode is disabled"}))));
                };
                bus.bind_browser_recovery(&id, binding)
                    .map(|()| Json(json!({"bound": true})))
                    .map_err(|error| (task_bus_status(&error), Json(json!({"error": error.to_string()}))))
            }).layer(axum::extract::DefaultBodyLimit::max(64 * 1024)),
        )
        .route(
            "/local/tasks/{id}/chat-binding",
            post(|State(state): State<LocalAppState>, AxumPath(id): AxumPath<String>, Json(body): Json<Value>| async move {
                let Some(bus) = state.server.task_bus() else {
                    return Err((StatusCode::FORBIDDEN, Json(json!({"error":"delegate mode is disabled"}))));
                };
                let (Some(target), Some(url)) = (body["target_id"].as_str(), body["url"].as_str()) else {
                    return Err((StatusCode::BAD_REQUEST, Json(json!({"error":"target_id and url are required"}))));
                };
                bus.confirm_browser_chat(&id, target, url)
                    .map(|()| Json(json!({"bound":true})))
                    .map_err(|error| (task_bus_status(&error), Json(json!({"error":error.to_string()}))))
            }).layer(axum::extract::DefaultBodyLimit::max(8192)),
        )
        .route(
            "/local/tasks/{id}/dispatch",
            post(|State(state): State<LocalAppState>, AxumPath(id): AxumPath<String>, Json(phase): Json<gemlatch::task_bus::DispatchPhase>| async move {
                let Some(bus) = state.server.task_bus() else {
                    return Err((StatusCode::FORBIDDEN, Json(json!({ "error": "delegate mode is disabled; restart with --enable-delegate" }))));
                };
                bus.record_dispatch_phase(&id, phase)
                    .map(|()| Json(json!({"updated": true})))
                    .map_err(|error| (task_bus_status(&error), Json(json!({ "error": error.to_string() }))))
            }),
        )
        .route(
            "/local/tasks/{id}/cancel",
            post(|State(state): State<LocalAppState>, AxumPath(id): AxumPath<String>, body: Option<Json<CancelTaskRequest>>| async move {
                let srv = &state.server;
                let Some(bus) = srv.task_bus() else {
                    return Err((StatusCode::FORBIDDEN, Json(json!({ "error": "delegate mode is disabled; restart with --enable-delegate" }))));
                };
                let req = body.map(|Json(v)| v).unwrap_or_default();
                let abort=req.abort_inflight;
                match bus.cancel_with_transition(&id) {
                    Ok((record,_changed)) => {
                        if record.status.is_terminal() && !record.managed {
                            state.manager.task_tools.write().expect("task_tools lock").remove(&id);
                        }
                        Ok(Json(json!({
                            "task_id": record.task_id,
                            "status": record.status,
                            "seq":record.seq,
                            "aborted_inflight": if abort {srv.execution_guard().cancel_task(&id)} else {0},
                        })))
                    }
                    Err(error) => Err((task_bus_status(&error), Json(json!({ "error": error.to_string() })))),
                }
            }),
        )
        .route(
            "/local/tasks/{id}/finalize",
            post(|State(state): State<LocalAppState>, AxumPath(id): AxumPath<String>, Json(req): Json<FinalizeTaskRequest>| async move {
                let srv = &state.server;
                let Some(bus) = srv.task_bus() else {
                    return Err((StatusCode::FORBIDDEN, Json(json!({ "error": "delegate mode is disabled; restart with --enable-delegate" }))));
                };
                let abort=req.abort_inflight;
                match bus.finalize_with_transition(&id, req) {
                    Ok((record,_changed)) => {
                        if record.status.is_terminal() && !record.managed {
                            state.manager.task_tools.write().expect("task_tools lock").remove(&id);
                        }
                        Ok(Json(json!({
                            "task_id": record.task_id,
                            "status": record.status,
                            "seq":record.seq,
                            "aborted_inflight": if abort {srv.execution_guard().cancel_task(&id)} else {0},
                        })))
                    }
                    Err(error) => Err((task_bus_status(&error), Json(json!({ "error": error.to_string() })))),
                }
            }),
        )
        .merge(super::managed::routes())
        .with_state(local_state)
        .route_layer(middleware::from_fn(local_only));
    Router::new()
        .merge(mcp)
        .merge(local)
        .fallback(|| async { StatusCode::NOT_FOUND })
}
