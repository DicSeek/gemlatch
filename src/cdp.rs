//! Minimal pure-Rust Chrome DevTools Protocol (CDP) loopback client (no TLS).
use std::collections::HashMap;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use futures_util::{SinkExt, StreamExt};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use thiserror::Error;
use tokio::sync::{broadcast, mpsc, oneshot};
use tokio_tungstenite::tungstenite::Message;
use tokio_util::sync::CancellationToken;

use crate::local_http::{LocalHttpError, get_json, put_json, request_raw};

#[derive(Debug, Error)]
pub enum CdpError {
    #[error("ego page budget reached before opening a tab")]
    EgoPageBudget,
    #[error("non-loopback WebSocket URL is forbidden: {0}")]
    NonLoopbackWs(String),
    #[error("HTTP discovery error: {0}")]
    Http(#[from] LocalHttpError),
    #[error("WebSocket error: {0}")]
    Ws(#[from] tokio_tungstenite::tungstenite::Error),
    #[error("CDP connection closed")]
    Closed,
    #[error("CDP call '{method}' timed out after {timeout_ms} ms")]
    Timeout { method: String, timeout_ms: u64 },
    #[error("CDP protocol error: {0}")]
    Protocol(String),
    #[error("resource_limit: CDP {resource} exceeds {limit}")]
    ResourceLimit {
        resource: &'static str,
        limit: usize,
    },
    #[error("CDP JS exception: {0}")]
    JsException(String),
    #[error("ego browser error: {0}")]
    Ego(String),
}

impl CdpError {
    pub(crate) fn is_connection_fault(&self) -> bool {
        if let Self::Ego(detail) = self {
            // User takeover is not a transport fault: retrying or reconnecting
            // cannot help until the user hands the space back.
            return !crate::ego_bridge::is_user_in_control_error(detail);
        }
        matches!(self, Self::Closed | Self::Ws(_) | Self::Timeout { .. })
            || matches!(
                self,
                Self::Protocol(detail)
                    if detail.contains("Cannot find default execution context")
                        || detail.contains("Execution context was destroyed")
            )
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct CdpTarget {
    pub id: String,
    #[serde(rename = "type")]
    pub target_type: String,
    #[serde(default)]
    pub title: String,
    #[serde(default)]
    pub url: String,
    #[serde(rename = "webSocketDebuggerUrl")]
    pub web_socket_debugger_url: Option<String>,
}

pub async fn list_targets(cdp_port: u16, timeout: Duration) -> Result<Vec<CdpTarget>, CdpError> {
    match crate::ego_bridge::resolve_driver(cdp_port).await {
        crate::ego_bridge::ResolvedDriver::Ego => {
            ego_list_targets(false).await.map_err(CdpError::Ego)
        }
        crate::ego_bridge::ResolvedDriver::Cdp => {
            Ok(get_json(cdp_port, "/json/list", timeout).await?)
        }
    }
}

pub(crate) async fn list_recovery_targets(
    cdp_port: u16,
    ego: bool,
    timeout: Duration,
) -> Result<Vec<CdpTarget>, CdpError> {
    if ego {
        ego_list_targets(true).await.map_err(CdpError::Ego)
    } else {
        Ok(get_json(cdp_port, "/json/list", timeout).await?)
    }
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct EgoTab {
    target_id: String,
    title: String,
    url: String,
}

impl EgoTab {
    fn into_target(self, space: &str) -> CdpTarget {
        let address = format!("ego://{space}/{}", self.target_id);
        CdpTarget {
            id: address.clone(),
            target_type: "page".to_owned(),
            title: self.title,
            url: self.url,
            web_socket_debugger_url: Some(address),
        }
    }
}

async fn ego_list_targets(existing_only: bool) -> Result<Vec<CdpTarget>, String> {
    let space = crate::ego_bridge::ego_space_name();
    let tabs = crate::ego_bridge::run_state_in_space(
        &space,
        "list",
        json!({"existingOnly": existing_only}),
        Duration::from_secs(20),
    )
    .await?;
    let tabs: Vec<EgoTab> = serde_json::from_value(tabs).map_err(|err| err.to_string())?;
    Ok(tabs
        .into_iter()
        .map(|tab| tab.into_target(&space))
        .collect())
}

pub async fn open_tab(cdp_port: u16, url: &str, timeout: Duration) -> Result<CdpTarget, CdpError> {
    match crate::ego_bridge::resolve_driver(cdp_port).await {
        crate::ego_bridge::ResolvedDriver::Ego => {
            let space = crate::ego_bridge::ego_space_name();
            let tab = crate::ego_bridge::run_state_in_space(
                &space,
                "open",
                json!({ "url": url }),
                Duration::from_secs(45),
            )
            .await
            .map_err(CdpError::Ego)?;
            if tab["openRefusal"] == "page_budget" {
                return Err(CdpError::EgoPageBudget);
            }
            let tab: EgoTab =
                serde_json::from_value(tab).map_err(|err| CdpError::Ego(err.to_string()))?;
            Ok(tab.into_target(&space))
        }
        crate::ego_bridge::ResolvedDriver::Cdp => {
            let path = format!("/json/new?{url}");
            match put_json(cdp_port, &path, timeout).await {
                Ok(target) => Ok(target),
                Err(LocalHttpError::HttpStatus { status: 405, .. }) => {
                    Ok(get_json(cdp_port, &path, timeout).await?)
                }
                Err(error) => Err(error.into()),
            }
        }
    }
}

pub async fn activate_tab(
    cdp_port: u16,
    _target_id: &str,
    _timeout: Duration,
) -> Result<(), CdpError> {
    if matches!(
        crate::ego_bridge::resolve_driver(cdp_port).await,
        crate::ego_bridge::ResolvedDriver::Ego
    ) {
        // The task-space page is always the operative surface; no global
        // activation concept to emulate.
        return Ok(());
    }
    let target_id = _target_id;
    let timeout = _timeout;
    if target_id.is_empty() || target_id.contains(['/', '?', '#', ' ']) {
        return Err(CdpError::Protocol(format!(
            "invalid target_id: {target_id}"
        )));
    }
    let resp = request_raw(
        cdp_port,
        "GET",
        &format!("/json/activate/{target_id}"),
        None,
        timeout,
    )
    .await?;
    if (200..300).contains(&resp.status) {
        Ok(())
    } else {
        Err(LocalHttpError::HttpStatus {
            status: resp.status,
            body: resp.body,
        }
        .into())
    }
}

pub async fn close_tab(cdp_port: u16, target_id: &str, timeout: Duration) -> Result<(), CdpError> {
    if matches!(
        crate::ego_bridge::resolve_driver(cdp_port).await,
        crate::ego_bridge::ResolvedDriver::Ego
    ) {
        // Never close the shared task-space page; callers close tabs to prune
        // overflow tabs, which cannot exist in the ego driver.
        return Ok(());
    }
    if target_id.is_empty() || target_id.contains(['/', '?', '#', ' ']) {
        return Err(CdpError::Protocol(format!(
            "invalid target_id: {target_id}"
        )));
    }
    let resp = request_raw(
        cdp_port,
        "GET",
        &format!("/json/close/{target_id}"),
        None,
        timeout,
    )
    .await?;
    if (200..300).contains(&resp.status) {
        Ok(())
    } else {
        Err(LocalHttpError::HttpStatus {
            status: resp.status,
            body: resp.body,
        }
        .into())
    }
}

pub fn validate_loopback_ws(ws_url: &str) -> Result<(), CdpError> {
    let uri: axum::http::Uri = ws_url
        .parse()
        .map_err(|_| CdpError::NonLoopbackWs(ws_url.to_owned()))?;
    if uri.scheme_str() != Some("ws") {
        return Err(CdpError::NonLoopbackWs(ws_url.to_owned()));
    }
    let Some(authority) = uri.authority() else {
        return Err(CdpError::NonLoopbackWs(ws_url.to_owned()));
    };
    // Explicitly reject userinfo (e.g. ws://127.0.0.1:9222@evil.com/path).
    if authority.as_str().contains('@') {
        return Err(CdpError::NonLoopbackWs(ws_url.to_owned()));
    }
    if matches!(authority.host(), "127.0.0.1" | "localhost") {
        Ok(())
    } else {
        Err(CdpError::NonLoopbackWs(ws_url.to_owned()))
    }
}

// Bound aggregate queued payloads to 64 MiB and broadcast wire data to 8 MiB.
const OUTBOUND_MESSAGE_BYTES: usize = 2 * 1024 * 1024;
const EVENT_MESSAGE_BYTES: usize = 1024 * 1024;
const EVENT_CAPACITY: usize = 8;

type PendingMap = Arc<Mutex<HashMap<u64, oneshot::Sender<Result<Value, CdpError>>>>>;

struct PendingRequest<'a> {
    id: u64,
    pending: &'a PendingMap,
}

impl Drop for PendingRequest<'_> {
    fn drop(&mut self) {
        if let Ok(mut map) = self.pending.lock() {
            map.remove(&self.id);
        }
    }
}

#[derive(Clone, Debug)]
pub struct CdpEvent {
    pub method: String,
    pub params: Value,
}

pub struct CdpClient {
    inner: Inner,
}

pub(crate) struct WsClient {
    ws_url: String,
    next_id: AtomicU64,
    tx: mpsc::Sender<(u64, String)>,
    pending: PendingMap,
    events_tx: broadcast::Sender<CdpEvent>,
    closed: CancellationToken,
    _reader: tokio::task::JoinHandle<()>,
    _writer: tokio::task::JoinHandle<()>,
}

enum Inner {
    Ws(WsClient),
    Ego(EgoClient),
}

/// CDP-style client backed by the ego lite task-space bridge. CDP method
/// calls are translated onto the `ego-browser` line protocol (see
/// [`crate::ego_bridge`]) so downstream DOM logic is transport-agnostic.
struct EgoClient {
    space: String,
    target_id: String,
    pressed: std::sync::Mutex<Option<(f64, f64)>>,
    last_selector: std::sync::Mutex<Option<String>>,
    events_tx: std::sync::OnceLock<broadcast::Sender<CdpEvent>>,
}

impl EgoClient {
    async fn run_state(
        &self,
        state: &str,
        mut args: Value,
        timeout: Duration,
    ) -> Result<Value, String> {
        args["targetId"] = json!(self.target_id);
        crate::ego_bridge::run_state_in_space(&self.space, state, args, timeout).await
    }
}

impl CdpClient {
    pub async fn connect(ws_url: &str, connect_timeout: Duration) -> Result<Self, CdpError> {
        if let Some(rest) = ws_url.strip_prefix("ego://") {
            let (space, target_id) = rest
                .rsplit_once('/')
                .filter(|(space, target_id)| !space.is_empty() && !target_id.is_empty())
                .ok_or_else(|| CdpError::Ego(format!("invalid ego target URL: {ws_url}")))?;
            return Ok(Self {
                inner: Inner::Ego(EgoClient {
                    space: space.to_owned(),
                    target_id: target_id.to_owned(),
                    pressed: std::sync::Mutex::new(None),
                    last_selector: std::sync::Mutex::new(None),
                    events_tx: std::sync::OnceLock::new(),
                }),
            });
        }
        Ok(Self {
            inner: Inner::Ws(WsClient::connect(ws_url, connect_timeout).await?),
        })
    }
}

impl WsClient {
    async fn connect(ws_url: &str, connect_timeout: Duration) -> Result<WsClient, CdpError> {
        validate_loopback_ws(ws_url)?;
        let (ws_stream, _) = tokio::time::timeout(
            connect_timeout,
            tokio_tungstenite::connect_async_with_config(
                ws_url,
                Some(
                    tokio_tungstenite::tungstenite::protocol::WebSocketConfig::default()
                        .max_message_size(Some(crate::budgets::CDP_MESSAGE_BYTES))
                        .max_frame_size(Some(crate::budgets::CDP_MESSAGE_BYTES)),
                ),
                false,
            ),
        )
        .await
        .map_err(|_| CdpError::Timeout {
            method: "connect".into(),
            timeout_ms: connect_timeout.as_millis() as u64,
        })??;

        let (mut ws_sink, mut ws_source) = ws_stream.split();
        let (tx, mut rx) = mpsc::channel::<(u64, String)>(crate::budgets::CDP_PENDING);
        let pending: PendingMap = Arc::new(Mutex::new(HashMap::new()));
        let (events_tx, _) = broadcast::channel::<CdpEvent>(EVENT_CAPACITY);
        let closed = CancellationToken::new();

        let writer_pending = pending.clone();
        let writer_closed = closed.clone();
        let writer = tokio::spawn(async move {
            let write_requests = async {
                while let Some((id, text)) = rx.recv().await {
                    if !writer_pending.lock().is_ok_and(|map| map.contains_key(&id)) {
                        continue;
                    }
                    if ws_sink.send(Message::Text(text.into())).await.is_err() {
                        break;
                    }
                }
            };
            tokio::select! {
                biased;
                _ = writer_closed.cancelled() => {}
                _ = write_requests => {}
            }
            writer_closed.cancel();
            fail_all_pending(&writer_pending);
        });

        let reader_pending = pending.clone();
        let reader_events_tx = events_tx.clone();
        let reader_closed = closed.clone();
        let reader = tokio::spawn(async move {
            let read_responses = async {
                while let Some(item) = ws_source.next().await {
                    let msg = match item {
                        Ok(message) => message,
                        Err(tokio_tungstenite::tungstenite::Error::Capacity(_)) => {
                            fail_pending_limit(
                                &reader_pending,
                                "incoming message bytes",
                                crate::budgets::CDP_MESSAGE_BYTES,
                            );
                            break;
                        }
                        Err(_) => break,
                    };
                    let text = match msg {
                        Message::Text(t) => t.to_string(),
                        Message::Close(_) => break,
                        _ => continue,
                    };
                    let Ok(val) = serde_json::from_str::<Value>(&text) else {
                        continue;
                    };
                    let Some(id) = val.get("id").and_then(Value::as_u64) else {
                        if text.len() > EVENT_MESSAGE_BYTES {
                            fail_pending_limit(
                                &reader_pending,
                                "event message bytes",
                                EVENT_MESSAGE_BYTES,
                            );
                            break;
                        }
                        if let Some(method) = val.get("method").and_then(Value::as_str) {
                            let _ = reader_events_tx.send(CdpEvent {
                                method: method.to_owned(),
                                params: val.get("params").cloned().unwrap_or(Value::Null),
                            });
                        }
                        continue;
                    };
                    let waiter = reader_pending
                        .lock()
                        .ok()
                        .and_then(|mut map| map.remove(&id));
                    if let Some(waiter) = waiter {
                        if let Some(err) = val.get("error") {
                            let _ = waiter.send(Err(CdpError::Protocol(err.to_string())));
                        } else {
                            let result = val.get("result").cloned().unwrap_or(Value::Null);
                            let _ = waiter.send(Ok(result));
                        }
                    }
                }
            };
            tokio::select! {
                biased;
                _ = reader_closed.cancelled() => {}
                _ = read_responses => {}
            }
            reader_closed.cancel();
            fail_all_pending(&reader_pending);
        });

        Ok(WsClient {
            ws_url: ws_url.to_owned(),
            next_id: AtomicU64::new(1),
            tx,
            pending,
            events_tx,
            closed,
            _reader: reader,
            _writer: writer,
        })
    }

    pub async fn call(
        &self,
        method: &str,
        params: Value,
        timeout: Duration,
    ) -> Result<Value, CdpError> {
        let id = self.next_id.fetch_add(1, Ordering::Relaxed);
        let (resp_tx, resp_rx) = oneshot::channel();
        {
            let mut map = self.pending.lock().map_err(|_| CdpError::Closed)?;
            if self.closed.is_cancelled() {
                return Err(CdpError::Closed);
            }
            if map.len() >= crate::budgets::CDP_PENDING {
                return Err(CdpError::ResourceLimit {
                    resource: "concurrent requests",
                    limit: crate::budgets::CDP_PENDING,
                });
            }
            map.insert(id, resp_tx);
        }
        let _request = PendingRequest {
            id,
            pending: &self.pending,
        };
        let payload = crate::budgets::encode_json(
            &json!({ "id": id, "method": method, "params": params }),
            OUTBOUND_MESSAGE_BYTES,
        )
        .map_err(|_| CdpError::ResourceLimit {
            resource: "outgoing message bytes",
            limit: OUTBOUND_MESSAGE_BYTES,
        })?;
        let payload = String::from_utf8(payload).expect("JSON encoding always produces UTF-8");
        self.tx
            .try_send((id, payload))
            .map_err(|error| match error {
                mpsc::error::TrySendError::Full(_) => CdpError::ResourceLimit {
                    resource: "send queue",
                    limit: crate::budgets::CDP_PENDING,
                },
                mpsc::error::TrySendError::Closed(_) => CdpError::Closed,
            })?;
        match tokio::time::timeout(timeout, resp_rx).await {
            Ok(Ok(result)) => result,
            Ok(Err(_)) => Err(CdpError::Closed),
            Err(_) => Err(CdpError::Timeout {
                method: method.to_owned(),
                timeout_ms: timeout.as_millis() as u64,
            }),
        }
    }
}

impl CdpClient {
    pub(crate) async fn reconnect_for_observation(
        &mut self,
        timeout: Duration,
    ) -> Result<(), CdpError> {
        match &mut self.inner {
            Inner::Ws(ws) => {
                // Reuse the original page endpoint. Pending calls and queued frames belong
                // to the old connection and never transfer to the replacement.
                *ws = Box::pin(WsClient::connect(&ws.ws_url, timeout)).await?;
                Ok(())
            }
            Inner::Ego(ego) => {
                // Every call is a fresh ego process; reset one-shot state only.
                *ego.pressed.lock().unwrap_or_else(|e| e.into_inner()) = None;
                *ego.last_selector.lock().unwrap_or_else(|e| e.into_inner()) = None;
                Ok(())
            }
        }
    }

    pub async fn call(
        &self,
        method: &str,
        params: Value,
        timeout: Duration,
    ) -> Result<Value, CdpError> {
        match &self.inner {
            Inner::Ws(ws) => ws.call(method, params, timeout).await,
            Inner::Ego(ego) => ego_call(ego, method, &params, timeout).await,
        }
    }

    /// True when this client talks through the ego task-space driver instead
    /// of a raw CDP WebSocket. Callers use this to skip CDP-only flows (for
    /// example file-chooser interception, which cannot span separate
    /// `ego-browser` processes).
    pub fn is_ego(&self) -> bool {
        matches!(self.inner, Inner::Ego(_))
    }

    pub async fn navigate(&self, url: &str) -> Result<Value, CdpError> {
        self.call(
            "Page.navigate",
            json!({ "url": url }),
            Duration::from_secs(10),
        )
        .await
    }

    pub async fn bring_to_front(&self) -> Result<(), CdpError> {
        if self.is_ego()
            || self
                .eval_json("document.hasFocus()")
                .await
                .ok()
                .and_then(|v| v.as_bool())
                == Some(true)
        {
            return Ok(());
        }
        let _ = self
            .call("Page.bringToFront", json!({}), Duration::from_secs(5))
            .await?;
        Ok(())
    }

    pub async fn eval_json(&self, expression: &str) -> Result<Value, CdpError> {
        let res = self
            .call(
                "Runtime.evaluate",
                json!({
                    "expression": expression,
                    "returnByValue": true,
                    "awaitPromise": true,
                }),
                Duration::from_secs(10),
            )
            .await?;
        if let Some(details) = res.get("exceptionDetails") {
            return Err(CdpError::JsException(details.to_string()));
        }
        Ok(res
            .get("result")
            .and_then(|r| r.get("value"))
            .cloned()
            .unwrap_or(Value::Null))
    }

    pub async fn insert_text(&self, text: &str) -> Result<(), CdpError> {
        let _ = self
            .call(
                "Input.insertText",
                json!({ "text": text }),
                Duration::from_secs(10),
            )
            .await?;
        Ok(())
    }

    pub async fn press_key(&self, key: &str, code: &str, key_code: i64) -> Result<(), CdpError> {
        let _ = self
            .call(
                "Input.dispatchKeyEvent",
                json!({
                    "type": "rawKeyDown",
                    "key": key,
                    "code": code,
                    "windowsVirtualKeyCode": key_code,
                    "nativeVirtualKeyCode": key_code,
                }),
                Duration::from_secs(5),
            )
            .await?;
        if key == "Enter" {
            let _ = self
                .call(
                    "Input.dispatchKeyEvent",
                    json!({
                        "type": "char",
                        "text": "\r",
                        "unmodifiedText": "\r",
                        "key": key,
                        "code": code,
                        "windowsVirtualKeyCode": key_code,
                        "nativeVirtualKeyCode": key_code,
                    }),
                    Duration::from_secs(5),
                )
                .await?;
        }
        let _ = self
            .call(
                "Input.dispatchKeyEvent",
                json!({
                    "type": "keyUp",
                    "key": key,
                    "code": code,
                    "windowsVirtualKeyCode": key_code,
                    "nativeVirtualKeyCode": key_code,
                }),
                Duration::from_secs(5),
            )
            .await?;
        Ok(())
    }

    async fn dispatch_mouse_event(
        &self,
        payload: Value,
        timeout: Duration,
    ) -> Result<(), CdpError> {
        let _ = self
            .call("Input.dispatchMouseEvent", payload, timeout)
            .await?;
        Ok(())
    }

    #[doc(hidden)]
    pub async fn mouse_click_with_timeout(
        &self,
        x: f64,
        y: f64,
        timeout: Duration,
    ) -> Result<(), CdpError> {
        let move_payload = json!({
            "type": "mouseMoved",
            "x": x,
            "y": y,
        });
        if let Err(CdpError::Timeout { .. }) = self
            .dispatch_mouse_event(move_payload.clone(), timeout)
            .await
        {
            tokio::time::sleep(Duration::from_millis(150)).await;
            self.dispatch_mouse_event(move_payload, timeout).await?;
        }
        self.dispatch_mouse_event(
            json!({
                "type": "mousePressed",
                "x": x,
                "y": y,
                "button": "left",
                "clickCount": 1,
            }),
            timeout,
        )
        .await?;
        self.dispatch_mouse_event(
            json!({
                "type": "mouseReleased",
                "x": x,
                "y": y,
                "button": "left",
                "clickCount": 1,
            }),
            timeout,
        )
        .await?;
        Ok(())
    }

    pub async fn mouse_click(&self, x: f64, y: f64) -> Result<(), CdpError> {
        self.mouse_click_with_timeout(x, y, Duration::from_secs(10))
            .await
    }

    pub fn subscribe_events(&self) -> broadcast::Receiver<CdpEvent> {
        match &self.inner {
            Inner::Ws(ws) => ws.events_tx.subscribe(),
            Inner::Ego(ego) => {
                let tx = ego.events_tx.get_or_init(|| broadcast::channel(8).0);
                tx.subscribe()
            }
        }
    }

    pub async fn wait_for_event(
        &self,
        rx: &mut broadcast::Receiver<CdpEvent>,
        method: &str,
        timeout: Duration,
    ) -> Result<Value, CdpError> {
        if matches!(self.inner, Inner::Ego(_)) {
            // Event streaming is not available over the ego driver; callers
            // treat this as a timeout and fall back to DOM probing.
            return Err(CdpError::Timeout {
                method: method.to_owned(),
                timeout_ms: timeout.as_millis() as u64,
            });
        }
        let deadline = tokio::time::Instant::now() + timeout;
        loop {
            let now = tokio::time::Instant::now();
            if now >= deadline {
                return Err(CdpError::Timeout {
                    method: method.to_owned(),
                    timeout_ms: timeout.as_millis() as u64,
                });
            }
            let remaining = deadline - now;
            match tokio::time::timeout(remaining, rx.recv()).await {
                Ok(Ok(ev)) => {
                    if ev.method == method {
                        return Ok(ev.params);
                    }
                }
                Ok(Err(broadcast::error::RecvError::Lagged(_))) => continue,
                Ok(Err(broadcast::error::RecvError::Closed)) => return Err(CdpError::Closed),
                Err(_) => {
                    return Err(CdpError::Timeout {
                        method: method.to_owned(),
                        timeout_ms: timeout.as_millis() as u64,
                    });
                }
            }
        }
    }

    pub async fn click_point(&self, x: f64, y: f64) -> Result<(), CdpError> {
        let timeout = Duration::from_secs(10);
        self.dispatch_mouse_event(
            json!({
                "type": "mousePressed",
                "x": x,
                "y": y,
                "button": "left",
                "clickCount": 1,
            }),
            timeout,
        )
        .await?;
        self.dispatch_mouse_event(
            json!({
                "type": "mouseReleased",
                "x": x,
                "y": y,
                "button": "left",
                "clickCount": 1,
            }),
            timeout,
        )
        .await?;
        Ok(())
    }

    pub async fn set_intercept_file_chooser_dialog(&self, enabled: bool) -> Result<(), CdpError> {
        let _ = self
            .call(
                "Page.setInterceptFileChooserDialog",
                json!({ "enabled": enabled }),
                Duration::from_secs(5),
            )
            .await?;
        Ok(())
    }

    pub async fn set_file_input_files_by_backend_node(
        &self,
        backend_node_id: i64,
        files: &[String],
    ) -> Result<(), CdpError> {
        let _ = self
            .call(
                "DOM.setFileInputFiles",
                json!({ "backendNodeId": backend_node_id, "files": files }),
                Duration::from_secs(10),
            )
            .await?;
        Ok(())
    }

    pub async fn set_file_input_files_by_node(
        &self,
        node_id: i64,
        files: &[String],
    ) -> Result<(), CdpError> {
        let _ = self
            .call(
                "DOM.setFileInputFiles",
                json!({ "nodeId": node_id, "files": files }),
                Duration::from_secs(10),
            )
            .await?;
        Ok(())
    }

    pub async fn query_selector_node_id(&self, selector: &str) -> Result<Option<i64>, CdpError> {
        let doc = self
            .call(
                "DOM.getDocument",
                json!({ "depth": 0 }),
                Duration::from_secs(5),
            )
            .await?;
        let root_node_id = doc
            .get("root")
            .and_then(|r| r.get("nodeId"))
            .and_then(Value::as_i64)
            .ok_or_else(|| CdpError::Protocol("DOM.getDocument missing root.nodeId".into()))?;
        let queried = self
            .call(
                "DOM.querySelector",
                json!({ "nodeId": root_node_id, "selector": selector }),
                Duration::from_secs(5),
            )
            .await?;
        let node_id = queried.get("nodeId").and_then(Value::as_i64).unwrap_or(0);
        if node_id > 0 {
            Ok(Some(node_id))
        } else {
            Ok(None)
        }
    }
}

/// Translate one CDP method call onto an ego state-machine execution.
/// Each call spawns one `ego-browser nodejs` process (see `ego_bridge`).
async fn ego_call(
    ego: &EgoClient,
    method: &str,
    params: &Value,
    timeout: Duration,
) -> Result<Value, CdpError> {
    let run = async {
        match method {
            "Runtime.evaluate" => {
                let expr = params
                    .get("expression")
                    .and_then(Value::as_str)
                    .unwrap_or_default();
                let resp = ego
                    .run_state(
                        "eval",
                        json!({
                            "expr": expr,
                            "timeoutMs": timeout.as_millis() as u64,
                        }),
                        timeout + Duration::from_secs(20),
                    )
                    .await
                    .map_err(CdpError::Ego)?;
                if let Some(exception) = resp.get("exception") {
                    return Ok(json!({ "exceptionDetails": { "text": exception } }));
                }
                Ok(json!({
                    "result": { "value": resp.get("value").cloned().unwrap_or(Value::Null) }
                }))
            }
            "Page.navigate" => {
                let url = params
                    .get("url")
                    .and_then(Value::as_str)
                    .unwrap_or_default();
                ego.run_state("goto", json!({ "url": url }), Duration::from_secs(45))
                    .await
                    .map_err(CdpError::Ego)?;
                Ok(json!({ "frameId": "ego", "loaderId": "ego" }))
            }
            "Page.bringToFront" | "Page.enable" | "DOM.enable" | "Runtime.enable" => {
                Ok(Value::Null)
            }
            "Input.insertText" => {
                let text = params
                    .get("text")
                    .and_then(Value::as_str)
                    .unwrap_or_default();
                ego.run_state(
                    "insertText",
                    json!({ "text": text }),
                    timeout + Duration::from_secs(20),
                )
                .await
                .map_err(CdpError::Ego)?;
                Ok(Value::Null)
            }
            "Input.dispatchKeyEvent" => {
                let event_type = params
                    .get("type")
                    .and_then(Value::as_str)
                    .unwrap_or_default();
                if event_type == "rawKeyDown" {
                    let key = params
                        .get("key")
                        .and_then(Value::as_str)
                        .unwrap_or_default();
                    let modifiers = params.get("modifiers").and_then(Value::as_i64).unwrap_or(0);
                    let combo = match key {
                        "Enter" | "Backspace" | "Escape" | "Tab" | "Delete" | "ArrowUp"
                        | "ArrowDown" | "ArrowLeft" | "ArrowRight" => Some(key.to_owned()),
                        "a" if modifiers & 2 != 0 => Some("Control+a".to_owned()),
                        "a" if modifiers & 4 != 0 => Some("Meta+a".to_owned()),
                        _ => None,
                    };
                    if let Some(k) = combo {
                        ego.run_state(
                            "press",
                            json!({ "key": k }),
                            timeout + Duration::from_secs(20),
                        )
                        .await
                        .map_err(CdpError::Ego)?;
                    }
                }
                Ok(Value::Null)
            }
            "Input.dispatchMouseEvent" => {
                let event_type = params
                    .get("type")
                    .and_then(Value::as_str)
                    .unwrap_or_default();
                let x = params.get("x").and_then(Value::as_f64).unwrap_or_default();
                let y = params.get("y").and_then(Value::as_f64).unwrap_or_default();
                match event_type {
                    "mousePressed" => {
                        *ego.pressed.lock().unwrap_or_else(|e| e.into_inner()) = Some((x, y));
                        Ok(Value::Null)
                    }
                    "mouseReleased" => {
                        let target = ego
                            .pressed
                            .lock()
                            .unwrap_or_else(|e| e.into_inner())
                            .take()
                            .unwrap_or((x, y));
                        ego.run_state(
                            "click",
                            json!({ "x": target.0, "y": target.1 }),
                            timeout + Duration::from_secs(20),
                        )
                        .await
                        .map_err(CdpError::Ego)?;
                        Ok(Value::Null)
                    }
                    _ => Ok(Value::Null),
                }
            }
            "Page.setInterceptFileChooserDialog" => {
                // File-chooser interception cannot span separate ego processes;
                // the DOM fallback (static file input + setInputFiles) still
                // works, otherwise attachment fails with a clear error.
                Ok(Value::Null)
            }
            "DOM.getDocument" => Ok(json!({ "root": { "nodeId": 1 } })),
            "DOM.querySelector" => {
                let selector = params
                    .get("selector")
                    .and_then(Value::as_str)
                    .unwrap_or_default();
                let resp = ego
                    .run_state(
                        "eval",
                        json!({
                            "expr": format!(
                                "!!document.querySelector({})",
                                serde_json::to_string(selector)
                                    .unwrap_or_else(|_| "''".to_owned())
                            ),
                            "timeoutMs": timeout.as_millis() as u64,
                        }),
                        timeout + Duration::from_secs(20),
                    )
                    .await
                    .map_err(CdpError::Ego)?;
                let exists = resp.get("value").and_then(Value::as_bool).unwrap_or(false);
                if exists {
                    *ego.last_selector.lock().unwrap_or_else(|e| e.into_inner()) =
                        Some(selector.to_owned());
                    Ok(json!({ "nodeId": 1 }))
                } else {
                    Ok(json!({ "nodeId": 0 }))
                }
            }
            "DOM.setFileInputFiles" => {
                let files: Vec<String> = params
                    .get("files")
                    .and_then(Value::as_array)
                    .map(|arr| {
                        arr.iter()
                            .filter_map(Value::as_str)
                            .map(str::to_owned)
                            .collect()
                    })
                    .unwrap_or_default();
                let node_id = params.get("nodeId").and_then(Value::as_i64);
                // Extract the selector before the await below: a MutexGuard
                // held across an await makes this future !Send (the let-chain
                // temporary would otherwise live to the end of the if block).
                let selector = if node_id.is_some_and(|id| id > 0) {
                    ego.last_selector
                        .lock()
                        .unwrap_or_else(|e| e.into_inner())
                        .clone()
                } else {
                    None
                };
                if let Some(selector) = selector {
                    ego.run_state(
                        "setInputFiles",
                        json!({ "selector": selector, "files": files }),
                        Duration::from_secs(40),
                    )
                    .await
                    .map_err(CdpError::Ego)?;
                    return Ok(Value::Null);
                }
                Err(CdpError::Ego(
                    "file chooser attachment is not supported by the ego driver (only static file inputs)".to_owned(),
                ))
            }
            other => Err(CdpError::Ego(format!(
                "CDP method '{other}' is not supported by the ego driver"
            ))),
        }
    };
    let request_timeout = timeout + Duration::from_secs(30);
    tokio::time::timeout(request_timeout, run)
        .await
        .unwrap_or_else(|_| {
            Err(CdpError::Timeout {
                method: format!("{method} (ego)"),
                timeout_ms: request_timeout.as_millis() as u64,
            })
        })
}

fn fail_all_pending(pending: &PendingMap) {
    if let Ok(mut map) = pending.lock() {
        for (_, waiter) in map.drain() {
            let _ = waiter.send(Err(CdpError::Closed));
        }
    }
}

fn fail_pending_limit(pending: &PendingMap, resource: &'static str, limit: usize) {
    if let Ok(mut map) = pending.lock() {
        for (_, waiter) in map.drain() {
            let _ = waiter.send(Err(CdpError::ResourceLimit { resource, limit }));
        }
    }
}

impl Drop for CdpClient {
    fn drop(&mut self) {
        if let Inner::Ws(ws) = &self.inner {
            ws.closed.cancel();
            ws._reader.abort();
            ws._writer.abort();
        }
    }
}

#[cfg(test)]
impl CdpClient {
    fn ws_pending(&self) -> PendingMap {
        match &self.inner {
            Inner::Ws(ws) => ws.pending.clone(),
            Inner::Ego(_) => panic!("test requires the ws transport"),
        }
    }
}

#[cfg(test)]
mod resource_tests {
    use super::*;
    use tokio::net::TcpListener;

    #[tokio::test]
    async fn oversized_outgoing_payload_releases_pending_slot() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let peer = tokio::spawn(async move {
            let (stream, _) = listener.accept().await.unwrap();
            let mut websocket = tokio_tungstenite::accept_async(stream).await.unwrap();
            while let Some(Ok(message)) = websocket.next().await {
                if let Message::Text(text) = message {
                    let value: Value = serde_json::from_str(&text).unwrap();
                    websocket
                        .send(Message::Text(
                            json!({"id":value["id"],"result":{"ok":true}})
                                .to_string()
                                .into(),
                        ))
                        .await
                        .unwrap();
                }
            }
        });
        let client = CdpClient::connect(&format!("ws://{address}"), Duration::from_secs(3))
            .await
            .unwrap();
        let result = client
            .call(
                "oversized",
                json!({"data":"x".repeat(OUTBOUND_MESSAGE_BYTES)}),
                Duration::from_secs(1),
            )
            .await;
        assert!(matches!(
            result,
            Err(CdpError::ResourceLimit {
                resource: "outgoing message bytes",
                ..
            })
        ));
        assert!(client.ws_pending().lock().unwrap().is_empty());
        assert_eq!(
            client
                .call("valid", Value::Null, Duration::from_secs(3))
                .await
                .unwrap()["ok"],
            true
        );
        drop(client);
        peer.abort();
    }

    #[tokio::test]
    async fn incoming_websocket_and_event_limits_are_structured() {
        for event in [false, true] {
            let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
            let address = listener.local_addr().unwrap();
            let peer = tokio::spawn(async move {
                let (stream, _) = listener.accept().await.unwrap();
                let mut websocket = tokio_tungstenite::accept_async(stream).await.unwrap();
                let request = websocket.next().await.unwrap().unwrap();
                let request: Value = serde_json::from_str(request.to_text().unwrap()).unwrap();
                let body = if event {
                    json!({"method":"Runtime.event","params":{"data":"x".repeat(EVENT_MESSAGE_BYTES)}})
                } else {
                    json!({"id":request["id"],"result":{"data":"x".repeat(crate::budgets::CDP_MESSAGE_BYTES)}})
                };
                let _ = websocket.send(Message::Text(body.to_string().into())).await;
            });
            let client = CdpClient::connect(&format!("ws://{address}"), Duration::from_secs(3))
                .await
                .unwrap();
            let result = client
                .call("trigger", Value::Null, Duration::from_secs(5))
                .await;
            assert!(
                matches!(result, Err(CdpError::ResourceLimit { .. })),
                "{result:?}"
            );
            assert!(client.ws_pending().lock().unwrap().is_empty());
            drop(client);
            peer.await.unwrap();
        }
    }

    #[tokio::test]
    async fn pending_capacity_and_cancelled_calls_are_bounded() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let peer = tokio::spawn(async move {
            let (stream, _) = listener.accept().await.unwrap();
            let mut websocket = tokio_tungstenite::accept_async(stream).await.unwrap();
            while websocket.next().await.is_some() {}
        });
        let client = CdpClient::connect(&format!("ws://{address}"), Duration::from_secs(3))
            .await
            .unwrap();
        let mut receivers = Vec::new();
        for id in 100..100 + crate::budgets::CDP_PENDING as u64 {
            let (tx, rx) = oneshot::channel();
            client.ws_pending().lock().unwrap().insert(id, tx);
            receivers.push(rx);
        }
        assert!(matches!(
            client
                .call("full", Value::Null, Duration::from_secs(1))
                .await,
            Err(CdpError::ResourceLimit {
                resource: "concurrent requests",
                ..
            })
        ));
        client.ws_pending().lock().unwrap().clear();
        assert!(matches!(
            client
                .call("timeout", Value::Null, Duration::from_millis(20))
                .await,
            Err(CdpError::Timeout { .. })
        ));
        assert!(client.ws_pending().lock().unwrap().is_empty());
        let cancelled = client.call("cancelled", Value::Null, Duration::from_secs(10));
        assert!(
            tokio::time::timeout(Duration::from_millis(20), cancelled)
                .await
                .is_err()
        );
        assert!(client.ws_pending().lock().unwrap().is_empty());
        drop(client);
        peer.abort();
    }

    #[test]
    fn ego_user_in_control_is_not_a_connection_fault() {
        let takeover = CdpError::Ego(
            "EGO_TASK_SPACE_USER_IN_CONTROL: user is controlling the task space".to_owned(),
        );
        assert!(!takeover.is_connection_fault());
        let transport = CdpError::Ego("ego state 'eval' timed out after 5000 ms".to_owned());
        assert!(transport.is_connection_fault());
    }
}
