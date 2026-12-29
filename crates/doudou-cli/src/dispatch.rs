//! Async command dispatcher wiring `doudou-cli` arguments to `doudou-core`,
//! `doudou-storage`, and `doudou-runtime`.

use std::path::Path;
use std::sync::Arc;
use std::time::{Duration, Instant};

use doudou_cdp::parse_chrome_flags;
use doudou_core::{
    DoudouError, Result, absolutize_path, assert_supported_identity_records, doudou_home, emit,
    expand_tilde, initialize_roots, parse_selection, resolve_conversation, resolve_data_root,
    utc_now,
};
use doudou_runtime::{
    BrokerClient, BrokerLauncher, BrokerServer, BrokerServerConfig, CommandSemantics,
    DefaultBrokerHandler, DoctorOptions, broker_status, doctor, list_brokers, lock_is_live,
    stop_all_brokers, stop_broker,
};
use doudou_storage::{
    DeleteScope, create_profile, delete_profile, list_profiles, load_profile, update_profile,
};
use serde_json::{Map, Value, json};

use crate::args::{
    BrokerCommand, ChatCommand, Cli, Commands, ConversationsCommand, DoctorArgs, IdentityCommand,
    LiveCommand, MessagesCommand, PageDoctorArgs, ProfileCommand, ProtocolCommand, ReplyArgs,
    SendArgs, SendBatchArgs, SessionAuthCommand, SessionCommand, VideoCommand, VideosCommand,
};

tokio::task_local! {
    static CLI_CHROME_FLAGS: Option<String>;
}

fn active_chrome_flags_raw() -> Option<String> {
    CLI_CHROME_FLAGS
        .try_with(Clone::clone)
        .ok()
        .flatten()
        .map(|s| s.trim().to_owned())
        .filter(|s| !s.is_empty())
}

fn build_broker_client(
    home: &Path,
    data_root: &Path,
    profile: &str,
    fake: bool,
) -> Result<BrokerClient> {
    let mut prefix_args = Vec::new();
    if let Some(raw_flags) = active_chrome_flags_raw() {
        prefix_args.push(format!("--chrome-flags={raw_flags}"));
    }
    prefix_args.push("broker".to_owned());
    prefix_args.push("serve".to_owned());
    let launcher = BrokerLauncher::current_exe(prefix_args)?;
    Ok(BrokerClient::new(home, data_root, profile)?
        .with_fake_browser(fake)
        .with_launcher(launcher))
}

fn require_target(
    conversation_id: Option<&str>,
    recipient: Option<&str>,
    conversation: Option<&str>,
) -> Result<(String, bool)> {
    if let Some(id) = conversation_id {
        let trimmed = id.trim();
        if trimmed.is_empty() {
            return Err(DoudouError::new(
                "MISSING_ARGUMENT",
                "A non-empty conversation ID is required.",
            ));
        }
        return Ok((trimmed.to_owned(), true));
    }
    recipient
        .or(conversation)
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .map(|value| (value.to_owned(), false))
        .ok_or_else(|| {
            DoudouError::new(
                "MISSING_ARGUMENT",
                "A conversation ID or existing conversation name is required.",
            )
        })
}

fn parse_mentions(values: &[String]) -> Vec<String> {
    values
        .iter()
        .flat_map(|entry| entry.split(','))
        .map(str::trim)
        .filter(|item| !item.is_empty())
        .map(ToOwned::to_owned)
        .collect()
}

fn require_plan_id(plan_id: Option<&str>) -> Result<&str> {
    plan_id
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .ok_or_else(|| DoudouError::new("PLAN_ID_REQUIRED", "--confirm requires --plan-id."))
}

fn broker_result(response: &Value) -> Value {
    response.get("result").cloned().unwrap_or(Value::Null)
}

/// Return the top-level command name used in the `started` NDJSON event.
pub const fn command_name(command: &Commands) -> &'static str {
    match command {
        Commands::Doctor(_) => "doctor",
        Commands::Profile { .. } => "profile",
        Commands::Session { .. } => "session",
        Commands::Broker { .. } => "broker",
        Commands::Conversations { .. } => "conversations",
        Commands::Messages { .. } => "messages",
        Commands::Protocol { .. } => "protocol",
        Commands::Chat { .. } => "chat",
        Commands::Live { .. } => "live",
        Commands::Identity { .. } => "identity",
        Commands::Videos { .. } => "videos",
        Commands::Video { .. } => "video",
        Commands::PageDoctor(_) => "page-doctor",
        Commands::Cli { .. } => "cli",
        Commands::Stdio => "stdio",
    }
}

/// Resolve `(home, data_root)` from global CLI options, environment variables, and OS defaults.
pub fn resolve_roots(cli: &Cli) -> Result<(std::path::PathBuf, std::path::PathBuf)> {
    let home = doudou_home(cli.home.as_deref());
    let data_root = resolve_data_root(cli.data_root.as_deref(), &home);
    Ok((home, data_root))
}

/// Dispatch any parsed runtime command and return its structured JSON result payload.
pub async fn dispatch(cli: &Cli) -> Result<Value> {
    let (home, data_root) = resolve_roots(cli)?;
    dispatch_with_options(&cli.command, &home, &data_root, cli.chrome_flags.as_deref()).await
}

/// Dispatch a parsed command using explicit resolved `(home, data_root)` paths and optional `--chrome-flags`.
pub async fn dispatch_with_options(
    command: &Commands,
    home: &Path,
    data_root: &Path,
    chrome_flags: Option<&str>,
) -> Result<Value> {
    CLI_CHROME_FLAGS
        .scope(
            chrome_flags.map(ToOwned::to_owned),
            dispatch_with_roots(command, home, data_root),
        )
        .await
}

/// Dispatch a parsed command using explicit resolved `(home, data_root)` paths.
pub async fn dispatch_with_roots(
    command: &Commands,
    home: &Path,
    data_root: &Path,
) -> Result<Value> {
    match command {
        Commands::Doctor(args) => handle_doctor(home, data_root, args).await,
        Commands::Identity { command } => handle_identity(home, data_root, command).await,
        Commands::Profile { command } => {
            initialize_roots(home, data_root)?;
            handle_profile(home, data_root, command).await
        }
        Commands::Session { command } => {
            initialize_roots(home, data_root)?;
            Box::pin(handle_session(home, data_root, command)).await
        }
        Commands::Broker { command } => {
            initialize_roots(home, data_root)?;
            Box::pin(handle_broker(home, data_root, command)).await
        }
        Commands::Conversations { command } => {
            initialize_roots(home, data_root)?;
            Box::pin(handle_conversations(home, data_root, command)).await
        }
        Commands::Messages { command } => {
            initialize_roots(home, data_root)?;
            handle_messages(home, data_root, command).await
        }
        Commands::Protocol { command } => {
            initialize_roots(home, data_root)?;
            Box::pin(handle_protocol(home, data_root, command)).await
        }
        Commands::Chat { command } => {
            initialize_roots(home, data_root)?;
            Box::pin(handle_chat(home, data_root, command)).await
        }
        Commands::Live { command } => {
            initialize_roots(home, data_root)?;
            Box::pin(handle_live(home, data_root, command)).await
        }
        Commands::Videos { command } => {
            initialize_roots(home, data_root)?;
            handle_videos(home, data_root, command).await
        }
        Commands::Video { command } => {
            initialize_roots(home, data_root)?;
            Box::pin(handle_video(home, data_root, command)).await
        }
        Commands::PageDoctor(args) => {
            initialize_roots(home, data_root)?;
            handle_page_doctor(home, data_root, args).await
        }
        Commands::Cli { .. } => Err(DoudouError::new(
            "INTERNAL_ERROR",
            "Meta `cli` commands must be handled before runtime dispatch.",
        )),
        Commands::Stdio => Err(DoudouError::new(
            "INTERNAL_ERROR",
            "Persistent `stdio` sessions must be handled before single-command dispatch.",
        )),
    }
}

async fn handle_doctor(home: &Path, data_root: &Path, args: &DoctorArgs) -> Result<Value> {
    if let Err(err) = initialize_roots(home, data_root)
        && err.code == "LEGACY_UNSUPPORTED"
    {
        return Err(err);
    }
    let mut options = DoctorOptions::new().with_launch_probe(args.launch_probe);
    if let Some(binary) = &args.chrome_binary {
        options = options.with_chrome_binary(absolutize_path(&expand_tilde(binary)));
    }
    if let Some(raw_flags) = active_chrome_flags_raw() {
        options = options.with_chrome_flags(parse_chrome_flags(&raw_flags));
    }
    let mut report = doctor(home, data_root, &options).await?;
    if let Some(profile_name) = &args.profile {
        let (metadata, paths) = load_profile(home, data_root, profile_name)?;
        let broker = broker_status(home, data_root, profile_name).await?;
        if let Some(obj) = report.as_object_mut() {
            obj.insert(
                "target_profile".to_owned(),
                json!({
                    "profile": metadata,
                    "broker": broker,
                    "paths": {
                        "profile": paths.profile.display().to_string(),
                        "browser_data": paths.browser_data.display().to_string(),
                        "message": paths.message.display().to_string(),
                    }
                }),
            );
        }
    }
    Ok(report)
}

async fn run_interactive_login(
    home: &Path,
    data_root: &Path,
    profile_name: &str,
    timeout: f64,
) -> Result<Value> {
    let (_metadata, _paths) = load_profile(home, data_root, profile_name)?;
    let client = build_broker_client(home, data_root, profile_name, false)?;
    client
        .request_async(
            "browser.visible",
            json!({ "visible": true }),
            CommandSemantics::Control,
            None,
            true,
        )
        .await?;
    client
        .request_async(
            "page.open",
            json!({ "url": "https://www.douyin.com/chat" }),
            CommandSemantics::Control,
            None,
            true,
        )
        .await?;
    let resp = client
        .request_async(
            "login.wait",
            json!({ "timeout_seconds": timeout }),
            CommandSemantics::Control,
            None,
            true,
        )
        .await?;
    let result = broker_result(&resp);
    let verified_at = result
        .get("initialized_at")
        .and_then(Value::as_str)
        .map_or_else(utc_now, ToOwned::to_owned);

    let mut patch = Map::new();
    patch.insert("login_status".to_owned(), json!("valid"));
    patch.insert("last_login_verified_at".to_owned(), json!(verified_at));
    patch.insert("last_error_code".to_owned(), Value::Null);
    let profile_record = update_profile(home, data_root, profile_name, &patch)?;

    Ok(json!({
        "status": "logged_in",
        "profile": profile_record,
        "session": result,
    }))
}

async fn handle_profile(home: &Path, data_root: &Path, command: &ProfileCommand) -> Result<Value> {
    match command {
        ProfileCommand::List => {
            let profiles = list_profiles(home, data_root, lock_is_live)?;
            Ok(json!({
                "status": "ok",
                "count": profiles.len(),
                "profiles": profiles,
            }))
        }
        ProfileCommand::Create {
            profile,
            display_name,
        } => {
            let (metadata, paths) =
                create_profile(home, data_root, profile, display_name.as_deref())?;
            Ok(json!({
                "status": "created",
                "profile": metadata,
                "paths": {
                    "profile": paths.profile.display().to_string(),
                    "browser_data": paths.browser_data.display().to_string(),
                    "browser_config": paths.browser_config.display().to_string(),
                    "message": paths.message.display().to_string(),
                }
            }))
        }
        ProfileCommand::Status { profile } => {
            let (metadata, paths) = load_profile(home, data_root, profile)?;
            let client = build_broker_client(home, data_root, profile, false)?;
            let broker = if client.descriptor().is_some() {
                let resp = client
                    .request_async("status", json!({}), CommandSemantics::Read, None, false)
                    .await?;
                broker_result(&resp)
            } else {
                Value::Null
            };
            Ok(json!({
                "status": "ok",
                "profile": metadata,
                "broker": broker,
                "paths": {
                    "profile": paths.profile.display().to_string(),
                    "browser_data": paths.browser_data.display().to_string(),
                    "message": paths.message.display().to_string(),
                }
            }))
        }
        ProfileCommand::Login { profile, timeout } => {
            run_interactive_login(home, data_root, profile, *timeout).await
        }
        ProfileCommand::Delete {
            profile,
            with_messages,
        } => {
            let (_metadata, paths) = load_profile(home, data_root, profile)?;
            if lock_is_live(&paths.lock) {
                return Err(DoudouError::new(
                    "PROFILE_LOCKED",
                    format!(
                        "Profile `{}` is currently in use by a live broker. Stop it first with `doudou broker stop --profile {}`.",
                        paths.profile_id, profile
                    ),
                )
                .with_details(json!({ "profile_id": paths.profile_id })));
            }
            let scope = if *with_messages {
                DeleteScope::ProfileAndMessages
            } else {
                DeleteScope::ProfileOnly
            };
            let deleted = delete_profile(home, data_root, profile, scope)?;
            let mut out = deleted.as_object().cloned().unwrap_or_default();
            out.insert("status".to_owned(), json!("deleted"));
            Ok(Value::Object(out))
        }
    }
}

