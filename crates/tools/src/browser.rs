use std::collections::HashMap;
use std::path::PathBuf;
use std::process::Stdio;
use std::sync::Arc;
use std::sync::Mutex as StdMutex;
use std::sync::atomic::AtomicU64;
use std::sync::atomic::Ordering;
use std::time::Duration;

use async_trait::async_trait;
use base64::Engine as _;
use base64::engine::general_purpose::STANDARD as BASE64_STANDARD;
use futures::SinkExt;
use futures::StreamExt;
use serde::Deserialize;
use serde::Serialize;
use serde_json::Value;
use serde_json::json;
use tokio::net::TcpStream;
use tokio::process::Child;
use tokio::process::Command;
use tokio::sync::Mutex;
use tokio::sync::oneshot;
use tokio::task::JoinHandle;
use tokio_tungstenite::MaybeTlsStream;
use tokio_tungstenite::WebSocketStream;
use tokio_tungstenite::tungstenite::Message;
use tokio_util::sync::CancellationToken;
use uuid::Uuid;

use crate::capability::CapabilityDisposer;
use crate::web::SsrfGuard;

const CDP_CMD_TIMEOUT: Duration = Duration::from_secs(20);
const BROWSER_START_TIMEOUT: Duration = Duration::from_secs(12);
const DEFAULT_MAX_TABS: usize = 6;

type WsSink = futures::stream::SplitSink<WebSocketStream<MaybeTlsStream<TcpStream>>, Message>;
type PendingCdpMap = Arc<StdMutex<HashMap<u64, oneshot::Sender<Result<Value, String>>>>>;

/// Pure-Rust multiplexed Chrome DevTools Protocol (CDP) WebSocket client over `tokio-tungstenite`.
pub struct CdpClient {
    sink: Mutex<WsSink>,
    next_id: AtomicU64,
    pending: PendingCdpMap,
    reader_task: JoinHandle<()>,
}

impl Drop for CdpClient {
    fn drop(&mut self) {
        self.reader_task.abort();
    }
}

impl CdpClient {
    pub async fn connect(ws_url: &str) -> Result<Self, String> {
        let (ws_stream, _) = tokio_tungstenite::connect_async(ws_url)
            .await
            .map_err(|err| format!("CDP WebSocket connect failed ({ws_url}): {err}"))?;
        let (sink, mut stream) = ws_stream.split();
        let pending: PendingCdpMap = Arc::new(StdMutex::new(HashMap::new()));
        let pending_reader = Arc::clone(&pending);

        let reader_task = tokio::spawn(async move {
            while let Some(msg) = stream.next().await {
                match msg {
                    Ok(Message::Text(text)) => {
                        if let Ok(val) = serde_json::from_str::<Value>(text.as_str())
                            && let Some(id) = val.get("id").and_then(Value::as_u64)
                        {
                            let tx = {
                                let mut guard = pending_reader
                                    .lock()
                                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                                guard.remove(&id)
                            };
                            if let Some(tx) = tx {
                                if let Some(err_obj) = val.get("error") {
                                    let msg = err_obj
                                        .get("message")
                                        .and_then(Value::as_str)
                                        .unwrap_or("unknown CDP error")
                                        .to_string();
                                    let _ = tx.send(Err(msg));
                                } else {
                                    let result = val.get("result").cloned().unwrap_or(Value::Null);
                                    let _ = tx.send(Ok(result));
                                }
                            }
                        }
                    }
                    Ok(Message::Close(_)) | Err(_) => break,
                    Ok(_) => {}
                }
            }
            let mut guard = pending_reader
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            for (_, tx) in guard.drain() {
                let _ = tx.send(Err("CDP WebSocket closed".to_string()));
            }
        });

        Ok(Self {
            sink: Mutex::new(sink),
            next_id: AtomicU64::new(1),
            pending,
            reader_task,
        })
    }

