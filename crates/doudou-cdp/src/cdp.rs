//! Native async WebSocket Chrome `DevTools` Protocol (CDP) client with Patchright-inspired stealth.
//!
//! This transport **never** sends `Runtime.enable` or `Console.enable`. JavaScript evaluation
//! uses `Page.createIsolatedWorld` (`"doudou_isolated"`) or direct `Runtime.evaluate` with
//! `awaitPromise: true, returnByValue: true` without enabling runtime inspection domains.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use async_trait::async_trait;
use base64::Engine as _;
use base64::engine::general_purpose::STANDARD as BASE64;
use doudou_core::{DoudouError, Result, utc_now};
use futures_util::{SinkExt as _, StreamExt as _};
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value, json};
use tokio::sync::{Notify, OnceCell, RwLock, broadcast, mpsc, oneshot};
use tokio::task::JoinHandle;
use tokio_tungstenite::tungstenite::Message;
use tracing::{debug, trace, warn};

use crate::chrome::ChromeProcess;

/// Isolated world name used for stealth DOM evaluation without calling `Runtime.enable`.
pub const ISOLATED_WORLD_NAME: &str = "doudou_isolated";

/// Default timeout for a single CDP JSON-RPC command round-trip.
pub const DEFAULT_COMMAND_TIMEOUT: Duration = Duration::from_secs(30);

/// CDP methods strictly forbidden by Patchright-style stealth rules.
pub const FORBIDDEN_CDP_METHODS: &[&str] = &["Runtime.enable", "Console.enable"];

/// URL patterns blocked when aborting media streams via `Network.setBlockedURLs`.
const MEDIA_ONLY_BLOCKED_URLS: &[&str] = &[
    "*.mp4*",
    "*.m3u8*",
    "*.m4s*",
    "*.flv*",
    "*.webm*",
    "*.ts?*",
    "*://*.douyinvod.com/*",
];

/// Extended URL patterns blocked in [`MediaBlockMode::HeavyAssets`].
const HEAVY_ASSET_BLOCKED_URLS: &[&str] = &[
    "*.mp4*",
    "*.m3u8*",
    "*.m4s*",
    "*.flv*",
    "*.webm*",
    "*.woff*",
    "*.ttf*",
    "*.otf*",
    "*.png*",
    "*.jpg*",
    "*.jpeg*",
    "*.webp*",
    "*.gif*",
    "*://*.douyinvod.com/*",
];

/// Raw CDP event emitted by the browser over the WebSocket stream.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct CdpEvent {
    /// CDP event method name (e.g. `Page.loadEventFired`, `Network.responseReceived`).
    pub method: String,
    /// Event parameter payload.
    pub params: Value,
    /// Attached target session id when the event originates from a flattened session.
    pub session_id: Option<String>,
}

/// An accessibility node from a single page snapshot.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AxNode {
    pub node_id: String,
    pub parent_id: Option<String>,
    pub role: String,
    pub name: String,
    pub description: String,
    pub value: String,
    pub disabled: bool,
    pub focused: bool,
    pub ignored: bool,
    pub backend_dom_node_id: Option<i64>,
    pub child_ids: Vec<String>,
}

/// Decode the nodes of an `Accessibility.getFullAXTree` response in the order Chrome returns them.
pub fn parse_ax_tree_nodes(result: &Value) -> Vec<AxNode> {
    let Some(nodes) = result["nodes"].as_array() else {
        return Vec::new();
    };
    nodes
        .iter()
        .filter_map(|node| {
            let node_id = node["nodeId"].as_str()?.to_owned();
            let text = |field: &str| match &node[field]["value"] {
                Value::String(s) => s.clone(),
                value @ (Value::Number(_) | Value::Bool(_)) => value.to_string(),
                _ => String::new(),
            };
            let mut disabled = false;
            let mut focused = false;
            if let Some(properties) = node["properties"].as_array() {
                for property in properties {
                    let enabled = property["value"]["value"].as_bool().unwrap_or(false);
                    match property["name"].as_str() {
                        Some("disabled") => disabled = enabled,
                        Some("focused") => focused = enabled,
                        _ => {}
                    }
                }
            }
            Some(AxNode {
                node_id,
                parent_id: node["parentId"].as_str().map(str::to_owned),
                role: text("role"),
                name: text("name"),
                description: text("description"),
                value: text("value"),
                disabled,
                focused,
                ignored: node["ignored"].as_bool().unwrap_or(false),
                backend_dom_node_id: node["backendDOMNodeId"].as_i64(),
                child_ids: node["childIds"]
                    .as_array()
                    .into_iter()
                    .flatten()
                    .filter_map(Value::as_str)
                    .map(str::to_owned)
                    .collect(),
            })
        })
        .collect()
}

/// Average the four vertices of a content quad with visible width, height and area.
pub fn quad_center(quad: &[f64]) -> Option<(f64, f64)> {
    let &[x1, y1, x2, y2, x3, y3, x4, y4] = quad else {
        return None;
    };
    if !quad.iter().all(|value| value.is_finite()) {
        return None;
    }
    let width = x1.max(x2).max(x3).max(x4) - x1.min(x2).min(x3).min(x4);
    let height = y1.max(y2).max(y3).max(y4) - y1.min(y2).min(y3).min(y4);
    let twice_area = (x3 - x1) * (y4 - y2) - (y3 - y1) * (x4 - x2);
    if width <= 1.0 || height <= 1.0 || twice_area == 0.0 {
        return None;
    }
    Some((
        x1.midpoint(x3).midpoint(x2.midpoint(x4)),
        y1.midpoint(y3).midpoint(y2.midpoint(y4)),
    ))
}

/// JavaScript execution world selector for [`CdpPageOps::eval_json`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum EvalWorld {
    /// Page main world (shares cookies/origin/page globals; runs without `Runtime.enable`).
    Main,
    /// Dedicated isolated world (`"doudou_isolated"`) created via `Page.createIsolatedWorld`.
    Isolated,
}

/// Page navigation readiness target.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum LoadWait {
    /// Wait until `DOMContentLoaded` (`document.readyState` is `interactive` or `complete`).
    DomContentLoaded,
    /// Wait until full `load` (`document.readyState` is `complete`).
    Load,
}

/// Mouse button for synthetic input dispatch.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum MouseButton {
    /// Primary (left) mouse button.
    Left,
    /// Secondary (right) mouse button.
    Right,
    /// Middle mouse button.
    Middle,
}

impl MouseButton {
    fn as_cdp(self) -> &'static str {
        match self {
            Self::Left => "left",
            Self::Right => "right",
            Self::Middle => "middle",
        }
    }

    fn buttons_mask(self) -> u32 {
        match self {
            Self::Left => 1,
            Self::Right => 2,
            Self::Middle => 4,
        }
    }
}

/// Keyboard modifier flags for CDP `Input.dispatchKeyEvent`.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct KeyModifiers {
    /// Alt / Option modifier.
    pub alt: bool,
    /// Control modifier.
    pub ctrl: bool,
    /// Meta / Command / Windows modifier.
    pub meta: bool,
    /// Shift modifier.
    pub shift: bool,
}

impl KeyModifiers {
    /// Encode modifiers into the CDP bitmask (`Alt=1, Ctrl=2, Meta=4, Shift=8`).
    pub fn to_cdp_bitmask(self) -> u8 {
        let mut mask = 0u8;
        if self.alt {
            mask |= 1;
        }
        if self.ctrl {
            mask |= 2;
        }
        if self.meta {
            mask |= 4;
        }
        if self.shift {
            mask |= 8;
        }
        mask
    }
}

/// Specification for a synthetic keyboard key press (`keyDown` + `keyUp`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct KeyEventSpec {
    /// DOM `KeyboardEvent.key` value (e.g. `"Enter"`, `"Backspace"`, `"a"`).
    pub key: String,
    /// Optional DOM `KeyboardEvent.code` value (e.g. `"Enter"`, `"KeyA"`).
    pub code: Option<String>,
    /// Optional inserted character text for `keyDown`.
    pub text: Option<String>,
    /// Optional Windows virtual key code (e.g. `13` for Enter, `8` for Backspace).
    pub windows_virtual_key_code: Option<i32>,
    /// Active modifier keys.
    pub modifiers: KeyModifiers,
}

impl KeyEventSpec {
    /// Construct a simple key spec by DOM key name with common virtual key defaults.
    pub fn named(key: impl Into<String>) -> Self {
        let key = key.into();
        let (code, vk, text) = match key.as_str() {
            "Enter" => (Some("Enter".to_owned()), Some(13), Some("\r".to_owned())),
            "Backspace" => (Some("Backspace".to_owned()), Some(8), None),
            "Escape" => (Some("Escape".to_owned()), Some(27), None),
            "Tab" => (Some("Tab".to_owned()), Some(9), None),
            "ArrowDown" => (Some("ArrowDown".to_owned()), Some(40), None),
            "ArrowUp" => (Some("ArrowUp".to_owned()), Some(38), None),
            _ => (None, None, None),
        };
        Self {
            key,
            code,
            text,
            windows_virtual_key_code: vk,
            modifiers: KeyModifiers::default(),
        }
    }
}

/// Desired body encoding for [`CdpPageOps::fetch_in_page`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum FetchResponseKind {
    /// Return UTF-8 `body_text` only.
    Text,
    /// Return base64-encoded `body_base64` only.
    Binary,
    /// Return both `body_text` (when text-like) and `body_base64`.
    Both,
}

/// Request specification for in-page `fetch()` execution.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FetchRequest {
    /// Target URL fetched from the active page's origin and cookie jar.
    pub url: String,
    /// HTTP method (e.g. `"GET"`, `"POST"`).
    pub method: String,
    /// Optional HTTP request headers.
    pub headers: BTreeMap<String, String>,
    /// Optional base64-encoded request body bytes.
    pub body_base64: Option<String>,
    /// Request timeout in milliseconds enforced via `AbortController`.
    pub timeout_ms: u64,
    /// Desired response body representation.
    pub response_kind: FetchResponseKind,
    /// When `true`, passes `redirect: 'manual'` to `fetch()` so non-idempotent writes
    /// never automatically replay a POST body across 307/308 redirects.
    #[serde(default)]
    pub no_redirect: bool,
}

impl FetchRequest {
    /// Create a `GET` request returning UTF-8 text with a 15-second timeout.
    pub fn get_text(url: impl Into<String>) -> Self {
        Self {
            url: url.into(),
            method: "GET".to_owned(),
            headers: BTreeMap::new(),
            body_base64: None,
            timeout_ms: 15_000,
            response_kind: FetchResponseKind::Text,
            no_redirect: false,
        }
    }

    /// Create a bodyless request for response headers.
    pub fn head(url: impl Into<String>) -> Self {
        Self {
            method: "HEAD".to_owned(),
            ..Self::get_text(url)
        }
    }

    /// Encode ordered form pairs, including repeated names, as a UTF-8 form body.
    pub fn post_form(url: impl Into<String>, form_pairs: &[(String, String)]) -> Self {
        let body = url::form_urlencoded::Serializer::new(String::new())
            .extend_pairs(form_pairs)
            .finish();
        Self::post_bytes(
            url,
            "application/x-www-form-urlencoded; charset=UTF-8",
            body.as_bytes(),
        )
        .with_response_kind(FetchResponseKind::Text)
        .with_header("accept", "application/json, text/plain, */*")
    }

    /// Insert or replace a request header using a case-insensitive name.
    #[must_use]
    pub fn with_header(mut self, key: impl Into<String>, value: impl Into<String>) -> Self {
        let key = key.into().to_ascii_lowercase();
        self.headers
            .retain(|existing, _| !existing.eq_ignore_ascii_case(&key));
        self.headers.insert(key, value.into());
        self
    }

    /// Create a `POST` request with raw binary payload (e.g. `application/x-protobuf`).
    pub fn post_bytes(url: impl Into<String>, content_type: &str, body: &[u8]) -> Self {
        let mut headers = BTreeMap::new();
        headers.insert("content-type".to_owned(), content_type.to_owned());
        Self {
            url: url.into(),
            method: "POST".to_owned(),
            headers,
            body_base64: Some(BASE64.encode(body)),
            timeout_ms: 15_000,
            response_kind: FetchResponseKind::Binary,
            no_redirect: false,
        }
    }

    /// Override the request timeout in milliseconds.
    #[must_use]
    pub fn with_timeout_ms(mut self, timeout_ms: u64) -> Self {
        self.timeout_ms = timeout_ms;
        self
    }

    /// Override the desired response body kind.
    #[must_use]
    pub fn with_response_kind(mut self, kind: FetchResponseKind) -> Self {
        self.response_kind = kind;
        self
    }

    /// Disable automatic HTTP redirect following (`redirect: 'manual'`).
    #[must_use]
    pub fn with_no_redirect(mut self) -> Self {
        self.no_redirect = true;
        self
    }
}

/// Return `true` when `headers` indicate a UTF-8 text request body (`form`, `json`, or `text/*`)
/// that should be passed as a JavaScript `string` to `fetch()` so in-page security SDK interceptors
/// (such as Douyin's `bdms`/`secsdk` body hashers) receive the same body representation as `axios`.
pub(crate) fn is_text_content_type(headers: &BTreeMap<String, String>) -> bool {
    headers
        .iter()
        .find(|(k, _)| k.eq_ignore_ascii_case("content-type"))
        .map(|(_, v)| v.trim().to_ascii_lowercase())
        .is_some_and(|ct| {
            ct.starts_with("application/x-www-form-urlencoded")
                || ct.starts_with("application/json")
                || ct.starts_with("text/")
        })
}

/// Result returned by in-page `fetch()`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FetchResponse {
    /// HTTP status code.
    pub status: u16,
    /// True when status is in `200..300`.
    pub ok: bool,
    /// Lowercased response headers.
    pub headers: BTreeMap<String, String>,
    /// Response body as UTF-8 text when requested.
    pub body_text: Option<String>,
    /// Response body as base64 when requested.
    pub body_base64: Option<String>,
}

impl FetchResponse {
    /// Decode `body_base64` into raw bytes if present.
    pub fn decode_bytes(&self) -> Result<Vec<u8>> {
        let Some(encoded) = &self.body_base64 else {
            return Ok(self
                .body_text
                .as_ref()
                .map(|s| s.as_bytes().to_vec())
                .unwrap_or_default());
        };
        BASE64.decode(encoded).map_err(|err| {
            DoudouError::new(
                "PROTOCOL_DECODE_ERROR",
                format!("Failed to base64-decode in-page fetch body: {err}"),
            )
        })
    }

    /// Parse `body_text` as JSON.
    pub fn parse_json(&self) -> Result<Value> {
        let text = self.body_text.as_deref().ok_or_else(|| {
            DoudouError::new(
                "PROTOCOL_DECODE_ERROR",
                "In-page fetch response does not contain text body.",
            )
        })?;
        serde_json::from_str(text).map_err(|err| {
            DoudouError::new(
                "PROTOCOL_DECODE_ERROR",
                format!("Failed to parse in-page fetch response as JSON: {err}"),
            )
        })
    }
}

/// Browser cookie returned by CDP `Network.getCookies`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Cookie {
    /// Cookie name.
    pub name: String,
    /// Cookie value.
    pub value: String,
    /// Cookie domain.
    pub domain: String,
    /// Cookie path.
    pub path: String,
    /// Expiration timestamp in Unix seconds (`-1` for session cookies).
    pub expires: f64,
    /// `HttpOnly` flag.
    pub http_only: bool,
    /// `Secure` flag.
    pub secure: bool,
    /// Optional `SameSite` attribute.
    pub same_site: Option<String>,
}

/// Rectangular viewport clip region passed to CDP `Page.captureScreenshot`.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct ScreenshotClip {
    /// Left offset in CSS pixels.
    pub x: f64,
    /// Top offset in CSS pixels.
    pub y: f64,
    /// Width in CSS pixels.
    pub width: f64,
    /// Height in CSS pixels.
    pub height: f64,
    /// Device scale factor (e.g. `2.0` for crisp QR codes).
    pub scale: f64,
}

/// Media/asset blocking policy for [`CdpPageOps::enable_media_abort`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum MediaBlockMode {
    /// Block heavy video/audio streams while keeping images and fonts intact.
    MediaOnly,
    /// Block video/audio streams, web fonts, and images for minimal bandwidth.
    HeavyAssets,
}

/// Captured network request/response pair collected via CDP `Network` events.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CapturedNetworkExchange {
    /// CDP `requestId`.
    pub request_id: String,
    /// Full request URL.
    pub url: String,
    /// HTTP method.
    pub method: String,
    /// HTTP status code once `Network.responseReceived` arrives.
    pub status: Option<u16>,
    /// Response MIME type.
    pub mime_type: Option<String>,
    /// Request headers.
    pub request_headers: BTreeMap<String, String>,
    /// Response headers.
    pub response_headers: BTreeMap<String, String>,
    /// Captured request body bytes when present (e.g. `POST` Protobuf payload).
    pub request_body: Option<Vec<u8>>,
    /// Captured response body bytes fetched via `Network.getResponseBody`.
    pub response_body: Option<Vec<u8>>,
    /// Resource type reported by Chromium (e.g. `Fetch`, `XHR`, `Media`).
    pub resource_type: Option<String>,
    /// UTC timestamp when captured.
    pub timestamp: String,
}

/// One captured WebSocket frame received via CDP `Network.webSocketFrameReceived`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CapturedWebSocketFrame {
    /// CDP WebSocket `requestId`.
    pub request_id: String,
    /// WebSocket URL recorded from `Network.webSocketCreated` (may be empty if created before capture).
    pub url: String,
    /// WebSocket opcode (`1` = text, `2` = binary).
    pub opcode: u8,
    /// Raw decoded payload bytes (`BASE64` decoded for binary frames, UTF-8 bytes for text frames).
    pub payload: Vec<u8>,
    /// UTC timestamp when captured.
    pub timestamp: String,
}

/// Maximum cumulative request+response body bytes retained in [`NetworkCaptureBuffer`]
/// before trimming bodies from the oldest captured exchanges.
const MAX_CAPTURE_BODY_BYTES: usize = 64 * 1024 * 1024;
const MAX_CAPTURED_EXCHANGES: usize = 4096;
const MAX_CAPTURE_WS_FRAMES: usize = 2048;

/// Result of reading WebSocket frames from [`NetworkCaptureBuffer::ws_frames_since_checked`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WsFrameBatch {
    /// Next monotonic sequence cursor to pass into the subsequent call.
    pub next_cursor: u64,
    /// Oldest sequence number still retained in the ring buffer (or `next_cursor` if empty).
    pub oldest_cursor: u64,
    /// `true` when frames at or after the requested cursor were evicted before being read.
    pub gap_detected: bool,
    /// Cumulative count of WebSocket frames evicted by ring-buffer overflow.
    pub dropped_frames: u64,
    /// Captured frames with sequence `>= cursor`, paired with their monotonic sequence number.
    pub frames: Vec<(u64, CapturedWebSocketFrame)>,
}

const MAX_ACTIVE_WS_URLS: usize = 64;
const CDP_NETWORK_MAX_TOTAL_BUFFER_BYTES: usize = 64 * 1024 * 1024;
const CDP_NETWORK_MAX_RESOURCE_BUFFER_BYTES: usize = 16 * 1024 * 1024;

#[derive(Debug, Default)]
struct CaptureBufferInner {
    exchanges: Vec<CapturedNetworkExchange>,
    updated_at: Vec<Instant>,
    index_by_id: HashMap<String, usize>,
    total_body_bytes: usize,
    trim_cursor: usize,
    preserved_im_init_idx: Option<usize>,
    generation: u64,
    ws_frames: Vec<(u64, CapturedWebSocketFrame)>,
    next_ws_seq: u64,
    ws_seq_source: Option<Arc<AtomicU64>>,
    ws_dropped_count: u64,
    active_ws_urls: BTreeMap<String, String>,
    active_ws_order: Vec<String>,
}

