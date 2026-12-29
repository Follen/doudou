//! Loopback TCP JSON-line broker server with single-flight serialization, auth token,
//! profile locking, idle timeout, and strict at-most-once write semantics.

use std::collections::{HashMap, VecDeque};
use std::fs;
use std::future::Future;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use async_trait::async_trait;
use base64::Engine as _;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use doudou_cdp::{
    AuthPolicy, ChromeSession, DomainRecoveryOutcome, MultiTabFakeSession, PreserveUrl,
    SessionConfig, SessionMode, TabDomain, is_cdp_unhealthy_error,
};
use doudou_core::{
    DoudouError, ProfilePaths, Result, absolutize_path, atomic_write_json, atomic_write_text,
    read_json, utc_now,
};
use doudou_storage::{load_plan, load_profile};
use rand::RngCore as _;
use serde_json::{Value, json};
use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _, BufReader};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::{Mutex as AsyncMutex, Notify};
use tokio::task::JoinHandle;
use tracing::{debug, info, warn};

use crate::broker::protocol::{
    BROKER_DESCRIPTOR_SCHEMA, BrokerDescriptor, BrokerEndpoint, CommandSemantics,
    DETERMINISTIC_WRITE_ERRORS, MAX_COMMAND_TIMEOUT_SECONDS, MAX_FRAME_BYTES,
    MIN_COMMAND_TIMEOUT_SECONDS, command_timeout_seconds, constant_time_eq, read_bounded_line,
};
use crate::broker::registry::{register_broker, unregister_broker};
use crate::lock::ProfileLock;
use crate::process::current_process_identity;

const MAX_CACHED_WRITE_RESULTS: usize = 256;
const MAX_CACHED_READ_RESULTS: usize = 32;
const MAX_CACHED_READ_BYTES: usize = 64 * 1024;

/// Per-request session and storage handles passed to [`BrokerHandler::handle_with_context`].
#[derive(Clone, Copy)]
pub struct BrokerDispatchContext<'a> {
    /// Primary locked-domain browser session handle for this command.
    pub session: &'a Arc<AsyncMutex<ChromeSession>>,
    /// Optional sibling `TabDomain::Creator` session handle, populated **only** when `BrokerState`
    /// acquired `creator_lock` for this request.
    pub creator_session: Option<&'a Arc<AsyncMutex<ChromeSession>>>,
    /// User-level Doudou home root.
    pub home: &'a Path,
    /// Business data root for this request.
    pub data_root: &'a Path,
    /// Canonical profile name.
    pub profile_name: &'a str,
}

/// Trait implemented by business command routers plugged into [`BrokerServer`].
#[async_trait]
pub trait BrokerHandler: Send + Sync {
    /// Execute a business command against `session`. Return `Ok(None)` if the command is unhandled.
    async fn handle(
        &self,
        command: &str,
        params: &Value,
        session: &Arc<AsyncMutex<ChromeSession>>,
        home: &Path,
        data_root: &Path,
        profile_name: &str,
    ) -> Result<Option<Value>>;

    /// Execute a business command with full [`BrokerDispatchContext`] (including an optional
    /// pre-locked `TabDomain::Creator` session handle).
    async fn handle_with_context(
        &self,
        command: &str,
        params: &Value,
        ctx: BrokerDispatchContext<'_>,
    ) -> Result<Option<Value>> {
        self.handle(
            command,
            params,
            ctx.session,
            ctx.home,
            ctx.data_root,
            ctx.profile_name,
        )
        .await
    }
}

/// Closure-backed [`BrokerHandler`] helper for tests and lightweight custom brokers.
pub struct FnBrokerHandler<F, Fut> {
    func: F,
    _marker: std::marker::PhantomData<fn() -> Fut>,
}

impl<F, Fut> FnBrokerHandler<F, Fut>
where
    F: Send
        + Sync
        + Fn(String, Value, Arc<AsyncMutex<ChromeSession>>, PathBuf, PathBuf, String) -> Fut,
    Fut: Future<Output = Result<Option<Value>>> + Send + 'static,
{
    /// Wrap an async closure into a [`BrokerHandler`].
    pub fn new(func: F) -> Self {
        Self {
            func,
            _marker: std::marker::PhantomData,
        }
    }
}

#[async_trait]
impl<F, Fut> BrokerHandler for FnBrokerHandler<F, Fut>
where
    F: Send
        + Sync
        + Fn(String, Value, Arc<AsyncMutex<ChromeSession>>, PathBuf, PathBuf, String) -> Fut,
    Fut: Future<Output = Result<Option<Value>>> + Send + 'static,
{
    async fn handle(
        &self,
        command: &str,
        params: &Value,
        session: &Arc<AsyncMutex<ChromeSession>>,
        home: &Path,
        data_root: &Path,
        profile_name: &str,
    ) -> Result<Option<Value>> {
        (self.func)(
            command.to_owned(),
            params.clone(),
            Arc::clone(session),
            home.to_path_buf(),
            data_root.to_path_buf(),
            profile_name.to_owned(),
        )
        .await
    }
}

/// Configuration for launching a [`BrokerServer`].
#[derive(Debug, Clone)]
pub struct BrokerServerConfig {
    /// User-level Doudou home directory (`doudou_home`).
    pub home: PathBuf,
    /// Project-local business data root.
    pub data_root: PathBuf,
    /// Target profile name.
    pub profile_name: String,
    /// Idle duration after which the broker exits automatically.
    pub idle_timeout: Duration,
    /// Whether to run with a fake in-memory browser session rather than launching Chrome.
    pub fake_browser: bool,
    /// Optional explicit Chrome executable override.
    pub chrome_binary: Option<PathBuf>,
    /// Additional Chrome launch flags forwarded to [`SessionConfig::chrome_flags`].
    pub chrome_flags: Vec<String>,
    /// Maximum time to wait during interactive takeover recovery on reads.
    pub takeover_timeout: Duration,
    /// Whether read commands automatically open a headed Chrome takeover window on
    /// `LOGIN_REQUIRED` / `VERIFICATION_REQUIRED`. Defaults to `false` so CLI/daemon reads
    /// fail fast instead of popping up unsolicited browser windows; explicit login commands
    /// (`session login`, `profile login`) still use interactive takeover.
    pub auto_takeover_on_read: bool,
}

impl BrokerServerConfig {
    /// Construct a default configuration with a 1200-second idle timeout.
    pub fn new(home: PathBuf, data_root: PathBuf, profile_name: impl Into<String>) -> Self {
        Self {
            home,
            data_root,
            profile_name: profile_name.into(),
            idle_timeout: Duration::from_secs(1200),
            fake_browser: false,
            chrome_binary: None,
            chrome_flags: Vec::new(),
            takeover_timeout: Duration::from_secs(600),
            auto_takeover_on_read: false,
        }
    }

    /// Override the idle timeout duration.
    #[must_use]
    pub fn with_idle_timeout(mut self, timeout: Duration) -> Self {
        self.idle_timeout = timeout;
        self
    }

    /// Enable or disable fake browser mode.
    #[must_use]
    pub fn with_fake_browser(mut self, fake: bool) -> Self {
        self.fake_browser = fake;
        self
    }

    /// Override the Chrome binary path.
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

    /// Override the interactive takeover timeout for read recovery.
    #[must_use]
    pub fn with_takeover_timeout(mut self, timeout: Duration) -> Self {
        self.takeover_timeout = timeout;
        self
    }

    /// Enable or disable automatic headed takeover recovery on read commands.
    #[must_use]
    pub fn with_auto_takeover_on_read(mut self, enabled: bool) -> Self {
        self.auto_takeover_on_read = enabled;
        self
    }
}

#[derive(Debug, Default)]
struct ResultCache {
    entries: HashMap<String, Value>,
    order: VecDeque<String>,
}

