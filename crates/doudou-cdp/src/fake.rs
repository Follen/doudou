//! Deterministic in-memory fakes ([`FakeCdpPage`] and [`FakeBrowserSession`]) for testing
//! without launching Chrome.

use std::collections::{BTreeMap, VecDeque};
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use async_trait::async_trait;
use doudou_core::{DoudouError, ProfilePaths, Result};
use serde_json::{Value, json};

use crate::cdp::{
    AxNode, CapturedNetworkExchange, CdpPageOps, Cookie, EvalWorld, FetchRequest, FetchResponse,
    KeyEventSpec, LoadWait, MediaBlockMode, MouseButton, NetworkCaptureBuffer,
};
use crate::session::{
    AuthPolicy, ChromeSession, DomainPageFactory, LoginClassification, NavigationResult,
    SessionMode, TabDomain,
};

/// Recorded JavaScript evaluation call made against [`FakeCdpPage`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RecordedEval {
    /// Evaluated JS expression.
    pub expression: String,
    /// Target execution world (`Main` or `Isolated`).
    pub world: EvalWorld,
}

/// Recorded mouse click call made against [`FakeCdpPage`].
#[derive(Debug, Clone, PartialEq)]
pub struct RecordedClick {
    /// Viewport X coordinate.
    pub x: f64,
    /// Viewport Y coordinate.
    pub y: f64,
    /// Mouse button.
    pub button: MouseButton,
    /// Click count.
    pub click_count: u32,
}

/// Recorded mouse wheel call made against [`FakeCdpPage`].
#[derive(Debug, Clone, PartialEq)]
pub struct RecordedWheel {
    /// Viewport X coordinate.
    pub x: f64,
    /// Viewport Y coordinate.
    pub y: f64,
    /// Horizontal scroll delta.
    pub delta_x: f64,
    /// Vertical scroll delta.
    pub delta_y: f64,
}

/// Recorded file upload made against [`FakeCdpPage`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RecordedFileUpload {
    /// Target CSS selector.
    pub css_selector: String,
    /// Uploaded local file paths.
    pub files: Vec<PathBuf>,
}

/// Files assigned to a backend DOM node in a fake page.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RecordedNodeFileUpload {
    pub backend_dom_node_id: i64,
    pub files: Vec<PathBuf>,
}

#[derive(Debug)]
struct FakePageState {
    url: String,
    title: String,
    ax_tree: Vec<AxNode>,
    content_centers: BTreeMap<i64, (f64, f64)>,
    cookies: Vec<Cookie>,
    screenshot_png: Vec<u8>,
    blocked_media_requests: usize,
    eval_rules: Vec<(String, VecDeque<Value>)>,
    eval_fallback: Value,
    fetch_rules: Vec<(String, VecDeque<Result<FetchResponse>>)>,
    navigations: Vec<String>,
    evaluations: Vec<RecordedEval>,
    fetches: Vec<FetchRequest>,
    clicks: Vec<RecordedClick>,
    mouse_moves: Vec<(f64, f64)>,
    mouse_wheels: Vec<RecordedWheel>,
    inserted_texts: Vec<String>,
    dispatched_keys: Vec<KeyEventSpec>,
    uploaded_files: Vec<RecordedFileUpload>,
    node_file_uploads: Vec<RecordedNodeFileUpload>,
    media_abort_modes: Vec<MediaBlockMode>,
    network_capture_patterns: Vec<Vec<String>>,
    current_url_error: Option<DoudouError>,
    closed: bool,
}

impl Default for FakePageState {
    fn default() -> Self {
        Self {
            url: "about:blank".to_owned(),
            title: "Fake Chrome".to_owned(),
            ax_tree: Vec::new(),
            content_centers: BTreeMap::new(),
            cookies: Vec::new(),
            screenshot_png: b"\x89PNG\r\n\x1a\nFAKE".to_vec(),
            blocked_media_requests: 0,
            eval_rules: Vec::new(),
            eval_fallback: Value::Null,
            fetch_rules: Vec::new(),
            navigations: Vec::new(),
            evaluations: Vec::new(),
            fetches: Vec::new(),
            clicks: Vec::new(),
            mouse_moves: Vec::new(),
            mouse_wheels: Vec::new(),
            inserted_texts: Vec::new(),
            dispatched_keys: Vec::new(),
            uploaded_files: Vec::new(),
            node_file_uploads: Vec::new(),
            media_abort_modes: Vec::new(),
            network_capture_patterns: Vec::new(),
            current_url_error: None,
            closed: false,
        }
    }
}

/// Deterministic fake implementing [`CdpPageOps`] with scripted responses and call recording.
#[derive(Debug, Clone)]
pub struct FakeCdpPage {
    state: Arc<Mutex<FakePageState>>,
    capture_buffer: NetworkCaptureBuffer,
}

impl Default for FakeCdpPage {
    fn default() -> Self {
        Self::new()
    }
}

impl FakeCdpPage {
    /// Create a fresh [`FakeCdpPage`] at `about:blank`.
    pub fn new() -> Self {
        Self {
            state: Arc::new(Mutex::new(FakePageState::default())),
            capture_buffer: NetworkCaptureBuffer::new(),
        }
    }

    /// Set the current URL directly.
    pub fn set_url(&self, url: impl Into<String>) {
        self.state.lock().expect("fake page lock poisoned").url = url.into();
    }

    /// Force `current_url()` to return an error (e.g. `CDP_COMMAND_TIMEOUT`) to simulate a hung tab.
    pub fn set_current_url_error(&self, err: Option<DoudouError>) {
        self.state
            .lock()
            .expect("fake page lock poisoned")
            .current_url_error = err;
    }