async fn handle_session(home: &Path, data_root: &Path, command: &SessionCommand) -> Result<Value> {
    match command {
        SessionCommand::Status { profile } => {
            let client = build_broker_client(home, data_root, profile, false)?;
            let resp = client
                .request_async(
                    "session.status",
                    json!({}),
                    CommandSemantics::Read,
                    None,
                    true,
                )
                .await?;
            Ok(broker_result(&resp))
        }
        SessionCommand::Refresh { profile } => {
            let client = build_broker_client(home, data_root, profile, false)?;
            let resp = client
                .request_async(
                    "session.refresh",
                    json!({}),
                    CommandSemantics::Control,
                    None,
                    true,
                )
                .await?;
            Ok(broker_result(&resp))
        }
        SessionCommand::Login {
            profile,
            timeout,
            headless,
            terminal_qr,
        } => {
            if *headless {
                run_headless_login(home, data_root, profile, *timeout, *terminal_qr).await
            } else {
                run_interactive_login(home, data_root, profile, *timeout).await
            }
        }
        SessionCommand::Auth { command } => handle_session_auth(home, data_root, command).await,
        SessionCommand::Close { profile } => {
            let outcome = stop_broker(home, data_root, profile).await?;
            if outcome.get("was_running").and_then(Value::as_bool) == Some(true)
                && outcome.get("stopped").and_then(Value::as_bool) != Some(true)
            {
                return Err(DoudouError::new(
                    "BROKER_STOP_TIMEOUT",
                    "The Profile broker did not release its process and lock in time.",
                )
                .with_details(json!({ "profile_id": profile })));
            }
            Ok(outcome)
        }
    }
}

async fn handle_session_auth(
    home: &Path,
    data_root: &Path,
    command: &SessionAuthCommand,
) -> Result<Value> {
    match command {
        SessionAuthCommand::Start {
            profile,
            reload,
            terminal_qr,
        } => {
            let client = build_broker_client(home, data_root, profile, false)?;
            let resp = client
                .request_async(
                    "session.auth.start",
                    json!({ "force_reload": reload }),
                    CommandSemantics::Control,
                    None,
                    true,
                )
                .await?;
            let result = broker_result(&resp);
            maybe_print_terminal_qr(&result, *terminal_qr, false);
            Ok(result)
        }
        SessionAuthCommand::Status { profile } => {
            let client = build_broker_client(home, data_root, profile, false)?;
            let resp = client
                .request_async(
                    "session.auth.status",
                    json!({}),
                    CommandSemantics::Read,
                    None,
                    true,
                )
                .await?;
            Ok(broker_result(&resp))
        }
        SessionAuthCommand::RefreshQr {
            profile,
            terminal_qr,
        } => {
            let client = build_broker_client(home, data_root, profile, false)?;
            let resp = client
                .request_async(
                    "session.auth.refresh_qr",
                    json!({}),
                    CommandSemantics::Control,
                    None,
                    true,
                )
                .await?;
            let result = broker_result(&resp);
            maybe_print_terminal_qr(&result, *terminal_qr, false);
            Ok(result)
        }
        SessionAuthCommand::SmsSend { profile, phone } => {
            let client = build_broker_client(home, data_root, profile, false)?;
            let resp = client
                .request_async(
                    "session.auth.sms_send",
                    json!({ "phone": phone }),
                    CommandSemantics::Control,
                    None,
                    true,
                )
                .await?;
            Ok(broker_result(&resp))
        }
        SessionAuthCommand::SmsVerify {
            profile,
            code,
            code_stdin,
        } => {
            let resolved_code = if *code_stdin {
                let mut buf = String::new();
                std::io::stdin().read_line(&mut buf).map_err(|err| {
                    DoudouError::new(
                        "IO_ERROR",
                        format!("Failed reading SMS code from stdin: {err}"),
                    )
                })?;
                buf.trim().to_owned()
            } else {
                code.as_deref()
                    .map(str::trim)
                    .unwrap_or_default()
                    .to_owned()
            };
            if resolved_code.is_empty() {
                return Err(DoudouError::new(
                    "MISSING_ARGUMENT",
                    "Provide --code <digits> or pass the SMS verification code via --code-stdin.",
                ));
            }
            let client = build_broker_client(home, data_root, profile, false)?;
            let resp = client
                .request_async(
                    "session.auth.sms_verify",
                    json!({ "code": resolved_code }),
                    CommandSemantics::Control,
                    None,
                    true,
                )
                .await?;
            Ok(broker_result(&resp))
        }
        SessionAuthCommand::Wait {
            profile,
            timeout,
            no_auto_refresh,
        } => {
            let client = build_broker_client(home, data_root, profile, false)?;
            let resp = client
                .request_async(
                    "session.auth.wait",
                    json!({
                        "timeout_seconds": timeout,
                        "auto_refresh": !no_auto_refresh,
                    }),
                    CommandSemantics::Control,
                    None,
                    true,
                )
                .await?;
            Ok(broker_result(&resp))
        }
        SessionAuthCommand::Export {
            profile,
            output,
            stdout,
        } => {
            if output.is_none() && !stdout {
                return Err(DoudouError::new(
                    "MISSING_ARGUMENT",
                    "Specify --output <path> or --stdout to export auth cookies.",
                ));
            }
            let output_path = output
                .as_deref()
                .map(|p| absolutize_path(&expand_tilde(p)).display().to_string());
            let client = build_broker_client(home, data_root, profile, false)?;
            let resp = client
                .request_async(
                    "session.auth.export",
                    json!({
                        "output_path": output_path,
                        "include_bundle": stdout,
                    }),
                    CommandSemantics::Control,
                    None,
                    true,
                )
                .await?;
            Ok(broker_result(&resp))
        }
        SessionAuthCommand::Import {
            profile,
            input,
            stdin,
        } => {
            let params = if *stdin {
                use std::io::Read as _;
                const MAX_STDIN_BYTES: usize = 2 * 1024 * 1024;
                let mut raw = Vec::new();
                let mut handle = std::io::stdin().take((MAX_STDIN_BYTES + 1) as u64);
                handle.read_to_end(&mut raw).map_err(|err| {
                    DoudouError::new(
                        "IO_ERROR",
                        format!("Failed reading auth cookie bundle from stdin: {err}"),
                    )
                })?;
                if raw.len() > MAX_STDIN_BYTES {
                    return Err(DoudouError::new(
                        "AUTH_BUNDLE_INVALID",
                        "Auth cookie bundle from stdin exceeds 2 MiB limit.",
                    ));
                }
                let text = String::from_utf8(raw).map_err(|err| {
                    DoudouError::new(
                        "AUTH_BUNDLE_INVALID",
                        format!("Auth cookie bundle from stdin is not valid UTF-8: {err}"),
                    )
                })?;
                // Validate at CLI boundary before spawning or locking a broker.
                let _ = doudou_runtime::features::parse_auth_bundle(&text)?;
                json!({ "bundle_json": text })
            } else if let Some(path) = input.as_deref() {
                let abs = absolutize_path(&expand_tilde(path));
                let text = std::fs::read_to_string(&abs).map_err(|err| {
                    DoudouError::new(
                        "IO_ERROR",
                        format!("Failed reading auth cookie bundle {}: {err}", abs.display()),
                    )
                })?;
                let _ = doudou_runtime::features::parse_auth_bundle(&text)?;
                json!({ "input_path": abs.display().to_string() })
            } else {
                return Err(DoudouError::new(
                    "MISSING_ARGUMENT",
                    "Specify --input <path> or --stdin to import auth cookies.",
                ));
            };
            let client = build_broker_client(home, data_root, profile, false)?;
            let resp = client
                .request_async(
                    "session.auth.import",
                    params,
                    CommandSemantics::Control,
                    None,
                    true,
                )
                .await?;
            Ok(broker_result(&resp))
        }
    }
}

fn format_terminal_qr_notice(payload: &Value) -> Option<String> {
    let qr = payload
        .get("qr_terminal")
        .and_then(Value::as_str)
        .or_else(|| payload.get("qr_text").and_then(Value::as_str))
        .filter(|s| !s.trim().is_empty());
    let path = payload
        .get("qr_latest_path")
        .or_else(|| payload.get("qr_image_path"))
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty());
    match (qr, path) {
        (Some(matrix), Some(png)) => Some(format!(
            "\n{matrix}\n\n请用手机抖音扫码登录（约 60 秒有效） | PNG: {png}"
        )),
        (Some(matrix), None) => Some(format!(
            "\n{matrix}\n\n请用手机抖音扫码登录（约 60 秒有效）"
        )),
        (None, Some(png)) => Some(format!(
            "终端二维码暂不可绘制，请打开以下 PNG 图片并用手机抖音扫码登录（约 60 秒有效）：{png}"
        )),
        (None, None) => None,
    }
}

fn maybe_print_terminal_qr(payload: &Value, force: bool, auto_on_tty: bool) {
    use std::io::IsTerminal as _;
    let should_print = force || (auto_on_tty && std::io::stderr().is_terminal());
    if !should_print {
        return;
    }
    if let Some(notice) = format_terminal_qr_notice(payload) {
        eprintln!("{notice}");
    }
}

fn finalize_headless_login_result(result: Value) -> Result<Value> {
    let status = result
        .get("status")
        .and_then(Value::as_str)
        .unwrap_or_default();
    if status == "authenticated" {
        return Ok(result);
    }
    let (code, message) = match status {
        "qr_expired" => (
            "AUTH_LOGIN_TIMEOUT",
            "The headless login QR code expired before login completed.",
        ),
        "sms_required" => (
            "VERIFICATION_REQUIRED",
            "Headless login requires SMS verification (`doudou session auth sms-send` / `sms-verify`).",
        ),
        "verification_required" => (
            "VERIFICATION_REQUIRED",
            "Headless login requires interactive verification (`doudou session login` in headed mode).",
        ),
        _ => (
            "AUTH_LOGIN_TIMEOUT",
            "Headless login did not reach an authenticated session.",
        ),
    };
    Err(DoudouError::new(code, message).with_details(result))
}

fn qr_expires_before_display(qr: &Value, now: i64) -> bool {
    qr["status"] == "qr_ready"
        && !matches!(qr["qr_status"].as_str(), Some("scanned" | "confirmed"))
        && qr["expire_time"]
            .as_i64()
            .is_some_and(|exp| exp >= 1_000_000_000 && now.saturating_add(10) >= exp)
}