    pub async fn send_command(
        &self,
        method: &str,
        params: Value,
        cancel: &CancellationToken,
    ) -> Result<Value, String> {
        let id = self.next_id.fetch_add(1, Ordering::Relaxed);
        let (tx, rx) = oneshot::channel();
        {
            let mut guard = self
                .pending
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            guard.insert(id, tx);
        }

        let payload = json!({
            "id": id,
            "method": method,
            "params": params,
        })
        .to_string();

        if let Err(err) = self
            .sink
            .lock()
            .await
            .send(Message::Text(payload.into()))
            .await
        {
            let mut guard = self
                .pending
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            guard.remove(&id);
            return Err(format!("failed to send CDP command '{method}': {err}"));
        }

        let res = tokio::select! {
            biased;
            () = cancel.cancelled() => {
                Err("browser operation cancelled".to_string())
            }
            r = tokio::time::timeout(CDP_CMD_TIMEOUT, rx) => {
                match r {
                    Ok(Ok(inner)) => inner,
                    Ok(Err(_)) => Err(format!("CDP channel dropped for '{method}'")),
                    Err(_) => Err(format!("CDP command '{method}' timed out")),
                }
            }
        };

        if res.is_err() {
            let mut guard = self
                .pending
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            guard.remove(&id);
        }
        res
    }
}

/// Discovers a local Chromium-based browser binary (Edge or Chrome).
pub fn detect_browser_binary() -> Option<PathBuf> {
    if let Ok(env_path) = std::env::var("OPENO1_BROWSER_PATH") {
        let p = PathBuf::from(env_path.trim());
        if p.is_file() {
            return Some(p);
        }
    }

    #[cfg(windows)]
    {
        let mut candidates: Vec<PathBuf> = Vec::new();
        for env_key in ["PROGRAMFILES(X86)", "PROGRAMFILES", "LOCALAPPDATA"] {
            if let Ok(base) = std::env::var(env_key) {
                let root = PathBuf::from(base);
                candidates.push(root.join("Microsoft\\Edge\\Application\\msedge.exe"));
                candidates.push(root.join("Google\\Chrome\\Application\\chrome.exe"));
                candidates.push(root.join("Chromium\\Application\\chrome.exe"));
                candidates.push(root.join("BraveSoftware\\Brave-Browser\\Application\\brave.exe"));
            }
        }
        for path in candidates {
            if path.is_file() {
                return Some(path);
            }
        }
        None
    }

    #[cfg(not(windows))]
    {
        let names = [
            "/Applications/Google Chrome.app/Contents/MacOS/Google Chrome",
            "/Applications/Microsoft Edge.app/Contents/MacOS/Microsoft Edge",
            "/usr/bin/google-chrome",
            "/usr/bin/google-chrome-stable",
            "/usr/bin/chromium",
            "/usr/bin/chromium-browser",
            "/usr/bin/microsoft-edge",
        ];
        for n in names {
            let p = PathBuf::from(n);
            if p.is_file() {
                return Some(p);
            }
        }
        None
    }
}

struct BrowserProcess {
    session_id: String,
    scope_id: String,
    headful: bool,
    port: u16,
    user_data_dir: PathBuf,
    child: Child,
    browser_cdp: Arc<CdpClient>,
}

impl BrowserProcess {
    async fn shutdown(mut self) {
        let cancel = CancellationToken::new();
        let _ = tokio::time::timeout(
            Duration::from_secs(2),
            self.browser_cdp
                .send_command("Browser.close", json!({}), &cancel),
        )
        .await;
        kill_browser_child(&mut self.child).await;
        let dir = self.user_data_dir.clone();
        let _ = tokio::task::spawn_blocking(move || {
            let _ = std::fs::remove_dir_all(&dir);
        })
        .await;
    }
}

struct BrowserTabEntry {
    target_id: String,
    session_id: String,
    scope_id: String,
    cdp: Arc<CdpClient>,
}

