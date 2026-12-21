use sha2::{Digest, Sha256};
use std::env;
use std::fs::{self, OpenOptions};
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::time::Duration;

use crate::clock::{TimeDelta, Utc};
use tokio::process::Command;
use tokio_util::sync::CancellationToken;

use crate::git_diff::git;
use crate::process::{CaptureMode, ProcessResult, run_with_capture};
use crate::read_output::sha256_hex;
use crate::redact::Redactor;
use crate::runtime_state::{
    Isolation, IsolationResult, Lease, ManagedTaskRequest, RuntimeState, make_directory,
    write_atomic,
};
use crate::sandbox::strip_verbatim_prefix;

const CHECKOUT_TIMEOUT_MS: u64 = 90_000;
const CHECKOUT_VERIFICATION_TIMEOUT: Duration = Duration::from_secs(25);

const MAX_DIAGNOSTIC_BYTES: usize = 8 * 1024 * 1024;

pub async fn prepare(root: &Path, id: &str, request: &ManagedTaskRequest) -> io::Result<Lease> {
    crate::runtime_state::validate_task_id(id)?;
    if let Some(title) = &request.commit_title {
        if !request.isolate || request.export_patch_only {
            return Err(io::Error::other(
                "commit_title requires isolation and conflicts with patch-only export",
            ));
        }
        validate_commit_title(title)?;
    }
    let original_root = fs::canonicalize(root)?;
    let mut lease = Lease {
        task_id: id.to_owned(),
        original_root: original_root.clone(),
        active_root: original_root.clone(),
        worker_pid: request.worker_pid,
        expires_at: Utc::now()
            + TimeDelta::seconds(request.timeout_sec.clamp(1, 86_400) as i64 + 15),
        isolation: None,
    };
    if !request.isolate {
        return Ok(lease);
    }
    let repo = checked(
        git(&original_root).args(["rev-parse", "--show-toplevel"]),
        "resolve Git repository",
        8 * 1024,
    )
    .await?;
    let repo_root = fs::canonicalize(repo.trim_end())?;
    let scope = original_root
        .strip_prefix(&repo_root)
        .map_err(io::Error::other)?;
    let reference = match request.base_ref.as_deref() {
        Some(reference) => reference,
        None => default_base_ref(&repo_root).await,
    };
    if reference.is_empty()
        || reference.starts_with('-')
        || reference.len() > 1024
        || reference.chars().any(char::is_control)
    {
        return Err(io::Error::other("invalid isolation base ref"));
    }
    let base = checked(
        git(&repo_root).args([
            "rev-parse",
            "--verify",
            "--end-of-options",
            &format!("{reference}^{{commit}}"),
        ]),
        "resolve isolation base",
        4096,
    )
    .await?
    .trim()
    .to_owned();
    if !matches!(base.len(), 40 | 64) || !base.bytes().all(|b| b.is_ascii_hexdigit()) {
        return Err(io::Error::other("Git returned an invalid commit ID"));
    }
    let cache = cache_dir()?;
    // Test containment before and after directory creation to catch symlinks.
    let cache = crate::sandbox::SandboxPath::new(&repo_root)
        .map_err(io::Error::other)?
        .with_unrestricted(true)
        .resolve_for_write(cache)
        .map_err(io::Error::other)?;
    if cache.starts_with(&repo_root) {
        return Err(io::Error::other(
            "worktree cache must be outside the original repository",
        ));
    }
    let cache = make_directory(&cache)?;
    let repo_hash = sha256_hex(repo_root.as_os_str().as_encoded_bytes());
    let parent = make_directory(&cache.join(&repo_hash[..16]))?;
    let worktree_path = parent.join(id);
    if fs::symlink_metadata(&worktree_path).is_ok() {
        return Err(io::Error::other("isolation worktree path already exists"));
    }
    let configured_shared = env::var_os("GEMLATCH_SHARED_CARGO_TARGET")
        .map(PathBuf::from)
        .or_else(|| source_target_link(&repo_root));
    let share_cargo_target = request.share_cargo_target || configured_shared.is_some();
    let (cargo_target_dir, cargo_target_lock, pooled_cargo_target) = if share_cargo_target {
        let configured =
            configured_shared.or_else(|| env::var_os("CARGO_TARGET_DIR").map(PathBuf::from));
        (
            Some(repo_root.join(configured.unwrap_or_else(|| PathBuf::from("target")))),
            None,
            false,
        )
    } else if let Some((target, lock)) = acquire_target_pool(&parent, &base, id)? {
        (Some(target), Some(lock), true)
    } else {
        (Some(parent.join(format!("{id}-target"))), None, false)
    };
    lease.active_root = worktree_path.join(scope);
    lease.isolation = Some(Isolation {
        repo_root,
        worktree_path,
        branch: format!("gemlatch/{id}"),
        base,
        export_patch_only: request.export_patch_only,
        commit_title: request.commit_title.clone(),
        cargo_target_dir,
        private_cargo_target: !share_cargo_target && !pooled_cargo_target,
        pooled_cargo_target,
        cargo_target_lock,
        worktree_prepare_ms: 0,
    });
    Ok(lease)
}

async fn default_base_ref(repo: &Path) -> &'static str {
    // Follow the locally known upstream only when it includes the current HEAD.
    // A local branch with unique commits keeps its original baseline.
    if checked(
        git(repo).args(["merge-base", "--is-ancestor", "HEAD", "@{upstream}"]),
        "check upstream baseline",
        1024,
    )
    .await
    .is_ok()
    {
        "@{upstream}"
    } else {
        "HEAD"
    }
}

fn acquire_target_pool(
    parent: &Path,
    base: &str,
    task_id: &str,
) -> io::Result<Option<(PathBuf, PathBuf)>> {
    let size = env::var("GEMLATCH_CARGO_TARGET_POOL_SIZE")
        .ok()
        .and_then(|value| value.parse::<usize>().ok())
        .unwrap_or(0)
        .min(8);
    acquire_target_pool_slots(parent, base, task_id, size)
}

fn acquire_target_pool_slots(
    parent: &Path,
    base: &str,
    task_id: &str,
    size: usize,
) -> io::Result<Option<(PathBuf, PathBuf)>> {
    if size == 0 {
        return Ok(None);
    }
    let pool = parent.join(format!("target-pool-{}", &base[..12.min(base.len())]));
    fs::create_dir_all(&pool)?;
    for slot in 0..size {
        let lock = pool.join(format!("slot-{slot}.lock"));
        match OpenOptions::new().write(true).create_new(true).open(&lock) {
            Ok(mut file) => {
                writeln!(file, "{task_id}")?;
                writeln!(file, "{}", std::process::id())?;
                writeln!(file, "{}", crate::runtime_state::unix_now())?;
                return Ok(Some((pool.join(format!("slot-{slot}")), lock)));
            }
            Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {
                if target_lock_reclaimable(&lock) {
                    let _ = fs::remove_file(&lock);
                    if let Ok(mut file) =
                        OpenOptions::new().write(true).create_new(true).open(&lock)
                    {
                        writeln!(file, "{task_id}")?;
                        writeln!(file, "{}", std::process::id())?;
                        writeln!(file, "{}", crate::runtime_state::unix_now())?;
                        return Ok(Some((pool.join(format!("slot-{slot}")), lock)));
                    }
                }
            }
            Err(error) => return Err(error),
        }
    }
    Ok(None)
}

