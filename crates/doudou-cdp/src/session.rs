//! High-level Douyin browser session managing headed/headless Chrome lifecycle,
//! authentication detection, interactive takeover, in-page fetch, and network capture.

use std::collections::{BTreeMap, HashSet};
use std::path::PathBuf;
use std::sync::atomic::AtomicU64;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use doudou_core::{DoudouError, ProfilePaths, Result, atomic_write_json, read_json, utc_now};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use tokio::sync::Mutex as AsyncMutex;
use tracing::{debug, info};

use crate::cdp::{
    AxNode, CapturedNetworkExchange, CdpBrowser, CdpPageOps, EvalWorld, FetchRequest,
    FetchResponse, LoadWait, MediaBlockMode, MouseButton, NetworkCaptureBuffer,
};
use crate::chrome::{ChromeLaunchOptions, DEFAULT_STARTUP_TIMEOUT, LaunchMode};

/// Douyin origins inspected when exporting or clearing authenticated cookies.
pub const DOUYIN_COOKIE_URLS: &[&str] = &[
    "https://www.douyin.com/",
    "https://creator.douyin.com/",
    "https://imapi.douyin.com/",
    "https://sso.douyin.com/",
    "https://douyin.com/",
];

/// Return `true` when `domain` is strictly `douyin.com` or a subdomain of `.douyin.com`.
pub fn is_allowed_douyin_cookie_domain(domain: &str) -> bool {
    let normalized = domain.trim().trim_start_matches('.').to_ascii_lowercase();
    normalized == "douyin.com" || normalized.ends_with(".douyin.com")
}

/// Return `true` when `cookies` contain at least one non-empty Douyin auth session cookie.
pub fn contains_douyin_auth_cookie(cookies: &[crate::cdp::Cookie]) -> bool {
    cookies.iter().any(|c| {
        !c.value.is_empty()
            && is_allowed_douyin_cookie_domain(&c.domain)
            && matches!(
                c.name.as_str(),
                "sessionid" | "sessionid_ss" | "sid_tt" | "uid_tt"
            )
    })
}

/// Douyin web home origin.
pub const DOUYIN_WEB_ORIGIN: &str = "https://www.douyin.com";

/// Douyin IM API origin for Protobuf transport.
pub const DOUYIN_IM_ORIGIN: &str = "https://imapi.douyin.com";

/// IM initialization endpoint path captured during chat bootstrap.
pub const IM_INIT_PATH_MARKER: &str = "/v1/message/get_message_by_init";

/// IM v2 initialization endpoint path used when fetching full conversation lists and tickets.
pub const IM_INIT_V2_PATH_MARKER: &str = "/v2/message/get_by_user_init";

/// IM incremental sync endpoint captured even when `IndexedDB` skips cold init.
pub const IM_USER_MESSAGE_PATH_MARKER: &str = "/v3/message/get_user_message";

/// IM user info endpoint path captured during chat bootstrap.
pub const IM_USER_INFO_PATH_MARKER: &str = "/aweme/v1/web/im/user/info/";

/// Bounded retry delays for transient in-page network failures.
const PROTOBUF_RETRY_DELAYS: &[Duration] =
    &[Duration::from_millis(250), Duration::from_millis(500)];

/// High-level session execution mode.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SessionMode {
    /// Background stealth headless Chrome (`--headless=new`).
    Headless,
    /// Visible headed Chrome window for interactive login or captcha completion.
    HeadedTakeover,
    /// In-memory deterministic fake page for tests.
    Fake,
}

impl SessionMode {
    fn to_launch_mode(self) -> LaunchMode {
        match self {
            Self::HeadedTakeover => LaunchMode::Headed,
            Self::Headless | Self::Fake => LaunchMode::Headless,
        }
    }
}

/// Interactive login or verification challenge detected on a Douyin page.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
#[non_exhaustive]
pub enum VerificationKind {
    /// SMS verification code modal.
    SmsCode,
    /// Quick-login SMS modal.
    QuickLoginSms,
    /// Slider / drag captcha iframe or modal.
    Slider,
    /// QR code login modal.
    QrLogin,
    /// Passkey / security key prompt.
    Passkey,
    /// Generic verification dialog or mask.
    GenericVerification,
}

impl VerificationKind {
    /// Parse a verification kind tag returned by DOM inspection.
    pub fn from_tag(tag: &str) -> Option<Self> {
        match tag {
            "sms_code" => Some(Self::SmsCode),
            "quick_login_sms" => Some(Self::QuickLoginSms),
            "slider" => Some(Self::Slider),
            "qr_login" => Some(Self::QrLogin),
            "passkey" => Some(Self::Passkey),
            "generic_verification" => Some(Self::GenericVerification),
            _ => None,
        }
    }
}

/// Summary login state for a Douyin profile session.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum LoginStatus {
    /// Authenticated session verified.
    Valid,
    /// User must log in (e.g. QR login modal or unauthenticated state).
    LoginRequired,
    /// Interactive captcha/SMS/security verification is blocking the page.
    VerificationRequired,
}

/// Detailed authentication classification result for the active page.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LoginClassification {
    /// Coarse login state.
    pub status: LoginStatus,
    /// True only when `status == LoginStatus::Valid`.
    pub valid: bool,
    /// Machine-readable reason code (`LOGIN_REQUIRED` / `VERIFICATION_REQUIRED`), if not valid.
    pub reason_code: Option<String>,
    /// Total non-empty cookies on Douyin origins.
    pub cookie_count: usize,
    /// Authenticated cookie count (`cookie_count` when valid, `0` otherwise).
    pub authenticated_cookie_count: usize,
    /// Whether binary IM init request + response have been captured.
    pub im_initialized: bool,
    /// Whether the `/chat` conversation list is loaded in the DOM.
    pub chat_loaded: bool,
    /// Whether any login or verification modal is currently visible.
    pub verification_visible: bool,
    /// Specific modal kind when `verification_visible` is true.
    pub verification_kind: Option<VerificationKind>,
}

/// Interactive takeover status tracked by [`ChromeSession`].
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct TakeoverState {
    /// Whether headed interactive takeover is currently active.
    pub active: bool,
    /// Machine-readable reason code triggering takeover.
    pub reason: Option<String>,
    /// Detected verification challenge kind.
    pub verification_kind: Option<VerificationKind>,
    /// UTC timestamp when takeover started.
    pub started_at: Option<String>,
}

/// Record of a headless <-> headed browser context transition.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ModeTransition {
    /// UTC timestamp of transition.
    pub at: String,
    /// Previous session mode.
    pub from: SessionMode,
    /// Target session mode.
    pub to: SessionMode,
    /// Active page URL after transition, if any.
    pub page_url: Option<String>,
}

/// Result returned by [`ChromeSession::navigate_douyin`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct NavigationResult {
    /// Final resolved URL after navigation.
    pub url: String,
    /// Document title after navigation.
    pub title: String,
}

/// Logical task domain owning a dedicated browser tab inside a profile session.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TabDomain {
    /// Dedicated `https://www.douyin.com/chat` tab for IM Protobuf & Frontier WebSocket push.
    Chat,
    /// Dedicated `https://creator.douyin.com/...` tab for Creator Studio APIs and publishing.
    Creator,
    /// Dedicated `https://www.douyin.com/...` work tab for video/comment/user/search tasks.
    Web,
}

impl TabDomain {
    /// Canonical domain order (`Chat -> Creator -> Web`) used for lock acquisition and status.
    pub const ALL: [Self; 3] = [Self::Chat, Self::Creator, Self::Web];

    /// Return the wire/telemetry domain label (`"chat"`, `"creator"`, or `"web"`).
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Chat => "chat",
            Self::Creator => "creator",
            Self::Web => "web",
        }
    }
}

fn default_true() -> bool {
    true
}

/// Outcome of probing and recovering an unresponsive domain tab in [`ChromeSession`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DomainRecoveryOutcome {
    /// Only the unhealthy domain tab was closed/evicted; browser-level CDP is responsive.
    TabReset,
    /// Browser-level CDP itself is unresponsive or Chrome exited; caller should acquire
    /// `ExclusiveAll` and call [`ChromeSession::reset_browser`].
    BrowserUnresponsive,
}

/// Return `true` when `err` represents an unresponsive/disconnected CDP tab or browser transport
/// eligible for bounded read-only self-healing.
pub fn is_cdp_unhealthy_error(err: &DoudouError) -> bool {
    matches!(
        err.code.as_str(),
        "CDP_COMMAND_TIMEOUT" | "CDP_DISCONNECTED" | "CDP_NAVIGATION_TIMEOUT"
    ) || (err.code == "PROTOCOL_TRANSPORT_TIMEOUT"
        && err
            .details
            .as_ref()
            .and_then(|d| d.get("page_unresponsive"))
            .and_then(Value::as_bool)
            == Some(true))
}

/// Snapshot of one domain tab's runtime telemetry inside [`SessionStatus`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TabStatus {
    /// Logical task domain (`chat`, `creator`, or `web`).
    pub domain: TabDomain,
    /// Whether this domain tab is currently attached and alive.
    pub open: bool,
    /// Whether this open tab answered its bounded CDP liveness probe.
    #[serde(default = "default_true")]
    pub responsive: bool,
    /// Current URL of this tab, if responsive within the status probe timeout.
    pub page_url: Option<String>,
    /// CDP target identifier when backed by live Chrome.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub target_id: Option<String>,
    /// Requests aborted by media blocking on this tab.
    pub blocked_media_requests: usize,
    /// Captured HTTP exchanges buffered on this tab.
    pub captured_exchange_count: usize,
    /// Active WebSocket URLs currently open on this tab (e.g. Frontier IM WS on `chat`).
    pub active_ws_urls: Vec<String>,
}

/// Snapshot of runtime telemetry for [`ChromeSession`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SessionStatus {
    /// Whether at least one browser/page tab handle is currently active.
    pub running: bool,
    /// Whether all open tabs responded to bounded CDP liveness probes (`true` when idle/no open tabs).
    #[serde(default = "default_true")]
    pub healthy: bool,
    /// Active session mode.
    pub mode: SessionMode,
    /// Timestamp when the session started.
    pub started_at: Option<String>,
    /// Primary active page URL if available.
    pub page_url: Option<String>,
    /// Total requests aborted by media blocking across open tabs.
    pub blocked_media_requests: usize,
    /// Count of browser context generations launched.
    pub context_generation: u64,
    /// Count of headless/headed mode transitions.
    pub mode_transition_count: u64,
    /// Current interactive takeover state.
    pub takeover: TakeoverState,
    /// Total buffered network exchanges across open tabs.
    pub captured_exchange_count: usize,
    /// Per-domain tab telemetry (`chat`, `creator`, `web`).
    #[serde(default)]
    pub tabs: BTreeMap<TabDomain, TabStatus>,
}

/// Configuration for creating a [`ChromeSession`].
#[derive(Debug, Clone)]
pub struct SessionConfig {
    /// Resolved profile paths (uses `paths.browser_data` as `--user-data-dir`).
    pub paths: ProfilePaths,
    /// Initial launch mode (`Headless` by default).
    pub initial_mode: SessionMode,
    /// Optional explicit Chrome binary override.
    pub chrome_binary: Option<PathBuf>,
    /// Additional Chrome CLI flags forwarded into [`ChromeLaunchOptions::extra_args`].
    pub chrome_flags: Vec<String>,
    /// Media/asset blocking policy applied on page startup.
    pub media_block: Option<MediaBlockMode>,
    /// Substring patterns for automatic network response capture.
    pub capture_url_patterns: Vec<String>,
    /// Browser startup timeout.
    pub startup_timeout: Duration,
}

