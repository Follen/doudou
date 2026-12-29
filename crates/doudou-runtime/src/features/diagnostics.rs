//! Runtime environment `doctor`, chat/video protocol and accessibility probes,
//! and headed protocol capture diagnostics.

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::future::Future;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use doudou_cdp::{
    AuthPolicy, AxNode, CHROME_FLAGS_ENV, CdpBrowser, CdpPageOps, ChromeLaunchOptions,
    ChromeSession, EvalWorld, LaunchMode, PreserveUrl, SessionMode, discover_all_chromes,
    discover_chrome, is_linux_container, is_running_as_root, parse_chrome_flags,
};
use doudou_core::{
    DoudouError, Result, absolutize_path, atomic_write_bytes, atomic_write_json, is_dir_writable,
    profile_paths, random_id, read_json, sha256_bytes, sha256_str, utc_now,
};
use doudou_storage::list_profiles;
use serde_json::{Value, json};
use tokio::sync::Mutex as AsyncMutex;

use crate::broker::client::BrokerClient;
use crate::broker::protocol::CommandSemantics;
use crate::broker::registry::list_brokers;
use crate::lock::lock_is_live;

/// Options controlling [`doctor`] runtime health checks.
#[derive(Debug, Clone, Default)]
pub struct DoctorOptions {
    /// When `true`, launch a real headless Chrome into a temporary profile directory and verify
    /// CDP isolated-world evaluation works without `Runtime.enable`.
    pub launch_probe: bool,
    /// Optional explicit Chrome executable override for discovery and launch probing.
    pub chrome_binary: Option<PathBuf>,
    /// Additional Chrome launch flags forwarded to the launch probe (e.g. `--no-sandbox`).
    pub chrome_flags: Vec<String>,
}

impl DoctorOptions {
    /// Construct default options (no live Chrome launch probe).
    pub fn new() -> Self {
        Self::default()
    }

    /// Enable or disable the live headless Chrome launch probe.
    #[must_use]
    pub fn with_launch_probe(mut self, launch_probe: bool) -> Self {
        self.launch_probe = launch_probe;
        self
    }

    /// Override the Chrome binary path used during probing.
    #[must_use]
    pub fn with_chrome_binary(mut self, binary: PathBuf) -> Self {
        self.chrome_binary = Some(binary);
        self
    }

    /// Append extra Chrome launch flags used during probing.
    #[must_use]
    pub fn with_chrome_flags(mut self, flags: impl IntoIterator<Item = String>) -> Self {
        self.chrome_flags.extend(flags);
        self
    }
}

async fn run_launch_probe(chrome_binary: Option<&Path>, chrome_flags: &[String]) -> Value {
    let temp_root =
        std::env::temp_dir().join(format!("doudou-launch-probe-{}", random_id("probe")));
    let mut opts = ChromeLaunchOptions::new(temp_root.clone(), LaunchMode::Headless)
        .with_startup_timeout(Duration::from_secs(20))
        .with_extra_args(chrome_flags.iter().cloned());
    if let Some(bin) = chrome_binary {
        opts = opts.with_binary(bin.to_path_buf());
    }

    let result = async {
        let mut browser = CdpBrowser::launch(opts).await?;
        let endpoint = browser.process().endpoint().clone();
        let page = browser.open_page().await?;
        let sum = page.eval_json("1 + 1", EvalWorld::Isolated).await?;
        let webdriver = page
            .eval_json(
                "typeof navigator.webdriver === 'undefined' || navigator.webdriver === false",
                EvalWorld::Isolated,
            )
            .await?;
        let _ = page.close().await;
        let _ = browser.close().await;
        Ok::<Value, DoudouError>(json!({
            "ok": sum == json!(2),
            "cdp_port": endpoint.port,
            "browser_version": endpoint.browser_version,
            "isolated_eval_ok": sum == json!(2),
            "webdriver_hidden": webdriver == json!(true),
            "runtime_enable_used": false,
        }))
    }
    .await;

    let _ = fs::remove_dir_all(&temp_root);
    match result {
        Ok(report) => report,
        Err(err) => json!({
            "ok": false,
            "error_code": err.code,
            "message": err.message,
            "details": err.details,
        }),
    }
}