fn target_lock_is_stale(path: &Path) -> bool {
    let Ok(text) = fs::read_to_string(path) else {
        return false;
    };
    let mut lines = text.lines();
    let _task_id = lines.next();
    let pid = lines.next().and_then(|value| value.parse::<u32>().ok());
    if let Some(pid) = pid {
        return !crate::runtime_state::process_alive(pid);
    }
    fs::metadata(path)
        .and_then(|metadata| metadata.modified())
        .ok()
        .and_then(|modified| modified.elapsed().ok())
        .is_some_and(|age| age > Duration::from_secs(60))
}

fn target_lock_reclaimable(path: &Path) -> bool {
    let Ok(text) = fs::read_to_string(path) else {
        return false;
    };
    let mut lines = text.lines();
    let _task_id = lines.next();
    match lines.next().and_then(|value| value.parse::<u32>().ok()) {
        Some(pid) => !crate::runtime_state::process_alive(pid),
        None => target_lock_is_stale(path),
    }
}

#[cfg(windows)]
fn windows_cache_root(base: PathBuf) -> io::Result<PathBuf> {
    let probe = tempfile::Builder::new()
        .prefix("gemlatch-cache-")
        .tempdir_in(&base)?;
    let resolved = fs::canonicalize(probe.path())?;
    let physical = resolved
        .parent()
        .ok_or_else(|| io::Error::other("invalid cache parent"))?;
    Ok(physical.to_owned())
}

pub fn cache_dir() -> io::Result<PathBuf> {
    if let Some(path) = env::var_os("GEMLATCH_WORKTREE_CACHE") {
        let path = PathBuf::from(path);
        if path.is_absolute() {
            return Ok(path);
        }
        return Err(io::Error::other(
            "GEMLATCH_WORKTREE_CACHE must be an absolute path",
        ));
    }
    let base = if cfg!(windows) {
        env::var_os("LOCALAPPDATA").map(PathBuf::from)
    } else if cfg!(target_os = "macos") {
        env::home_dir().map(|home| home.join("Library/Caches"))
    } else {
        env::var_os("XDG_CACHE_HOME")
            .map(PathBuf::from)
            .filter(|p| p.is_absolute())
            .or_else(|| env::home_dir().map(|home| home.join(".cache")))
    };
    let base = base
        .filter(|base| base.is_absolute())
        .ok_or_else(|| io::Error::other("could not resolve the local worktree cache"))?;
    // Packaged Windows hosts can redirect new children of an existing LocalAppData
    // directory into a different physical parent. Select the physical cache upfront.
    #[cfg(windows)]
    let base = windows_cache_root(base)?;
    Ok(base.join("gemlatch").join("worktrees"))
}

fn isolation_git(root: &Path, runtime: &RuntimeState) -> Command {
    let mut cmd = git(root);
    let mut hooks = std::ffi::OsString::from("core.hooksPath=");
    hooks.push(strip_verbatim_prefix(runtime.hooks()));
    cmd.args([
        "-c",
        "commit.gpgsign=false",
        "-c",
        "user.name=GemLatch",
        "-c",
        "user.email=gemlatch@local",
        "-c",
        "core.fsmonitor=false",
        "-c",
        "core.quotePath=true",
        "-c",
    ])
    .arg(hooks);
    cmd
}

pub async fn create(lease: &Lease, runtime: &RuntimeState) -> io::Result<()> {
    let Some(isolation) = &lease.isolation else {
        return Ok(());
    };
    let mut command = isolation_git(&isolation.repo_root, runtime);
    command
        .args(["worktree", "add", "--no-track", "-b", &isolation.branch])
        .arg(strip_verbatim_prefix(&isolation.worktree_path))
        .arg(&isolation.base);
    let result = run_with_capture(
        command,
        CHECKOUT_TIMEOUT_MS,
        16 * 1024,
        CaptureMode::Prefix,
        CancellationToken::new(),
    )
    .await?;
    finish_create(lease, runtime, result).await?;
    #[cfg(windows)]
    create_shared_target_link(isolation).await?;
    Ok(())
}

fn source_target_link(repo_root: &Path) -> Option<PathBuf> {
    if !cfg!(windows) {
        return None;
    }
    let target = repo_root.join("target");
    fs::read_link(&target).ok()?;
    fs::canonicalize(target).ok().filter(|path| path.is_dir())
}

#[cfg(windows)]
async fn create_shared_target_link(isolation: &Isolation) -> io::Result<()> {
    if isolation.private_cargo_target
        || isolation.pooled_cargo_target
        || (env::var_os("GEMLATCH_SHARED_CARGO_TARGET").is_none()
            && source_target_link(&isolation.repo_root).is_none())
    {
        return Ok(());
    }
    let Some(shared) = &isolation.cargo_target_dir else {
        return Ok(());
    };
    let shared = fs::canonicalize(shared)?;
    if !shared.is_dir() || shared.starts_with(&isolation.worktree_path) {
        return Err(io::Error::other("invalid shared Cargo target directory"));
    }
    let link = isolation.worktree_path.join("target");
    if fs::symlink_metadata(&link).is_ok() {
        return Err(io::Error::other(
            "isolation checkout already contains target",
        ));
    }
    checked(
        git(&isolation.worktree_path).args(["check-ignore", "-q", "--", "target/"]),
        "verify target is ignored before linking",
        1024,
    )
    .await?;
    checked(
        Command::new("pwsh")
            .args(["-NoProfile", "-NonInteractive", "-Command",
                "$ErrorActionPreference='Stop'; New-Item -ItemType Junction -Path $env:GEMLATCH_LINK -Target $env:GEMLATCH_LINK_TARGET | Out-Null"])
            .env("GEMLATCH_LINK", strip_verbatim_prefix(&link))
            .env("GEMLATCH_LINK_TARGET", strip_verbatim_prefix(&shared)),
        "link shared Cargo target",
        4096,
    ).await?;
    if !is_shared_target_link(isolation) {
        return Err(io::Error::other(
            "could not verify shared Cargo target junction",
        ));
    }
    Ok(())
}

fn is_shared_target_link(isolation: &Isolation) -> bool {
    if !cfg!(windows) || isolation.private_cargo_target || isolation.pooled_cargo_target {
        return false;
    }
    let link = isolation.worktree_path.join("target");
    let Some(target) = isolation.cargo_target_dir.as_deref() else {
        return false;
    };
    fs::read_link(&link).is_ok()
        && fs::canonicalize(&link)
            .ok()
            .zip(fs::canonicalize(target).ok())
            .is_some_and(|(actual, expected)| actual == expected)
}

async fn finish_create(
    lease: &Lease,
    runtime: &RuntimeState,
    result: ProcessResult,
) -> io::Result<()> {
    if result.timed_out && !result.cancelled {
        let verification = tokio::time::timeout(
            CHECKOUT_VERIFICATION_TIMEOUT,
            verify_completed_checkout(lease, runtime),
        )
        .await;
        return match verification {
            Ok(Ok(())) => Ok(()),
            Ok(Err(reason)) => Err(io::Error::new(
                io::ErrorKind::TimedOut,
                format!(
                    "isolated checkout exceeded its deadline and could not be verified: {reason}"
                ),
            )),
            Err(_) => Err(io::Error::new(
                io::ErrorKind::TimedOut,
                "isolated checkout exceeded its deadline and verification also timed out",
            )),
        };
    }
    checked_stdout(result, "create isolation worktree").map(drop)
}