impl SessionConfig {
    /// Construct a default headless session configuration for `paths`.
    pub fn new(paths: ProfilePaths) -> Self {
        Self {
            paths,
            initial_mode: SessionMode::Headless,
            chrome_binary: None,
            chrome_flags: Vec::new(),
            media_block: Some(MediaBlockMode::MediaOnly),
            capture_url_patterns: vec![
                IM_INIT_PATH_MARKER.to_owned(),
                IM_INIT_V2_PATH_MARKER.to_owned(),
                IM_USER_MESSAGE_PATH_MARKER.to_owned(),
                IM_USER_INFO_PATH_MARKER.to_owned(),
            ],
            startup_timeout: DEFAULT_STARTUP_TIMEOUT,
        }
    }

    /// Set the initial session mode.
    #[must_use]
    pub fn with_mode(mut self, mode: SessionMode) -> Self {
        self.initial_mode = mode;
        self
    }

    /// Override the Chrome executable path.
    #[must_use]
    pub fn with_chrome_binary(mut self, binary: PathBuf) -> Self {
        self.chrome_binary = Some(binary);
        self
    }

    /// Append extra Chrome launch flags (e.g. `--no-sandbox`).
    #[must_use]
    pub fn with_chrome_flags(mut self, flags: impl IntoIterator<Item = String>) -> Self {
        self.chrome_flags.extend(flags);
        self
    }

    /// Configure media blocking mode (`None` disables media abort).
    #[must_use]
    pub fn with_media_block(mut self, mode: Option<MediaBlockMode>) -> Self {
        self.media_block = mode;
        self
    }

    /// Configure network URL capture patterns.
    #[must_use]
    pub fn with_capture_patterns(mut self, patterns: Vec<String>) -> Self {
        self.capture_url_patterns = patterns;
        self
    }
}

/// Interactive authentication policy passed to [`ChromeSession::ensure_authenticated`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AuthPolicy {
    /// Fail immediately with `LOGIN_REQUIRED` or `VERIFICATION_REQUIRED` when unauthenticated.
    FailFast,
    /// Switch to headed takeover mode and wait up to `timeout` for human completion.
    InteractiveTakeover {
        /// Maximum time to wait for login/captcha completion.
        timeout: Duration,
        /// Polling interval while waiting for completion.
        poll_interval: Duration,
    },
}

/// Factory used by multi-tab fake sessions to allocate (or recreate) a [`CdpPageOps`] per [`TabDomain`].
pub type DomainPageFactory = Arc<dyn Fn(TabDomain) -> Arc<dyn CdpPageOps> + Send + Sync>;

#[derive(Clone)]
struct DomainTabEntry {
    page: Arc<dyn CdpPageOps>,
    target_id: Option<String>,
    capture_buffer: NetworkCaptureBuffer,
    context_generation: u64,
}

struct SharedSessionMeta {
    mode: SessionMode,
    started_at: Option<String>,
    context_generation: u64,
    verified_session_generation: Option<u64>,
    mode_transition_count: u64,
    last_transition: Option<ModeTransition>,
    takeover: TakeoverState,
    tabs: BTreeMap<TabDomain, DomainTabEntry>,
}

struct SharedSessionCore {
    config: SessionConfig,
    fake_backend: bool,
    single_fake_page: bool,
    fake_page_factory: Option<DomainPageFactory>,
    ws_sequence_counter: Arc<AtomicU64>,
    web_ws_sequence_counter: Arc<AtomicU64>,
    browser: AsyncMutex<Option<CdpBrowser>>,
    meta: Mutex<SharedSessionMeta>,
}

/// High-level browser session orchestrating Chrome lifecycle, per-domain tab isolation
/// (`Chat` / `Creator` / `Web`), stealth CDP page operations, Douyin authentication/takeover,
/// in-page fetch, and network capture.
pub struct ChromeSession {
    core: Arc<SharedSessionCore>,
    domain: TabDomain,
    observed_context_generation: u64,
    navigation_generation: u64,
    pointer_primed_generation: Option<u64>,
    web_write_ready_generation: Option<u64>,
}

impl std::fmt::Debug for ChromeSession {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let meta = self.core.meta.lock().expect("session meta lock poisoned");
        let has_page = meta
            .tabs
            .get(&self.domain)
            .is_some_and(|t| !t.page.is_closed() || self.core.single_fake_page);
        f.debug_struct("ChromeSession")
            .field("profile_id", &self.core.config.paths.profile_id)
            .field("domain", &self.domain)
            .field("mode", &meta.mode)
            .field("fake_backend", &self.core.fake_backend)
            .field("has_page", &has_page)
            .field("context_generation", &meta.context_generation)
            .field("open_tabs", &meta.tabs.keys().collect::<Vec<_>>())
            .field("takeover", &meta.takeover)
            .finish_non_exhaustive()
    }
}

impl ChromeSession {
    /// Create a new unstarted [`ChromeSession`] bound by default to [`TabDomain::Chat`].
    ///
    /// Use [`Self::for_domain`] to derive lightweight sibling handles sharing the same
    /// underlying [`CdpBrowser`] across independent [`TabDomain::Chat`], [`TabDomain::Creator`],
    /// and [`TabDomain::Web`] tabs.
    pub fn new(config: SessionConfig) -> Self {
        let mode = config.initial_mode;
        let fake_backend = mode == SessionMode::Fake;
        let core = Arc::new(SharedSessionCore {
            config,
            fake_backend,
            single_fake_page: false,
            fake_page_factory: None,
            ws_sequence_counter: Arc::new(AtomicU64::new(0)),
            web_ws_sequence_counter: Arc::new(AtomicU64::new(0)),
            browser: AsyncMutex::new(None),
            meta: Mutex::new(SharedSessionMeta {
                mode,
                started_at: None,
                context_generation: 0,
                verified_session_generation: None,
                mode_transition_count: 0,
                last_transition: None,
                takeover: TakeoverState::default(),
                tabs: BTreeMap::new(),
            }),
        });
        Self {
            core,
            domain: TabDomain::Chat,
            observed_context_generation: 0,
            navigation_generation: 0,
            pointer_primed_generation: None,
            web_write_ready_generation: None,
        }
    }

    /// Create a [`ChromeSession`] pre-wired with a single injected [`CdpPageOps`] backend
    /// (shared across domains for backward-compatible single-page fake tests).
    pub fn with_page(paths: ProfilePaths, page: Arc<dyn CdpPageOps>, mode: SessionMode) -> Self {
        let config = SessionConfig::new(paths).with_mode(mode);
        let capture_buffer = page.capture_buffer();
        let factory_page = Arc::clone(&page);
        let factory: DomainPageFactory = Arc::new(move |_| Arc::clone(&factory_page));
        let ws_sequence_counter = Arc::new(AtomicU64::new(0));
        capture_buffer.bind_ws_sequence_counter(Arc::clone(&ws_sequence_counter));
        let mut tabs = BTreeMap::new();
        tabs.insert(
            TabDomain::Chat,
            DomainTabEntry {
                page,
                target_id: None,
                capture_buffer,
                context_generation: 1,
            },
        );
        let core = Arc::new(SharedSessionCore {
            config,
            fake_backend: true,
            single_fake_page: true,
            fake_page_factory: Some(factory),
            ws_sequence_counter,
            web_ws_sequence_counter: Arc::new(AtomicU64::new(0)),
            browser: AsyncMutex::new(None),
            meta: Mutex::new(SharedSessionMeta {
                mode,
                started_at: Some(utc_now()),
                context_generation: 1,
                verified_session_generation: None,
                mode_transition_count: 0,
                last_transition: None,
                takeover: TakeoverState::default(),
                tabs,
            }),
        });
        Self {
            core,
            domain: TabDomain::Chat,
            observed_context_generation: 1,
            navigation_generation: 0,
            pointer_primed_generation: None,
            web_write_ready_generation: None,
        }
    }

    /// Create a multi-tab fake [`ChromeSession`] where each [`TabDomain`] lazily obtains (and
    /// recreates if closed) its own independent [`CdpPageOps`] from `factory`.
    pub fn with_domain_page_factory(
        paths: ProfilePaths,
        factory: DomainPageFactory,
        mode: SessionMode,
    ) -> Self {
        let config = SessionConfig::new(paths).with_mode(mode);
        let core = Arc::new(SharedSessionCore {
            config,
            fake_backend: true,
            single_fake_page: false,
            fake_page_factory: Some(factory),
            ws_sequence_counter: Arc::new(AtomicU64::new(0)),
            web_ws_sequence_counter: Arc::new(AtomicU64::new(0)),
            browser: AsyncMutex::new(None),
            meta: Mutex::new(SharedSessionMeta {
                mode,
                started_at: Some(utc_now()),
                context_generation: 1,
                verified_session_generation: None,
                mode_transition_count: 0,
                last_transition: None,
                takeover: TakeoverState::default(),
                tabs: BTreeMap::new(),
            }),
        });
        Self {
            core,
            domain: TabDomain::Chat,
            observed_context_generation: 1,
            navigation_generation: 0,
            pointer_primed_generation: None,
            web_write_ready_generation: None,
        }
    }

    /// Derive a lightweight sibling [`ChromeSession`] handle sharing the same underlying browser
    /// process and authentication metadata, but bound to its own dedicated `domain` tab.
    #[must_use]
    pub fn for_domain(&self, domain: TabDomain) -> Self {
        let current_gen = self
            .core
            .meta
            .lock()
            .expect("session meta lock poisoned")
            .context_generation;
        Self {
            core: Arc::clone(&self.core),
            domain,
            observed_context_generation: current_gen,
            navigation_generation: 0,
            pointer_primed_generation: None,
            web_write_ready_generation: None,
        }
    }

    /// Return the task domain this handle operates on.
    pub const fn domain(&self) -> TabDomain {
        self.domain
    }

    /// Return `true` when `domain` currently has a live open tab attached.
    pub fn has_open_tab(&self, domain: TabDomain) -> bool {
        let meta = self.core.meta.lock().expect("session meta lock poisoned");
        meta.tabs.get(&domain).is_some_and(|entry| {
            entry.context_generation == meta.context_generation
                && (self.core.single_fake_page || !entry.page.is_closed())
        })
    }

    fn sync_context_generation(&mut self, current_gen: u64) {
        if self.observed_context_generation != current_gen {
            self.observed_context_generation = current_gen;
            self.navigation_generation = self.navigation_generation.wrapping_add(1);
            self.pointer_primed_generation = None;
            self.web_write_ready_generation = None;
        }
    }

    /// Return the resolved profile paths.
    pub fn paths(&self) -> &ProfilePaths {
        &self.core.config.paths
    }

    /// Return the current session mode.
    pub fn mode(&self) -> SessionMode {
        self.core
            .meta
            .lock()
            .expect("session meta lock poisoned")
            .mode
    }

    /// Return `true` when this browser context generation has already passed login verification.
    pub fn is_session_verified(&self) -> bool {
        let meta = self.core.meta.lock().expect("session meta lock poisoned");
        !meta.tabs.is_empty()
            && meta.context_generation > 0
            && meta.verified_session_generation == Some(meta.context_generation)
    }

    /// Return a snapshot of the current interactive takeover state.
    pub fn takeover(&self) -> TakeoverState {
        self.core
            .meta
            .lock()
            .expect("session meta lock poisoned")
            .takeover
            .clone()
    }

