//! ego lite browser support via the TaskSpace API (`ego-browser` CLI).
//!
//! GemLatch normally drives Gemini Web through a raw loopback CDP WebSocket.
//! When that port is unavailable (for example ego lite started normally from
//! the taskbar, without `--remote-debugging-port`), GemLatch drives ego lite's
//! own TaskSpace API instead.
//!
//! ego's CLI executes one self-contained script per invocation: piped stdin is
//! not forwarded to the script and script stdout is redirected to the CLI's
//! stderr, so a long-lived stdio bridge is impossible. Instead every state
//! execution is one `ego-browser nodejs` process:
//!
//! 1. Rust writes `{space, state, args, out}` to a temp JSON file;
//! 2. spawns `ego-browser nodejs -e "globalThis.GEMLATCH_STATE='<args path>';
//!    await import('<runner script>')"`;
//! 3. the runner opens the task space, executes the state, and writes the JSON
//!    result to the `out` file;
//! 4. Rust reads the result after the process exits.
//!
//! [`crate::cdp`] translates CDP method calls onto these states so all
//! downstream Gemini DOM logic works unchanged.

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{LazyLock, Mutex};
use std::time::{Duration, Instant};

use serde_json::{Value, json};
use tokio::io::AsyncReadExt;

const RUNNER_SCRIPT: &str = include_str!("ego_runner.js");
const STATE_DIR: &str = "gemlatch-ego";
const NEGATIVE_CACHE_TTL: Duration = Duration::from_secs(30);
static RUN_SEQ: AtomicU64 = AtomicU64::new(0);

pub const DEFAULT_EGO_SPACE: &str = "GemLatch";
/// The ego task-space page label all CDP traffic is routed through.
pub const EGO_PAGE_LABEL: &str = "p1";
/// Synthetic CDP target id used for the ego task-space page. Stable so the
/// cross-process lease system and delegate session reuse keep working.
pub const EGO_TARGET_ID: &str = "ego-task-p1";

pub fn ego_space_name() -> String {
    std::env::var("GEMLATCH_EGO_SPACE")
        .ok()
        .map(|s| s.trim().to_owned())
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| DEFAULT_EGO_SPACE.to_owned())
}

fn parse_driver_mode(raw: Option<&str>) -> &'static str {
    match raw.map(|s| s.trim().to_ascii_lowercase()).as_deref() {
        Some("auto") => "auto",
        Some("ego") => "ego",
        _ => "cdp",
    }
}

/// `GEMLATCH_BROWSER_DRIVER`: `cdp` (default), `auto`, or `ego`.
pub fn driver_mode() -> String {
    parse_driver_mode(std::env::var("GEMLATCH_BROWSER_DRIVER").ok().as_deref()).to_owned()
}

fn parse_ego_release_enabled(raw: Option<&str>) -> bool {
    !matches!(raw.map(str::trim), Some("0"))
}

/// `GEMLATCH_EGO_RELEASE=0` disables handing the ego task space back to the
/// user after delegate work ends (default enabled).
pub fn ego_release_enabled() -> bool {
    parse_ego_release_enabled(std::env::var("GEMLATCH_EGO_RELEASE").ok().as_deref())
}

pub(crate) fn is_user_in_control_error(err: &str) -> bool {
    err.to_ascii_lowercase().contains("user_in_control")
}