    /// Set the current document title.
    pub fn set_title(&self, title: impl Into<String>) {
        self.state.lock().expect("fake page lock poisoned").title = title.into();
    }

    /// Replace the document's accessibility snapshot.
    pub fn set_ax_tree(&self, nodes: Vec<AxNode>) {
        self.state.lock().expect("fake page lock poisoned").ax_tree = nodes;
    }

    /// Give a backend DOM node a clickable center in viewport coordinates.
    pub fn set_content_quad_center(&self, backend_dom_node_id: i64, center: (f64, f64)) {
        self.state
            .lock()
            .expect("fake page lock poisoned")
            .content_centers
            .insert(backend_dom_node_id, center);
    }

    /// Replace the stored cookie jar.
    pub fn set_cookies(&self, cookies: Vec<Cookie>) {
        self.state.lock().expect("fake page lock poisoned").cookies = cookies;
    }

    /// Set the PNG bytes returned by `screenshot_png`.
    pub fn set_screenshot_png(&self, png: Vec<u8>) {
        self.state
            .lock()
            .expect("fake page lock poisoned")
            .screenshot_png = png;
    }

    /// Set the fallback JSON value returned by `eval_json` when no substring rule matches.
    pub fn set_eval_fallback(&self, value: Value) {
        self.state
            .lock()
            .expect("fake page lock poisoned")
            .eval_fallback = value;
    }

    /// Enqueue a scripted `eval_json` return value for any expression containing `expr_substring`.
    ///
    /// When the queue has a single remaining value, it repeats on subsequent calls; push multiple
    /// values to script state transitions (e.g. verification modal present -> cleared).
    pub fn push_eval_result(&self, expr_substring: impl Into<String>, value: Value) {
        let key = expr_substring.into();
        let mut guard = self.state.lock().expect("fake page lock poisoned");
        if let Some((_, queue)) = guard.eval_rules.iter_mut().find(|(k, _)| k == &key) {
            queue.push_back(value);
        } else {
            let mut queue = VecDeque::new();
            queue.push_back(value);
            guard.eval_rules.push((key, queue));
        }
    }

    /// Enqueue a scripted `fetch_in_page` outcome for any request URL containing `url_substring`.
    pub fn push_fetch_result(
        &self,
        url_substring: impl Into<String>,
        outcome: Result<FetchResponse>,
    ) {
        let key = url_substring.into();
        let mut guard = self.state.lock().expect("fake page lock poisoned");
        if let Some((_, queue)) = guard.fetch_rules.iter_mut().find(|(k, _)| k == &key) {
            queue.push_back(outcome);
        } else {
            let mut queue = VecDeque::new();
            queue.push_back(outcome);
            guard.fetch_rules.push((key, queue));
        }
    }

    /// Insert a synthetic captured network exchange into the page's capture buffer.
    pub fn push_captured_exchange(&self, exchange: CapturedNetworkExchange) {
        self.capture_buffer.upsert(exchange);
    }

    /// Set the simulated blocked media request count.
    pub fn set_blocked_media_requests(&self, count: usize) {
        self.state
            .lock()
            .expect("fake page lock poisoned")
            .blocked_media_requests = count;
    }

    /// Return all URLs passed to `goto`.
    pub fn navigations(&self) -> Vec<String> {
        self.state
            .lock()
            .expect("fake page lock poisoned")
            .navigations
            .clone()
    }

    /// Return all recorded JavaScript evaluations.
    pub fn evaluations(&self) -> Vec<RecordedEval> {
        self.state
            .lock()
            .expect("fake page lock poisoned")
            .evaluations
            .clone()
    }

    /// Return all recorded in-page fetch requests.
    pub fn fetches(&self) -> Vec<FetchRequest> {
        self.state
            .lock()
            .expect("fake page lock poisoned")
            .fetches
            .clone()
    }

    /// Return all recorded clicks.
    pub fn clicks(&self) -> Vec<RecordedClick> {
        self.state
            .lock()
            .expect("fake page lock poisoned")
            .clicks
            .clone()
    }

    /// Return all recorded mouse moves.
    pub fn mouse_moves(&self) -> Vec<(f64, f64)> {
        self.state
            .lock()
            .expect("fake page lock poisoned")
            .mouse_moves
            .clone()
    }

    /// Return all recorded mouse wheel scrolls.
    pub fn mouse_wheels(&self) -> Vec<RecordedWheel> {
        self.state
            .lock()
            .expect("fake page lock poisoned")
            .mouse_wheels
            .clone()
    }

    /// Return all recorded `insert_text` payloads.
    pub fn inserted_texts(&self) -> Vec<String> {
        self.state
            .lock()
            .expect("fake page lock poisoned")
            .inserted_texts
            .clone()
    }

    /// Return all recorded keyboard events.
    pub fn dispatched_keys(&self) -> Vec<KeyEventSpec> {
        self.state
            .lock()
            .expect("fake page lock poisoned")
            .dispatched_keys
            .clone()
    }

    /// Return all recorded file uploads.
    pub fn uploaded_files(&self) -> Vec<RecordedFileUpload> {
        self.state
            .lock()
            .expect("fake page lock poisoned")
            .uploaded_files
            .clone()
    }

    /// Return the file assignments made by backend DOM node ID.
    pub fn node_file_uploads(&self) -> Vec<RecordedNodeFileUpload> {
        self.state
            .lock()
            .expect("fake page lock poisoned")
            .node_file_uploads
            .clone()
    }

    /// Return all configured media abort modes.
    pub fn media_abort_modes(&self) -> Vec<MediaBlockMode> {
        self.state
            .lock()
            .expect("fake page lock poisoned")
            .media_abort_modes
            .clone()
    }