impl ResultCache {
    fn get(&self, key: &str) -> Option<Value> {
        self.entries.get(key).cloned()
    }

    fn insert(&mut self, key: String, value: Value) {
        self.insert_bounded(key, value, MAX_CACHED_WRITE_RESULTS);
    }

    fn insert_bounded(&mut self, key: String, value: Value, max_entries: usize) {
        if !self.entries.contains_key(&key) {
            self.order.push_back(key.clone());
        }
        self.entries.insert(key, value);
        while self.entries.len() > max_entries {
            if let Some(oldest) = self.order.pop_front() {
                self.entries.remove(&oldest);
            } else {
                break;
            }
        }
    }
}

fn classify_broker_open_url(raw: &str) -> Result<TabDomain> {
    let disallowed = || {
        DoudouError::new(
            "BROKER_URL_NOT_ALLOWED",
            "The broker only opens supported Douyin pages.",
        )
    };
    let parsed = url::Url::parse(raw.trim()).map_err(|_| disallowed())?;
    if parsed.scheme() != "https"
        || parsed.port().is_some()
        || !parsed.username().is_empty()
        || parsed.password().is_some()
    {
        return Err(disallowed());
    }
    match parsed.host_str() {
        Some("creator.douyin.com") => Ok(TabDomain::Creator),
        Some("www.douyin.com") => {
            let path = parsed.path();
            if path == "/chat" || path.starts_with("/chat/") {
                Ok(TabDomain::Chat)
            } else {
                Ok(TabDomain::Web)
            }
        }
        _ => Err(disallowed()),
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum CommandLockScope {
    /// Lock-free instant control/status inspection or concurrent read-only `chat.watch`.
    LockFree,
    /// Serialized strictly within a single task domain (`Chat`, `Creator`, or `Web`), allowing
    /// distinct domains to execute in parallel on their dedicated tabs without blocking each other.
    Domain(TabDomain),
    /// Coordinates both `Creator` and `Web` tabs in canonical order (`Creator -> Web`) without
    /// blocking `Chat`.
    CreatorAndWeb,
    /// Browser-wide lifecycle / mode-switch / auth operation acquiring all domain locks in
    /// canonical order (`Chat -> Creator -> Web`).
    ExclusiveAll,
}

struct HeldCommandLocks {
    chat: Option<tokio::sync::OwnedMutexGuard<()>>,
    creator: Option<tokio::sync::OwnedMutexGuard<()>>,
    web: Option<tokio::sync::OwnedMutexGuard<()>>,
}

impl HeldCommandLocks {
    const fn is_exclusive_all(&self) -> bool {
        self.chat.is_some() && self.creator.is_some() && self.web.is_some()
    }

    const fn holds_creator(&self) -> bool {
        self.creator.is_some()
    }

    fn downgrade_to(&mut self, scope: CommandLockScope) {
        match scope {
            CommandLockScope::LockFree => {
                self.chat = None;
                self.creator = None;
                self.web = None;
            }
            CommandLockScope::Domain(TabDomain::Chat) => {
                self.creator = None;
                self.web = None;
            }
            CommandLockScope::Domain(TabDomain::Creator) => {
                self.chat = None;
                self.web = None;
            }
            CommandLockScope::Domain(TabDomain::Web) => {
                self.chat = None;
                self.creator = None;
            }
            CommandLockScope::CreatorAndWeb => {
                self.chat = None;
            }
            CommandLockScope::ExclusiveAll => {}
        }
    }
}

struct BrokerState {
    home: PathBuf,
    data_root: PathBuf,
    profile_name: String,
    paths: ProfilePaths,
    idle_timeout: Duration,
    takeover_timeout: Duration,
    auto_takeover_on_read: bool,
    fake_browser: bool,
    token: String,
    status_session: ChromeSession,
    chat_session: Arc<AsyncMutex<ChromeSession>>,
    creator_session: Arc<AsyncMutex<ChromeSession>>,
    web_session: Arc<AsyncMutex<ChromeSession>>,
    handler: Option<Arc<dyn BrokerHandler>>,
    /// Per-domain command serialization locks (canonical acquisition order: `Chat -> Creator -> Web`).
    chat_lock: Arc<AsyncMutex<()>>,
    creator_lock: Arc<AsyncMutex<()>>,
    web_lock: Arc<AsyncMutex<()>>,
    queue_count: AtomicUsize,
    /// Number of active concurrent read-only `chat.watch` subscribers (prevents idle exit while watching).
    active_watchers: AtomicUsize,
    /// Number of in-flight external write commands (prevents shutdown teardown mid-write).
    active_writes: AtomicUsize,
    active_requests: Mutex<Vec<String>>,
    last_completed_monotonic: Mutex<Instant>,
    last_completed_at: Mutex<String>,
    last_failed_takeover_at: Mutex<Option<Instant>>,
    last_browser_recovery_at: Mutex<Option<Instant>>,
    write_results: Mutex<ResultCache>,
    read_results: Mutex<ResultCache>,
    stopped: std::sync::atomic::AtomicBool,
    stop_notify: Notify,
    auth_cancel_notify: Notify,
    registration_path: Mutex<Option<PathBuf>>,
    profile_lock: Mutex<Option<ProfileLock>>,
}

impl BrokerState {
    fn is_stopped(&self) -> bool {
        self.stopped.load(Ordering::SeqCst)
    }

    fn trigger_stop(&self) {
        self.stopped.store(true, Ordering::SeqCst);
        self.stop_notify.notify_waiters();
    }

    fn any_domain_locked(&self) -> bool {
        self.chat_lock.try_lock().is_err()
            || self.creator_lock.try_lock().is_err()
            || self.web_lock.try_lock().is_err()
    }

    fn session_for_domain(&self, domain: TabDomain) -> &Arc<AsyncMutex<ChromeSession>> {
        match domain {
            TabDomain::Chat => &self.chat_session,
            TabDomain::Creator => &self.creator_session,
            TabDomain::Web => &self.web_session,
        }
    }

    fn resolve_command_scope(
        &self,
        command: &str,
        params: &Value,
        semantics: CommandSemantics,
        data_root: &Path,
    ) -> (CommandLockScope, TabDomain) {
        match command {
            "ping" | "status" | "session.status" | "shutdown" => {
                (CommandLockScope::LockFree, TabDomain::Chat)
            }
            "chat.watch" if semantics == CommandSemantics::Read => {
                (CommandLockScope::LockFree, TabDomain::Chat)
            }
            "live.watch" if semantics == CommandSemantics::Read => {
                (CommandLockScope::LockFree, TabDomain::Web)
            }
            "live.status" => (CommandLockScope::Domain(TabDomain::Web), TabDomain::Web),
            "browser.visible" | "login.wait" | "protocol.capture" => {
                (CommandLockScope::ExclusiveAll, TabDomain::Chat)
            }
            cmd if cmd.starts_with("session.auth.") => {
                (CommandLockScope::ExclusiveAll, TabDomain::Chat)
            }
            "session.refresh" | "conversations.refresh" | "messages.collect" => {
                (CommandLockScope::Domain(TabDomain::Chat), TabDomain::Chat)
            }
            cmd if cmd.starts_with("chat.") => {
                (CommandLockScope::Domain(TabDomain::Chat), TabDomain::Chat)
            }
            "page.open" => {
                let url = params.get("url").and_then(Value::as_str).unwrap_or("");
                match classify_broker_open_url(url) {
                    Ok(TabDomain::Chat) => {
                        (CommandLockScope::Domain(TabDomain::Chat), TabDomain::Chat)
                    }
                    Ok(domain) => (CommandLockScope::Domain(domain), domain),
                    Err(_) => (CommandLockScope::LockFree, TabDomain::Web),
                }
            }
            "page.doctor" => {
                let has_conversation = params
                    .get("conversation")
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .is_some_and(|s| !s.is_empty());
                if has_conversation {
                    (CommandLockScope::Domain(TabDomain::Chat), TabDomain::Chat)
                } else {
                    match params.get("domain").and_then(Value::as_str) {
                        Some("creator") => (
                            CommandLockScope::Domain(TabDomain::Creator),
                            TabDomain::Creator,
                        ),
                        Some("web") => (CommandLockScope::Domain(TabDomain::Web), TabDomain::Web),
                        _ => (CommandLockScope::Domain(TabDomain::Chat), TabDomain::Chat),
                    }
                }
            }
            "video.works.list"
            | "video.mixes.list"
            | "video.mix.detail"
            | "video.mix.items"
            | "video.mix.create.preview"
            | "video.mix.create.execute"
            | "video.mix.update.preview"
            | "video.mix.update.execute"
            | "video.mix.items.edit.preview"
            | "video.mix.items.edit.execute"
            | "video.mix.reorder.preview"
            | "video.mix.reorder.execute"
            | "video.mix.delete.preview"
            | "video.mix.delete.execute"
            | "video.games.search"
            | "video.pois.search"
            | "video.tags.search"
            | "video.item.info"
            | "video.comments.list"
            | "video.publish.preview"
            | "video.publish.execute"
            | "video.delete.preview"
            | "video.delete.execute" => (
                CommandLockScope::Domain(TabDomain::Creator),
                TabDomain::Creator,
            ),
            "video.interaction.execute" => {
                let op = params
                    .get("operation")
                    .and_then(Value::as_str)
                    .unwrap_or("");
                let plan_opt = params
                    .get("plan_id")
                    .and_then(Value::as_str)
                    .and_then(|pid| {
                        load_plan(&self.home, data_root, &self.profile_name, pid, None).ok()
                    });
                let is_creator_block_delete = op == "video.comment.delete"
                    && plan_opt
                        .as_ref()
                        .is_some_and(|plan| plan.payload["block"].as_bool() == Some(true));
                let can_try_creator_fast_path =
                    matches!(
                        op,
                        "video.comment.create" | "video.comment.reply" | "video.comment.like"
                    ) && self.status_session.has_open_tab(TabDomain::Creator)
                        && plan_opt.as_ref().is_some_and(|plan| {
                            plan.payload["sec_uid"]
                                .as_str()
                                .is_some_and(|s| !s.trim().is_empty())
                                && plan.payload["image_path"]
                                    .as_str()
                                    .is_none_or(|s| s.trim().is_empty())
                        });
                if is_creator_block_delete {
                    (
                        CommandLockScope::Domain(TabDomain::Creator),
                        TabDomain::Creator,
                    )
                } else if can_try_creator_fast_path {
                    (CommandLockScope::CreatorAndWeb, TabDomain::Web)
                } else {
                    (CommandLockScope::Domain(TabDomain::Web), TabDomain::Web)
                }
            }
            "identity.resolve"
            | "videos.collect"
            | "video.collect"
            | "video.interaction.preview" => {
                (CommandLockScope::Domain(TabDomain::Web), TabDomain::Web)
            }
            // Custom handler commands default to full single-flight serialization.
            _ => (CommandLockScope::ExclusiveAll, TabDomain::Chat),
        }
    }

    async fn acquire_locks(
        &self,
        scope: CommandLockScope,
        deadline: Instant,
    ) -> std::result::Result<HeldCommandLocks, ()> {
        async fn lock_owned_with_deadline(
            mutex: &Arc<AsyncMutex<()>>,
            deadline: Instant,
        ) -> std::result::Result<tokio::sync::OwnedMutexGuard<()>, ()> {
            let remaining = deadline.saturating_duration_since(Instant::now());
            if remaining.is_zero() {
                return Err(());
            }
            tokio::time::timeout(remaining, Arc::clone(mutex).lock_owned())
                .await
                .map_err(|_| ())
        }

        match scope {
            CommandLockScope::LockFree => Ok(HeldCommandLocks {
                chat: None,
                creator: None,
                web: None,
            }),
            CommandLockScope::Domain(TabDomain::Chat) => Ok(HeldCommandLocks {
                chat: Some(lock_owned_with_deadline(&self.chat_lock, deadline).await?),
                creator: None,
                web: None,
            }),
            CommandLockScope::Domain(TabDomain::Creator) => Ok(HeldCommandLocks {
                chat: None,
                creator: Some(lock_owned_with_deadline(&self.creator_lock, deadline).await?),
                web: None,
            }),
            CommandLockScope::Domain(TabDomain::Web) => Ok(HeldCommandLocks {
                chat: None,
                creator: None,
                web: Some(lock_owned_with_deadline(&self.web_lock, deadline).await?),
            }),
            CommandLockScope::CreatorAndWeb => {
                // Canonical order: Creator -> Web.
                let creator = lock_owned_with_deadline(&self.creator_lock, deadline).await?;
                let web = lock_owned_with_deadline(&self.web_lock, deadline).await?;
                Ok(HeldCommandLocks {
                    chat: None,
                    creator: Some(creator),
                    web: Some(web),
                })
            }
            CommandLockScope::ExclusiveAll => {
                // Canonical order: Chat -> Creator -> Web (prevents any lock-ordering cycle).
                let chat = lock_owned_with_deadline(&self.chat_lock, deadline).await?;
                let creator = lock_owned_with_deadline(&self.creator_lock, deadline).await?;
                let web = lock_owned_with_deadline(&self.web_lock, deadline).await?;
                Ok(HeldCommandLocks {
                    chat: Some(chat),
                    creator: Some(creator),
                    web: Some(web),
                })
            }
        }
    }

    async fn refresh_descriptor(&self) {
        if self.is_stopped() {
            return;
        }
        let Ok(Some(mut desc)) = read_json(&self.paths.broker_descriptor, true) else {
            return;
        };
        let pid = std::process::id();
        if desc.get("pid").and_then(Value::as_u64) != Some(u64::from(pid)) {
            return;
        }
        // Read-only status probe never blocks on any domain command mutex.
        let status = tokio::time::timeout(Duration::from_secs(2), self.status_session.status())
            .await
            .ok();
        let last_activity = self
            .last_completed_at
            .lock()
            .expect("last_completed_at lock poisoned")
            .clone();
        if let Some(obj) = desc.as_object_mut() {
            obj.insert("last_activity_at".to_owned(), json!(last_activity));
            if let Some(status) = status {
                obj.insert("mode".to_owned(), json!(session_mode_label(status.mode)));
                obj.insert(
                    "takeover".to_owned(),
                    json!({
                        "active": status.takeover.active,
                        "verification_kind": status.takeover.verification_kind,
                    }),
                );
            }
            let _ = atomic_write_json(&self.paths.broker_descriptor, &desc, Some(0o600));
        }
    }

    fn get_cached_result(&self, request_id: &str) -> Option<Value> {
        if let Some(w) = self
            .write_results
            .lock()
            .expect("write_results cache poisoned")
            .get(request_id)
        {
            return Some(w);
        }
        self.read_results
            .lock()
            .expect("read_results cache poisoned")
            .get(request_id)
    }

    fn cache_result(&self, request_id: String, semantics: CommandSemantics, response: Value) {
        if semantics == CommandSemantics::Write {
            self.write_results
                .lock()
                .expect("write_results cache poisoned")
                .insert(request_id, response);
        } else if serde_json::to_vec(&response)
            .is_ok_and(|bytes| bytes.len() <= MAX_CACHED_READ_BYTES)
        {
            self.read_results
                .lock()
                .expect("read_results cache poisoned")
                .insert_bounded(request_id, response, MAX_CACHED_READ_RESULTS);
        }
    }

    async fn cleanup(&self) {
        // Acquire all domain command locks in canonical order (`Chat -> Creator -> Web`) before
        // tearing down Chrome or releasing `ProfileLock` so an in-flight write can never race
        // against browser termination or `.lock.json` release.
        let drain_deadline = Instant::now() + Duration::from_secs(60);
        let _exclusive = self
            .acquire_locks(CommandLockScope::ExclusiveAll, drain_deadline)
            .await;
        {
            let mut guard = self.chat_session.lock().await;
            let _ = guard.close().await;
        }
        let _ = fs::remove_file(&self.paths.broker_descriptor);
        let _ = fs::remove_file(&self.paths.broker_token);
        let reg = self
            .registration_path
            .lock()
            .expect("registration lock poisoned")
            .take();
        unregister_broker(reg.as_deref());
        let lock = self
            .profile_lock
            .lock()
            .expect("profile lock mutex poisoned")
            .take();
        if let Some(mut held) = lock {
            held.release();
        }
    }

    /// Execute one already-authenticated request JSON value under its per-domain or exclusive lock.
    async fn execute(&self, request: &Value) -> Value {
        let request_id = request
            .get("request_id")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_owned();
        let command = request
            .get("command")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_owned();
        let semantics_raw = request
            .get("semantics")
            .and_then(Value::as_str)
            .unwrap_or("read");
        let Some(semantics) = CommandSemantics::parse(semantics_raw) else {
            return error_response(
                None,
                &DoudouError::new(
                    "BROKER_REQUEST_INVALID",
                    "request_id, command and valid semantics are required.",
                ),
            );
        };
        if request_id.is_empty() || command.is_empty() {
            return error_response(
                None,
                &DoudouError::new(
                    "BROKER_REQUEST_INVALID",
                    "request_id, command and valid semantics are required.",
                ),
            );
        }

        // Idempotent replay check: return cached result immediately without re-executing.
        if let Some(cached) = self.get_cached_result(&request_id) {
            return cached;
        }

        let params = request.get("params").cloned().unwrap_or_else(|| json!({}));
        let effective_data_root = request
            .get("data_root")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map_or_else(
                || self.data_root.clone(),
                |s| absolutize_path(&doudou_core::expand_tilde(Path::new(s))),
            );

        let received_at = Instant::now();
        let requested_timeout = request
            .get("command_timeout_seconds")
            .and_then(Value::as_f64)
            .filter(|v| v.is_finite())
            .unwrap_or_else(|| command_timeout_seconds(&command, &params));
        let command_timeout =
            requested_timeout.clamp(MIN_COMMAND_TIMEOUT_SECONDS, MAX_COMMAND_TIMEOUT_SECONDS);
        let lock_deadline = received_at + Duration::from_secs_f64(command_timeout);

        let (scope, domain) =
            self.resolve_command_scope(&command, &params, semantics, &effective_data_root);
        if matches!(
            command.as_str(),
            "session.auth.start" | "session.auth.refresh_qr" | "session.auth.wait" | "login.wait"
        ) {
            self.auth_cancel_notify.notify_waiters();
        }
        let is_concurrent_watch = matches!(command.as_str(), "chat.watch" | "live.watch")
            && semantics == CommandSemantics::Read;
        let _watch_guard = if is_concurrent_watch {
            self.active_watchers.fetch_add(1, Ordering::SeqCst);
            Some(QueueDecrementGuard(&self.active_watchers))
        } else {
            None
        };

        let mut cmd_guard = if scope == CommandLockScope::LockFree {
            None
        } else {
            self.queue_count.fetch_add(1, Ordering::SeqCst);
            let queue_guard = QueueDecrementGuard(&self.queue_count);
            let Ok(guard) = self.acquire_locks(scope, lock_deadline).await else {
                drop(queue_guard);
                let err = DoudouError::new(
                    "BROKER_COMMAND_TIMEOUT",
                    "The queued broker command timed out waiting for an earlier command to finish; execution did not start.",
                )
                .with_details(json!({
                    "request_id": request_id,
                    "timeout_seconds": command_timeout,
                    "write_started": false,
                }));
                return json!({
                    "ok": false,
                    "request_id": request_id,
                    "semantics": semantics.as_str(),
                    "error": {
                        "code": err.code,
                        "message": err.message,
                        "details": err.details,
                    },
                });
            };
            drop(queue_guard);
            Some(guard)
        };

        // Re-check cache after acquiring domain lock(s) in case an identical request_id
        // completed while we were waiting in the queue.
        if let Some(cached) = self.get_cached_result(&request_id) {
            return cached;
        }

        let remaining_timeout = command_timeout - received_at.elapsed().as_secs_f64();
        if remaining_timeout <= 0.0 {
            let err = DoudouError::new(
                "BROKER_COMMAND_TIMEOUT",
                "The queued broker command expired before execution started.",
            )
            .with_details(json!({
                "request_id": request_id,
                "timeout_seconds": command_timeout,
                "write_started": false,
            }));
            return json!({
                "ok": false,
                "request_id": request_id,
                "semantics": semantics.as_str(),
                "error": {
                    "code": err.code,
                    "message": err.message,
                    "details": err.details,
                },
            });
        }

        let active_guard = if scope == CommandLockScope::LockFree {
            None
        } else {
            Some(ActiveRequestGuard::new(
                &self.active_requests,
                request_id.clone(),
            ))
        };
        let _write_guard = if semantics == CommandSemantics::Write {
            self.active_writes.fetch_add(1, Ordering::SeqCst);
            Some(QueueDecrementGuard(&self.active_writes))
        } else {
            None
        };

        let started_at = utc_now();
        let is_auth_wait = matches!(command.as_str(), "session.auth.wait" | "login.wait");
        let outcome = if semantics == CommandSemantics::Write {
            tokio::time::timeout(
                Duration::from_secs_f64(remaining_timeout),
                self.dispatch_with_read_recovery(
                    &command,
                    &params,
                    semantics,
                    &effective_data_root,
                    scope,
                    domain,
                    &mut cmd_guard,
                    lock_deadline,
                ),
            )
            .await
        } else {
            let auth_cancel = self.auth_cancel_notify.notified();
            tokio::pin!(auth_cancel);
            tokio::select! {
                res = tokio::time::timeout(
                    Duration::from_secs_f64(remaining_timeout),
                    self.dispatch_with_read_recovery(
                        &command,
                        &params,
                        semantics,
                        &effective_data_root,
                        scope,
                        domain,
                        &mut cmd_guard,
                        lock_deadline,
                    ),
                ) => res,
                () = self.stop_notify.notified() => {
                    Ok(Err(DoudouError::new(
                        "BROKER_STOPPING",
                        "The broker was stopped while the command was in progress.",
                    )))
                }
                () = &mut auth_cancel, if is_auth_wait => {
                    Ok(Err(DoudouError::new(
                        "AUTH_LOGIN_TIMEOUT",
                        "Authentication wait was superseded by a newer authentication command.",
                    )))
                }
            }
        };

        let held_exclusive = cmd_guard
            .as_ref()
            .is_some_and(HeldCommandLocks::is_exclusive_all);
        if held_exclusive
            && command != "browser.visible"
            && (outcome.is_err() || matches!(&outcome, Ok(Err(e)) if e.code == "BROKER_STOPPING"))
        {
            let mut guard = self.chat_session.lock().await;
            guard.ensure_headless_restored().await;
        }

        // If a read command hit the outer broker timeout (cancelling its future before CDP's own
        // timeout fired), probe the domain tab briefly so a genuinely hung renderer is evicted
        // immediately instead of poisoning subsequent calls.
        if outcome.is_err() && semantics == CommandSemantics::Read {
            let needs_browser_reset = tokio::time::timeout(Duration::from_secs(5), async {
                let mut guard = self.session_for_domain(domain).lock().await;
                !guard.probe_domain_tab_responsive().await
                    && matches!(
                        guard.recover_unhealthy_domain().await,
                        Ok(DomainRecoveryOutcome::BrowserUnresponsive)
                    )
            })
            .await
            .unwrap_or(false);
            if needs_browser_reset {
                let in_cooldown = !self.fake_browser
                    && self
                        .last_browser_recovery_at
                        .lock()
                        .expect("browser recovery cooldown mutex poisoned")
                        .is_some_and(|ts| ts.elapsed() < Duration::from_secs(30));
                if !in_cooldown {
                    // Release our domain lock before acquiring ExclusiveAll to prevent self-deadlock.
                    cmd_guard = None;
                    if let Ok(_exclusive) = self
                        .acquire_locks(
                            CommandLockScope::ExclusiveAll,
                            Instant::now() + Duration::from_secs(2),
                        )
                        .await
                    {
                        let mut chat_guard = self.chat_session.lock().await;
                        let _ = chat_guard.reset_browser().await;
                        *self
                            .last_browser_recovery_at
                            .lock()
                            .expect("browser recovery cooldown mutex poisoned") =
                            Some(Instant::now());
                    }
                }
            }
        }

        let response = match outcome {
            Ok(Ok(result)) => {
                let resp = json!({
                    "ok": true,
                    "request_id": request_id,
                    "semantics": semantics.as_str(),
                    "started_at": started_at,
                    "completed_at": utc_now(),
                    "result": result,
                });
                self.cache_result(request_id.clone(), semantics, resp.clone());
                resp
            }
            Err(_) => {
                let code = if semantics == CommandSemantics::Write {
                    "WRITE_RESULT_UNKNOWN"
                } else {
                    "BROKER_COMMAND_TIMEOUT"
                };
                let err = DoudouError::new(
                    code,
                    "The broker command exceeded its total time limit; writes are not replayed automatically.",
                )
                .with_details(json!({
                    "request_id": request_id,
                    "command": command,
                    "timeout_seconds": command_timeout,
                    "write_started": semantics == CommandSemantics::Write,
                }));
                let resp = error_response(Some(&request_id), &err);
                if semantics == CommandSemantics::Write {
                    self.cache_result(request_id.clone(), semantics, resp.clone());
                }
                resp
            }
            Ok(Err(err)) => {
                self.classify_command_error(&request_id, semantics, domain, err)
                    .await
            }
        };

        drop(active_guard);
        {
            *self
                .last_completed_monotonic
                .lock()
                .expect("last_completed_monotonic lock poisoned") = Instant::now();
            *self
                .last_completed_at
                .lock()
                .expect("last_completed_at lock poisoned") = utc_now();
        }
        drop(cmd_guard);
        self.refresh_descriptor().await;
        response
    }

    async fn classify_command_error(
        &self,
        request_id: &str,
        semantics: CommandSemantics,
        domain: TabDomain,
        err: DoudouError,
    ) -> Value {
        if matches!(
            err.code.as_str(),
            "LOGIN_REQUIRED" | "VERIFICATION_REQUIRED" | "WRITE_VERIFICATION_REQUIRED"
        ) {
            let write_started = err.is_write_started();
            let mut details = err
                .details
                .as_ref()
                .and_then(Value::as_object)
                .cloned()
                .unwrap_or_default();
            let kind = {
                let mut guard = self.session_for_domain(domain).lock().await;
                guard.detect_verification_kind().await.ok().flatten()
            };
            let takeover = if err.code == "LOGIN_REQUIRED" || kind.is_some() {
                json!({
                    "active": true,
                    "reason": err.code,
                    "verification_kind": kind,
                })
            } else {
                json!({
                    "active": false,
                    "reason": err.code,
                    "verification_kind": Value::Null,
                })
            };
            let enriched = if semantics == CommandSemantics::Write && write_started {
                DoudouError::new(
                    "WRITE_RESULT_UNKNOWN",
                    "The write started before verification interrupted confirmation; inspect read-only state before retrying.",
                )
                .with_details(json!({
                    "request_id": request_id,
                    "write_started": true,
                    "cause_code": err.code,
                    "takeover": takeover,
                    "cause_details": err.details,
                }))
            } else {
                details.insert("takeover".to_owned(), takeover);
                DoudouError::new(err.code, err.message).with_details(Value::Object(details))
            };
            let resp = error_response(Some(request_id), &enriched);
            if semantics == CommandSemantics::Write {
                self.cache_result(request_id.to_owned(), semantics, resp.clone());
            }
            return resp;
        }

        let write_started = err.is_write_started();
        let explicitly_known_failure = err
            .details
            .as_ref()
            .and_then(|d| d.get("result_known"))
            .and_then(Value::as_bool)
            == Some(true)
            && DETERMINISTIC_WRITE_ERRORS.contains(&err.code.as_str());

        if !write_started || explicitly_known_failure {
            let resp = error_response(Some(request_id), &err);
            self.cache_result(request_id.to_owned(), semantics, resp.clone());
            return resp;
        }

        if semantics == CommandSemantics::Write {
            let wrapped = DoudouError::new(
                "WRITE_RESULT_UNKNOWN",
                "The write started but a complete receipt was not obtained; it will not be replayed automatically.",
            )
            .with_details(json!({
                "request_id": request_id,
                "write_started": true,
                "cause_code": err.code,
                "cause_details": err.details,
            }));
            let resp = error_response(Some(request_id), &wrapped);
            self.cache_result(request_id.to_owned(), semantics, resp.clone());
            return resp;
        }

        error_response(Some(request_id), &err)
    }

    #[allow(clippy::too_many_arguments)]
    async fn dispatch_with_read_recovery(
        &self,
        command: &str,
        params: &Value,
        semantics: CommandSemantics,
        data_root: &Path,
        initial_scope: CommandLockScope,
        domain: TabDomain,
        held_locks: &mut Option<HeldCommandLocks>,
        lock_deadline: Instant,
    ) -> Result<Value> {
        let held_creator = held_locks
            .as_ref()
            .is_some_and(HeldCommandLocks::holds_creator);
        match self
            .dispatch(command, params, data_root, domain, held_creator)
            .await
        {
            Ok(val) => Ok(val),
            Err(err) => {
                // Bounded self-healing for idempotent read commands when Chrome/CDP hangs or
                // crashes (`CDP_COMMAND_TIMEOUT`, `CDP_DISCONNECTED`, `CDP_NAVIGATION_TIMEOUT`,
                // or unresponsive-page `PROTOCOL_TRANSPORT_TIMEOUT`). Writes are NEVER replayed.
                if semantics == CommandSemantics::Read && is_cdp_unhealthy_error(&err) {
                    warn!(
                        profile = %self.profile_name,
                        domain = domain.as_str(),
                        command = command,
                        error_code = %err.code,
                        "CDP/tab unresponsive during read command; attempting bounded self-healing"
                    );
                    if initial_scope == CommandLockScope::LockFree {
                        let Ok(domain_lock) = self
                            .acquire_locks(CommandLockScope::Domain(domain), lock_deadline)
                            .await
                        else {
                            return Err(err);
                        };
                        *held_locks = Some(domain_lock);
                    }
                    let recovery = {
                        let mut guard = self.session_for_domain(domain).lock().await;
                        guard.recover_unhealthy_domain().await
                    };
                    let recovered = match recovery {
                        Ok(DomainRecoveryOutcome::TabReset) => true,
                        Ok(DomainRecoveryOutcome::BrowserUnresponsive) => {
                            let in_cooldown = !self.fake_browser
                                && self
                                    .last_browser_recovery_at
                                    .lock()
                                    .expect("browser recovery cooldown mutex poisoned")
                                    .is_some_and(|ts| ts.elapsed() < Duration::from_secs(30));
                            if in_cooldown {
                                false
                            } else {
                                *held_locks = None;
                                if let Ok(exclusive) = self
                                    .acquire_locks(CommandLockScope::ExclusiveAll, lock_deadline)
                                    .await
                                {
                                    *held_locks = Some(exclusive);
                                    let mut guard = self.chat_session.lock().await;
                                    let _ = guard.reset_browser().await;
                                    *self
                                        .last_browser_recovery_at
                                        .lock()
                                        .expect("browser recovery cooldown mutex poisoned") =
                                        Some(Instant::now());
                                    true
                                } else {
                                    false
                                }
                            }
                        }
                        Err(_) => false,
                    };
                    if initial_scope == CommandLockScope::LockFree {
                        *held_locks = None;
                    } else if let Some(guards) = held_locks.as_mut() {
                        guards.downgrade_to(initial_scope);
                    }
                    if recovered {
                        let retry_held_creator = held_locks
                            .as_ref()
                            .is_some_and(HeldCommandLocks::holds_creator);
                        return self
                            .dispatch(command, params, data_root, domain, retry_held_creator)
                            .await;
                    }
                    return Err(err);
                }

                if !self.auto_takeover_on_read
                    || semantics != CommandSemantics::Read
                    || !matches!(
                        err.code.as_str(),
                        "LOGIN_REQUIRED" | "VERIFICATION_REQUIRED"
                    )
                {
                    return Err(err);
                }
                let kind = {
                    let mut guard = self.session_for_domain(domain).lock().await;
                    guard.detect_verification_kind().await.ok().flatten()
                };
                if err.code == "VERIFICATION_REQUIRED" && kind.is_none() {
                    return Err(err);
                }
                if !self.fake_browser {
                    let in_cooldown = self
                        .last_failed_takeover_at
                        .lock()
                        .expect("takeover cooldown mutex poisoned")
                        .is_some_and(|ts| ts.elapsed() < Duration::from_secs(120));
                    if in_cooldown {
                        return Err(err);
                    }
                }
                // Upgrade cleanly to ExclusiveAll (`Chat -> Creator -> Web`) before restarting
                // Chrome in headed takeover mode so no sibling domain tab is interrupted mid-flight.
                *held_locks = None;
                let exclusive = self
                    .acquire_locks(CommandLockScope::ExclusiveAll, lock_deadline)
                    .await
                    .map_err(|()| err.clone())?;
                *held_locks = Some(exclusive);

                let takeover_res = {
                    let mut guard = self.chat_session.lock().await;
                    guard
                        .ensure_authenticated(AuthPolicy::InteractiveTakeover {
                            timeout: self.takeover_timeout,
                            poll_interval: Duration::from_millis(500),
                        })
                        .await
                };
                match takeover_res {
                    Ok(_) => {
                        *self
                            .last_failed_takeover_at
                            .lock()
                            .expect("takeover cooldown mutex poisoned") = None;
                    }
                    Err(takeover_err) => {
                        *self
                            .last_failed_takeover_at
                            .lock()
                            .expect("takeover cooldown mutex poisoned") = Some(Instant::now());
                        return Err(takeover_err);
                    }
                }
                // Restore original lock scope before retrying so `LockFree` commands (e.g.
                // `chat.watch`, which locks `chat_lock` internally) never self-deadlock and
                // sibling domain locks are released immediately after takeover finishes.
                if initial_scope == CommandLockScope::LockFree {
                    *held_locks = None;
                } else if let Some(guards) = held_locks.as_mut() {
                    guards.downgrade_to(initial_scope);
                }
                let retry_held_creator = held_locks
                    .as_ref()
                    .is_some_and(HeldCommandLocks::holds_creator);
                self.dispatch(command, params, data_root, domain, retry_held_creator)
                    .await
            }
        }
    }

    async fn inspect_status_nonblocking(&self) -> doudou_cdp::SessionStatus {
        self.status_session.status().await
    }

    async fn dispatch(
        &self,
        command: &str,
        params: &Value,
        data_root: &Path,
        domain: TabDomain,
        held_creator_lock: bool,
    ) -> Result<Value> {
        let domain_session = self.session_for_domain(domain);
        match command {
            "ping" => Ok(json!({
                "pong": true,
                "pid": std::process::id(),
            })),
            "status" => {
                let browser = self.inspect_status_nonblocking().await;
                let (active, active_list) = {
                    let guard = self
                        .active_requests
                        .lock()
                        .expect("active_requests lock poisoned");
                    (guard.first().cloned(), guard.clone())
                };
                let last_completed = self
                    .last_completed_at
                    .lock()
                    .expect("last_completed_at lock poisoned")
                    .clone();
                Ok(json!({
                    "pid": std::process::id(),
                    "profile_id": self.paths.profile_id,
                    "data_root": self.data_root.display().to_string(),
                    "queue_count": self.queue_count.load(Ordering::SeqCst),
                    "active_watchers": self.active_watchers.load(Ordering::SeqCst),
                    "active_request": active,
                    "active_requests": active_list,
                    "domain_locks": {
                        "chat": self.chat_lock.try_lock().is_err(),
                        "creator": self.creator_lock.try_lock().is_err(),
                        "web": self.web_lock.try_lock().is_err(),
                    },
                    "idle_timeout_seconds": self.idle_timeout.as_secs_f64(),
                    "last_completed_at": last_completed,
                    "browser": browser,
                }))
            }
            "browser.visible" => {
                let visible = params
                    .get("visible")
                    .and_then(Value::as_bool)
                    .unwrap_or(true);
                let target = if visible {
                    SessionMode::HeadedTakeover
                } else {
                    SessionMode::Headless
                };
                let mut guard = self.chat_session.lock().await;
                let transition = guard
                    .switch_mode(target, PreserveUrl::KeepDouyinUrl)
                    .await?;
                let status = guard.status().await;
                Ok(json!({
                    "visible": visible,
                    "mode": session_mode_label(status.mode),
                    "transition": transition,
                    "status": status,
                }))
            }
            "page.open" => {
                let url = params.get("url").and_then(Value::as_str).unwrap_or("");
                let target_domain = classify_broker_open_url(url)?;
                let mut guard = self.session_for_domain(target_domain).lock().await;
                let nav = guard.navigate_douyin(url).await?;
                Ok(serde_json::to_value(nav).unwrap_or(Value::Null))
            }
            "chat.watch" => {
                crate::features::chat::watch_with_context(
                    &self.chat_session,
                    Some(&self.chat_lock),
                    Some((&self.home, data_root, &self.profile_name)),
                    params,
                )
                .await
            }
            "live.watch" => {
                crate::features::live::watch_with_context(
                    &self.web_session,
                    Some(&self.web_lock),
                    Some((&self.home, data_root, &self.profile_name)),
                    params,
                )
                .await
            }
            "login.wait" => {
                let timeout_secs = params
                    .get("timeout_seconds")
                    .and_then(Value::as_f64)
                    .unwrap_or(600.0)
                    .clamp(0.1, MAX_COMMAND_TIMEOUT_SECONDS);
                let mut guard = self.chat_session.lock().await;
                let auth = guard
                    .ensure_authenticated(AuthPolicy::InteractiveTakeover {
                        timeout: Duration::from_secs_f64(timeout_secs),
                        poll_interval: Duration::from_millis(250),
                    })
                    .await?;
                Ok(json!({
                    "status": "ready",
                    "login": auth,
                }))
            }
            "shutdown" => {
                self.trigger_stop();
                Ok(json!({ "stopping": true }))
            }
            _ => {
                let creator_fast_session = held_creator_lock.then_some(&self.creator_session);
                if let Some(handler) = &self.handler
                    && let Some(handled) = handler
                        .handle_with_context(
                            command,
                            params,
                            BrokerDispatchContext {
                                session: domain_session,
                                creator_session: creator_fast_session,
                                home: &self.home,
                                data_root,
                                profile_name: &self.profile_name,
                            },
                        )
                        .await?
                {
                    return Ok(handled);
                }
                match command {
                    "session.status" => {
                        let status = self.inspect_status_nonblocking().await;
                        Ok(json!({
                            "status": "ok",
                            "browser": status,
                        }))
                    }
                    "session.refresh" => {
                        let mut guard = self.chat_session.lock().await;
                        let login = guard.ensure_authenticated(AuthPolicy::FailFast).await?;
                        let status = guard.status().await;
                        Ok(json!({
                            "status": "ready",
                            "initialization_count": status.context_generation,
                            "page_url": status.page_url,
                            "login": login,
                        }))
                    }
                    _ => Err(DoudouError::new(
                        "BROKER_COMMAND_UNKNOWN",
                        format!("Unknown broker command: {command}."),
                    )),
                }
            }
        }
    }
}

struct QueueDecrementGuard<'a>(&'a AtomicUsize);

impl Drop for QueueDecrementGuard<'_> {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::SeqCst);
    }
}