impl CaptureBufferInner {
    fn body_bytes(exchange: &CapturedNetworkExchange) -> usize {
        exchange.request_body.as_ref().map_or(0, Vec::len)
            + exchange.response_body.as_ref().map_or(0, Vec::len)
    }

    fn is_im_init_exchange(ex: &CapturedNetworkExchange) -> bool {
        (ex.url.contains("/v1/message/get_message_by_init")
            || ex.url.contains("/v2/message/get_by_user_init"))
            && ex.status == Some(200)
            && ex.request_body.is_some()
            && ex.response_body.is_some()
    }

    fn trim_oldest_bodies(&mut self, protect_idx: usize) {
        let latest_im_init_idx = self.exchanges.iter().rposition(Self::is_im_init_exchange);
        if let Some(prev_idx) = self.preserved_im_init_idx
            && Some(prev_idx) != latest_im_init_idx
            && prev_idx != protect_idx
            && prev_idx < self.trim_cursor
            && let Some(item) = self.exchanges.get_mut(prev_idx)
        {
            let freed = Self::body_bytes(item);
            if freed > 0 {
                item.request_body = None;
                item.response_body = None;
                self.total_body_bytes = self.total_body_bytes.saturating_sub(freed);
            }
        }
        self.preserved_im_init_idx = latest_im_init_idx;

        while self.total_body_bytes > MAX_CAPTURE_BODY_BYTES
            && self.trim_cursor < self.exchanges.len()
        {
            if self.trim_cursor == protect_idx {
                break;
            }
            if Some(self.trim_cursor) == latest_im_init_idx {
                self.trim_cursor += 1;
                continue;
            }
            let item = &mut self.exchanges[self.trim_cursor];
            let freed = Self::body_bytes(item);
            if freed > 0 {
                item.request_body = None;
                item.response_body = None;
                self.total_body_bytes = self.total_body_bytes.saturating_sub(freed);
            }
            self.trim_cursor += 1;
        }
    }

    fn compact_if_needed(&mut self) {
        if self.exchanges.len() <= MAX_CAPTURED_EXCHANGES {
            return;
        }
        let keep_tail = MAX_CAPTURED_EXCHANGES / 2;
        let split_at = self.exchanges.len().saturating_sub(keep_tail);
        let latest_im_init_idx = self.exchanges.iter().rposition(Self::is_im_init_exchange);

        let mut new_exchanges = Vec::with_capacity(keep_tail + 1);
        let mut new_updated_at = Vec::with_capacity(keep_tail + 1);
        if let Some(init_idx) = latest_im_init_idx
            && init_idx < split_at
        {
            new_exchanges.push(self.exchanges[init_idx].clone());
            new_updated_at.push(self.updated_at[init_idx]);
        }
        new_exchanges.extend(self.exchanges.drain(split_at..));
        new_updated_at.extend(self.updated_at.drain(split_at..));

        self.exchanges = new_exchanges;
        self.updated_at = new_updated_at;
        self.index_by_id.clear();
        self.total_body_bytes = 0;
        self.trim_cursor = 0;
        self.preserved_im_init_idx = None;
        for (idx, ex) in self.exchanges.iter().enumerate() {
            self.index_by_id.insert(ex.request_id.clone(), idx);
            self.total_body_bytes = self.total_body_bytes.saturating_add(Self::body_bytes(ex));
            if Self::is_im_init_exchange(ex) {
                self.preserved_im_init_idx = Some(idx);
            }
        }
    }
}

/// Thread-safe buffer of captured network exchanges populated by `enable_network_capture`.
#[derive(Debug, Clone, Default)]
pub struct NetworkCaptureBuffer {
    inner: Arc<Mutex<CaptureBufferInner>>,
    notify: Arc<Notify>,
}

impl NetworkCaptureBuffer {
    /// Create an empty capture buffer.
    pub fn new() -> Self {
        Self::default()
    }

    /// Record an active WebSocket connection opened by the page (`Network.webSocketCreated`).
    pub fn record_ws_created(&self, request_id: impl Into<String>, url: impl Into<String>) {
        let mut guard = self.inner.lock().expect("network capture lock poisoned");
        let req_id = request_id.into();
        let url = url.into();
        guard.active_ws_order.retain(|id| id != &req_id);
        guard.active_ws_order.push(req_id.clone());
        guard.active_ws_urls.insert(req_id, url);
        while guard.active_ws_order.len() > MAX_ACTIVE_WS_URLS {
            let oldest = guard.active_ws_order.remove(0);
            guard.active_ws_urls.remove(&oldest);
        }
    }

    /// Remove a closed or failed WebSocket connection (`Network.webSocketClosed` / error).
    pub fn record_ws_closed(&self, request_id: &str) {
        let mut guard = self.inner.lock().expect("network capture lock poisoned");
        guard.active_ws_urls.remove(request_id);
        guard.active_ws_order.retain(|id| id != request_id);
    }

    /// Clear all tracked active WebSocket connections (e.g. on main-frame navigation or lag recovery).
    pub fn clear_ws_connections(&self) {
        let mut guard = self.inner.lock().expect("network capture lock poisoned");
        guard.active_ws_urls.clear();
        guard.active_ws_order.clear();
    }

    /// Return the deduplicated URLs of currently tracked open WebSocket connections on this page.
    pub fn active_ws_urls(&self) -> Vec<String> {
        let guard = self.inner.lock().expect("network capture lock poisoned");
        let unique: std::collections::BTreeSet<String> =
            guard.active_ws_urls.values().cloned().collect();
        unique.into_iter().collect()
    }

    /// Bind this buffer's WebSocket frame sequence numbers to a shared monotonic counter so
    /// tab recreations within the same session never reset WS cursors backward.
    pub fn bind_ws_sequence_counter(&self, counter: Arc<AtomicU64>) {
        let mut guard = self.inner.lock().expect("network capture lock poisoned");
        let current = counter.load(Ordering::SeqCst);
        if guard.next_ws_seq > current {
            counter.fetch_max(guard.next_ws_seq, Ordering::SeqCst);
        } else {
            guard.next_ws_seq = current;
        }
        guard.ws_seq_source = Some(counter);
    }

    /// Record one received WebSocket frame (bounded ring) and wake waiters.
    pub fn push_ws_frame(&self, frame: CapturedWebSocketFrame) {
        {
            let mut guard = self.inner.lock().expect("network capture lock poisoned");
            let seq = if let Some(ref counter) = guard.ws_seq_source {
                let s = counter.fetch_add(1, Ordering::SeqCst);
                guard.next_ws_seq = s.saturating_add(1);
                s
            } else {
                let s = guard.next_ws_seq;
                guard.next_ws_seq = guard.next_ws_seq.saturating_add(1);
                s
            };
            guard.ws_frames.push((seq, frame));
            if guard.ws_frames.len() > MAX_CAPTURE_WS_FRAMES {
                let overflow = guard.ws_frames.len() - MAX_CAPTURE_WS_FRAMES;
                guard.ws_frames.drain(..overflow);
                guard.ws_dropped_count = guard.ws_dropped_count.saturating_add(overflow as u64);
            }
        }
        self.notify.notify_waiters();
    }

    /// Return the current WebSocket frame sequence watermark.
    pub fn ws_cursor(&self) -> u64 {
        self.inner
            .lock()
            .expect("network capture lock poisoned")
            .next_ws_seq
    }

    /// Return all captured WebSocket frames with sequence `>= cursor` and the new cursor.
    pub fn ws_frames_since(&self, cursor: u64) -> (u64, Vec<CapturedWebSocketFrame>) {
        let batch = self.ws_frames_since_checked(cursor);
        let frames = batch.frames.into_iter().map(|(_, f)| f).collect();
        (batch.next_cursor, frames)
    }

    /// Wake all tasks currently awaiting [`Self::wait_change`] or [`Self::wait_for`].
    pub fn wake_waiters(&self) {
        self.notify.notify_waiters();
    }

    /// Return all captured WebSocket frames with sequence `>= cursor`, along with ring-buffer
    /// overflow / session-restart gap metadata so streaming consumers never drop frames silently.
    pub fn ws_frames_since_checked(&self, cursor: u64) -> WsFrameBatch {
        let guard = self.inner.lock().expect("network capture lock poisoned");
        let oldest_cursor = guard
            .ws_frames
            .first()
            .map_or(guard.next_ws_seq, |(seq, _)| *seq);
        let cursor_ahead_of_session = cursor > guard.next_ws_seq;
        let has_eviction_gap = oldest_cursor > cursor;
        let effective_cursor = if cursor_ahead_of_session {
            oldest_cursor
        } else {
            cursor
        };
        let gap_detected = cursor_ahead_of_session || has_eviction_gap;
        let dropped_frames = if cursor_ahead_of_session {
            cursor.saturating_sub(oldest_cursor)
        } else if has_eviction_gap {
            oldest_cursor.saturating_sub(cursor)
        } else {
            0
        };
        let frames = guard
            .ws_frames
            .iter()
            .filter(|(seq, _)| *seq >= effective_cursor)
            .cloned()
            .collect();
        WsFrameBatch {
            next_cursor: guard.next_ws_seq,
            oldest_cursor,
            gap_detected,
            dropped_frames,
            frames,
        }
    }

    /// Record or update an exchange by `request_id` in O(1) time and wake waiters.
    pub fn upsert(&self, exchange: CapturedNetworkExchange) {
        {
            let mut guard = self.inner.lock().expect("network capture lock poisoned");
            let added_bytes = CaptureBufferInner::body_bytes(&exchange);
            let idx = if let Some(&existing_idx) = guard.index_by_id.get(&exchange.request_id) {
                let prev_bytes = CaptureBufferInner::body_bytes(&guard.exchanges[existing_idx]);
                guard.total_body_bytes = guard
                    .total_body_bytes
                    .saturating_sub(prev_bytes)
                    .saturating_add(added_bytes);
                guard.exchanges[existing_idx] = exchange;
                guard.updated_at[existing_idx] = Instant::now();
                existing_idx
            } else {
                let idx = guard.exchanges.len();
                guard.index_by_id.insert(exchange.request_id.clone(), idx);
                guard.total_body_bytes = guard.total_body_bytes.saturating_add(added_bytes);
                guard.exchanges.push(exchange);
                guard.updated_at.push(Instant::now());
                idx
            };
            guard.trim_oldest_bodies(idx);
            guard.compact_if_needed();
        }
        self.notify.notify_waiters();
    }

    /// Update an existing exchange in-place by `request_id` in O(1) time via a mutator closure.
    pub fn update_by_id(
        &self,
        request_id: &str,
        updater: impl FnOnce(&mut CapturedNetworkExchange),
    ) -> bool {
        let found_existing = {
            let mut guard = self.inner.lock().expect("network capture lock poisoned");
            if let Some(&idx) = guard.index_by_id.get(request_id) {
                let prev_bytes = CaptureBufferInner::body_bytes(&guard.exchanges[idx]);
                updater(&mut guard.exchanges[idx]);
                guard.updated_at[idx] = Instant::now();
                let next_bytes = CaptureBufferInner::body_bytes(&guard.exchanges[idx]);
                guard.total_body_bytes = guard
                    .total_body_bytes
                    .saturating_sub(prev_bytes)
                    .saturating_add(next_bytes);
                guard.trim_oldest_bodies(idx);
                true
            } else {
                false
            }
        };
        if found_existing {
            self.notify.notify_waiters();
        }
        found_existing
    }

    /// Return the total number of captured exchanges without cloning.
    pub fn len(&self) -> usize {
        self.inner
            .lock()
            .expect("network capture lock poisoned")
            .exchanges
            .len()
    }

    /// Return `true` when no exchanges have been captured.
    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    /// Return the set of captured `request_id`s without cloning exchange payloads.
    pub fn request_ids(&self) -> std::collections::HashSet<String> {
        let guard = self.inner.lock().expect("network capture lock poisoned");
        guard
            .exchanges
            .iter()
            .map(|ex| ex.request_id.clone())
            .collect()
    }

    /// Visit every captured exchange in capture order without cloning.
    pub fn for_each(&self, mut visitor: impl FnMut(&CapturedNetworkExchange)) {
        let guard = self.inner.lock().expect("network capture lock poisoned");
        for ex in &guard.exchanges {
            visitor(ex);
        }
    }

    /// Visit captured exchanges starting at `start_index` without cloning unrelated entries.
    pub fn for_each_from(
        &self,
        start_index: usize,
        mut visitor: impl FnMut(&CapturedNetworkExchange),
    ) {
        let guard = self.inner.lock().expect("network capture lock poisoned");
        for ex in guard.exchanges.get(start_index..).unwrap_or(&[]) {
            visitor(ex);
        }
    }

    /// Clone only captured exchanges that satisfy `predicate`.
    pub fn filter_cloned(
        &self,
        predicate: impl Fn(&CapturedNetworkExchange) -> bool,
    ) -> Vec<CapturedNetworkExchange> {
        let guard = self.inner.lock().expect("network capture lock poisoned");
        guard
            .exchanges
            .iter()
            .filter(|ex| predicate(ex))
            .cloned()
            .collect()
    }

    /// Search exchanges in reverse capture order and map the first match without cloning others.
    pub fn find_rev_map<T>(&self, f: impl Fn(&CapturedNetworkExchange) -> Option<T>) -> Option<T> {
        let guard = self.inner.lock().expect("network capture lock poisoned");
        guard.exchanges.iter().rev().find_map(f)
    }

    /// Search exchanges in reverse capture order with each entry's age since last update.
    pub fn find_rev_map_with_age<T>(
        &self,
        f: impl Fn(&CapturedNetworkExchange, Duration) -> Option<T>,
    ) -> Option<T> {
        let guard = self.inner.lock().expect("network capture lock poisoned");
        let now = Instant::now();
        guard
            .exchanges
            .iter()
            .zip(guard.updated_at.iter())
            .rev()
            .find_map(|(ex, ts)| f(ex, now.saturating_duration_since(*ts)))
    }

    /// Map matching exchanges in capture order without cloning unrelated entries.
    pub fn collect_map<T>(&self, f: impl Fn(&CapturedNetworkExchange) -> Option<T>) -> Vec<T> {
        let guard = self.inner.lock().expect("network capture lock poisoned");
        guard.exchanges.iter().filter_map(f).collect()
    }

    /// Snapshot all captured exchanges.
    pub fn snapshot(&self) -> Vec<CapturedNetworkExchange> {
        self.inner
            .lock()
            .expect("network capture lock poisoned")
            .exchanges
            .clone()
    }

    /// Return the monotonic clear/drain generation counter.
    pub fn generation(&self) -> u64 {
        self.inner
            .lock()
            .expect("network capture lock poisoned")
            .generation
    }

    /// Drain and return all captured exchanges.
    pub fn take_all(&self) -> Vec<CapturedNetworkExchange> {
        let mut guard = self.inner.lock().expect("network capture lock poisoned");
        guard.index_by_id.clear();
        guard.updated_at.clear();
        guard.total_body_bytes = 0;
        guard.trim_cursor = 0;
        guard.preserved_im_init_idx = None;
        guard.generation = guard.generation.wrapping_add(1);
        std::mem::take(&mut guard.exchanges)
    }

    /// Clear all captured exchanges.
    pub fn clear(&self) {
        let mut guard = self.inner.lock().expect("network capture lock poisoned");
        guard.exchanges.clear();
        guard.updated_at.clear();
        guard.index_by_id.clear();
        guard.total_body_bytes = 0;
        guard.trim_cursor = 0;
        guard.preserved_im_init_idx = None;
        guard.generation = guard.generation.wrapping_add(1);
    }

    /// Wait until any capture upsert/update occurs or `timeout` elapses.
    pub async fn wait_change(&self, timeout: Duration) {
        let notified = self.notify.notified();
        tokio::pin!(notified);
        notified.as_mut().enable();
        let _ = tokio::time::timeout(timeout, notified).await;
    }

    /// Race-free WebSocket frame wait: registers the wakeup waiter *before* checking whether
    /// `ws_cursor() > cursor` so frames arriving between `ws_frames_since_checked` and awaiting
    /// can never miss a `notify_waiters()` signal.
    pub async fn wait_ws_since(&self, cursor: u64, timeout: Duration) {
        let notified = self.notify.notified();
        tokio::pin!(notified);
        notified.as_mut().enable();
        if self.ws_cursor() > cursor {
            return;
        }
        let _ = tokio::time::timeout(timeout, notified).await;
    }

    /// Wait until any captured exchange satisfies `predicate`, or return `None` on timeout.
    pub async fn wait_for(
        &self,
        timeout: Duration,
        predicate: impl Fn(&CapturedNetworkExchange) -> bool,
    ) -> Option<CapturedNetworkExchange> {
        let deadline = Instant::now() + timeout;
        loop {
            let notified = self.notify.notified();
            tokio::pin!(notified);
            notified.as_mut().enable();
            {
                let guard = self.inner.lock().expect("network capture lock poisoned");
                if let Some(found) = guard.exchanges.iter().find(|item| predicate(item)) {
                    return Some(found.clone());
                }
            }
            let remaining = deadline.saturating_duration_since(Instant::now());
            if remaining.is_zero() {
                return None;
            }
            if tokio::time::timeout(remaining, notified).await.is_err() {
                return None;
            }
        }
    }
}

/// Async abstraction implemented by both live [`CdpPage`] and [`crate::fake::FakeCdpPage`].
#[async_trait]
pub trait CdpPageOps: Send + Sync {
    /// Navigate the page to `url` and wait for `wait` within `timeout`.
    async fn goto(&self, url: &str, wait: LoadWait, timeout: Duration) -> Result<String>;

    /// Wait until the current page satisfies `wait` within `timeout`.
    async fn wait_for_load(&self, wait: LoadWait, timeout: Duration) -> Result<()>;

    /// Return the current top-level page URL.
    async fn current_url(&self) -> Result<String>;

    /// Return the current document title.
    async fn title(&self) -> Result<String>;

    /// Read the accessibility tree for the current document.
    async fn ax_tree(&self) -> Result<Vec<AxNode>>;

    /// Scroll a DOM node into view and return its first usable content quad's center.
    async fn content_quad_center(&self, backend_dom_node_id: i64) -> Result<Option<(f64, f64)>>;

    /// Evaluate a JavaScript expression returning JSON in either [`EvalWorld::Main`] or [`EvalWorld::Isolated`].
    async fn eval_json(&self, expression: &str, world: EvalWorld) -> Result<Value>;

    /// Execute an in-page `fetch()` request using the page's origin and cookie jar.
    async fn fetch_in_page(&self, request: &FetchRequest) -> Result<FetchResponse>;

    /// Read cookies matching the given URLs (or all cookies when `urls` is empty).
    async fn cookies(&self, urls: &[&str]) -> Result<Vec<Cookie>>;

    /// Inject cookies into the browser's cookie jar via CDP `Network.setCookies`.
    async fn set_cookies(&self, cookies: &[Cookie]) -> Result<()>;

    /// Delete a specific cookie from the browser's cookie jar via CDP `Network.deleteCookies`.
    async fn delete_cookie(&self, name: &str, domain: &str, path: &str) -> Result<()>;

    /// Dispatch a synthetic mouse click at viewport coordinates `(x, y)`.
    async fn click_xy(&self, x: f64, y: f64, button: MouseButton, click_count: u32) -> Result<()>;

    /// Move the mouse cursor to viewport coordinates `(x, y)`.
    async fn mouse_move(&self, x: f64, y: f64) -> Result<()>;

    /// Dispatch a mouse wheel scroll event at `(x, y)` with `(delta_x, delta_y)`.
    async fn mouse_wheel(&self, x: f64, y: f64, delta_x: f64, delta_y: f64) -> Result<()>;

    /// Insert text directly into the focused input/editor via `Input.insertText`.
    async fn insert_text(&self, text: &str) -> Result<()>;