async fn verify_completed_checkout(lease: &Lease, runtime: &RuntimeState) -> io::Result<()> {
    let isolation = lease.isolation.as_ref().expect("isolation requested");
    verify_location(isolation)?;
    let metadata = fs::symlink_metadata(isolation.worktree_path.join(".git"))?;
    if !metadata.file_type().is_file() {
        return Err(io::Error::other("the checkout has no linked Git metadata"));
    }
    let registration = checkout_registration(lease, runtime).await?;
    if !matches!(
        registration,
        Some(CheckoutRegistration::Ready | CheckoutRegistration::Initializing)
    ) {
        return Err(io::Error::other(
            "Git did not register this path, branch and base",
        ));
    }

    let identity = checked(
        isolation_git(&isolation.worktree_path, runtime).args([
            "rev-parse",
            "--show-toplevel",
            "--path-format=absolute",
            "--git-common-dir",
            "HEAD",
        ]),
        "verify isolated checkout identity",
        16 * 1024,
    )
    .await?;
    let mut lines = identity.lines();
    let root = fs::canonicalize(lines.next().unwrap_or_default())?;
    let common = fs::canonicalize(lines.next().unwrap_or_default())?;
    let repository = checked(
        isolation_git(&isolation.repo_root, runtime).args([
            "rev-parse",
            "--path-format=absolute",
            "--git-common-dir",
        ]),
        "verify original Git directory",
        8 * 1024,
    )
    .await?;
    if root != isolation.worktree_path
        || common != fs::canonicalize(repository.trim_end())?
        || lines.next() != Some(isolation.base.as_str())
    {
        return Err(io::Error::other(
            "the checkout does not match the original repository and base",
        ));
    }
    let status = checked(
        isolation_git(&isolation.worktree_path, runtime)
            .env("GIT_OPTIONAL_LOCKS", "0")
            .args([
                "status",
                "--porcelain=v1",
                "-z",
                "--untracked-files=all",
                "--ignored=matching",
                "--ignore-submodules=none",
            ]),
        "verify the isolated index and working files",
        4096,
    )
    .await?;
    if !status.is_empty() {
        return Err(io::Error::other(
            "the index or working files differ from the isolation base",
        ));
    }
    if registration == Some(CheckoutRegistration::Initializing) {
        checked(
            isolation_git(&isolation.repo_root, runtime)
                .args(["worktree", "unlock", "--"])
                .arg(strip_verbatim_prefix(&isolation.worktree_path)),
            "release the completed checkout initialization lock",
            4096,
        )
        .await?;
    }
    Ok(())
}

pub fn validate_checkout(lease: &Lease) -> io::Result<()> {
    let Some(isolation) = &lease.isolation else {
        return Ok(());
    };
    if !lease.active_root.is_dir()
        || !fs::canonicalize(&lease.active_root)?.starts_with(&isolation.worktree_path)
    {
        return Err(io::Error::other(
            "workspace subdirectory is absent from the isolation base",
        ));
    }
    if isolation.private_cargo_target {
        let target = isolation
            .cargo_target_dir
            .as_deref()
            .expect("private Cargo target");
        fs::create_dir(target)?;
        fs::write(target.join(".gemlatch-owner"), &lease.task_id)?;
    } else if isolation.pooled_cargo_target
        && let Some(target) = &isolation.cargo_target_dir
    {
        fs::create_dir_all(target)?;
    }
    Ok(())
}

/// A durable receipt binds cleanup to the exact tree reconstructed from a local,
/// private recovery artifact. It is never treated as permission to delete newer work.
#[derive(serde::Serialize, serde::Deserialize)]
struct Preservation {
    task_id: String,
    base: String,
    tree: String,
    patch_sha256: String,
    #[serde(default)]
    cleanup_allowed: bool,
}

pub(super) const FULL_SCOPE: &[&str] = &[
    "--",
    ".",
    ":(exclude,glob)**/.mcp-trash/**",
    ":(exclude,glob)**/.runtime/**",
];

pub async fn collect(
    lease: &Lease,
    runtime: &RuntimeState,
    success: bool,
    redactor: &Redactor,
) -> io::Result<Option<IsolationResult>> {
    let Some(isolation) = &lease.isolation else {
        return Ok(None);
    };
    let mut result = IsolationResult {
        isolation_branch: isolation.branch.clone(),
        worktree_prepare_ms: isolation.worktree_prepare_ms,
        ..Default::default()
    };
    if !isolation.worktree_path.exists() {
        return Err(io::Error::other(
            "isolation worktree is missing; recovery cannot be verified",
        ));
    }
    let collected = if let Some(title) = &isolation.commit_title {
        if success {
            collect_commit(lease, isolation, runtime, title, &mut result).await
        } else {
            Err(io::Error::other(
                "task did not pass acceptance; isolated checkout retained",
            ))
        }
    } else {
        collect_preserved(lease, runtime, success, redactor, &mut result).await
    };
    match collected {
        Ok(()) => Ok(Some(result)),
        Err(error) => {
            result.artifact_status = Some("worktree_retained".into());
            result.retained_worktree = Some(isolation.worktree_path.clone());
            result.preservation_error =
                Some(redactor.redact(crate::redact::TextKind::Output, &error.to_string()));
            Ok(Some(result))
        }
    }
}

pub(super) fn validate_commit_title(title: &str) -> io::Result<()> {
    let valid = title.split_once(": ").is_some_and(|(prefix, description)| {
        let prefix = prefix.strip_suffix('!').unwrap_or(prefix);
        let kind = prefix
            .split_once('(')
            .map_or(Some(prefix), |(kind, scope)| {
                scope
                    .strip_suffix(')')
                    .filter(|scope| !scope.trim().is_empty() && !scope.contains(['(', ')']))
                    .map(|_| kind)
            });
        kind.is_some_and(|kind| {
            !kind.is_empty() && kind.bytes().all(|byte| byte.is_ascii_lowercase())
        }) && !description.trim().is_empty()
    });
    if !valid || title != title.trim() || title.chars().any(char::is_control) || title.len() > 512 {
        return Err(io::Error::other(
            "commit_title must be a single Conventional Commits title",
        ));
    }
    Ok(())
}

async fn verify_commit_scope(
    lease: &Lease,
    isolation: &Isolation,
    runtime: &RuntimeState,
    tree: &str,
) -> io::Result<()> {
    let scope = lease
        .active_root
        .strip_prefix(&isolation.worktree_path)
        .map_err(|_| io::Error::other("task scope escaped isolation worktree"))?;
    let mut changes = isolation_git(&isolation.repo_root, runtime);
    changes.args([
        "diff",
        "--name-only",
        "--no-renames",
        &isolation.base,
        tree,
        "--",
    ]);
    if !scope.as_os_str().is_empty() {
        let mut outside = std::ffi::OsString::from(":(exclude,literal)");
        for (index, component) in scope.components().enumerate() {
            if index != 0 {
                outside.push("/");
            }
            outside.push(component.as_os_str());
        }
        if !checked(changes.arg(outside), "verify commit scope", 4096)
            .await?
            .is_empty()
        {
            return Err(io::Error::other(
                "delivery commit has changes outside the task scope",
            ));
        }
    }
    let internal = checked(
        isolation_git(&isolation.repo_root, runtime).args([
            "diff",
            "--name-only",
            "--no-renames",
            &isolation.base,
            tree,
            "--",
            ":(glob)**/.mcp-trash/**",
            ":(glob)**/.runtime/**",
        ]),
        "verify delivery excludes internal files",
        4096,
    )
    .await?;
    if !internal.is_empty() {
        return Err(io::Error::other("delivery commit contains internal files"));
    }
    Ok(())
}

