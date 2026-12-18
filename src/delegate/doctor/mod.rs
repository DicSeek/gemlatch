mod checks;

use std::env;
use std::path::{Path, PathBuf};
use std::time::Duration;

use axum::http::uri::Authority;
use serde::{Deserialize, Serialize};

use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::net::TcpStream;

use crate::local_http::get_json;

use super::session::HealthResponse;
use super::{CdpProbeResult, probe_cdp_status};
use checks::{TunnelProbe, build_doctor_report};

const MCP_PROTOCOL_VERSION: &str = "2025-11-25";
const WEB_LEAD_PROBE_TIMEOUT: Duration = Duration::from_secs(2);
const INVALID_LEAD_PROBE_KEY: &str = "doctor-invalid-probe-key";
const EXPECTED_KEY_LEN: usize = 43;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DoctorFormat {
    Text,
    Json,
}

#[derive(Clone, Debug)]
pub struct DoctorOptions {
    pub port: u16,
    pub cdp_port: u16,
    pub selectors_path: Option<PathBuf>,
    pub format: DoctorFormat,
    pub skip_cdp: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum DoctorCheckStatus {
    Pass,
    Warn,
    Fail,
    Skip,
}

impl DoctorCheckStatus {
    fn label(self) -> &'static str {
        match self {
            Self::Pass => "PASS",
            Self::Warn => "WARN",
            Self::Fail => "FAIL",
            Self::Skip => "SKIP",
        }
    }
}

#[derive(Clone, Debug, Serialize)]
pub struct DoctorCheck {
    pub name: String,
    pub status: DoctorCheckStatus,
    pub detail: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub hint: Option<String>,
}

#[derive(Debug, Clone, Serialize)]
pub struct WebLeadProbe {
    pub enabled: bool,
    pub max_global_workers: Option<usize>,
    pub invalid_key_status: Option<u16>,
    pub auth_initialize_ok: Option<bool>,
    pub secret_key_present: bool,
    pub lead_key_present: bool,
    pub keys_distinct: Option<bool>,
    pub detail: Option<String>,
}

#[derive(Clone, Debug, Serialize)]
struct DoctorReport {
    ok: bool,
    port: u16,
    cdp_port: u16,
    skip_cdp: bool,
    gateway: Option<HealthResponse>,
    #[serde(skip_serializing_if = "Option::is_none")]
    tunnel: Option<TunnelProbe>,
    #[serde(skip_serializing_if = "Option::is_none")]
    web_lead: Option<WebLeadProbe>,
    cdp: Option<CdpProbeResult>,
    checks: Vec<DoctorCheck>,
    next_steps: Vec<String>,
}

#[derive(Deserialize)]
struct NgrokResponse {
    tunnels: Vec<NgrokTunnel>,
}

#[derive(Deserialize)]
struct NgrokTunnel {
    public_url: Option<String>,
}

#[derive(Deserialize)]
#[serde(rename_all = "PascalCase")]
struct RuntimeState {
    tunnel: Option<RuntimeTunnel>,
}

#[derive(Deserialize)]
#[serde(rename_all = "PascalCase")]
struct RuntimeTunnel {
    id: u32,
    provider: Option<String>,
    domain: Option<String>,
}

fn https_origin(url: &str) -> Option<String> {
    let (scheme, rest) = url.trim().split_once("://")?;
    if !scheme.eq_ignore_ascii_case("https") {
        return None;
    }
    let raw_authority = rest.split(['/', '?', '#']).next()?;
    if raw_authority.contains(['@', '\\', '%']) {
        return None;
    }
    let authority: Authority = raw_authority.parse().ok()?;
    if authority.host().is_empty()
        || (authority.as_str() != authority.host() && authority.port_u16().is_none())
    {
        return None;
    }
    Some(format!("https://{authority}"))
}