    /// Return the last headless/headed mode transition, if any.
    pub fn last_transition(&self) -> Option<ModeTransition> {
        self.core
            .meta
            .lock()
            .expect("session meta lock poisoned")
            .last_transition
            .clone()
    }

    /// Return the live page handle for [`Self::domain`], launching Chrome and/or lazily opening
    /// a dedicated domain tab if needed.
    ///
    /// Automatically detects dead Chrome processes, closed CDP `WebSockets`, or individually
    /// closed/crashed tabs and recreates them cleanly without disturbing healthy sibling tabs.
    pub async fn ensure_page(&mut self) -> Result<Arc<dyn CdpPageOps>> {
        // Fast lock-free check when live browser & domain tab are already healthy.
        if self.core.fake_backend {
            let existing = {
                let meta = self.core.meta.lock().expect("session meta lock poisoned");
                meta.tabs.get(&self.domain).and_then(|entry| {
                    let alive = self.core.single_fake_page || !entry.page.is_closed();
                    (alive && entry.context_generation == meta.context_generation)
                        .then(|| (Arc::clone(&entry.page), entry.context_generation))
                })
            };
            if let Some((page, ctx_gen)) = existing {
                self.sync_context_generation(ctx_gen);
                return Ok(page);
            }
            let Some(factory) = &self.core.fake_page_factory else {
                return Err(DoudouError::new(
                    "BROKER_BROWSER_UNAVAILABLE",
                    "Fake session was created without a FakeCdpPage backend.",
                ));
            };
            let page = factory(self.domain);
            let capture_buffer = page.capture_buffer();
            if self.domain == TabDomain::Chat {
                capture_buffer.bind_ws_sequence_counter(Arc::clone(&self.core.ws_sequence_counter));
            } else if self.domain == TabDomain::Web {
                capture_buffer
                    .bind_ws_sequence_counter(Arc::clone(&self.core.web_ws_sequence_counter));
            }
            let ctx_gen = {
                let mut meta = self.core.meta.lock().expect("session meta lock poisoned");
                if meta.context_generation == 0 {
                    meta.context_generation = 1;
                }
                if meta.started_at.is_none() {
                    meta.started_at = Some(utc_now());
                }
                let g = meta.context_generation;
                meta.tabs.insert(
                    self.domain,
                    DomainTabEntry {
                        page: Arc::clone(&page),
                        target_id: None,
                        capture_buffer,
                        context_generation: g,
                    },
                );
                g
            };
            self.navigation_generation = self.navigation_generation.wrapping_add(1);
            self.pointer_primed_generation = None;
            self.web_write_ready_generation = None;
            self.sync_context_generation(ctx_gen);
            return Ok(page);
        }

        let core = Arc::clone(&self.core);
        let mut browser_guard = core.browser.lock().await;
        let browser_dead = browser_guard.as_mut().is_some_and(|browser| {
            browser.connection().is_closed() || !browser.process_mut().is_running()
        });
        if browser_dead {
            debug!(
                profile = %core.config.paths.profile_id,
                domain = self.domain.as_str(),
                "detected dead Chrome/CDP handle; resetting browser session"
            );
            Self::teardown_locked_browser(&core, &mut browser_guard).await?;
        }

        let mut dead_tab: Option<DomainTabEntry> = None;
        let existing_live = {
            let mut meta = self.core.meta.lock().expect("session meta lock poisoned");
            if let Some(entry) = meta.tabs.get(&self.domain) {
                if !entry.page.is_closed() && entry.context_generation == meta.context_generation {
                    Some((Arc::clone(&entry.page), entry.context_generation))
                } else {
                    dead_tab = meta.tabs.remove(&self.domain);
                    None
                }
            } else {
                None
            }
        };
        if let Some(stale) = dead_tab {
            debug!(
                profile = %self.core.config.paths.profile_id,
                domain = self.domain.as_str(),
                "detected closed domain tab; recreating tab cleanly"
            );
            if let (Some(browser), Some(tid)) = (browser_guard.as_ref(), stale.target_id.as_deref())
            {
                browser.release_target(tid);
            }
            let _ = stale.page.close().await;
            self.pointer_primed_generation = None;
            self.web_write_ready_generation = None;
        }
        if let Some((page, ctx_gen)) = existing_live {
            self.sync_context_generation(ctx_gen);
            return Ok(page);
        }

        let mode = self.mode();
        if mode == SessionMode::Fake {
            return Err(DoudouError::new(
                "BROKER_BROWSER_UNAVAILABLE",
                "Fake session was created without a FakeCdpPage backend.",
            ));
        }

        if browser_guard.is_none() {
            let mut options = ChromeLaunchOptions::new(
                self.core.config.paths.browser_data.clone(),
                mode.to_launch_mode(),
            )
            .with_startup_timeout(self.core.config.startup_timeout)
            .with_extra_args(self.core.config.chrome_flags.iter().cloned());
            if let Some(bin) = &self.core.config.chrome_binary {
                options = options.with_binary(bin.clone());
            }
            let browser = CdpBrowser::launch(options).await?;
            *browser_guard = Some(browser);
            let mut meta = self.core.meta.lock().expect("session meta lock poisoned");
            meta.context_generation += 1;
            if meta.started_at.is_none() {
                meta.started_at = Some(utc_now());
            }
            meta.verified_session_generation = None;
            meta.tabs.clear();
        }

        let browser = browser_guard.as_ref().expect("browser initialized above");
        let page = browser.open_new_tab().await?;
        let target_id = page.target_id().to_owned();
        if let Some(media_mode) = self.core.config.media_block {
            page.enable_media_abort(media_mode).await?;
        }
        let mut patterns = self.core.config.capture_url_patterns.clone();
        if self.domain == TabDomain::Chat
            && !patterns.is_empty()
            && !patterns.iter().any(|p| p.contains("frontier-im"))
        {
            patterns.push("frontier-im.douyin.com".to_owned());
        }
        let buffer = page.enable_network_capture(patterns).await?;
        if self.domain == TabDomain::Chat {
            buffer.bind_ws_sequence_counter(Arc::clone(&core.ws_sequence_counter));
        } else if self.domain == TabDomain::Web {
            buffer.bind_ws_sequence_counter(Arc::clone(&core.web_ws_sequence_counter));
        }
        let page_arc: Arc<dyn CdpPageOps> = Arc::new(page);

        let ctx_gen = {
            let mut meta = self.core.meta.lock().expect("session meta lock poisoned");
            let g = meta.context_generation;
            meta.tabs.insert(
                self.domain,
                DomainTabEntry {
                    page: Arc::clone(&page_arc),
                    target_id: Some(target_id),
                    capture_buffer: buffer,
                    context_generation: g,
                },
            );
            g
        };
        self.navigation_generation = self.navigation_generation.wrapping_add(1);
        self.pointer_primed_generation = None;
        self.web_write_ready_generation = None;
        self.sync_context_generation(ctx_gen);
        Ok(page_arc)
    }

    fn current_domain_page(&self) -> Option<Arc<dyn CdpPageOps>> {
        let meta = self.core.meta.lock().expect("session meta lock poisoned");
        meta.tabs
            .get(&self.domain)
            .or_else(|| meta.tabs.get(&TabDomain::Chat))
            .or_else(|| meta.tabs.values().next())
            .map(|e| Arc::clone(&e.page))
    }

    /// Switch between headless and headed Chrome modes while reusing the same `user_data_dir`.
    pub async fn switch_mode(
        &mut self,
        target: SessionMode,
        preserve_url: PreserveUrl,
    ) -> Result<ModeTransition> {
        let previous_mode = self.mode();
        let previous_url = if preserve_url == PreserveUrl::KeepDouyinUrl {
            match self.current_domain_page() {
                Some(page) => page.current_url().await.ok(),
                None => None,
            }
        } else {
            None
        };

        if self.core.fake_backend {
            let transition = ModeTransition {
                at: utc_now(),
                from: previous_mode,
                to: target,
                page_url: previous_url,
            };
            let mut meta = self.core.meta.lock().expect("session meta lock poisoned");
            meta.mode = target;
            meta.mode_transition_count += 1;
            meta.last_transition = Some(transition.clone());
            return Ok(transition);
        }

        if previous_mode == target && self.has_open_tab(self.domain) {
            return Ok(ModeTransition {
                at: utc_now(),
                from: previous_mode,
                to: target,
                page_url: previous_url,
            });
        }

        // Tear down existing tabs and Chrome process before relaunching with the same profile dir.
        self.close_browser_only().await?;
        {
            let mut meta = self.core.meta.lock().expect("session meta lock poisoned");
            meta.mode = target;
        }
        let page = self.ensure_page().await?;

        if let Some(url) = previous_url.as_deref()
            && resolve_douyin_url(url).is_ok()
        {
            let _ = self.navigate_douyin(url).await?;
        }

        let current_url = page.current_url().await.ok();
        let transition = ModeTransition {
            at: utc_now(),
            from: previous_mode,
            to: target,
            page_url: current_url,
        };
        {
            let mut meta = self.core.meta.lock().expect("session meta lock poisoned");
            meta.mode_transition_count += 1;
            meta.last_transition = Some(transition.clone());
        }
        Ok(transition)
    }

    /// Navigate to a Douyin URL or relative route (e.g. `"/chat"` or `"https://www.douyin.com/chat"`).
    pub async fn navigate_douyin(&mut self, route_or_url: &str) -> Result<NavigationResult> {
        let target_url = resolve_douyin_url(route_or_url)?;
        let page = self.ensure_page().await?;
        let url = page
            .goto(
                &target_url,
                LoadWait::DomContentLoaded,
                Duration::from_secs(60),
            )
            .await?;
        self.navigation_generation = self.navigation_generation.wrapping_add(1);
        self.pointer_primed_generation = None;
        self.web_write_ready_generation = None;
        let title = page.title().await.unwrap_or_default();
        Ok(NavigationResult { url, title })
    }

    /// Ensure the active page is already on `origin_prefix`; navigate to `fallback_url` only if not.
    ///
    /// Returns `Ok(true)` when a navigation occurred and `Ok(false)` when the current origin was reused.
    pub async fn ensure_origin(&mut self, origin_prefix: &str, fallback_url: &str) -> Result<bool> {
        let page = self.ensure_page().await?;
        let current = match page.current_url().await {
            Ok(url) => url,
            Err(err) if is_cdp_unhealthy_error(&err) => return Err(err),
            Err(_) => String::new(),
        };
        if current.starts_with(origin_prefix) {
            return Ok(false);
        }
        let _ = self.navigate_douyin(fallback_url).await?;
        Ok(true)
    }

    /// Dispatch benign native CDP `mouseMoved` events along a smooth randomized Bezier trajectory
    /// once per loaded document so Douyin's `bdms` anti-bot telemetry receives natural pointer
    /// samples before endpoints such as `/aweme/v1/web/comment/list/reply/` are invoked.
    pub async fn ensure_pointer_telemetry(&mut self) -> Result<()> {
        if self.pointer_primed_generation == Some(self.navigation_generation) {
            return Ok(());
        }
        let page = self.ensure_page().await?;
        let trajectory = generate_natural_pointer_trajectory();
        for (x, y, delay_ms) in trajectory {
            page.mouse_move(x, y).await?;
            if !self.core.fake_backend && delay_ms > 0 {
                tokio::time::sleep(Duration::from_millis(delay_ms)).await;
            }
        }
        self.pointer_primed_generation = Some(self.navigation_generation);
        Ok(())
    }