struct ActiveRequestGuard<'a> {
    slot: &'a Mutex<Vec<String>>,
    request_id: String,
}

impl<'a> ActiveRequestGuard<'a> {
    fn new(slot: &'a Mutex<Vec<String>>, request_id: String) -> Self {
        slot.lock()
            .expect("active_requests lock poisoned")
            .push(request_id.clone());
        Self { slot, request_id }
    }
}

impl Drop for ActiveRequestGuard<'_> {
    fn drop(&mut self) {
        if let Ok(mut guard) = self.slot.lock() {
            guard.retain(|id| id != &self.request_id);
        }
    }
}

fn error_response(request_id: Option<&str>, err: &DoudouError) -> Value {
    match request_id {
        Some(id) => json!({
            "ok": false,
            "request_id": id,
            "error": err.as_event(),
        }),
        None => json!({
            "ok": false,
            "error": err.as_event(),
        }),
    }
}

fn generate_token() -> String {
    let mut bytes = [0u8; 48];
    rand::rng().fill_bytes(&mut bytes);
    URL_SAFE_NO_PAD.encode(bytes)
}

fn session_mode_label(mode: SessionMode) -> &'static str {
    match mode {
        SessionMode::Headless => "headless",
        SessionMode::HeadedTakeover => "headed_takeover",
        SessionMode::Fake => "fake",
    }
}