    /// Dispatch a keyboard `keyDown` + `keyUp` pair.
    async fn dispatch_key(&self, spec: &KeyEventSpec) -> Result<()>;

    /// Populate an `<input type="file">` matching `css_selector` with local file paths.
    async fn set_file_input_files(&self, css_selector: &str, files: &[PathBuf]) -> Result<()>;

    /// Set the local files on a file input identified by its backend DOM node ID.
    async fn set_file_input_files_by_backend_node(
        &self,
        backend_dom_node_id: i64,
        files: &[PathBuf],
    ) -> Result<()>;

    /// Capture a PNG screenshot of the current viewport.
    async fn screenshot_png(&self) -> Result<Vec<u8>>;

    /// Capture a PNG screenshot clipped to a specific viewport rectangle.
    async fn screenshot_clip_png(&self, clip: ScreenshotClip) -> Result<Vec<u8>> {
        let _ = clip;
        self.screenshot_png().await
    }

    /// Subscribe to network traffic matching any substring in `url_patterns` (all traffic if empty).
    async fn enable_network_capture(
        &self,
        url_patterns: Vec<String>,
    ) -> Result<NetworkCaptureBuffer>;

    /// Block heavy media/asset streams using `Network.setBlockedURLs` and/or `Fetch.enable`.
    async fn enable_media_abort(&self, mode: MediaBlockMode) -> Result<()>;

    /// Return the count of requests aborted by media blocking.
    fn blocked_media_requests(&self) -> usize;

    /// Access the active network capture buffer, if enabled.
    fn capture_buffer(&self) -> NetworkCaptureBuffer;

    /// Return `true` when this page target or its underlying CDP transport has closed.
    fn is_closed(&self) -> bool {
        false
    }

    /// Mark this page target as closed/unresponsive so `ChromeSession::ensure_page` discards and
    /// recreates the tab on the next operation.
    fn mark_closed(&self) {}

    /// Close this page target cleanly.
    async fn close(&self) -> Result<()>;
}

type PendingMap = Arc<Mutex<HashMap<u64, oneshot::Sender<Result<Value>>>>>;

/// Multiplexed async WebSocket connection to Chrome `DevTools` Protocol.
#[derive(Debug)]
pub struct CdpConnection {
    ws_url: String,
    next_id: AtomicU64,
    tx: mpsc::Sender<String>,
    pending: PendingMap,
    events: broadcast::Sender<CdpEvent>,
    fetch_paused_tx: Arc<Mutex<Vec<mpsc::UnboundedSender<CdpEvent>>>>,
    closed: Arc<AtomicBool>,
    browser_brand: Mutex<Option<crate::chrome::BrowserBrand>>,
    headless_ua_override: OnceCell<Option<Value>>,
    reader_task: Mutex<Option<JoinHandle<()>>>,
    writer_task: Mutex<Option<JoinHandle<()>>>,
}

impl CdpConnection {
    /// Open a native async WebSocket connection to `ws_url`.
    pub async fn connect(ws_url: &str) -> Result<Self> {
        let (ws_stream, _) = tokio_tungstenite::connect_async(ws_url)
            .await
            .map_err(|err| {
                DoudouError::new(
                    "CDP_CONNECT_FAILED",
                    format!("Failed to connect CDP WebSocket {ws_url}: {err}"),
                )
            })?;

        let (mut ws_sink, mut ws_reader) = ws_stream.split();
        let (tx, mut rx) = mpsc::channel::<String>(1024);
        let (events, _) = broadcast::channel::<CdpEvent>(4096);
        let fetch_paused_tx: Arc<Mutex<Vec<mpsc::UnboundedSender<CdpEvent>>>> =
            Arc::new(Mutex::new(Vec::new()));
        let pending: PendingMap = Arc::new(Mutex::new(HashMap::new()));
        let closed = Arc::new(AtomicBool::new(false));

        let writer_closed = Arc::clone(&closed);
        let writer_task = tokio::spawn(async move {
            while let Some(payload) = rx.recv().await {
                if let Err(err) = ws_sink.send(Message::text(payload)).await {
                    debug!(error = %err, "CDP WebSocket writer closed");
                    break;
                }
            }
            let _ = ws_sink.close().await;
            writer_closed.store(true, Ordering::SeqCst);
        });

        let reader_pending = Arc::clone(&pending);
        let reader_events = events.clone();
        let reader_fetch_paused = Arc::clone(&fetch_paused_tx);
        let reader_closed = Arc::clone(&closed);
        let reader_task = tokio::spawn(async move {
            while let Some(frame) = ws_reader.next().await {
                let text = match frame {
                    Ok(Message::Text(text)) => text,
                    Ok(Message::Binary(bytes)) => match String::from_utf8(bytes.to_vec()) {
                        Ok(s) => s.into(),
                        Err(_) => continue,
                    },
                    Ok(Message::Ping(_) | Message::Pong(_) | Message::Frame(_)) => continue,
                    Ok(Message::Close(_)) => break,
                    Err(err) => {
                        debug!(error = %err, "CDP WebSocket reader error");
                        break;
                    }
                };

                let parsed: Value = match serde_json::from_str(text.as_str()) {
                    Ok(val) => val,
                    Err(err) => {
                        warn!(error = %err, "ignoring malformed CDP JSON frame");
                        continue;
                    }
                };

                if let Some(id) = parsed.get("id").and_then(Value::as_u64) {
                    let waiter = {
                        let mut map = reader_pending.lock().expect("pending CDP map poisoned");
                        map.remove(&id)
                    };
                    if let Some(sender) = waiter {
                        let outcome = if let Some(err_obj) = parsed.get("error") {
                            let message = err_obj
                                .get("message")
                                .and_then(Value::as_str)
                                .unwrap_or("unknown CDP protocol error");
                            let code = err_obj.get("code").and_then(Value::as_i64);
                            Err(DoudouError::new(
                                "CDP_COMMAND_ERROR",
                                format!("CDP error: {message}"),
                            )
                            .with_details(json!({
                                "cdp_code": code,
                                "cdp_error": err_obj,
                            })))
                        } else {
                            Ok(parsed.get("result").cloned().unwrap_or(Value::Null))
                        };
                        let _ = sender.send(outcome);
                    }
                } else if let Some(method) = parsed.get("method").and_then(Value::as_str) {
                    let event = CdpEvent {
                        method: method.to_owned(),
                        params: parsed.get("params").cloned().unwrap_or_else(|| json!({})),
                        session_id: parsed
                            .get("sessionId")
                            .and_then(Value::as_str)
                            .map(str::to_owned),
                    };
                    trace!(method = %event.method, "received CDP event");
                    if event.method == "Fetch.requestPaused" {
                        let mut listeners = reader_fetch_paused
                            .lock()
                            .expect("fetch_paused_tx lock poisoned");
                        listeners.retain(|sender| sender.send(event.clone()).is_ok());
                    }
                    let _ = reader_events.send(event);
                }
            }

            reader_closed.store(true, Ordering::SeqCst);
            reader_fetch_paused
                .lock()
                .expect("fetch_paused_tx lock poisoned")
                .clear();
            let drained: Vec<oneshot::Sender<Result<Value>>> = {
                let mut map = reader_pending.lock().expect("pending CDP map poisoned");
                map.drain().map(|(_, tx)| tx).collect()
            };
            for waiter in drained {
                let _ = waiter.send(Err(DoudouError::new(
                    "CDP_DISCONNECTED",
                    "CDP WebSocket connection closed before receiving a response.",
                )));
            }
        });

        Ok(Self {
            ws_url: ws_url.to_owned(),
            next_id: AtomicU64::new(1),
            tx,
            pending,
            events,
            fetch_paused_tx,
            closed,
            browser_brand: Mutex::new(None),
            headless_ua_override: OnceCell::new(),
            reader_task: Mutex::new(Some(reader_task)),
            writer_task: Mutex::new(Some(writer_task)),
        })
    }

    /// Record the discovered [`crate::chrome::BrowserBrand`] for accurate Client Hints brand lists.
    pub(crate) fn set_browser_brand(&self, brand: crate::chrome::BrowserBrand) {
        *self
            .browser_brand
            .lock()
            .expect("browser_brand lock poisoned") = Some(brand);
    }

    async fn resolve_headless_ua_override(&self) -> Result<Option<Value>> {
        self.headless_ua_override
            .get_or_try_init(|| async {
                let ver = self
                    .send_command_with_timeout(
                        "Browser.getVersion",
                        json!({}),
                        None,
                        Duration::from_secs(2),
                    )
                    .await?;
                let Some(raw_ua) = ver.get("userAgent").and_then(Value::as_str) else {
                    return Ok(None);
                };
                let product = ver.get("product").and_then(Value::as_str).unwrap_or("");
                let brand_hint = *self
                    .browser_brand
                    .lock()
                    .expect("browser_brand lock poisoned");
                Ok(build_headless_ua_override(raw_ua, product, brand_hint))
            })
            .await
            .cloned()
    }

    /// Subscribe to lossless `Fetch.requestPaused` events so broadcast lag can never stall Chrome.
    pub fn subscribe_fetch_paused(&self) -> mpsc::UnboundedReceiver<CdpEvent> {
        let (tx, rx) = mpsc::unbounded_channel();
        self.fetch_paused_tx
            .lock()
            .expect("fetch_paused_tx lock poisoned")
            .push(tx);
        rx
    }

    /// Return the WebSocket URL this connection targets.
    pub fn ws_url(&self) -> &str {
        &self.ws_url
    }

    /// Return whether the underlying WebSocket transport has closed.
    pub fn is_closed(&self) -> bool {
        self.closed.load(Ordering::SeqCst)
    }

    /// Probe browser-level CDP responsiveness (`Browser.getVersion` with `session_id = None`).
    ///
    /// Returns `false` if the transport is closed or Chrome fails to answer within `timeout`.
    pub async fn probe_responsive(&self, timeout: Duration) -> bool {
        if self.is_closed() {
            return false;
        }
        self.send_command_with_timeout("Browser.getVersion", json!({}), None, timeout)
            .await
            .is_ok()
    }

    /// Subscribe to the broadcast stream of CDP events.
    pub fn subscribe(&self) -> broadcast::Receiver<CdpEvent> {
        self.events.subscribe()
    }

    /// Send a CDP JSON-RPC command with [`DEFAULT_COMMAND_TIMEOUT`].
    ///
    /// Rejects `Runtime.enable` and `Console.enable` unconditionally to preserve stealth.
    pub async fn send_command(
        &self,
        method: &str,
        params: Value,
        session_id: Option<&str>,
    ) -> Result<Value> {
        self.send_command_with_timeout(method, params, session_id, DEFAULT_COMMAND_TIMEOUT)
            .await
    }

    /// Send a CDP JSON-RPC command with an explicit timeout.
    pub async fn send_command_with_timeout(
        &self,
        method: &str,
        params: Value,
        session_id: Option<&str>,
        timeout: Duration,
    ) -> Result<Value> {
        if FORBIDDEN_CDP_METHODS.contains(&method) {
            return Err(DoudouError::new(
                "CDP_STEALTH_VIOLATION",
                format!("CDP method '{method}' is forbidden under Patchright-style stealth mode."),
            ));
        }
        if self.is_closed() {
            return Err(DoudouError::new(
                "CDP_DISCONNECTED",
                "Cannot send CDP command on a closed WebSocket connection.",
            ));
        }

        let id = self.next_id.fetch_add(1, Ordering::Relaxed);
        let mut envelope = Map::new();
        envelope.insert("id".to_owned(), json!(id));
        envelope.insert("method".to_owned(), json!(method));
        if !params.is_null() {
            envelope.insert("params".to_owned(), params);
        }
        if let Some(sid) = session_id {
            envelope.insert("sessionId".to_owned(), json!(sid));
        }
        let serialized = serde_json::to_string(&Value::Object(envelope)).map_err(|err| {
            DoudouError::new(
                "JSON_SERIALIZE_ERROR",
                format!("Failed to serialize CDP command {method}: {err}"),
            )
        })?;

        let (resp_tx, resp_rx) = oneshot::channel();
        {
            let mut map = self.pending.lock().expect("pending CDP map poisoned");
            map.insert(id, resp_tx);
        }

        if let Err(err) = self.tx.send(serialized).await {
            let mut map = self.pending.lock().expect("pending CDP map poisoned");
            map.remove(&id);
            return Err(DoudouError::new(
                "CDP_DISCONNECTED",
                format!("Failed queueing CDP command {method}: {err}"),
            ));
        }

        match tokio::time::timeout(timeout, resp_rx).await {
            Ok(Ok(result)) => result,
            Ok(Err(_)) => Err(DoudouError::new(
                "CDP_DISCONNECTED",
                format!("CDP connection dropped while waiting for {method}."),
            )),
            Err(_) => {
                let mut map = self.pending.lock().expect("pending CDP map poisoned");
                map.remove(&id);
                Err(DoudouError::new(
                    "CDP_COMMAND_TIMEOUT",
                    format!("Timed out waiting for CDP command {method}."),
                )
                .with_details(json!({
                    "method": method,
                    "timeout_ms": timeout.as_millis(),
                })))
            }
        }
    }

    /// Close the WebSocket transport and abort background I/O tasks.
    pub fn close(&self) {
        self.closed.store(true, Ordering::SeqCst);
        if let Some(handle) = self
            .reader_task
            .lock()
            .expect("reader task lock poisoned")
            .take()
        {
            handle.abort();
        }
        if let Some(handle) = self
            .writer_task
            .lock()
            .expect("writer task lock poisoned")
            .take()
        {
            handle.abort();
        }
    }
}

impl Drop for CdpConnection {
    fn drop(&mut self) {
        self.close();
    }
}

/// Owned browser handle pairing a [`ChromeProcess`] with its [`CdpConnection`].
///
/// Ensures clean process termination on `close()` and best-effort shutdown on `Drop`.
#[derive(Debug)]
pub struct CdpBrowser {
    process: ChromeProcess,
    connection: Arc<CdpConnection>,
    claimed_targets: Mutex<HashSet<String>>,
    tab_open_lock: tokio::sync::Mutex<()>,
}

impl CdpBrowser {
    /// Launch Chrome and immediately connect to its browser-level CDP WebSocket.
    pub async fn launch(options: crate::chrome::ChromeLaunchOptions) -> Result<Self> {
        let mut process = ChromeProcess::launch(options).await?;
        let ws_url = process.endpoint().ws_url.clone();
        let brand = process.binary().brand;
        let connection = match CdpConnection::connect(&ws_url).await {
            Ok(conn) => {
                conn.set_browser_brand(brand);
                Arc::new(conn)
            }
            Err(err) => {
                let _ = process.close().await;
                return Err(err);
            }
        };
        Ok(Self {
            process,
            connection,
            claimed_targets: Mutex::new(HashSet::new()),
            tab_open_lock: tokio::sync::Mutex::new(()),
        })
    }

    /// Access the underlying [`ChromeProcess`].
    pub fn process(&self) -> &ChromeProcess {
        &self.process
    }

    /// Mutably access the underlying [`ChromeProcess`] (for example to poll `is_running`).
    pub fn process_mut(&mut self) -> &mut ChromeProcess {
        &mut self.process
    }

    /// Access the shared [`CdpConnection`].
    pub fn connection(&self) -> &Arc<CdpConnection> {
        &self.connection
    }

    /// Open a dedicated tab target: claims Chrome's initial unclaimed `about:blank` startup
    /// page once, and creates independent `about:blank` targets via `Target.createTarget`
    /// for all subsequent domain tabs.
    pub async fn open_new_tab(&self) -> Result<CdpPage> {
        let _open_guard = self.tab_open_lock.lock().await;
        let targets_res = self
            .connection
            .send_command("Target.getTargets", json!({}), None)
            .await?;
        let unclaimed_blank = {
            let mut claimed = self
                .claimed_targets
                .lock()
                .expect("claimed_targets lock poisoned");
            let candidate = targets_res
                .get("targetInfos")
                .and_then(Value::as_array)
                .and_then(|infos| {
                    infos.iter().find_map(|info| {
                        let is_page = info.get("type").and_then(Value::as_str) == Some("page");
                        let url = info.get("url").and_then(Value::as_str).unwrap_or("");
                        let is_blank = url.is_empty() || url == "about:blank";
                        let tid = info.get("targetId").and_then(Value::as_str)?;
                        (is_page && is_blank && !claimed.contains(tid)).then(|| tid.to_owned())
                    })
                });
            if let Some(ref tid) = candidate {
                claimed.insert(tid.clone());
            }
            candidate
        };

        let target_id = if let Some(tid) = unclaimed_blank {
            tid
        } else {
            let created = self
                .connection
                .send_command("Target.createTarget", json!({ "url": "about:blank" }), None)
                .await?;
            let tid = created
                .get("targetId")
                .and_then(Value::as_str)
                .map(str::to_owned)
                .ok_or_else(|| {
                    DoudouError::new(
                        "CDP_TARGET_ERROR",
                        "Target.createTarget response missing targetId.",
                    )
                })?;
            self.claimed_targets
                .lock()
                .expect("claimed_targets lock poisoned")
                .insert(tid.clone());
            tid
        };

        match CdpPage::attach(Arc::clone(&self.connection), target_id.clone()).await {
            Ok(page) => Ok(page),
            Err(err) => {
                self.release_target(&target_id);
                Err(err)
            }
        }
    }

    /// Release a previously claimed `target_id` after closing or discarding a dead tab.
    pub fn release_target(&self, target_id: &str) {
        self.claimed_targets
            .lock()
            .expect("claimed_targets lock poisoned")
            .remove(target_id);
    }

    /// Open or attach a fresh tab target (delegates to [`Self::open_new_tab`]).
    pub async fn open_page(&self) -> Result<CdpPage> {
        self.open_new_tab().await
    }

    /// Close the CDP connection and cleanly terminate the Chrome process.
    pub async fn close(&mut self) -> Result<()> {
        let browser_closed = self
            .connection
            .send_command_with_timeout("Browser.close", json!({}), None, Duration::from_secs(3))
            .await
            .is_ok();
        self.connection.close();
        if browser_closed {
            self.process.close_gracefully(Duration::from_secs(5)).await
        } else {
            self.process.close().await
        }
    }
}

impl Drop for CdpBrowser {
    fn drop(&mut self) {
        self.connection.close();
    }
}

#[derive(Debug, Clone)]
enum CapturePatternState {
    Unconfigured,
    All,
    Filtered(Vec<String>),
}

/// Stealth CDP page session targeting a single browser tab without `Runtime.enable`.
#[derive(Debug)]
pub struct CdpPage {
    conn: Arc<CdpConnection>,
    target_id: String,
    session_id: String,
    target_closed: Arc<AtomicBool>,
    main_frame_id: RwLock<String>,
    isolated_context_id: RwLock<Option<i64>>,
    dom_enabled: OnceCell<()>,
    capture_buffer: NetworkCaptureBuffer,
    capture_patterns: Arc<Mutex<CapturePatternState>>,
    capture_started: AtomicBool,
    blocked_media: Arc<AtomicUsize>,
    background_tasks: Mutex<Vec<JoinHandle<()>>>,
}

/// Map a Windows NT build number to Chromium's official `Sec-CH-UA-Platform-Version` value
/// (`content/common/user_agent.cc` / `base/win/windows_version.cc`), avoiding hardcoded `"15.0.0"`
/// mismatches on Windows 10 or newer Windows 11 builds.
pub(crate) fn windows_build_to_platform_version(build: u32) -> &'static str {
    match build {
        26100.. => "19.0.0",
        22621..=26099 => "15.0.0",
        22000..=22620 => "14.0.0",
        19043..=21999 => "10.0.0",
        19042 => "8.0.0",
        19041 => "7.0.0",
        18363 => "6.0.0",
        18362 => "5.0.0",
        17763 => "4.0.0",
        _ => "",
    }
}