    /// Wait for the active Douyin web document to finish loading (`document.readyState === 'complete'`
    /// observed in the isolated world) so async security SDKs (`SecureSDK` / `bd-ticket-guard` and
    /// `bdms`) finish installing their request hooks, and prime native pointer telemetry once per
    /// navigation before issuing any Web API write handshake or POST.
    pub async fn ensure_web_write_ready(&mut self) -> Result<()> {
        if self.web_write_ready_generation == Some(self.navigation_generation) {
            return self.ensure_pointer_telemetry().await;
        }
        if !self.core.fake_backend {
            let page = self.ensure_page().await?;
            let deadline = Instant::now() + Duration::from_secs(4);
            while Instant::now() < deadline {
                let complete = page
                    .eval_json("document.readyState === 'complete'", EvalWorld::Isolated)
                    .await
                    .ok()
                    .and_then(|v| v.as_bool())
                    .unwrap_or(false);
                if complete {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(150)).await;
            }
            // Brief settle after `load` so async `SecureSDK` (`bd-ticket-guard`) finishes wrapping
            // `window.fetch` / `XMLHttpRequest` before the first CSRF HEAD and write POST.
            tokio::time::sleep(Duration::from_millis(500)).await;
        }
        self.ensure_pointer_telemetry().await?;
        self.web_write_ready_generation = Some(self.navigation_generation);
        Ok(())
    }

    /// Force re-dispatching pointer telemetry on the active document (used before retrying a
    /// timed-out reply transport request).
    pub async fn force_reprime_pointer_telemetry(&mut self) -> Result<()> {
        self.pointer_primed_generation = None;
        self.ensure_pointer_telemetry().await
    }

    /// Return the active document's accessibility tree.
    pub async fn ax_tree(&mut self) -> Result<Vec<AxNode>> {
        self.ensure_page().await?.ax_tree().await
    }

    /// Left-click a DOM node and return the viewport coordinates used.
    pub async fn click_ax_node(&mut self, backend_dom_node_id: i64) -> Result<(f64, f64)> {
        let page = self.ensure_page().await?;
        let (x, y) = page
            .content_quad_center(backend_dom_node_id)
            .await?
            .ok_or_else(|| {
                DoudouError::new(
                    "AX_NODE_NOT_VISIBLE",
                    format!("DOM node {backend_dom_node_id} has no visible content quad."),
                )
            })?;
        page.click_xy(x, y, MouseButton::Left, 1).await?;
        Ok((x, y))
    }

    /// Detect any visible login, captcha, slider, SMS, or passkey modal on the active page.
    pub async fn detect_verification_kind(&mut self) -> Result<Option<VerificationKind>> {
        let page = self.ensure_page().await?;
        detect_verification_on_page(page.as_ref()).await
    }

    /// Return `true` when Douyin's `.second-verify-mask` secondary verification overlay is visible.
    pub async fn has_secondary_verify_mask(&mut self) -> Result<bool> {
        let page = self.ensure_page().await?;
        let val = page
            .eval_json(SECONDARY_VERIFY_MASK_JS, EvalWorld::Isolated)
            .await?;
        Ok(val.as_bool().unwrap_or(false))
    }

    /// Classify the current page's login state using cookies, IM capture, chat DOM, and modal checks.
    pub async fn classify_login(&mut self) -> Result<LoginClassification> {
        let page = self.ensure_page().await?;
        let current_url = match page.current_url().await {
            Ok(url) => url,
            Err(err) if is_cdp_unhealthy_error(&err) => return Err(err),
            Err(_) => String::new(),
        };
        let cookies = page
            .cookies(&["https://www.douyin.com/", "https://imapi.douyin.com/"])
            .await
            .unwrap_or_default();
        let nonempty_cookie_count = cookies.iter().filter(|c| !c.value.is_empty()).count();
        let has_auth_cookie = contains_douyin_auth_cookie(&cookies);
        let verification_kind = detect_verification_on_page(page.as_ref()).await?;
        let verification_visible = verification_kind.is_some();

        let im_initialized = self.captured_im_init().is_some();
        let im_sync_verified = self.has_authenticated_im_sync();
        let chat_loaded = check_chat_loaded(page.as_ref()).await;
        let on_creator_page = current_url.starts_with("https://creator.douyin.com");
        let on_non_chat_douyin_page = (current_url.starts_with(DOUYIN_WEB_ORIGIN)
            && !is_chat_url(&current_url))
            || on_creator_page;

        let already_verified_in_context = {
            let meta = self.core.meta.lock().expect("session meta lock poisoned");
            meta.verified_session_generation == Some(meta.context_generation)
        };

        // On dedicated `TabDomain::Web` or `TabDomain::Creator`, never navigate to `/chat`
        // (which would open a second competing Frontier IM WebSocket). When cold-started before
        // `Chat`, validate the authenticated cookie jar directly on `www.douyin.com` or
        // `creator.douyin.com`.
        let non_chat_domain_direct_valid = self.domain != TabDomain::Chat
            && verification_kind.is_none()
            && !already_verified_in_context
            && has_auth_cookie
            && if self.core.fake_backend {
                !self.core.single_fake_page
                    && (current_url.starts_with(DOUYIN_WEB_ORIGIN) || on_creator_page)
            } else if on_creator_page {
                verify_creator_session(page.as_ref()).await
            } else {
                current_url.starts_with(DOUYIN_WEB_ORIGIN)
                    && verify_web_passport_session(page.as_ref()).await
            };

        let direct_session_valid =
            im_initialized || im_sync_verified || chat_loaded || non_chat_domain_direct_valid;

        let carried_session_valid = {
            let mut meta = self.core.meta.lock().expect("session meta lock poisoned");
            if verification_kind == Some(VerificationKind::QrLogin)
                || (!self.core.fake_backend && !has_auth_cookie)
            {
                meta.verified_session_generation = None;
            } else if verification_kind.is_none() && direct_session_valid {
                meta.verified_session_generation = Some(meta.context_generation);
            }
            on_non_chat_douyin_page
                && meta.verified_session_generation == Some(meta.context_generation)
                && (self.core.fake_backend || has_auth_cookie)
        };
        let account_session_valid = direct_session_valid || carried_session_valid;

        let (status, reason_code) = match verification_kind {
            Some(VerificationKind::QrLogin) => (
                LoginStatus::LoginRequired,
                Some("LOGIN_REQUIRED".to_owned()),
            ),
            Some(_) => (
                LoginStatus::VerificationRequired,
                Some("VERIFICATION_REQUIRED".to_owned()),
            ),
            None if account_session_valid => (LoginStatus::Valid, None),
            None => (
                LoginStatus::LoginRequired,
                Some("LOGIN_REQUIRED".to_owned()),
            ),
        };

        let valid = status == LoginStatus::Valid;
        let classification = LoginClassification {
            status,
            valid,
            reason_code,
            cookie_count: nonempty_cookie_count,
            authenticated_cookie_count: if valid { nonempty_cookie_count } else { 0 },
            im_initialized,
            chat_loaded,
            verification_visible,
            verification_kind,
        };
        self.record_login_state(&classification);
        Ok(classification)
    }

    /// Ensure the session is authenticated on Douyin.
    ///
    /// - On [`TabDomain::Chat`], uses `/chat` SPA hydration and IM capture.
    /// - On [`TabDomain::Creator`] and [`TabDomain::Web`], validates on `creator.douyin.com` or
    ///   `www.douyin.com` without ever opening `/chat`, so `TabDomain::Chat`'s long-lived
    ///   Frontier WebSocket is never duplicated or disrupted.
    pub async fn ensure_authenticated(
        &mut self,
        policy: AuthPolicy,
    ) -> Result<LoginClassification> {
        let page = self.ensure_page().await?;
        let mut current = match page.current_url().await {
            Ok(url) => url,
            Err(err) if is_cdp_unhealthy_error(&err) => return Err(err),
            Err(_) => String::new(),
        };
        match self.domain {
            TabDomain::Chat => {
                if !current.starts_with(DOUYIN_WEB_ORIGIN) {
                    current = self.navigate_douyin("/chat").await?.url;
                }
            }
            TabDomain::Web => {
                if !current.starts_with(DOUYIN_WEB_ORIGIN) {
                    current = self.navigate_douyin("/").await?.url;
                }
            }
            TabDomain::Creator => {
                if !current.starts_with("https://creator.douyin.com") {
                    current = self
                        .navigate_douyin("https://creator.douyin.com/creator-micro/content/upload")
                        .await?
                        .url;
                }
            }
        }

        let mut initial = self.classify_login().await?;
        if initial.valid {
            return Ok(initial);
        }

        // Only `TabDomain::Chat` (or legacy single-page fake sessions) redirects non-/chat pages
        // to `/chat` for IM hydration; `TabDomain::Creator` and `TabDomain::Web` never open `/chat`.
        if (self.domain == TabDomain::Chat || self.core.single_fake_page)
            && !initial.verification_visible
            && !is_chat_url(&current)
        {
            let _ = self.navigate_douyin("/chat").await?;
            initial = self.classify_login().await?;
            if initial.valid {
                return Ok(initial);
            }
        }

        // After navigating in a freshly launched headless Chrome, Douyin's SPA may need a short
        // hydration window even when valid auth cookies are already persisted in the profile.
        if !self.core.fake_backend
            && !initial.verification_visible
            && self.has_douyin_auth_cookie().await
        {
            let settle_deadline = Instant::now() + Duration::from_secs(12);
            while Instant::now() < settle_deadline {
                tokio::time::sleep(Duration::from_millis(300)).await;
                let probe = self.classify_login().await?;
                if probe.valid {
                    return Ok(probe);
                }
                initial = probe;
                if initial.verification_visible {
                    break;
                }
            }
        }

        let AuthPolicy::InteractiveTakeover {
            timeout,
            poll_interval,
        } = policy
        else {
            let code = initial.reason_code.as_deref().unwrap_or("LOGIN_REQUIRED");
            return Err(DoudouError::new(
                code,
                "The Profile requires headed login or verification.",
            )
            .with_details(serde_json::to_value(&initial).unwrap_or(Value::Null)));
        };

        let previous_mode = self.mode();
        let reason = initial
            .reason_code
            .clone()
            .unwrap_or_else(|| "LOGIN_REQUIRED".to_owned());
        {
            let mut meta = self.core.meta.lock().expect("session meta lock poisoned");
            meta.takeover = TakeoverState {
                active: true,
                reason: Some(reason),
                verification_kind: initial.verification_kind,
                started_at: Some(utc_now()),
            };
        }

        info!(
            profile = %self.core.config.paths.profile_id,
            domain = self.domain.as_str(),
            verification_kind = ?initial.verification_kind,
            "switching to headed takeover for interactive authentication"
        );
        self.switch_mode(SessionMode::HeadedTakeover, PreserveUrl::KeepDouyinUrl)
            .await?;

        let deadline = Instant::now() + timeout;
        let mut last_classification = initial;
        let mut last_chat_nav: Option<Instant> = None;
        while Instant::now() < deadline {
            let classification = self.classify_login().await?;
            if classification.valid {
                self.core
                    .meta
                    .lock()
                    .expect("session meta lock poisoned")
                    .takeover = TakeoverState::default();
                let restore_mode = if previous_mode == SessionMode::Fake {
                    SessionMode::Fake
                } else {
                    SessionMode::Headless
                };
                let _ = self
                    .switch_mode(restore_mode, PreserveUrl::KeepDouyinUrl)
                    .await;
                return Ok(classification);
            }
            if !self.core.fake_backend
                && self.domain == TabDomain::Chat
                && !classification.verification_visible
            {
                let has_auth_cookie = self.has_douyin_auth_cookie().await;
                if has_auth_cookie {
                    let current_url = match self.current_domain_page() {
                        Some(p) => p.current_url().await.unwrap_or_default(),
                        None => String::new(),
                    };
                    let on_chat = current_url.starts_with("https://www.douyin.com/chat");
                    let can_navigate =
                        last_chat_nav.is_none_or(|prev| prev.elapsed() >= Duration::from_secs(8));
                    if !on_chat && can_navigate {
                        last_chat_nav = Some(Instant::now());
                        let _ = self.navigate_douyin("/chat").await;
                    }
                }
            }
            last_classification = classification;
            tokio::time::sleep(poll_interval).await;
        }

        self.core
            .meta
            .lock()
            .expect("session meta lock poisoned")
            .takeover = TakeoverState::default();
        let restore_mode = if previous_mode == SessionMode::Fake {
            SessionMode::Fake
        } else {
            SessionMode::Headless
        };
        let _ = self
            .switch_mode(restore_mode, PreserveUrl::KeepDouyinUrl)
            .await;

        let code = match last_classification.verification_kind {
            None | Some(VerificationKind::QrLogin) => "LOGIN_TIMEOUT",
            Some(_) => "VERIFICATION_TIMEOUT",
        };
        Err(DoudouError::new(
            code,
            "Headed login or verification did not complete before the timeout.",
        )
        .with_details(serde_json::to_value(&last_classification).unwrap_or(Value::Null)))
    }