/// Inspect Doudou runtime readiness: `doudou_home` writability, `data_root` writability,
/// Chrome discovery/version, optional live headless CDP launch probe, profiles, and active brokers.
pub async fn doctor(home: &Path, data_root: &Path, options: &DoctorOptions) -> Result<Value> {
    let home = absolutize_path(home);
    let data_root = absolutize_path(data_root);
    let home_writable = is_dir_writable(&home);
    let data_root_writable = if data_root == home {
        home_writable
    } else {
        is_dir_writable(&data_root)
    };

    let discovered_all = discover_all_chromes();
    let env_bin = std::env::var(doudou_cdp::CHROME_BIN_ENV).ok();
    let has_env_override = env_bin
        .as_deref()
        .map(str::trim)
        .is_some_and(|s| !s.is_empty());
    let primary_chrome_bin = match &options.chrome_binary {
        Some(bin) => doudou_cdp::discover_chrome_with(Some(&bin.to_string_lossy()), &[]),
        None if has_env_override => discover_chrome(),
        None => discovered_all
            .first()
            .cloned()
            .map_or_else(discover_chrome, Ok),
    };

    let launch_probe = if options.launch_probe {
        Some(run_launch_probe(options.chrome_binary.as_deref(), &options.chrome_flags).await)
    } else {
        None
    };
    let running_as_root = is_running_as_root();
    let in_linux_container = is_linux_container();
    let env_chrome_flags = std::env::var(CHROME_FLAGS_ENV)
        .ok()
        .map(|raw| parse_chrome_flags(&raw))
        .unwrap_or_default();
    let mut effective_extra_flags = Vec::new();
    if running_as_root {
        effective_extra_flags.push("--no-sandbox".to_owned());
    }
    if running_as_root || in_linux_container {
        effective_extra_flags.push("--disable-dev-shm-usage".to_owned());
    }
    for flag in env_chrome_flags
        .into_iter()
        .chain(options.chrome_flags.iter().cloned())
    {
        if !effective_extra_flags.contains(&flag) {
            effective_extra_flags.push(flag);
        }
    }
    let launch_verified = launch_probe
        .as_ref()
        .and_then(|p| p.get("ok"))
        .and_then(Value::as_bool)
        .unwrap_or(false);

    let (chrome_ok, chrome_report) = match primary_chrome_bin {
        Ok(bin) => (
            true,
            json!({
                "available": true,
                "launch_verified": launch_verified,
                "path": bin.path.display().to_string(),
                "brand": bin.brand,
                "version": bin.version,
                "source": bin.source,
                "running_as_root": running_as_root,
                "in_linux_container": in_linux_container,
                "extra_flags": effective_extra_flags,
            }),
        ),
        Err(err) => (
            false,
            json!({
                "available": false,
                "launch_verified": false,
                "error_code": err.code,
                "message": err.message,
            }),
        ),
    };

    let (profiles_ok, profiles, profiles_error) =
        match list_profiles(&home, &data_root, lock_is_live) {
            Ok(items) => (true, items, None),
            Err(err) => (
                false,
                Vec::new(),
                Some(json!({
                    "error_code": err.code,
                    "message": err.message,
                })),
            ),
        };
    let (mut brokers_ok, mut brokers, brokers_error) = match list_brokers(&home) {
        Ok(items) => (true, items, None),
        Err(err) => (
            false,
            Vec::new(),
            Some(json!({
                "error_code": err.code,
                "message": err.message,
            })),
        ),
    };

    // Probe each live broker's TCP status & CDP tab health (bounded, never auto-starts).
    for item in &mut brokers {
        let Some(profile_id) = item.get("profile_id").and_then(Value::as_str) else {
            continue;
        };
        let broker_root = item
            .get("data_root")
            .and_then(Value::as_str)
            .map_or_else(|| data_root.clone(), PathBuf::from);
        let probe = match BrokerClient::from_stored_profile_id(&home, &broker_root, profile_id) {
            Ok(client) => tokio::time::timeout(
                Duration::from_secs(4),
                client.request_async("status", json!({}), CommandSemantics::Read, None, false),
            )
            .await
            .ok()
            .and_then(Result::ok),
            Err(_) => None,
        };
        let (responsive, browser_healthy, unresponsive_tabs) = match probe {
            Some(resp) => {
                let browser = resp.pointer("/result/browser");
                let b_healthy = browser
                    .and_then(|b| b.get("healthy"))
                    .and_then(Value::as_bool)
                    .unwrap_or(true);
                let bad_tabs: Vec<String> = browser
                    .and_then(|b| b.get("tabs"))
                    .and_then(Value::as_object)
                    .map(|tabs| {
                        tabs.iter()
                            .filter(|(_, tab)| {
                                tab.get("open").and_then(Value::as_bool).unwrap_or(false)
                                    && !tab
                                        .get("responsive")
                                        .and_then(Value::as_bool)
                                        .unwrap_or(true)
                            })
                            .map(|(name, _)| name.clone())
                            .collect()
                    })
                    .unwrap_or_default();
                (true, Some(b_healthy && bad_tabs.is_empty()), bad_tabs)
            }
            None => (false, None, Vec::new()),
        };
        let healthy = responsive && browser_healthy.unwrap_or(false);
        if !healthy {
            brokers_ok = false;
        }
        if let Some(obj) = item.as_object_mut() {
            obj.insert("responsive".to_owned(), json!(responsive));
            obj.insert("browser_healthy".to_owned(), json!(browser_healthy));
            obj.insert("unresponsive_tabs".to_owned(), json!(unresponsive_tabs));
            obj.insert("healthy".to_owned(), json!(healthy));
        }
    }

    let probe_ok = launch_probe
        .as_ref()
        .is_none_or(|p| p.get("ok").and_then(Value::as_bool).unwrap_or(false));
    let overall_ok =
        home_writable && data_root_writable && chrome_ok && probe_ok && profiles_ok && brokers_ok;

    Ok(json!({
        "schema": "doudou.doctor.v2",
        "checked_at": utc_now(),
        "status": if overall_ok { "ok" } else { "degraded" },
        "ok": overall_ok,
        "home": {
            "path": home.display().to_string(),
            "writable": home_writable,
        },
        "data_root": {
            "path": data_root.display().to_string(),
            "writable": data_root_writable,
        },
        "chrome": chrome_report,
        "chrome_candidates_count": discovered_all.len(),
        "launch_probe": launch_probe,
        "profiles": {
            "ok": profiles_ok,
            "count": profiles.len(),
            "items": profiles,
            "error": profiles_error,
        },
        "brokers": {
            "ok": brokers_ok,
            "count": brokers.len(),
            "items": brokers,
            "error": brokers_error,
        },
    }))
}

