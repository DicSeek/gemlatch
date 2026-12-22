use std::fs::{self, File, OpenOptions, TryLockError};
use std::io;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::time::Duration;

use gemlatch::{cdp::CdpClient, local_http::get_json};
use serde_json::{Value, json};
use tokio::process::Command;
use tokio::time::{Instant, sleep, timeout};

use super::{AppResult, cli::BrowserAction};

const PROBE_TIMEOUT: Duration = Duration::from_secs(1);
const SHUTDOWN_TIMEOUT: Duration = Duration::from_secs(10);

fn lock(directory: &Path) -> io::Result<Option<File>> {
    let file = OpenOptions::new()
        .create(true)
        .truncate(false)
        .read(true)
        .write(true)
        .open(directory.join("manager.lock"))?;
    match file.try_lock() {
        Ok(()) => Ok(Some(file)),
        Err(TryLockError::WouldBlock) => Ok(None),
        Err(TryLockError::Error(error)) => Err(error),
    }
}

async fn endpoint(marker: &str) -> Option<(u16, String)> {
    let mut lines = marker.lines();
    let port = lines
        .next()?
        .parse::<u16>()
        .ok()
        .filter(|port| *port != 0)?;
    let path = lines.next()?;
    let id = path.strip_prefix("/devtools/browser/")?;
    if id.is_empty()
        || !id
            .bytes()
            .all(|byte| byte.is_ascii_hexdigit() || byte == b'-')
    {
        return None;
    }
    let url = format!("ws://127.0.0.1:{port}{path}");
    let version = get_json::<Value>(port, "/json/version", PROBE_TIMEOUT)
        .await
        .ok()?;
    (version["webSocketDebuggerUrl"].as_str() == Some(url.as_str())).then_some((port, url))
}

async fn close(url: &str) -> AppResult<()> {
    let client = CdpClient::connect(url, PROBE_TIMEOUT).await?;
    let result = client.call("Browser.close", json!({}), PROBE_TIMEOUT).await;
    // Chromium can close the websocket before writing the command response.
    if let Err(error) = result
        && CdpClient::connect(url, PROBE_TIMEOUT).await.is_ok()
    {
        return Err(error.into());
    }
    Ok(())
}

async fn shutdown_signal() -> io::Result<()> {
    #[cfg(unix)]
    {
        use tokio::signal::unix::{SignalKind, signal};
        let mut terminate = signal(SignalKind::terminate())?;
        tokio::select! {
            result = tokio::signal::ctrl_c() => result,
            _ = terminate.recv() => Ok(()),
        }
    }
    #[cfg(not(unix))]
    tokio::signal::ctrl_c().await
}

async fn start(directory: &Path, executable: Option<PathBuf>, headed: bool) -> AppResult<()> {
    let executable = executable
        .or_else(|| std::env::var_os("CLOAKBROWSER_BINARY_PATH").map(PathBuf::from))
        .ok_or("set --executable or CLOAKBROWSER_BINARY_PATH to the installed browser binary")?
        .canonicalize()?;
    fs::create_dir_all(directory)?;
    let directory = directory.canonicalize()?;
    let _lock = lock(&directory)?.ok_or("this browser instance is already managed")?;
    let state_file = directory.join("endpoint.json");
    match fs::remove_file(&state_file) {
        Ok(()) => (),
        Err(error) if error.kind() == io::ErrorKind::NotFound => (),
        Err(error) => return Err(error.into()),
    }
    let profile = directory.join("profile");
    let marker = profile.join("DevToolsActivePort");
    let previous = match fs::read_to_string(&marker) {
        Ok(marker) => marker,
        Err(error) if error.kind() == io::ErrorKind::NotFound => String::new(),
        Err(error) => return Err(error.into()),
    };
    if endpoint(&previous).await.is_some() {
        return Err("this profile already has a live browser".into());
    }
    let mut profile_arg = std::ffi::OsString::from("--user-data-dir=");
    profile_arg.push(&profile);
    let mut command = Command::new(executable);
    command
        .arg(profile_arg)
        .args([
            "--remote-debugging-address=127.0.0.1",
            "--remote-debugging-port=0",
            "about:blank",
        ])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .kill_on_drop(true);
    if !headed {
        command.arg("--headless");
        #[cfg(windows)]
        command.creation_flags(windows_sys::Win32::System::Threading::CREATE_NO_WINDOW);
    }
    let mut child = command.spawn()?;
    let interrupt = shutdown_signal();
    tokio::pin!(interrupt);
    let ready = async {
        loop {
            if let Some(status) = child.try_wait()? {
                return Err(format!("browser exited before CDP was ready ({status}); check the installation and license").into());
            }
            if let Ok(current) = fs::read_to_string(&marker)
                && current != previous
                && let Some(endpoint) = endpoint(&current).await
            {
                return Ok::<_, Box<dyn std::error::Error + Send + Sync>>(endpoint);
            }
            sleep(Duration::from_millis(100)).await;
        }
    };
    let (port, url) = tokio::select! {
        ready = timeout(Duration::from_secs(20), ready) => ready??,
        result = &mut interrupt => {
            result?;
            child.kill().await?;
            return Ok(());
        }
    };
    gemlatch::runtime_state::write_json(
        &state_file,
        &json!({
            "url":url,"headless":!headed
        }),
    )?;
    println!(
        "{}",
        json!({"status":"ready","cdp_port":port,"headless":!headed})
    );
    tokio::select! {
        status = child.wait() => {
            let status = status?;
            if !status.success() {
                return Err(format!("browser exited with {status}").into());
            }
        }
        result = interrupt => {
            result?;
            close(&url).await?;
            timeout(SHUTDOWN_TIMEOUT, child.wait()).await??;
        }
    }
    Ok(())
}

pub(super) async fn run(directory: &Path, action: BrowserAction) -> AppResult<()> {
    if let BrowserAction::Start { executable, headed } = action {
        return start(directory, executable, headed).await;
    }
    if !directory.try_exists()? || lock(directory)?.is_some() {
        println!("{}", json!({"status":"stopped"}));
        return Ok(());
    }
    let current =
        fs::read_to_string(directory.join("profile/DevToolsActivePort")).unwrap_or_default();
    let state = fs::read(directory.join("endpoint.json"))
        .ok()
        .and_then(|bytes| serde_json::from_slice::<Value>(&bytes).ok());
    let browser = if let Some(state) = state.as_ref() {
        endpoint(&current)
            .await
            .filter(|(_, url)| state["url"].as_str() == Some(url.as_str()))
    } else {
        None
    };
    if matches!(action, BrowserAction::Status) {
        let status = match browser {
            Some((port, _)) => {
                json!({"status":"ready","cdp_port":port,"headless":state.and_then(|s| s["headless"].as_bool())})
            }
            None if state.is_none() => json!({"status":"starting"}),
            None => json!({"status":"cdp_unavailable"}),
        };
        println!("{status}");
        return Ok(());
    }
    let (_, url) = browser.ok_or("browser CDP is unavailable; use Ctrl+C in its start session")?;
    close(&url).await?;
    let deadline = Instant::now() + SHUTDOWN_TIMEOUT;
    while lock(directory)?.is_none() {
        if Instant::now() >= deadline {
            return Err("browser has not finished closing".into());
        }
        sleep(Duration::from_millis(100)).await;
    }
    println!("{}", json!({"status":"stopped"}));
    Ok(())
}