async fn handle_tcp_connection(state: Arc<BrokerState>, stream: TcpStream) {
    let _ = stream.set_nodelay(true);
    let (read_half, mut write_half) = stream.into_split();
    let mut reader = BufReader::new(read_half);

    let read_outcome = read_bounded_line(&mut reader, MAX_FRAME_BYTES).await;
    let read_overflow = matches!(&read_outcome, Err(err) if err.code == "BROKER_FRAME_TOO_LARGE");
    let response = match read_outcome {
        Ok(None) => error_response(
            None,
            &DoudouError::new("BROKER_REQUEST_INVALID", "The broker request is empty."),
        ),
        Ok(Some(line)) => match serde_json::from_slice::<Value>(&line) {
            Ok(request) => {
                let supplied = request
                    .get("token")
                    .and_then(Value::as_str)
                    .unwrap_or_default();
                if constant_time_eq(supplied, &state.token) {
                    state.execute(&request).await
                } else {
                    error_response(
                        None,
                        &DoudouError::new("BROKER_AUTH_FAILED", "Broker authentication failed."),
                    )
                }
            }
            Err(_) => error_response(
                None,
                &DoudouError::new(
                    "BROKER_REQUEST_INVALID",
                    "The broker request is not valid JSON.",
                ),
            ),
        },
        Err(err) => error_response(None, &err),
    };

    if let Ok(mut encoded) = serde_json::to_vec(&response) {
        encoded.push(b'\n');
        let _ = write_half.write_all(&encoded).await;
        let _ = write_half.flush().await;
    }
    let _ = write_half.shutdown().await;

    // Lingering close on oversized frames: drain remaining client bytes briefly so Windows TCP
    // does not emit an immediate RST that discards the error frame before the client reads it.
    if read_overflow {
        let mut discard = [0u8; 8192];
        let _ = tokio::time::timeout(Duration::from_millis(250), async {
            while matches!(reader.read(&mut discard).await, Ok(n) if n > 0) {}
        })
        .await;
    }
}