pub(crate) fn ego_cli_installed() -> bool {
    find_ego_browser_cli().is_some()
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ResolvedDriver {
    Cdp,
    Ego,
}

async fn raw_cdp_probe_alive(cdp_port: u16) -> bool {
    crate::local_http::get_json::<Value>(cdp_port, "/json/version", Duration::from_millis(400))
        .await
        .is_ok()
}

/// Resolve which transport should serve CDP-style calls for this port.
///
/// - `GEMLATCH_BROWSER_DRIVER=cdp` (default): always the raw CDP port.
/// - `GEMLATCH_BROWSER_DRIVER=ego`: always the ego task-space driver (strict,
///   so a broken setup fails loudly instead of silently driving user tabs).
/// - `GEMLATCH_BROWSER_DRIVER=auto`: prefer the raw CDP port, fall back to ego
///   when the port is unreachable and the ego driver is usable.
pub async fn resolve_driver(cdp_port: u16) -> ResolvedDriver {
    match driver_mode().as_str() {
        "cdp" => ResolvedDriver::Cdp,
        "ego" => ResolvedDriver::Ego,
        _ => {
            if raw_cdp_probe_alive(cdp_port).await {
                ResolvedDriver::Cdp
            } else if ego_available_cached().await {
                ResolvedDriver::Ego
            } else {
                ResolvedDriver::Cdp
            }
        }
    }
}

static NEGATIVE: LazyLock<Mutex<Option<(Instant, String)>>> = LazyLock::new(|| Mutex::new(None));

fn mark_unavailable(err: &str) {
    if let Ok(mut neg) = NEGATIVE.lock() {
        *neg = Some((Instant::now(), err.to_owned()));
    }
}

fn clear_unavailable() {
    if let Ok(mut neg) = NEGATIVE.lock() {
        *neg = None;
    }
}

/// Cheap availability probe with a short negative cache so auto-detection does
/// not spawn a doomed `ego-browser` process on every call.
pub async fn ego_available_cached() -> bool {
    if let Ok(neg) = NEGATIVE.lock()
        && let Some((at, _)) = *neg
        && at.elapsed() < NEGATIVE_CACHE_TTL
    {
        return false;
    }
    match run_state("ping", json!({}), Duration::from_secs(30)).await {
        Ok(_) => true,
        Err(err) => {
            mark_unavailable(&err);
            false
        }
    }
}

pub fn last_unavailable_reason() -> Option<String> {
    NEGATIVE
        .lock()
        .ok()
        .and_then(|neg| neg.as_ref().map(|(_, e)| e.clone()))
}

// ---------------------------------------------------------------------------
// State execution
// ---------------------------------------------------------------------------

fn state_dir() -> PathBuf {
    std::env::temp_dir().join(STATE_DIR)
}

fn find_ego_browser_cli() -> Option<PathBuf> {
    let exe_names = if cfg!(windows) {
        vec!["ego-browser.exe", "ego-browser"]
    } else {
        vec!["ego-browser"]
    };
    if let Ok(path_env) = std::env::var("PATH") {
        for dir in std::env::split_paths(&path_env) {
            for name in &exe_names {
                let candidate = dir.join(name);
                if candidate.is_file() {
                    return Some(candidate);
                }
            }
        }
    }
    let home = std::env::var_os("USERPROFILE").or_else(|| std::env::var_os("HOME"))?;
    let candidates = [
        Path::new(&home).join(".local/share/ego/active_version_dir/ego-browser.exe"),
        Path::new(&home).join(".local/share/ego/active_version_dir/ego-browser"),
    ];
    candidates.into_iter().find(|c| c.is_file())
}

fn file_url(path: &Path) -> String {
    let text = path.to_string_lossy().replace('\\', "/");
    let mut url = String::from("file:///");
    for ch in text.strip_prefix('/').unwrap_or(&text).chars() {
        match ch {
            'A'..='Z' | 'a'..='z' | '0'..='9' | '/' | '.' | '_' | '-' | '~' | ':' => url.push(ch),
            _ => {
                let mut buf = [0u8; 4];
                for byte in ch.encode_utf8(&mut buf).as_bytes() {
                    url.push_str(&format!("%{byte:02X}"));
                }
            }
        }
    }
    url
}

fn fnv1a64(bytes: &[u8]) -> u64 {
    let mut hash: u64 = 0xcbf2_9ce4_8422_2325;
    for &b in bytes {
        hash ^= u64::from(b);
        hash = hash.wrapping_mul(0x0100_0000_01b3);
    }
    hash
}

fn utf8_tail(text: &str, max_bytes: usize) -> &str {
    if text.len() <= max_bytes {
        return text;
    }
    let mut start = text.len() - max_bytes;
    while start < text.len() && !text.is_char_boundary(start) {
        start += 1;
    }
    &text[start..]
}

fn write_runner_script() -> Result<PathBuf, String> {
    let dir = state_dir();
    std::fs::create_dir_all(&dir).map_err(|e| format!("failed to create ego state dir: {e}"))?;
    let digest = fnv1a64(RUNNER_SCRIPT.as_bytes());
    let path = dir.join(format!("gemlatch-ego-runner-{digest:016x}.mjs"));
    if path.is_file() {
        return Ok(path);
    }
    let seq = RUN_SEQ.fetch_add(1, Ordering::Relaxed);
    let tmp = dir.join(format!(
        "gemlatch-ego-runner-{}-{seq}.tmp",
        std::process::id()
    ));
    std::fs::write(&tmp, RUNNER_SCRIPT)
        .map_err(|e| format!("failed to write ego runner script: {e}"))?;
    match std::fs::rename(&tmp, &path) {
        Ok(()) => Ok(path),
        Err(err) => {
            let _ = std::fs::remove_file(&tmp);
            if path.is_file() {
                Ok(path)
            } else {
                Err(format!("failed to finalize ego runner script: {err}"))
            }
        }
    }
}

/// Execute one state in the default ego task space (`GEMLATCH_EGO_SPACE`).
pub async fn run_state(state: &str, args: Value, timeout: Duration) -> Result<Value, String> {
    let space = ego_space_name();
    run_state_in_space(&space, state, args, timeout).await
}

/// Execute one state in a specific ego task space. Each call runs a fresh
/// `ego-browser nodejs` process; the JSON result travels via a temp file.
pub struct TempFilesGuard([PathBuf; 2]);

impl Drop for TempFilesGuard {
    fn drop(&mut self) {
        for path in &self.0 {
            let _ = std::fs::remove_file(path);
        }
    }
}

pub(crate) async fn run_state_in_space(
    space: &str,
    state: &str,
    args: Value,
    timeout: Duration,
) -> Result<Value, String> {
    let dir = state_dir();
    std::fs::create_dir_all(&dir).map_err(|e| format!("failed to create ego state dir: {e}"))?;
    let stamp = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_nanos();
    let seq = RUN_SEQ.fetch_add(1, Ordering::Relaxed);
    let base = dir.join(format!("run-{}-{stamp}-{seq}", std::process::id()));
    let args_path = base.with_extension("args.json");
    let out_path = base.with_extension("out.json");
    let _temp_guard = TempFilesGuard([args_path.clone(), out_path.clone()]);
    let target_space = if space.trim().is_empty() {
        ego_space_name()
    } else {
        space.trim().to_owned()
    };
    let envelope = json!({
        "space": target_space,
        "state": state,
        "args": args,
        "out": out_path.to_string_lossy(),
    });
    std::fs::write(&args_path, envelope.to_string())
        .map_err(|e| format!("failed to write ego state args: {e}"))?;
    let _ = std::fs::remove_file(&out_path);

    let runner = write_runner_script()?;
    let Some(exe) = find_ego_browser_cli() else {
        let err = "ego-browser CLI not found (install ego lite or add it to PATH)".to_owned();
        mark_unavailable(&err);
        return Err(err);
    };
    let bootstrap = format!(
        "globalThis.GEMLATCH_STATE={}; await import('{}')",
        serde_json::to_string(&args_path.to_string_lossy()).unwrap_or_default(),
        file_url(&runner),
    );

    let mut child = match tokio::process::Command::new(&exe)
        .args(["nodejs", "-e", &bootstrap])
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::piped())
        .kill_on_drop(true)
        .spawn()
    {
        Ok(c) => c,
        Err(e) => {
            let err = format!("failed to spawn {}: {e}", exe.display());
            mark_unavailable(&err);
            return Err(err);
        }
    };

    let mut stderr_buf = Vec::new();
    let status = tokio::time::timeout(timeout, async {
        if let Some(mut stderr) = child.stderr.take() {
            let _ = stderr.read_to_end(&mut stderr_buf).await;
        }
        child.wait().await
    })
    .await;

    let mut availability_fault = false;
    let result = match status {
        Err(_) => {
            let _ = child.start_kill();
            availability_fault = state == "ping";
            Err(format!(
                "ego state '{state}' timed out after {} ms",
                timeout.as_millis()
            ))
        }
        Ok(Err(e)) => {
            availability_fault = true;
            Err(format!("ego state '{state}' failed to run: {e}"))
        }
        Ok(Ok(status)) => {
            let payload = std::fs::read(&out_path).ok();
            match payload
                .as_deref()
                .and_then(|bytes| serde_json::from_slice::<Value>(bytes).ok())
            {
                Some(Value::Null) | None => {
                    availability_fault = true;
                    let stderr_text = String::from_utf8_lossy(&stderr_buf);
                    let tail = utf8_tail(&stderr_text, 600);
                    Err(format!(
                        "ego state '{state}' produced no result (exit={}): {tail}",
                        status.code().unwrap_or_default()
                    ))
                }
                Some(value) => {
                    if value.get("ok").and_then(Value::as_bool) == Some(true) {
                        Ok(value.get("value").cloned().unwrap_or(Value::Null))
                    } else {
                        let code = value.get("code").and_then(Value::as_str);
                        let raw_err = value
                            .get("error")
                            .and_then(Value::as_str)
                            .unwrap_or("ego state failed");
                        let err = if code == Some("user_in_control")
                            && !is_user_in_control_error(raw_err)
                        {
                            format!("EGO_TASK_SPACE_USER_IN_CONTROL: {raw_err}")
                        } else {
                            raw_err.to_owned()
                        };
                        availability_fault = state == "ping" && !is_user_in_control_error(&err);
                        Err(err)
                    }
                }
            }
        }
    };
    let _ = std::fs::remove_file(&args_path);
    let _ = std::fs::remove_file(&out_path);

    match &result {
        Ok(_) => clear_unavailable(),
        Err(err) if availability_fault && !is_user_in_control_error(err) => {
            mark_unavailable(err);
        }
        Err(_) => {}
    }
    result
}