    /// Execute an in-page `fetch()` request on a validated Douyin origin.
    pub async fn page_fetch(&mut self, request: &FetchRequest) -> Result<FetchResponse> {
        validate_douyin_fetch_url(&request.url)?;
        let page = self.ensure_page().await?;
        let outer_timeout = Duration::from_millis(request.timeout_ms.saturating_add(2_000));
        match tokio::time::timeout(outer_timeout, page.fetch_in_page(request)).await {
            Ok(Ok(response)) => Ok(response),
            Ok(Err(err)) => Err(err),
            Err(_) => {
                let responsive = tokio::time::timeout(
                    Duration::from_secs(2),
                    page.eval_json("1", EvalWorld::Isolated),
                )
                .await
                .is_ok_and(|res| res.is_ok());
                if !responsive {
                    page.mark_closed();
                }
                Err(DoudouError::new(
                    "PROTOCOL_TRANSPORT_TIMEOUT",
                    "The page-context protocol request exceeded its bounded timeout.",
                )
                .with_details(json!({
                    "url": request.url,
                    "timeout_ms": request.timeout_ms,
                    "page_unresponsive": !responsive,
                })))
            }
        }
    }

    /// Send a binary Protobuf `POST` request to `https://imapi.douyin.com/...` with bounded retries.
    pub async fn post_protobuf(&mut self, endpoint: &str, body: &[u8]) -> Result<(u16, Vec<u8>)> {
        if !endpoint.starts_with("https://imapi.douyin.com/") {
            return Err(DoudouError::new(
                "PROTOCOL_ENDPOINT_INVALID",
                "Only the supported IM protocol endpoint is allowed.",
            ));
        }

        let request =
            FetchRequest::post_bytes(endpoint, "application/x-protobuf", body).with_no_redirect();
        let attempts = PROTOBUF_RETRY_DELAYS.len() + 1;
        for attempt in 1..=attempts {
            match self.page_fetch(&request).await {
                Ok(resp) => {
                    let bytes = resp.decode_bytes()?;
                    return Ok((resp.status, bytes));
                }
                Err(err) => {
                    let transient = err.message.contains("NetworkError")
                        || err.message.contains("Failed to fetch");
                    if !transient || attempt == attempts {
                        if transient {
                            return Err(DoudouError::new(
                                "PROTOCOL_NETWORK_ERROR",
                                "The page-context IM protocol request failed after bounded retries.",
                            )
                            .with_details(json!({
                                "endpoint": endpoint,
                                "attempts": attempts,
                            })));
                        }
                        return Err(err);
                    }
                    debug!(
                        attempt,
                        endpoint, "retrying transient IM protobuf network error"
                    );
                    tokio::time::sleep(PROTOBUF_RETRY_DELAYS[attempt - 1]).await;
                }
            }
        }
        unreachable!("retry loop always returns on final attempt")
    }

    /// Send a binary Protobuf `POST` request to `https://imapi.douyin.com/...` exactly once
    /// without automatic retries (required for non-idempotent IM writes such as send/reply/like).
    pub async fn post_protobuf_once(
        &mut self,
        endpoint: &str,
        body: &[u8],
    ) -> Result<(u16, Vec<u8>)> {
        if !endpoint.starts_with("https://imapi.douyin.com/") {
            return Err(DoudouError::new(
                "PROTOCOL_ENDPOINT_INVALID",
                "Only the supported IM protocol endpoint is allowed.",
            ));
        }

        let request =
            FetchRequest::post_bytes(endpoint, "application/x-protobuf", body).with_no_redirect();
        let resp = self.page_fetch(&request).await.map_err(|err| {
            DoudouError::new(
                "WRITE_RESULT_UNKNOWN",
                format!(
                    "The IM protocol write transport outcome is uncertain: {}",
                    err.message
                ),
            )
            .with_details(json!({
                "write_started": true,
                "endpoint": endpoint,
                "cause_code": err.code,
            }))
        })?;
        let bytes = resp.decode_bytes().map_err(|err| {
            DoudouError::new(
                "WRITE_RESULT_UNKNOWN",
                format!(
                    "Failed decoding IM protocol write response: {}",
                    err.message
                ),
            )
            .with_details(json!({
                "write_started": true,
                "endpoint": endpoint,
                "http_status": resp.status,
                "cause_code": err.code,
            }))
        })?;
        Ok((resp.status, bytes))
    }

    /// Acquire a `ByteDance` secsdk CSRF token for `endpoint_url` via an in-page `HEAD` request.
    ///
    /// On `https://creator.douyin.com/`, if a POST-only endpoint returns HTTP 404/405 or omits
    /// `x-ware-csrf-token` on `HEAD`, falls back once to Creator Studio's configured
    /// `secsdk.csrf.setProtectedHost` `TOKEN_PATH` (`/web/api/media/anchor/search`).
    /// This is a pre-send read-only handshake (`write_started` stays `false` on failure).
    pub async fn fetch_csrf_token(&mut self, endpoint_url: &str) -> Result<String> {
        const CREATOR_CSRF_FALLBACK_URL: &str =
            "https://creator.douyin.com/web/api/media/anchor/search";
        let head_once = |url: &str| {
            FetchRequest::head(url)
                .with_header("x-secsdk-csrf-request", "1")
                .with_header("x-secsdk-csrf-version", "1.2.22")
        };
        let extract_ware_token = |resp: &FetchResponse| -> Option<String> {
            if !(200..300).contains(&resp.status) {
                return None;
            }
            let raw = resp
                .headers
                .iter()
                .find(|(k, _)| k.eq_ignore_ascii_case("x-ware-csrf-token"))
                .map_or("", |(_, v)| v.as_str());
            raw.split(',')
                .nth(1)
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_owned)
        };

        let mut resp = self.page_fetch(&head_once(endpoint_url)).await?;
        if let Some(tok) = extract_ware_token(&resp) {
            return Ok(tok);
        }
        if endpoint_url.starts_with("https://creator.douyin.com/")
            && endpoint_url != CREATOR_CSRF_FALLBACK_URL
            && matches!(resp.status, 404 | 405)
        {
            resp = self
                .page_fetch(&head_once(CREATOR_CSRF_FALLBACK_URL))
                .await?;
            if let Some(tok) = extract_ware_token(&resp) {
                return Ok(tok);
            }
        }