async fn doctor_stage<T, Fut>(name: &str, timeout_secs: u64, fut: Fut) -> Result<T>
where
    Fut: Future<Output = Result<T>>,
{
    match tokio::time::timeout(Duration::from_secs(timeout_secs), fut).await {
        Ok(res) => res,
        Err(_) => Err(DoudouError::new(
            "PAGE_DOCTOR_STAGE_TIMEOUT",
            "A bounded Page Doctor stage exceeded its time limit.",
        )
        .with_details(json!({
            "stage": name,
            "timeout_seconds": timeout_secs,
        }))),
    }
}

/// Run bounded readiness probes on the active page and persist a comparable report.
pub async fn ui_probe(
    session: &Arc<AsyncMutex<ChromeSession>>,
    home: &Path,
    data_root: &Path,
    profile: &str,
    params: &Value,
) -> Result<Value> {
    let data_root = absolutize_path(data_root);
    let paths = profile_paths(home, &data_root, profile)?;
    let report_root = paths.diagnostics.join("page-doctor");
    let baseline = load_baseline_report(params["baseline"].as_str(), &data_root, &report_root)?;
    let previous_sha = baseline.as_ref().and_then(extract_report_script_sha);
    let exercise = params["conversation"]
        .as_str()
        .map(str::trim)
        .filter(|s| !s.is_empty());
    if exercise.is_some()
        && params["domain"]
            .as_str()
            .is_some_and(|d| !d.trim().is_empty() && d.trim() != "chat")
    {
        return Err(DoudouError::new(
            "INVALID_PARAMS",
            "--conversation exercise is only supported on the chat tab domain.",
        ));
    }
    let mut guard = session.lock().await;
    if exercise.is_some() && guard.domain() != doudou_cdp::TabDomain::Chat {
        return Err(DoudouError::new(
            "INVALID_PARAMS",
            "--conversation exercise requires a TabDomain::Chat session handle.",
        ));
    }
    if exercise.is_some()
        && !guard
            .ensure_page()
            .await?
            .current_url()
            .await?
            .starts_with("https://www.douyin.com/chat")
    {
        doctor_stage("open_chat", 60, guard.navigate_douyin("/chat")).await?;
    }
    let login = doctor_stage(
        "ensure_ready",
        60,
        guard.ensure_authenticated(AuthPolicy::FailFast),
    )
    .await?;
    let status = guard.status().await;
    let page = guard.ensure_page().await?;
    let mut nodes = doctor_stage("accessibility", 10, guard.ax_tree()).await?;
    let exercise_result = if let Some(name) = exercise {
        let id = conversation_row(&nodes, name)?;
        doctor_stage("conversation_select", 10, guard.click_ax_node(id)).await?;
        nodes = doctor_stage("accessibility", 10, guard.ax_tree()).await?;
        let heading_visible = nodes
            .iter()
            .any(|n| !n.ignored && n.role == "heading" && n.name.trim() == name);
        let composer_visible = nodes.iter().any(|n| !n.ignored && n.role == "textbox");
        json!({"capability": "chat.conversation.open", "conversation": name, "dom_operations": 1,
            "clicked": true, "selected": (heading_visible || composer_visible).then_some(true)})
    } else {
        Value::Null
    };
    let shape = doctor_stage(
        "page_shape",
        10,
        page.eval_json(
            r"(() => ({
            url_path: location.pathname,
            webdriver_hidden: navigator.webdriver === undefined || navigator.webdriver === false,
            bdms_present: typeof window.bdms !== 'undefined' ? window.bdms != null : null,
            scripts: Array.from(document.scripts, s => s.src).filter(Boolean).map(src => {
                const url = new URL(src); return url.origin + url.pathname;
            })
        }))()",
            EvalWorld::Isolated,
        ),
    )
    .await?;
    let scripts: BTreeSet<_> = shape["scripts"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(Value::as_str)
        .collect();
    let script_set_sha256 = sha256_str(&scripts.iter().copied().collect::<Vec<_>>().join("\n"));
    let script_set_changed = previous_sha
        .as_ref()
        .is_some_and(|old| old != &script_set_sha256);
    let on_chat = shape["url_path"]
        .as_str()
        .is_some_and(|p| p == "/chat" || p.starts_with("/chat/"));
    let envelope_present = on_chat.then(|| guard.captured_im_envelope().is_some());
    let mut roles = BTreeMap::<&str, usize>::new();
    for n in nodes.iter().filter(|n| !n.ignored) {
        if matches!(
            n.role.as_str(),
            "button"
                | "textbox"
                | "searchbox"
                | "tab"
                | "link"
                | "checkbox"
                | "combobox"
                | "radio"
                | "switch"
                | "menuitem"
                | "option"
                | "spinbutton"
                | "slider"
        ) {
            *roles.entry(&n.role).or_default() += 1;
        }
    }
    let accessibility_ready = nodes.iter().any(|n| !n.ignored && n.role != "RootWebArea");
    let webdriver_hidden = shape["webdriver_hidden"].as_bool();
    // Page-owned globals can be invisible in an isolated world. Keep the observed
    // global and the presence of a BDMS script separate in the report.
    let bdms_present = shape["bdms_present"].as_bool();
    let drift = !accessibility_ready
        || webdriver_hidden != Some(true)
        || envelope_present == Some(false)
        || bdms_present == Some(false);
    let record = json!({
        "schema": "doudou.page-doctor.v1", "completed_at": utc_now(), "profile_id": profile,
        "ready": { "status": "ready", "login": login, "page_url": status.page_url, "initialization_count": status.context_generation, "tabs": status.tabs },
        "page": { "url_path": shape["url_path"] }, "exercise": exercise, "exercise_result": exercise_result,
        "stealth": { "webdriver_hidden": webdriver_hidden, "runtime_enable_used": false },
        "protocol": { "bdms_present": bdms_present, "bdms_observation_world": "isolated",
            "bdms_script_present": scripts.iter().any(|src| src.to_ascii_lowercase().contains("bdms")),
            "im_envelope_present": envelope_present },
        "accessibility": { "ready": accessibility_ready, "node_count": nodes.len(),
            "interactive_count": roles.values().sum::<usize>(), "interactive_roles": roles },
        "adapter_status": if drift { "drifted" } else { "compatible" },
        "adapter_error_code": drift.then_some("PAGE_ADAPTER_DRIFTED"),
        "script_count": scripts.len(), "script_set_sha256": script_set_sha256,
        "previous_script_set_sha256": previous_sha, "script_set_changed": script_set_changed,
        "bundle_changed": script_set_changed, "react_fiber_traversal": false,
    });
    drop(guard);
    let report_file = report_root.join(random_id("doctor")).join("report.json");
    atomic_write_json(&report_file, &record, None)?;
    let mut out = record;
    out["status"] = json!(if drift { "adapter_drifted" } else { "ok" });
    out["report"] = json!(report_file.strip_prefix(&data_root).unwrap_or(&report_file));
    out["report_path"] = json!(absolutize_path(&report_file));
    Ok(out)
}