fn delivery_ref(lease: &Lease) -> String {
    format!("refs/gemlatch/deliveries/{}", lease.task_id)
}

async fn verify_delivery_ref(
    lease: &Lease,
    isolation: &Isolation,
    runtime: &RuntimeState,
    title: &str,
) -> io::Result<(String, String)> {
    let reference = delivery_ref(lease);
    let commit = object_id(
        isolation_git(&isolation.repo_root, runtime).args([
            "rev-parse",
            "--verify",
            &format!("{reference}^{{commit}}"),
        ]),
        "read retained delivery commit",
    )
    .await?;
    for (format, expected) in [
        ("--format=%P", isolation.base.as_str()),
        ("--format=%s", title),
    ] {
        let actual = checked(
            isolation_git(&isolation.repo_root, runtime).args(["show", "-s", format, &commit]),
            "verify delivery commit identity",
            4096,
        )
        .await?;
        if actual.trim_end_matches(['\r', '\n']) != expected {
            return Err(io::Error::other(
                "delivery commit does not match the requested base or title",
            ));
        }
    }
    let tree = object_id(
        isolation_git(&isolation.repo_root, runtime)
            .args(["rev-parse", &format!("{commit}^{{tree}}")]),
        "read retained delivery tree",
    )
    .await?;
    verify_commit_scope(lease, isolation, runtime, &tree).await?;
    Ok((commit, tree))
}

async fn capture_commit_tree(isolation: &Isolation, runtime: &RuntimeState) -> io::Result<String> {
    let ignored = checked(
        isolation_git(&isolation.worktree_path, runtime)
            .args([
                "ls-files",
                "--others",
                "--ignored",
                "--exclude-standard",
                "--directory",
            ])
            .args(FULL_SCOPE),
        "check for ignored checkout files",
        4096,
    )
    .await?;
    if ignored
        .lines()
        .any(|path| !matches!(path, "target" | "target/") || !is_shared_target_link(isolation))
    {
        return Err(io::Error::other(
            "isolated checkout contains ignored files; checkout retained",
        ));
    }
    let changes = checked(
        isolation_git(&isolation.worktree_path, runtime)
            .env("GIT_OPTIONAL_LOCKS", "0")
            .args(["status", "--porcelain", "--untracked-files=normal"])
            .args(FULL_SCOPE),
        "check whether the isolated commit matches the checkout",
        64 * 1024,
    )
    .await?;
    if changes.is_empty() {
        return object_id(
            isolation_git(&isolation.worktree_path, runtime).args(["rev-parse", "HEAD^{tree}"]),
            "read clean isolated commit tree",
        )
        .await;
    }
    capture_tree(isolation, runtime, false).await
}

pub async fn retained_commit_matches(root: &Path, task_id: &str, sha: &str) -> bool {
    if crate::runtime_state::validate_task_id(task_id).is_err() {
        return false;
    }
    let reference = format!("refs/gemlatch/deliveries/{task_id}^{{commit}}");
    object_id(
        git(root).args(["rev-parse", "--verify", &reference]),
        "verify delivery reference",
    )
    .await
    .is_ok_and(|commit| commit == sha)
}

async fn collect_commit(
    lease: &Lease,
    isolation: &Isolation,
    runtime: &RuntimeState,
    title: &str,
    result: &mut IsolationResult,
) -> io::Result<()> {
    verify_location(isolation)?;
    let root = &isolation.worktree_path;
    let branch = checked(
        isolation_git(root, runtime).args(["symbolic-ref", "--short", "HEAD"]),
        "verify isolation branch",
        4096,
    )
    .await?;
    if branch.trim() != isolation.branch {
        return Err(io::Error::other("isolated worktree HEAD changed branches"));
    }
    let tree = capture_commit_tree(isolation, runtime).await?;
    verify_commit_scope(lease, isolation, runtime, &tree).await?;
    let base_tree = object_id(
        isolation_git(root, runtime).args(["rev-parse", &format!("{}^{{tree}}", isolation.base)]),
        "read delivery base tree",
    )
    .await?;
    if base_tree == tree {
        return Err(io::Error::other(
            "isolated checkout has no changes to commit",
        ));
    }
    let head = object_id(
        isolation_git(root, runtime).args(["rev-parse", "HEAD"]),
        "read isolated HEAD",
    )
    .await?;
    let reference = delivery_ref(lease);
    let already_recorded = verify_delivery_ref(lease, isolation, runtime, title).await;
    if already_recorded.is_err() {
        let commit = if head == isolation.base {
            object_id(
                isolation_git(root, runtime).args([
                    "commit-tree",
                    &tree,
                    "-p",
                    &isolation.base,
                    "-m",
                    title,
                ]),
                "create isolated delivery commit",
            )
            .await?
        } else {
            let identity = checked(
                isolation_git(root, runtime).args(["show", "-s", "--format=%P%n%T%n%s", &head]),
                "verify existing isolated commit",
                4096,
            )
            .await?;
            if identity.trim_end_matches(['\r', '\n'])
                != format!("{}\n{tree}\n{title}", isolation.base)
            {
                return Err(io::Error::other(
                    "isolated commit must match the base, requested title and current files",
                ));
            }
            head
        };
        checked(
            isolation_git(root, runtime).args(["update-ref", &reference, &commit, ""]),
            "retain isolated delivery commit",
            4096,
        )
        .await?;
    }
    let (commit, committed_tree) = verify_delivery_ref(lease, isolation, runtime, title).await?;
    if committed_tree != tree {
        return Err(io::Error::other(
            "recorded delivery commit differs from the isolated files",
        ));
    }
    result.artifact_status = Some("verified_commit".into());
    result.delivery_repo_root = Some(isolation.repo_root.clone());
    result.delivery_tree = Some(committed_tree);
    result.merge_command = Some(format!("git cherry-pick {commit}"));
    result.commit_sha = Some(commit);
    Ok(())
}