    /// Return all configured network capture pattern lists.
    pub fn network_capture_patterns(&self) -> Vec<Vec<String>> {
        self.state
            .lock()
            .expect("fake page lock poisoned")
            .network_capture_patterns
            .clone()
    }

    /// Return whether `close()` has been called.
    pub fn is_closed(&self) -> bool {
        self.state.lock().expect("fake page lock poisoned").closed
    }
}

#[async_trait]
impl CdpPageOps for FakeCdpPage {
    async fn ax_tree(&self) -> Result<Vec<AxNode>> {
        Ok(self
            .state
            .lock()
            .expect("fake page lock poisoned")
            .ax_tree
            .clone())
    }

    async fn content_quad_center(&self, backend_dom_node_id: i64) -> Result<Option<(f64, f64)>> {
        Ok(self
            .state
            .lock()
            .expect("fake page lock poisoned")
            .content_centers
            .get(&backend_dom_node_id)
            .copied())
    }

    async fn set_file_input_files_by_backend_node(
        &self,
        backend_dom_node_id: i64,
        files: &[PathBuf],
    ) -> Result<()> {
        self.state
            .lock()
            .expect("fake page lock poisoned")
            .node_file_uploads
            .push(RecordedNodeFileUpload {
                backend_dom_node_id,
                files: files.to_vec(),
            });
        Ok(())
    }

    async fn goto(&self, url: &str, _wait: LoadWait, _timeout: Duration) -> Result<String> {
        let mut guard = self.state.lock().expect("fake page lock poisoned");
        url.clone_into(&mut guard.url);
        guard.navigations.push(url.to_owned());
        Ok(guard.url.clone())
    }

    async fn wait_for_load(&self, _wait: LoadWait, _timeout: Duration) -> Result<()> {
        Ok(())
    }

    async fn current_url(&self) -> Result<String> {
        let guard = self.state.lock().expect("fake page lock poisoned");
        if let Some(ref err) = guard.current_url_error {
            return Err(err.clone());
        }
        Ok(guard.url.clone())
    }

    async fn title(&self) -> Result<String> {
        Ok(self
            .state
            .lock()
            .expect("fake page lock poisoned")
            .title
            .clone())
    }

    async fn eval_json(&self, expression: &str, world: EvalWorld) -> Result<Value> {
        let mut guard = self.state.lock().expect("fake page lock poisoned");
        guard.evaluations.push(RecordedEval {
            expression: expression.to_owned(),
            world,
        });
        for (pattern, queue) in &mut guard.eval_rules {
            if expression.contains(pattern.as_str()) {
                if queue.len() > 1 {
                    if let Some(val) = queue.pop_front() {
                        return Ok(val);
                    }
                } else if let Some(val) = queue.front() {
                    return Ok(val.clone());
                }
            }
        }
        Ok(guard.eval_fallback.clone())
    }

    async fn fetch_in_page(&self, request: &FetchRequest) -> Result<FetchResponse> {
        let mut guard = self.state.lock().expect("fake page lock poisoned");
        guard.fetches.push(request.clone());
        for (pattern, queue) in &mut guard.fetch_rules {
            if request.url.contains(pattern.as_str()) {
                if queue.len() > 1 {
                    if let Some(outcome) = queue.pop_front() {
                        return outcome;
                    }
                } else if let Some(outcome) = queue.front() {
                    return outcome.clone();
                }
            }
        }
        Err(DoudouError::new(
            "FAKE_FETCH_UNMATCHED",
            format!("No fake fetch response registered for URL: {}", request.url),
        ))
    }

    async fn cookies(&self, urls: &[&str]) -> Result<Vec<Cookie>> {
        let guard = self.state.lock().expect("fake page lock poisoned");
        if urls.is_empty() {
            return Ok(guard.cookies.clone());
        }
        let filtered = guard
            .cookies
            .iter()
            .filter(|cookie| {
                let domain = cookie.domain.trim_start_matches('.');
                urls.iter().any(|u| u.contains(domain))
            })
            .cloned()
            .collect();
        Ok(filtered)
    }

    async fn set_cookies(&self, cookies: &[Cookie]) -> Result<()> {
        let mut guard = self.state.lock().expect("fake page lock poisoned");
        for incoming in cookies {
            guard.cookies.retain(|existing| {
                !(existing.name == incoming.name
                    && existing.domain.eq_ignore_ascii_case(&incoming.domain)
                    && existing.path == incoming.path)
            });
            guard.cookies.push(incoming.clone());
        }
        Ok(())
    }

    async fn delete_cookie(&self, name: &str, domain: &str, path: &str) -> Result<()> {
        let mut guard = self.state.lock().expect("fake page lock poisoned");
        guard.cookies.retain(|existing| {
            !(existing.name == name
                && existing.domain.eq_ignore_ascii_case(domain)
                && existing.path == path)
        });
        Ok(())
    }

    async fn click_xy(&self, x: f64, y: f64, button: MouseButton, click_count: u32) -> Result<()> {
        self.state
            .lock()
            .expect("fake page lock poisoned")
            .clicks
            .push(RecordedClick {
                x,
                y,
                button,
                click_count,
            });
        Ok(())
    }

    async fn mouse_move(&self, x: f64, y: f64) -> Result<()> {
        self.state
            .lock()
            .expect("fake page lock poisoned")
            .mouse_moves
            .push((x, y));
        Ok(())
    }