// A row can carry its accessible name directly or expose the name in a descendant.
// Modern Douyin `/chat` (VMOK IM module) renders `[data-e2e="conversation-item"]` as
// generic divs without `role="listitem"`, so fall back to a unique visible `StaticText`
// label node when no ARIA listitem ancestor matches.
fn conversation_row(nodes: &[AxNode], name: &str) -> Result<i64> {
    let by_id: BTreeMap<_, _> = nodes.iter().map(|n| (n.node_id.as_str(), n)).collect();
    let mut aria_matches = BTreeSet::new();
    let mut text_matches = BTreeSet::new();
    for label in nodes.iter().filter(|n| !n.ignored && n.name.trim() == name) {
        let mut candidate = Some(label);
        while let Some(n) = candidate {
            if matches!(n.role.as_str(), "listitem" | "option" | "treeitem") {
                if !n.ignored
                    && !n.disabled
                    && let Some(id) = n.backend_dom_node_id
                {
                    aria_matches.insert(id);
                }
                break;
            }
            candidate = n
                .parent_id
                .as_ref()
                .and_then(|id| by_id.get(id.as_str()).copied());
        }
        if label.role == "StaticText"
            && !label.disabled
            && let Some(id) = label.backend_dom_node_id.or_else(|| {
                label
                    .parent_id
                    .as_deref()
                    .and_then(|pid| by_id.get(pid))
                    .filter(|p| !p.ignored && !p.disabled)
                    .and_then(|p| p.backend_dom_node_id)
            })
        {
            text_matches.insert(id);
        }
    }
    let matches = if aria_matches.is_empty() {
        text_matches
    } else {
        aria_matches
    };
    if matches.len() == 1
        && let Some(id) = matches.first()
    {
        return Ok(*id);
    }
    Err(DoudouError::new(
        "PAGE_ADAPTER_DRIFTED",
        "Could not resolve a unique accessible conversation row.",
    )
    .with_details(json!({"match_count": matches.len()})))
}