async fn collect_preserved(
    lease: &Lease,
    runtime: &RuntimeState,
    success: bool,
    redactor: &Redactor,
    result: &mut IsolationResult,
) -> io::Result<()> {
    let isolation = lease.isolation.as_ref().expect("isolation checked");
    verify_location(isolation)?;
    let private = private_directory(lease, runtime).await?;
    // Invalidate a previous cleanup receipt before capturing a new attempt.
    private_write(
        &private.join("manifest.json"),
        &serde_json::to_vec_pretty(&Preservation {
            task_id: lease.task_id.clone(),
            base: isolation.base.clone(),
            tree: String::new(),
            patch_sha256: String::new(),
            cleanup_allowed: false,
        })?,
    )?;
    let full_tree = current_tree(isolation, runtime).await?;
    let base_tree = object_id(
        isolation_git(&isolation.worktree_path, runtime)
            .args(["rev-parse", &format!("{}^{{tree}}", isolation.base)]),
        "read isolation base tree",
    )
    .await?;
    let recovery = private.join("recovery.patch");
    export_patch(isolation, runtime, &full_tree, FULL_SCOPE, &recovery).await?;
    let digest = patch_digest(&recovery)?;
    let rebuilt = replay_patch(isolation, runtime, &isolation.worktree_path, &recovery).await?;
    if rebuilt != full_tree {
        return Err(io::Error::other(
            "recovery patch did not reconstruct the complete worktree tree",
        ));
    }
    let mut preservation = Preservation {
        task_id: lease.task_id.clone(),
        base: isolation.base.clone(),
        tree: full_tree.clone(),
        patch_sha256: digest.clone(),
        cleanup_allowed: false,
    };
    private_write(
        &private.join("manifest.json"),
        &serde_json::to_vec_pretty(&preservation)?,
    )?;
    result.recovery_path = Some(recovery);
    result.recovery_sha256 = Some(digest);
    result.artifact_status = Some(
        if base_tree == full_tree {
            "empty"
        } else {
            "verified"
        }
        .into(),
    );

    // Preserve first, then reject unexpected histories. No error path loses data.
    let branch = checked(
        isolation_git(&isolation.worktree_path, runtime).args(["symbolic-ref", "--short", "HEAD"]),
        "verify isolation branch",
        4096,
    )
    .await?;
    if branch.trim() != isolation.branch {
        return Err(io::Error::other(
            "isolated worktree HEAD changed branches; worktree retained",
        ));
    }
    checked(
        isolation_git(&isolation.worktree_path, runtime).args([
            "merge-base",
            "--is-ancestor",
            &isolation.base,
            "HEAD",
        ]),
        "verify isolation base ancestry",
        4096,
    )
    .await?;
    let scope = lease
        .active_root
        .strip_prefix(&isolation.worktree_path)
        .map_err(|_| io::Error::other("task scope escaped isolation worktree"))?;
    let scope = if scope.as_os_str().is_empty() {
        std::ffi::OsString::from(".")
    } else {
        // Git uses '/' as the pathspec separator on every platform. Preserve
        // literal Unix backslashes and non-Unicode names without lossy decoding.
        let mut literal = std::ffi::OsString::from(":(literal)");
        for (index, component) in scope.components().enumerate() {
            if index != 0 {
                literal.push("/");
            }
            literal.push(component.as_os_str());
        }
        literal
    };
    let scopes = [
        std::ffi::OsString::from("--"),
        scope,
        std::ffi::OsString::from(":(exclude,glob)**/.mcp-trash/**"),
        std::ffi::OsString::from(":(exclude,glob)**/.runtime/**"),
    ];
    let deliverable_tree = capture_tree(isolation, runtime, false).await?;
    let delivery_path = private.join("delivery.patch");
    export_patch(
        isolation,
        runtime,
        &deliverable_tree,
        &scopes,
        &delivery_path,
    )
    .await?;
    // Identical bytes applied to the same base already rebuilt full_tree above.
    // Check the persisted delivery before reusing that verification.
    let delivery_tree = if patch_digest(&delivery_path)? == preservation.patch_sha256 {
        rebuilt
    } else {
        replay_patch(isolation, runtime, &isolation.worktree_path, &delivery_path).await?
    };
    result.delivery_tree = Some(delivery_tree.clone());
    let diagnostic_size = fs::metadata(&delivery_path)?.len();
    result.delivery_patch_path = Some(delivery_path);
    let stat = checked(
        isolation_git(&isolation.worktree_path, runtime).args([
            "diff",
            "--no-ext-diff",
            "--no-textconv",
            "--stat=80,55,100",
            &isolation.base,
            &delivery_tree,
        ]),
        "summarize complete delivery",
        64 * 1024,
    )
    .await?;
    result.diff_stat = redactor.redact(crate::redact::TextKind::Source, &stat);
    let mut diagnostic_cmd =
        diff_command(isolation, runtime, &delivery_tree, FULL_SCOPE, false, None);
    let diagnostic = if diagnostic_size > MAX_DIAGNOSTIC_BYTES as u64 {
        None
    } else {
        checked(
            &mut diagnostic_cmd,
            "render delivery preview",
            MAX_DIAGNOSTIC_BYTES,
        )
        .await
        .ok()
    };
    let path = runtime.reports().join(format!(
        "{}.{}",
        lease.task_id,
        if success { "patch" } else { "failed.patch" }
    ));
    let (diagnostic, applicable) = if let Some(diagnostic) = diagnostic {
        let binary = diagnostic.contains("Binary files ");
        let (diagnostic, hits) = redactor.redact_diff(&diagnostic);
        if hits == 0 && !binary {
            (diagnostic, true)
        } else {
            (
                format!(
                    "# Inspection only: redacted or binary content; use the private verified recovery artifact.\n{diagnostic}"
                ),
                false,
            )
        }
    } else {
        (
            "# Preview unavailable; use the complete private verified delivery patch.\n".into(),
            false,
        )
    };
    write_atomic(&path, diagnostic.as_bytes())?;
    result.patch_path = Some(path);
    result.patch_applicable = applicable;
    if success && !isolation.export_patch_only && delivery_tree != base_tree {
        let commit = object_id(
            isolation_git(&isolation.worktree_path, runtime).args([
                "commit-tree",
                &delivery_tree,
                "-p",
                &isolation.base,
                "-m",
                &format!("GemLatch task {}", lease.task_id),
            ]),
            "create complete scoped delivery commit",
        )
        .await?;
        // Keep the synthetic delivery reachable without rewriting the task's history.
        checked(
            isolation_git(&isolation.worktree_path, runtime).args([
                "update-ref",
                &format!("refs/gemlatch/deliveries/{}", lease.task_id),
                &commit,
            ]),
            "retain delivery commit",
            4096,
        )
        .await?;
        let committed_tree = object_id(
            isolation_git(&isolation.worktree_path, runtime)
                .args(["rev-parse", &format!("{commit}^{{tree}}")]),
            "verify delivery commit tree",
        )
        .await?;
        if committed_tree != delivery_tree {
            return Err(io::Error::other("delivery commit tree mismatch"));
        }
        result.merge_command = Some(format!("git cherry-pick {commit}"));
        result.commit_sha = Some(commit);
    }
    preservation.cleanup_allowed = true;
    private_write(
        &private.join("manifest.json"),
        &serde_json::to_vec_pretty(&preservation)?,
    )?;
    Ok(())
}

fn verify_location(isolation: &Isolation) -> io::Result<()> {
    if fs::canonicalize(&isolation.worktree_path)? != isolation.worktree_path {
        return Err(io::Error::other("isolated workspace changed location"));
    }
    Ok(())
}

async fn object_id(cmd: &mut Command, label: &str) -> io::Result<String> {
    let id = checked(cmd, label, 4096).await?.trim().to_owned();
    if !matches!(id.len(), 40 | 64) || !id.bytes().all(|c| c.is_ascii_hexdigit()) {
        return Err(io::Error::other("Git returned an invalid object ID"));
    }
    Ok(id)
}