/// Running loopback TCP broker server handle.
pub struct BrokerServer {
    state: Arc<BrokerState>,
    descriptor: BrokerDescriptor,
    driver_task: Mutex<Option<JoinHandle<()>>>,
}

impl std::fmt::Debug for BrokerServer {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("BrokerServer")
            .field("profile_id", &self.descriptor.profile_id)
            .field("endpoint", &self.descriptor.endpoint)
            .finish_non_exhaustive()
    }
}

impl BrokerServer {
    /// Start a broker server for `config` with a default [`ChromeSession`].
    pub async fn start(
        config: BrokerServerConfig,
        handler: Option<Arc<dyn BrokerHandler>>,
    ) -> Result<Self> {
        let (_meta, paths) = load_profile(&config.home, &config.data_root, &config.profile_name)?;
        let session = if config.fake_browser {
            MultiTabFakeSession::authenticated(paths).into_chrome_session()
        } else {
            let mut sc = SessionConfig::new(paths)
                .with_mode(SessionMode::Headless)
                .with_chrome_flags(config.chrome_flags.iter().cloned());
            if let Some(bin) = &config.chrome_binary {
                sc = sc.with_chrome_binary(bin.clone());
            }
            ChromeSession::new(sc)
        };
        Self::start_with_session(config, session, handler).await
    }