pub(crate) fn normalize_macos_platform_version(raw: &str) -> String {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return String::new();
    }
    let parts: Vec<&str> = trimmed.split('.').filter(|s| !s.is_empty()).collect();
    match parts.as_slice() {
        [major] => format!("{major}.0.0"),
        [major, minor] => format!("{major}.{minor}.0"),
        [major, minor, patch, ..] => format!("{major}.{minor}.{patch}"),
        [] => String::new(),
    }
}

pub(crate) fn normalize_linux_platform_version(raw: &str) -> String {
    let prefix = raw
        .trim()
        .split(|c: char| !c.is_ascii_digit() && c != '.')
        .next()
        .unwrap_or("")
        .trim_matches('.');
    let parts: Vec<&str> = prefix
        .split('.')
        .filter(|s| !s.is_empty())
        .take(3)
        .collect();
    match parts.as_slice() {
        [major] => format!("{major}.0.0"),
        [major, minor] => format!("{major}.{minor}.0"),
        [major, minor, patch, ..] => format!("{major}.{minor}.{patch}"),
        [] => String::new(),
    }
}

fn detect_os_platform_and_version() -> (&'static str, String) {
    static CACHED: std::sync::OnceLock<(&'static str, String)> = std::sync::OnceLock::new();
    CACHED
        .get_or_init(|| {
            if cfg!(windows) {
                let mut cmd = std::process::Command::new("reg");
                cmd.args([
                    "query",
                    r"HKLM\SOFTWARE\Microsoft\Windows NT\CurrentVersion",
                    "/v",
                    "CurrentBuildNumber",
                ]);
                #[cfg(windows)]
                {
                    use std::os::windows::process::CommandExt as _;
                    const CREATE_NO_WINDOW: u32 = 0x0800_0000;
                    cmd.creation_flags(CREATE_NO_WINDOW);
                }
                let version = cmd
                    .output()
                    .ok()
                    .filter(|o| o.status.success())
                    .and_then(|o| String::from_utf8(o.stdout).ok())
                    .and_then(|text| {
                        text.lines()
                            .find(|l| l.contains("CurrentBuildNumber"))
                            .and_then(|l| l.split_whitespace().last())
                            .and_then(|s| s.parse::<u32>().ok())
                    })
                    .map_or("", windows_build_to_platform_version)
                    .to_owned();
                ("Windows", version)
            } else if cfg!(target_os = "macos") {
                let version = std::process::Command::new("sw_vers")
                    .arg("-productVersion")
                    .output()
                    .ok()
                    .filter(|o| o.status.success())
                    .and_then(|o| String::from_utf8(o.stdout).ok())
                    .map(|s| normalize_macos_platform_version(&s))
                    .unwrap_or_default();
                ("macOS", version)
            } else {
                let version = std::fs::read_to_string("/proc/sys/kernel/osrelease")
                    .ok()
                    .map(|s| normalize_linux_platform_version(&s))
                    .unwrap_or_default();
                ("Linux", version)
            }
        })
        .clone()
}

/// Exact implementation of Chromium's `GenerateBrandVersionList` & `GetGreasedUserAgentBrandVersion`
/// (`components/embedder_support/user_agent_utils.cc`, M105+ updated GREASE algorithm) so headless
/// tabs starting on `about:blank` (`isSecureContext === false`, where `navigator.userAgentData`
/// is hidden by `WebIDL`) emit 1:1 authentic `Sec-CH-UA` and `Sec-CH-UA-Full-Version-List` metadata.
pub(crate) fn chromium_greased_brands(
    major_seed: usize,
    major_str: &str,
    full_version: &str,
    product_brand: Option<(&str, &str, &str)>,
) -> (Vec<Value>, Vec<Value>) {
    const GREASY_CHARS: [&str; 11] = [" ", "(", ":", "-", ".", "/", ")", ";", "=", "?", "_"];
    const GREASED_VERSIONS: [&str; 3] = ["8", "99", "24"];
    const ORDERS_3: [[usize; 3]; 6] = [
        [0, 1, 2],
        [0, 2, 1],
        [1, 0, 2],
        [1, 2, 0],
        [2, 0, 1],
        [2, 1, 0],
    ];
    const ORDERS_2: [[usize; 2]; 2] = [[0, 1], [1, 0]];

    let grease_brand = format!(
        "Not{}A{}Brand",
        GREASY_CHARS[major_seed % GREASY_CHARS.len()],
        GREASY_CHARS[(major_seed + 1) % GREASY_CHARS.len()],
    );
    let grease_major = GREASED_VERSIONS[major_seed % GREASED_VERSIONS.len()];
    let grease_full = format!("{grease_major}.0.0.0");

    if let Some((brand_name, brand_major, brand_full)) = product_brand {
        let unshuffled_short = [
            json!({ "brand": grease_brand, "version": grease_major }),
            json!({ "brand": "Chromium", "version": major_str }),
            json!({ "brand": brand_name, "version": brand_major }),
        ];
        let unshuffled_full = [
            json!({ "brand": grease_brand, "version": grease_full }),
            json!({ "brand": "Chromium", "version": full_version }),
            json!({ "brand": brand_name, "version": brand_full }),
        ];
        let order = ORDERS_3[major_seed % ORDERS_3.len()];
        let mut short_out = vec![Value::Null; 3];
        let mut full_out = vec![Value::Null; 3];
        for (src_idx, &dst_idx) in order.iter().enumerate() {
            short_out[dst_idx] = unshuffled_short[src_idx].clone();
            full_out[dst_idx] = unshuffled_full[src_idx].clone();
        }
        (short_out, full_out)
    } else {
        let unshuffled_short = [
            json!({ "brand": grease_brand, "version": grease_major }),
            json!({ "brand": "Chromium", "version": major_str }),
        ];
        let unshuffled_full = [
            json!({ "brand": grease_brand, "version": grease_full }),
            json!({ "brand": "Chromium", "version": full_version }),
        ];
        let order = ORDERS_2[major_seed % ORDERS_2.len()];
        let mut short_out = vec![Value::Null; 2];
        let mut full_out = vec![Value::Null; 2];
        for (src_idx, &dst_idx) in order.iter().enumerate() {
            short_out[dst_idx] = unshuffled_short[src_idx].clone();
            full_out[dst_idx] = unshuffled_full[src_idx].clone();
        }
        (short_out, full_out)
    }
}

fn extract_ua_token_version<'a>(ua: &'a str, prefix: &str) -> Option<&'a str> {
    let rest = ua.split(prefix).nth(1)?;
    let ver = rest.split_whitespace().next().unwrap_or("").trim();
    (!ver.is_empty()).then_some(ver)
}

pub(crate) fn build_headless_ua_override(
    raw_ua: &str,
    product: &str,
    brand_hint: Option<crate::chrome::BrowserBrand>,
) -> Option<Value> {
    if !raw_ua.contains("HeadlessChrome/") && !raw_ua.contains("HeadlessEdg/") {
        return None;
    }
    let clean_ua = raw_ua
        .replace("HeadlessChrome/", "Chrome/")
        .replace("HeadlessEdg/", "Edg/");

    let product_is_edge = product.starts_with("Edg/") || product.starts_with("HeadlessEdg/");
    let chromium_full_ver = if product_is_edge {
        None
    } else {
        product.split('/').nth(1).filter(|s| !s.is_empty())
    }
    .or_else(|| extract_ua_token_version(&clean_ua, "Chrome/"))
    .or_else(|| product.split('/').nth(1).filter(|s| !s.is_empty()))
    .unwrap_or("131.0.0.0");
    let major_str = chromium_full_ver.split('.').next().unwrap_or("131");
    let major_seed = major_str.parse::<usize>().unwrap_or(131);

    let is_edge = brand_hint == Some(crate::chrome::BrowserBrand::Edge)
        || product_is_edge
        || clean_ua.contains("Edg/");
    let product_brand = if is_edge {
        let edge_full = if product_is_edge {
            product.split('/').nth(1).filter(|s| !s.is_empty())
        } else {
            None
        }
        .or_else(|| extract_ua_token_version(&clean_ua, "Edg/"))
        .unwrap_or(chromium_full_ver);
        let edge_major = edge_full.split('.').next().unwrap_or(major_str);
        Some(("Microsoft Edge", edge_major, edge_full))
    } else if brand_hint == Some(crate::chrome::BrowserBrand::Chromium) {
        None
    } else {
        Some(("Google Chrome", major_str, chromium_full_ver))
    };

    let primary_full_ver = product_brand.map_or(chromium_full_ver, |(_, _, full)| full);
    let (brands, full_version_list) =
        chromium_greased_brands(major_seed, major_str, chromium_full_ver, product_brand);
    let (platform, platform_version) = detect_os_platform_and_version();
    let architecture = if cfg!(target_arch = "aarch64") {
        "arm"
    } else {
        "x86"
    };
    let wow64 = cfg!(all(windows, target_pointer_width = "32"))
        && std::env::var_os("PROCESSOR_ARCHITEW6432").is_some();
    let bitness = if cfg!(target_pointer_width = "64") || wow64 {
        "64"
    } else {
        "32"
    };

    // Intentionally omit `acceptLanguage`: Chrome launches with `--lang=zh-CN` and natively
    // generates `Accept-Language: zh-CN,zh;q=0.9`; passing `"zh-CN,zh;q=0.9"` into
    // `Emulation.setUserAgentOverride` causes Chromium to append a duplicate `;q=0.9;q=0.9`.
    Some(json!({
        "userAgent": clean_ua,
        "userAgentMetadata": {
            "brands": brands,
            "fullVersionList": full_version_list,
            "fullVersion": primary_full_ver,
            "platform": platform,
            "platformVersion": platform_version,
            "architecture": architecture,
            "bitness": bitness,
            "formFactors": ["Desktop"],
            "model": "",
            "mobile": false,
            "wow64": wow64
        }
    }))
}

fn is_closed_target_cdp_error(message: &str) -> bool {
    let lower = message.to_ascii_lowercase();
    lower.contains("session with given id not found")
        || lower.contains("no target with given id")
        || lower.contains("target closed")
        || lower.contains("inspected target navigated or closed")
}

impl CdpPage {
    /// Attach to an existing `"page"` target or create a new `about:blank` target.
    pub async fn attach_or_create(conn: Arc<CdpConnection>) -> Result<Self> {
        let targets_res = conn
            .send_command("Target.getTargets", json!({}), None)
            .await?;
        let existing_target = targets_res
            .get("targetInfos")
            .and_then(Value::as_array)
            .and_then(|infos| {
                infos.iter().find_map(|info| {
                    if info.get("type").and_then(Value::as_str) == Some("page") {
                        info.get("targetId")
                            .and_then(Value::as_str)
                            .map(str::to_owned)
                    } else {
                        None
                    }
                })
            });

        let target_id = if let Some(tid) = existing_target {
            tid
        } else {
            let created = conn
                .send_command("Target.createTarget", json!({ "url": "about:blank" }), None)
                .await?;
            created
                .get("targetId")
                .and_then(Value::as_str)
                .map(str::to_owned)
                .ok_or_else(|| {
                    DoudouError::new(
                        "CDP_TARGET_ERROR",
                        "Target.createTarget response missing targetId.",
                    )
                })?
        };

        Self::attach(conn, target_id).await
    }

    /// Attach to a specific `target_id` with flattened CDP sessions.
    pub async fn attach(conn: Arc<CdpConnection>, target_id: String) -> Result<Self> {
        let attached = conn
            .send_command(
                "Target.attachToTarget",
                json!({ "targetId": target_id, "flatten": true }),
                None,
            )
            .await?;
        let session_id = attached
            .get("sessionId")
            .and_then(Value::as_str)
            .map(str::to_owned)
            .ok_or_else(|| {
                DoudouError::new(
                    "CDP_TARGET_ERROR",
                    "Target.attachToTarget response missing sessionId.",
                )
            })?;

        // Enable Page events only; NEVER call Runtime.enable or Console.enable.
        // Do NOT inject `Object.defineProperty(navigator, 'webdriver', ...)` via
        // `Page.addScriptToEvaluateOnNewDocument`: Chrome already launches with
        // `--disable-blink-features=AutomationControlled` and without `--enable-automation`,
        // so native `navigator.webdriver === false` on `Navigator.prototype` with zero
        // synthetic own-property descriptor artifacts.
        conn.send_command("Page.enable", json!({}), Some(&session_id))
            .await?;

        let frame_tree = conn
            .send_command("Page.getFrameTree", json!({}), Some(&session_id))
            .await?;
        let main_frame_id = frame_tree
            .pointer("/frameTree/frame/id")
            .and_then(Value::as_str)
            .unwrap_or(&target_id)
            .to_owned();

        let capture_buffer = NetworkCaptureBuffer::new();
        let target_closed = Arc::new(AtomicBool::new(false));
        let mut lifecycle_events = conn.subscribe();
        let watched_target_id = target_id.clone();
        let watched_session_id = session_id.clone();
        let watched_closed = Arc::clone(&target_closed);
        let watched_buffer = capture_buffer.clone();
        let lifecycle_task = tokio::spawn(async move {
            loop {
                let event = match lifecycle_events.recv().await {
                    Ok(ev) => ev,
                    Err(broadcast::error::RecvError::Lagged(_)) => continue,
                    Err(broadcast::error::RecvError::Closed) => {
                        watched_closed.store(true, Ordering::SeqCst);
                        watched_buffer.wake_waiters();
                        break;
                    }
                };
                let target_destroyed = event.method == "Target.targetDestroyed"
                    && event.params.get("targetId").and_then(Value::as_str)
                        == Some(watched_target_id.as_str());
                let target_detached = event.method == "Target.detachedFromTarget"
                    && (event.params.get("sessionId").and_then(Value::as_str)
                        == Some(watched_session_id.as_str())
                        || event.params.get("targetId").and_then(Value::as_str)
                            == Some(watched_target_id.as_str()));
                let inspector_detached = event.method == "Inspector.detached"
                    && event.session_id.as_deref() == Some(watched_session_id.as_str());
                let inspector_crashed = event.method == "Inspector.targetCrashed"
                    && event.session_id.as_deref() == Some(watched_session_id.as_str());
                let target_crashed = event.method == "Target.targetCrashed"
                    && event.params.get("targetId").and_then(Value::as_str)
                        == Some(watched_target_id.as_str());
                if target_destroyed
                    || target_detached
                    || inspector_detached
                    || inspector_crashed
                    || target_crashed
                {
                    watched_closed.store(true, Ordering::SeqCst);
                    watched_buffer.wake_waiters();
                    break;
                }
            }
        });

        let page = Self {
            conn,
            target_id,
            session_id,
            target_closed,
            main_frame_id: RwLock::new(main_frame_id),
            isolated_context_id: RwLock::new(None),
            dom_enabled: OnceCell::new(),
            capture_buffer,
            capture_patterns: Arc::new(Mutex::new(CapturePatternState::Unconfigured)),
            capture_started: AtomicBool::new(false),
            blocked_media: Arc::new(AtomicUsize::new(0)),
            background_tasks: Mutex::new(vec![lifecycle_task]),
        };

        // Apply headless User-Agent + Sec-CH-UA sanitization ONLY when Chrome's own UA
        // contains `HeadlessChrome/` or `HeadlessEdg/`. Fail closed if a headless browser
        // cannot apply the override so raw `HeadlessChrome/` never leaks onto the wire.
        if let Some(ua_override) = page.conn.resolve_headless_ua_override().await? {
            let apply = page
                .conn
                .send_command_with_timeout(
                    "Emulation.setUserAgentOverride",
                    ua_override.clone(),
                    Some(&page.session_id),
                    Duration::from_secs(2),
                )
                .await;
            if let Err(err) = apply {
                // Compatibility fallback for older Chromium (< M123) without `formFactors`.
                let mut compat = ua_override;
                if let Some(meta) = compat
                    .get_mut("userAgentMetadata")
                    .and_then(Value::as_object_mut)
                {
                    meta.remove("formFactors");
                }
                if let Err(retry_err) = page
                    .conn
                    .send_command_with_timeout(
                        "Emulation.setUserAgentOverride",
                        compat,
                        Some(&page.session_id),
                        Duration::from_secs(2),
                    )
                    .await
                {
                    page.abort_background_tasks();
                    return Err(DoudouError::new(
                        "CDP_STEALTH_VIOLATION",
                        format!(
                            "Failed applying headless User-Agent override ({}); retry failed: {}",
                            err.message, retry_err.message
                        ),
                    ));
                }
            }
        }

        Ok(page)
    }

    /// Return the CDP target id.
    pub fn target_id(&self) -> &str {
        &self.target_id
    }

    async fn ensure_dom_enabled(&self) -> Result<()> {
        self.dom_enabled
            .get_or_try_init(|| async { self.send("DOM.enable", json!({})).await.map(|_| ()) })
            .await
            .copied()
    }

    /// Return the flattened CDP session id.
    pub fn session_id(&self) -> &str {
        &self.session_id
    }

    /// Send a raw CDP command scoped to this page's flattened `sessionId`.
    pub async fn send(&self, method: &str, params: Value) -> Result<Value> {
        self.send_with_timeout(method, params, DEFAULT_COMMAND_TIMEOUT)
            .await
    }

    /// Send a raw CDP command scoped to this page's flattened `sessionId` with an explicit timeout.
    ///
    /// Marks the page target closed on disconnect, closed-target errors, or command timeout so
    /// hung renderer tabs never stay pinned indefinitely in `ChromeSession`.
    pub async fn send_with_timeout(
        &self,
        method: &str,
        params: Value,
        timeout: Duration,
    ) -> Result<Value> {
        match self
            .conn
            .send_command_with_timeout(method, params, Some(&self.session_id), timeout)
            .await
        {
            Ok(val) => Ok(val),
            Err(err) => {
                if err.code == "CDP_DISCONNECTED"
                    || err.code == "CDP_COMMAND_TIMEOUT"
                    || (err.code == "CDP_COMMAND_ERROR" && is_closed_target_cdp_error(&err.message))
                {
                    self.target_closed.store(true, Ordering::SeqCst);
                    self.capture_buffer.wake_waiters();
                }
                Err(err)
            }
        }
    }

    async fn eval_json_with_timeout(
        &self,
        expression: &str,
        world: EvalWorld,
        timeout: Duration,
    ) -> Result<Value> {
        let mut params = Map::new();
        params.insert("expression".to_owned(), json!(expression));
        params.insert("awaitPromise".to_owned(), json!(true));
        params.insert("returnByValue".to_owned(), json!(true));

        let result = match world {
            EvalWorld::Main => {
                self.send_with_timeout("Runtime.evaluate", Value::Object(params), timeout)
                    .await?
            }
            EvalWorld::Isolated => {
                let ctx = self.ensure_isolated_world().await?;
                params.insert("contextId".to_owned(), json!(ctx));
                match self
                    .send_with_timeout("Runtime.evaluate", Value::Object(params.clone()), timeout)
                    .await
                {
                    Ok(res) => res,
                    Err(err) => {
                        // Isolated world contexts reset across navigations; recreate once and retry.
                        self.invalidate_isolated_world().await;
                        if err.code == "CDP_COMMAND_ERROR" {
                            let fresh_ctx = self.ensure_isolated_world().await?;
                            params.insert("contextId".to_owned(), json!(fresh_ctx));
                            self.send_with_timeout(
                                "Runtime.evaluate",
                                Value::Object(params),
                                timeout,
                            )
                            .await?
                        } else {
                            return Err(err);
                        }
                    }
                }
            }
        };

        if let Some(exception) = result.get("exceptionDetails") {
            let text = exception
                .pointer("/exception/description")
                .or_else(|| exception.get("text"))
                .and_then(Value::as_str)
                .unwrap_or("JavaScript evaluation threw an exception");
            return Err(
                DoudouError::new("CDP_EVAL_ERROR", format!("JavaScript error: {text}"))
                    .with_details(exception.clone()),
            );
        }

        Ok(result
            .pointer("/result/value")
            .cloned()
            .unwrap_or(Value::Null))
    }