async fn probe_ngrok(port: u16) -> Option<TunnelProbe> {
    let response: NgrokResponse = get_json(port, "/api/tunnels", Duration::from_millis(500))
        .await
        .ok()?;
    let origin = response
        .tunnels
        .iter()
        .filter_map(|tunnel| tunnel.public_url.as_deref())
        .find_map(https_origin)?;
    Some(TunnelProbe {
        active: true,
        provider: Some("ngrok".into()),
        public_origin: Some(origin),
        source: Some("ngrok_api".into()),
    })
}

#[cfg(unix)]
fn process_alive(id: u32) -> bool {
    let Ok(pid) = libc::pid_t::try_from(id) else {
        return false;
    };
    // Signal zero queries the process without delivering a signal.
    (unsafe { libc::kill(pid, 0) }) == 0
        || std::io::Error::last_os_error().raw_os_error() == Some(libc::EPERM)
}

#[cfg(windows)]
fn process_alive(id: u32) -> bool {
    use windows_sys::Win32::Foundation::{CloseHandle, STILL_ACTIVE};
    use windows_sys::Win32::System::Threading::{
        GetExitCodeProcess, OpenProcess, PROCESS_QUERY_LIMITED_INFORMATION,
    };

    // The handle remains valid until closed, and exit_code is writable for the query.
    unsafe {
        let handle = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, id);
        if handle.is_null() {
            return false;
        }
        let mut exit_code = 0;
        let queried = GetExitCodeProcess(handle, &mut exit_code);
        CloseHandle(handle);
        queried != 0 && exit_code == STILL_ACTIVE as u32
    }
}

#[cfg(not(any(unix, windows)))]
fn process_alive(_id: u32) -> bool {
    true
}

async fn read_runtime_tunnel(base: &Path) -> Option<TunnelProbe> {
    let path = base.join(".runtime").join("processes.json");
    if !tokio::fs::symlink_metadata(&path).await.ok()?.is_file() {
        return None;
    }
    let bytes = tokio::fs::read(path).await.ok()?;
    let tunnel = serde_json::from_slice::<RuntimeState>(&bytes)
        .ok()?
        .tunnel?;
    let provider = tunnel
        .provider
        .map(|provider| provider.trim().to_owned())
        .filter(|provider| {
            !provider.is_empty()
                && provider
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || matches!(b, b' ' | b'-' | b'_'))
        });
    let public_origin = tunnel.domain.as_deref().and_then(|domain| {
        let domain = domain.trim();
        if domain.contains("://") {
            https_origin(domain)
        } else {
            https_origin(&format!("https://{domain}"))
        }
    });
    if (provider.is_none() && public_origin.is_none())
        || tunnel.id == 0
        || !process_alive(tunnel.id)
    {
        return None;
    }
    Some(TunnelProbe {
        active: true,
        provider,
        public_origin,
        source: Some("runtime_state".into()),
    })
}

async fn probe_local_tunnel(gateway_ok: bool) -> Option<TunnelProbe> {
    if let Some(tunnel) = probe_ngrok(4040).await {
        return Some(tunnel);
    }
    if !gateway_ok {
        return None;
    }
    if let Ok(cwd) = env::current_dir()
        && let Some(tunnel) = read_runtime_tunnel(&cwd).await
    {
        return Some(tunnel);
    }
    let exe = env::current_exe().ok()?;
    read_runtime_tunnel(exe.parent()?).await
}

fn mcp_initialize_payload() -> String {
    serde_json::json!({
        "jsonrpc": "2.0",
        "id": 1,
        "method": "initialize",
        "params": {
            "protocolVersion": MCP_PROTOCOL_VERSION,
            "capabilities": {},
            "clientInfo": {
                "name": "gemlatch-doctor",
                "version": env!("CARGO_PKG_VERSION"),
            }
        }
    })
    .to_string()
}

fn is_valid_key_format(key: &str) -> bool {
    key.len() == EXPECTED_KEY_LEN
        && key
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_'))
}