/// Hand the ego task space back to the user after delegate work ends
/// (`task.finish`). Keeps the working page alive for reuse and inspection.
pub async fn release_space() -> Result<Value, String> {
    run_state(
        "finish",
        json!({ "keep": [EGO_PAGE_LABEL] }),
        Duration::from_secs(60),
    )
    .await
}

/// Fetch the current page URL of the ego task-space page.
pub async fn current_page_url(space: &str) -> Result<String, String> {
    let value = run_state_in_space(space, "url", json!({}), Duration::from_secs(20)).await?;
    Ok(value.as_str().unwrap_or_default().to_owned())
}

/// Navigate the ego task-space page to a URL (used by the ego driver's
/// `open_tab` implementation).
pub async fn navigate_page(space: &str, url: &str) -> Result<(), String> {
    run_state_in_space(
        space,
        "goto",
        json!({ "url": url }),
        Duration::from_secs(40),
    )
    .await
    .map(|_| ())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn file_url_encodes_spaces_specials_and_keeps_drive_colon() {
        let url = file_url(Path::new(
            r"C:\Users\Icymo\AppData\Local\Temp\gemlatch ego's #1%20测试.mjs",
        ));
        assert!(url.starts_with("file:///C:/Users/Icymo/"), "{url}");
        assert!(!url.contains(' '));
        assert!(!url.contains('\''));
        assert!(!url.contains('#'));
        assert!(url.contains("%20"), "{url}");
        assert!(url.contains("%27"), "{url}");
        assert!(url.contains("%23"), "{url}");
        assert!(url.contains("%2520"), "{url}");
        assert!(url.ends_with(".mjs"), "{url}");
    }

    #[test]
    fn driver_mode_env_defaults_to_cdp_and_is_sanitized() {
        assert_eq!(parse_driver_mode(None), "cdp");
        assert_eq!(parse_driver_mode(Some("")), "cdp");
        assert_eq!(parse_driver_mode(Some("CDP")), "cdp");
        assert_eq!(parse_driver_mode(Some(" auto ")), "auto");
        assert_eq!(parse_driver_mode(Some(" ego ")), "ego");
        assert_eq!(parse_driver_mode(Some("unknown")), "cdp");
    }

    #[test]
    fn temp_files_guard_removes_files_on_drop() {
        let dir = std::env::temp_dir().join(format!("gemlatch-ego-guard-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let args = dir.join("args.json");
        let out = dir.join("out.json");
        std::fs::write(&args, "{}").unwrap();
        std::fs::write(&out, "{}").unwrap();
        {
            let _guard = TempFilesGuard([args.clone(), out.clone()]);
            assert!(args.exists());
            assert!(out.exists());
        }
        assert!(!args.exists());
        assert!(!out.exists());
        let _ = std::fs::remove_dir(&dir);
    }

    #[test]
    fn ego_release_enabled_rejects_only_zero() {
        assert!(parse_ego_release_enabled(None));
        assert!(parse_ego_release_enabled(Some("1")));
        assert!(parse_ego_release_enabled(Some("")));
        assert!(!parse_ego_release_enabled(Some("0")));
        assert!(!parse_ego_release_enabled(Some(" 0 ")));
        assert!(is_user_in_control_error(
            "EGO_TASK_SPACE_USER_IN_CONTROL: user has the space"
        ));
        assert!(is_user_in_control_error("user_in_control"));
        assert!(!is_user_in_control_error("ego state 'finish' timed out"));
    }

    #[test]
    fn utf8_tail_never_splits_multibyte_chars() {
        let text = "中文错误信息".repeat(120);
        let tail = utf8_tail(&text, 600);
        assert!(tail.len() <= 600);
        assert!(text.ends_with(tail));
    }
}