    async fn mouse_wheel(&self, x: f64, y: f64, delta_x: f64, delta_y: f64) -> Result<()> {
        self.state
            .lock()
            .expect("fake page lock poisoned")
            .mouse_wheels
            .push(RecordedWheel {
                x,
                y,
                delta_x,
                delta_y,
            });
        Ok(())
    }

    async fn insert_text(&self, text: &str) -> Result<()> {
        self.state
            .lock()
            .expect("fake page lock poisoned")
            .inserted_texts
            .push(text.to_owned());
        Ok(())
    }

    async fn dispatch_key(&self, spec: &KeyEventSpec) -> Result<()> {
        self.state
            .lock()
            .expect("fake page lock poisoned")
            .dispatched_keys
            .push(spec.clone());
        Ok(())
    }

    async fn set_file_input_files(&self, css_selector: &str, files: &[PathBuf]) -> Result<()> {
        self.state
            .lock()
            .expect("fake page lock poisoned")
            .uploaded_files
            .push(RecordedFileUpload {
                css_selector: css_selector.to_owned(),
                files: files.to_vec(),
            });
        Ok(())
    }

    async fn screenshot_png(&self) -> Result<Vec<u8>> {
        Ok(self
            .state
            .lock()
            .expect("fake page lock poisoned")
            .screenshot_png
            .clone())
    }

    async fn enable_network_capture(
        &self,
        url_patterns: Vec<String>,
    ) -> Result<NetworkCaptureBuffer> {
        self.state
            .lock()
            .expect("fake page lock poisoned")
            .network_capture_patterns
            .push(url_patterns);
        Ok(self.capture_buffer.clone())
    }

    async fn enable_media_abort(&self, mode: MediaBlockMode) -> Result<()> {
        self.state
            .lock()
            .expect("fake page lock poisoned")
            .media_abort_modes
            .push(mode);
        Ok(())
    }

    fn blocked_media_requests(&self) -> usize {
        self.state
            .lock()
            .expect("fake page lock poisoned")
            .blocked_media_requests
    }

    fn capture_buffer(&self) -> NetworkCaptureBuffer {
        self.capture_buffer.clone()
    }

    fn is_closed(&self) -> bool {
        self.state.lock().expect("fake page lock poisoned").closed
    }

    fn mark_closed(&self) {
        self.state.lock().expect("fake page lock poisoned").closed = true;
        self.capture_buffer.wake_waiters();
    }

    async fn close(&self) -> Result<()> {
        self.state.lock().expect("fake page lock poisoned").closed = true;
        self.capture_buffer.wake_waiters();
        Ok(())
    }
}

/// Deterministic fake session wrapping a [`FakeCdpPage`] and [`ChromeSession`] for tests.
#[derive(Debug)]
pub struct FakeBrowserSession {
    page: Arc<FakeCdpPage>,
    session: ChromeSession,
}

impl FakeBrowserSession {
    /// Construct a fake browser session for `paths` with an authenticated default state.
    pub fn authenticated(paths: ProfilePaths) -> Self {
        let page = Arc::new(FakeCdpPage::new());
        page.set_url("https://www.douyin.com/chat");
        page.set_cookies(vec![Cookie {
            name: "sessionid".to_owned(),
            value: "fake-session-token".to_owned(),
            domain: ".douyin.com".to_owned(),
            path: "/".to_owned(),
            expires: -1.0,
            http_only: true,
            secure: true,
            same_site: Some("Lax".to_owned()),
        }]);
        page.push_eval_result("conversation-item", json!(true));
        page.push_eval_result("second-verify-mask", Value::Null);
        page.push_captured_exchange(CapturedNetworkExchange {
            request_id: "fake-init-1".to_owned(),
            url: "https://imapi.douyin.com/v1/message/get_message_by_init".to_owned(),
            method: "POST".to_owned(),
            status: Some(200),
            mime_type: Some("application/x-protobuf".to_owned()),
            request_headers: BTreeMap::new(),
            response_headers: BTreeMap::new(),
            request_body: Some(b"\x08\x01".to_vec()),
            response_body: Some(b"\x08\x02\x12\x02ok".to_vec()),
            resource_type: Some("Fetch".to_owned()),
            timestamp: doudou_core::utc_now(),
        });
        Self::from_page(paths, page)
    }

    /// Construct a fake browser session backed by a custom [`FakeCdpPage`].
    pub fn from_page(paths: ProfilePaths, page: Arc<FakeCdpPage>) -> Self {
        let page_dyn: Arc<dyn CdpPageOps> = Arc::clone(&page) as Arc<dyn CdpPageOps>;
        let session = ChromeSession::with_page(paths, page_dyn, SessionMode::Fake);
        Self { page, session }
    }

    /// Access the underlying [`FakeCdpPage`] to script responses or inspect recorded calls.
    pub fn fake_page(&self) -> &Arc<FakeCdpPage> {
        &self.page
    }

    /// Access the underlying [`ChromeSession`].
    pub fn session(&self) -> &ChromeSession {
        &self.session
    }

    /// Mutably access the underlying [`ChromeSession`].
    pub fn session_mut(&mut self) -> &mut ChromeSession {
        &mut self.session
    }

    /// Consume this wrapper and return the inner [`ChromeSession`].
    pub fn into_chrome_session(self) -> ChromeSession {
        self.session
    }

    /// Convenience delegate to [`ChromeSession::navigate_douyin`].
    pub async fn navigate_douyin(&mut self, route_or_url: &str) -> Result<NavigationResult> {
        self.session.navigate_douyin(route_or_url).await
    }

    /// Convenience delegate to [`ChromeSession::ensure_authenticated`].
    pub async fn ensure_authenticated(
        &mut self,
        policy: AuthPolicy,
    ) -> Result<LoginClassification> {
        self.session.ensure_authenticated(policy).await
    }