        if !(200..300).contains(&resp.status) {
            return Err(DoudouError::new(
                "CSRF_TOKEN_UNAVAILABLE",
                "Douyin HEAD CSRF handshake returned a non-success HTTP status.",
            )
            .with_details(json!({
                "url": endpoint_url,
                "http_status": resp.status,
            })));
        }
        let raw_header = resp
            .headers
            .iter()
            .find(|(k, _)| k.eq_ignore_ascii_case("x-ware-csrf-token"))
            .map_or("", |(_, v)| v.as_str());
        let csrf_status = raw_header
            .split(',')
            .next()
            .map(str::trim)
            .filter(|s| !s.is_empty() && s.len() <= 16 && s.is_ascii());
        let has_logid = resp
            .headers
            .iter()
            .any(|(k, v)| k.eq_ignore_ascii_case("x-tt-logid") && !v.trim().is_empty());
        Err(DoudouError::new(
            "CSRF_TOKEN_UNAVAILABLE",
            "Failed to obtain x-ware-csrf-token from Douyin HEAD handshake.",
        )
        .with_details(json!({
            "url": endpoint_url,
            "http_status": resp.status,
            "csrf_status": csrf_status,
            "has_logid": has_logid,
        })))
    }

    /// Send an in-page form `POST` carrying `x-secsdk-csrf-token` (and Creator Studio's
    /// `X-CSRF-Token` cookie header when present) exactly once without retries.
    pub async fn post_form_with_csrf(
        &mut self,
        url: &str,
        form_pairs: &[(String, String)],
        csrf_token: &str,
    ) -> Result<FetchResponse> {
        let mut request = FetchRequest::post_form(url, form_pairs)
            .with_header("Accept", "application/json, text/plain, */*")
            .with_header("x-secsdk-csrf-token", csrf_token)
            .with_no_redirect();
        if url.starts_with("https://creator.douyin.com/")
            && let Some(page) = self.current_domain_page()
            && let Ok(cookies) = page.cookies(&["https://creator.douyin.com/"]).await
            && let Some(xsrf) = cookies
                .iter()
                .find(|c| c.name == "csrf_token" && !c.value.trim().is_empty())
        {
            request = request.with_header("X-CSRF-Token", xsrf.value.trim());
        }
        self.submit_once(&request).await
    }

    /// Send an in-page JSON `POST` carrying `x-secsdk-csrf-token` exactly once without retries.
    pub async fn post_json_with_csrf(
        &mut self,
        url: &str,
        body_json: &str,
        csrf_token: &str,
    ) -> Result<FetchResponse> {
        let request = FetchRequest::post_bytes(url, "application/json", body_json.as_bytes())
            .with_response_kind(crate::cdp::FetchResponseKind::Text)
            .with_header("accept", "application/json, text/plain, */*")
            .with_header("x-secsdk-csrf-token", csrf_token)
            .with_no_redirect();
        self.submit_once(&request).await
    }

    /// Send an in-page JSON `POST` once without retries using the active page's authenticated
    /// session cookies (used for Creator Studio Janus comment endpoints where `HEAD` is 404).
    pub async fn post_json_once(&mut self, url: &str, body_json: &str) -> Result<FetchResponse> {
        let request = FetchRequest::post_bytes(url, "application/json", body_json.as_bytes())
            .with_response_kind(crate::cdp::FetchResponseKind::Text)
            .with_header("accept", "application/json, text/plain, */*")
            .with_no_redirect();
        self.submit_once(&request).await
    }

    async fn submit_once(&mut self, request: &FetchRequest) -> Result<FetchResponse> {
        let url = &request.url;
        self.page_fetch(request).await.map_err(|err| {
            DoudouError::new(
                "WRITE_RESULT_UNKNOWN",
                format!(
                    "The Web API write transport outcome is uncertain: {}",
                    err.message
                ),
            )
            .with_details(json!({
                "write_started": true,
                "url": url,
                "cause_code": err.code,
            }))
        })
    }

    fn domain_capture_buffer(&self) -> Option<NetworkCaptureBuffer> {
        let meta = self.core.meta.lock().expect("session meta lock poisoned");
        meta.tabs
            .get(&self.domain)
            .map(|e| e.capture_buffer.clone())
    }

    fn im_capture_buffer(&self) -> Option<NetworkCaptureBuffer> {
        let meta = self.core.meta.lock().expect("session meta lock poisoned");
        meta.tabs
            .get(&TabDomain::Chat)
            .or_else(|| meta.tabs.get(&self.domain))
            .map(|e| e.capture_buffer.clone())
    }

    /// Return a snapshot of all captured network exchanges on this handle's domain tab.
    pub fn captured_exchanges(&self) -> Vec<CapturedNetworkExchange> {
        self.domain_capture_buffer()
            .map_or_else(Vec::new, |b| b.snapshot())
    }

    /// Drain and return all captured network exchanges on this handle's domain tab.
    pub fn take_captured_exchanges(&self) -> Vec<CapturedNetworkExchange> {
        self.domain_capture_buffer()
            .map_or_else(Vec::new, |b| b.take_all())
    }

    /// Access the [`NetworkCaptureBuffer`] of this handle's domain tab (or an empty buffer if unstarted).
    pub fn capture_buffer(&self) -> NetworkCaptureBuffer {
        self.domain_capture_buffer().unwrap_or_default()
    }

    /// Clear stale captured IM init responses, reload `/chat`, and wait for a fresh
    /// `get_by_user_init` Protobuf exchange so `--force` refreshes observe newly joined chats.
    pub async fn refresh_im_init(&mut self) -> Result<(Vec<u8>, Vec<u8>)> {
        if self.core.fake_backend {
            return self.captured_im_init().ok_or_else(|| {
                DoudouError::new(
                    "IM_INITIALIZATION_MISSING",
                    "IM initialization request or response envelope is missing.",
                )
            });
        }
        let _ = self.ensure_page().await?;
        let buf = self.capture_buffer();
        buf.clear();
        let _ = self.navigate_douyin("/chat").await?;
        let deadline = Instant::now() + Duration::from_secs(15);
        while Instant::now() < deadline {
            if let Some(pair) = self.captured_im_init() {
                return Ok(pair);
            }
            if let Ok(Some(kind)) = self.detect_verification_kind().await {
                let code = match kind {
                    VerificationKind::QrLogin => "LOGIN_REQUIRED",
                    _ => "VERIFICATION_REQUIRED",
                };
                return Err(DoudouError::new(
                    code,
                    "The Profile requires login or verification during IM refresh.",
                ));
            }
            buf.wait_change(Duration::from_millis(300)).await;
        }
        Err(DoudouError::new(
            "IM_INITIALIZATION_MISSING",
            "Timed out waiting for a fresh IM initialization response after reloading /chat.",
        ))
    }

    /// Return the age of the latest captured valid binary IM init exchange, if any.
    pub fn captured_im_init_age(&self) -> Option<Duration> {
        let buf = self.im_capture_buffer()?;
        buf.find_rev_map_with_age(|ex, age| {
            let is_init =
                ex.url.contains(IM_INIT_PATH_MARKER) || ex.url.contains(IM_INIT_V2_PATH_MARKER);
            if !is_init || ex.status != Some(200) {
                return None;
            }
            let _req = ex.request_body.as_ref()?;
            let resp = ex.response_body.as_ref()?;
            if resp.is_empty() || looks_like_json(resp) {
                return None;
            }
            Some(age)
        })
    }

    /// Return the latest captured binary IM init `(request_body, response_body)` if valid Protobuf.
    pub fn captured_im_init(&self) -> Option<(Vec<u8>, Vec<u8>)> {
        let buf = self.im_capture_buffer()?;
        buf.find_rev_map(|ex| {
            let is_init =
                ex.url.contains(IM_INIT_PATH_MARKER) || ex.url.contains(IM_INIT_V2_PATH_MARKER);
            if !is_init || ex.status != Some(200) {
                return None;
            }
            let req = ex.request_body.as_ref()?;
            let resp = ex.response_body.as_ref()?;
            if resp.is_empty() || looks_like_json(resp) {
                return None;
            }
            Some((req.clone(), resp.clone()))
        })
    }

    /// Return `true` when any captured `imapi.douyin.com` POST returned HTTP 200 binary Protobuf
    /// (covering warm-IndexedDB `/v3/message/get_user_message` syncs that skip `get_by_user_init`).
    fn has_authenticated_im_sync(&self) -> bool {
        let Some(buf) = self.im_capture_buffer() else {
            return false;
        };
        buf.find_rev_map(|ex| {
            if !ex.url.starts_with(DOUYIN_IM_ORIGIN)
                || !ex.method.eq_ignore_ascii_case("POST")
                || ex.status != Some(200)
            {
                return None;
            }
            let req = ex.request_body.as_ref()?;
            let resp = ex.response_body.as_ref()?;
            if req.is_empty() || resp.is_empty() || looks_like_json(req) || looks_like_json(resp) {
                return None;
            }
            Some(())
        })
        .is_some()
    }

    /// Return the latest captured outer IM Protobuf request envelope from any `imapi.douyin.com`
    /// POST exchange (including warm-IndexedDB `/v3/message/get_user_message` syncs).
    pub fn captured_im_envelope(&self) -> Option<Vec<u8>> {
        let buf = self.im_capture_buffer()?;
        buf.find_rev_map(|ex| {
            if !ex.url.starts_with(DOUYIN_IM_ORIGIN) || !ex.method.eq_ignore_ascii_case("POST") {
                return None;
            }
            let req = ex.request_body.as_ref()?;
            if req.is_empty() || looks_like_json(req) {
                return None;
            }
            Some(req.clone())
        })
    }

    /// Return all captured binary IM user-info response bodies.
    pub fn captured_user_info_responses(&self) -> Vec<Vec<u8>> {
        let Some(buf) = self.im_capture_buffer() else {
            return Vec::new();
        };
        buf.collect_map(|ex| {
            if ex.url.contains(IM_USER_INFO_PATH_MARKER) && ex.status == Some(200) {
                ex.response_body.clone()
            } else {
                None
            }
        })
    }

    /// Collect current multi-tab session telemetry with bounded per-tab URL probes so hung pages
    /// or long-running sibling domain commands never stall status inspection.
    pub async fn status(&self) -> SessionStatus {
        let (
            mode,
            started_at,
            context_generation,
            mode_transition_count,
            takeover,
            tab_snapshot,
            single_fake_page,
        ) = {
            let meta = self.core.meta.lock().expect("session meta lock poisoned");
            (
                meta.mode,
                meta.started_at.clone(),
                meta.context_generation,
                meta.mode_transition_count,
                meta.takeover.clone(),
                meta.tabs.clone(),
                self.core.single_fake_page,
            )
        };

        let probes = tab_snapshot.iter().map(|(&domain, entry)| {
            let entry = entry.clone();
            async move {
                let open = single_fake_page || !entry.page.is_closed();
                let url = if open {
                    tokio::time::timeout(Duration::from_secs(2), entry.page.current_url())
                        .await
                        .ok()
                        .and_then(Result::ok)
                } else {
                    None
                };
                let responsive = open && url.is_some();
                let page_ptr = Arc::as_ptr(&entry.page).cast::<()>() as usize;
                let status = TabStatus {
                    domain,
                    open,
                    responsive,
                    page_url: url,
                    target_id: entry.target_id.clone(),
                    blocked_media_requests: entry.page.blocked_media_requests(),
                    captured_exchange_count: entry.capture_buffer.len(),
                    active_ws_urls: entry.capture_buffer.active_ws_urls(),
                };
                (domain, page_ptr, status)
            }
        });

        let probe_results = futures_util::future::join_all(probes).await;
        let mut tabs = BTreeMap::new();
        let mut seen_pages = HashSet::new();
        let mut total_blocked = 0usize;
        let mut total_captured = 0usize;
        for (domain, page_ptr, st) in probe_results {
            if st.open && seen_pages.insert(page_ptr) {
                total_blocked = total_blocked.saturating_add(st.blocked_media_requests);
                total_captured = total_captured.saturating_add(st.captured_exchange_count);
            }
            tabs.insert(domain, st);
        }

        let running = tabs.values().any(|t| t.open);
        let healthy = tabs.values().filter(|t| t.open).all(|t| t.responsive);
        let page_url = tabs
            .get(&self.domain)
            .and_then(|t| t.page_url.clone())
            .or_else(|| {
                [TabDomain::Chat, TabDomain::Web, TabDomain::Creator]
                    .into_iter()
                    .find_map(|d| tabs.get(&d).and_then(|t| t.page_url.clone()))
            });

        SessionStatus {
            running,
            healthy,
            mode,
            started_at,
            page_url,
            blocked_media_requests: total_blocked,
            context_generation,
            mode_transition_count,
            takeover,
            captured_exchange_count: total_captured,
            tabs,
        }
    }

    /// Reset any active takeover metadata and ensure headless mode is restored after an
    /// aborted or timed-out interactive command.
    pub async fn ensure_headless_restored(&mut self) {
        self.core
            .meta
            .lock()
            .expect("session meta lock poisoned")
            .takeover = TakeoverState::default();
        if !self.core.fake_backend && self.mode() == SessionMode::HeadedTakeover {
            let _ = self
                .switch_mode(SessionMode::Headless, PreserveUrl::KeepDouyinUrl)
                .await;
        }
    }

    /// Close all open domain tabs and cleanly shut down the Chrome process.
    pub async fn close(&mut self) -> Result<()> {
        self.close_browser_only().await?;
        self.core
            .meta
            .lock()
            .expect("session meta lock poisoned")
            .takeover = TakeoverState::default();
        Ok(())
    }

    /// Tear down the current browser instance and clear all tab handles so the next operation
    /// relaunches a fresh headless Chrome reusing the persisted profile directory.
    pub async fn reset_browser(&mut self) -> Result<()> {
        self.close().await
    }

    /// Probe whether this domain's tab can be recovered locally (keeping sibling tabs alive)
    /// or whether the entire browser-level CDP transport has stalled.
    pub async fn recover_unhealthy_domain(&mut self) -> Result<DomainRecoveryOutcome> {
        if self.core.fake_backend {
            let stale = {
                let mut meta = self.core.meta.lock().expect("session meta lock poisoned");
                if self.core.single_fake_page {
                    None
                } else {
                    meta.tabs.remove(&self.domain)
                }
            };
            if let Some(entry) = stale {
                entry.page.mark_closed();
                let _ = entry.page.close().await;
                self.pointer_primed_generation = None;
                self.web_write_ready_generation = None;
                return Ok(DomainRecoveryOutcome::TabReset);
            }
            return Ok(DomainRecoveryOutcome::BrowserUnresponsive);
        }

        let core = Arc::clone(&self.core);
        let mut browser_guard = core.browser.lock().await;
        let Some(browser) = browser_guard.as_mut() else {
            return Ok(DomainRecoveryOutcome::TabReset);
        };
        let browser_responsive = browser.process_mut().is_running()
            && browser
                .connection()
                .probe_responsive(Duration::from_secs(3))
                .await;
        if !browser_responsive {
            return Ok(DomainRecoveryOutcome::BrowserUnresponsive);
        }

        let stale = {
            let mut meta = self.core.meta.lock().expect("session meta lock poisoned");
            meta.tabs.remove(&self.domain)
        };
        if let Some(entry) = stale {
            if let Some(tid) = entry.target_id.as_deref() {
                browser.release_target(tid);
            }
            entry.page.mark_closed();
            let _ = tokio::time::timeout(Duration::from_secs(3), entry.page.close()).await;
        }
        self.pointer_primed_generation = None;
        self.web_write_ready_generation = None;
        Ok(DomainRecoveryOutcome::TabReset)
    }

    /// Run a bounded 2-second CDP liveness probe on this domain's currently attached tab.
    /// Returns `true` if no tab is open yet or the open tab answers within 2 seconds.
    pub async fn probe_domain_tab_responsive(&self) -> bool {
        let Some(page) = self.current_domain_page() else {
            return true;
        };
        if page.is_closed() {
            return false;
        }
        tokio::time::timeout(Duration::from_secs(2), page.current_url())
            .await
            .is_ok_and(|res| res.is_ok())
    }

    async fn teardown_locked_browser(
        core: &SharedSessionCore,
        browser_guard: &mut Option<CdpBrowser>,
    ) -> Result<()> {
        let drained_tabs: Vec<DomainTabEntry> = {
            let mut meta = core.meta.lock().expect("session meta lock poisoned");
            meta.verified_session_generation = None;
            std::mem::take(&mut meta.tabs).into_values().collect()
        };
        let mut closed_ptrs = HashSet::new();
        for entry in drained_tabs {
            let ptr = Arc::as_ptr(&entry.page).cast::<()>() as usize;
            if closed_ptrs.insert(ptr) {
                let _ = entry.page.close().await;
            }
        }
        if let Some(mut browser) = browser_guard.take() {
            browser.close().await?;
        }
        Ok(())
    }

    async fn close_browser_only(&mut self) -> Result<()> {
        self.pointer_primed_generation = None;
        self.web_write_ready_generation = None;
        self.navigation_generation = self.navigation_generation.wrapping_add(1);
        let mut browser_guard = self.core.browser.lock().await;
        Self::teardown_locked_browser(&self.core, &mut browser_guard).await
    }

    /// Return `true` when Douyin auth session cookies (`sessionid` / `sid_tt` / `uid_tt`) exist.
    pub async fn has_douyin_auth_cookie(&self) -> bool {
        let Some(page) = self.current_domain_page() else {
            return false;
        };
        let Ok(cookies) = page.cookies(DOUYIN_COOKIE_URLS).await else {
            return false;
        };
        contains_douyin_auth_cookie(&cookies)
    }

    /// Export all non-empty cookies scoped strictly to `douyin.com` / `*.douyin.com`.
    pub async fn export_douyin_cookies(&mut self) -> Result<Vec<crate::cdp::Cookie>> {
        let page = self.ensure_page().await?;
        let cookies = page.cookies(DOUYIN_COOKIE_URLS).await?;
        Ok(cookies
            .into_iter()
            .filter(|c| {
                !c.name.is_empty()
                    && !c.value.is_empty()
                    && is_allowed_douyin_cookie_domain(&c.domain)
            })
            .collect())
    }

    /// Replace Douyin cookies with a pre-validated Douyin cookie set and clear stale captures
    /// across all open domain tabs.
    pub async fn import_douyin_cookies(&mut self, cookies: &[crate::cdp::Cookie]) -> Result<usize> {
        for cookie in cookies {
            if cookie.name.trim().is_empty()
                || cookie.value.is_empty()
                || !is_allowed_douyin_cookie_domain(&cookie.domain)
            {
                return Err(DoudouError::new(
                    "AUTH_BUNDLE_INVALID",
                    "Cookie bundle contains an empty or non-Douyin cookie.",
                ));
            }
        }
        let page = self.ensure_page().await?;
        let existing = page.cookies(DOUYIN_COOKIE_URLS).await.unwrap_or_default();
        for old in existing {
            if is_allowed_douyin_cookie_domain(&old.domain) {
                let _ = page.delete_cookie(&old.name, &old.domain, &old.path).await;
            }
        }
        page.set_cookies(cookies).await?;
        let buffers: Vec<NetworkCaptureBuffer> = {
            let mut meta = self.core.meta.lock().expect("session meta lock poisoned");
            meta.verified_session_generation = None;
            meta.tabs
                .values()
                .map(|entry| entry.capture_buffer.clone())
                .collect()
        };
        for buf in buffers {
            buf.clear();
        }
        Ok(cookies.len())
    }

    fn record_login_state(&self, login: &LoginClassification) {
        let Ok(Some(mut metadata)) = read_json(&self.core.config.paths.metadata, true) else {
            return;
        };
        let Some(obj) = metadata.as_object_mut() else {
            return;
        };
        let status_str = match login.status {
            LoginStatus::Valid => "valid",
            LoginStatus::LoginRequired => "login_required",
            LoginStatus::VerificationRequired => "verification_required",
        };
        obj.insert("login_status".to_owned(), json!(status_str));
        obj.insert(
            "last_error_code".to_owned(),
            login
                .reason_code
                .as_ref()
                .map_or(Value::Null, |code| json!(code)),
        );
        if login.valid {
            obj.insert("last_login_verified_at".to_owned(), json!(utc_now()));
        }
        obj.insert("updated_at".to_owned(), json!(utc_now()));
        let _ = atomic_write_json(&self.core.config.paths.metadata, &metadata, None);
    }
}