    async fn ensure_isolated_world(&self) -> Result<i64> {
        if let Some(existing) = *self.isolated_context_id.read().await {
            return Ok(existing);
        }
        let frame_id = self.main_frame_id.read().await.clone();
        let response = self
            .send(
                "Page.createIsolatedWorld",
                json!({
                    "frameId": frame_id,
                    "worldName": ISOLATED_WORLD_NAME,
                    "grantUniveralAccess": true,
                }),
            )
            .await?;
        let context_id = response
            .get("executionContextId")
            .and_then(Value::as_i64)
            .ok_or_else(|| {
                DoudouError::new(
                    "CDP_EVAL_ERROR",
                    "Page.createIsolatedWorld response missing executionContextId.",
                )
            })?;
        *self.isolated_context_id.write().await = Some(context_id);
        Ok(context_id)
    }

    async fn invalidate_isolated_world(&self) {
        *self.isolated_context_id.write().await = None;
    }

    fn push_background_task(&self, handle: JoinHandle<()>) {
        self.background_tasks
            .lock()
            .expect("background tasks lock poisoned")
            .push(handle);
    }

    async fn capture_screenshot_inner(&self, clip: Option<ScreenshotClip>) -> Result<Vec<u8>> {
        let mut params = json!({ "format": "png" });
        if let Some(region) = clip {
            params["clip"] = json!({
                "x": region.x,
                "y": region.y,
                "width": region.width,
                "height": region.height,
                "scale": region.scale,
            });
        }
        let res = self.send("Page.captureScreenshot", params).await?;
        let encoded = res.get("data").and_then(Value::as_str).ok_or_else(|| {
            DoudouError::new(
                "CDP_SCREENSHOT_ERROR",
                "Page.captureScreenshot missing data.",
            )
        })?;
        BASE64.decode(encoded).map_err(|err| {
            DoudouError::new(
                "CDP_SCREENSHOT_ERROR",
                format!("Failed decoding screenshot PNG base64: {err}"),
            )
        })
    }

    fn abort_background_tasks(&self) {
        let tasks = {
            let mut guard = self
                .background_tasks
                .lock()
                .expect("background tasks lock poisoned");
            std::mem::take(&mut *guard)
        };
        for task in tasks {
            task.abort();
        }
    }
}

impl Drop for CdpPage {
    fn drop(&mut self) {
        self.abort_background_tasks();
    }
}

#[async_trait]
impl CdpPageOps for CdpPage {
    async fn ax_tree(&self) -> Result<Vec<AxNode>> {
        let result = self.send("Accessibility.getFullAXTree", json!({})).await?;
        Ok(parse_ax_tree_nodes(&result))
    }

    async fn content_quad_center(&self, backend_dom_node_id: i64) -> Result<Option<(f64, f64)>> {
        self.ensure_dom_enabled().await?;
        let node = json!({ "backendNodeId": backend_dom_node_id });
        let _ = self.send("DOM.scrollIntoViewIfNeeded", node.clone()).await;
        let result = self.send("DOM.getContentQuads", node).await?;
        Ok(result["quads"]
            .as_array()
            .into_iter()
            .flatten()
            .find_map(|quad| {
                let coordinates = <[f64; 8]>::deserialize(quad).ok()?;
                quad_center(&coordinates)
            }))
    }

    async fn set_file_input_files_by_backend_node(
        &self,
        backend_dom_node_id: i64,
        files: &[PathBuf],
    ) -> Result<()> {
        self.ensure_dom_enabled().await?;
        let paths: Vec<_> = files.iter().map(|p| p.to_string_lossy()).collect();
        self.send(
            "DOM.setFileInputFiles",
            json!({ "backendNodeId": backend_dom_node_id, "files": paths }),
        )
        .await?;
        Ok(())
    }

    async fn goto(&self, url: &str, wait: LoadWait, timeout: Duration) -> Result<String> {
        let mut events = self.conn.subscribe();
        self.invalidate_isolated_world().await;

        let nav = self
            .send_with_timeout("Page.navigate", json!({ "url": url }), timeout)
            .await?;
        if let Some(error_text) = nav.get("errorText").and_then(Value::as_str)
            && !error_text.is_empty()
        {
            return Err(DoudouError::new(
                "CDP_NAVIGATION_ERROR",
                format!("Navigation to {url} failed: {error_text}"),
            )
            .with_details(json!({ "url": url, "error_text": error_text })));
        }
        if let Some(frame_id) = nav.get("frameId").and_then(Value::as_str) {
            *self.main_frame_id.write().await = frame_id.to_owned();
        }

        let target_event = match wait {
            LoadWait::DomContentLoaded => "Page.domContentEventFired",
            LoadWait::Load => "Page.loadEventFired",
        };
        let deadline = Instant::now() + timeout;
        let mut saw_event = false;
        while Instant::now() < deadline {
            let remaining = deadline.saturating_duration_since(Instant::now());
            match tokio::time::timeout(remaining.min(Duration::from_millis(250)), events.recv())
                .await
            {
                Ok(Ok(ev))
                    if ev.session_id.as_deref() == Some(self.session_id.as_str())
                        && ev.method == target_event =>
                {
                    saw_event = true;
                    break;
                }
                Ok(Ok(_) | Err(broadcast::error::RecvError::Lagged(_))) => {}
                Ok(Err(broadcast::error::RecvError::Closed)) => break,
                Err(_) => {
                    let probe_timeout = deadline
                        .saturating_duration_since(Instant::now())
                        .min(Duration::from_secs(3));
                    if !probe_timeout.is_zero()
                        && self.is_ready_state_satisfied(wait, probe_timeout).await
                    {
                        saw_event = true;
                        break;
                    }
                }
            }
        }
        if !saw_event
            && !self
                .is_ready_state_satisfied(wait, Duration::from_secs(3))
                .await
        {
            return Err(DoudouError::new(
                "CDP_NAVIGATION_TIMEOUT",
                format!("Timed out waiting for {target_event} while navigating to {url}."),
            ));
        }

        self.invalidate_isolated_world().await;
        self.current_url().await
    }

    async fn wait_for_load(&self, wait: LoadWait, timeout: Duration) -> Result<()> {
        let deadline = Instant::now() + timeout;
        while Instant::now() < deadline {
            let probe_timeout = deadline
                .saturating_duration_since(Instant::now())
                .min(Duration::from_secs(3));
            if !probe_timeout.is_zero() && self.is_ready_state_satisfied(wait, probe_timeout).await
            {
                return Ok(());
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
        Err(DoudouError::new(
            "CDP_NAVIGATION_TIMEOUT",
            "Timed out waiting for page readyState.",
        ))
    }

    async fn current_url(&self) -> Result<String> {
        let val = self
            .eval_json_with_timeout(
                "window.location.href",
                EvalWorld::Isolated,
                Duration::from_secs(10),
            )
            .await?;
        val.as_str().map(str::to_owned).ok_or_else(|| {
            DoudouError::new("CDP_EVAL_ERROR", "window.location.href was not a string.")
        })
    }

    async fn title(&self) -> Result<String> {
        let val = self
            .eval_json_with_timeout(
                "document.title",
                EvalWorld::Isolated,
                Duration::from_secs(10),
            )
            .await?;
        Ok(val.as_str().unwrap_or_default().to_owned())
    }

    async fn eval_json(&self, expression: &str, world: EvalWorld) -> Result<Value> {
        self.eval_json_with_timeout(expression, world, DEFAULT_COMMAND_TIMEOUT)
            .await
    }

    async fn fetch_in_page(&self, request: &FetchRequest) -> Result<FetchResponse> {
        let text_body = is_text_content_type(&request.headers);
        let payload = serde_json::to_string(&json!({
            "url": request.url,
            "method": request.method,
            "headers": request.headers,
            "bodyBase64": request.body_base64,
            "textBody": text_body,
            "timeoutMs": request.timeout_ms,
            "wantText": matches!(request.response_kind, FetchResponseKind::Text | FetchResponseKind::Both),
            "wantBase64": matches!(request.response_kind, FetchResponseKind::Binary | FetchResponseKind::Both),
            "noRedirect": request.no_redirect,
        }))
        .map_err(|err| {
            DoudouError::new(
                "JSON_SERIALIZE_ERROR",
                format!("Failed serializing fetch request: {err}"),
            )
        })?;

        let script = format!(
            r"(async () => {{
  const req = {payload};
  const controller = new AbortController();
  const timer = setTimeout(() => controller.abort(), req.timeoutMs);
  try {{
    const init = {{
      method: req.method,
      credentials: 'include',
      headers: req.headers || {{}},
      signal: controller.signal,
    }};
    if (req.bodyBase64 !== null && req.bodyBase64 !== undefined) {{
      const raw = atob(req.bodyBase64);
      const bytes = new Uint8Array(raw.length);
      for (let i = 0; i < raw.length; i += 1) bytes[i] = raw.charCodeAt(i);
      init.body = req.textBody ? new TextDecoder('utf-8').decode(bytes) : bytes;
    }}
    const resp = await fetch(req.url, init);
    // Do not set `init.redirect = 'manual'`: Chromium returns an `opaqueredirect` Response with
    // `status === 0`, which crashes Douyin's in-page `sec_sdk_build` fetch interceptor
    // (`RangeError: The status provided (0) is outside the range [200, 599]`) on benign
    // same-origin trailing-slash 307 canonicalizations (e.g. `/web/api/mix/create/` -> `/create`).
    // Instead, permit same-origin trailing-slash canonicalization and reject any cross-origin
    // or cross-path redirect when `req.noRedirect` is enabled.
    if (req.noRedirect && resp.redirected) {{
      const normPath = (p) => (p.length > 1 && p.endsWith('/') ? p.slice(0, -1) : p);
      const origUrl = new URL(req.url, location.href);
      const finalUrl = new URL(resp.url || req.url, location.href);
      if (finalUrl.origin !== origUrl.origin || normPath(finalUrl.pathname) !== normPath(origUrl.pathname)) {{
        return {{
          status: 302,
          ok: false,
          headers: {{ location: finalUrl.href }},
          body_text: req.wantText ? '' : null,
          body_base64: req.wantBase64 ? '' : null,
        }};
      }}
    }}
    const headers = {{}};
    resp.headers.forEach((value, key) => {{ headers[key.toLowerCase()] = value; }});
    const buf = new Uint8Array(await resp.arrayBuffer());
    let body_text = null;
    let body_base64 = null;
    if (req.wantText) {{
      body_text = new TextDecoder('utf-8').decode(buf);
    }}
    if (req.wantBase64) {{
      let binary = '';
      const chunk = 0x8000;
      for (let i = 0; i < buf.length; i += chunk) {{
        binary += String.fromCharCode(...buf.subarray(i, i + chunk));
      }}
      body_base64 = btoa(binary);
    }}
    return {{
      status: resp.status,
      ok: resp.ok,
      headers,
      body_text,
      body_base64,
    }};
  }} finally {{
    clearTimeout(timer);
  }}
}})()"
        );