async fn run_headless_login(
    home: &Path,
    data_root: &Path,
    profile: &str,
    timeout: f64,
    terminal_qr: bool,
) -> Result<Value> {
    let client = build_broker_client(home, data_root, profile, false)?;
    let bounded_timeout = timeout.clamp(1.0, 600.0);
    let deadline = Instant::now() + Duration::from_secs_f64(bounded_timeout);
    let start_resp = client
        .request_async(
            "session.auth.start",
            json!({ "force_reload": false }),
            CommandSemantics::Control,
            None,
            true,
        )
        .await?;
    let mut current = broker_result(&start_resp);
    let mut refresh_count = 0u32;
    loop {
        let state = current
            .get("status")
            .and_then(Value::as_str)
            .unwrap_or_default();
        if state == "qr_expired"
            || qr_expires_before_display(&current, chrono::Utc::now().timestamp())
        {
            if refresh_count >= 3 || (refresh_count > 0 && Instant::now() >= deadline) {
                return Err(DoudouError::new(
                    "AUTH_LOGIN_TIMEOUT",
                    "Could not obtain a fresh headless login QR code before timeout.",
                ));
            }
            let refreshed = client
                .request_async(
                    "session.auth.refresh_qr",
                    json!({}),
                    CommandSemantics::Control,
                    None,
                    true,
                )
                .await?;
            current = broker_result(&refreshed);
            refresh_count += 1;
            continue;
        }
        if matches!(
            state,
            "authenticated" | "sms_required" | "verification_required"
        ) {
            return finalize_headless_login_result(current);
        }
        if !matches!(current["qr_status"].as_str(), Some("scanned" | "confirmed")) {
            emit(&json!({
                "event": "qr_code",
                "qr": current,
                "refresh_count": refresh_count,
            }));
            maybe_print_terminal_qr(&current, terminal_qr, true);
        }

        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining.as_secs_f64() < 1.0 {
            return Err(DoudouError::new(
                "AUTH_LOGIN_TIMEOUT",
                format!(
                    "Headless authentication for profile `{profile}` did not complete within {bounded_timeout:.0}s."
                ),
            ));
        }
        let wait_resp = client
            .request_async(
                "session.auth.wait",
                json!({
                    "timeout_seconds": remaining.as_secs_f64(),
                    "auto_refresh": false,
                }),
                CommandSemantics::Control,
                None,
                true,
            )
            .await?;
        let waited = broker_result(&wait_resp);
        if waited.get("status").and_then(Value::as_str) == Some("qr_expired")
            && refresh_count < 3
            && deadline.saturating_duration_since(Instant::now()) >= Duration::from_secs(5)
        {
            current = waited;
            continue;
        }
        return finalize_headless_login_result(waited);
    }
}

async fn handle_broker(home: &Path, data_root: &Path, command: &BrokerCommand) -> Result<Value> {
    match command {
        BrokerCommand::List => {
            let brokers = list_brokers(home)?;
            Ok(json!({
                "status": "ok",
                "count": brokers.len(),
                "brokers": brokers,
            }))
        }
        BrokerCommand::Status { profile } => broker_status(home, data_root, profile).await,
        BrokerCommand::Ping { profile } => {
            let client = build_broker_client(home, data_root, profile, false)?;
            let resp = client
                .request_async("ping", json!({}), CommandSemantics::Read, None, true)
                .await?;
            Ok(broker_result(&resp))
        }
        BrokerCommand::Stop { profile } => {
            let outcome = stop_broker(home, data_root, profile).await?;
            if outcome.get("was_running").and_then(Value::as_bool) == Some(true)
                && outcome.get("stopped").and_then(Value::as_bool) != Some(true)
            {
                return Err(DoudouError::new(
                    "BROKER_STOP_TIMEOUT",
                    "The Profile broker did not release its process and lock in time.",
                )
                .with_details(json!({ "profile_id": profile })));
            }
            Ok(outcome)
        }
        BrokerCommand::StopAll => stop_all_brokers(home).await,
        BrokerCommand::TestStart {
            profile,
            fake_browser,
        } => {
            let client = build_broker_client(home, data_root, profile, *fake_browser)?;
            let resp = client
                .request_async("status", json!({}), CommandSemantics::Read, None, true)
                .await?;
            Ok(broker_result(&resp))
        }
        BrokerCommand::Serve {
            profile,
            idle_timeout,
            fake_browser,
            chrome_binary,
        } => {
            let clamped = idle_timeout.clamp(1.0, 86_400.0);
            let mut config = BrokerServerConfig::new(
                home.to_path_buf(),
                data_root.to_path_buf(),
                profile.clone(),
            )
            .with_idle_timeout(Duration::from_secs_f64(clamped))
            .with_fake_browser(*fake_browser);
            if let Some(binary) = chrome_binary {
                config = config.with_chrome_binary(absolutize_path(&expand_tilde(binary)));
            }
            if let Some(raw_flags) = active_chrome_flags_raw() {
                config = config.with_chrome_flags(parse_chrome_flags(&raw_flags));
            }
            let server = BrokerServer::start(config, Some(Arc::new(DefaultBrokerHandler))).await?;
            let descriptor = server.descriptor().clone();

            tokio::select! {
                () = server.wait_stopped() => {}
                _ = tokio::signal::ctrl_c() => {
                    server.close().await;
                }
            }

            Ok(json!({
                "status": "stopped",
                "profile_id": descriptor.profile_id,
                "pid": descriptor.pid,
                "port": descriptor.endpoint.port,
            }))
        }
    }
}

fn normalize_conversation_snapshot_result(result: &mut Value, kind: &str, inbox: &str) {
    if kind == "all" && inbox == "all" {
        return;
    }
    let Some(ts) = result
        .get("refreshed_at")
        .and_then(Value::as_str)
        .map(ToOwned::to_owned)
    else {
        return;
    };
    let (base, parsed_kind, parsed_inbox) =
        doudou_runtime::reads::chat::parse_conversation_snapshot(&ts);
    if parsed_kind == "all"
        && parsed_inbox == "all"
        && let Some(obj) = result.as_object_mut()
    {
        obj.insert(
            "refreshed_at".to_owned(),
            json!(doudou_runtime::reads::chat::encode_conversation_snapshot(
                base, kind, inbox
            )),
        );
    }
}

async fn handle_conversations(
    home: &Path,
    data_root: &Path,
    command: &ConversationsCommand,
) -> Result<Value> {
    match command {
        ConversationsCommand::Refresh {
            profile,
            kind,
            inbox,
            force,
        } => {
            let client = build_broker_client(home, data_root, profile, false)?;
            let resp = client
                .request_async(
                    "conversations.refresh",
                    json!({
                        "force": force,
                        "kind": kind.as_str(),
                        "inbox": inbox.as_str(),
                    }),
                    CommandSemantics::Read,
                    None,
                    true,
                )
                .await?;
            let mut result = broker_result(&resp);
            normalize_conversation_snapshot_result(&mut result, kind.as_str(), inbox.as_str());
            Ok(result)
        }
        ConversationsCommand::Resolve { profile, target } => {
            let client = build_broker_client(home, data_root, profile, false)?;
            let resp = client
                .request_async(
                    "conversations.refresh",
                    json!({
                        "force": false,
                        "kind": "all",
                        "inbox": "all",
                    }),
                    CommandSemantics::Read,
                    None,
                    true,
                )
                .await?;
            let result = broker_result(&resp);
            let conversations = result
                .get("conversations")
                .and_then(Value::as_array)
                .map_or(&[][..], Vec::as_slice);
            let resolved = resolve_conversation(conversations, target)?;
            Ok(json!({
                "status": "resolved",
                "conversation": resolved,
                "refreshed_at": result.get("refreshed_at").cloned().unwrap_or(Value::Null),
            }))
        }
        ConversationsCommand::Select {
            profile,
            selection,
            refreshed_at,
        } => {
            let (_base_ts, kind, inbox) =
                doudou_runtime::reads::chat::parse_conversation_snapshot(refreshed_at);
            let client = build_broker_client(home, data_root, profile, false)?;
            let resp = client
                .request_async(
                    "conversations.refresh",
                    json!({
                        "force": false,
                        "kind": kind,
                        "inbox": inbox,
                    }),
                    CommandSemantics::Read,
                    None,
                    true,
                )
                .await?;
            let mut result = broker_result(&resp);
            normalize_conversation_snapshot_result(&mut result, kind, inbox);
            if result.get("refreshed_at").and_then(Value::as_str) != Some(refreshed_at.as_str()) {
                return Err(DoudouError::new(
                    "CONVERSATION_SNAPSHOT_DRIFTED",
                    "The numbered conversation list has changed.",
                ));
            }
            let conversations = result
                .get("conversations")
                .and_then(Value::as_array)
                .map_or(&[][..], Vec::as_slice);
            let count = result
                .get("count")
                .and_then(Value::as_u64)
                .map_or(conversations.len(), |v| v as usize);
            let indices = parse_selection(selection, count)?;
            let selected: Vec<Value> = indices
                .into_iter()
                .filter_map(|index| conversations.get(index.saturating_sub(1)).cloned())
                .collect();
            Ok(json!({
                "status": "selected",
                "refreshed_at": result.get("refreshed_at").cloned().unwrap_or(Value::Null),
                "conversations": selected,
            }))
        }
    }
}

async fn handle_messages(
    home: &Path,
    data_root: &Path,
    command: &MessagesCommand,
) -> Result<Value> {
    match command {
        MessagesCommand::Collect {
            profile,
            conversation,
            from_time,
            to_time,
            max_pages,
            skip_images,
        } => {
            let client = build_broker_client(home, data_root, profile, false)?;
            let resp = client
                .request_async(
                    "messages.collect",
                    json!({
                        "target": conversation,
                        "from": from_time,
                        "to": to_time,
                        "max_pages": max_pages,
                        "skip_images": skip_images,
                    }),
                    CommandSemantics::Read,
                    None,
                    true,
                )
                .await?;
            Ok(broker_result(&resp))
        }
    }
}

async fn handle_send(home: &Path, data_root: &Path, args: &SendArgs) -> Result<Value> {
    let mentions = parse_mentions(&args.at);
    let client = build_broker_client(home, data_root, &args.profile, false)?;
    if args.confirm {
        let plan_id = require_plan_id(args.plan_id.as_deref())?;
        let resp = client
            .request_async(
                "chat.send.execute",
                json!({ "plan_id": plan_id }),
                CommandSemantics::Write,
                None,
                true,
            )
            .await?;
        return Ok(broker_result(&resp));
    }
    let (target, target_by_id) = require_target(
        args.conversation_id.as_deref(),
        args.recipient.as_deref(),
        None,
    )?;
    let image = args.image.as_deref().map(|p| {
        absolutize_path(&doudou_core::expand_tilde(p))
            .display()
            .to_string()
    });
    let video = args.video.as_deref().map(|p| {
        absolutize_path(&doudou_core::expand_tilde(p))
            .display()
            .to_string()
    });
    let cover = args.cover.as_deref().map(|p| {
        absolutize_path(&doudou_core::expand_tilde(p))
            .display()
            .to_string()
    });
    let resp = client
        .request_async(
            "chat.send.preview",
            json!({
                "target": target,
                "target_by_id": target_by_id,
                "text": args.text,
                "image": image,
                "video": video,
                "cover": cover,
                "reply": args.reply,
                "at": mentions,
            }),
            CommandSemantics::Read,
            None,
            true,
        )
        .await?;
    Ok(broker_result(&resp))
}

async fn handle_send_batch(home: &Path, data_root: &Path, args: &SendBatchArgs) -> Result<Value> {
    let client = build_broker_client(home, data_root, &args.profile, false)?;
    if args.confirm {
        let plan_id = require_plan_id(args.plan_id.as_deref())?;
        let mut params = json!({ "plan_id": plan_id });
        if let Ok(plan) = doudou_storage::load_plan(
            home,
            data_root,
            client.profile_name(),
            plan_id,
            Some("chat.send.batch"),
        ) && let Some(obj) = params.as_object_mut()
        {
            if let Some(tasks) = plan.payload.get("tasks").and_then(Value::as_array) {
                obj.insert("task_count".to_owned(), json!(tasks.len()));
            }
            if let Some(interval) = plan.payload.get("interval_seconds").and_then(Value::as_f64) {
                obj.insert("interval_seconds".to_owned(), json!(interval));
            }
        }
        let resp = client
            .request_async(
                "chat.send.batch.execute",
                params,
                CommandSemantics::Write,
                None,
                true,
            )
            .await?;
        return Ok(broker_result(&resp));
    }
    let targets_by_id = args.conversation_ids.is_some();
    let raw_targets = if targets_by_id {
        args.conversation_ids.as_deref().unwrap_or("")
    } else {
        args.recipients.as_deref().unwrap_or("")
    };
    let targets: Vec<String> = raw_targets
        .split(',')
        .map(str::trim)
        .filter(|item| !item.is_empty())
        .map(ToOwned::to_owned)
        .collect();
    let resp = client
        .request_async(
            "chat.send.batch.preview",
            json!({
                "targets": targets,
                "targets_by_id": targets_by_id,
                "text": args.text,
            }),
            CommandSemantics::Read,
            None,
            true,
        )
        .await?;
    Ok(broker_result(&resp))
}