/// Controls whether [`ChromeSession::switch_mode`] re-navigates to the previous Douyin URL.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum PreserveUrl {
    /// Re-open the previous `https://www.douyin.com` URL after restarting Chrome.
    KeepDouyinUrl,
    /// Leave the restarted browser at `about:blank`.
    Blank,
}

fn resolve_douyin_url(route_or_url: &str) -> Result<String> {
    let trimmed = route_or_url.trim();
    if trimmed.is_empty() {
        return Ok(format!("{DOUYIN_WEB_ORIGIN}/"));
    }
    if trimmed.starts_with('/') {
        return Ok(format!("{DOUYIN_WEB_ORIGIN}{trimmed}"));
    }
    let parsed = url::Url::parse(trimmed).map_err(|err| {
        DoudouError::new(
            "INVALID_URL",
            format!("Invalid Douyin navigation URL '{trimmed}': {err}"),
        )
    })?;
    let host = parsed.host_str().unwrap_or_default();
    if parsed.scheme() != "https" || !(host == "www.douyin.com" || host.ends_with(".douyin.com")) {
        return Err(DoudouError::new(
            "INVALID_DOUYIN_ORIGIN",
            format!("Navigation target must be on https://*.douyin.com: {trimmed}"),
        ));
    }
    Ok(parsed.to_string())
}

fn validate_douyin_fetch_url(raw_url: &str) -> Result<()> {
    let parsed = url::Url::parse(raw_url).map_err(|err| {
        DoudouError::new(
            "PROTOCOL_ENDPOINT_INVALID",
            format!("Invalid protocol URL '{raw_url}': {err}"),
        )
    })?;
    let host = parsed.host_str().unwrap_or_default();
    if parsed.scheme() != "https"
        || !matches!(
            host,
            "www.douyin.com" | "imapi.douyin.com" | "creator.douyin.com" | "live.douyin.com"
        )
    {
        return Err(DoudouError::new(
            "PROTOCOL_ENDPOINT_INVALID",
            "Only supported Douyin page-context protocol endpoints are allowed.",
        ));
    }
    Ok(())
}

fn is_chat_url(url: &str) -> bool {
    url.starts_with("https://www.douyin.com/chat")
}

fn looks_like_json(bytes: &[u8]) -> bool {
    bytes
        .iter()
        .copied()
        .find(|b| !b.is_ascii_whitespace())
        .is_some_and(|first| matches!(first, b'{' | b'['))
}

/// Isolated-world DOM probe detecting Douyin auth/captcha/verification modals.
/// Generate a natural-looking quadratic Bezier pointer warmup trajectory `(x, y, delay_ms)`
/// with randomized start/end points, gentle curvature, micro-jitter, and human-like step delays.
fn generate_natural_pointer_trajectory() -> Vec<(f64, f64, u64)> {
    use rand::Rng as _;

    let mut rng = rand::rng();
    let x0: f64 = rng.random_range(80.0..=220.0);
    let y0: f64 = rng.random_range(90.0..=220.0);
    let x1: f64 = rng.random_range(340.0..=680.0);
    let y1: f64 = rng.random_range(210.0..=440.0);
    let cx = f64::midpoint(x0, x1) + rng.random_range(-45.0..=45.0);
    let cy = f64::midpoint(y0, y1) + rng.random_range(-35.0..=35.0);
    let steps: usize = rng.random_range(6..=10);

    let mut points = Vec::with_capacity(steps);
    for idx in 0..steps {
        let u = (idx as f64) / ((steps - 1) as f64);
        // Smoothstep ease-in-out curve for realistic acceleration/deceleration.
        let t = u * u * (3.0 - 2.0 * u);
        let omt = 1.0 - t;
        let jitter_x = if idx == 0 || idx + 1 == steps {
            0.0
        } else {
            rng.random_range(-1.5..=1.5)
        };
        let jitter_y = if idx == 0 || idx + 1 == steps {
            0.0
        } else {
            rng.random_range(-1.5..=1.5)
        };
        let x =
            ((omt * omt * x0 + 2.0 * omt * t * cx + t * t * x1 + jitter_x) * 10.0).round() / 10.0;
        let y =
            ((omt * omt * y0 + 2.0 * omt * t * cy + t * t * y1 + jitter_y) * 10.0).round() / 10.0;
        let delay_ms = if idx + 1 == steps {
            0
        } else {
            rng.random_range(12..=38)
        };
        points.push((x.clamp(10.0, 1200.0), y.clamp(10.0, 760.0), delay_ms));
    }
    points
}

const VERIFICATION_DETECT_JS: &str = r#"(() => {
  const isVisible = (el) => {
    if (!el) return false;
    const style = window.getComputedStyle(el);
    if (!style || style.display === 'none' || style.visibility === 'hidden' || Number(style.opacity) === 0) return false;
    const rect = el.getBoundingClientRect();
    return rect.width > 1 && rect.height > 1;
  };
  const anyVisible = (selector) => Array.from(document.querySelectorAll(selector)).find(isVisible) || null;
  if (anyVisible('iframe[src*="captcha" i], [class*="captcha" i] [class*="slide" i], [class*="captcha" i] [class*="drag" i]')) {
    return 'slider';
  }
  const buttons = document.querySelectorAll('[role="dialog"] button, [class*="login" i] button, .second-verify-mask button');
  const hasPasskey = Array.from(buttons).some(b => isVisible(b) && /Passkey|通行密钥/i.test(b.innerText || ''));
  if (hasPasskey) {
    return 'passkey';
  }
  const mask = anyVisible('.second-verify-mask');
  if (mask) {
    const inputs = mask.querySelectorAll('input:not([type="hidden"]):not([placeholder*="手机号"])');
    if (Array.from(inputs).some(isVisible)) return 'sms_code';
    const hasSmsAction = Array.from(mask.querySelectorAll('*')).some(el =>
      isVisible(el) && (el.innerText || '').trim() === '接收短信验证码');
    return hasSmsAction ? 'sms_code' : 'generic_verification';
  }
  const qr = anyVisible('#douyin_login_comp_scan_code_qrcode, #douyin_login_comp_scan_code_qrcode img, [id*="qrcode" i] img, [class*="login" i] img[src*="qr" i], [class*="login" i] canvas[class*="qr" i], [class*="qrcode" i] img, [class*="qr-code" i] img');
  if (qr) {
    return 'qr_login';
  }
  const sms = anyVisible('input[placeholder*="验证码"], input[maxlength="6"]');
  if (sms) {
    const dialog = sms.closest('[role="dialog"], [class*="verify"], [class*="login"], #login-panel-new, #douyin_login_comp_flat_panel, .second-verify-mask') || document.body;
    const text = (dialog && dialog.innerText) || '';
    return text.includes('快捷登录') ? 'quick_login_sms' : 'sms_code';
  }
  const generic = anyVisible('iframe[src*="verify" i], [role="dialog"][class*="verify" i]');
  if (generic) {
    if (generic.tagName === 'IFRAME') return 'generic_verification';
    const text = (generic.innerText || '').toLowerCase();
    if (['验证', '验证码', '安全', '滑块', '拖动'].some((m) => text.includes(m))) {
      return 'generic_verification';
    }
  }
  return null;
})()"#;