/// Inspect chat readiness and optionally open one conversation.
pub async fn diagnose_chat(
    session: &Arc<AsyncMutex<ChromeSession>>,
    home: &Path,
    data_root: &Path,
    profile: &str,
    conversation: Option<&str>,
) -> Result<Value> {
    {
        let mut guard = session.lock().await;
        let _ = guard.navigate_douyin("https://www.douyin.com/chat").await?;
    }
    let params = match conversation {
        Some(name) => json!({ "conversation": name }),
        None => json!({}),
    };
    ui_probe(session, home, data_root, profile, &params).await
}

/// Navigate to a video and inspect the page's protocol and accessibility readiness.
pub async fn diagnose_video(
    session: &Arc<AsyncMutex<ChromeSession>>,
    home: &Path,
    data_root: &Path,
    profile: &str,
    aweme_id: &str,
) -> Result<Value> {
    {
        let mut guard = session.lock().await;
        let _ = guard
            .navigate_douyin(&format!("https://www.douyin.com/video/{aweme_id}"))
            .await?;
    }
    ui_probe(session, home, data_root, profile, &json!({})).await
}

/// Switch into headed mode, wait for one complete `/v1/message/send` Protobuf exchange,
/// restore headless mode, and persist `request.bin`, `response.bin`, and `manifest.json`.
pub async fn protocol_capture(
    session: &Arc<AsyncMutex<ChromeSession>>,
    home: &Path,
    data_root: &Path,
    profile: &str,
    timeout_seconds: f64,
) -> Result<Value> {
    const SEND: &str = "/v1/message/send";
    let mut guard = session.lock().await;
    guard
        .switch_mode(SessionMode::HeadedTakeover, PreserveUrl::KeepDouyinUrl)
        .await?;
    let setup = async {
        guard.ensure_authenticated(AuthPolicy::FailFast).await?;
        let buffer = guard
            .ensure_page()
            .await?
            .enable_network_capture(vec![SEND.to_owned()])
            .await?;
        let previous = buffer.request_ids();
        Ok::<_, DoudouError>((buffer, previous))
    }
    .await;
    drop(guard);
    let result = match setup {
        Ok((buffer, previous)) => {
            let is_send = |e: &doudou_cdp::CapturedNetworkExchange| {
                !previous.contains(&e.request_id)
                    && !e.method.eq_ignore_ascii_case("OPTIONS")
                    && url::Url::parse(&e.url)
                        .is_ok_and(|url| url.path().trim_end_matches('/') == SEND)
            };
            buffer
                .wait_for(Duration::from_secs_f64(timeout_seconds.max(0.1)), |e| {
                    is_send(e) && e.response_body.is_some() && e.status.is_some()
                })
                .await;
            Ok(buffer.filter_cloned(is_send))
        }
        Err(err) => Err(err),
    };
    session
        .lock()
        .await
        .switch_mode(SessionMode::Headless, PreserveUrl::KeepDouyinUrl)
        .await?;
    let exchanges = result?;
    let response_count = exchanges
        .iter()
        .filter(|e| e.response_body.is_some() && e.status.is_some())
        .count();
    let complete = exchanges.first().and_then(|e| {
        Some((
            e,
            e.request_body.as_ref()?,
            e.response_body.as_ref()?,
            e.status?,
        ))
    });
    let Some((exchange, request, response, status)) = complete.filter(|_| exchanges.len() == 1)
    else {
        return Err(DoudouError::new(
            "CAPTURE_INCOMPLETE",
            "Expected exactly one complete page send.",
        )
        .with_details(
            json!({ "request_count": exchanges.len(), "response_count": response_count }),
        ));
    };
    let url = url::Url::parse(&exchange.url)
        .map_err(|e| DoudouError::new("INVALID_URL", e.to_string()))?;
    let endpoint = json!({"origin": url.origin().ascii_serialization(), "path": url.path(),
        "query_keys": url.query_pairs().map(|(k,_)| k.into_owned()).collect::<BTreeSet<_>>()});
    let paths = profile_paths(home, data_root, profile)?;
    let directory = paths
        .diagnostics
        .join("captures")
        .join(random_id("capture"));
    atomic_write_bytes(&directory.join("request.bin"), request, None)?;
    atomic_write_bytes(&directory.join("response.bin"), response, None)?;
    let request_sha = sha256_bytes(request);
    let response_sha = sha256_bytes(response);
    let manifest = json!({
        "schema": "doudou.protocol-capture.v1",
        "completed_at": utc_now(),
        "complete": true,
        "request": {
            "file": "request.bin",
            "bytes": request.len(),
            "sha256": request_sha,
        },
        "response": {
            "file": "response.bin",
            "bytes": response.len(),
            "sha256": response_sha,
        },
        "network": { "requests": [{ "method": exchange.method, "endpoint": endpoint, "bytes": request.len(), "sha256": request_sha }],
            "responses": [{ "http_status": status, "endpoint": endpoint, "bytes": response.len(), "sha256": response_sha }] },
    });
    atomic_write_json(&directory.join("manifest.json"), &manifest, None)?;
    let rel = directory
        .strip_prefix(data_root)
        .unwrap_or(&directory)
        .display()
        .to_string();

    Ok(json!({
        "status": "captured",
        "directory": rel,
        "manifest": manifest,
    }))
}