async fn handle_reply(home: &Path, data_root: &Path, args: &ReplyArgs) -> Result<Value> {
    if args.confirm {
        let plan_id = require_plan_id(args.plan_id.as_deref())?;
        let client = build_broker_client(home, data_root, &args.profile, false)?;
        let resp = client
            .request_async(
                "chat.send.execute",
                json!({ "plan_id": plan_id }),
                CommandSemantics::Write,
                None,
                true,
            )
            .await?;
        return Ok(broker_result(&resp));
    }
    let (target, target_by_id) = require_target(
        args.conversation_id.as_deref(),
        args.recipient.as_deref(),
        None,
    )?;
    let reply_target = args
        .message
        .as_deref()
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .ok_or_else(|| {
            DoudouError::new(
                "MISSING_ARGUMENT",
                "A target message ID or text (--message) is required for chat reply.",
            )
        })?;
    let image = args.image.as_deref().map(|p| {
        absolutize_path(&doudou_core::expand_tilde(p))
            .display()
            .to_string()
    });
    let video = args.video.as_deref().map(|p| {
        absolutize_path(&doudou_core::expand_tilde(p))
            .display()
            .to_string()
    });
    let cover = args.cover.as_deref().map(|p| {
        absolutize_path(&doudou_core::expand_tilde(p))
            .display()
            .to_string()
    });
    let mentions = parse_mentions(&args.at);
    let client = build_broker_client(home, data_root, &args.profile, false)?;
    let resp = client
        .request_async(
            "chat.send.preview",
            json!({
                "target": target,
                "target_by_id": target_by_id,
                "text": args.text,
                "image": image,
                "video": video,
                "cover": cover,
                "reply": reply_target,
                "at": mentions,
            }),
            CommandSemantics::Read,
            None,
            true,
        )
        .await?;
    Ok(broker_result(&resp))
}

async fn handle_protocol(
    home: &Path,
    data_root: &Path,
    command: &ProtocolCommand,
) -> Result<Value> {
    match command {
        ProtocolCommand::Send(args) => handle_send(home, data_root, args).await,
        ProtocolCommand::SendBatch(args) => handle_send_batch(home, data_root, args).await,
        ProtocolCommand::Reply(args) => handle_reply(home, data_root, args).await,
        ProtocolCommand::Capture { profile, timeout } => {
            let client = build_broker_client(home, data_root, profile, false)?;
            let resp = client
                .request_async(
                    "protocol.capture",
                    json!({ "timeout_seconds": timeout }),
                    CommandSemantics::Control,
                    None,
                    true,
                )
                .await?;
            Ok(broker_result(&resp))
        }
    }
}

fn parse_csv_strings(raw: Option<&str>) -> Vec<String> {
    raw.unwrap_or_default()
        .split(',')
        .map(str::trim)
        .filter(|item| !item.is_empty())
        .map(ToOwned::to_owned)
        .collect()
}

async fn handle_chat(home: &Path, data_root: &Path, command: &ChatCommand) -> Result<Value> {
    let (profile, rpc_cmd, params, semantics): (&str, &str, Value, CommandSemantics) = match command
    {
        ChatCommand::Send(args) => return Box::pin(handle_send(home, data_root, args)).await,
        ChatCommand::Reply(args) => return Box::pin(handle_reply(home, data_root, args)).await,
        ChatCommand::SendBatch(args) => {
            return Box::pin(handle_send_batch(home, data_root, args)).await;
        }
        ChatCommand::Diagnose(args) => {
            return Box::pin(handle_page_doctor(home, data_root, args)).await;
        }
        ChatCommand::Like(args) => {
            if args.confirm {
                let id = require_plan_id(args.plan_id.as_deref())?;
                (
                    &args.profile,
                    "chat.like.execute",
                    json!({ "plan_id": id }),
                    CommandSemantics::Write,
                )
            } else {
                (
                    &args.profile,
                    "chat.like.preview",
                    json!({
                        "target": args.conversation,
                        "message": args.message,
                        "remove": args.unlike,
                        "property_key": args.reaction,
                    }),
                    CommandSemantics::Read,
                )
            }
        }
        ChatCommand::Recall(args) => {
            if args.confirm {
                let id = require_plan_id(args.plan_id.as_deref())?;
                (
                    &args.profile,
                    "chat.message.recall.execute",
                    json!({ "plan_id": id }),
                    CommandSemantics::Write,
                )
            } else {
                let (target, target_by_id) = require_target(
                    args.conversation_id.as_deref(),
                    None,
                    args.conversation.as_deref(),
                )?;
                (
                    &args.profile,
                    "chat.message.recall.preview",
                    json!({
                        "target": target,
                        "target_by_id": target_by_id,
                        "message": args.message,
                    }),
                    CommandSemantics::Read,
                )
            }
        }
        ChatCommand::DeleteMessage(args) => {
            if args.confirm {
                let id = require_plan_id(args.plan_id.as_deref())?;
                (
                    &args.profile,
                    "chat.message.delete.execute",
                    json!({ "plan_id": id }),
                    CommandSemantics::Write,
                )
            } else {
                let (target, target_by_id) = require_target(
                    args.conversation_id.as_deref(),
                    None,
                    args.conversation.as_deref(),
                )?;
                (
                    &args.profile,
                    "chat.message.delete.preview",
                    json!({
                        "target": target,
                        "target_by_id": target_by_id,
                        "message": args.message,
                    }),
                    CommandSemantics::Read,
                )
            }
        }
        ChatCommand::DeleteConversation(args) => {
            if args.confirm {
                let id = require_plan_id(args.plan_id.as_deref())?;
                (
                    &args.profile,
                    "chat.conversation.delete.execute",
                    json!({ "plan_id": id }),
                    CommandSemantics::Write,
                )
            } else {
                let (target, target_by_id) = require_target(
                    args.conversation_id.as_deref(),
                    None,
                    args.conversation.as_deref(),
                )?;
                (
                    &args.profile,
                    "chat.conversation.delete.preview",
                    json!({
                        "target": target,
                        "target_by_id": target_by_id,
                    }),
                    CommandSemantics::Read,
                )
            }
        }
        ChatCommand::MarkRead(args) => {
            if args.confirm {
                let id = require_plan_id(args.plan_id.as_deref())?;
                (
                    &args.profile,
                    "chat.conversation.mark_read.execute",
                    json!({ "plan_id": id }),
                    CommandSemantics::Write,
                )
            } else {
                let targets_by_id =
                    args.conversation_id.is_some() || args.conversation_ids.is_some();
                let mut targets = if targets_by_id {
                    let mut list = parse_csv_strings(args.conversation_ids.as_deref());
                    if let Some(single) = args
                        .conversation_id
                        .as_deref()
                        .map(str::trim)
                        .filter(|s| !s.is_empty())
                    {
                        list.push(single.to_owned());
                    }
                    list
                } else {
                    let mut list = parse_csv_strings(args.conversations.as_deref());
                    if let Some(single) = args
                        .conversation
                        .as_deref()
                        .map(str::trim)
                        .filter(|s| !s.is_empty())
                    {
                        list.push(single.to_owned());
                    }
                    list
                };
                targets.dedup();
                (
                    &args.profile,
                    "chat.conversation.mark_read.preview",
                    json!({
                        "targets": targets,
                        "targets_by_id": targets_by_id,
                        "read_index": args.read_index,
                        "all_strangers": args.all_strangers,
                    }),
                    CommandSemantics::Read,
                )
            }
        }
        ChatCommand::Setting(args) => {
            if args.confirm {
                let id = require_plan_id(args.plan_id.as_deref())?;
                (
                    &args.profile,
                    "chat.conversation.setting.execute",
                    json!({ "plan_id": id }),
                    CommandSemantics::Write,
                )
            } else {
                let (target, target_by_id) = require_target(
                    args.conversation_id.as_deref(),
                    None,
                    args.conversation.as_deref(),
                )?;
                (
                    &args.profile,
                    "chat.conversation.setting.preview",
                    json!({
                        "target": target,
                        "target_by_id": target_by_id,
                        "stick_on_top": args.pin,
                        "mute": args.mute,
                        "favorite": args.favorite,
                        "push_status": args.push_status,
                    }),
                    CommandSemantics::Read,
                )
            }
        }
        ChatCommand::GroupCreate(args) => {
            if args.confirm {
                let id = require_plan_id(args.plan_id.as_deref())?;
                (
                    &args.profile,
                    "chat.group.create.execute",
                    json!({ "plan_id": id }),
                    CommandSemantics::Write,
                )
            } else {
                (
                    &args.profile,
                    "chat.group.create.preview",
                    json!({
                        "members": parse_csv_strings(args.members.as_deref()),
                        "name": args.name,
                        "description": args.description,
                    }),
                    CommandSemantics::Read,
                )
            }
        }
        ChatCommand::GroupAdd(args) => {
            if args.confirm {
                let id = require_plan_id(args.plan_id.as_deref())?;
                (
                    &args.profile,
                    "chat.group.add.execute",
                    json!({ "plan_id": id }),
                    CommandSemantics::Write,
                )
            } else {
                let (target, target_by_id) = require_target(
                    args.conversation_id.as_deref(),
                    None,
                    args.conversation.as_deref(),
                )?;
                (
                    &args.profile,
                    "chat.group.add.preview",
                    json!({
                        "target": target,
                        "target_by_id": target_by_id,
                        "members": parse_csv_strings(args.members.as_deref()),
                    }),
                    CommandSemantics::Read,
                )
            }
        }
        ChatCommand::GroupLeave(args) => {
            if args.confirm {
                let id = require_plan_id(args.plan_id.as_deref())?;
                (
                    &args.profile,
                    "chat.group.leave.execute",
                    json!({ "plan_id": id }),
                    CommandSemantics::Write,
                )
            } else {
                let (target, target_by_id) = require_target(
                    args.conversation_id.as_deref(),
                    None,
                    args.conversation.as_deref(),
                )?;
                (
                    &args.profile,
                    "chat.group.leave.preview",
                    json!({
                        "target": target,
                        "target_by_id": target_by_id,
                        "dissolve": args.dissolve,
                    }),
                    CommandSemantics::Read,
                )
            }
        }
        ChatCommand::AudioText(args) => {
            let (target, target_by_id) = require_target(
                args.conversation_id.as_deref(),
                None,
                args.conversation.as_deref(),
            )?;
            (
                &args.profile,
                "chat.message.audio_text",
                json!({
                    "target": target,
                    "target_by_id": target_by_id,
                    "message": args.message,
                }),
                CommandSemantics::Read,
            )
        }
        ChatCommand::ReadIndex(args) => {
            let (target, target_by_id) = require_target(
                args.conversation_id.as_deref(),
                None,
                args.conversation.as_deref(),
            )?;
            (
                &args.profile,
                "chat.conversation.read_index",
                json!({
                    "target": target,
                    "target_by_id": target_by_id,
                }),
                CommandSemantics::Read,
            )
        }
        ChatCommand::CoreInfo(args) => {
            let (target, target_by_id) = require_target(
                args.conversation_id.as_deref(),
                None,
                args.conversation.as_deref(),
            )?;
            (
                &args.profile,
                "chat.conversation.core_info",
                json!({
                    "target": target,
                    "target_by_id": target_by_id,
                }),
                CommandSemantics::Read,
            )
        }
        ChatCommand::Watch(args) => {
            if !args.timeout.is_finite() || args.timeout <= 0.0 {
                return Err(DoudouError::new(
                    "INVALID_PARAMS",
                    "--timeout must be a positive number of seconds.",
                ));
            }
            let event_types: Vec<String> = args
                .event_types
                .as_deref()
                .map(|raw| {
                    raw.split(',')
                        .map(str::trim)
                        .filter(|s| !s.is_empty())
                        .map(str::to_ascii_lowercase)
                        .collect()
                })
                .unwrap_or_default();
            let client = build_broker_client(home, data_root, &args.profile, false)?;
            if args.follow {
                let poll_timeout = args.timeout.clamp(1.0, 300.0);
                let rpc_timeout =
                    (poll_timeout + 45.0).clamp(15.0, doudou_runtime::MAX_COMMAND_TIMEOUT_SECONDS);
                let mut cursor = args.since_cursor;
                let mut include_buffered = args.include_buffered;
                let mut total_events: usize = 0;
                loop {
                    let params = json!({
                        "conversation_id": args.conversation_id,
                        "timeout_seconds": poll_timeout,
                        "limit": args.limit.clamp(1, 500),
                        "include_buffered": include_buffered,
                        "since_cursor": cursor,
                        "eager": true,
                        "event_types": if event_types.is_empty() { Value::Null } else { json!(event_types) },
                    });
                    include_buffered = false;
                    let resp = tokio::select! {
                        res = client.request_async_with_timeout(
                            "chat.watch",
                            params,
                            CommandSemantics::Read,
                            None,
                            true,
                            Some(rpc_timeout),
                        ) => res?,
                        _ = tokio::signal::ctrl_c() => {
                            return Ok(json!({
                                "status": "stopped",
                                "follow": true,
                                "total_events": total_events,
                                "next_cursor": cursor,
                            }));
                        }
                    };
                    let batch = broker_result(&resp);
                    if let Some(next) = batch.get("next_cursor").and_then(Value::as_u64) {
                        cursor = Some(next);
                    }
                    if batch.get("gap_detected").and_then(Value::as_bool) == Some(true) {
                        emit(&json!({
                            "event": "cursor_gap",
                            "oldest_cursor": batch["oldest_cursor"],
                            "next_cursor": batch["next_cursor"],
                            "dropped_frames": batch["dropped_frames"],
                        }));
                    }
                    if let Some(items) = batch.get("events").and_then(Value::as_array) {
                        for item in items {
                            emit(item);
                            total_events += 1;
                        }
                    }
                }
            }
            let watch_timeout = args.timeout.clamp(0.1, 300.0);
            let rpc_timeout =
                (watch_timeout + 45.0).clamp(15.0, doudou_runtime::MAX_COMMAND_TIMEOUT_SECONDS);
            let params = json!({
                "conversation_id": args.conversation_id,
                "timeout_seconds": watch_timeout,
                "limit": args.limit.clamp(1, 500),
                "include_buffered": args.include_buffered,
                "since_cursor": args.since_cursor,
                "eager": true,
                "event_types": if event_types.is_empty() { Value::Null } else { json!(event_types) },
            });
            let resp = client
                .request_async_with_timeout(
                    "chat.watch",
                    params,
                    CommandSemantics::Read,
                    None,
                    true,
                    Some(rpc_timeout),
                )
                .await?;
            return Ok(broker_result(&resp));
        }
    };
    let client = build_broker_client(home, data_root, profile, false)?;
    let resp = client
        .request_async(rpc_cmd, params, semantics, None, true)
        .await?;
    Ok(broker_result(&resp))
}