    /// Convenience delegate to [`ChromeSession::page_fetch`].
    pub async fn page_fetch(&mut self, request: &FetchRequest) -> Result<FetchResponse> {
        self.session.page_fetch(request).await
    }
}

fn configure_authenticated_fake_page(page: &FakeCdpPage, domain: TabDomain) {
    page.set_cookies(vec![Cookie {
        name: "sessionid".to_owned(),
        value: "fake-session-token".to_owned(),
        domain: ".douyin.com".to_owned(),
        path: "/".to_owned(),
        expires: -1.0,
        http_only: true,
        secure: true,
        same_site: Some("Lax".to_owned()),
    }]);
    page.push_eval_result("second-verify-mask", Value::Null);
    if domain == TabDomain::Chat {
        page.set_url("https://www.douyin.com/chat");
        page.push_eval_result("conversation-item", json!(true));
        page.push_captured_exchange(CapturedNetworkExchange {
            request_id: "fake-init-1".to_owned(),
            url: "https://imapi.douyin.com/v1/message/get_message_by_init".to_owned(),
            method: "POST".to_owned(),
            status: Some(200),
            mime_type: Some("application/x-protobuf".to_owned()),
            request_headers: BTreeMap::new(),
            response_headers: BTreeMap::new(),
            request_body: Some(b"\x08\x01".to_vec()),
            response_body: Some(b"\x08\x02\x12\x02ok".to_vec()),
            resource_type: Some("Fetch".to_owned()),
            timestamp: doudou_core::utc_now(),
        });
    }
}

/// Multi-tab deterministic fake session giving each [`TabDomain`] (`Chat`, `Creator`, `Web`)
/// its own isolated [`FakeCdpPage`] and [`NetworkCaptureBuffer`], with automatic dead-tab
/// recreation when a domain page is closed.
#[derive(Debug)]
pub struct MultiTabFakeSession {
    pages: Arc<Mutex<BTreeMap<TabDomain, Arc<FakeCdpPage>>>>,
    recreation_counts: Arc<Mutex<BTreeMap<TabDomain, usize>>>,
    session: ChromeSession,
}

impl MultiTabFakeSession {
    /// Construct an authenticated multi-tab fake session where `Chat`, `Creator`, and `Web`
    /// each own an independent [`FakeCdpPage`].
    pub fn authenticated(paths: ProfilePaths) -> Self {
        let mut initial_pages = BTreeMap::new();
        for domain in TabDomain::ALL {
            let page = Arc::new(FakeCdpPage::new());
            configure_authenticated_fake_page(&page, domain);
            initial_pages.insert(domain, page);
        }
        let pages = Arc::new(Mutex::new(initial_pages));
        let recreation_counts = Arc::new(Mutex::new(BTreeMap::new()));
        let pages_for_factory = Arc::clone(&pages);
        let counts_for_factory = Arc::clone(&recreation_counts);
        let factory: DomainPageFactory = Arc::new(move |domain| {
            let mut guard = pages_for_factory
                .lock()
                .expect("multi-tab fake pages lock poisoned");
            if let Some(existing) = guard.get(&domain)
                && !existing.is_closed()
            {
                let dyn_page: Arc<dyn CdpPageOps> = Arc::clone(existing) as Arc<dyn CdpPageOps>;
                return dyn_page;
            }
            let fresh = Arc::new(FakeCdpPage::new());
            configure_authenticated_fake_page(&fresh, domain);
            guard.insert(domain, Arc::clone(&fresh));
            *counts_for_factory
                .lock()
                .expect("recreation counts lock poisoned")
                .entry(domain)
                .or_insert(0) += 1;
            fresh as Arc<dyn CdpPageOps>
        });
        let session = ChromeSession::with_domain_page_factory(paths, factory, SessionMode::Fake);
        Self {
            pages,
            recreation_counts,
            session,
        }
    }

    /// Return the current [`FakeCdpPage`] assigned to `domain`.
    pub fn domain_page(&self, domain: TabDomain) -> Arc<FakeCdpPage> {
        Arc::clone(
            self.pages
                .lock()
                .expect("multi-tab fake pages lock poisoned")
                .get(&domain)
                .expect("all TabDomains pre-allocated"),
        )
    }

    /// Return the dedicated [`TabDomain::Chat`] fake page.
    pub fn chat_page(&self) -> Arc<FakeCdpPage> {
        self.domain_page(TabDomain::Chat)
    }

    /// Return the dedicated [`TabDomain::Creator`] fake page.
    pub fn creator_page(&self) -> Arc<FakeCdpPage> {
        self.domain_page(TabDomain::Creator)
    }

    /// Return the dedicated [`TabDomain::Web`] fake page.
    pub fn web_page(&self) -> Arc<FakeCdpPage> {
        self.domain_page(TabDomain::Web)
    }

    /// Return how many times `domain`'s tab was recreated after being closed.
    pub fn recreation_count(&self, domain: TabDomain) -> usize {
        self.recreation_counts
            .lock()
            .expect("recreation counts lock poisoned")
            .get(&domain)
            .copied()
            .unwrap_or(0)
    }

    /// Access the underlying [`ChromeSession`].
    pub fn session(&self) -> &ChromeSession {
        &self.session
    }

    /// Consume this wrapper and return the inner [`ChromeSession`].
    pub fn into_chrome_session(self) -> ChromeSession {
        self.session
    }
}

#[cfg(test)]
mod tests {
    use doudou_core::profile_paths;
    use tempfile::TempDir;

    use super::*;
    use crate::session::{LoginStatus, VerificationKind};