        let cdp_timeout = Duration::from_millis(
            request
                .timeout_ms
                .saturating_add(5_000)
                .max(DEFAULT_COMMAND_TIMEOUT.as_millis() as u64),
        );
        let value = self
            .eval_json_with_timeout(&script, EvalWorld::Main, cdp_timeout)
            .await?;
        serde_json::from_value(value).map_err(|err| {
            DoudouError::new(
                "CDP_EVAL_ERROR",
                format!("Invalid in-page fetch response structure: {err}"),
            )
        })
    }

    async fn cookies(&self, urls: &[&str]) -> Result<Vec<Cookie>> {
        let params = if urls.is_empty() {
            json!({})
        } else {
            json!({ "urls": urls })
        };
        let res = self.send("Network.getCookies", params).await?;
        let raw_list = res
            .get("cookies")
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default();
        let mut cookies = Vec::with_capacity(raw_list.len());
        for item in raw_list {
            cookies.push(Cookie {
                name: item
                    .get("name")
                    .and_then(Value::as_str)
                    .unwrap_or_default()
                    .to_owned(),
                value: item
                    .get("value")
                    .and_then(Value::as_str)
                    .unwrap_or_default()
                    .to_owned(),
                domain: item
                    .get("domain")
                    .and_then(Value::as_str)
                    .unwrap_or_default()
                    .to_owned(),
                path: item
                    .get("path")
                    .and_then(Value::as_str)
                    .unwrap_or("/")
                    .to_owned(),
                expires: item.get("expires").and_then(Value::as_f64).unwrap_or(-1.0),
                http_only: item
                    .get("httpOnly")
                    .and_then(Value::as_bool)
                    .unwrap_or(false),
                secure: item.get("secure").and_then(Value::as_bool).unwrap_or(false),
                same_site: item
                    .get("sameSite")
                    .and_then(Value::as_str)
                    .map(str::to_owned),
            });
        }
        Ok(cookies)
    }

    async fn set_cookies(&self, cookies: &[Cookie]) -> Result<()> {
        if cookies.is_empty() {
            return Ok(());
        }
        let encoded: Vec<Value> = cookies
            .iter()
            .map(|c| {
                let mut obj = Map::new();
                obj.insert("name".to_owned(), json!(c.name));
                obj.insert("value".to_owned(), json!(c.value));
                obj.insert("domain".to_owned(), json!(c.domain));
                obj.insert(
                    "path".to_owned(),
                    json!(if c.path.is_empty() {
                        "/"
                    } else {
                        c.path.as_str()
                    }),
                );
                obj.insert("httpOnly".to_owned(), json!(c.http_only));
                obj.insert("secure".to_owned(), json!(c.secure));
                if c.expires.is_finite() && c.expires > 0.0 {
                    obj.insert("expires".to_owned(), json!(c.expires));
                }
                if let Some(same_site) = c.same_site.as_deref()
                    && matches!(same_site, "Strict" | "Lax" | "None")
                {
                    obj.insert("sameSite".to_owned(), json!(same_site));
                }
                Value::Object(obj)
            })
            .collect();
        self.send("Network.setCookies", json!({ "cookies": encoded }))
            .await?;
        Ok(())
    }

    async fn delete_cookie(&self, name: &str, domain: &str, path: &str) -> Result<()> {
        self.send(
            "Network.deleteCookies",
            json!({
                "name": name,
                "domain": domain,
                "path": if path.is_empty() { "/" } else { path },
            }),
        )
        .await?;
        Ok(())
    }

    async fn click_xy(&self, x: f64, y: f64, button: MouseButton, click_count: u32) -> Result<()> {
        self.mouse_move(x, y).await?;
        let btn = button.as_cdp();
        let mask = button.buttons_mask();
        self.send(
            "Input.dispatchMouseEvent",
            json!({
                "type": "mousePressed",
                "x": x,
                "y": y,
                "button": btn,
                "buttons": mask,
                "clickCount": click_count,
            }),
        )
        .await?;
        self.send(
            "Input.dispatchMouseEvent",
            json!({
                "type": "mouseReleased",
                "x": x,
                "y": y,
                "button": btn,
                "buttons": 0,
                "clickCount": click_count,
            }),
        )
        .await?;
        Ok(())
    }

    async fn mouse_move(&self, x: f64, y: f64) -> Result<()> {
        self.send(
            "Input.dispatchMouseEvent",
            json!({
                "type": "mouseMoved",
                "x": x,
                "y": y,
            }),
        )
        .await?;
        Ok(())
    }

    async fn mouse_wheel(&self, x: f64, y: f64, delta_x: f64, delta_y: f64) -> Result<()> {
        self.send(
            "Input.dispatchMouseEvent",
            json!({
                "type": "mouseWheel",
                "x": x,
                "y": y,
                "deltaX": delta_x,
                "deltaY": delta_y,
            }),
        )
        .await?;
        Ok(())
    }

    async fn insert_text(&self, text: &str) -> Result<()> {
        self.send("Input.insertText", json!({ "text": text }))
            .await?;
        Ok(())
    }

    async fn dispatch_key(&self, spec: &KeyEventSpec) -> Result<()> {
        let modifiers = spec.modifiers.to_cdp_bitmask();
        let mut down = Map::new();
        down.insert("type".to_owned(), json!("keyDown"));
        down.insert("key".to_owned(), json!(spec.key));
        down.insert("modifiers".to_owned(), json!(modifiers));
        if let Some(code) = &spec.code {
            down.insert("code".to_owned(), json!(code));
        }
        if let Some(text) = &spec.text {
            down.insert("text".to_owned(), json!(text));
            down.insert("unmodifiedText".to_owned(), json!(text));
        }
        if let Some(vk) = spec.windows_virtual_key_code {
            down.insert("windowsVirtualKeyCode".to_owned(), json!(vk));
            down.insert("nativeVirtualKeyCode".to_owned(), json!(vk));
        }
        self.send("Input.dispatchKeyEvent", Value::Object(down))
            .await?;

        let mut up = Map::new();
        up.insert("type".to_owned(), json!("keyUp"));
        up.insert("key".to_owned(), json!(spec.key));
        up.insert("modifiers".to_owned(), json!(modifiers));
        if let Some(code) = &spec.code {
            up.insert("code".to_owned(), json!(code));
        }
        if let Some(vk) = spec.windows_virtual_key_code {
            up.insert("windowsVirtualKeyCode".to_owned(), json!(vk));
            up.insert("nativeVirtualKeyCode".to_owned(), json!(vk));
        }
        self.send("Input.dispatchKeyEvent", Value::Object(up))
            .await?;
        Ok(())
    }

    async fn set_file_input_files(&self, css_selector: &str, files: &[PathBuf]) -> Result<()> {
        let doc = self.send("DOM.getDocument", json!({ "depth": 1 })).await?;
        let root_id = doc
            .pointer("/root/nodeId")
            .and_then(Value::as_i64)
            .ok_or_else(|| {
                DoudouError::new("CDP_DOM_ERROR", "DOM.getDocument missing root nodeId.")
            })?;
        let node = self
            .send(
                "DOM.querySelector",
                json!({ "nodeId": root_id, "selector": css_selector }),
            )
            .await?;
        let node_id = node
            .get("nodeId")
            .and_then(Value::as_i64)
            .filter(|id| *id > 0)
            .ok_or_else(|| {
                DoudouError::new(
                    "CDP_DOM_ERROR",
                    format!("No DOM node matched selector: {css_selector}"),
                )
            })?;
        let file_strings: Vec<String> = files.iter().map(|p| p.display().to_string()).collect();
        self.send(
            "DOM.setFileInputFiles",
            json!({ "nodeId": node_id, "files": file_strings }),
        )
        .await?;
        Ok(())
    }

    async fn screenshot_png(&self) -> Result<Vec<u8>> {
        self.capture_screenshot_inner(None).await
    }

    async fn screenshot_clip_png(&self, clip: ScreenshotClip) -> Result<Vec<u8>> {
        self.capture_screenshot_inner(Some(clip)).await
    }

    async fn enable_network_capture(
        &self,
        url_patterns: Vec<String>,
    ) -> Result<NetworkCaptureBuffer> {
        {
            let mut guard = self
                .capture_patterns
                .lock()
                .expect("capture patterns lock poisoned");
            if url_patterns.is_empty() {
                *guard = CapturePatternState::All;
            } else {
                match &mut *guard {
                    CapturePatternState::Unconfigured => {
                        *guard = CapturePatternState::Filtered(url_patterns);
                    }
                    CapturePatternState::All => {}
                    CapturePatternState::Filtered(existing) => {
                        for pattern in url_patterns {
                            if !existing.contains(&pattern) {
                                existing.push(pattern);
                            }
                        }
                    }
                }
            }
        }

        if self.capture_started.swap(true, Ordering::SeqCst) {
            return Ok(self.capture_buffer.clone());
        }

        let mut events = self.conn.subscribe();
        if let Err(err) = self
            .send(
                "Network.enable",
                json!({
                    "maxTotalBufferSize": CDP_NETWORK_MAX_TOTAL_BUFFER_BYTES,
                    "maxResourceBufferSize": CDP_NETWORK_MAX_RESOURCE_BUFFER_BYTES,
                }),
            )
            .await
        {
            self.capture_started.store(false, Ordering::SeqCst);
            return Err(err);
        }

        let conn = Arc::clone(&self.conn);
        let session_id = self.session_id.clone();
        let buffer = self.capture_buffer.clone();
        let patterns = Arc::clone(&self.capture_patterns);

        let task = tokio::spawn(async move {
            let mut tracked: HashMap<String, (String, u64)> = HashMap::new();
            let mut ws_urls: HashMap<String, String> = HashMap::new();
            let mut ws_order: Vec<String> = Vec::new();
            loop {
                let event = match events.recv().await {
                    Ok(ev) => ev,
                    Err(broadcast::error::RecvError::Lagged(_)) => {
                        // Missed CDP events may include `Network.webSocketClosed`; clear active
                        // flags so dead sockets cannot accumulate. Live sockets automatically
                        // re-register on their next `Network.webSocketFrameReceived` via `ws_urls`.
                        buffer.clear_ws_connections();
                        continue;
                    }
                    Err(broadcast::error::RecvError::Closed) => break,
                };
                if event.session_id.as_deref() != Some(session_id.as_str()) {
                    continue;
                }
                match event.method.as_str() {
                    "Page.frameNavigated" => {
                        let is_top_frame = event
                            .params
                            .pointer("/frame/parentId")
                            .and_then(Value::as_str)
                            .is_none_or(str::is_empty);
                        if is_top_frame {
                            ws_urls.clear();
                            ws_order.clear();
                            buffer.clear_ws_connections();
                        }
                    }
                    "Network.webSocketCreated" => {
                        if let (Some(req_id), Some(url)) = (
                            event.params.get("requestId").and_then(Value::as_str),
                            event.params.get("url").and_then(Value::as_str),
                        ) {
                            ws_order.retain(|id| id != req_id);
                            ws_order.push(req_id.to_owned());
                            ws_urls.insert(req_id.to_owned(), url.to_owned());
                            while ws_order.len() > MAX_ACTIVE_WS_URLS {
                                let oldest = ws_order.remove(0);
                                ws_urls.remove(&oldest);
                            }
                            buffer.record_ws_created(req_id, url);
                        }
                    }
                    "Network.webSocketHandshakeResponseReceived" => {
                        if let Some(req_id) = event.params.get("requestId").and_then(Value::as_str)
                            && let Some(status) = event
                                .params
                                .pointer("/response/status")
                                .and_then(Value::as_u64)
                            && status != 101
                        {
                            ws_urls.remove(req_id);
                            ws_order.retain(|id| id != req_id);
                            buffer.record_ws_closed(req_id);
                        }
                    }
                    "Network.webSocketFrameError" => {
                        if let Some(req_id) = event.params.get("requestId").and_then(Value::as_str)
                        {
                            buffer.record_ws_closed(req_id);
                        }
                    }
                    "Network.webSocketClosed" => {
                        if let Some(req_id) = event.params.get("requestId").and_then(Value::as_str)
                        {
                            ws_urls.remove(req_id);
                            ws_order.retain(|id| id != req_id);
                            buffer.record_ws_closed(req_id);
                        }
                    }
                    "Network.webSocketFrameReceived" => {
                        let Some(req_id) = event.params.get("requestId").and_then(Value::as_str)
                        else {
                            continue;
                        };
                        let url = ws_urls.get(req_id).cloned().unwrap_or_default();
                        if !url.is_empty() {
                            buffer.record_ws_created(req_id, url.clone());
                        }
                        let opcode = event
                            .params
                            .pointer("/response/opcode")
                            .and_then(Value::as_u64)
                            .unwrap_or(0) as u8;
                        let Some(data) = event
                            .params
                            .pointer("/response/payloadData")
                            .and_then(Value::as_str)
                        else {
                            continue;
                        };
                        let interesting = url.is_empty()
                            || url.contains("frontier-im")
                            || url.contains("douyin.com")
                            || matches_capture_state(&url, &patterns);
                        if !interesting {
                            continue;
                        }
                        let payload = if opcode == 2 {
                            match BASE64.decode(data) {
                                Ok(bytes) => bytes,
                                Err(_) => continue,
                            }
                        } else {
                            data.as_bytes().to_vec()
                        };
                        buffer.push_ws_frame(CapturedWebSocketFrame {
                            request_id: req_id.to_owned(),
                            url,
                            opcode,
                            payload,
                            timestamp: utc_now(),
                        });
                    }
                    "Network.requestWillBeSent" => {
                        let Some(req_id) = event
                            .params
                            .get("requestId")
                            .and_then(Value::as_str)
                            .map(str::to_owned)
                        else {
                            continue;
                        };
                        let url = event
                            .params
                            .pointer("/request/url")
                            .and_then(Value::as_str)
                            .unwrap_or_default()
                            .to_owned();
                        if !matches_capture_state(&url, &patterns) {
                            continue;
                        }
                        let method = event
                            .params
                            .pointer("/request/method")
                            .and_then(Value::as_str)
                            .unwrap_or("GET")
                            .to_owned();
                        let request_headers =
                            extract_headers(event.params.pointer("/request/headers"));
                        let request_body = extract_post_data(event.params.pointer("/request"));
                        let resource_type = event
                            .params
                            .get("type")
                            .and_then(Value::as_str)
                            .map(str::to_owned);

                        let buf_gen = buffer.generation();
                        if tracked.len() >= 4096 {
                            tracked.retain(|_, (_, g)| *g == buf_gen);
                            if tracked.len() >= 4096 {
                                tracked.clear();
                            }
                        }
                        tracked.insert(req_id.clone(), (url.clone(), buf_gen));
                        buffer.upsert(CapturedNetworkExchange {
                            request_id: req_id,
                            url,
                            method,
                            status: None,
                            mime_type: None,
                            request_headers,
                            response_headers: BTreeMap::new(),
                            request_body,
                            response_body: None,
                            resource_type,
                            timestamp: utc_now(),
                        });
                    }
                    "Network.responseReceived" => {
                        let Some(req_id) = event.params.get("requestId").and_then(Value::as_str)
                        else {
                            continue;
                        };
                        let url = event
                            .params
                            .pointer("/response/url")
                            .and_then(Value::as_str)
                            .unwrap_or_default()
                            .to_owned();
                        let current_gen = buffer.generation();
                        if let Some((_, req_gen)) = tracked.get(req_id) {
                            if *req_gen != current_gen {
                                continue;
                            }
                        } else if !matches_capture_state(&url, &patterns) {
                            continue;
                        } else {
                            tracked.insert(req_id.to_owned(), (url.clone(), current_gen));
                        }
                        let status = event
                            .params
                            .pointer("/response/status")
                            .and_then(Value::as_u64)
                            .map(|s| s as u16);
                        let mime_type = event
                            .params
                            .pointer("/response/mimeType")
                            .and_then(Value::as_str)
                            .map(str::to_owned);
                        let response_headers =
                            extract_headers(event.params.pointer("/response/headers"));
                        let resource_type = event
                            .params
                            .get("type")
                            .and_then(Value::as_str)
                            .map(str::to_owned);

                        let updated = buffer.update_by_id(req_id, |item| {
                            item.status = status;
                            item.mime_type.clone_from(&mime_type);
                            item.response_headers.clone_from(&response_headers);
                            if item.resource_type.is_none() {
                                item.resource_type.clone_from(&resource_type);
                            }
                        });
                        if !updated && buffer.generation() == current_gen {
                            buffer.upsert(CapturedNetworkExchange {
                                request_id: req_id.to_owned(),
                                url,
                                method: "GET".to_owned(),
                                status,
                                mime_type,
                                request_headers: BTreeMap::new(),
                                response_headers,
                                request_body: None,
                                response_body: None,
                                resource_type,
                                timestamp: utc_now(),
                            });
                        }
                    }
                    "Network.loadingFailed" => {
                        if let Some(req_id) = event.params.get("requestId").and_then(Value::as_str)
                        {
                            tracked.remove(req_id);
                            ws_urls.remove(req_id);
                            ws_order.retain(|id| id != req_id);
                            buffer.record_ws_closed(req_id);
                        }
                    }
                    "Network.loadingFinished" => {
                        let Some(req_id) = event
                            .params
                            .get("requestId")
                            .and_then(Value::as_str)
                            .map(str::to_owned)
                        else {
                            continue;
                        };
                        let current_gen = buffer.generation();
                        let Some((_, req_gen)) = tracked.remove(&req_id) else {
                            continue;
                        };
                        if req_gen != current_gen {
                            continue;
                        }
                        let conn_clone = Arc::clone(&conn);
                        let sid = session_id.clone();
                        let buf = buffer.clone();
                        tokio::spawn(async move {
                            let bytes = match conn_clone
                                .send_command_with_timeout(
                                    "Network.getResponseBody",
                                    json!({ "requestId": req_id }),
                                    Some(&sid),
                                    Duration::from_secs(5),
                                )
                                .await
                            {
                                Ok(body_res) => {
                                    if let Some(raw_body) =
                                        body_res.get("body").and_then(Value::as_str)
                                    {
                                        let base64_encoded = body_res
                                            .get("base64Encoded")
                                            .and_then(Value::as_bool)
                                            .unwrap_or(false);
                                        if base64_encoded {
                                            BASE64.decode(raw_body).unwrap_or_default()
                                        } else {
                                            raw_body.as_bytes().to_vec()
                                        }
                                    } else {
                                        Vec::new()
                                    }
                                }
                                Err(err) => {
                                    debug!(
                                        request_id = %req_id,
                                        error = %err,
                                        "Network.getResponseBody failed after loadingFinished"
                                    );
                                    Vec::new()
                                }
                            };
                            if buf.generation() == req_gen {
                                buf.update_by_id(&req_id, |item| {
                                    item.response_body = Some(bytes);
                                });
                            }
                        });
                    }
                    _ => {}
                }
            }
        });
        self.push_background_task(task);

        Ok(self.capture_buffer.clone())
    }

    async fn enable_media_abort(&self, mode: MediaBlockMode) -> Result<()> {
        let mut paused_events = self.conn.subscribe_fetch_paused();
        self.send(
            "Network.enable",
            json!({
                "maxTotalBufferSize": CDP_NETWORK_MAX_TOTAL_BUFFER_BYTES,
                "maxResourceBufferSize": CDP_NETWORK_MAX_RESOURCE_BUFFER_BYTES,
            }),
        )
        .await?;
        let urls = match mode {
            MediaBlockMode::MediaOnly => MEDIA_ONLY_BLOCKED_URLS,
            MediaBlockMode::HeavyAssets => HEAVY_ASSET_BLOCKED_URLS,
        };
        self.send("Network.setBlockedURLs", json!({ "urls": urls }))
            .await?;

        let patterns = match mode {
            MediaBlockMode::MediaOnly => vec![json!({ "resourceType": "Media" })],
            MediaBlockMode::HeavyAssets => vec![
                json!({ "resourceType": "Media" }),
                json!({ "resourceType": "Font" }),
                json!({ "resourceType": "Image" }),
            ],
        };
        self.send("Fetch.enable", json!({ "patterns": patterns }))
            .await?;

        let conn = Arc::clone(&self.conn);
        let session_id = self.session_id.clone();
        let blocked = Arc::clone(&self.blocked_media);

        let task = tokio::spawn(async move {
            while let Some(event) = paused_events.recv().await {
                if event.session_id.as_deref() != Some(session_id.as_str()) {
                    continue;
                }
                let Some(request_id) = event
                    .params
                    .get("requestId")
                    .and_then(Value::as_str)
                    .map(str::to_owned)
                else {
                    continue;
                };
                let resource_type = event
                    .params
                    .get("resourceType")
                    .and_then(Value::as_str)
                    .unwrap_or_default();
                let should_block = match mode {
                    MediaBlockMode::MediaOnly => resource_type == "Media",
                    MediaBlockMode::HeavyAssets => {
                        matches!(resource_type, "Media" | "Font" | "Image")
                    }
                };
                let conn_clone = Arc::clone(&conn);
                let sid = session_id.clone();
                if should_block {
                    blocked.fetch_add(1, Ordering::Relaxed);
                    tokio::spawn(async move {
                        let _ = conn_clone
                            .send_command_with_timeout(
                                "Fetch.failRequest",
                                json!({
                                    "requestId": request_id,
                                    "errorReason": "BlockedByClient",
                                }),
                                Some(&sid),
                                Duration::from_secs(3),
                            )
                            .await;
                    });
                } else {
                    tokio::spawn(async move {
                        let _ = conn_clone
                            .send_command_with_timeout(
                                "Fetch.continueRequest",
                                json!({ "requestId": request_id }),
                                Some(&sid),
                                Duration::from_secs(3),
                            )
                            .await;
                    });
                }
            }
        });
        self.push_background_task(task);
        Ok(())
    }

    fn blocked_media_requests(&self) -> usize {
        self.blocked_media.load(Ordering::Relaxed)
    }

    fn capture_buffer(&self) -> NetworkCaptureBuffer {
        self.capture_buffer.clone()
    }

    fn is_closed(&self) -> bool {
        self.target_closed.load(Ordering::SeqCst) || self.conn.is_closed()
    }

    fn mark_closed(&self) {
        self.target_closed.store(true, Ordering::SeqCst);
        self.capture_buffer.wake_waiters();
    }

    async fn close(&self) -> Result<()> {
        self.target_closed.store(true, Ordering::SeqCst);
        self.capture_buffer.wake_waiters();
        self.abort_background_tasks();
        let _ = self
            .conn
            .send_command_with_timeout(
                "Target.closeTarget",
                json!({ "targetId": self.target_id }),
                None,
                Duration::from_secs(3),
            )
            .await;
        Ok(())
    }
}

impl CdpPage {
    async fn is_ready_state_satisfied(&self, wait: LoadWait, timeout: Duration) -> bool {
        let Ok(ctx) = tokio::time::timeout(timeout, self.ensure_isolated_world()).await else {
            return false;
        };
        let Ok(ctx_id) = ctx else {
            return false;
        };
        let Ok(result) = self
            .conn
            .send_command_with_timeout(
                "Runtime.evaluate",
                json!({
                    "expression": "document.readyState",
                    "awaitPromise": false,
                    "returnByValue": true,
                    "contextId": ctx_id,
                }),
                Some(&self.session_id),
                timeout,
            )
            .await
        else {
            self.invalidate_isolated_world().await;
            return false;
        };
        let state = result.pointer("/result/value").and_then(Value::as_str);
        matches!(
            (wait, state),
            (LoadWait::DomContentLoaded, Some("interactive" | "complete"))
                | (LoadWait::Load, Some("complete"))
        )
    }
}

fn matches_patterns(url: &str, patterns: &[String]) -> bool {
    patterns.is_empty() || patterns.iter().any(|pattern| url.contains(pattern))
}

fn matches_capture_state(url: &str, state: &Mutex<CapturePatternState>) -> bool {
    let guard = state.lock().expect("capture patterns lock poisoned");
    match &*guard {
        CapturePatternState::Unconfigured => false,
        CapturePatternState::All => true,
        CapturePatternState::Filtered(patterns) => matches_patterns(url, patterns),
    }
}

fn extract_post_data(request: Option<&Value>) -> Option<Vec<u8>> {
    let req = request?;
    if let Some(entries) = req.get("postDataEntries").and_then(Value::as_array) {
        let mut combined = Vec::new();
        let mut decoded_any = false;
        for entry in entries {
            if let Some(b64) = entry.get("bytes").and_then(Value::as_str)
                && let Ok(chunk) = BASE64.decode(b64)
            {
                combined.extend_from_slice(&chunk);
                decoded_any = true;
            }
        }
        if decoded_any {
            return Some(combined);
        }
    }
    req.get("postData")
        .and_then(Value::as_str)
        .map(|s| s.as_bytes().to_vec())
}

fn extract_headers(value: Option<&Value>) -> BTreeMap<String, String> {
    let mut map = BTreeMap::new();
    let Some(obj) = value.and_then(Value::as_object) else {
        return map;
    };
    for (key, val) in obj {
        if let Some(s) = val.as_str() {
            map.insert(key.to_ascii_lowercase(), s.to_owned());
        }
    }
    map
}

#[cfg(test)]
mod tests {
    use tokio::net::TcpListener;

    use super::*;

    #[test]
    fn ax_tree_preserves_relationships_values_and_properties() {
        let nodes = parse_ax_tree_nodes(&json!({ "nodes": [
            { "nodeId": "root", "ignored": true, "childIds": ["input"] },
            { "nodeId": "input", "parentId": "root", "role": { "value": "spinbutton" },
              "name": { "value": "份数" }, "description": { "value": "选择数量" },
              "value": { "value": 2 }, "backendDOMNodeId": 99,
              "properties": [
                  { "name": "disabled", "value": { "value": true } },
                  { "name": "focused", "value": { "value": true } }
              ] },
            { "ignored": true }
        ] }));
        assert_eq!(nodes.len(), 2);
        assert!(nodes[0].ignored);
        assert_eq!(nodes[0].parent_id, None);
        assert_eq!(nodes[0].backend_dom_node_id, None);
        assert!(!nodes[0].focused);
        assert_eq!(nodes[0].child_ids, ["input"]);
        assert_eq!(
            nodes[1],
            AxNode {
                node_id: "input".into(),
                parent_id: Some("root".into()),
                role: "spinbutton".into(),
                name: "份数".into(),
                description: "选择数量".into(),
                value: "2".into(),
                disabled: true,
                focused: true,
                ignored: false,
                backend_dom_node_id: Some(99),
                child_ids: vec![],
            }
        );
        assert_eq!(parse_ax_tree_nodes(&json!({})), []);
    }

    #[test]
    fn quad_center_uses_all_vertices_and_rejects_unusable_quads() {
        assert_eq!(
            quad_center(&[0., 0., 8., 0., 6., 4., 2., 8.]),
            Some((4., 3.))
        );
        assert_eq!(quad_center(&[0., 0., 1., 0., 1., 6., 0., 6.]), None);
        assert_eq!(quad_center(&[0., 0., 3., 0., 3., 1., 0., 1.]), None);
        assert_eq!(quad_center(&[0., 0., 2., 2., 4., 4., 6., 6.]), None);
        assert_eq!(quad_center(&[0., 0., 8., 0., f64::NAN, 4., 0., 4.]), None);
        assert_eq!(quad_center(&[0.; 6]), None);
    }

    #[test]
    fn form_and_head_requests_have_the_expected_wire_format() {
        let head = FetchRequest::head("https://example.org/form");
        assert_eq!(head.method, "HEAD");
        assert_eq!(head.body_base64, None);
        assert_eq!(head.response_kind, FetchResponseKind::Text);
        let pairs = [("a b".into(), "你&+".into()), ("a b".into(), String::new())];
        let form = FetchRequest::post_form("https://example.org/form", &pairs);
        assert_eq!(form.method, "POST");
        assert_eq!(form.response_kind, FetchResponseKind::Text);
        assert_eq!(
            form.headers["content-type"],
            "application/x-www-form-urlencoded; charset=UTF-8"
        );
        assert_eq!(form.headers["accept"], "application/json, text/plain, */*");
        assert_eq!(
            BASE64.decode(form.body_base64.as_ref().unwrap()).unwrap(),
            b"a+b=%E4%BD%A0%26%2B&a+b="
        );
        let form = form.with_header("Accept", "text/plain");
        assert_eq!(form.headers.len(), 2);
        assert_eq!(form.headers["accept"], "text/plain");
        assert!(is_text_content_type(&form.headers));
        let json_req = FetchRequest::post_bytes("https://example.org/j", "application/json", b"{}");
        assert!(is_text_content_type(&json_req.headers));
        let proto_req = FetchRequest::post_bytes(
            "https://example.org/pb",
            "application/x-protobuf",
            &[1, 2, 3],
        );
        assert!(!is_text_content_type(&proto_req.headers));
    }