async fn current_tree(isolation: &Isolation, runtime: &RuntimeState) -> io::Result<String> {
    capture_tree(isolation, runtime, true).await
}

async fn capture_tree(
    isolation: &Isolation,
    runtime: &RuntimeState,
    include_ignored: bool,
) -> io::Result<String> {
    let temporary = tempfile::tempdir()?;
    let index = temporary.path().join("index");
    checked(
        isolation_git(&isolation.worktree_path, runtime)
            .env("GIT_INDEX_FILE", &index)
            .args(["read-tree", "HEAD"]),
        "initialize preservation index",
        4096,
    )
    .await?;
    let mut add = isolation_git(&isolation.worktree_path, runtime);
    add.env("GIT_INDEX_FILE", &index).args(["add", "-A"]);
    if include_ignored {
        add.arg("--force");
    }
    checked(
        add.args(FULL_SCOPE),
        "capture complete isolated changes",
        4096,
    )
    .await?;
    object_id(
        isolation_git(&isolation.worktree_path, runtime)
            .env("GIT_INDEX_FILE", &index)
            .arg("write-tree"),
        "capture isolated tree",
    )
    .await
}

fn diff_command<S: AsRef<std::ffi::OsStr>>(
    isolation: &Isolation,
    runtime: &RuntimeState,
    tree: &str,
    scope: &[S],
    binary: bool,
    output: Option<&Path>,
) -> Command {
    let mut cmd = isolation_git(&isolation.worktree_path, runtime);
    cmd.args([
        "diff",
        "--no-ext-diff",
        "--no-textconv",
        "--no-color",
        "--full-index",
    ]);
    if binary {
        cmd.arg("--binary");
    }
    if let Some(output) = output {
        let mut option = std::ffi::OsString::from("--output=");
        option.push(strip_verbatim_prefix(output));
        cmd.arg(option);
    }
    cmd.args([&isolation.base, tree]).args(scope);
    cmd
}

async fn export_patch<S: AsRef<std::ffi::OsStr>>(
    isolation: &Isolation,
    runtime: &RuntimeState,
    tree: &str,
    scope: &[S],
    path: &Path,
) -> io::Result<()> {
    let parent = path
        .parent()
        .ok_or_else(|| io::Error::other("missing private parent"))?;
    let temporary = tempfile::NamedTempFile::new_in(parent)?;
    let mut cmd = diff_command(
        isolation,
        runtime,
        tree,
        scope,
        true,
        Some(temporary.path()),
    );
    checked(&mut cmd, "export complete isolated changes", 4096).await?;
    temporary.as_file().sync_all()?;
    temporary.persist(path).map_err(|error| error.error)?;
    #[cfg(unix)]
    fs::File::open(parent)?.sync_all()?;
    Ok(())
}

fn patch_digest(path: &Path) -> io::Result<String> {
    use std::io::Read;
    let mut file = fs::File::open(path)?;
    let mut digest = Sha256::new();
    let mut bytes = [0; 32 * 1024];
    loop {
        let count = file.read(&mut bytes)?;
        if count == 0 {
            return Ok(crate::read_output::sha256_finish_hex(digest));
        }
        digest.update(&bytes[..count]);
    }
}

async fn replay_patch(
    isolation: &Isolation,
    runtime: &RuntimeState,
    root: &Path,
    patch: &Path,
) -> io::Result<String> {
    let temporary = tempfile::tempdir()?;
    let index = temporary.path().join("index");
    checked(
        isolation_git(root, runtime)
            .env("GIT_INDEX_FILE", &index)
            .args(["read-tree", &isolation.base]),
        "initialize recovery verification",
        4096,
    )
    .await?;
    if fs::metadata(patch)?.len() != 0 {
        checked(
            isolation_git(root, runtime)
                .env("GIT_INDEX_FILE", &index)
                .args(["apply", "--cached", "--binary", "--whitespace=nowarn", "--"])
                .arg(strip_verbatim_prefix(patch)),
            "verify recovery patch application",
            4096,
        )
        .await?;
    }
    object_id(
        isolation_git(root, runtime)
            .env("GIT_INDEX_FILE", &index)
            .arg("write-tree"),
        "verify recovered tree",
    )
    .await
}

async fn private_directory(lease: &Lease, runtime: &RuntimeState) -> io::Result<PathBuf> {
    let parent = make_directory(&runtime.reports().join("recovery"))?;
    let directory = make_directory(&parent.join(&lease.task_id))?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(&directory, fs::Permissions::from_mode(0o700))?;
        fs::File::open(&parent)?.sync_all()?;
        fs::File::open(runtime.reports())?.sync_all()?;
    }
    #[cfg(windows)]
    {
        // Remove inherited access before writing raw content. Resolve the token's
        // SID, never interpolate a user name into a shell command.
        let identity = checked(
            Command::new("whoami").args(["/user", "/fo", "csv", "/nh"]),
            "resolve recovery artifact owner",
            4096,
        )
        .await?;
        let sid = identity
            .trim()
            .split(',')
            .next_back()
            .unwrap_or("")
            .trim_matches('"');
        if !sid.starts_with("S-1-")
            || !sid
                .bytes()
                .all(|b| b.is_ascii_digit() || b == b'S' || b == b'-')
        {
            return Err(io::Error::other(
                "could not establish recovery artifact owner",
            ));
        }
        checked(
            Command::new("icacls")
                .arg(strip_verbatim_prefix(&directory))
                .args(["/inheritance:r", "/grant:r", &format!("*{sid}:(OI)(CI)F")]),
            "restrict local recovery artifact access",
            4096,
        )
        .await?;
    }
    Ok(directory)
}

fn private_write(path: &Path, bytes: &[u8]) -> io::Result<()> {
    use std::io::Write;
    let mut temporary = tempfile::NamedTempFile::new_in(
        path.parent()
            .ok_or_else(|| io::Error::other("missing private parent"))?,
    )?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        temporary
            .as_file()
            .set_permissions(fs::Permissions::from_mode(0o600))?;
    }
    temporary.write_all(bytes)?;
    temporary.as_file().sync_all()?;
    temporary.persist(path).map_err(|e| e.error)?;
    #[cfg(unix)]
    fs::File::open(path.parent().expect("private parent checked"))?.sync_all()?;
    Ok(())
}

fn verified_preservation(
    lease: &Lease,
    runtime: &RuntimeState,
) -> io::Result<(Preservation, PathBuf)> {
    use std::io::Read;
    let isolation = lease.isolation.as_ref().expect("isolation checked");
    let directory = runtime.reports().join("recovery").join(&lease.task_id);
    let manifest_path = directory.join("manifest.json");
    let patch_path = directory.join("recovery.patch");
    for path in [&manifest_path, &patch_path] {
        if !fs::symlink_metadata(path)?.file_type().is_file() {
            return Err(io::Error::other(
                "recovery artifact is not an ordinary file; worktree retained",
            ));
        }
    }
    let mut manifest = Vec::new();
    fs::File::open(manifest_path)?
        .take(16 * 1024 + 1)
        .read_to_end(&mut manifest)?;
    if manifest.len() > 16 * 1024 {
        return Err(io::Error::other("recovery manifest exceeds budget"));
    }
    let manifest: Preservation = serde_json::from_slice(&manifest)?;
    if !manifest.cleanup_allowed
        || manifest.task_id != lease.task_id
        || manifest.base != isolation.base
        || manifest.patch_sha256 != patch_digest(&patch_path)?
    {
        return Err(io::Error::other(
            "recovery artifact no longer matches worktree; worktree retained",
        ));
    }
    Ok((manifest, patch_path))
}