/// Isolated-world DOM probe checking whether Douyin's `.second-verify-mask` overlay is visible.
const SECONDARY_VERIFY_MASK_JS: &str = r"(() => {
  const isVisible = (el) => {
    if (!el) return false;
    const style = window.getComputedStyle(el);
    if (!style || style.display === 'none' || style.visibility === 'hidden' || Number(style.opacity) === 0) return false;
    const rect = el.getBoundingClientRect();
    return rect.width > 1 && rect.height > 1;
  };
  return Array.from(document.querySelectorAll('.second-verify-mask')).some(isVisible);
})()";

const CHAT_LOADED_DETECT_JS: &str = r#"(() => {
  if (!window.location.href.startsWith('https://www.douyin.com/chat')) return false;
  return Boolean(
    document.querySelector('[data-e2e="conversation-item"]') ||
    document.querySelector('[role="listitem"]') ||
    document.querySelector('[contenteditable="true"]')
  );
})()"#;

async fn detect_verification_on_page(page: &dyn CdpPageOps) -> Result<Option<VerificationKind>> {
    let val = page
        .eval_json(VERIFICATION_DETECT_JS, EvalWorld::Isolated)
        .await?;
    Ok(val.as_str().and_then(VerificationKind::from_tag))
}

async fn check_chat_loaded(page: &dyn CdpPageOps) -> bool {
    page.eval_json(CHAT_LOADED_DETECT_JS, EvalWorld::Isolated)
        .await
        .ok()
        .and_then(|v| v.as_bool())
        .unwrap_or(false)
}

/// Lightweight read-only passport session check executed on `https://www.douyin.com/` for
/// [`TabDomain::Web`] cold starts so Web tasks never need to open a duplicate `/chat` tab.
async fn verify_web_passport_session(page: &dyn CdpPageOps) -> bool {
    let req = FetchRequest::get_text("https://www.douyin.com/passport/web/account/info/")
        .with_timeout_ms(6_000);
    let Ok(resp) = page.fetch_in_page(&req).await else {
        return false;
    };
    if !resp.ok {
        return false;
    }
    let Ok(parsed) = resp.parse_json() else {
        return false;
    };
    if parsed.get("message").and_then(Value::as_str) != Some("success") {
        return false;
    }
    parsed
        .pointer("/data/user_id")
        .and_then(Value::as_i64)
        .is_some_and(|id| id > 0)
        || parsed
            .pointer("/data/user_id_str")
            .and_then(Value::as_str)
            .is_some_and(|s| !s.trim().is_empty() && s.trim() != "0")
        || parsed
            .pointer("/data/sec_user_id")
            .and_then(Value::as_str)
            .is_some_and(|s| !s.trim().is_empty())
}

async fn verify_creator_session(page: &dyn CdpPageOps) -> bool {
    let req = FetchRequest::get_text(
        "https://creator.douyin.com/web/api/media/user/info/?device_platform=web",
    )
    .with_timeout_ms(6_000);
    let Ok(resp) = page.fetch_in_page(&req).await else {
        return false;
    };
    if !resp.ok {
        return false;
    }
    let Ok(parsed) = resp.parse_json() else {
        return false;
    };
    let status_code = parsed
        .get("status_code")
        .or_else(|| parsed.get("statusCode"))
        .and_then(Value::as_i64);
    status_code == Some(0)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    #[ignore = "requires a locally installed Chrome or Chromium"]
    async fn operates_on_visible_ax_nodes_in_chrome() {
        let dir = tempfile::tempdir().unwrap();
        let paths = doudou_core::profile_paths(dir.path(), dir.path(), "test").unwrap();
        let mut session = ChromeSession::new(SessionConfig::new(paths));
        let page = session.ensure_page().await.unwrap();
        page.eval_json(
            r#"document.body.innerHTML = '<div style="height:300vh"></div><button>Count</button><input aria-label="Attachment" type="file">';
               document.querySelector('button').onclick = () => document.title = 'clicked'; true"#,
            EvalWorld::Isolated,
        ).await.unwrap();
        let nodes = session.ax_tree().await.unwrap();
        let button_id = |name: &str| {
            nodes
                .iter()
                .find(|node| node.name == name && node.role == "button")
                .and_then(|node| node.backend_dom_node_id)
                .expect("button with a DOM node")
        };
        let count = button_id("Count");
        session.click_ax_node(count).await.unwrap();
        assert_eq!(page.title().await.unwrap(), "clicked");
        let attachment = dir.path().join("sample.txt");
        std::fs::write(&attachment, "fixture").unwrap();
        page.set_file_input_files_by_backend_node(button_id("Attachment"), &[attachment])
            .await
            .unwrap();
        assert_eq!(
            page.eval_json(
                "document.querySelector('input').files[0].name",
                EvalWorld::Isolated
            )
            .await
            .unwrap(),
            "sample.txt"
        );
        page.eval_json(
            "document.querySelector('button').hidden = true",
            EvalWorld::Isolated,
        )
        .await
        .unwrap();
        assert_eq!(
            session.click_ax_node(count).await.unwrap_err().code,
            "AX_NODE_NOT_VISIBLE"
        );
        session.close().await.unwrap();
    }

    #[tokio::test]
    #[ignore = "requires a locally installed Chrome or Chromium"]
    async fn classifies_verification_over_a_background_qr_in_chrome() {
        use VerificationKind::{
            GenericVerification, Passkey, QrLogin, QuickLoginSms, Slider, SmsCode,
        };

        let dir = tempfile::tempdir().unwrap();
        let options = ChromeLaunchOptions::new(dir.path().to_owned(), LaunchMode::Headless);
        let mut browser = CdpBrowser::launch(options).await.unwrap();
        let page = browser.open_page().await.unwrap();
        let qr = r#"<div class="qrcode"><img width="40" height="40"></div>"#;
        for (html, expected) in [
            ("", QrLogin),
            (
                r#"<div class="second-verify-mask"><button> 接收短信验证码 </button></div>"#,
                SmsCode,
            ),
            (r#"<div class="second-verify-mask"><input></div>"#, SmsCode),
            (
                r#"<div class="second-verify-mask"><input><button>通行密钥</button></div>"#,
                Passkey,
            ),
            (
                r#"<div role="dialog"><button>通行密钥</button></div>"#,
                Passkey,
            ),
            (
                r#"<div class="second-verify-mask"><input placeholder="手机号"><input type="hidden"><button hidden>接收短信验证码</button></div>"#,
                GenericVerification,
            ),
            (
                r#"<div class="second-verify-mask"><button>接收短信验证码</button></div><div class="captcha"><button class="slide">滑块</button></div>"#,
                Slider,
            ),
            (
                r#"<div class="second-verify-mask" hidden><input></div>"#,
                QrLogin,
            ),
            (
                r#"<div role="dialog">快捷登录<input maxlength="6"></div>"#,
                QuickLoginSms,
            ),
        ] {
            let markup = if expected == QuickLoginSms {
                html.to_owned()
            } else {
                format!("{qr}{html}")
            };
            page.eval_json(
                &format!("document.body.innerHTML = {}", json!(markup)),
                EvalWorld::Isolated,
            )
            .await
            .unwrap();
            assert_eq!(
                detect_verification_on_page(&page).await.unwrap(),
                Some(expected),
                "{html}"
            );
        }
        browser.close().await.unwrap();
    }

    #[tokio::test]
    async fn write_transports_disable_redirects_and_capture_clear_bumps_generation() {
        use std::collections::BTreeMap;

        use crate::fake::FakeCdpPage;

        let dir = tempfile::tempdir().unwrap();
        let paths = doudou_core::profile_paths(dir.path(), dir.path(), "test").unwrap();
        let page = Arc::new(FakeCdpPage::new());
        page.push_fetch_result(
            "imapi.douyin.com/v1/message/send",
            Ok(FetchResponse {
                status: 200,
                ok: true,
                headers: BTreeMap::new(),
                body_text: Some(r#"{"status_code":0}"#.to_owned()),
                body_base64: None,
            }),
        );
        page.push_fetch_result(
            "comment/publish",
            Ok(FetchResponse {
                status: 200,
                ok: true,
                headers: BTreeMap::new(),
                body_text: Some(r#"{"status_code":0}"#.to_owned()),
                body_base64: None,
            }),
        );
        let mut session = ChromeSession::with_page(paths, page.clone(), SessionMode::Fake);

        let _ = session
            .post_protobuf_once("https://imapi.douyin.com/v1/message/send", b"payload")
            .await
            .unwrap();
        let _ = session
            .post_form_with_csrf(
                "https://www.douyin.com/aweme/v1/web/comment/publish/",
                &[("text".to_owned(), "hi".to_owned())],
                "csrf-tok",
            )
            .await
            .unwrap();

        let url = "https://creator.douyin.com/web/api/media/aweme/create_v2/";
        assert!(validate_douyin_fetch_url(url).is_ok());
        assert!(validate_douyin_fetch_url("https://creator.douyin.com.invalid/").is_err());
        page.push_fetch_result("create_v2", Err(DoudouError::new("TIMEOUT", "timeout")));
        let err = session
            .post_json_with_csrf(url, "{}", "token")
            .await
            .unwrap_err();
        assert!(err.is_write_started());
        assert_eq!(err.code, "WRITE_RESULT_UNKNOWN");
        let recorded = page.fetches();
        assert_eq!(recorded.len(), 3);
        assert!(recorded[2].no_redirect);
        assert_eq!(recorded[2].headers["x-secsdk-csrf-token"], "token");
        assert_eq!(recorded[2].headers["content-type"], "application/json");
        assert_eq!(recorded[2].body_base64.as_deref(), Some("e30="));
        assert!(recorded[0].no_redirect);
        assert!(recorded[1].no_redirect);

        let buf = session.capture_buffer();
        let g0 = buf.generation();
        buf.clear();
        let g1 = buf.generation();
        let _ = buf.take_all();
        let g2 = buf.generation();
        assert!(g1 > g0);
        assert!(g2 > g1);
    }

    #[test]
    fn natural_pointer_trajectory_is_smooth_bounded_and_non_constant() {
        let first = generate_natural_pointer_trajectory();
        let second = generate_natural_pointer_trajectory();
        assert!((6..=10).contains(&first.len()));
        assert!((6..=10).contains(&second.len()));
        for &(x, y, delay_ms) in &first {
            assert!(x.is_finite() && (10.0..=1200.0).contains(&x));
            assert!(y.is_finite() && (10.0..=760.0).contains(&y));
            assert!(delay_ms <= 38);
        }
        assert_eq!(first.last().unwrap().2, 0);
        assert_ne!(first, second, "trajectory should randomize per navigation");
    }
}