    /// Spawn a local mock CDP WebSocket server that records every received method and responds
    /// to standard Page/Target/Runtime/Network/Input/DOM/Fetch commands.
    async fn spawn_mock_cdp_server() -> (String, Arc<Mutex<Vec<String>>>) {
        let listener = TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind local mock CDP server");
        let addr = listener.local_addr().expect("local addr");
        let recorded_methods = Arc::new(Mutex::new(Vec::<String>::new()));
        let recorded_clone = Arc::clone(&recorded_methods);

        tokio::spawn(async move {
            let (stream, _) = listener.accept().await.expect("accept ws tcp");
            let ws = tokio_tungstenite::accept_async(stream)
                .await
                .expect("accept ws handshake");
            let (mut sink, mut reader) = ws.split();

            while let Some(Ok(msg)) = reader.next().await {
                let Message::Text(text) = msg else {
                    continue;
                };
                let req: Value = serde_json::from_str(text.as_str()).expect("valid json rpc");
                let id = req["id"].as_u64().expect("id");
                let method = req["method"].as_str().expect("method").to_owned();
                let session_id = req
                    .get("sessionId")
                    .and_then(Value::as_str)
                    .map(str::to_owned);
                recorded_clone
                    .lock()
                    .expect("recorded methods lock")
                    .push(method.clone());

                let result = match method.as_str() {
                    "Target.getTargets" => json!({
                        "targetInfos": [{ "targetId": "target-1", "type": "page" }]
                    }),
                    "Target.attachToTarget" => json!({ "sessionId": "session-1" }),
                    "Page.getFrameTree" => json!({
                        "frameTree": { "frame": { "id": "frame-main" } }
                    }),
                    "Page.createIsolatedWorld" => json!({ "executionContextId": 42 }),
                    "Page.navigate" => {
                        let url = req["params"]["url"].as_str().unwrap_or("about:blank");
                        // Emit Page.domContentEventFired right after navigation reply.
                        let reply = json!({
                            "id": id,
                            "result": { "frameId": "frame-main" }
                        });
                        sink.send(Message::text(reply.to_string())).await.unwrap();
                        let ev = json!({
                            "method": "Page.domContentEventFired",
                            "sessionId": session_id,
                            "params": { "timestamp": 1.0, "url": url }
                        });
                        sink.send(Message::text(ev.to_string())).await.unwrap();
                        continue;
                    }
                    "Runtime.evaluate" => {
                        let expr = req["params"]["expression"].as_str().unwrap_or("");
                        let ctx_id = req["params"].get("contextId").and_then(Value::as_i64);
                        if expr == "window.location.href" {
                            json!({ "result": { "type": "string", "value": "https://www.douyin.com/chat" } })
                        } else if expr == "document.readyState" {
                            json!({ "result": { "type": "string", "value": "complete" } })
                        } else if expr == "1 + 2" {
                            json!({ "result": { "type": "number", "value": 3 } })
                        } else if expr == "isolated_probe()" {
                            assert_eq!(ctx_id, Some(42), "isolated eval must pass contextId");
                            json!({ "result": { "type": "object", "value": { "world": "isolated" } } })
                        } else if expr.contains("AbortController") {
                            json!({
                                "result": {
                                    "type": "object",
                                    "value": {
                                        "status": 200,
                                        "ok": true,
                                        "headers": { "content-type": "application/json" },
                                        "body_text": "{\"status_code\":0}",
                                        "body_base64": null
                                    }
                                }
                            })
                        } else {
                            json!({ "result": { "type": "string", "value": "ok" } })
                        }
                    }
                    "Network.enable" => {
                        let reply = json!({ "id": id, "result": {} });
                        sink.send(Message::text(reply.to_string())).await.unwrap();
                        // Push synthetic Network events to verify capture + getResponseBody.
                        let req_ev = json!({
                            "method": "Network.requestWillBeSent",
                            "sessionId": session_id,
                            "params": {
                                "requestId": "req-100",
                                "type": "Fetch",
                                "request": {
                                    "url": "https://imapi.douyin.com/v1/message/get_message_by_init",
                                    "method": "POST",
                                    "headers": { "Content-Type": "application/x-protobuf" },
                                    "postData": "proto-req"
                                }
                            }
                        });
                        let resp_ev = json!({
                            "method": "Network.responseReceived",
                            "sessionId": session_id,
                            "params": {
                                "requestId": "req-100",
                                "type": "Fetch",
                                "response": {
                                    "url": "https://imapi.douyin.com/v1/message/get_message_by_init",
                                    "status": 200,
                                    "mimeType": "application/x-protobuf",
                                    "headers": { "X-Test": "1" }
                                }
                            }
                        });
                        let done_ev = json!({
                            "method": "Network.loadingFinished",
                            "sessionId": session_id,
                            "params": { "requestId": "req-100" }
                        });
                        sink.send(Message::text(req_ev.to_string())).await.unwrap();
                        sink.send(Message::text(resp_ev.to_string())).await.unwrap();
                        sink.send(Message::text(done_ev.to_string())).await.unwrap();
                        continue;
                    }
                    "Network.getResponseBody" => json!({
                        "body": BASE64.encode(b"\x08\x01\x12\x04test"),
                        "base64Encoded": true
                    }),
                    "Network.getCookies" => json!({
                        "cookies": [{
                            "name": "sessionid",
                            "value": "secret-val",
                            "domain": ".douyin.com",
                            "path": "/",
                            "expires": 1_900_000_000.0,
                            "httpOnly": true,
                            "secure": true,
                            "sameSite": "Lax"
                        }]
                    }),
                    "Page.captureScreenshot" => json!({
                        "data": BASE64.encode(b"\x89PNG\r\n\x1a\n")
                    }),
                    "DOM.getDocument" => json!({ "root": { "nodeId": 1 } }),
                    "DOM.querySelector" => json!({ "nodeId": 9 }),
                    "Accessibility.getFullAXTree" => json!({ "nodes": [
                        { "nodeId": "ax-7", "role": { "value": "button" }, "backendDOMNodeId": 7 }
                    ] }),
                    "DOM.scrollIntoViewIfNeeded" => {
                        assert_eq!(req["params"], json!({ "backendNodeId": 7 }));
                        json!({})
                    }
                    "DOM.getContentQuads" => {
                        assert_eq!(req["params"], json!({ "backendNodeId": 7 }));
                        json!({ "quads": [[null], [0,0,0,0,0,0,0,0], [0,0,10,0,10,4,0,4]] })
                    }
                    "DOM.setFileInputFiles" if req["params"].get("backendNodeId").is_some() => {
                        assert_eq!(
                            req["params"],
                            json!({ "backendNodeId": 7, "files": ["one.txt", "two.txt"] })
                        );
                        json!({})
                    }
                    "Fetch.enable" => {
                        let reply = json!({ "id": id, "result": {} });
                        sink.send(Message::text(reply.to_string())).await.unwrap();
                        let paused = json!({
                            "method": "Fetch.requestPaused",
                            "sessionId": session_id,
                            "params": {
                                "requestId": "fetch-1",
                                "resourceType": "Media"
                            }
                        });
                        sink.send(Message::text(paused.to_string())).await.unwrap();
                        continue;
                    }
                    _ => json!({}),
                };

                let reply = json!({ "id": id, "result": result });
                sink.send(Message::text(reply.to_string())).await.unwrap();
            }
        });

        (
            format!("ws://{addr}/devtools/browser/mock"),
            recorded_methods,
        )
    }

    #[tokio::test]
    async fn cdp_client_multiplexes_captures_events_and_never_sends_runtime_enable() {
        let (ws_url, recorded) = spawn_mock_cdp_server().await;
        let conn = Arc::new(
            CdpConnection::connect(&ws_url)
                .await
                .expect("connect mock cdp"),
        );

        // Direct guard: Runtime.enable and Console.enable must be rejected before wire send.
        let rt_err = conn
            .send_command("Runtime.enable", json!({}), None)
            .await
            .expect_err("Runtime.enable must be forbidden");
        assert_eq!(rt_err.code, "CDP_STEALTH_VIOLATION");

        let console_err = conn
            .send_command("Console.enable", json!({}), None)
            .await
            .expect_err("Console.enable must be forbidden");
        assert_eq!(console_err.code, "CDP_STEALTH_VIOLATION");

        let page = CdpPage::attach_or_create(Arc::clone(&conn))
            .await
            .expect("attach page");

        // Concurrent multiplexed requests.
        let (sum_res, iso_res) = tokio::join!(
            page.eval_json("1 + 2", EvalWorld::Main),
            page.eval_json("isolated_probe()", EvalWorld::Isolated),
        );
        assert_eq!(sum_res.expect("main eval"), json!(3));
        assert_eq!(
            iso_res.expect("isolated eval"),
            json!({ "world": "isolated" })
        );

        let url = page
            .goto(
                "https://www.douyin.com/chat",
                LoadWait::DomContentLoaded,
                Duration::from_secs(5),
            )
            .await
            .expect("goto");
        assert_eq!(url, "https://www.douyin.com/chat");

        // In-page fetch, cookies, screenshot, input, file upload.
        let fetch_resp = page
            .fetch_in_page(&FetchRequest::get_text(
                "https://www.douyin.com/aweme/v1/web/test",
            ))
            .await
            .expect("fetch_in_page");
        assert_eq!(fetch_resp.status, 200);
        assert!(fetch_resp.ok);
        assert_eq!(
            fetch_resp.parse_json().expect("json"),
            json!({"status_code": 0})
        );

        let cookies = page
            .cookies(&["https://www.douyin.com/"])
            .await
            .expect("cookies");
        assert_eq!(cookies.len(), 1);
        assert_eq!(cookies[0].name, "sessionid");

        let png = page.screenshot_png().await.expect("screenshot");
        assert!(png.starts_with(b"\x89PNG"));

        page.click_xy(100.0, 200.0, MouseButton::Left, 1)
            .await
            .expect("click");
        page.mouse_wheel(100.0, 200.0, 0.0, 120.0)
            .await
            .expect("wheel");
        page.insert_text("hello").await.expect("insert_text");
        page.dispatch_key(&KeyEventSpec::named("Enter"))
            .await
            .expect("dispatch_key");
        page.set_file_input_files("input[type=file]", &[PathBuf::from("photo.png")])
            .await
            .expect("set_file_input_files");

        let nodes = page.ax_tree().await.expect("read AX tree");
        assert_eq!(nodes[0].backend_dom_node_id, Some(7));
        assert_eq!(page.content_quad_center(7).await.unwrap(), Some((5., 2.)));
        page.set_file_input_files_by_backend_node(7, &["one.txt".into(), "two.txt".into()])
            .await
            .unwrap();

        // Network capture & getResponseBody verification.
        let buffer = page
            .enable_network_capture(vec!["/v1/message/get_message_by_init".to_owned()])
            .await
            .expect("enable network capture");
        let captured = buffer
            .wait_for(Duration::from_secs(3), |ex| ex.response_body.is_some())
            .await
            .expect("captured exchange with response body");
        assert_eq!(captured.status, Some(200));
        assert_eq!(
            captured.request_body.as_deref(),
            Some(b"proto-req".as_slice())
        );
        assert_eq!(
            captured.response_body.as_deref(),
            Some(b"\x08\x01\x12\x04test".as_slice())
        );

        // Media abort verification.
        page.enable_media_abort(MediaBlockMode::MediaOnly)
            .await
            .expect("enable_media_abort");
        tokio::time::sleep(Duration::from_millis(100)).await;
        assert!(page.blocked_media_requests() >= 1);

        page.close().await.expect("close page");

        // Final stealth audit: Runtime.enable and Console.enable were NEVER sent on the wire.
        let methods = recorded.lock().expect("recorded methods").clone();
        assert_eq!(methods.iter().filter(|m| *m == "DOM.enable").count(), 1);
        assert!(
            !methods
                .iter()
                .any(|m| m == "Runtime.enable" || m == "Console.enable"),
            "stealth violation: forbidden method found in wire log: {methods:?}"
        );
        assert!(methods.contains(&"Page.createIsolatedWorld".to_owned()));
        assert!(methods.contains(&"Network.setBlockedURLs".to_owned()));
        assert!(methods.contains(&"Fetch.failRequest".to_owned()));
    }

    #[tokio::test]
    async fn cdp_connection_surfaces_protocol_errors_and_timeouts() {
        let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
        let addr = listener.local_addr().expect("addr");

        tokio::spawn(async move {
            let (stream, _) = listener.accept().await.expect("accept");
            let ws = tokio_tungstenite::accept_async(stream).await.expect("ws");
            let (mut sink, mut reader) = ws.split();
            while let Some(Ok(Message::Text(text))) = reader.next().await {
                let req: Value = serde_json::from_str(text.as_str()).expect("json");
                let id = req["id"].as_u64().expect("id");
                let method = req["method"].as_str().expect("method");
                if method == "Page.failNow" {
                    let reply = json!({
                        "id": id,
                        "error": { "code": -32000, "message": "synthetic failure" }
                    });
                    sink.send(Message::text(reply.to_string())).await.unwrap();
                }
                // Deliberately ignore "Page.hangForever" to verify timeout path.
            }
        });

        let conn = CdpConnection::connect(&format!("ws://{addr}/devtools/browser/err"))
            .await
            .expect("connect");

        let err = conn
            .send_command("Page.failNow", json!({}), None)
            .await
            .expect_err("must return CDP_COMMAND_ERROR");
        assert_eq!(err.code, "CDP_COMMAND_ERROR");
        assert!(err.message.contains("synthetic failure"));

        let timeout_err = conn
            .send_command_with_timeout(
                "Page.hangForever",
                json!({}),
                None,
                Duration::from_millis(80),
            )
            .await
            .expect_err("must time out");
        assert_eq!(timeout_err.code, "CDP_COMMAND_TIMEOUT");
    }