#[derive(Debug, Clone, Copy)]
pub struct BrowserTypeRequest<'a> {
    pub ref_id: Option<&'a str>,
    pub selector: Option<&'a str>,
    pub text: &'a str,
    pub clear: bool,
    pub press_enter: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct BrowserTabInfo {
    pub tab_id: String,
    pub session_id: String,
    pub url: String,
    pub title: String,
    pub headful: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DomElementRef {
    pub ref_id: String,
    pub tag: String,
    pub role: String,
    pub name: String,
    pub value: String,
    pub href: String,
    pub disabled: bool,
    pub x: i32,
    pub y: i32,
    pub width: i32,
    pub height: i32,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DomSnapshot {
    pub url: String,
    pub title: String,
    pub elements: Vec<DomElementRef>,
    pub text_preview: String,
}

#[derive(Debug, Clone)]
pub struct BrowserScreenshot {
    pub png_bytes: Vec<u8>,
    pub width: Option<u32>,
    pub height: Option<u32>,
    pub url: String,
    pub title: String,
}

struct BrowserManagerState {
    sessions: HashMap<String, BrowserProcess>,
    tabs: HashMap<String, BrowserTabEntry>,
}

/// Manages isolated headless/headful Edge/Chrome browser processes and CDP tabs
/// with global `max_tabs` enforcement, SSRF navigation guards, and scope disposal.
pub struct BrowserManager {
    max_tabs: usize,
    binary_override: Option<PathBuf>,
    state: Mutex<BrowserManagerState>,
}

impl Default for BrowserManager {
    fn default() -> Self {
        Self::new(DEFAULT_MAX_TABS)
    }
}

impl BrowserManager {
    pub fn new(max_tabs: usize) -> Self {
        Self {
            max_tabs: max_tabs.max(1),
            binary_override: None,
            state: Mutex::new(BrowserManagerState {
                sessions: HashMap::new(),
                tabs: HashMap::new(),
            }),
        }
    }

    pub fn with_binary(mut self, path: PathBuf) -> Self {
        self.binary_override = Some(path);
        self
    }

    pub fn readiness(&self) -> (bool, Option<String>) {
        match self.resolve_binary() {
            Some(path) => (true, Some(format!("browser ready: {}", path.display()))),
            None => (
                false,
                Some("no local Edge/Chrome binary found (set OPENO1_BROWSER_PATH)".to_string()),
            ),
        }
    }

    fn resolve_binary(&self) -> Option<PathBuf> {
        self.binary_override
            .clone()
            .filter(|p| p.is_file())
            .or_else(detect_browser_binary)
    }

    pub async fn session_id_for_tab(&self, tab_id: &str) -> Option<String> {
        let state = self.state.lock().await;
        state.tabs.get(tab_id).map(|t| t.session_id.clone())
    }

    async fn ensure_session_locked(
        &self,
        state: &mut BrowserManagerState,
        scope_id: &str,
        headful: bool,
        cancel: &CancellationToken,
    ) -> Result<(String, u16, Arc<CdpClient>), String> {
        if let Some(existing) = state
            .sessions
            .values()
            .find(|s| s.scope_id == scope_id && s.headful == headful)
        {
            return Ok((
                existing.session_id.clone(),
                existing.port,
                Arc::clone(&existing.browser_cdp),
            ));
        }

        let binary = self.resolve_binary().ok_or_else(|| {
            "no local Chromium/Edge/Chrome browser binary found; install Edge/Chrome or set OPENO1_BROWSER_PATH".to_string()
        })?;

        let session_id = format!("bsess_{}", &Uuid::new_v4().simple().to_string()[..12]);
        let user_data_dir = std::env::temp_dir().join(format!("openo1-cdp-{session_id}"));
        std::fs::create_dir_all(&user_data_dir)
            .map_err(|e| format!("failed to create isolated browser profile dir: {e}"))?;

        let mut cmd = Command::new(&binary);
        cmd.arg("--remote-debugging-port=0")
            .arg(format!("--user-data-dir={}", user_data_dir.display()))
            .arg("--no-first-run")
            .arg("--no-default-browser-check")
            .arg("--disable-extensions")
            .arg("--disable-sync")
            .arg("--disable-background-networking")
            .arg("--disable-component-update")
            .arg("--mute-audio")
            .arg("--window-size=1280,800")
            .arg("about:blank")
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .kill_on_drop(true);
        if !headful {
            cmd.arg("--headless=new").arg("--disable-gpu");
        }

        let mut child = cmd.spawn().map_err(|e| {
            let _ = std::fs::remove_dir_all(&user_data_dir);
            format!("failed to launch browser '{}': {e}", binary.display())
        })?;

        let (port, ws_url) =
            match wait_for_devtools_active_port(&user_data_dir, &mut child, cancel).await {
                Ok(pair) => pair,
                Err(err) => {
                    kill_browser_child(&mut child).await;
                    let _ = std::fs::remove_dir_all(&user_data_dir);
                    return Err(err);
                }
            };

        let browser_cdp = match CdpClient::connect(&ws_url).await {
            Ok(c) => Arc::new(c),
            Err(err) => {
                kill_browser_child(&mut child).await;
                let _ = std::fs::remove_dir_all(&user_data_dir);
                return Err(err);
            }
        };

        state.sessions.insert(
            session_id.clone(),
            BrowserProcess {
                session_id: session_id.clone(),
                scope_id: scope_id.to_string(),
                headful,
                port,
                user_data_dir,
                child,
                browser_cdp: Arc::clone(&browser_cdp),
            },
        );
        Ok((session_id, port, browser_cdp))
    }

    pub async fn open_tab(
        &self,
        scope_id: &str,
        url: Option<&str>,
        headful: bool,
        guard: &SsrfGuard,
        cancel: &CancellationToken,
    ) -> Result<BrowserTabInfo, String> {
        if let Some(target_url) = url {
            guard.validate_and_resolve(target_url, cancel).await?;
        }

        let (tab_id, session_id, tab_cdp) = {
            let mut state = self.state.lock().await;
            if state.tabs.len() >= self.max_tabs {
                return Err(format!(
                    "browser tab limit ({}) reached; close an existing tab with browser_close_tab first",
                    self.max_tabs
                ));
            }
            let (session_id, port, browser_cdp) = self
                .ensure_session_locked(&mut state, scope_id, headful, cancel)
                .await?;

            let created = browser_cdp
                .send_command(
                    "Target.createTarget",
                    json!({ "url": "about:blank" }),
                    cancel,
                )
                .await?;
            let target_id = created
                .get("targetId")
                .and_then(Value::as_str)
                .ok_or_else(|| "CDP Target.createTarget did not return targetId".to_string())?
                .to_string();

            let tab_ws = format!("ws://127.0.0.1:{port}/devtools/page/{target_id}");
            let tab_cdp = Arc::new(CdpClient::connect(&tab_ws).await?);
            let _ = tab_cdp.send_command("Page.enable", json!({}), cancel).await;
            let _ = tab_cdp
                .send_command("Runtime.enable", json!({}), cancel)
                .await;

            let tab_id = format!("tab_{}", &Uuid::new_v4().simple().to_string()[..10]);
            state.tabs.insert(
                tab_id.clone(),
                BrowserTabEntry {
                    target_id,
                    session_id: session_id.clone(),
                    scope_id: scope_id.to_string(),
                    cdp: Arc::clone(&tab_cdp),
                },
            );
            (tab_id, session_id, tab_cdp)
        };

        let (final_url, title) = if let Some(target_url) = url {
            match self
                .navigate_tab_cdp(&tab_cdp, target_url, guard, cancel)
                .await
            {
                Ok(pair) => pair,
                Err(err) => {
                    // Clean up the newly opened tab slot (and idle session) on initial nav failure.
                    let cleanup_cancel = CancellationToken::new();
                    let _ = self.close_tab(&tab_id, &cleanup_cancel).await;
                    return Err(err);
                }
            }
        } else {
            ("about:blank".to_string(), String::new())
        };

        Ok(BrowserTabInfo {
            tab_id,
            session_id,
            url: final_url,
            title,
            headful,
        })
    }

    async fn get_tab_cdp(&self, tab_id: &str) -> Result<Arc<CdpClient>, String> {
        let state = self.state.lock().await;
        state
            .tabs
            .get(tab_id)
            .map(|t| Arc::clone(&t.cdp))
            .ok_or_else(|| format!("unknown browser tab_id '{tab_id}'"))
    }

    async fn navigate_tab_cdp(
        &self,
        cdp: &CdpClient,
        url: &str,
        guard: &SsrfGuard,
        cancel: &CancellationToken,
    ) -> Result<(String, String), String> {
        let (parsed, _, _) = guard.validate_and_resolve(url, cancel).await?;
        let nav_res = cdp
            .send_command("Page.navigate", json!({ "url": parsed.as_str() }), cancel)
            .await?;
        if let Some(err_text) = nav_res.get("errorText").and_then(Value::as_str)
            && !err_text.is_empty()
        {
            return Err(format!("browser navigation failed: {err_text}"));
        }

        wait_for_document_ready(cdp, cancel).await;

        let (final_url, title) = read_location_and_title(cdp, cancel).await?;
        // Post-navigation SSRF defense against server-side redirects into private/daemon addresses.
        if final_url != "about:blank"
            && let Err(ssrf_err) = guard.validate_and_resolve(&final_url, cancel).await
        {
            let _ = cdp
                .send_command("Page.navigate", json!({ "url": "about:blank" }), cancel)
                .await;
            return Err(format!(
                "blocked post-redirect destination '{final_url}': {ssrf_err}"
            ));
        }

        Ok((final_url, title))
    }

    pub async fn navigate(
        &self,
        tab_id: &str,
        url: &str,
        guard: &SsrfGuard,
        cancel: &CancellationToken,
    ) -> Result<(String, String), String> {
        let cdp = self.get_tab_cdp(tab_id).await?;
        self.navigate_tab_cdp(&cdp, url, guard, cancel).await
    }

    pub async fn dom_snapshot(
        &self,
        tab_id: &str,
        max_elements: usize,
        max_text_chars: usize,
        cancel: &CancellationToken,
    ) -> Result<DomSnapshot, String> {
        let cdp = self.get_tab_cdp(tab_id).await?;
        let max_el = max_elements.clamp(10, 300);
        let max_txt = max_text_chars.clamp(500, 30_000);
        let expr = format!(
            r#"(function() {{
                const maxEl = {max_el};
                const maxTxt = {max_txt};
                const selector = 'a[href],button,input,textarea,select,[role="button"],[role="link"],[role="textbox"],[role="checkbox"],[role="radio"],[role="tab"],[role="menuitem"],[contenteditable="true"],h1,h2,h3';
                const nodes = Array.from(document.querySelectorAll(selector));
                const refs = [];
                const elements = [];
                let counter = 0;
                for (const el of nodes) {{
                    if (elements.length >= maxEl) break;
                    const rect = el.getBoundingClientRect();
                    const style = window.getComputedStyle(el);
                    if (style.display === 'none' || style.visibility === 'hidden' || rect.width < 2 || rect.height < 2) continue;
                    counter += 1;
                    const refId = 'e' + counter;
                    refs.push({{ id: refId, el }});
                    const tag = el.tagName.toLowerCase();
                    const role = el.getAttribute('role') || (tag === 'a' ? 'link' : tag === 'button' ? 'button' : tag);
                    const name = (el.getAttribute('aria-label') || el.getAttribute('placeholder') || el.getAttribute('title') || el.innerText || el.textContent || '').replace(/\s+/g, ' ').trim().slice(0, 140);
                    const value = (typeof el.value === 'string' ? el.value : '').slice(0, 120);
                    const href = (el.getAttribute('href') || '').slice(0, 240);
                    elements.push({{
                        ref_id: refId,
                        tag,
                        role,
                        name,
                        value,
                        href,
                        disabled: !!el.disabled,
                        x: Math.round(rect.left + rect.width / 2),
                        y: Math.round(rect.top + rect.height / 2),
                        width: Math.round(rect.width),
                        height: Math.round(rect.height)
                    }});
                }}
                window.__openo1Refs = Object.fromEntries(refs.map(r => [r.id, r.el]));
                const textPreview = ((document.body && document.body.innerText) || '').replace(/\n{{3,}}/g, '\n\n').trim().slice(0, maxTxt);
                return JSON.stringify({{
                    url: window.location.href || '',
                    title: document.title || '',
                    elements,
                    text_preview: textPreview
                }});
            }})()"#
        );

        let val = eval_js_string(&cdp, &expr, cancel).await?;
        serde_json::from_str::<DomSnapshot>(&val)
            .map_err(|e| format!("failed to parse DOM snapshot JSON: {e}"))
    }

    pub async fn screenshot(
        &self,
        tab_id: &str,
        full_page: bool,
        cancel: &CancellationToken,
    ) -> Result<BrowserScreenshot, String> {
        let cdp = self.get_tab_cdp(tab_id).await?;
        let (url, title) = read_location_and_title(&cdp, cancel).await?;
        let metrics = cdp
            .send_command("Page.getLayoutMetrics", json!({}), cancel)
            .await
            .ok();
        let (width, height) = metrics
            .as_ref()
            .and_then(|m| {
                let key = if full_page {
                    "contentSize"
                } else {
                    "cssVisualViewport"
                };
                let obj = m.get(key)?;
                let w = obj
                    .get("width")
                    .or_else(|| obj.get("clientWidth"))
                    .and_then(Value::as_f64)?;
                let h = obj
                    .get("height")
                    .or_else(|| obj.get("clientHeight"))
                    .and_then(Value::as_f64)?;
                Some((w.round() as u32, h.round() as u32))
            })
            .map_or((None, None), |(w, h)| (Some(w), Some(h)));

        let params = if full_page {
            json!({ "format": "png", "captureBeyondViewport": true })
        } else {
            json!({ "format": "png" })
        };
        let res = cdp
            .send_command("Page.captureScreenshot", params, cancel)
            .await?;
        let b64 = res
            .get("data")
            .and_then(Value::as_str)
            .ok_or_else(|| "CDP Page.captureScreenshot returned no image data".to_string())?;
        let png_bytes = BASE64_STANDARD
            .decode(b64)
            .map_err(|e| format!("failed to decode screenshot base64: {e}"))?;

        Ok(BrowserScreenshot {
            png_bytes,
            width,
            height,
            url,
            title,
        })
    }

    pub async fn click(
        &self,
        tab_id: &str,
        ref_id: Option<&str>,
        selector: Option<&str>,
        coords: Option<(f64, f64)>,
        guard: &SsrfGuard,
        cancel: &CancellationToken,
    ) -> Result<(f64, f64, String), String> {
        let cdp = self.get_tab_cdp(tab_id).await?;
        let (x, y) = if let Some((cx, cy)) = coords {
            (cx, cy)
        } else {
            resolve_element_center(&cdp, ref_id, selector, cancel).await?
        };

        for event_type in ["mouseMoved", "mousePressed", "mouseReleased"] {
            let mut params = json!({
                "type": event_type,
                "x": x,
                "y": y,
                "button": "left",
                "clickCount": 1,
            });
            if event_type == "mouseMoved" {
                params["button"] = json!("none");
                params["clickCount"] = json!(0);
            }
            cdp.send_command("Input.dispatchMouseEvent", params, cancel)
                .await?;
        }

        tokio::time::sleep(Duration::from_millis(150)).await;
        let (final_url, _) = read_location_and_title(&cdp, cancel).await?;
        if final_url != "about:blank"
            && let Err(ssrf_err) = guard.validate_and_resolve(&final_url, cancel).await
        {
            let _ = cdp
                .send_command("Page.navigate", json!({ "url": "about:blank" }), cancel)
                .await;
            return Err(format!(
                "blocked navigation after click to '{final_url}': {ssrf_err}"
            ));
        }

        Ok((x, y, final_url))
    }

    pub async fn type_text(
        &self,
        tab_id: &str,
        req: BrowserTypeRequest<'_>,
        guard: &SsrfGuard,
        cancel: &CancellationToken,
    ) -> Result<(), String> {
        let cdp = self.get_tab_cdp(tab_id).await?;
        if req.ref_id.is_some() || req.selector.is_some() {
            let (x, y) = resolve_element_center(&cdp, req.ref_id, req.selector, cancel).await?;
            for event_type in ["mousePressed", "mouseReleased"] {
                cdp.send_command(
                    "Input.dispatchMouseEvent",
                    json!({
                        "type": event_type,
                        "x": x,
                        "y": y,
                        "button": "left",
                        "clickCount": 1
                    }),
                    cancel,
                )
                .await?;
            }
            if req.clear {
                let clear_js = build_clear_element_js(req.ref_id, req.selector);
                let _ = eval_js_string(&cdp, &clear_js, cancel).await;
            }
        }

        cdp.send_command("Input.insertText", json!({ "text": req.text }), cancel)
            .await?;

        if req.press_enter {
            for ev in ["keyDown", "keyUp"] {
                cdp.send_command(
                    "Input.dispatchKeyEvent",
                    json!({
                        "type": ev,
                        "key": "Enter",
                        "code": "Enter",
                        "windowsVirtualKeyCode": 13,
                        "nativeVirtualKeyCode": 13,
                    }),
                    cancel,
                )
                .await?;
            }
            tokio::time::sleep(Duration::from_millis(150)).await;
            let (final_url, _) = read_location_and_title(&cdp, cancel).await?;
            if final_url != "about:blank"
                && let Err(ssrf_err) = guard.validate_and_resolve(&final_url, cancel).await
            {
                let _ = cdp
                    .send_command("Page.navigate", json!({ "url": "about:blank" }), cancel)
                    .await;
                return Err(format!(
                    "blocked navigation after Enter key to '{final_url}': {ssrf_err}"
                ));
            }
        }
        Ok(())
    }

    pub async fn scroll(
        &self,
        tab_id: &str,
        delta_x: f64,
        delta_y: f64,
        cancel: &CancellationToken,
    ) -> Result<(f64, f64), String> {
        let cdp = self.get_tab_cdp(tab_id).await?;
        let js = format!(
            "(function() {{ window.scrollBy({delta_x}, {delta_y}); return JSON.stringify([window.scrollX, window.scrollY]); }})()"
        );
        let raw = eval_js_string(&cdp, &js, cancel).await?;
        let pair: [f64; 2] = serde_json::from_str(&raw).unwrap_or([0.0, 0.0]);
        Ok((pair[0], pair[1]))
    }

    pub async fn close_tab(
        &self,
        tab_id: &str,
        cancel: &CancellationToken,
    ) -> Result<bool, String> {
        let mut state = self.state.lock().await;
        let Some(entry) = state.tabs.remove(tab_id) else {
            return Ok(false);
        };
        if let Some(session) = state.sessions.get(&entry.session_id) {
            let _ = session
                .browser_cdp
                .send_command(
                    "Target.closeTarget",
                    json!({ "targetId": entry.target_id }),
                    cancel,
                )
                .await;
        }
        let session_has_more_tabs = state
            .tabs
            .values()
            .any(|t| t.session_id == entry.session_id);
        if !session_has_more_tabs && let Some(session) = state.sessions.remove(&entry.session_id) {
            drop(state);
            session.shutdown().await;
        }
        Ok(true)
    }

    pub async fn dispose_scope(&self, scope_id: &str) {
        let sessions_to_close: Vec<BrowserProcess> = {
            let mut state = self.state.lock().await;
            state.tabs.retain(|_, t| t.scope_id != scope_id);
            let session_ids: Vec<String> = state
                .sessions
                .iter()
                .filter(|(_, s)| s.scope_id == scope_id)
                .map(|(k, _)| k.clone())
                .collect();
            session_ids
                .into_iter()
                .filter_map(|id| state.sessions.remove(&id))
                .collect()
        };

        for session in sessions_to_close {
            session.shutdown().await;
        }
    }
}