    fn test_paths() -> (TempDir, ProfilePaths) {
        let dir = TempDir::new().expect("tempdir");
        let paths = profile_paths(&dir.path().join("home"), &dir.path().join("proj"), "work")
            .expect("profile paths");
        (dir, paths)
    }

    #[tokio::test]
    async fn fake_cdp_page_records_all_interactions_and_serves_scripted_outputs() {
        let page = FakeCdpPage::new();
        page.push_eval_result("1 + 1", json!(2));
        page.push_fetch_result(
            "/aweme/v1/web/im",
            Ok(FetchResponse {
                status: 200,
                ok: true,
                headers: BTreeMap::new(),
                body_text: Some("{\"ok\":true}".to_owned()),
                body_base64: None,
            }),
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
        assert_eq!(page.navigations(), vec!["https://www.douyin.com/chat"]);

        let val = page
            .eval_json("1 + 1", EvalWorld::Isolated)
            .await
            .expect("eval");
        assert_eq!(val, json!(2));
        assert_eq!(page.evaluations()[0].world, EvalWorld::Isolated);

        let resp = page
            .fetch_in_page(&FetchRequest::get_text(
                "https://www.douyin.com/aweme/v1/web/im",
            ))
            .await
            .expect("fetch");
        assert_eq!(resp.status, 200);
        assert_eq!(page.fetches().len(), 1);

        page.click_xy(12.5, 34.5, MouseButton::Right, 1)
            .await
            .expect("click");
        page.mouse_move(10.0, 20.0).await.expect("move");
        page.mouse_wheel(10.0, 20.0, 0.0, 300.0)
            .await
            .expect("wheel");
        page.insert_text("你好").await.expect("insert_text");
        page.dispatch_key(&KeyEventSpec::named("Enter"))
            .await
            .expect("key");
        page.set_file_input_files("input[type=file]", &[PathBuf::from("a.png")])
            .await
            .expect("files");
        page.enable_media_abort(MediaBlockMode::HeavyAssets)
            .await
            .expect("media abort");
        let _ = page
            .enable_network_capture(vec!["/v1/message".to_owned()])
            .await
            .expect("capture");

        assert_eq!(page.clicks().len(), 1);
        assert_eq!(page.mouse_moves(), vec![(10.0, 20.0)]);
        assert_eq!(page.mouse_wheels().len(), 1);
        assert_eq!(page.inserted_texts(), vec!["你好"]);
        assert_eq!(page.dispatched_keys()[0].key, "Enter");
        assert_eq!(page.uploaded_files()[0].css_selector, "input[type=file]");
        assert_eq!(page.media_abort_modes(), vec![MediaBlockMode::HeavyAssets]);
        assert_eq!(page.network_capture_patterns(), vec![vec!["/v1/message"]]);

        page.close().await.expect("close");
        assert!(page.is_closed());
    }

    #[tokio::test]
    async fn session_reads_ax_nodes_and_clicks_only_nodes_with_a_center() {
        let (_dir, paths) = test_paths();
        let mut fake = FakeBrowserSession::authenticated(paths);
        let page = Arc::clone(fake.fake_page());
        page.set_ax_tree(crate::parse_ax_tree_nodes(&json!({ "nodes": [
            { "nodeId": "ax-1", "name": {"value": "Choose file"}, "backendDOMNodeId": 17 }
        ] })));
        let tree = fake.session_mut().ax_tree().await.unwrap();
        assert_eq!(tree[0].name, "Choose file");
        let id = tree[0].backend_dom_node_id.unwrap();
        let error = fake.session_mut().click_ax_node(id).await.unwrap_err();
        assert_eq!(error.code, "AX_NODE_NOT_VISIBLE");
        assert_eq!(page.clicks(), []);
        page.set_content_quad_center(id, (11.5, 23.0));
        assert_eq!(
            fake.session_mut().click_ax_node(id).await.unwrap(),
            (11.5, 23.0)
        );
        assert_eq!(
            page.clicks(),
            [RecordedClick {
                x: 11.5,
                y: 23.0,
                button: MouseButton::Left,
                click_count: 1
            }]
        );
        let files = vec![PathBuf::from("photo.png")];
        page.set_file_input_files_by_backend_node(id, &files)
            .await
            .unwrap();
        assert_eq!(
            page.node_file_uploads(),
            [RecordedNodeFileUpload {
                backend_dom_node_id: id,
                files
            }]
        );
    }

    #[tokio::test]
    async fn fake_browser_session_authenticates_navigates_and_fetches() {
        let (_dir, paths) = test_paths();
        let mut fake = FakeBrowserSession::authenticated(paths);
        fake.fake_page().push_fetch_result(
            "https://www.douyin.com/aweme/v1/web/user/profile",
            Ok(FetchResponse {
                status: 200,
                ok: true,
                headers: BTreeMap::new(),
                body_text: Some("{\"user\":{\"nickname\":\"Alice\"}}".to_owned()),
                body_base64: None,
            }),
        );

        let auth = fake
            .ensure_authenticated(AuthPolicy::FailFast)
            .await
            .expect("authenticated");
        assert!(auth.valid);
        assert_eq!(auth.status, LoginStatus::Valid);
        assert!(auth.im_initialized);

        let nav = fake.navigate_douyin("/user/self").await.expect("nav");
        assert_eq!(nav.url, "https://www.douyin.com/user/self");

        let resp = fake
            .page_fetch(&FetchRequest::get_text(
                "https://www.douyin.com/aweme/v1/web/user/profile",
            ))
            .await
            .expect("page_fetch");
        assert_eq!(
            resp.parse_json().expect("json")["user"]["nickname"],
            "Alice"
        );

        // Rejects non-Douyin origins for page_fetch and navigate_douyin.
        let err = fake
            .page_fetch(&FetchRequest::get_text("https://example.com/"))
            .await
            .expect_err("non-douyin fetch must fail");
        assert_eq!(err.code, "PROTOCOL_ENDPOINT_INVALID");

        let nav_err = fake
            .navigate_douyin("https://example.com/phish")
            .await
            .expect_err("non-douyin navigation must fail");
        assert_eq!(nav_err.code, "INVALID_DOUYIN_ORIGIN");
    }

    #[tokio::test]
    async fn session_switches_to_headed_takeover_and_completes_when_modal_clears() {
        let (_dir, paths) = test_paths();
        let page = Arc::new(FakeCdpPage::new());
        page.set_url("https://www.douyin.com/chat");
        // First check sees slider captcha; second check sees captcha cleared and chat loaded.
        page.push_eval_result("second-verify-mask", json!("slider"));
        page.push_eval_result("second-verify-mask", Value::Null);
        page.push_eval_result("conversation-item", json!(false));
        page.push_eval_result("conversation-item", json!(true));

        let mut fake = FakeBrowserSession::from_page(paths, Arc::clone(&page));

        // FailFast surfaces VERIFICATION_REQUIRED with modal kind.
        let fail_fast_err = fake
            .ensure_authenticated(AuthPolicy::FailFast)
            .await
            .expect_err("fail fast should report verification required");
        assert_eq!(fail_fast_err.code, "VERIFICATION_REQUIRED");
        assert_eq!(
            fail_fast_err
                .details
                .as_ref()
                .and_then(|d| d.get("verification_kind"))
                .and_then(Value::as_str),
            Some("slider")
        );

        // Re-script slider -> cleared transition for InteractiveTakeover.
        let page2 = Arc::new(FakeCdpPage::new());
        page2.set_url("https://www.douyin.com/chat");
        page2.push_eval_result("second-verify-mask", json!("qr_login"));
        page2.push_eval_result("second-verify-mask", Value::Null);
        page2.push_eval_result("conversation-item", json!(false));
        page2.push_eval_result("conversation-item", json!(true));

        let (_dir2, paths2) = test_paths();
        let mut takeover_fake = FakeBrowserSession::from_page(paths2, page2);
        let result = takeover_fake
            .ensure_authenticated(AuthPolicy::InteractiveTakeover {
                timeout: Duration::from_secs(2),
                poll_interval: Duration::from_millis(10),
            })
            .await
            .expect("takeover should succeed after modal clears");
        assert!(result.valid);
        assert_eq!(result.verification_kind, None);
        assert!(!takeover_fake.session().takeover().active);
        assert!(takeover_fake.session().status().await.mode_transition_count >= 2);
        assert_eq!(
            VerificationKind::from_tag("quick_login_sms"),
            Some(VerificationKind::QuickLoginSms)
        );
    }

    #[tokio::test]
    async fn post_protobuf_retries_transient_network_errors() {
        let (_dir, paths) = test_paths();
        let mut fake = FakeBrowserSession::authenticated(paths);
        fake.fake_page().push_fetch_result(
            "https://imapi.douyin.com/v1/message/send",
            Err(DoudouError::new(
                "CDP_EVAL_ERROR",
                "TypeError: NetworkError when attempting to fetch",
            )),
        );
        fake.fake_page().push_fetch_result(
            "https://imapi.douyin.com/v1/message/send",
            Ok(FetchResponse {
                status: 200,
                ok: true,
                headers: BTreeMap::new(),
                body_text: None,
                body_base64: Some("CAESAm9r".to_owned()),
            }),
        );

        let (status, bytes) = fake
            .session_mut()
            .post_protobuf("https://imapi.douyin.com/v1/message/send", b"\x08\x01")
            .await
            .expect("retry should succeed on second attempt");
        assert_eq!(status, 200);
        assert_eq!(bytes, b"\x08\x01\x12\x02ok");
        assert_eq!(fake.fake_page().fetches().len(), 2);
    }

    #[tokio::test]
    async fn takeover_times_out_and_im_init_rejects_json_payloads() {
        let (_dir, paths) = test_paths();
        let page = Arc::new(FakeCdpPage::new());
        page.set_url("https://www.douyin.com/chat");
        page.push_eval_result("second-verify-mask", json!("qr_login"));
        page.push_eval_result("conversation-item", json!(false));
        // JSON body on IM init must NOT count as valid binary Protobuf IM init.
        page.push_captured_exchange(CapturedNetworkExchange {
            request_id: "json-init".to_owned(),
            url: "https://imapi.douyin.com/v1/message/get_message_by_init".to_owned(),
            method: "POST".to_owned(),
            status: Some(200),
            mime_type: Some("application/json".to_owned()),
            request_headers: BTreeMap::new(),
            response_headers: BTreeMap::new(),
            request_body: Some(b"req".to_vec()),
            response_body: Some(b"{\"status_code\":8}".to_vec()),
            resource_type: Some("Fetch".to_owned()),
            timestamp: doudou_core::utc_now(),
        });

        let mut fake = FakeBrowserSession::from_page(paths, page);
        assert!(fake.session().captured_im_init().is_none());

        let err = fake
            .ensure_authenticated(AuthPolicy::InteractiveTakeover {
                timeout: Duration::from_millis(60),
                poll_interval: Duration::from_millis(15),
            })
            .await
            .expect_err("must time out");
        assert_eq!(err.code, "LOGIN_TIMEOUT");
    }

    #[tokio::test]
    async fn captured_im_envelope_csrf_and_once_write_transport_work() {
        let (_dir, paths) = test_paths();
        let mut fake = FakeBrowserSession::authenticated(paths);
        let page = Arc::clone(fake.fake_page());

        // Warm-IndexedDB sync captures outer IM envelope even without get_message_by_init.
        page.push_captured_exchange(CapturedNetworkExchange {
            request_id: "sync-1".to_owned(),
            url: "https://imapi.douyin.com/v3/message/get_user_message".to_owned(),
            method: "POST".to_owned(),
            status: Some(200),
            mime_type: Some("application/x-protobuf".to_owned()),
            request_headers: BTreeMap::new(),
            response_headers: BTreeMap::new(),
            request_body: Some(b"\x08\xc8\x01\x10\x01".to_vec()),
            response_body: Some(b"\x18\x00".to_vec()),
            resource_type: Some("Fetch".to_owned()),
            timestamp: doudou_core::utc_now(),
        });
        assert_eq!(
            fake.session().captured_im_envelope().as_deref(),
            Some(b"\x08\xc8\x01\x10\x01".as_slice())
        );

        // post_protobuf_once never retries on transient network errors and marks write_started.
        page.push_fetch_result(
            "https://imapi.douyin.com/v1/message/send",
            Err(DoudouError::new(
                "CDP_EVAL_ERROR",
                "TypeError: Failed to fetch",
            )),
        );
        let write_err = fake
            .session_mut()
            .post_protobuf_once("https://imapi.douyin.com/v1/message/send", b"\x08\x64")
            .await
            .expect_err("once write must not retry");
        assert_eq!(write_err.code, "WRITE_RESULT_UNKNOWN");
        assert!(write_err.is_write_started());
        assert_eq!(page.fetches().len(), 1);

        // fetch_csrf_token parses x-ware-csrf-token and post_form_with_csrf sends the header.
        let mut headers = BTreeMap::new();
        headers.insert(
            "x-ware-csrf-token".to_owned(),
            "0,000100000001abcdef".to_owned(),
        );
        page.push_fetch_result(
            "/aweme/v1/web/comment/publish/",
            Ok(FetchResponse {
                status: 200,
                ok: true,
                headers,
                body_text: Some(String::new()),
                body_base64: None,
            }),
        );
        let csrf = fake
            .session_mut()
            .fetch_csrf_token("https://www.douyin.com/aweme/v1/web/comment/publish/")
            .await
            .expect("csrf token");
        assert_eq!(csrf, "000100000001abcdef");

        page.push_fetch_result(
            "/aweme/v1/web/comment/publish/",
            Ok(FetchResponse {
                status: 200,
                ok: true,
                headers: BTreeMap::new(),
                body_text: Some("{\"status_code\":0}".to_owned()),
                body_base64: None,
            }),
        );
        let form_resp = fake
            .session_mut()
            .post_form_with_csrf(
                "https://www.douyin.com/aweme/v1/web/comment/publish/",
                &[("aweme_id".to_owned(), "123".to_owned())],
                &csrf,
            )
            .await
            .expect("post form");
        assert_eq!(form_resp.status, 200);
        let last_fetch = page.fetches().last().cloned().expect("recorded post");
        assert_eq!(last_fetch.method, "POST");
        assert_eq!(
            last_fetch
                .headers
                .get("x-secsdk-csrf-token")
                .map(String::as_str),
            Some("000100000001abcdef")
        );
    }

    #[tokio::test]
    async fn unverified_non_chat_page_navigates_to_chat_and_qr_modal_invalidates_carried_session() {
        let (_dir, paths) = test_paths();
        let page = Arc::new(FakeCdpPage::new());
        // Parked on /video/... without any prior verification in this context.
        page.set_url("https://www.douyin.com/video/7718866395114638634");
        // Script verification probe across 5 classify_login calls:
        // 1: initial /video/ -> None; 2: /chat -> None; 3: /video/ -> None;
        // 4: /video/ -> qr_login (invalidates carried session); 5: /video/ -> None (stays unverified).
        page.push_eval_result("second-verify-mask", Value::Null);
        page.push_eval_result("second-verify-mask", Value::Null);
        page.push_eval_result("second-verify-mask", Value::Null);
        page.push_eval_result("second-verify-mask", json!("qr_login"));
        page.push_eval_result("second-verify-mask", Value::Null);
        // On /video/... chat_loaded is false; after navigating to /chat it becomes true.
        page.push_eval_result("conversation-item", json!(false));
        page.push_eval_result("conversation-item", json!(true));
        page.push_eval_result("conversation-item", json!(false));

        let mut fake = FakeBrowserSession::from_page(paths, Arc::clone(&page));
        let auth = fake
            .ensure_authenticated(AuthPolicy::FailFast)
            .await
            .expect("ensure_authenticated should recover by navigating to /chat");
        assert!(auth.valid);
        assert_eq!(page.navigations(), ["https://www.douyin.com/chat"]);

        // Navigate back to /video/... — carried session stays valid while no modal appears.
        let _ = fake
            .navigate_douyin("/video/7718866395114638634")
            .await
            .unwrap();
        let on_video = fake.session_mut().classify_login().await.unwrap();
        assert!(on_video.valid);

        // If a QR login modal appears on /video/..., carried session is immediately invalidated.
        let logged_out = fake.session_mut().classify_login().await.unwrap();
        assert!(!logged_out.valid);
        assert_eq!(logged_out.status, LoginStatus::LoginRequired);

        // Even if the modal later hides, re-verification on /chat is required.
        let still_unverified = fake.session_mut().classify_login().await.unwrap();
        assert!(!still_unverified.valid);
    }
}