    #[tokio::test]
    async fn enable_network_capture_merges_patterns_without_duplicate_listeners() {
        let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
        let addr = listener.local_addr().expect("addr");
        let recorded_methods = Arc::new(Mutex::new(Vec::<(String, Option<String>)>::new()));
        let recorded_clone = Arc::clone(&recorded_methods);
        let (event_tx, mut event_rx) = mpsc::channel::<Value>(32);

        tokio::spawn(async move {
            let (stream, _) = listener.accept().await.expect("accept");
            let ws = tokio_tungstenite::accept_async(stream).await.expect("ws");
            let (mut sink, mut reader) = ws.split();

            loop {
                tokio::select! {
                    Some(ev) = event_rx.recv() => {
                        sink.send(Message::text(ev.to_string())).await.unwrap();
                    }
                    msg = reader.next() => {
                        let Some(Ok(Message::Text(text))) = msg else {
                            if msg.is_none() {
                                break;
                            }
                            continue;
                        };
                        let req: Value = serde_json::from_str(text.as_str()).expect("json");
                        let id = req["id"].as_u64().expect("id");
                        let method = req["method"].as_str().expect("method").to_owned();
                        let req_id_param = req
                            .pointer("/params/requestId")
                            .and_then(Value::as_str)
                            .map(str::to_owned);
                        recorded_clone
                            .lock()
                            .expect("recorded lock")
                            .push((method.clone(), req_id_param.clone()));

                        let result = match method.as_str() {
                            "Target.getTargets" => json!({
                                "targetInfos": [{ "targetId": "t-1", "type": "page" }]
                            }),
                            "Target.attachToTarget" => json!({ "sessionId": "s-1" }),
                            "Page.getFrameTree" => json!({
                                "frameTree": { "frame": { "id": "f-1" } }
                            }),
                            "Network.getResponseBody" => match req_id_param.as_deref() {
                                Some("req-search") => json!({
                                    "body": r#"{"status_code":0}"#,
                                    "base64Encoded": false
                                }),
                                Some("req-empty") => json!({
                                    "body": "",
                                    "base64Encoded": false
                                }),
                                _ => json!({
                                    "body": "extra",
                                    "base64Encoded": false
                                }),
                            },
                            _ => json!({}),
                        };
                        let reply = json!({ "id": id, "result": result });
                        sink.send(Message::text(reply.to_string())).await.unwrap();
                    }
                }
            }
        });

        let conn = Arc::new(
            CdpConnection::connect(&format!("ws://{addr}/devtools/browser/dedup"))
                .await
                .expect("connect"),
        );
        let page = CdpPage::attach_or_create(Arc::clone(&conn))
            .await
            .expect("attach");

        // Call enable_network_capture twice with distinct patterns.
        let buf1 = page
            .enable_network_capture(vec!["/aweme/v1/web/discover/search".to_owned()])
            .await
            .expect("first enable");
        let buf2 = page
            .enable_network_capture(vec!["/aweme/v1/web/aweme/post".to_owned()])
            .await
            .expect("second enable");

        let emit_exchange = |tx: &mpsc::Sender<Value>, req_id: &str, url: &str| {
            let tx = tx.clone();
            let req_id = req_id.to_owned();
            let url = url.to_owned();
            async move {
                tx.send(json!({
                    "method": "Network.requestWillBeSent",
                    "sessionId": "s-1",
                    "params": {
                        "requestId": req_id,
                        "type": "XHR",
                        "request": { "url": url, "method": "GET", "headers": {} }
                    }
                }))
                .await
                .unwrap();
                tx.send(json!({
                    "method": "Network.responseReceived",
                    "sessionId": "s-1",
                    "params": {
                        "requestId": req_id,
                        "type": "XHR",
                        "response": {
                            "url": url,
                            "status": 200,
                            "mimeType": "application/json",
                            "headers": { "Content-Type": "application/json" }
                        }
                    }
                }))
                .await
                .unwrap();
                tx.send(json!({
                    "method": "Network.loadingFinished",
                    "sessionId": "s-1",
                    "params": { "requestId": req_id }
                }))
                .await
                .unwrap();
            }
        };

        emit_exchange(
            &event_tx,
            "req-search",
            "https://www.douyin.com/aweme/v1/web/discover/search/?keyword=test",
        )
        .await;
        emit_exchange(
            &event_tx,
            "req-ignored",
            "https://www.douyin.com/static/app.js",
        )
        .await;
        emit_exchange(
            &event_tx,
            "req-empty",
            "https://www.douyin.com/aweme/v1/web/aweme/post/?sec_user_id=u1",
        )
        .await;

        let search_ex = buf1
            .wait_for(Duration::from_secs(2), |ex| {
                ex.request_id == "req-search" && ex.response_body.is_some()
            })
            .await
            .expect("req-search captured");
        assert_eq!(
            search_ex.response_body.as_deref(),
            Some(br#"{"status_code":0}"#.as_slice())
        );

        let empty_ex = buf2
            .wait_for(Duration::from_secs(2), |ex| {
                ex.request_id == "req-empty" && ex.response_body.is_some()
            })
            .await
            .expect("req-empty captured with Some(empty)");
        assert_eq!(empty_ex.response_body.as_deref(), Some(b"".as_slice()));

        // Allow any duplicate tasks (if they existed) time to run before auditing.
        tokio::time::sleep(Duration::from_millis(50)).await;

        let snap = buf2.snapshot();
        assert_eq!(
            snap.len(),
            2,
            "expected exactly 2 captured exchanges: {snap:?}"
        );
        assert!(snap.iter().any(|ex| ex.request_id == "req-search"));
        assert!(snap.iter().any(|ex| ex.request_id == "req-empty"));

        let calls = recorded_methods.lock().expect("recorded lock").clone();
        let network_enables = calls.iter().filter(|(m, _)| m == "Network.enable").count();
        assert_eq!(
            network_enables, 1,
            "Network.enable should only be called once, got {network_enables}"
        );
        let search_body_fetches = calls
            .iter()
            .filter(|(m, id)| m == "Network.getResponseBody" && id.as_deref() == Some("req-search"))
            .count();
        let empty_body_fetches = calls
            .iter()
            .filter(|(m, id)| m == "Network.getResponseBody" && id.as_deref() == Some("req-empty"))
            .count();
        assert_eq!(
            search_body_fetches, 1,
            "duplicate listener fetched req-search body {search_body_fetches} times"
        );
        assert_eq!(
            empty_body_fetches, 1,
            "duplicate listener fetched req-empty body {empty_body_fetches} times"
        );

        // Passing empty url_patterns upgrades to capture-all without spawning another task.
        let _ = page
            .enable_network_capture(Vec::new())
            .await
            .expect("capture all");
        let _ = page
            .enable_network_capture(vec!["/only-something-else".to_owned()])
            .await
            .expect("still capture all");
        emit_exchange(
            &event_tx,
            "req-any",
            "https://www.douyin.com/unmatched/endpoint",
        )
        .await;
        let any_ex = buf2
            .wait_for(Duration::from_secs(2), |ex| {
                ex.request_id == "req-any" && ex.response_body.is_some()
            })
            .await
            .expect("capture-all should capture unmatched endpoint");
        assert_eq!(any_ex.response_body.as_deref(), Some(b"extra".as_slice()));

        page.close().await.expect("close");
    }

    #[test]
    fn ws_ring_buffer_tracks_monotonic_cursor_gaps_and_active_urls() {
        let buf = NetworkCaptureBuffer::new();
        buf.record_ws_created("ws-1", "wss://frontier-im.douyin.com/ws/v2");
        assert_eq!(
            buf.active_ws_urls(),
            vec!["wss://frontier-im.douyin.com/ws/v2".to_owned()]
        );

        for i in 0..(MAX_CAPTURE_WS_FRAMES as u64 + 5) {
            buf.push_ws_frame(CapturedWebSocketFrame {
                request_id: "ws-1".to_owned(),
                url: "wss://frontier-im.douyin.com/ws/v2".to_owned(),
                opcode: 2,
                payload: vec![(i & 0xff) as u8],
                timestamp: "2026-01-01T00:00:00Z".to_owned(),
            });
        }
        // Clearing HTTP exchanges must NOT lose WS frames or reset WS sequence numbers.
        buf.clear();

        let batch = buf.ws_frames_since_checked(0);
        assert!(batch.gap_detected);
        assert_eq!(batch.dropped_frames, 5);
        assert_eq!(batch.oldest_cursor, 5);
        assert_eq!(batch.next_cursor, MAX_CAPTURE_WS_FRAMES as u64 + 5);
        assert_eq!(batch.frames.len(), MAX_CAPTURE_WS_FRAMES);

        // Reading from oldest_cursor onward has no gap.
        let ok_batch = buf.ws_frames_since_checked(batch.oldest_cursor);
        assert!(!ok_batch.gap_detected);

        buf.record_ws_closed("ws-1");
        assert_eq!(buf.active_ws_urls(), Vec::<String>::new());
    }

    #[test]
    fn windows_platform_version_mapping_and_chromium_grease_match_chromium() {
        assert_eq!(windows_build_to_platform_version(26100), "19.0.0");
        assert_eq!(windows_build_to_platform_version(22631), "15.0.0");
        assert_eq!(windows_build_to_platform_version(22000), "14.0.0");
        assert_eq!(windows_build_to_platform_version(19045), "10.0.0");
        assert_eq!(windows_build_to_platform_version(19041), "7.0.0");
        assert_eq!(windows_build_to_platform_version(10240), "");

        // Verified 1:1 against real Chrome 159.0.8154.108 native userAgentData.
        let (brands, full_list) = chromium_greased_brands(
            159,
            "159",
            "159.0.8154.108",
            Some(("Google Chrome", "159", "159.0.8154.108")),
        );
        assert_eq!(
            brands,
            vec![
                json!({ "brand": "Google Chrome", "version": "159" }),
                json!({ "brand": "Not/A)Brand", "version": "8" }),
                json!({ "brand": "Chromium", "version": "159" }),
            ]
        );
        assert_eq!(
            full_list,
            vec![
                json!({ "brand": "Google Chrome", "version": "159.0.8154.108" }),
                json!({ "brand": "Not/A)Brand", "version": "8.0.0.0" }),
                json!({ "brand": "Chromium", "version": "159.0.8154.108" }),
            ]
        );

        let override_payload = build_headless_ua_override(
            "Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 (KHTML, like Gecko) HeadlessChrome/159.0.0.0 Safari/537.36",
            "Chrome/159.0.8154.108",
            Some(crate::chrome::BrowserBrand::Chrome),
        )
        .expect("headless UA must produce override");
        assert_eq!(
            override_payload["userAgent"],
            "Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/159.0.0.0 Safari/537.36"
        );
        assert!(
            override_payload.get("acceptLanguage").is_none(),
            "must omit acceptLanguage to avoid Chromium duplicate ;q=0.9;q=0.9"
        );
        assert_eq!(
            override_payload["userAgentMetadata"]["brands"],
            json!(brands)
        );
        assert_eq!(
            override_payload["userAgentMetadata"]["fullVersionList"],
            json!(full_list)
        );

        // Non-headless UA produces None (zero unnecessary overrides in headed mode).
        assert!(
            build_headless_ua_override(
                "Mozilla/5.0 Chrome/159.0.0.0 Safari/537.36",
                "Chrome/159.0.8154.108",
                Some(crate::chrome::BrowserBrand::Chrome),
            )
            .is_none()
        );

        // Edge headless UA keeps distinct Chromium vs Microsoft Edge full versions in fullVersionList.
        let edge_override = build_headless_ua_override(
            "Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 Chrome/131.0.6778.86 Safari/537.36 HeadlessEdg/131.0.2903.70",
            "Edg/131.0.2903.70",
            Some(crate::chrome::BrowserBrand::Edge),
        )
        .expect("headless Edge override");
        assert_eq!(
            edge_override["userAgentMetadata"]["formFactors"],
            json!(["Desktop"])
        );
        let full_versions = edge_override["userAgentMetadata"]["fullVersionList"]
            .as_array()
            .expect("fullVersionList");
        assert!(
            full_versions
                .iter()
                .any(|b| b["brand"] == "Chromium" && b["version"] == "131.0.6778.86")
        );
        assert!(
            full_versions
                .iter()
                .any(|b| b["brand"] == "Microsoft Edge" && b["version"] == "131.0.2903.70")
        );

        assert_eq!(normalize_macos_platform_version("14.6"), "14.6.0");
        assert_eq!(normalize_macos_platform_version("15"), "15.0.0");
        assert_eq!(
            normalize_linux_platform_version("6.8.0-45-generic"),
            "6.8.0"
        );
        assert_eq!(normalize_linux_platform_version("6.12-arch1"), "6.12.0");
        assert_eq!(normalize_linux_platform_version("6-custom"), "6.0.0");
    }

    #[test]
    fn capture_buffer_compacts_exchanges_preserves_latest_im_init_and_binds_monotonic_ws_seq() {
        use std::sync::atomic::AtomicU64;

        let shared_seq = Arc::new(AtomicU64::new(0));
        let buf1 = NetworkCaptureBuffer::new();
        buf1.bind_ws_sequence_counter(Arc::clone(&shared_seq));

        buf1.upsert(CapturedNetworkExchange {
            request_id: "im-1".into(),
            url: "https://imapi.snssdk.com/v2/message/get_by_user_init?aid=6383".into(),
            method: "POST".into(),
            status: Some(200),
            request_headers: BTreeMap::new(),
            response_headers: BTreeMap::new(),
            request_body: Some(vec![1, 2, 3]),
            response_body: Some(vec![9; 64]),
            resource_type: Some("XHR".into()),
            mime_type: None,
            timestamp: "t0".into(),
        });
        buf1.upsert(CapturedNetworkExchange {
            request_id: "im-2".into(),
            url: "https://imapi.snssdk.com/v2/message/get_by_user_init?aid=6383&retry=1".into(),
            method: "POST".into(),
            status: Some(200),
            request_headers: BTreeMap::new(),
            response_headers: BTreeMap::new(),
            request_body: Some(vec![4, 5, 6]),
            response_body: Some(vec![7; 32]),
            resource_type: Some("XHR".into()),
            mime_type: None,
            timestamp: "t1".into(),
        });

        for idx in 0..(MAX_CAPTURED_EXCHANGES + 32) {
            buf1.upsert(CapturedNetworkExchange {
                request_id: format!("req-{idx}"),
                url: "https://www.douyin.com/aweme/v1/web/comment/list/".into(),
                method: "GET".into(),
                status: Some(200),
                request_headers: BTreeMap::new(),
                response_headers: BTreeMap::new(),
                request_body: None,
                response_body: None,
                resource_type: Some("XHR".into()),
                mime_type: None,
                timestamp: "t2".into(),
            });
        }
        assert!(buf1.len() <= MAX_CAPTURED_EXCHANGES);
        let preserved = buf1
            .find_rev_map(|ex| {
                ex.url
                    .contains("/v2/message/get_by_user_init")
                    .then(|| ex.clone())
            })
            .expect("latest IM_INIT must survive compaction");
        assert_eq!(preserved.request_id, "im-2");
        assert_eq!(preserved.response_body.as_deref(), Some(&[7; 32][..]));

        buf1.record_ws_created("ws-1", "wss://frontier-im.douyin.com/ws/v2");
        for i in 0..3 {
            buf1.push_ws_frame(CapturedWebSocketFrame {
                request_id: "ws-1".into(),
                url: "wss://frontier-im.douyin.com/ws/v2".into(),
                opcode: 2,
                payload: vec![i],
                timestamp: "t".into(),
            });
        }
        let poll1 = buf1.ws_frames_since_checked(0);
        assert_eq!(poll1.next_cursor, 3);
        assert!(!poll1.gap_detected);
        assert_eq!(poll1.dropped_frames, 0);

        // Simulate Chat tab recreation with a fresh NetworkCaptureBuffer sharing `shared_seq`:
        // cursor 3 must NOT look like a prior-session high cursor, and new frames start at seq=3!
        let buf2 = NetworkCaptureBuffer::new();
        buf2.bind_ws_sequence_counter(Arc::clone(&shared_seq));
        buf2.push_ws_frame(CapturedWebSocketFrame {
            request_id: "ws-2".into(),
            url: "wss://frontier-im.douyin.com/ws/v2".into(),
            opcode: 2,
            payload: vec![99],
            timestamp: "t".into(),
        });
        let poll2 = buf2.ws_frames_since_checked(poll1.next_cursor);
        assert_eq!(poll2.frames.len(), 1);
        assert_eq!(poll2.frames[0].0, 3);
        assert_eq!(poll2.next_cursor, 4);
        assert!(!poll2.gap_detected);
        assert_eq!(poll2.dropped_frames, 0);
    }

    #[tokio::test]
    async fn page_attach_never_injects_webdriver_and_runs_url_title_ready_state_in_isolated_world()
    {
        type RecordedCall = (String, Option<i64>, Option<String>);
        let recorded: Arc<Mutex<Vec<RecordedCall>>> = Arc::new(Mutex::new(Vec::new()));
        let rec_clone = Arc::clone(&recorded);
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind");
        let port = listener.local_addr().expect("addr").port();
        let ws_url = format!("ws://127.0.0.1:{port}/devtools/browser/stealth-test");

        tokio::spawn(async move {
            let (stream, _) = listener.accept().await.expect("accept");
            let ws = tokio_tungstenite::accept_async(stream)
                .await
                .expect("handshake");
            let (mut sink, mut reader) = ws.split();
            while let Some(Ok(Message::Text(text))) = reader.next().await {
                let req: Value = serde_json::from_str(&text).expect("json");
                let id = req["id"].as_u64().unwrap();
                let method = req["method"].as_str().unwrap().to_owned();
                let ctx_id = req["params"].get("contextId").and_then(Value::as_i64);
                let expr = req["params"]
                    .get("expression")
                    .and_then(Value::as_str)
                    .map(str::to_owned);
                rec_clone
                    .lock()
                    .expect("lock")
                    .push((method.clone(), ctx_id, expr.clone()));

                let result = match method.as_str() {
                    "Target.attachToTarget" => json!({ "sessionId": "sid-stealth" }),
                    "Page.getFrameTree" => json!({ "frameTree": { "frame": { "id": "f1" } } }),
                    "Browser.getVersion" => json!({
                        "product": "Chrome/135.0.0.0",
                        "userAgent": "Mozilla/5.0 Chrome/135.0.0.0 Safari/537.36"
                    }),
                    "Page.createIsolatedWorld" => json!({ "executionContextId": 99 }),
                    "Runtime.evaluate" => match expr.as_deref() {
                        Some("window.location.href") => {
                            json!({ "result": { "type": "string", "value": "https://www.douyin.com/chat" } })
                        }
                        Some("document.title") => {
                            json!({ "result": { "type": "string", "value": "抖音" } })
                        }
                        Some("document.readyState") => {
                            json!({ "result": { "type": "string", "value": "complete" } })
                        }
                        _ => json!({ "result": { "type": "string", "value": "ok" } }),
                    },
                    _ => json!({}),
                };
                let reply = json!({ "id": id, "result": result });
                sink.send(Message::text(reply.to_string())).await.unwrap();
            }
        });

        let conn = Arc::new(CdpConnection::connect(&ws_url).await.expect("connect"));
        let page = CdpPage::attach(conn, "t1".into()).await.expect("attach");
        assert_eq!(
            page.current_url().await.unwrap(),
            "https://www.douyin.com/chat"
        );
        assert_eq!(page.title().await.unwrap(), "抖音");
        page.wait_for_load(LoadWait::Load, Duration::from_secs(2))
            .await
            .unwrap();
        page.close().await.unwrap();

        let calls = recorded.lock().expect("lock");
        assert!(
            !calls
                .iter()
                .any(|(m, _, _)| m == "Page.addScriptToEvaluateOnNewDocument"),
            "must NOT inject navigator.webdriver via addScriptToEvaluateOnNewDocument"
        );
        assert!(
            !calls
                .iter()
                .any(|(m, _, _)| m == "Emulation.setUserAgentOverride"),
            "must NOT override UA when Browser.getVersion has no HeadlessChrome/"
        );
        for (method, ctx_id, expr) in calls.iter() {
            if method == "Runtime.evaluate" {
                assert_eq!(
                    *ctx_id,
                    Some(99),
                    "Runtime.evaluate for {expr:?} must run in isolated world (contextId=99)"
                );
            }
        }
    }

    #[test]
    fn capture_buffer_deduplicates_caps_and_clears_active_ws_urls() {
        let buf = NetworkCaptureBuffer::new();
        for i in 0..80 {
            buf.record_ws_created(
                format!("req-{i}"),
                "wss://frontier-im.douyin.com/ws/v2?aid=6383",
            );
        }
        // Duplicate URLs must collapse to a single entry in active_ws_urls().
        assert_eq!(
            buf.active_ws_urls(),
            vec!["wss://frontier-im.douyin.com/ws/v2?aid=6383".to_owned()]
        );
        // Distinct URLs must remain bounded by MAX_ACTIVE_WS_URLS.
        buf.clear_ws_connections();
        assert_eq!(buf.active_ws_urls(), Vec::<String>::new());
        for i in 0..(MAX_ACTIVE_WS_URLS + 10) {
            buf.record_ws_created(
                format!("u-{i}"),
                format!("wss://frontier-im.douyin.com/ws/v2?n={i}"),
            );
        }
        assert!(buf.active_ws_urls().len() <= MAX_ACTIVE_WS_URLS);
        buf.record_ws_closed(&format!("u-{}", MAX_ACTIVE_WS_URLS + 9));
        assert!(buf.active_ws_urls().len() < MAX_ACTIVE_WS_URLS);
    }

    #[tokio::test]
    async fn page_marks_closed_on_command_timeout_and_target_crashed_and_probes_browser() {
        let hang_version = Arc::new(AtomicBool::new(false));
        let hang_version_srv = Arc::clone(&hang_version);
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind");
        let port = listener.local_addr().expect("addr").port();
        let ws_url = format!("ws://127.0.0.1:{port}/devtools/browser/hang-test");

        tokio::spawn(async move {
            let (stream, _) = listener.accept().await.expect("accept");
            let ws = tokio_tungstenite::accept_async(stream)
                .await
                .expect("handshake");
            let (mut sink, mut reader) = ws.split();
            let mut next_sid = 1u64;
            while let Some(Ok(Message::Text(text))) = reader.next().await {
                let req: Value = serde_json::from_str(&text).expect("json");
                let id = req["id"].as_u64().unwrap();
                let method = req["method"].as_str().unwrap().to_owned();
                if method == "Runtime.evaluate"
                    && req["params"]["expression"]
                        .as_str()
                        .is_some_and(|e| e.contains("__hang__"))
                {
                    // Intentionally never reply to trigger CDP_COMMAND_TIMEOUT.
                    continue;
                }
                if method == "Browser.getVersion" && hang_version_srv.load(Ordering::SeqCst) {
                    continue;
                }
                if method == "Page.triggerCrashEvent" {
                    let sid = req["sessionId"].as_str().unwrap().to_owned();
                    let ev = json!({
                        "method": "Inspector.targetCrashed",
                        "params": {},
                        "sessionId": sid,
                    });
                    let _ = sink.send(Message::text(ev.to_string())).await;
                    let reply = json!({ "id": id, "result": {} });
                    let _ = sink.send(Message::text(reply.to_string())).await;
                    continue;
                }
                let result = match method.as_str() {
                    "Target.attachToTarget" => {
                        let sid = format!("sid-{next_sid}");
                        next_sid += 1;
                        json!({ "sessionId": sid })
                    }
                    "Page.getFrameTree" => json!({ "frameTree": { "frame": { "id": "f1" } } }),
                    "Browser.getVersion" => json!({
                        "product": "Chrome/135.0.0.0",
                        "userAgent": "Mozilla/5.0 Chrome/135.0.0.0 Safari/537.36"
                    }),
                    _ => json!({}),
                };
                let reply = json!({ "id": id, "result": result });
                let _ = sink.send(Message::text(reply.to_string())).await;
            }
        });

        let conn = Arc::new(CdpConnection::connect(&ws_url).await.expect("connect"));
        assert!(conn.probe_responsive(Duration::from_millis(500)).await);

        // 1. Page command timeout immediately marks that page closed while conn stays healthy.
        let page1 = CdpPage::attach(Arc::clone(&conn), "t1".into())
            .await
            .expect("attach t1");
        assert!(!page1.is_closed());
        let err = page1
            .send_with_timeout(
                "Runtime.evaluate",
                json!({ "expression": "__hang__" }),
                Duration::from_millis(80),
            )
            .await
            .expect_err("hung eval must time out");
        assert_eq!(err.code, "CDP_COMMAND_TIMEOUT");
        assert!(
            page1.is_closed(),
            "CDP_COMMAND_TIMEOUT must mark hung page closed immediately"
        );
        assert!(
            conn.probe_responsive(Duration::from_millis(500)).await,
            "browser-level CDP stays responsive when only one tab hung"
        );

        // 2. Inspector.targetCrashed marks page closed immediately.
        let page2 = CdpPage::attach(Arc::clone(&conn), "t2".into())
            .await
            .expect("attach t2");
        assert!(!page2.is_closed());
        page2
            .send("Page.triggerCrashEvent", json!({}))
            .await
            .expect("trigger crash");
        let deadline = Instant::now() + Duration::from_secs(2);
        while !page2.is_closed() && Instant::now() < deadline {
            tokio::time::sleep(Duration::from_millis(15)).await;
        }
        assert!(
            page2.is_closed(),
            "Inspector.targetCrashed must mark page closed"
        );

        // 3. Browser-level hang is detected by probe_responsive().
        hang_version.store(true, Ordering::SeqCst);
        assert!(
            !conn.probe_responsive(Duration::from_millis(80)).await,
            "probe_responsive must return false when Browser.getVersion hangs"
        );
        conn.close();
    }
}