#[async_trait]
impl CapabilityDisposer for BrowserManager {
    async fn dispose(&self, scope_id: &str) {
        self.dispose_scope(scope_id).await;
    }
}

async fn wait_for_devtools_active_port(
    user_data_dir: &std::path::Path,
    child: &mut Child,
    cancel: &CancellationToken,
) -> Result<(u16, String), String> {
    let port_file = user_data_dir.join("DevToolsActivePort");
    let deadline = tokio::time::Instant::now() + BROWSER_START_TIMEOUT;

    while tokio::time::Instant::now() < deadline {
        if cancel.is_cancelled() {
            return Err("browser launch cancelled".to_string());
        }
        if let Ok(Some(status)) = child.try_wait() {
            return Err(format!(
                "browser process exited prematurely with status {status}"
            ));
        }
        if let Ok(contents) = std::fs::read_to_string(&port_file) {
            let mut lines = contents.lines();
            if let (Some(port_line), Some(path_line)) = (lines.next(), lines.next())
                && let Ok(port) = port_line.trim().parse::<u16>()
            {
                let ws_path = path_line.trim();
                if port > 0 && ws_path.starts_with('/') {
                    return Ok((port, format!("ws://127.0.0.1:{port}{ws_path}")));
                }
            }
        }
        tokio::time::sleep(Duration::from_millis(80)).await;
    }

    Err("timed out waiting for browser DevToolsActivePort file".to_string())
}