async fn handle_live(home: &Path, data_root: &Path, command: &LiveCommand) -> Result<Value> {
    match command {
        LiveCommand::Status(args) => {
            let client = build_broker_client(home, data_root, &args.profile, false)?;
            let params = json!({
                "uids": args.uids,
                "sec_uids": args.sec_uids,
                "targets": args.targets,
                "distribution_scene": args.distribution_scene,
            });
            let resp = client
                .request_async("live.status", params, CommandSemantics::Read, None, true)
                .await?;
            Ok(broker_result(&resp))
        }
        LiveCommand::Watch(args) => {
            if !args.timeout.is_finite() || args.timeout <= 0.0 {
                return Err(DoudouError::new(
                    "INVALID_PARAMS",
                    "--timeout must be a positive number of seconds.",
                ));
            }
            if !args.poll_interval.is_finite() || args.poll_interval <= 0.0 {
                return Err(DoudouError::new(
                    "INVALID_PARAMS",
                    "--poll-interval must be a positive number of seconds.",
                ));
            }
            let client = build_broker_client(home, data_root, &args.profile, false)?;
            if args.follow {
                let poll_timeout = args.timeout.clamp(1.0, 300.0);
                let rpc_timeout =
                    (poll_timeout + 45.0).clamp(15.0, doudou_runtime::MAX_COMMAND_TIMEOUT_SECONDS);
                let mut cursor = args.since_cursor;
                let mut include_buffered = args.include_buffered;
                let mut known_live_rooms = Value::Null;
                let mut resolved_targets = Value::Null;
                let mut skip_follow_check = false;
                let mut emit_initial = args.emit_initial;
                let mut total_events: usize = 0;
                loop {
                    let params = json!({
                        "uids": args.uids,
                        "sec_uids": args.sec_uids,
                        "targets": args.targets,
                        "timeout_seconds": poll_timeout,
                        "poll_interval_seconds": args.poll_interval,
                        "limit": args.limit.clamp(1, 500),
                        "emit_initial": emit_initial,
                        "include_im_cards": !args.no_im_cards,
                        "include_buffered": include_buffered,
                        "since_cursor": cursor,
                        "distribution_scene": args.distribution_scene,
                        "eager": true,
                        "skip_follow_check": skip_follow_check,
                        "resolved_targets": resolved_targets,
                        "known_live_rooms": known_live_rooms,
                    });
                    include_buffered = false;
                    emit_initial = false;
                    let resp = tokio::select! {
                        res = client.request_async_with_timeout(
                            "live.watch",
                            params,
                            CommandSemantics::Read,
                            None,
                            true,
                            Some(rpc_timeout),
                        ) => res?,
                        _ = tokio::signal::ctrl_c() => {
                            return Ok(json!({
                                "status": "stopped",
                                "follow": true,
                                "total_events": total_events,
                                "next_cursor": cursor,
                                "known_live_rooms": known_live_rooms,
                            }));
                        }
                    };
                    let batch = broker_result(&resp);
                    if !skip_follow_check {
                        emit(&json!({
                            "event": "live_watch_preflight",
                            "scope": batch["scope"],
                            "target_checks": batch["target_checks"],
                            "known_live_rooms": batch["known_live_rooms"],
                            "channels": batch["channels"],
                        }));
                        if batch
                            .get("target_checks")
                            .and_then(Value::as_array)
                            .is_some_and(|a| !a.is_empty())
                        {
                            resolved_targets = batch["target_checks"].clone();
                        }
                        skip_follow_check = true;
                    }
                    if let Some(next) = batch.get("next_cursor").and_then(Value::as_u64) {
                        cursor = Some(next);
                    }
                    if let Some(known) = batch.get("known_live_rooms").filter(|v| !v.is_null()) {
                        known_live_rooms = known.clone();
                    }
                    if batch.get("gap_detected").and_then(Value::as_bool) == Some(true) {
                        emit(&json!({
                            "event": "cursor_gap",
                            "oldest_cursor": batch["oldest_cursor"],
                            "next_cursor": batch["next_cursor"],
                            "dropped_frames": batch["dropped_frames"],
                        }));
                    }
                    if let Some(items) = batch.get("events").and_then(Value::as_array) {
                        for item in items {
                            emit(item);
                            total_events += 1;
                        }
                    }
                }
            }
            let watch_timeout = args.timeout.clamp(0.1, 300.0);
            let rpc_timeout =
                (watch_timeout + 45.0).clamp(15.0, doudou_runtime::MAX_COMMAND_TIMEOUT_SECONDS);
            let params = json!({
                "uids": args.uids,
                "sec_uids": args.sec_uids,
                "targets": args.targets,
                "timeout_seconds": watch_timeout,
                "poll_interval_seconds": args.poll_interval,
                "limit": args.limit.clamp(1, 500),
                "emit_initial": args.emit_initial,
                "include_im_cards": !args.no_im_cards,
                "include_buffered": args.include_buffered,
                "since_cursor": args.since_cursor,
                "distribution_scene": args.distribution_scene,
                "eager": true,
            });
            let resp = client
                .request_async_with_timeout(
                    "live.watch",
                    params,
                    CommandSemantics::Read,
                    None,
                    true,
                    Some(rpc_timeout),
                )
                .await?;
            Ok(broker_result(&resp))
        }
    }
}

async fn handle_identity(
    home: &Path,
    data_root: &Path,
    command: &IdentityCommand,
) -> Result<Value> {
    match command {
        IdentityCommand::Resolve { profile, douyin_id } => {
            assert_supported_identity_records(home, data_root, profile)?;
            initialize_roots(home, data_root)?;
            let client = build_broker_client(home, data_root, profile, false)?;
            let resp = client
                .request_async(
                    "identity.resolve",
                    json!({ "douyin_id": douyin_id }),
                    CommandSemantics::Read,
                    None,
                    true,
                )
                .await?;
            Ok(broker_result(&resp))
        }
    }
}

async fn handle_videos(home: &Path, data_root: &Path, command: &VideosCommand) -> Result<Value> {
    match command {
        VideosCommand::Collect {
            profile,
            douyin_id,
            max_pages,
        } => {
            let client = build_broker_client(home, data_root, profile, false)?;
            let resp = client
                .request_async(
                    "videos.collect",
                    json!({
                        "douyin_id": douyin_id,
                        "max_pages": max_pages,
                    }),
                    CommandSemantics::Read,
                    None,
                    true,
                )
                .await?;
            Ok(broker_result(&resp))
        }
    }
}

fn publish_json(raw: &str) -> Result<Value> {
    let contents = if let Some(path) = raw.strip_prefix('@') {
        let expanded = expand_tilde(Path::new(path));
        std::fs::read_to_string(&expanded).map_err(|err| {
            DoudouError::new("INVALID_PARAMS", format!("Cannot read {path}: {err}"))
        })?
    } else {
        raw.to_owned()
    };
    serde_json::from_str(contents.trim_start_matches('\u{feff}'))
        .map_err(|err| DoudouError::new("INVALID_PARAMS", format!("Invalid publish JSON: {err}")))
}