async fn post_mcp_status(port: u16, path: &str, body: &str, timeout: Duration) -> Option<u16> {
    let fut = async move {
        let mut stream = TcpStream::connect(("127.0.0.1", port)).await.ok()?;
        let request = format!(
            "POST {path} HTTP/1.1\r\n\
             Host: 127.0.0.1:{port}\r\n\
             Connection: close\r\n\
             Accept: application/json, text/event-stream\r\n\
             Content-Type: application/json\r\n\
             MCP-Protocol-Version: {MCP_PROTOCOL_VERSION}\r\n\
             Content-Length: {}\r\n\
             \r\n\
             {body}",
            body.len()
        );
        stream.write_all(request.as_bytes()).await.ok()?;
        stream.flush().await.ok()?;

        let mut reader = BufReader::new(stream);
        let mut status_line = String::new();
        let n = reader.read_line(&mut status_line).await.ok()?;
        if n == 0 || status_line.len() > 4096 {
            return None;
        }
        status_line.split_whitespace().nth(1)?.parse::<u16>().ok()
    };
    tokio::time::timeout(timeout, fut).await.ok().flatten()
}

async fn read_trimmed_key_file(path: &Path) -> Option<String> {
    if !tokio::fs::symlink_metadata(path).await.ok()?.is_file() {
        return None;
    }
    let content = tokio::fs::read_to_string(path).await.ok()?;
    Some(content.trim().to_owned()).filter(|s| !s.is_empty())
}

async fn read_key_in_bases(bases: &[PathBuf], filename: &str) -> Option<String> {
    for base in bases {
        for candidate in [base.join(".runtime").join(filename), base.join(filename)] {
            if let Some(key) = read_trimmed_key_file(&candidate).await {
                return Some(key);
            }
        }
    }
    None
}

fn local_key_search_bases() -> Vec<PathBuf> {
    let mut bases = Vec::with_capacity(2);
    if let Ok(cwd) = env::current_dir() {
        bases.push(cwd);
    }
    if let Ok(exe) = env::current_exe()
        && let Some(parent) = exe.parent()
    {
        bases.push(parent.to_path_buf());
    }
    bases
}

async fn probe_web_lead_with_bases(
    port: u16,
    health: Option<&HealthResponse>,
    bases: &[PathBuf],
) -> Option<WebLeadProbe> {
    let health = health?;
    let enabled = health.web_lead.unwrap_or(false);
    let max_global_workers = health.max_global_workers;
    let payload = mcp_initialize_payload();
    let invalid_key_status = post_mcp_status(
        port,
        &format!("/mcp/lead/{INVALID_LEAD_PROBE_KEY}"),
        &payload,
        WEB_LEAD_PROBE_TIMEOUT,
    )
    .await;

    let secret_key = read_key_in_bases(bases, "secret.key").await;
    let lead_key = read_key_in_bases(bases, "lead.key").await;
    let secret_key_present = secret_key.is_some();
    let lead_key_present = lead_key.is_some();
    let keys_distinct = match (secret_key.as_deref(), lead_key.as_deref()) {
        (Some(secret), Some(lead)) => Some(secret != lead),
        _ => None,
    };

    let mut detail = None;
    let auth_initialize_ok = if enabled {
        match lead_key.as_deref() {
            Some(lead) if !is_valid_key_format(lead) => {
                detail = Some(
                    "Local lead.key does not match expected 43-character URL-safe format.".into(),
                );
                None
            }
            Some(_) if keys_distinct == Some(false) => None,
            Some(lead) => {
                let status = post_mcp_status(
                    port,
                    &format!("/mcp/lead/{lead}"),
                    &payload,
                    WEB_LEAD_PROBE_TIMEOUT,
                )
                .await;
                status.map(|code| code == 200)
            }
            None => None,
        }
    } else {
        None
    };

    drop(secret_key);
    drop(lead_key);

    Some(WebLeadProbe {
        enabled,
        max_global_workers,
        invalid_key_status,
        auth_initialize_ok,
        secret_key_present,
        lead_key_present,
        keys_distinct,
        detail,
    })
}

async fn probe_web_lead(port: u16, health: Option<&HealthResponse>) -> Option<WebLeadProbe> {
    let bases = local_key_search_bases();
    probe_web_lead_with_bases(port, health, &bases).await
}