fn extract_report_script_sha(report: &Value) -> Option<String> {
    let raw = report
        .get("script_set_sha256")
        .or_else(|| report.pointer("/result/script_set_sha256"))
        .and_then(Value::as_str)?;
    if raw.len() == 64 && raw.bytes().all(|b| b.is_ascii_hexdigit()) {
        Some(raw.to_ascii_lowercase())
    } else {
        None
    }
}

fn load_baseline_report(
    baseline: Option<&str>,
    data_root: &Path,
    report_root: &Path,
) -> Result<Option<Value>> {
    if let Some(raw) = baseline.map(str::trim).filter(|s| !s.is_empty()) {
        let expanded = doudou_core::expand_tilde(Path::new(raw));
        let path = data_root.join(expanded);
        if !path.is_file() {
            return Err(DoudouError::new(
                "IO_ERROR",
                format!("Baseline report does not exist: {}", path.display()),
            )
            .with_details(json!({ "baseline": path.display().to_string() })));
        }
        let report = read_json(&path, false)?.ok_or_else(|| {
            DoudouError::new(
                "INVALID_JSON",
                format!("Baseline report is empty: {}", path.display()),
            )
            .with_details(json!({ "baseline": path.display().to_string() }))
        })?;
        if extract_report_script_sha(&report).is_none() {
            return Err(DoudouError::new(
                "INVALID_JSON",
                format!(
                    "Baseline file is not a valid page-doctor report (expected a 64-hex script_set_sha256): {}",
                    path.display()
                ),
            )
            .with_details(json!({ "baseline": path.display().to_string() })));
        }
        return Ok(Some(report));
    }
    Ok(latest_previous_report(report_root))
}