async fn resolve_mix_by_name(
    home: &Path,
    data_root: &Path,
    profile: &str,
    query: &str,
) -> Result<(String, String, u64)> {
    const MAX_MIX_LIST_PAGES: usize = 50;
    let needle = query.trim();
    if needle.is_empty() {
        return Err(DoudouError::new(
            "INVALID_PARAMS",
            "--mix-name cannot be empty.",
        ));
    }
    let client = build_broker_client(home, data_root, profile, false)?;
    let mut cursor = 0u64;
    let mut seen_cursors = std::collections::BTreeSet::from([cursor]);
    let mut seen_mix_ids = std::collections::BTreeSet::new();
    let mut all_mixes = Vec::new();
    let mut completed = false;
    for _ in 0..MAX_MIX_LIST_PAGES {
        let resp = client
            .request_async(
                "video.mixes.list",
                json!({ "all": true, "count": 50, "cursor": cursor }),
                CommandSemantics::Read,
                None,
                true,
            )
            .await?;
        let res = broker_result(&resp);
        let page_items = res["mixes"].as_array().ok_or_else(|| {
            DoudouError::new(
                "PROTOCOL_SCHEMA_DRIFTED",
                "Creator mix list omitted normalized `mixes` array.",
            )
        })?;
        for item in page_items {
            if let Some(id) = item["mix_id"].as_str()
                && seen_mix_ids.insert(id.to_owned())
            {
                all_mixes.push(item.clone());
            }
        }
        let has_more = res["has_more"].as_bool().unwrap_or(false);
        if !has_more {
            completed = true;
            break;
        }
        let next_cursor = doudou_protocol::creator_u64(&res["cursor"]).ok_or_else(|| {
            DoudouError::new(
                "PROTOCOL_SCHEMA_DRIFTED",
                "Creator mix list reported `has_more` without a numeric cursor.",
            )
        })?;
        if page_items.is_empty() || !seen_cursors.insert(next_cursor) {
            return Err(DoudouError::new(
                "CREATOR_MIX_LIST_FAILED",
                format!(
                    "Creator Studio mix list pagination stalled at cursor {next_cursor} while resolving `{needle}`; pass explicit `--mix-id`."
                ),
            )
            .with_details(json!({
                "query": needle,
                "cursor": next_cursor,
                "fetched_mixes": all_mixes.len(),
            })));
        }
        cursor = next_cursor;
    }
    if !completed {
        return Err(DoudouError::new(
            "CREATOR_MIX_LIST_FAILED",
            format!(
                "Creator Studio mix list exceeded {MAX_MIX_LIST_PAGES} pages while resolving `{needle}`; pass explicit `--mix-id`."
            ),
        )
        .with_details(json!({
            "query": needle,
            "fetched_mixes": all_mixes.len(),
            "max_pages": MAX_MIX_LIST_PAGES,
        })));
    }
    let needle_lower = needle.to_lowercase();
    let exact: Vec<&Value> = all_mixes
        .iter()
        .filter(|m| {
            m["mix_name"]
                .as_str()
                .is_some_and(|name| name.trim().to_lowercase() == needle_lower)
        })
        .collect();
    if exact.len() > 1 {
        return Err(DoudouError::new(
            "MIX_AMBIGUOUS",
            format!(
                "Multiple Creator Studio mixes share the exact name `{needle}`. Pass an explicit `--mix-id`."
            ),
        )
        .with_details(json!({
            "query": needle,
            "candidates": exact.iter().map(|m| json!({"mix_id": m["mix_id"], "mix_name": m["mix_name"], "status": m["status"], "status_label": m["status_label"]})).collect::<Vec<_>>(),
        })));
    }
    let chosen = if exact.len() == 1 {
        exact[0]
    } else {
        let partial: Vec<&Value> = all_mixes
            .iter()
            .filter(|m| {
                m["mix_name"]
                    .as_str()
                    .is_some_and(|name| name.to_lowercase().contains(&needle_lower))
            })
            .collect();
        match partial.len() {
            0 => {
                return Err(DoudouError::new(
                    "MIX_NOT_FOUND",
                    format!("No Creator Studio mix matched `{needle}`."),
                )
                .with_details(json!({
                    "query": needle,
                    "available": all_mixes.iter().map(|m| json!({"mix_id": m["mix_id"], "mix_name": m["mix_name"], "status": m["status"], "status_label": m["status_label"]})).collect::<Vec<_>>(),
                })));
            }
            1 => partial[0],
            _ => {
                return Err(DoudouError::new(
                    "MIX_AMBIGUOUS",
                    format!(
                        "Multiple mixes matched `{needle}`. Pass an exact --mix-name or explicit --mix-id."
                    ),
                )
                .with_details(json!({
                    "query": needle,
                    "candidates": partial.iter().map(|m| json!({"mix_id": m["mix_id"], "mix_name": m["mix_name"], "status": m["status"], "status_label": m["status_label"]})).collect::<Vec<_>>(),
                })));
            }
        }
    };
    let mix_id = chosen["mix_id"]
        .as_str()
        .filter(|s| !s.is_empty())
        .ok_or_else(|| DoudouError::new("MIX_NOT_FOUND", "Matched mix is missing mix_id."))?
        .to_owned();
    let mix_name = chosen["mix_name"].as_str().unwrap_or(needle).to_owned();
    let next_order = doudou_protocol::creator_u64(&chosen["next_mix_order"])
        .or_else(|| doudou_protocol::creator_u64(&chosen["episode_count"]))
        .unwrap_or(0);
    Ok((mix_id, mix_name, next_order))
}

async fn resolve_game_anchor_by_name(
    home: &Path,
    data_root: &Path,
    profile: &str,
    query: &str,
) -> Result<Value> {
    let needle = query.trim();
    if needle.is_empty() {
        return Err(DoudouError::new(
            "INVALID_PARAMS",
            "--game cannot be empty.",
        ));
    }
    let client = build_broker_client(home, data_root, profile, false)?;
    let resp = client
        .request_async(
            "video.games.search",
            json!({ "query": needle, "limit": 20 }),
            CommandSemantics::Read,
            None,
            true,
        )
        .await?;
    let res = broker_result(&resp);
    let games = res["games"].as_array().cloned().unwrap_or_default();
    let needle_lower = needle.to_lowercase();
    let exact: Vec<&Value> = games
        .iter()
        .filter(|g| {
            g["name"]
                .as_str()
                .is_some_and(|n| n.trim().to_lowercase() == needle_lower)
                || g["anchor_title"]
                    .as_str()
                    .is_some_and(|n| n.trim().to_lowercase() == needle_lower)
        })
        .collect();
    let chosen = if exact.len() == 1 {
        exact[0]
    } else if games.len() == 1 {
        &games[0]
    } else if games.is_empty() {
        return Err(DoudouError::new(
            "GAME_ANCHOR_NOT_FOUND",
            format!("No attachable Creator Studio game anchor matched `{needle}`."),
        )
        .with_details(json!({ "query": needle })));
    } else {
        return Err(DoudouError::new(
            "GAME_ANCHOR_AMBIGUOUS",
            format!(
                "Multiple game anchors matched `{needle}`. Pass an exact --game name or inspect `doudou video games --profile {profile} --query \"{needle}\"`."
            ),
        )
        .with_details(json!({
            "query": needle,
            "candidates": games.iter().map(|g| json!({
                "name": g["name"],
                "anchor_id": g["anchor_id"],
                "anchor_type": g["anchor_type"],
            })).collect::<Vec<_>>(),
        })));
    };
    Ok(chosen["anchor"].clone())
}

async fn resolve_poi_by_query(
    home: &Path,
    data_root: &Path,
    profile: &str,
    query: &str,
) -> Result<(String, String)> {
    let needle = query.trim();
    if needle.is_empty() {
        return Err(DoudouError::new(
            "INVALID_PARAMS",
            "--poi-query cannot be empty.",
        ));
    }
    let client = build_broker_client(home, data_root, profile, false)?;
    let resp = client
        .request_async(
            "video.pois.search",
            json!({ "query": needle, "count": 10, "page": 1 }),
            CommandSemantics::Read,
            None,
            true,
        )
        .await?;
    let res = broker_result(&resp);
    let pois = res["pois"].as_array().cloned().unwrap_or_default();
    let needle_lower = needle.to_lowercase();
    let chosen = pois
        .iter()
        .find(|p| {
            p["poi_name"]
                .as_str()
                .is_some_and(|n| n.trim().to_lowercase() == needle_lower)
        })
        .or_else(|| pois.first())
        .ok_or_else(|| {
            DoudouError::new(
                "POI_NOT_FOUND",
                format!("No location POI matched `{needle}`."),
            )
            .with_details(json!({ "query": needle }))
        })?;
    let poi_id = chosen["poi_id"]
        .as_str()
        .filter(|s| !s.is_empty())
        .ok_or_else(|| DoudouError::new("POI_NOT_FOUND", "Matched POI is missing poi_id."))?
        .to_owned();
    let poi_name = chosen["poi_name"].as_str().unwrap_or(needle).to_owned();
    Ok((poi_id, poi_name))
}