    /// Start a broker server backed by an explicitly constructed [`ChromeSession`] (e.g. fake page).
    pub async fn start_with_session(
        config: BrokerServerConfig,
        session: ChromeSession,
        handler: Option<Arc<dyn BrokerHandler>>,
    ) -> Result<Self> {
        let data_root = absolutize_path(&config.data_root);
        let home = absolutize_path(&config.home);
        let (meta, paths) = load_profile(&home, &data_root, &config.profile_name)?;
        let canonical_profile_name = meta
            .get("profile_name")
            .and_then(Value::as_str)
            .filter(|s| !s.trim().is_empty())
            .unwrap_or(&config.profile_name)
            .to_owned();

        let mut lock = ProfileLock::new(
            paths.lock.clone(),
            paths.profile_id.clone(),
            data_root.clone(),
            "broker",
        );
        lock.acquire()?;

        let listener = match TcpListener::bind(("127.0.0.1", 0)).await {
            Ok(l) => l,
            Err(err) => {
                lock.release();
                return Err(DoudouError::new(
                    "BROKER_BIND_FAILED",
                    format!("Failed binding broker loopback TCP socket: {err}"),
                ));
            }
        };
        let local_addr = listener.local_addr().map_err(|err| {
            lock.release();
            DoudouError::new(
                "BROKER_BIND_FAILED",
                format!("Failed reading bound broker address: {err}"),
            )
        })?;

        let token = generate_token();
        let identity = current_process_identity();
        let started_at = utc_now();
        let mode_label = session_mode_label(session.mode()).to_owned();

        let endpoint = BrokerEndpoint {
            transport: "tcp".to_owned(),
            host: "127.0.0.1".to_owned(),
            port: local_addr.port(),
        };
        let descriptor = BrokerDescriptor {
            schema: BROKER_DESCRIPTOR_SCHEMA.to_owned(),
            pid: identity.pid,
            process_start: identity.start,
            data_root: data_root.display().to_string(),
            profile_id: paths.profile_id.clone(),
            endpoint,
            token_file: paths
                .broker_token
                .file_name()
                .and_then(|n| n.to_str())
                .unwrap_or("broker.token")
                .to_owned(),
            mode: mode_label,
            browser_version: None,
            created_at: started_at.clone(),
            last_activity_at: started_at.clone(),
            takeover: None,
        };

        if let Err(err) = fs::create_dir_all(&paths.runtime) {
            lock.release();
            return Err(DoudouError::new(
                "IO_ERROR",
                format!("Failed creating runtime directory: {err}"),
            ));
        }
        if let Err(err) = atomic_write_text(&paths.broker_token, &format!("{token}\n"), Some(0o600))
        {
            lock.release();
            return Err(err);
        }
        if let Err(err) = atomic_write_json(&paths.broker_descriptor, &descriptor, Some(0o600)) {
            let _ = fs::remove_file(&paths.broker_token);
            lock.release();
            return Err(err);
        }
        let reg_path = match register_broker(&paths, &descriptor) {
            Ok(path) => Some(path),
            Err(err) => {
                let _ = fs::remove_file(&paths.broker_descriptor);
                let _ = fs::remove_file(&paths.broker_token);
                lock.release();
                return Err(err);
            }
        };

        let status_session = session.for_domain(TabDomain::Chat);
        let creator_session = Arc::new(AsyncMutex::new(session.for_domain(TabDomain::Creator)));
        let web_session = Arc::new(AsyncMutex::new(session.for_domain(TabDomain::Web)));
        let chat_session = Arc::new(AsyncMutex::new(session.for_domain(TabDomain::Chat)));

        let state = Arc::new(BrokerState {
            home,
            data_root,
            profile_name: canonical_profile_name,
            paths,
            idle_timeout: config.idle_timeout,
            takeover_timeout: config.takeover_timeout,
            auto_takeover_on_read: config.auto_takeover_on_read,
            fake_browser: config.fake_browser,
            token,
            status_session,
            chat_session,
            creator_session,
            web_session,
            handler,
            chat_lock: Arc::new(AsyncMutex::new(())),
            creator_lock: Arc::new(AsyncMutex::new(())),
            web_lock: Arc::new(AsyncMutex::new(())),
            queue_count: AtomicUsize::new(0),
            active_watchers: AtomicUsize::new(0),
            active_writes: AtomicUsize::new(0),
            active_requests: Mutex::new(Vec::new()),
            last_completed_monotonic: Mutex::new(Instant::now()),
            last_completed_at: Mutex::new(started_at),
            last_failed_takeover_at: Mutex::new(None),
            last_browser_recovery_at: Mutex::new(None),
            write_results: Mutex::new(ResultCache::default()),
            read_results: Mutex::new(ResultCache::default()),
            stopped: std::sync::atomic::AtomicBool::new(false),
            stop_notify: Notify::new(),
            auth_cancel_notify: Notify::new(),
            registration_path: Mutex::new(reg_path),
            profile_lock: Mutex::new(Some(lock)),
        });

        let driver_state = Arc::clone(&state);
        let driver_task = tokio::spawn(async move {
            run_broker_loop(driver_state, listener).await;
        });

        info!(
            profile = %descriptor.profile_id,
            port = descriptor.endpoint.port,
            "broker server started"
        );

        Ok(Self {
            state,
            descriptor,
            driver_task: Mutex::new(Some(driver_task)),
        })
    }