async fn wait_for_document_ready(cdp: &CdpClient, cancel: &CancellationToken) {
    let deadline = tokio::time::Instant::now() + Duration::from_secs(8);
    while tokio::time::Instant::now() < deadline {
        if cancel.is_cancelled() {
            break;
        }
        if let Ok(state) = eval_js_string(cdp, "document.readyState", cancel).await
            && (state == "complete" || state == "interactive")
        {
            tokio::time::sleep(Duration::from_millis(120)).await;
            break;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
}

async fn read_location_and_title(
    cdp: &CdpClient,
    cancel: &CancellationToken,
) -> Result<(String, String), String> {
    let raw = eval_js_string(
        cdp,
        "JSON.stringify([window.location.href || '', document.title || ''])",
        cancel,
    )
    .await?;
    let pair: [String; 2] = serde_json::from_str(&raw).unwrap_or_default();
    Ok((pair[0].clone(), pair[1].clone()))
}

async fn eval_js_string(
    cdp: &CdpClient,
    expression: &str,
    cancel: &CancellationToken,
) -> Result<String, String> {
    let res = cdp
        .send_command(
            "Runtime.evaluate",
            json!({
                "expression": expression,
                "returnByValue": true,
                "awaitPromise": false,
            }),
            cancel,
        )
        .await?;
    if let Some(exc) = res.get("exceptionDetails") {
        let msg = exc
            .get("text")
            .and_then(Value::as_str)
            .unwrap_or("JavaScript evaluation exception");
        return Err(format!("CDP JS error: {msg}"));
    }
    let val = res
        .get("result")
        .and_then(|r| r.get("value"))
        .cloned()
        .unwrap_or(Value::Null);
    match val {
        Value::String(s) => Ok(s),
        other => Ok(other.to_string()),
    }
}

async fn resolve_element_center(
    cdp: &CdpClient,
    ref_id: Option<&str>,
    selector: Option<&str>,
    cancel: &CancellationToken,
) -> Result<(f64, f64), String> {
    let lookup_js = if let Some(rid) = ref_id {
        let rid_json = serde_json::to_string(rid).unwrap_or_else(|_| "\"\"".to_string());
        format!("(window.__openo1Refs && window.__openo1Refs[{rid_json}]) || null")
    } else if let Some(sel) = selector {
        let sel_json = serde_json::to_string(sel).unwrap_or_else(|_| "\"\"".to_string());
        format!("document.querySelector({sel_json})")
    } else {
        return Err("either ref_id, selector, or (x, y) coordinates must be provided".to_string());
    };

    let expr = format!(
        r#"(function() {{
            const el = {lookup_js};
            if (!el) return JSON.stringify({{ ok: false, error: 'element not found' }});
            el.scrollIntoView({{ block: 'center', inline: 'center' }});
            const rect = el.getBoundingClientRect();
            return JSON.stringify({{ ok: true, x: rect.left + rect.width / 2, y: rect.top + rect.height / 2 }});
        }})()"#
    );
    let raw = eval_js_string(cdp, &expr, cancel).await?;
    let parsed: Value =
        serde_json::from_str(&raw).map_err(|e| format!("failed to parse element rect: {e}"))?;
    if parsed.get("ok").and_then(Value::as_bool) != Some(true) {
        let reason = parsed
            .get("error")
            .and_then(Value::as_str)
            .unwrap_or("element not found");
        return Err(reason.to_string());
    }
    let x = parsed.get("x").and_then(Value::as_f64).unwrap_or(0.0);
    let y = parsed.get("y").and_then(Value::as_f64).unwrap_or(0.0);
    Ok((x, y))
}

fn build_clear_element_js(ref_id: Option<&str>, selector: Option<&str>) -> String {
    let lookup = if let Some(rid) = ref_id {
        let rid_json = serde_json::to_string(rid).unwrap_or_else(|_| "\"\"".to_string());
        format!("(window.__openo1Refs && window.__openo1Refs[{rid_json}]) || null")
    } else if let Some(sel) = selector {
        let sel_json = serde_json::to_string(sel).unwrap_or_else(|_| "\"\"".to_string());
        format!("document.querySelector({sel_json})")
    } else {
        "document.activeElement".to_string()
    };
    format!(
        r#"(function() {{ const el = {lookup}; if (el && 'value' in el) {{ el.value = ''; el.dispatchEvent(new Event('input', {{ bubbles: true }})); }} return 'ok'; }})()"#
    )
}

async fn kill_browser_child(child: &mut Child) {
    #[cfg(windows)]
    if let Some(pid) = child.id() {
        let _ = Command::new("taskkill")
            .args(["/F", "/T", "/PID", &pid.to_string()])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()
            .await;
    }
    let _ = child.kill().await;
    let _ = child.wait().await;
}