async fn handle_video(home: &Path, data_root: &Path, command: &VideoCommand) -> Result<Value> {
    match command {
        VideoCommand::Publish { args: a } => {
            let confirmed = a
                .confirm
                .then(|| require_plan_id(a.plan_id.as_deref()))
                .transpose()?;
            let profile = a.profile.as_deref().ok_or_else(|| {
                DoudouError::new("MISSING_ARGUMENT", "Publishing requires --profile.")
            })?;
            if let Some(id) = confirmed {
                let client = build_broker_client(home, data_root, profile, false)?;
                let response = client
                    .request_async(
                        "video.publish.execute",
                        json!({"plan_id":id}),
                        CommandSemantics::Write,
                        None,
                        true,
                    )
                    .await?;
                return Ok(broker_result(&response));
            }
            let path = a.file.as_ref().ok_or_else(|| {
                DoudouError::new("VIDEO_FILE_NOT_FOUND", "Preview requires --file.")
            })?;
            let video_path = absolutize_path(&expand_tilde(path));
            if !video_path.is_file() {
                return Err(DoudouError::new(
                    "VIDEO_FILE_NOT_FOUND",
                    format!(
                        "Expected a readable regular file at {}",
                        video_path.display()
                    ),
                ));
            }
            let cover_path = a
                .cover
                .as_deref()
                .map(|p| absolutize_path(&expand_tilde(p)));
            let horizontal_cover_path = a
                .horizontal_cover
                .as_deref()
                .map(|p| absolutize_path(&expand_tilde(p)));
            let (_, profile_paths) = load_profile(home, data_root, profile)?;
            let canonical_profile = profile_paths.profile_id.as_str();
            let mut mix_id = a.mix_id.clone();
            let mut mix_name = a.mix_name.clone();
            let mut mix_order = a.mix_order.unwrap_or(0);
            if let Some(name_query) = a.mix_name.as_deref() {
                let (resolved_id, resolved_name, next_order) =
                    resolve_mix_by_name(home, data_root, canonical_profile, name_query).await?;
                mix_id = Some(resolved_id);
                mix_name = Some(resolved_name);
                if a.mix_order.is_none() {
                    mix_order = next_order;
                }
            }
            let mut poi_id = a.poi_id.clone();
            let mut poi_name = a.poi_name.clone();
            if let Some(pq) = a.poi_query.as_deref() {
                let (resolved_id, resolved_name) =
                    resolve_poi_by_query(home, data_root, canonical_profile, pq).await?;
                poi_id = Some(resolved_id);
                if poi_name.is_none() {
                    poi_name = Some(resolved_name);
                }
            }
            let anchor = if let Some(game_query) = a.game.as_deref() {
                Some(
                    resolve_game_anchor_by_name(home, data_root, canonical_profile, game_query)
                        .await?,
                )
            } else if let Some(raw_anchor) = a.anchor_json.as_deref() {
                let value = publish_json(raw_anchor)?;
                if value.is_null() {
                    return Err(DoudouError::new("INVALID_PARAMS", "anchor cannot be null."));
                }
                Some(value)
            } else {
                None
            };
            let mut payload = json!({"video_path":video_path,"cover_path":cover_path,"horizontal_cover_path":horizontal_cover_path,
                "title":a.title,"caption":a.caption,"tags":a.tags,"cover_delay":a.cover_delay,"visibility":a.visibility.as_str(),
                "allow_download":a.allow_download,"schedule_at":a.schedule_at,"poi_id":poi_id,"poi_name":poi_name,
                "mix_id":mix_id,"mix_name":mix_name,"mix_order":mix_order,"anchor":anchor,"hotspot":a.hotspot,"music_id":a.music_id,"sync_toutiao":a.sync_toutiao});
            for (key, raw) in [
                ("declaration", &a.declare_json),
                ("chapters", &a.chapters_json),
                ("extra_item_patch", &a.extra_json),
            ] {
                if let Some(raw) = raw {
                    let value = publish_json(raw)?;
                    if value.is_null() {
                        return Err(DoudouError::new(
                            "INVALID_PARAMS",
                            format!("{key} cannot be null."),
                        ));
                    }
                    payload[key] = value;
                }
            }
            doudou_runtime::features::video::plan_publish(
                home,
                data_root,
                canonical_profile,
                &payload,
            )
        }
        VideoCommand::Works(a) => {
            let client = build_broker_client(home, data_root, &a.profile, false)?;
            let response = client
                .request_async(
                    "video.works.list",
                    json!({"status":a.status,"count":a.count,"cursor":a.cursor}),
                    CommandSemantics::Read,
                    None,
                    true,
                )
                .await?;
            Ok(broker_result(&response))
        }
        VideoCommand::Mixes(a) => {
            let client = build_broker_client(home, data_root, &a.profile, false)?;
            let response = client
                .request_async(
                    "video.mixes.list",
                    json!({"status":a.status,"all":a.all,"count":a.count,"cursor":a.cursor}),
                    CommandSemantics::Read,
                    None,
                    true,
                )
                .await?;
            Ok(broker_result(&response))
        }
        VideoCommand::MixDetail(a) => {
            let client = build_broker_client(home, data_root, &a.profile, false)?;
            let response = client
                .request_async(
                    "video.mix.detail",
                    json!({"mix_id":a.mix_id,"mix_name":a.mix_name}),
                    CommandSemantics::Read,
                    None,
                    true,
                )
                .await?;
            Ok(broker_result(&response))
        }
        VideoCommand::MixItems(a) => {
            let client = build_broker_client(home, data_root, &a.profile, false)?;
            let response = client
                .request_async(
                    "video.mix.items",
                    json!({
                        "mix_id": a.mix_id,
                        "mix_name": a.mix_name,
                        "count": a.count,
                        "cursor": a.cursor,
                    }),
                    CommandSemantics::Read,
                    None,
                    true,
                )
                .await?;
            Ok(broker_result(&response))
        }
        VideoCommand::MixCreate(a) => {
            if a.confirm {
                let id = require_plan_id(a.plan_id.as_deref())?;
                let client = build_broker_client(home, data_root, &a.profile, false)?;
                let response = client
                    .request_async(
                        "video.mix.create.execute",
                        json!({"plan_id": id}),
                        CommandSemantics::Write,
                        None,
                        true,
                    )
                    .await?;
                return Ok(broker_result(&response));
            }
            let cover_path = a
                .cover
                .as_deref()
                .map(|p| absolutize_path(&expand_tilde(p)).display().to_string());
            let client = build_broker_client(home, data_root, &a.profile, false)?;
            let response = client
                .request_async(
                    "video.mix.create.preview",
                    json!({
                        "title": a.title,
                        "desc": a.desc,
                        "cover_path": cover_path,
                        "cover_uri": a.cover_uri,
                        "items": a.items,
                    }),
                    CommandSemantics::Read,
                    None,
                    true,
                )
                .await?;
            Ok(broker_result(&response))
        }
        VideoCommand::MixUpdate(a) => {
            if a.confirm {
                let id = require_plan_id(a.plan_id.as_deref())?;
                let client = build_broker_client(home, data_root, &a.profile, false)?;
                let response = client
                    .request_async(
                        "video.mix.update.execute",
                        json!({"plan_id": id}),
                        CommandSemantics::Write,
                        None,
                        true,
                    )
                    .await?;
                return Ok(broker_result(&response));
            }
            let cover_path = a
                .cover
                .as_deref()
                .map(|p| absolutize_path(&expand_tilde(p)).display().to_string());
            let client = build_broker_client(home, data_root, &a.profile, false)?;
            let response = client
                .request_async(
                    "video.mix.update.preview",
                    json!({
                        "mix_id": a.mix_id,
                        "mix_name": a.mix_name,
                        "title": a.title,
                        "desc": a.desc,
                        "clear_desc": a.clear_desc,
                        "cover_path": cover_path,
                        "cover_uri": a.cover_uri,
                        "visibility": a.visibility.map(crate::args::CreatorMixVisibilityArg::as_str),
                    }),
                    CommandSemantics::Read,
                    None,
                    true,
                )
                .await?;
            Ok(broker_result(&response))
        }
        VideoCommand::MixItemsEdit(a) => {
            if a.confirm {
                let id = require_plan_id(a.plan_id.as_deref())?;
                let client = build_broker_client(home, data_root, &a.profile, false)?;
                let response = client
                    .request_async(
                        "video.mix.items.edit.execute",
                        json!({"plan_id": id}),
                        CommandSemantics::Write,
                        None,
                        true,
                    )
                    .await?;
                return Ok(broker_result(&response));
            }
            let client = build_broker_client(home, data_root, &a.profile, false)?;
            let response = client
                .request_async(
                    "video.mix.items.edit.preview",
                    json!({
                        "mix_id": a.mix_id,
                        "mix_name": a.mix_name,
                        "items": if a.items.is_empty() { Value::Null } else { json!(a.items) },
                        "add": a.add,
                        "remove": a.remove,
                        "position": a.position,
                    }),
                    CommandSemantics::Read,
                    None,
                    true,
                )
                .await?;
            Ok(broker_result(&response))
        }
        VideoCommand::MixReorder(a) => {
            if a.confirm {
                let id = require_plan_id(a.plan_id.as_deref())?;
                let client = build_broker_client(home, data_root, &a.profile, false)?;
                let response = client
                    .request_async(
                        "video.mix.reorder.execute",
                        json!({"plan_id": id}),
                        CommandSemantics::Write,
                        None,
                        true,
                    )
                    .await?;
                return Ok(broker_result(&response));
            }
            let client = build_broker_client(home, data_root, &a.profile, false)?;
            let response = client
                .request_async(
                    "video.mix.reorder.preview",
                    json!({
                        "mix_id_a": a.mix_id_a,
                        "mix_name_a": a.mix_name_a,
                        "mix_id_b": a.mix_id_b,
                        "mix_name_b": a.mix_name_b,
                    }),
                    CommandSemantics::Read,
                    None,
                    true,
                )
                .await?;
            Ok(broker_result(&response))
        }
        VideoCommand::MixDelete(a) => {
            if a.confirm {
                let id = require_plan_id(a.plan_id.as_deref())?;
                let client = build_broker_client(home, data_root, &a.profile, false)?;
                let response = client
                    .request_async(
                        "video.mix.delete.execute",
                        json!({"plan_id": id}),
                        CommandSemantics::Write,
                        None,
                        true,
                    )
                    .await?;
                return Ok(broker_result(&response));
            }
            let client = build_broker_client(home, data_root, &a.profile, false)?;
            let response = client
                .request_async(
                    "video.mix.delete.preview",
                    json!({
                        "mix_id": a.mix_id,
                        "mix_name": a.mix_name,
                    }),
                    CommandSemantics::Read,
                    None,
                    true,
                )
                .await?;
            Ok(broker_result(&response))
        }
        VideoCommand::Games(a) => {
            let client = build_broker_client(home, data_root, &a.profile, false)?;
            let response = client
                .request_async(
                    "video.games.search",
                    json!({"query":a.query,"limit":a.limit,"offset":a.offset}),
                    CommandSemantics::Read,
                    None,
                    true,
                )
                .await?;
            Ok(broker_result(&response))
        }
        VideoCommand::Pois(a) => {
            let client = build_broker_client(home, data_root, &a.profile, false)?;
            let response = client
                .request_async(
                    "video.pois.search",
                    json!({"query":a.query,"count":a.count,"page":a.page}),
                    CommandSemantics::Read,
                    None,
                    true,
                )
                .await?;
            Ok(broker_result(&response))
        }
        VideoCommand::Tags(a) => {
            let client = build_broker_client(home, data_root, &a.profile, false)?;
            let response = client
                .request_async(
                    "video.tags.search",
                    json!({"query":a.query}),
                    CommandSemantics::Read,
                    None,
                    true,
                )
                .await?;
            Ok(broker_result(&response))
        }
        VideoCommand::ItemInfo(a) => {
            let client = build_broker_client(home, data_root, &a.profile, false)?;
            let response = client
                .request_async(
                    "video.item.info",
                    json!({"aweme_id":a.aweme_id}),
                    CommandSemantics::Read,
                    None,
                    true,
                )
                .await?;
            Ok(broker_result(&response))
        }
        VideoCommand::Delete(a) => {
            if a.confirm {
                let id = require_plan_id(a.plan_id.as_deref())?;
                let client = build_broker_client(home, data_root, &a.profile, false)?;
                let response = client
                    .request_async(
                        "video.delete.execute",
                        json!({"plan_id":id}),
                        CommandSemantics::Write,
                        None,
                        true,
                    )
                    .await?;
                return Ok(broker_result(&response));
            }
            let aweme_id = a
                .aweme_id
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .ok_or_else(|| DoudouError::new("VIDEO_TARGET_REQUIRED", "Missing aweme_id."))?;
            let (_, profile_paths) = load_profile(home, data_root, &a.profile)?;
            doudou_runtime::features::video::plan_delete_work(
                home,
                data_root,
                &profile_paths.profile_id,
                &json!({"aweme_id": aweme_id}),
            )
        }
        VideoCommand::Comments(a) => {
            let client = build_broker_client(home, data_root, &a.profile, false)?;
            let mut params = json!({
                "aweme_id": a.aweme_id,
                "filter": a.filter.as_str(),
                "crowd": a.crowd.as_str(),
                "sort": a.sort.as_str(),
                "keyword": a.keyword,
                "include_replies": a.include_replies,
                "count": a.count,
                "cursor": a.cursor,
                "max_works": a.max_works,
                "max_reply_pages": a.max_reply_pages,
            });
            if let Some(pages) = a.max_pages {
                params["max_pages"] = json!(pages);
            }
            let response = client
                .request_async(
                    "video.comments.list",
                    params,
                    CommandSemantics::Read,
                    None,
                    true,
                )
                .await?;
            Ok(broker_result(&response))
        }
        VideoCommand::Collect(a) => {
            let client = build_broker_client(home, data_root, &a.profile, false)?;
            let resp = client
                .request_async(
                    "video.collect",
                    json!({
                        "sec_uid": a.sec_uid,
                        "aweme_id": a.aweme_id,
                        "max_pages": a.max_pages,
                        "incremental": a.incremental,
                        "skip_cover": a.skip_cover,
                    }),
                    CommandSemantics::Read,
                    None,
                    true,
                )
                .await?;
            Ok(broker_result(&resp))
        }
        VideoCommand::Comment(a) => {
            let client = build_broker_client(home, data_root, &a.profile, false)?;
            if a.confirm {
                let id = require_plan_id(a.plan_id.as_deref())?;
                let resp = client
                    .request_async(
                        "video.interaction.execute",
                        json!({
                            "operation": "video.comment.create",
                            "plan_id": id,
                        }),
                        CommandSemantics::Write,
                        None,
                        true,
                    )
                    .await?;
                return Ok(broker_result(&resp));
            }
            let image_path = a.image.as_deref().map(|p| {
                absolutize_path(&doudou_core::expand_tilde(p))
                    .display()
                    .to_string()
            });
            let resp = client
                .request_async(
                    "video.interaction.preview",
                    json!({
                        "operation": "video.comment.create",
                        "payload": {
                            "sec_uid": a.sec_uid,
                            "aweme_id": a.aweme_id,
                            "text": a.text.as_deref().unwrap_or(""),
                            "image_path": image_path,
                        },
                    }),
                    CommandSemantics::Read,
                    None,
                    true,
                )
                .await?;
            Ok(broker_result(&resp))
        }
        VideoCommand::Reply(a) => {
            let client = build_broker_client(home, data_root, &a.profile, false)?;
            if a.confirm {
                let id = require_plan_id(a.plan_id.as_deref())?;
                let resp = client
                    .request_async(
                        "video.interaction.execute",
                        json!({
                            "operation": "video.comment.reply",
                            "plan_id": id,
                        }),
                        CommandSemantics::Write,
                        None,
                        true,
                    )
                    .await?;
                return Ok(broker_result(&resp));
            }
            let image_path = a.image.as_deref().map(|p| {
                absolutize_path(&doudou_core::expand_tilde(p))
                    .display()
                    .to_string()
            });
            let resp = client
                .request_async(
                    "video.interaction.preview",
                    json!({
                        "operation": "video.comment.reply",
                        "payload": {
                            "sec_uid": a.sec_uid,
                            "aweme_id": a.aweme_id,
                            "text": a.text.as_deref().unwrap_or(""),
                            "image_path": image_path,
                            "comment": {
                                "cid": a.comment_id,
                                "text": a.comment_text,
                                "digg_count": 0,
                                "user_digged": false,
                            },
                        },
                    }),
                    CommandSemantics::Read,
                    None,
                    true,
                )
                .await?;
            Ok(broker_result(&resp))
        }
        VideoCommand::CommentDelete(a) => {
            let client = build_broker_client(home, data_root, &a.profile, false)?;
            if a.confirm {
                let id = require_plan_id(a.plan_id.as_deref())?;
                let resp = client
                    .request_async(
                        "video.interaction.execute",
                        json!({
                            "operation": "video.comment.delete",
                            "plan_id": id,
                        }),
                        CommandSemantics::Write,
                        None,
                        true,
                    )
                    .await?;
                return Ok(broker_result(&resp));
            }
            let resp = client
                .request_async(
                    "video.interaction.preview",
                    json!({
                        "operation": "video.comment.delete",
                        "payload": {
                            "aweme_id": a.aweme_id,
                            "comment_id": a.comment_id,
                            "block": a.block,
                        },
                    }),
                    CommandSemantics::Read,
                    None,
                    true,
                )
                .await?;
            Ok(broker_result(&resp))
        }
        VideoCommand::Digg(a) => {
            let client = build_broker_client(home, data_root, &a.profile, false)?;
            if a.confirm {
                let id = require_plan_id(a.plan_id.as_deref())?;
                let resp = client
                    .request_async(
                        "video.interaction.execute",
                        json!({
                            "operation": "video.digg",
                            "plan_id": id,
                        }),
                        CommandSemantics::Write,
                        None,
                        true,
                    )
                    .await?;
                return Ok(broker_result(&resp));
            }
            let resp = client
                .request_async(
                    "video.interaction.preview",
                    json!({
                        "operation": "video.digg",
                        "payload": {
                            "aweme_id": a.aweme_id,
                            "like": !a.unlike,
                        },
                    }),
                    CommandSemantics::Read,
                    None,
                    true,
                )
                .await?;
            Ok(broker_result(&resp))
        }
        VideoCommand::Favorite(a) => {
            let client = build_broker_client(home, data_root, &a.profile, false)?;
            if a.confirm {
                let id = require_plan_id(a.plan_id.as_deref())?;
                let resp = client
                    .request_async(
                        "video.interaction.execute",
                        json!({
                            "operation": "video.favorite",
                            "plan_id": id,
                        }),
                        CommandSemantics::Write,
                        None,
                        true,
                    )
                    .await?;
                return Ok(broker_result(&resp));
            }
            let resp = client
                .request_async(
                    "video.interaction.preview",
                    json!({
                        "operation": "video.favorite",
                        "payload": {
                            "aweme_id": a.aweme_id,
                            "collect": !a.unfavorite,
                        },
                    }),
                    CommandSemantics::Read,
                    None,
                    true,
                )
                .await?;
            Ok(broker_result(&resp))
        }
        VideoCommand::Like(a) => {
            let client = build_broker_client(home, data_root, &a.profile, false)?;
            if a.confirm {
                let id = require_plan_id(a.plan_id.as_deref())?;
                let resp = client
                    .request_async(
                        "video.interaction.execute",
                        json!({
                            "operation": "video.comment.like",
                            "plan_id": id,
                        }),
                        CommandSemantics::Write,
                        None,
                        true,
                    )
                    .await?;
                return Ok(broker_result(&resp));
            }
            let mut comment_payload = Map::new();
            comment_payload.insert("cid".to_owned(), json!(a.comment_id));
            if let Some(text) = &a.comment_text {
                comment_payload.insert("text".to_owned(), json!(text));
            }
            if let Some(count) = a.digg_count {
                comment_payload.insert("digg_count".to_owned(), json!(count));
            }
            if a.already_liked {
                comment_payload.insert("user_digged".to_owned(), json!(true));
            }
            let resp = client
                .request_async(
                    "video.interaction.preview",
                    json!({
                        "operation": "video.comment.like",
                        "payload": {
                            "sec_uid": a.sec_uid,
                            "aweme_id": a.aweme_id,
                            "comment": Value::Object(comment_payload),
                        },
                    }),
                    CommandSemantics::Read,
                    None,
                    true,
                )
                .await?;
            Ok(broker_result(&resp))
        }
    }
}