    /// Return the broker descriptor written to `broker.json`.
    pub fn descriptor(&self) -> &BrokerDescriptor {
        &self.descriptor
    }

    /// Return the broker loopback TCP endpoint.
    pub fn endpoint(&self) -> &BrokerEndpoint {
        &self.descriptor.endpoint
    }

    /// Return the per-broker authentication token.
    pub fn token(&self) -> &str {
        &self.state.token
    }

    /// Return `true` when the broker has been signalled to stop.
    pub fn is_stopped(&self) -> bool {
        self.state.is_stopped()
    }

    /// Return `true` when any domain command lock is currently held.
    pub fn is_command_locked(&self) -> bool {
        self.state.any_domain_locked()
    }

    /// Return the oldest currently executing `request_id`, if any.
    pub fn active_request(&self) -> Option<String> {
        self.state
            .active_requests
            .lock()
            .expect("active_requests lock poisoned")
            .first()
            .cloned()
    }

    /// Return all currently executing `request_id`s across active domain tabs.
    pub fn active_requests(&self) -> Vec<String> {
        self.state
            .active_requests
            .lock()
            .expect("active_requests lock poisoned")
            .clone()
    }

    /// Access the primary [`TabDomain::Chat`] browser session handle.
    pub fn session(&self) -> &Arc<AsyncMutex<ChromeSession>> {
        &self.state.chat_session
    }