pub async fn run_doctor(opts: DoctorOptions) -> i32 {
    let health_res = get_json::<HealthResponse>(opts.port, "/health", Duration::from_secs(2))
        .await
        .map_err(|e| e.to_string());
    let gateway_ok = health_res
        .as_ref()
        .is_ok_and(|health| health.status == "ok");
    let health_ref = if gateway_ok {
        health_res.as_ref().ok()
    } else {
        None
    };
    let (tunnel_res, web_lead_res, cdp_res) = tokio::join!(
        probe_local_tunnel(gateway_ok),
        probe_web_lead(opts.port, health_ref),
        async {
            if opts.skip_cdp {
                None
            } else {
                Some(probe_cdp_status(opts.cdp_port, opts.selectors_path.as_deref()).await)
            }
        }
    );
    let report = build_doctor_report(&opts, health_res, tunnel_res, web_lead_res, cdp_res);

    match opts.format {
        DoctorFormat::Json => {
            println!(
                "{}",
                serde_json::to_string_pretty(&report).unwrap_or_default()
            );
        }
        DoctorFormat::Text => print_text_report(&report),
    }

    if report.ok { 0 } else { 1 }
}

fn print_text_report(report: &DoctorReport) {
    for check in &report.checks {
        println!(
            "[{}] {}: {}",
            check.status.label(),
            check.name,
            check.detail
        );
        if let Some(hint) = &check.hint {
            println!("  Hint: {hint}");
        }
    }
    if report.ok {
        let warnings = report
            .checks
            .iter()
            .filter(|c| c.status == DoctorCheckStatus::Warn)
            .count();
        let ports = format!(
            "port={}, cdp_port={}, skip_cdp={}",
            report.port, report.cdp_port, report.skip_cdp
        );
        if warnings == 0 {
            println!("Summary: all active checks passed ({ports}).");
        } else {
            println!("Summary: all required checks passed ({ports}, warnings={warnings}).");
        }
    } else {
        let failures = report
            .checks
            .iter()
            .filter(|c| c.status == DoctorCheckStatus::Fail)
            .count();
        println!(
            "Summary: {failures} check(s) failed; resolve the Hint(s) above and re-run `gemlatch doctor`."
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
    use tokio::net::TcpListener;

    #[tokio::test]
    async fn ngrok_probe_uses_loopback_and_keeps_only_the_https_origin() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let server = tokio::spawn(async move {
            let (mut stream, _) = listener.accept().await.unwrap();
            let mut reader = BufReader::new(&mut stream);
            let mut request = String::new();
            reader.read_line(&mut request).await.unwrap();
            assert_eq!(request, "GET /api/tunnels HTTP/1.1\r\n");
            loop {
                request.clear();
                assert_ne!(reader.read_line(&mut request).await.unwrap(), 0);
                if request == "\r\n" {
                    break;
                }
            }
            let body = r#"{"tunnels":[{"public_url":"http://insecure.example"},{"public_url":"https://account@invalid.example/"},{"public_url":"https://public.example:8443/some/path?tag=private#fragment"}]}"#;
            let response = format!(
                "HTTP/1.1 200 OK\r\nContent-Length: {}\r\n\r\n{body}",
                body.len()
            );
            stream.write_all(response.as_bytes()).await.unwrap();
        });
        let tunnel = probe_ngrok(port).await.unwrap();
        assert!(tunnel.active);
        assert_eq!(tunnel.provider.as_deref(), Some("ngrok"));
        assert_eq!(
            tunnel.public_origin.as_deref(),
            Some("https://public.example:8443")
        );
        assert_eq!(tunnel.source.as_deref(), Some("ngrok_api"));
        server.await.unwrap();
    }

    #[tokio::test]
    async fn runtime_tunnel_uses_live_metadata_and_rejects_invalid_state() {
        let dir = tempfile::tempdir().unwrap();
        assert!(read_runtime_tunnel(dir.path()).await.is_none());
        let runtime = dir.path().join(".runtime");
        std::fs::create_dir(&runtime).unwrap();
        let state = runtime.join("processes.json");
        let id = std::process::id();
        let metadata = serde_json::json!({
            "Tunnel": { "Id": id, "Provider": "cloudflared", "Domain": "HTTPS://public.example/path?query" }
        });
        std::fs::write(&state, metadata.to_string()).unwrap();
        let tunnel = read_runtime_tunnel(dir.path()).await.unwrap();
        assert!(tunnel.active);
        assert_eq!(tunnel.provider.as_deref(), Some("cloudflared"));
        assert_eq!(
            tunnel.public_origin.as_deref(),
            Some("https://public.example")
        );
        assert_eq!(tunnel.source.as_deref(), Some("runtime_state"));

        for metadata in [
            serde_json::json!({"Tunnel": null}),
            serde_json::json!({"Tunnel": {"Id": 0, "Provider": "cloudflared"}}),
            serde_json::json!({"Tunnel": {"Id": id, "Provider": " ", "Domain": ""}}),
        ] {
            std::fs::write(&state, metadata.to_string()).unwrap();
            assert!(read_runtime_tunnel(dir.path()).await.is_none());
        }
    }

    #[tokio::test]
    async fn web_lead_probe_checks_dual_keys_and_never_leaks_secrets() {
        let dir = tempfile::tempdir().unwrap();
        let runtime = dir.path().join(".runtime");
        std::fs::create_dir(&runtime).unwrap();
        let secret = "S".repeat(EXPECTED_KEY_LEN);
        let lead = "L".repeat(EXPECTED_KEY_LEN);
        std::fs::write(runtime.join("secret.key"), format!("{secret}\n")).unwrap();
        std::fs::write(runtime.join("lead.key"), format!("{lead}\n")).unwrap();

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let expected_lead = lead.clone();
        let server = tokio::spawn(async move {
            for _ in 0..2 {
                let (mut stream, _) = listener.accept().await.unwrap();
                let mut reader = BufReader::new(&mut stream);
                let mut req_line = String::new();
                reader.read_line(&mut req_line).await.unwrap();
                let mut header = String::new();
                loop {
                    header.clear();
                    if reader.read_line(&mut header).await.unwrap() == 0 || header == "\r\n" {
                        break;
                    }
                }
                let status = if req_line.contains(&format!("/mcp/lead/{expected_lead} ")) {
                    "200 OK"
                } else {
                    "404 Not Found"
                };
                let resp = format!("HTTP/1.1 {status}\r\nContent-Length: 2\r\n\r\n{{}}");
                stream.write_all(resp.as_bytes()).await.unwrap();
            }
        });

        let health = HealthResponse {
            managed_recovery: None,
            snapshot_recovery: None,
            lease_error: None,
            status: "ok".into(),
            version: Some("0.8.0".into()),
            tools: Some(10),
            delegate: Some(true),
            web_lead: Some(true),
            max_global_workers: Some(4),
            redaction: None,
            root: Some("D:\\repo".into()),
            fs_mode: Some("sandbox".into()),
        };

        let probe = probe_web_lead_with_bases(port, Some(&health), &[dir.path().to_path_buf()])
            .await
            .unwrap();
        server.await.unwrap();

        assert!(probe.enabled);
        assert_eq!(probe.max_global_workers, Some(4));
        assert_eq!(probe.invalid_key_status, Some(404));
        assert_eq!(probe.auth_initialize_ok, Some(true));
        assert!(probe.secret_key_present);
        assert!(probe.lead_key_present);
        assert_eq!(probe.keys_distinct, Some(true));

        let opts = DoctorOptions {
            port,
            cdp_port: 9222,
            selectors_path: None,
            format: DoctorFormat::Json,
            skip_cdp: true,
        };
        let report = build_doctor_report(&opts, Ok(health), None, Some(probe), None);
        assert!(report.ok);
        let serialized = serde_json::to_string(&report).unwrap();
        assert!(!serialized.contains(&secret));
        assert!(!serialized.contains(&lead));
    }
}