async fn handle_page_doctor(home: &Path, data_root: &Path, args: &PageDoctorArgs) -> Result<Value> {
    let client = build_broker_client(home, data_root, &args.profile, false)?;
    let baseline = args.baseline.as_deref().map(|p| {
        let expanded = doudou_core::expand_tilde(p);
        if expanded.is_absolute() || expanded.is_file() {
            absolutize_path(&expanded).display().to_string()
        } else {
            let under_data_root = data_root.join(&expanded);
            if under_data_root.is_file() {
                absolutize_path(&under_data_root).display().to_string()
            } else {
                absolutize_path(&expanded).display().to_string()
            }
        }
    });
    let resp = client
        .request_async(
            "page.doctor",
            json!({
                "conversation": args.conversation,
                "baseline": baseline,
            }),
            CommandSemantics::Read,
            None,
            true,
        )
        .await?;
    Ok(broker_result(&resp))
}

#[cfg(test)]
mod tests {
    use clap::Parser as _;
    use serde_json::json;

    use super::{
        Cli, finalize_headless_login_result, format_terminal_qr_notice, qr_expires_before_display,
    };

    #[test]
    fn refresh_qr_with_ten_seconds_or_less_before_printing() {
        let now = 1_700_000_000_i64;
        for (exp, refresh) in [
            (now - 1, true),
            (now + 2, true),
            (now + 10, true),
            (now + 11, false),
            (59, false),
        ] {
            let qr = json!({"status":"qr_ready","expire_time":exp});
            assert_eq!(qr_expires_before_display(&qr, now), refresh);
        }
        for qr in [
            json!({"status":"qr_ready"}),
            json!({"status":"sms_required","expire_time":now}),
            json!({"status":"qr_ready","qr_status":"scanned","expire_time":now}),
            json!({"status":"qr_ready","qr_status":"confirmed","expire_time":now}),
        ] {
            assert!(!qr_expires_before_display(&qr, now));
        }
    }

    #[test]
    fn session_logout_alias_is_removed_and_session_close_parses() {
        assert!(Cli::try_parse_from(["doudou", "session", "logout", "--profile", "work"]).is_err());
        assert!(Cli::try_parse_from(["doudou", "session", "close", "--profile", "work"]).is_ok());

        let parsed = Cli::try_parse_from([
            "doudou",
            "doctor",
            "--launch-probe",
            "--chrome-flags",
            "--no-sandbox --disable-gpu",
        ])
        .expect("parse global --chrome-flags with hyphenated values");
        assert_eq!(
            parsed.chrome_flags.as_deref(),
            Some("--no-sandbox --disable-gpu")
        );
    }

    #[test]
    fn format_terminal_qr_notice_falls_back_to_png_path_when_matrix_absent() {
        let png_only = json!({
            "qr_terminal": null,
            "qr_text": null,
            "qr_latest_path": "/tmp/latest-qr.png",
        });
        let notice = format_terminal_qr_notice(&png_only).expect("png notice");
        assert!(notice.contains("/tmp/latest-qr.png"));

        let matrix_and_png = json!({
            "qr_terminal": "##\n##",
            "qr_latest_path": "/tmp/latest-qr.png",
        });
        let combined = format_terminal_qr_notice(&matrix_and_png).expect("combined notice");
        assert!(combined.contains("##\n##"));
        assert!(combined.contains("/tmp/latest-qr.png"));

        assert!(format_terminal_qr_notice(&json!({})).is_none());
    }

    #[test]
    fn finalize_headless_login_rejects_qr_expired() {
        let err = finalize_headless_login_result(json!({ "status": "qr_expired" }))
            .expect_err("qr_expired must fail");
        assert_eq!(err.code, "AUTH_LOGIN_TIMEOUT");

        let search = crate::introspect::search_cli("AUTH_LOGIN_TIMEOUT", 20);
        let paths: Vec<&str> = search.matches.iter().map(|c| c.path.as_str()).collect();
        assert!(
            paths.contains(&"session login"),
            "expected session login in AUTH_LOGIN_TIMEOUT search results, got {paths:?}"
        );

        let uninstall_search = crate::introspect::search_cli("uninstall", 10);
        assert!(
            uninstall_search
                .matches
                .iter()
                .any(|m| m.path == "uninstall"),
            "cli search uninstall must find launcher uninstall command"
        );
        let update_schema = crate::introspect::build_schema(&["update".to_owned()])
            .expect("cli schema update must succeed");
        assert_eq!(update_schema["target_command"], "update");
        let uninstall_schema = crate::introspect::build_schema(&["uninstall".to_owned()])
            .expect("cli schema uninstall must succeed");
        assert_eq!(uninstall_schema["target_command"], "uninstall");
    }

    fn check_cmd(cmd: &serde_json::Value, catalog: &std::collections::HashSet<&str>) {
        if let Some(codes) = cmd
            .get("related_error_codes")
            .and_then(serde_json::Value::as_array)
        {
            for code in codes.iter().filter_map(serde_json::Value::as_str) {
                assert!(
                    catalog.contains(code),
                    "command `{}` references undocumented error code `{code}`",
                    cmd["path"]
                );
            }
        }
        if let Some(subs) = cmd.get("subcommands").and_then(serde_json::Value::as_array) {
            for sub in subs {
                check_cmd(sub, catalog);
            }
        }
    }

    #[tokio::test]
    async fn chat_reply_preview_requires_non_empty_message_and_normalize_cli_args_handles_legacy_version()
     {
        let dir = tempfile::tempdir().expect("tempdir");
        let cli = Cli::try_parse_from([
            "doudou",
            "chat",
            "reply",
            "--profile",
            "work",
            "--recipient",
            "Alpha Team",
            "--text",
            "收到",
        ])
        .expect("parse reply without --message");
        let err = super::dispatch_with_roots(&cli.command, dir.path(), dir.path())
            .await
            .expect_err("reply preview without --message must fail before broker start");
        assert_eq!(err.code, "MISSING_ARGUMENT");

        let normalized = crate::normalize_cli_args(["doudou", "--home", ".", "-version"]);
        let parse_err = Cli::try_parse_from(normalized).expect_err("DisplayVersion");
        assert_eq!(parse_err.kind(), clap::error::ErrorKind::DisplayVersion);

        let reply_schema =
            crate::introspect::build_schema(&["chat".to_owned(), "reply".to_owned()])
                .expect("chat reply schema");
        let errors = reply_schema["command"]["related_error_codes"]
            .as_array()
            .expect("error codes");
        assert!(errors.iter().any(|code| code == "MISSING_ARGUMENT"));
        let top_level_errors = reply_schema["related_error_codes"]
            .as_array()
            .expect("top-level related_error_codes");
        assert!(
            top_level_errors
                .iter()
                .any(|doc| doc["code"] == "MISSING_ARGUMENT"),
            "top-level related_error_codes must document MISSING_ARGUMENT"
        );
        let msg_arg = reply_schema["command"]["args"]
            .as_array()
            .expect("args")
            .iter()
            .find(|arg| arg["long"] == "message")
            .expect("--message arg");
        assert!(
            msg_arg["help"]
                .as_str()
                .unwrap_or("")
                .contains("required when previewing")
        );

        // Every related_error_code referenced by any command schema must exist in error_code_catalog().
        let full_schema = crate::introspect::build_schema(&[]).expect("full schema");
        let catalog_codes: std::collections::HashSet<&str> = full_schema["error_codes"]
            .as_array()
            .expect("error_codes")
            .iter()
            .filter_map(|doc| doc["code"].as_str())
            .collect();
        for cmd in full_schema["commands"].as_array().expect("commands") {
            check_cmd(cmd, &catalog_codes);
        }

        let invalid_req_search = crate::introspect::search_cli("INVALID_REQUEST", 10);
        assert!(
            invalid_req_search.matches.iter().any(|m| m.path == "stdio"),
            "cli search INVALID_REQUEST must find stdio"
        );
        assert!(
            invalid_req_search
                .matched_error_codes
                .iter()
                .any(|e| e.code == "INVALID_REQUEST"),
            "cli search INVALID_REQUEST must return error code doc"
        );
        for (code, expected_cmd) in [
            ("MESSAGE_PAGE_LIMIT", "messages collect"),
            ("VIDEO_PAGE_LIMIT", "videos collect"),
            ("COMMENT_PAGE_LIMIT", "video collect"),
        ] {
            let res = crate::introspect::search_cli(code, 10);
            assert!(
                res.matches.iter().any(|m| m.path == expected_cmd),
                "cli search {code} must find {expected_cmd}"
            );
        }
    }
}