    /// Access the browser session handle for a specific [`TabDomain`].
    pub fn domain_session(&self, domain: TabDomain) -> &Arc<AsyncMutex<ChromeSession>> {
        self.state.session_for_domain(domain)
    }

    /// Execute an in-process authenticated broker request directly (bypassing TCP framing).
    pub async fn execute(&self, request: &Value) -> Value {
        self.state.execute(request).await
    }

    /// Signal the broker to stop gracefully.
    pub fn request_shutdown(&self) {
        self.state.trigger_stop();
    }

    /// Wait until the broker loop exits (due to idle timeout or shutdown) and cleanup finishes.
    pub async fn wait_stopped(&self) {
        let handle = self
            .driver_task
            .lock()
            .expect("driver_task lock poisoned")
            .take();
        if let Some(task) = handle {
            let _ = task.await;
        }
    }

    /// Gracefully shut down the broker and wait until all runtime files and locks are released.
    pub async fn close(&self) {
        self.state.trigger_stop();
        self.wait_stopped().await;
    }
}

impl Drop for BrokerServer {
    fn drop(&mut self) {
        self.state.trigger_stop();
    }
}

async fn run_broker_loop(state: Arc<BrokerState>, listener: TcpListener) {
    let idle_interval =
        Duration::from_secs_f64((state.idle_timeout.as_secs_f64() / 10.0).clamp(0.02, 5.0));
    let mut idle_tick = tokio::time::interval(idle_interval);
    // Skip the immediate first tick so idle timeout counts from after startup.
    idle_tick.tick().await;

    let mut connection_tasks: Vec<JoinHandle<()>> = Vec::new();

    loop {
        if state.is_stopped() {
            break;
        }
        tokio::select! {
            accepted = listener.accept() => {
                match accepted {
                    Ok((stream, _peer)) => {
                        let conn_state = Arc::clone(&state);
                        connection_tasks.push(tokio::spawn(async move {
                            handle_tcp_connection(conn_state, stream).await;
                        }));
                    }
                    Err(err) => {
                        warn!(error = %err, "broker accept error");
                        tokio::time::sleep(Duration::from_millis(20)).await;
                    }
                }
            }
            _ = idle_tick.tick() => {
                let locked = state.any_domain_locked();
                let queued = state.queue_count.load(Ordering::SeqCst);
                let watchers = state.active_watchers.load(Ordering::SeqCst);
                let idle_for = state
                    .last_completed_monotonic
                    .lock()
                    .expect("last_completed_monotonic lock poisoned")
                    .elapsed();
                if !locked && queued == 0 && watchers == 0 && idle_for >= state.idle_timeout {
                    debug!(
                        profile = %state.paths.profile_id,
                        idle_ms = idle_for.as_millis(),
                        "broker idle timeout reached; shutting down"
                    );
                    state.trigger_stop();
                    break;
                }
            }
            () = state.stop_notify.notified() => {
                if state.is_stopped() {
                    break;
                }
            }
        }
        connection_tasks.retain(|handle| !handle.is_finished());
    }

    // Drain active client handlers before tearing down resources (giving in-flight writes time
    // to finalize their plan status & receipts cleanly before Chrome or ProfileLock is closed).
    for task in connection_tasks {
        let drain_budget = if state.active_writes.load(Ordering::SeqCst) > 0 {
            Duration::from_secs(60)
        } else {
            Duration::from_secs(2)
        };
        let _ = tokio::time::timeout(drain_budget, task).await;
    }
    state.cleanup().await;
}