async fn verify_cleanup(lease: &Lease, runtime: &RuntimeState) -> io::Result<()> {
    let isolation = lease.isolation.as_ref().expect("isolation checked");
    if let Some(title) = &isolation.commit_title {
        let tree = capture_commit_tree(isolation, runtime).await?;
        let (_, committed_tree) = verify_delivery_ref(lease, isolation, runtime, title).await?;
        if committed_tree != tree {
            return Err(io::Error::other(
                "isolated files no longer match the delivery commit",
            ));
        }
        return Ok(());
    }
    let tree = current_tree(isolation, runtime).await?;
    let base_tree = object_id(
        isolation_git(&isolation.worktree_path, runtime)
            .args(["rev-parse", &format!("{}^{{tree}}", isolation.base)]),
        "read cleanup base",
    )
    .await?;
    if tree == base_tree {
        return Ok(());
    }
    let (manifest, patch) = verified_preservation(lease, runtime)?;
    if manifest.tree != tree
        || replay_patch(isolation, runtime, &isolation.worktree_path, &patch).await? != tree
    {
        return Err(io::Error::other(
            "recovery tree no longer matches worktree; worktree retained",
        ));
    }
    Ok(())
}

fn missing_git_metadata(root: &Path) -> io::Result<bool> {
    match fs::symlink_metadata(root.join(".git")) {
        Ok(_) => Ok(false),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(true),
        Err(error) => Err(error),
    }
}

/// Recognize a partially removed checkout without trying to use its missing Git index.
pub async fn verified_checkout_remnants(
    lease: &Lease,
    runtime: &RuntimeState,
    expected_commit: Option<&str>,
) -> io::Result<bool> {
    let Some(isolation) = &lease.isolation else {
        return Ok(false);
    };
    if !isolation.worktree_path.is_dir() || !missing_git_metadata(&isolation.worktree_path)? {
        return Ok(false);
    }
    verify_location(isolation)?;
    if let Some(title) = &isolation.commit_title {
        let Some(expected) = expected_commit else {
            return Ok(false);
        };
        let (commit, _) = verify_delivery_ref(lease, isolation, runtime, title).await?;
        if commit != expected {
            return Err(io::Error::other(
                "delivery reference no longer matches the saved report",
            ));
        }
        return Ok(true);
    }
    let (manifest, patch) = verified_preservation(lease, runtime)?;
    if replay_patch(isolation, runtime, &isolation.repo_root, &patch).await? != manifest.tree {
        return Err(io::Error::other(
            "preserved patch does not replay to its saved tree",
        ));
    }
    Ok(true)
}

pub async fn remove(lease: &Lease, runtime: &RuntimeState) -> io::Result<()> {
    let Some(isolation) = &lease.isolation else {
        return Ok(());
    };
    if isolation.worktree_path.exists() {
        if fs::canonicalize(&isolation.worktree_path)? != isolation.worktree_path {
            return Err(io::Error::other("refusing to remove a relocated worktree"));
        }
        let mut last = None;
        for delay in [0, 100, 300, 800] {
            tokio::time::sleep(Duration::from_millis(delay)).await;
            if !isolation.worktree_path.try_exists()? {
                last = None;
                break;
            }
            if missing_git_metadata(&isolation.worktree_path)? {
                return Err(io::Error::other(
                    "checkout Git metadata is missing; remaining files retained",
                ));
            }
            verify_cleanup(lease, runtime).await?;
            if is_shared_target_link(isolation) {
                fs::remove_dir(isolation.worktree_path.join("target"))?;
            }
            match checked(
                isolation_git(&isolation.repo_root, runtime)
                    .args(["worktree", "remove", "--force", "--"])
                    .arg(strip_verbatim_prefix(&isolation.worktree_path)),
                "remove isolation worktree",
                16 * 1024,
            )
            .await
            {
                Ok(_) => {
                    last = None;
                    break;
                }
                Err(error) => last = Some(error),
            }
        }
        if let Some(error) = last {
            return Err(error);
        }
    }
    checked(
        isolation_git(&isolation.repo_root, runtime).args(["worktree", "prune"]),
        "prune isolation worktree registration",
        16 * 1024,
    )
    .await?;
    if isolation.private_cargo_target
        && let Some(target) = &isolation.cargo_target_dir
    {
        let expected = isolation
            .worktree_path
            .with_file_name(format!("{}-target", lease.task_id));
        if target == &expected
            && fs::canonicalize(target).as_ref().ok() == Some(target)
            && fs::read_to_string(target.join(".gemlatch-owner"))
                .is_ok_and(|owner| owner == lease.task_id)
            && let Err(error) = fs::remove_dir_all(target)
        {
            eprintln!(
                "could not clean private Cargo target {}: {error}",
                target.display()
            );
        }
    }
    release_target_pool(lease);
    Ok(())
}

pub fn retain_unsubmitted_checkout(lease: &Lease, runtime: &RuntimeState) -> io::Result<()> {
    let mut retained = lease.clone();
    retained.worker_pid = None;
    retained.expires_at = Utc::now();
    runtime.retain_checkout(&retained)?;
    release_target_pool(&retained);
    Ok(())
}