fn latest_previous_report(report_root: &Path) -> Option<Value> {
    let entries = fs::read_dir(report_root).ok()?;
    let mut reports: Vec<(std::time::SystemTime, PathBuf)> = entries
        .flatten()
        .filter_map(|e| {
            let report = e.path().join("report.json");
            let meta = fs::metadata(&report).ok()?;
            let modified = meta.modified().ok()?;
            Some((modified, report))
        })
        .collect();
    reports.sort_by_key(|(mtime, _)| std::cmp::Reverse(*mtime));
    let (_, newest) = reports.into_iter().next()?;
    read_json(&newest, true).ok().flatten()
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::TempDir;

    #[tokio::test]
    async fn probe_reports_protocol_ax_summary_and_reuses_relative_report_as_baseline() {
        use doudou_cdp::{FakeBrowserSession, parse_ax_tree_nodes};
        let dir = TempDir::new().unwrap();
        let root = dir.path().join("data");
        let paths = profile_paths(dir.path(), &root, "work").unwrap();
        let fake = FakeBrowserSession::authenticated(paths);
        let page = Arc::clone(fake.fake_page());
        page.set_ax_tree(parse_ax_tree_nodes(&json!({"nodes":[
            {"nodeId":"1","role":{"value":"RootWebArea"}},
            {"nodeId":"2","role":{"value":"button"},"parentId":"1"},
            {"nodeId":"3","role":{"value":"textbox"},"parentId":"1","ignored":true}
        ]})));
        let shape = json!({"url_path":"/chat","webdriver_hidden":true,"bdms_present":null,
            "scripts":["https://example.test/b.js","https://example.test/a.js","https://example.test/a.js"]});
        page.push_eval_result("document.scripts", shape.clone());
        let session = Arc::new(AsyncMutex::new(fake.into_chrome_session()));
        let report = ui_probe(&session, dir.path(), &root, "work", &json!({}))
            .await
            .unwrap();
        assert_eq!(report["status"], "ok");
        assert_eq!(report["protocol"]["im_envelope_present"], true);
        assert_eq!(report["accessibility"]["node_count"], 3);
        assert_eq!(
            report["accessibility"]["interactive_roles"],
            json!({"button":1})
        );
        assert!(report["previous_script_set_sha256"].is_null());
        assert_eq!(
            report["script_set_sha256"],
            sha256_str("https://example.test/a.js\nhttps://example.test/b.js")
        );
        let file = Path::new(report["report_path"].as_str().unwrap());
        assert!(file.is_absolute() && file.is_file());
        assert_eq!(
            std::fs::canonicalize(root.join(report["report"].as_str().unwrap())).unwrap(),
            std::fs::canonicalize(file).unwrap()
        );
        let mut changed = shape;
        changed["scripts"] = json!(["https://example.test/c.js"]);
        page.push_eval_result("document.scripts", changed);
        let params = json!({"baseline":report["report"]});
        let same = ui_probe(&session, dir.path(), &root, "work", &params)
            .await
            .unwrap();
        assert_eq!(same["script_set_changed"], false);
        let next = ui_probe(&session, dir.path(), &root, "work", &params)
            .await
            .unwrap();
        assert_eq!(
            next["previous_script_set_sha256"],
            report["script_set_sha256"]
        );
        assert_eq!(next["script_set_changed"], true);
        assert_eq!(
            read_json(Path::new(next["report_path"].as_str().unwrap()), false)
                .unwrap()
                .unwrap()["script_set_changed"],
            true
        );
        assert!(
            page.evaluations()
                .iter()
                .all(|e| e.world == EvalWorld::Isolated)
        );
    }

    #[test]
    fn load_baseline_report_prefers_explicit_path_over_newer_history_report() {
        let dir = TempDir::new().expect("tempdir");
        let report_root = dir.path().join("page-doctor");
        let older_dir = report_root.join("run-a");
        let newer_dir = report_root.join("run-b");
        fs::create_dir_all(&older_dir).expect("mkdir a");
        fs::create_dir_all(&newer_dir).expect("mkdir b");

        let report_a = older_dir.join("report.json");
        let report_b = newer_dir.join("report.json");
        let sha_a = "a".repeat(64);
        let sha_b = "b".repeat(64);
        fs::write(&report_a, format!(r#"{{"script_set_sha256":"{sha_a}"}}"#)).expect("write a");
        std::thread::sleep(Duration::from_millis(20));
        fs::write(&report_b, format!(r#"{{"script_set_sha256":"{sha_b}"}}"#)).expect("write b");

        let latest = load_baseline_report(None, dir.path(), &report_root)
            .expect("latest baseline")
            .expect("report");
        assert_eq!(
            extract_report_script_sha(&latest).as_deref(),
            Some(sha_b.as_str())
        );

        let explicit = load_baseline_report(
            Some("page-doctor/run-a/report.json"),
            dir.path(),
            &report_root,
        )
        .expect("explicit baseline")
        .expect("report");
        assert_eq!(
            extract_report_script_sha(&explicit).as_deref(),
            Some(sha_a.as_str())
        );

        let missing = dir.path().join("missing.json");
        let err = load_baseline_report(
            Some(&missing.display().to_string()),
            dir.path(),
            &report_root,
        )
        .expect_err("missing explicit baseline must fail");
        assert_eq!(err.code, "IO_ERROR");

        let unrelated = dir.path().join("package.json");
        fs::write(&unrelated, r#"{"name":"doudou","version":"0.2.2"}"#).expect("write package");
        let bad_err = load_baseline_report(
            Some(&unrelated.display().to_string()),
            dir.path(),
            &report_root,
        )
        .expect_err("non-report JSON baseline must fail");
        assert_eq!(bad_err.code, "INVALID_JSON");

        let corrupt_sha = dir.path().join("corrupt.json");
        fs::write(
            &corrupt_sha,
            format!(r#"{{"script_set_sha256":"{}"}}"#, "g".repeat(64)),
        )
        .expect("write corrupt");
        let corrupt_err = load_baseline_report(
            Some(&corrupt_sha.display().to_string()),
            dir.path(),
            &report_root,
        )
        .expect_err("malformed non-64-hex script_set_sha256 must fail");
        assert_eq!(corrupt_err.code, "INVALID_JSON");
    }

    #[test]
    fn conversation_row_resolves_aria_and_static_text_rows_and_rejects_ambiguity() {
        use doudou_cdp::parse_ax_tree_nodes;

        let aria = parse_ax_tree_nodes(&json!({"nodes":[
            {"nodeId":"1","role":{"value":"list"}},
            {"nodeId":"2","role":{"value":"listitem"},"parentId":"1","backendDOMNodeId":10},
            {"nodeId":"3","role":{"value":"StaticText"},"name":{"value":"Alpha Team"},"parentId":"2","backendDOMNodeId":11}
        ]}));
        assert_eq!(conversation_row(&aria, "Alpha Team").unwrap(), 10);

        let generic = parse_ax_tree_nodes(&json!({"nodes":[
            {"nodeId":"1","role":{"value":"generic"},"backendDOMNodeId":20},
            {"nodeId":"2","role":{"value":"StaticText"},"name":{"value":"Alpha Team"},"parentId":"1","backendDOMNodeId":21},
            {"nodeId":"3","role":{"value":"InlineTextBox"},"name":{"value":"Alpha Team"},"parentId":"2"}
        ]}));
        assert_eq!(conversation_row(&generic, "Alpha Team").unwrap(), 21);

        let dup = parse_ax_tree_nodes(&json!({"nodes":[
            {"nodeId":"1","role":{"value":"StaticText"},"name":{"value":"Alpha Team"},"backendDOMNodeId":31},
            {"nodeId":"2","role":{"value":"StaticText"},"name":{"value":"Alpha Team"},"backendDOMNodeId":32}
        ]}));
        let err = conversation_row(&dup, "Alpha Team").unwrap_err();
        assert_eq!(err.code, "PAGE_ADAPTER_DRIFTED");
        assert_eq!(err.details.unwrap()["match_count"], 2);
    }
}