fn release_target_pool(lease: &Lease) {
    if let Some(isolation) = &lease.isolation
        && isolation.pooled_cargo_target
        && let Some(lock) = &isolation.cargo_target_lock
        && fs::read_to_string(lock)
            .ok()
            .and_then(|text| text.lines().next().map(str::to_owned))
            .as_deref()
            == Some(lease.task_id.as_str())
    {
        let _ = fs::remove_file(lock);
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum CheckoutRegistration {
    Ready,
    Initializing,
    Locked,
}

async fn checkout_registration(
    lease: &Lease,
    runtime: &RuntimeState,
) -> io::Result<Option<CheckoutRegistration>> {
    let Some(isolation) = &lease.isolation else {
        return Ok(None);
    };
    let worktrees = checked(
        isolation_git(&isolation.repo_root, runtime).args([
            "worktree",
            "list",
            "--porcelain",
            "-z",
        ]),
        "check initializing worktree",
        1024 * 1024,
    )
    .await?;
    let expected_branch = format!("branch refs/heads/{}", isolation.branch);
    let expected_head = format!("HEAD {}", isolation.base);
    Ok(worktrees.split("\0\0").find_map(|record| {
        let mut fields = record.split('\0');
        let path = fields.next()?.strip_prefix("worktree ")?;
        if !fs::canonicalize(path).is_ok_and(|path| path == isolation.worktree_path) {
            return None;
        }
        let mut branch = false;
        let mut head = false;
        let mut state = CheckoutRegistration::Ready;
        for field in fields {
            branch |= field == expected_branch;
            head |= field == expected_head;
            if field == "locked initializing" {
                state = CheckoutRegistration::Initializing;
            } else if field == "locked"
                || field.starts_with("locked ")
                || field.starts_with("prunable")
            {
                state = CheckoutRegistration::Locked;
            }
        }
        (branch && head).then_some(state)
    }))
}

/// Recognize Git's reservation for a checkout that did not finish initializing.
pub async fn is_initializing_checkout(lease: &Lease, runtime: &RuntimeState) -> io::Result<bool> {
    Ok(checkout_registration(lease, runtime).await? == Some(CheckoutRegistration::Initializing))
}

/// Only called after a successful `worktree add -b` and failed task insertion.
pub async fn discard_unsubmitted_branch(lease: &Lease, runtime: &RuntimeState) -> io::Result<()> {
    let Some(isolation) = &lease.isolation else {
        return Ok(());
    };
    let reference = format!("refs/heads/{}", isolation.branch);
    let branches = checked(
        isolation_git(&isolation.repo_root, runtime).args([
            "worktree",
            "list",
            "--porcelain",
            "-z",
        ]),
        "check worktree branch ownership",
        1024 * 1024,
    )
    .await?;
    if branches
        .split('\0')
        .any(|line| line.strip_prefix("branch ") == Some(&reference))
    {
        return Err(io::Error::other(
            "branch is checked out in another worktree",
        ));
    }
    checked(
        isolation_git(&isolation.repo_root, runtime).args([
            "update-ref",
            "-d",
            &reference,
            &isolation.base,
        ]),
        "remove unsubmitted branch at its original base",
        4096,
    )
    .await?;
    Ok(())
}

async fn checked(cmd: &mut Command, label: &str, limit: usize) -> io::Result<String> {
    let result = run_with_capture(
        std::mem::replace(cmd, Command::new("git")),
        30_000,
        limit,
        CaptureMode::Prefix,
        CancellationToken::new(),
    )
    .await?;
    checked_stdout(result, label)
}

fn checked_stdout(result: ProcessResult, label: &str) -> io::Result<String> {
    if result.exit_code != Some(0)
        || result.timed_out
        || result.cancelled
        || result.stdout_truncated
    {
        return Err(io::Error::other(format!(
            "{label} failed (exit {:?}, timed out {}, truncated {})",
            result.exit_code, result.timed_out, result.stdout_truncated
        )));
    }
    Ok(result.stdout)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn checkout_timeout_reuses_only_the_exact_complete_worktree() {
        let temp = tempfile::tempdir().unwrap();
        let parent = fs::canonicalize(temp.path()).unwrap();
        let repo = parent.join("repo");
        fs::create_dir(&repo).unwrap();
        let repo = fs::canonicalize(repo).unwrap();
        let runtime = RuntimeState::open(&parent, 3006).unwrap();
        checked(
            isolation_git(&repo, &runtime).arg("init"),
            "init test repo",
            4096,
        )
        .await
        .unwrap();
        fs::write(repo.join("fixture.txt"), "baseline\n").unwrap();
        checked(
            isolation_git(&repo, &runtime).args(["add", "fixture.txt"]),
            "stage baseline",
            4096,
        )
        .await
        .unwrap();
        checked(
            isolation_git(&repo, &runtime).args(["commit", "-m", "baseline"]),
            "commit baseline",
            4096,
        )
        .await
        .unwrap();
        let base = object_id(
            isolation_git(&repo, &runtime).args(["rev-parse", "HEAD"]),
            "read baseline",
        )
        .await
        .unwrap();
        let worktree = parent.join("task_cafe");
        let mut lease = Lease {
            task_id: "task_cafe".into(),
            original_root: repo.clone(),
            active_root: worktree.clone(),
            worker_pid: None,
            expires_at: Utc::now(),
            isolation: Some(Isolation {
                repo_root: repo.clone(),
                worktree_path: worktree.clone(),
                branch: "gemlatch/task_cafe".into(),
                base,
                export_patch_only: false,
                commit_title: None,
                cargo_target_dir: None,
                private_cargo_target: false,
                pooled_cargo_target: false,
                cargo_target_lock: None,
                worktree_prepare_ms: 0,
            }),
        };
        create(&lease, &runtime).await.unwrap();
        let timeout = || ProcessResult {
            exit_code: Some(0),
            stdout: String::new(),
            stderr: String::new(),
            duration_ms: CHECKOUT_TIMEOUT_MS,
            timed_out: true,
            cancelled: false,
            truncated: false,
            stdout_truncated: false,
            stderr_truncated: false,
            stdout_total_bytes: 0,
            stderr_total_bytes: 0,
            stdout_omitted_bytes: 0,
            stderr_omitted_bytes: 0,
        };
        finish_create(&lease, &runtime, timeout()).await.unwrap();
        checked(
            isolation_git(&repo, &runtime)
                .args(["worktree", "lock", "--reason", "initializing", "--"])
                .arg(strip_verbatim_prefix(&worktree)),
            "simulate Git dying before unlock",
            4096,
        )
        .await
        .unwrap();
        finish_create(&lease, &runtime, timeout()).await.unwrap();
        assert!(
            checkout_registration(&lease, &runtime).await.unwrap()
                == Some(CheckoutRegistration::Ready)
        );

        lease.isolation.as_mut().unwrap().branch = "gemlatch/other_task".into();
        assert!(finish_create(&lease, &runtime, timeout()).await.is_err());
        lease.isolation.as_mut().unwrap().branch = "gemlatch/task_cafe".into();
        fs::remove_file(worktree.join("fixture.txt")).unwrap();
        let result = finish_create(&lease, &runtime, timeout())
            .await
            .unwrap_err();
        assert_eq!(result.kind(), io::ErrorKind::TimedOut);
        assert!(result.to_string().contains("index or working files"));
        runtime.set_lease_for(&lease).unwrap();
        retain_unsubmitted_checkout(&lease, &runtime).unwrap();
        assert!(runtime.lease_for(&lease.task_id).unwrap().is_none());
        assert!(
            parent
                .join(".runtime/3006/retained-checkouts/task_cafe.json")
                .is_file()
        );
        assert!(worktree.is_dir());
        assert_eq!(
            fs::read_to_string(repo.join("fixture.txt")).unwrap(),
            "baseline\n"
        );
    }

    #[test]
    fn target_pool_bounds_slots_and_reuses_released_slot() {
        let temp = tempfile::tempdir().unwrap();
        let base = "a".repeat(40);
        let (first_target, first_lock) =
            acquire_target_pool_slots(temp.path(), &base, "task_one", 2)
                .unwrap()
                .expect("first slot");
        let (second_target, second_lock) =
            acquire_target_pool_slots(temp.path(), &base, "task_two", 2)
                .unwrap()
                .expect("second slot");
        assert_ne!(first_target, second_target);
        assert_ne!(first_lock, second_lock);
        assert!(
            acquire_target_pool_slots(temp.path(), &base, "task_three", 2)
                .unwrap()
                .is_none()
        );
        let contents = fs::read_to_string(&first_lock).unwrap();
        assert!(contents.starts_with("task_one\n"));
        assert!(contents.lines().nth(1).unwrap().parse::<u32>().is_ok());

        fs::remove_file(&first_lock).unwrap();
        let (reused_target, reused_lock) =
            acquire_target_pool_slots(temp.path(), &base, "task_three", 2)
                .unwrap()
                .expect("released slot");
        assert_eq!(reused_target, first_target);
        assert_eq!(reused_lock, first_lock);
        assert!(
            fs::read_to_string(reused_lock)
                .unwrap()
                .starts_with("task_three\n")
        );
    }
}
