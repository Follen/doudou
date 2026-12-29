//! Broker integration tests: lifecycle, auth, idle timeout, 16 MiB frame limits,
//! global registry, read verification recovery, and formal at-most-once write safety.

use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

use doudou_cdp::{FakeBrowserSession, FakeCdpPage, SessionMode};
use doudou_core::{DoudouError, profile_paths};
use doudou_runtime::features::chat::{execute_send_with, execute_send_with_readback};
use doudou_runtime::{
    BROKER_REGISTRATION_SCHEMA, BROKER_RESPONSE_LIMIT_BYTES, BrokerClient, BrokerDescriptor,
    BrokerEndpoint, BrokerServer, BrokerServerConfig, CommandSemantics, FnBrokerHandler,
    MAX_FRAME_BYTES, broker_status, command_timeout_seconds, list_brokers, register_broker,
    stop_all_brokers, stop_broker, unregister_broker,
};
use doudou_storage::{
    DEFAULT_PLAN_TTL_SECONDS, PlanStatus, create_plan, create_profile, load_plan,
};
use serde_json::{Value, json};
use tempfile::TempDir;
use tokio::io::{AsyncBufReadExt as _, AsyncWriteExt as _, BufReader};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::Notify;

#[test]
fn long_collection_commands_have_bounded_total_timeouts() {
    assert!((command_timeout_seconds("videos.collect", &json!({})) - 900.0).abs() < f64::EPSILON);
    assert!((command_timeout_seconds("video.collect", &json!({})) - 900.0).abs() < f64::EPSILON);
    assert!((command_timeout_seconds("messages.collect", &json!({})) - 690.0).abs() < f64::EPSILON);
    assert!(
        (command_timeout_seconds("conversations.refresh", &json!({})) - 690.0).abs() < f64::EPSILON
    );
    assert!((command_timeout_seconds("page.doctor", &json!({})) - 780.0).abs() < f64::EPSILON);
}

#[tokio::test]
async fn broker_reuses_session_and_idle_exit_cleans_runtime() {
    let dir = TempDir::new().expect("tempdir");
    let home = dir.path().join("home");
    let root = dir.path().join("project");
    let (_, paths) = create_profile(&home, &root, "work", None).expect("create profile");

    let config = BrokerServerConfig::new(home.clone(), root.clone(), "work")
        .with_fake_browser(true)
        .with_idle_timeout(Duration::from_millis(200));
    let server = BrokerServer::start(config, None)
        .await
        .expect("start broker");

    let client = BrokerClient::new(&home, &root, "work").expect("client");
    let first = client
        .request_async("status", json!({}), CommandSemantics::Read, None, false)
        .await
        .expect("status 1")["result"]
        .clone();
    let second = client
        .request_async("ping", json!({}), CommandSemantics::Read, None, false)
        .await
        .expect("ping")["result"]
        .clone();
    let third = client
        .request_async("status", json!({}), CommandSemantics::Read, None, false)
        .await
        .expect("status 2")["result"]
        .clone();
    let ready = client
        .request_async(
            "session.refresh",
            json!({}),
            CommandSemantics::Control,
            None,
            false,
        )
        .await
        .expect("session.refresh")["result"]
        .clone();
    let reused = client
        .request_async(
            "session.status",
            json!({}),
            CommandSemantics::Read,
            None,
            false,
        )
        .await
        .expect("session.status")["result"]
        .clone();

    assert_eq!(first["pid"], second["pid"]);
    assert_eq!(second["pid"], third["pid"]);
    assert_eq!(
        first["browser"]["started_at"],
        third["browser"]["started_at"]
    );
    assert_eq!(ready["initialization_count"], 1);
    assert_eq!(reused["browser"]["context_generation"], 1);
    assert!(paths.lock.exists());
    assert!(paths.broker_descriptor.exists());
    assert!(paths.broker_token.exists());

    // Wait for automatic idle exit and confirm all runtime files and locks are cleaned up.
    tokio::time::timeout(Duration::from_secs(3), server.wait_stopped())
        .await
        .expect("broker should exit on idle timeout");
    assert!(!paths.broker_descriptor.exists());
    assert!(!paths.broker_token.exists());
    assert!(!paths.lock.exists());
}

#[tokio::test]
async fn invalid_token_and_oversized_request_frame_are_rejected_cleanly() {
    let dir = TempDir::new().expect("tempdir");
    let home = dir.path().join("home");
    let root = dir.path().join("project");
    create_profile(&home, &root, "work", None).expect("create profile");

    let config = BrokerServerConfig::new(home.clone(), root.clone(), "work")
        .with_fake_browser(true)
        .with_idle_timeout(Duration::from_secs(30));
    let server = BrokerServer::start(config, None)
        .await
        .expect("start broker");
    let endpoint = server.endpoint().clone();

    // 1. Invalid auth token returns BROKER_AUTH_FAILED.
    {
        let mut stream = TcpStream::connect((endpoint.host.as_str(), endpoint.port))
            .await
            .expect("connect");
        stream
            .write_all(
                br#"{"token":"wrong","request_id":"bad","command":"ping","semantics":"read"}"#,
            )
            .await
            .expect("write");
        stream.write_all(b"\n").await.expect("newline");
        let mut reader = BufReader::new(stream);
        let mut line = String::new();
        reader.read_line(&mut line).await.expect("read");
        let resp: Value = serde_json::from_str(&line).expect("json");
        assert_eq!(resp["ok"], false);
        assert_eq!(resp["error"]["code"], "BROKER_AUTH_FAILED");
    }

    // 2. Oversized request line (> 16 MiB) returns BROKER_FRAME_TOO_LARGE cleanly.
    {
        let stream = TcpStream::connect((endpoint.host.as_str(), endpoint.port))
            .await
            .expect("connect");
        let (read_half, mut write_half) = stream.into_split();
        let mut reader = BufReader::new(read_half);

        // Read concurrently with writing so Windows TCP does not RST unread response bytes
        // when the server closes the connection immediately after rejecting >16 MiB.
        let writer_task = tokio::spawn(async move {
            let chunk = vec![b'a'; 64 * 1024];
            let chunks_needed = (MAX_FRAME_BYTES / chunk.len()) + 2;
            for _ in 0..chunks_needed {
                if write_half.write_all(&chunk).await.is_err() {
                    break;
                }
            }
            let _ = write_half.write_all(b"\n").await;
            let _ = write_half.flush().await;
        });

        let mut line = String::new();
        reader.read_line(&mut line).await.expect("read error frame");
        let _ = writer_task.await;
        let resp: Value = serde_json::from_str(&line).expect("json error response");
        assert_eq!(resp["ok"], false);
        assert_eq!(resp["error"]["code"], "BROKER_FRAME_TOO_LARGE");
        assert_eq!(resp["error"]["details"]["limit_bytes"], MAX_FRAME_BYTES);
    }

    server.close().await;
}

async fn run_raw_frame_server(
    response: Vec<u8>,
) -> (u16, Arc<Notify>, tokio::task::JoinHandle<()>) {
    let listener = TcpListener::bind(("127.0.0.1", 0))
        .await
        .expect("bind mock tcp");
    let port = listener.local_addr().expect("local addr").port();
    let closed = Arc::new(Notify::new());
    let closed_clone = Arc::clone(&closed);

    let handle = tokio::spawn(async move {
        if let Ok((stream, _)) = listener.accept().await {
            let (read_half, mut write_half) = stream.into_split();
            let mut reader = BufReader::new(read_half);
            let mut req_line = String::new();
            let _ = reader.read_line(&mut req_line).await;
            let _ = write_half.write_all(&response).await;
            let _ = write_half.flush().await;
            let mut drain = String::new();
            let _ = reader.read_line(&mut drain).await;
            let _ = write_half.shutdown().await;
        }
        closed_clone.notify_waiters();
    });
    (port, closed, handle)
}

#[tokio::test]
async fn client_frame_limits_accept_128kib_and_reject_oversized_read_and_write() {
    // 1. Accepts response larger than 128 KiB.
    let blob = "x".repeat(128 * 1024);
    let mut large_ok =
        serde_json::to_vec(&json!({ "ok": true, "result": { "blob": blob } })).expect("serialize");
    large_ok.push(b'\n');
    let (port, closed, handle) = run_raw_frame_server(large_ok).await;
    let res = BrokerClient::send_to_endpoint(
        "127.0.0.1",
        port,
        "test-token",
        "large.read",
        json!({}),
        CommandSemantics::Read,
        None,
    )
    .await
    .expect("128 KiB response must succeed");
    assert_eq!(
        res["result"]["blob"].as_str().map(str::len),
        Some(128 * 1024)
    );
    tokio::time::timeout(Duration::from_secs(2), closed.notified())
        .await
        .expect("connection closed");
    handle.abort();

    // 2. Read response over 16 MiB returns BROKER_RESPONSE_TOO_LARGE.
    let mut oversized = vec![b'x'; BROKER_RESPONSE_LIMIT_BYTES + 1];
    oversized.push(b'\n');
    let (port2, closed2, handle2) = run_raw_frame_server(oversized.clone()).await;
    let read_err = BrokerClient::send_to_endpoint(
        "127.0.0.1",
        port2,
        "test-token",
        "oversized.read",
        json!({}),
        CommandSemantics::Read,
        None,
    )
    .await
    .expect_err("oversized read must fail");
    assert_eq!(read_err.code, "BROKER_RESPONSE_TOO_LARGE");
    assert_eq!(
        read_err.details.expect("details")["response_limit_bytes"],
        BROKER_RESPONSE_LIMIT_BYTES
    );
    tokio::time::timeout(Duration::from_secs(2), closed2.notified())
        .await
        .expect("connection closed");
    handle2.abort();

    // 3. Write response over 16 MiB returns WRITE_RESULT_UNKNOWN with write_started=true.
    let (port3, closed3, handle3) = run_raw_frame_server(oversized).await;
    let write_err = BrokerClient::send_to_endpoint(
        "127.0.0.1",
        port3,
        "test-token",
        "oversized.write",
        json!({}),
        CommandSemantics::Write,
        Some("write-large-frame"),
    )
    .await
    .expect_err("oversized write must fail");
    assert_eq!(write_err.code, "WRITE_RESULT_UNKNOWN");
    let details = write_err.details.expect("details");
    assert_eq!(details["request_id"], "write-large-frame");
    assert_eq!(details["write_started"], true);
    tokio::time::timeout(Duration::from_secs(2), closed3.notified())
        .await
        .expect("connection closed");
    handle3.abort();
}

#[tokio::test]
async fn broker_registration_lists_queries_and_stops_brokers() {
    let dir = TempDir::new().expect("tempdir");
    let home = dir.path().join("home");
    let root = dir.path().join("project");
    let (_, paths) = create_profile(&home, &root, "work", None).expect("profile");

    // Manual registration round-trip.
    let desc = BrokerDescriptor {
        schema: doudou_runtime::BROKER_DESCRIPTOR_SCHEMA.to_owned(),
        pid: std::process::id(),
        process_start: doudou_runtime::current_process_identity().start,
        data_root: root.display().to_string(),
        profile_id: paths.profile_id.clone(),
        endpoint: BrokerEndpoint {
            transport: "tcp".to_owned(),
            host: "127.0.0.1".to_owned(),
            port: 12345,
        },
        token_file: "broker.token".to_owned(),
        mode: "fake".to_owned(),
        browser_version: None,
        created_at: doudou_core::utc_now(),
        last_activity_at: doudou_core::utc_now(),
        takeover: None,
    };
    let reg_file = register_broker(&paths, &desc).expect("register");
    let reg_json: Value =
        serde_json::from_str(&std::fs::read_to_string(&reg_file).expect("read reg"))
            .expect("parse reg");
    assert_eq!(reg_json["schema"], BROKER_REGISTRATION_SCHEMA);
    assert_eq!(list_brokers(&home).expect("list").len(), 1);
    unregister_broker(Some(&reg_file));
    assert!(!reg_file.exists());

    // Live broker status + stop_broker + stop_all_brokers.
    let config = BrokerServerConfig::new(home.clone(), root.clone(), "work")
        .with_fake_browser(true)
        .with_idle_timeout(Duration::from_secs(60));
    let server = BrokerServer::start(config, None).await.expect("start");

    let live_list = list_brokers(&home).expect("list live");
    assert_eq!(live_list.len(), 1);
    assert_eq!(live_list[0]["profile_id"], "work");

    let st = broker_status(&home, &root, "work").await.expect("status");
    assert_eq!(st["running"], true);

    let stopped = stop_broker(&home, &root, "work").await.expect("stop");
    assert_eq!(stopped["stopped"], true);
    assert_eq!(stopped["was_running"], true);
    server.wait_stopped().await;

    assert_eq!(list_brokers(&home).expect("empty after stop").len(), 0);

    // Start again and verify stop_all_brokers stops it cleanly.
    let config2 = BrokerServerConfig::new(home.clone(), root.clone(), "work")
        .with_fake_browser(true)
        .with_idle_timeout(Duration::from_secs(60));
    let server2 = BrokerServer::start(config2, None).await.expect("start 2");
    let all_stopped = stop_all_brokers(&home).await.expect("stop all");
    assert_eq!(all_stopped["stopped_count"], 1);
    server2.wait_stopped().await;
}

#[tokio::test]
async fn deterministic_write_errors_and_timeouts_are_stable_and_release_lock() {
    let dir = TempDir::new().expect("tempdir");
    let home = dir.path().join("home");
    let root = dir.path().join("project");
    create_profile(&home, &root, "work", None).expect("profile");

    let handler = Arc::new(FnBrokerHandler::new(
        |command, _params, _session, _home, _root, _profile| async move {
            match command.as_str() {
                "drift.write" => Err(DoudouError::new("PAGE_ADAPTER_DRIFTED", "adapter drifted")
                    .with_details(json!({ "adapter_version": "v1" }))),
                "preclick.write" => Err(DoudouError::new(
                    "COMMENT_COMPOSER_EMPTY",
                    "empty before click",
                )),
                "slow.write" => {
                    tokio::time::sleep(Duration::from_secs(10)).await;
                    Ok(Some(json!({ "status": "ok" })))
                }
                _ => Ok(None),
            }
        },
    ));

    let config = BrokerServerConfig::new(home.clone(), root.clone(), "work")
        .with_fake_browser(true)
        .with_idle_timeout(Duration::from_secs(60));
    let server = BrokerServer::start(config, Some(handler))
        .await
        .expect("start");

    // PAGE_ADAPTER_DRIFTED is not hidden as WRITE_RESULT_UNKNOWN.
    let drift = server
        .execute(&json!({
            "request_id": "drift-1",
            "command": "drift.write",
            "semantics": "write",
            "params": {},
        }))
        .await;
    assert_eq!(drift["ok"], false);
    assert_eq!(drift["error"]["code"], "PAGE_ADAPTER_DRIFTED");

    // Pre-click write error without write_started is preserved verbatim.
    let pre = server
        .execute(&json!({
            "request_id": "pre-1",
            "command": "preclick.write",
            "semantics": "write",
            "params": {},
        }))
        .await;
    assert_eq!(pre["ok"], false);
    assert_eq!(pre["error"]["code"], "COMMENT_COMPOSER_EMPTY");

    // Timed-out write returns WRITE_RESULT_UNKNOWN, releases command lock, and is cached idempotently.
    let timeout_req = json!({
        "request_id": "timed-out-write",
        "command": "slow.write",
        "semantics": "write",
        "command_timeout_seconds": 0.05,
        "params": {},
    });
    let first = server.execute(&timeout_req).await;
    let second = server.execute(&timeout_req).await;
    assert_eq!(first, second);
    assert_eq!(first["ok"], false);
    assert_eq!(first["error"]["code"], "WRITE_RESULT_UNKNOWN");
    assert!(!server.is_command_locked());

    server.close().await;
}

#[tokio::test]
async fn kick_without_visible_challenge_does_not_enter_takeover() {
    let dir = TempDir::new().expect("tempdir");
    let home = dir.path().join("home");
    let root = dir.path().join("project");
    create_profile(&home, &root, "work", None).expect("profile");

    let calls = Arc::new(AtomicUsize::new(0));
    let calls_ref = Arc::clone(&calls);
    let handler = Arc::new(FnBrokerHandler::new(
        move |_command, _params, _session, _home, _root, _profile| {
            let calls_ref = Arc::clone(&calls_ref);
            async move {
                calls_ref.fetch_add(1, Ordering::SeqCst);
                Err(
                    DoudouError::new("VERIFICATION_REQUIRED", "verification gateway")
                        .with_details(json!({ "gateway_decision": "KICK" })),
                )
            }
        },
    ));

    let config = BrokerServerConfig::new(home.clone(), root.clone(), "work")
        .with_fake_browser(true)
        .with_idle_timeout(Duration::from_secs(60));
    let server = BrokerServer::start(config, Some(handler))
        .await
        .expect("start");

    let resp = server
        .execute(&json!({
            "request_id": "kick-1",
            "command": "comments.collect",
            "semantics": "read",
            "params": {},
        }))
        .await;
    assert_eq!(resp["ok"], false);
    assert_eq!(resp["error"]["code"], "VERIFICATION_REQUIRED");
    assert_eq!(resp["error"]["details"]["gateway_decision"], "KICK");
    assert_eq!(resp["error"]["details"]["takeover"]["active"], false);
    assert_eq!(calls.load(Ordering::SeqCst), 1);

    server.close().await;
}

#[tokio::test]
async fn post_send_write_verification_required_returns_write_result_unknown_with_takeover() {
    let dir = TempDir::new().expect("tempdir");
    let home = dir.path().join("home");
    let root = dir.path().join("project");
    create_profile(&home, &root, "work", None).expect("profile");

    let handler = Arc::new(FnBrokerHandler::new(
        move |_command, _params, _session, _home, _root, _profile| async move {
            Err(DoudouError::new(
                "WRITE_VERIFICATION_REQUIRED",
                "gateway verification interrupted write confirmation",
            )
            .with_details(json!({ "gateway_decision": "KICK" }))
            .mark_write_started())
        },
    ));

    let config = BrokerServerConfig::new(home.clone(), root.clone(), "work")
        .with_fake_browser(true)
        .with_idle_timeout(Duration::from_secs(60));
    let server = BrokerServer::start(config, Some(handler))
        .await
        .expect("start");

    let resp = server
        .execute(&json!({
            "request_id": "write-kick-1",
            "command": "chat.send",
            "semantics": "write",
            "params": {},
        }))
        .await;
    assert_eq!(resp["ok"], false);
    assert_eq!(resp["error"]["code"], "WRITE_RESULT_UNKNOWN");
    assert_eq!(resp["error"]["details"]["write_started"], true);
    assert_eq!(
        resp["error"]["details"]["cause_code"],
        "WRITE_VERIFICATION_REQUIRED"
    );
    assert_eq!(
        resp["error"]["details"]["takeover"]["reason"],
        "WRITE_VERIFICATION_REQUIRED"
    );

    server.close().await;
}

#[tokio::test]
async fn read_login_recovery_switches_takeover_and_retries_command_once() {
    let dir = TempDir::new().expect("tempdir");
    let home = dir.path().join("home");
    let root = dir.path().join("project");
    create_profile(&home, &root, "work", None).expect("profile");
    let paths = profile_paths(&home, &root, "work").expect("paths");

    let page = Arc::new(FakeCdpPage::new());
    page.set_url("https://www.douyin.com/chat");
    // Verification clears on takeover poll and chat loads.
    page.push_eval_result("second-verify-mask", json!("sms_code"));
    page.push_eval_result("second-verify-mask", json!("sms_code"));
    page.push_eval_result("second-verify-mask", Value::Null);
    page.push_eval_result("conversation-item", json!(false));
    page.push_eval_result("conversation-item", json!(true));
    let session = FakeBrowserSession::from_page(paths, page).into_chrome_session();
    assert_eq!(session.mode(), SessionMode::Fake);

    let calls = Arc::new(AtomicUsize::new(0));
    let calls_ref = Arc::clone(&calls);
    let handler = Arc::new(FnBrokerHandler::new(
        move |_command, _params, _session, _home, _root, _profile| {
            let calls_ref = Arc::clone(&calls_ref);
            async move {
                let n = calls_ref.fetch_add(1, Ordering::SeqCst) + 1;
                if n == 1 {
                    return Err(DoudouError::new("LOGIN_REQUIRED", "login needed"));
                }
                Ok(Some(json!({ "status": "resumed" })))
            }
        },
    ));

    let config = BrokerServerConfig::new(home.clone(), root.clone(), "work")
        .with_fake_browser(true)
        .with_auto_takeover_on_read(true)
        .with_takeover_timeout(Duration::from_secs(3))
        .with_idle_timeout(Duration::from_secs(60));
    let server = BrokerServer::start_with_session(config, session, Some(handler))
        .await
        .expect("start");

    let resp = server
        .execute(&json!({
            "request_id": "recover-1",
            "command": "messages.collect",
            "semantics": "read",
            "params": {},
        }))
        .await;
    assert_eq!(resp["ok"], true, "response: {resp}");
    assert_eq!(resp["result"]["status"], "resumed");
    assert_eq!(calls.load(Ordering::SeqCst), 2);

    server.close().await;
}

#[tokio::test]
async fn default_broker_does_not_auto_pop_takeover_on_read_login_required() {
    let dir = TempDir::new().expect("tempdir");
    let home = dir.path().join("home");
    let root = dir.path().join("project");
    create_profile(&home, &root, "work", None).expect("profile");
    let paths = profile_paths(&home, &root, "work").expect("paths");

    let page = Arc::new(FakeCdpPage::new());
    page.set_url("https://www.douyin.com/chat");
    page.push_eval_result("second-verify-mask", json!("qr_login"));
    let session = FakeBrowserSession::from_page(paths, page).into_chrome_session();

    let calls = Arc::new(AtomicUsize::new(0));
    let calls_ref = Arc::clone(&calls);
    let handler = Arc::new(FnBrokerHandler::new(
        move |_command, _params, _session, _home, _root, _profile| {
            let calls_ref = Arc::clone(&calls_ref);
            async move {
                calls_ref.fetch_add(1, Ordering::SeqCst);
                Err(DoudouError::new("LOGIN_REQUIRED", "login needed"))
            }
        },
    ));

    let config = BrokerServerConfig::new(home.clone(), root.clone(), "work")
        .with_fake_browser(true)
        .with_idle_timeout(Duration::from_secs(60));
    let server = BrokerServer::start_with_session(config, session, Some(handler))
        .await
        .expect("start");

    let resp = server
        .execute(&json!({
            "request_id": "no-popup-1",
            "command": "messages.collect",
            "semantics": "read",
            "params": {},
        }))
        .await;
    assert_eq!(resp["ok"], false, "response: {resp}");
    assert_eq!(resp["error"]["code"], "LOGIN_REQUIRED");
    assert_eq!(calls.load(Ordering::SeqCst), 1);
    assert_eq!(server.session().lock().await.mode(), SessionMode::Fake);

    server.close().await;
}

/// Formal verification invariant test (`NoConcurrentWrites` + `AtMostOnceSend`):
/// 1. Two concurrent `execute_send` calls with the SAME `plan_id` (different `request_id`s)
///    are serialized by the broker's single-flight mutex and only execute ONCE; the second fails
///    deterministically with `PLAN_ALREADY_USED`.
/// 2. If execution aborts/cancels mid-flight before `complete_plan`, retrying the same `plan_id`
///    is rejected with `PLAN_ALREADY_USED`, proving `AtMostOnceSend`.
#[tokio::test]
async fn broker_enforces_at_most_once_send_under_concurrency_and_midflight_cancellation() {
    let dir = TempDir::new().expect("tempdir");
    let home = dir.path().join("home");
    let root = dir.path().join("project");
    create_profile(&home, &root, "work", None).expect("profile");

    // --- Part 1: Two concurrent execute_send requests for the same plan_id ---
    let plan = create_plan(
        &home,
        &root,
        "work",
        "chat.send",
        json!({
            "conversation": { "conversation_id": "c1", "display_name": "Alpha" },
            "mode": "text",
            "text": "hello once",
        }),
        DEFAULT_PLAN_TTL_SECONDS,
    )
    .expect("create plan");

    let external_send_count = Arc::new(AtomicUsize::new(0));
    let send_counter = Arc::clone(&external_send_count);
    let handler = Arc::new(FnBrokerHandler::new(
        move |command, params, _session, home, root, profile| {
            let send_counter = Arc::clone(&send_counter);
            async move {
                if command != "chat.send.execute" {
                    return Ok(None);
                }
                let plan_id = params["plan_id"].as_str().expect("plan_id");
                let res = execute_send_with(&home, &root, &profile, plan_id, move |_p| {
                    let send_counter = Arc::clone(&send_counter);
                    async move {
                        // Hold briefly to ensure the second concurrent caller queues behind the lock.
                        tokio::time::sleep(Duration::from_millis(80)).await;
                        send_counter.fetch_add(1, Ordering::SeqCst);
                        Ok(json!({
                            "status": "sent",
                            "verification": { "passed": true, "server_message_id": "srv-1" }
                        }))
                    }
                })
                .await?;
                Ok(Some(res))
            }
        },
    ));

    let config = BrokerServerConfig::new(home.clone(), root.clone(), "work")
        .with_fake_browser(true)
        .with_idle_timeout(Duration::from_secs(60));
    let server = Arc::new(
        BrokerServer::start(config, Some(handler))
            .await
            .expect("start broker"),
    );

    let req1 = json!({
        "request_id": "concurrent-req-1",
        "command": "chat.send.execute",
        "semantics": "write",
        "params": { "plan_id": plan.plan_id },
    });
    let req2 = json!({
        "request_id": "concurrent-req-2",
        "command": "chat.send.execute",
        "semantics": "write",
        "params": { "plan_id": plan.plan_id },
    });

    let (r1, r2) = tokio::join!(server.execute(&req1), server.execute(&req2));
    assert_eq!(
        external_send_count.load(Ordering::SeqCst),
        1,
        "external send must execute strictly once"
    );

    let ok_count = usize::from(r1["ok"] == true) + usize::from(r2["ok"] == true);
    assert_eq!(ok_count, 1, "exactly one caller succeeds: r1={r1}, r2={r2}");
    let failed_resp = if r1["ok"] == true { &r2 } else { &r1 };
    assert_eq!(failed_resp["error"]["code"], "PLAN_ALREADY_USED");

    server.close().await;

    // --- Part 2: Mid-flight cancellation / abort before complete_plan ---
    let plan2 = create_plan(
        &home,
        &root,
        "work",
        "chat.send",
        json!({
            "conversation": { "conversation_id": "c1", "display_name": "Alpha" },
            "mode": "text",
            "text": "cancel midflight",
        }),
        DEFAULT_PLAN_TTL_SECONDS,
    )
    .expect("create plan2");

    let started = Arc::new(Notify::new());
    let started_ref = Arc::clone(&started);
    let midflight_sends = Arc::new(AtomicUsize::new(0));
    let midflight_ref = Arc::clone(&midflight_sends);

    let home2 = home.clone();
    let root2 = root.clone();
    let pid2 = plan2.plan_id.clone();
    let handle = tokio::spawn(async move {
        execute_send_with(&home2, &root2, "work", &pid2, move |_p| {
            let started_ref = Arc::clone(&started_ref);
            let midflight_ref = Arc::clone(&midflight_ref);
            async move {
                midflight_ref.fetch_add(1, Ordering::SeqCst);
                started_ref.notify_one();
                // Hang forever simulating a crash/cancellation right after external send starts.
                std::future::pending::<doudou_core::Result<Value>>().await
            }
        })
        .await
    });

    started.notified().await;
    // Abort task mid-flight before complete_plan runs!
    handle.abort();
    let _ = handle.await;

    // Plan must be in Unknown (via Drop guard) or Executing — never ConfirmationRequired.
    let after_abort = load_plan(&home, &root, "work", &plan2.plan_id, Some("chat.send"))
        .expect("load aborted plan");
    assert!(
        matches!(
            after_abort.status,
            PlanStatus::Unknown | PlanStatus::Executing
        ),
        "aborted plan status was {:?}",
        after_abort.status
    );

    // Retrying the same plan_id MUST be rejected with PLAN_ALREADY_USED and never invoke runner.
    let retry_counter = Arc::clone(&midflight_sends);
    let retry_err = execute_send_with(&home, &root, "work", &plan2.plan_id, move |_p| {
        let midflight_ref = Arc::clone(&retry_counter);
        async move {
            midflight_ref.fetch_add(1, Ordering::SeqCst);
            Ok(json!({ "status": "sent" }))
        }
    })
    .await
    .expect_err("retrying aborted plan must fail");
    assert_eq!(retry_err.code, "PLAN_ALREADY_USED");
    assert_eq!(midflight_sends.load(Ordering::SeqCst), 1);
}

/// Regression test for Finding 1: post-send protocol read-back failure in `execute_send`
/// carries `write_started: true`, finalizes the plan as `PlanStatus::Unknown` (never `Failed`),
/// and causes the broker to return `WRITE_RESULT_UNKNOWN`.
#[tokio::test]
async fn post_send_readback_failure_marks_plan_unknown_and_broker_returns_write_result_unknown() {
    let dir = TempDir::new().expect("tempdir");
    let home = dir.path().join("home");
    let root = dir.path().join("project");
    create_profile(&home, &root, "work", None).expect("profile");

    let plan = create_plan(
        &home,
        &root,
        "work",
        "chat.send",
        json!({
            "conversation": { "conversation_id": "c1", "display_name": "Alpha" },
            "mode": "text",
            "text": "hello readback failure",
        }),
        DEFAULT_PLAN_TTL_SECONDS,
    )
    .expect("create plan");

    let handler = Arc::new(FnBrokerHandler::new(
        |command, params, _session, home, root, profile| async move {
            if command != "chat.send.execute" {
                return Ok(None);
            }
            let plan_id = params["plan_id"].as_str().expect("plan_id");
            let res = execute_send_with_readback(
                &home,
                &root,
                &profile,
                plan_id,
                |_p| async {
                    Ok(json!({
                        "status": "sent",
                        "verification": { "passed": true, "server_message_id": "srv-99" },
                    }))
                },
                |_p| async {
                    Err(DoudouError::new(
                        "CDP_ERROR",
                        "readback transport disconnected",
                    ))
                },
            )
            .await?;
            Ok(Some(res))
        },
    ));

    let config = BrokerServerConfig::new(home.clone(), root.clone(), "work")
        .with_fake_browser(true)
        .with_idle_timeout(Duration::from_secs(60));
    let server = BrokerServer::start(config, Some(handler))
        .await
        .expect("start broker");

    let resp = server
        .execute(&json!({
            "request_id": "send-readback-fail-1",
            "command": "chat.send.execute",
            "semantics": "write",
            "params": { "plan_id": plan.plan_id },
        }))
        .await;

    assert_eq!(resp["ok"], false, "response: {resp}");
    assert_eq!(resp["error"]["code"], "WRITE_RESULT_UNKNOWN");
    assert_eq!(resp["error"]["details"]["write_started"], true);
    assert_eq!(resp["error"]["details"]["cause_code"], "CDP_ERROR");

    let persisted =
        load_plan(&home, &root, "work", &plan.plan_id, Some("chat.send")).expect("load plan");
    assert_eq!(persisted.status, PlanStatus::Unknown);

    server.close().await;
}

/// Regression test for Finding 5: `ActiveRequestGuard` clears `active_request` on `Drop`
/// even if the executing task is abruptly aborted mid-flight.
#[tokio::test]
async fn active_request_guard_clears_active_request_on_abrupt_task_cancellation() {
    let dir = TempDir::new().expect("tempdir");
    let home = dir.path().join("home");
    let root = dir.path().join("project");
    create_profile(&home, &root, "work", None).expect("profile");

    let started = Arc::new(Notify::new());
    let started_ref = Arc::clone(&started);
    let handler = Arc::new(FnBrokerHandler::new(
        move |command, _params, _session, _home, _root, _profile| {
            let started_ref = Arc::clone(&started_ref);
            async move {
                if command == "hang.forever" {
                    started_ref.notify_one();
                    std::future::pending::<doudou_core::Result<Option<Value>>>().await
                } else {
                    Ok(None)
                }
            }
        },
    ));

    let config = BrokerServerConfig::new(home.clone(), root.clone(), "work")
        .with_fake_browser(true)
        .with_idle_timeout(Duration::from_secs(60));
    let server = Arc::new(
        BrokerServer::start(config, Some(handler))
            .await
            .expect("start broker"),
    );

    let srv = Arc::clone(&server);
    let handle = tokio::spawn(async move {
        srv.execute(&json!({
            "request_id": "aborted-req-1",
            "command": "hang.forever",
            "semantics": "read",
            "params": {},
        }))
        .await
    });

    started.notified().await;
    assert_eq!(server.active_request().as_deref(), Some("aborted-req-1"));
    assert!(server.is_command_locked());

    handle.abort();
    let _ = handle.await;

    assert_eq!(
        server.active_request(),
        None,
        "ActiveRequestGuard must clear active_request on task drop"
    );
    assert!(!server.is_command_locked());

    server.close().await;
}

#[tokio::test]
async fn broker_canonicalizes_encoded_profile_id_to_avoid_double_encoding_message_dir() {
    let dir = TempDir::new().expect("tempdir");
    let home = dir.path().join("home");
    let root = dir.path().join("project");
    let (_meta, paths) = create_profile(&home, &root, "工作 A", None).expect("create profile");
    assert_eq!(paths.profile_id, "工作~0020A");

    let client = BrokerClient::new(&home, &root, &paths.profile_id).expect("client by profile_id");
    assert_eq!(client.profile_name(), "工作 A");

    let observed_profile = Arc::new(std::sync::Mutex::new(String::new()));
    let observed_clone = Arc::clone(&observed_profile);
    let handler = Arc::new(FnBrokerHandler::new(
        move |_command, _params, _session, home_p, root_p, profile_name| {
            let observed_clone = Arc::clone(&observed_clone);
            async move {
                *observed_clone.lock().expect("lock") = profile_name.clone();
                let resolved = doudou_core::profile_paths(&home_p, &root_p, &profile_name)?;
                Ok(Some(json!({
                    "profile_name": profile_name,
                    "profile_id": resolved.profile_id,
                })))
            }
        },
    ));

    let config = BrokerServerConfig::new(home.clone(), root.clone(), &paths.profile_id)
        .with_fake_browser(true)
        .with_idle_timeout(Duration::from_secs(60));
    let server = BrokerServer::start(config, Some(handler))
        .await
        .expect("start broker by profile_id");

    let resp = client
        .request_async(
            "echo.profile",
            json!({}),
            CommandSemantics::Read,
            None,
            false,
        )
        .await
        .expect("rpc succeeds");
    assert_eq!(resp["result"]["profile_name"], "工作 A");
    assert_eq!(resp["result"]["profile_id"], "工作~0020A");
    assert_eq!(observed_profile.lock().expect("lock").as_str(), "工作 A");

    server.close().await;
}

/// Verify that `chat.watch`:
/// 1. Runs concurrently without blocking `command_lock` (other broker commands finish immediately).
/// 2. Navigates from non-chat pages (`/video/...`) to `/chat` so Frontier WS is active.
/// 3. Filters out non-Frontier WebSocket URLs and supports `since_cursor` & `event_types`.
#[tokio::test]
async fn chat_watch_runs_concurrently_without_blocking_broker_and_supports_cursor_resumption() {
    use doudou_cdp::{CapturedWebSocketFrame, CdpPageOps as _};
    use doudou_protocol::{
        NEW_MSG_NOTIFY_CMD, bytes_field, encode_fields, string_field, varint_field,
    };
    use doudou_runtime::DefaultBrokerHandler;

    let dir = TempDir::new().expect("tempdir");
    let home = dir.path().join("home");
    let root = dir.path().join("project");
    create_profile(&home, &root, "work", None).expect("profile");
    let paths = profile_paths(&home, &root, "work").expect("paths");

    let fake = FakeBrowserSession::authenticated(paths);
    let page = Arc::clone(fake.fake_page());
    // Start on a /video page so chat.watch MUST navigate to /chat!
    page.set_url("https://www.douyin.com/video/123456");
    let capture = page.capture_buffer();
    capture.record_ws_created("ws-1", "wss://frontier-im.douyin.com/ws/v2");

    let build_frame = |mid: u64, text: &str| {
        let msg_body = encode_fields(&[
            string_field(1, "group-1"),
            varint_field(3, mid),
            varint_field(6, 7),
            string_field(8, &json!({ "text": text }).to_string()),
            varint_field(10, 1_700_000_000_000 + mid),
        ]);
        let notify = encode_fields(&[
            string_field(2, "group-1"),
            varint_field(3, 2),
            bytes_field(5, msg_body),
        ]);
        let im_resp = encode_fields(&[
            varint_field(1, u64::from(NEW_MSG_NOTIFY_CMD)),
            varint_field(3, 0),
            bytes_field(6, encode_fields(&[bytes_field(NEW_MSG_NOTIFY_CMD, notify)])),
        ]);
        encode_fields(&[
            varint_field(1, mid),
            varint_field(3, 5),
            varint_field(4, 1),
            bytes_field(8, im_resp),
        ])
    };

    let config = BrokerServerConfig::new(home.clone(), root.clone(), "work")
        .with_fake_browser(true)
        .with_idle_timeout(Duration::from_secs(60));
    let server = Arc::new(
        BrokerServer::start_with_session(
            config,
            fake.into_chrome_session(),
            Some(Arc::new(DefaultBrokerHandler)),
        )
        .await
        .expect("start broker"),
    );

    // Launch a long-waiting chat.watch in the background.
    let server_watch = Arc::clone(&server);
    let watch_task = tokio::spawn(async move {
        server_watch
            .execute(&json!({
                "request_id": "watch-1",
                "command": "chat.watch",
                "semantics": "read",
                "params": {
                    "timeout_seconds": 5.0,
                    "limit": 1,
                },
            }))
            .await
    });

    // Give watch_task a moment to enter its wait loop, then issue a concurrent `ping`!
    tokio::time::sleep(Duration::from_millis(80)).await;
    let ping_start = std::time::Instant::now();
    let ping_resp = server
        .execute(&json!({
            "request_id": "ping-while-watching",
            "command": "ping",
            "semantics": "read",
            "params": {},
        }))
        .await;
    assert_eq!(ping_resp["ok"], true);
    assert!(
        ping_start.elapsed() < Duration::from_secs(1),
        "ping must NOT be blocked behind concurrent chat.watch"
    );

    // Push a non-Frontier frame (must be skipped) followed by a real Frontier frame.
    capture.push_ws_frame(CapturedWebSocketFrame {
        request_id: "ws-other".into(),
        url: "wss://other.example.invalid/ws".into(),
        opcode: 2,
        payload: build_frame(1, "ignored"),
        timestamp: "2026-01-01T00:00:00Z".into(),
    });
    capture.push_ws_frame(CapturedWebSocketFrame {
        request_id: "ws-1".into(),
        url: "wss://frontier-im.douyin.com/ws/v2".into(),
        opcode: 2,
        payload: build_frame(2, "live hello"),
        timestamp: "2026-01-01T00:00:01Z".into(),
    });

    let watch_resp = watch_task.await.expect("join watch");
    assert_eq!(watch_resp["ok"], true, "watch_resp={watch_resp}");
    let res = &watch_resp["result"];
    assert_eq!(res["event_count"], 1);
    assert_eq!(res["frontier_connected"], true);
    assert_eq!(res["events"][0]["message"]["text"], "live hello");
    assert!(
        page.navigations()
            .iter()
            .any(|u| u.starts_with("https://www.douyin.com/chat")),
        "chat.watch must navigate to /chat from /video"
    );
    let next_cursor = res["next_cursor"].as_u64().expect("next_cursor");

    // Push one more frame and resume from next_cursor — must see ONLY the new frame!
    capture.push_ws_frame(CapturedWebSocketFrame {
        request_id: "ws-1".into(),
        url: "wss://frontier-im.douyin.com/ws/v2".into(),
        opcode: 2,
        payload: build_frame(3, "second message"),
        timestamp: "2026-01-01T00:00:02Z".into(),
    });
    let watch_resp2 = server
        .execute(&json!({
            "request_id": "watch-2",
            "command": "chat.watch",
            "semantics": "read",
            "params": {
                "timeout_seconds": 1.0,
                "limit": 5,
                "since_cursor": next_cursor,
            },
        }))
        .await;
    assert_eq!(watch_resp2["ok"], true);
    assert_eq!(watch_resp2["result"]["event_count"], 1);
    assert_eq!(
        watch_resp2["result"]["events"][0]["message"]["text"],
        "second message"
    );

    server.close().await;
}

/// Verify that an active `chat.watch` prevents broker idle timeout shutdown until watching ends.
#[tokio::test]
async fn active_chat_watch_prevents_broker_idle_timeout_shutdown() {
    use doudou_runtime::DefaultBrokerHandler;

    let dir = TempDir::new().expect("tempdir");
    let home = dir.path().join("home");
    let root = dir.path().join("project");
    create_profile(&home, &root, "work", None).expect("profile");
    let paths = profile_paths(&home, &root, "work").expect("paths");

    let fake = FakeBrowserSession::authenticated(paths);
    fake.fake_page().set_url("https://www.douyin.com/chat");

    let config = BrokerServerConfig::new(home.clone(), root.clone(), "work")
        .with_fake_browser(true)
        .with_idle_timeout(Duration::from_millis(120));
    let server = Arc::new(
        BrokerServer::start_with_session(
            config,
            fake.into_chrome_session(),
            Some(Arc::new(DefaultBrokerHandler)),
        )
        .await
        .expect("start broker"),
    );

    // Watch for 350ms (> 120ms idle timeout): broker must stay alive throughout!
    let resp = server
        .execute(&json!({
            "request_id": "watch-keepalive",
            "command": "chat.watch",
            "semantics": "read",
            "params": {
                "timeout_seconds": 0.35,
                "limit": 1,
            },
        }))
        .await;
    assert_eq!(
        resp["ok"], true,
        "watch must not be killed by idle timeout: {resp}"
    );
    assert!(
        !server.is_stopped(),
        "broker should still be alive right after watch completes"
    );

    // Once watcher finishes, idle timeout kicks in and cleans up automatically.
    tokio::time::timeout(Duration::from_secs(3), server.wait_stopped())
        .await
        .expect("broker should exit after idle timeout once watcher finishes");
}

#[tokio::test]
async fn multi_tab_broker_isolates_chat_creator_web_flushes_watch_eagerly_and_recovers_dead_tabs() {
    use std::collections::BTreeMap;

    use doudou_cdp::{
        CapturedWebSocketFrame, CdpPageOps as _, FetchResponse, MultiTabFakeSession, TabDomain,
    };
    use doudou_protocol::{
        NEW_MSG_NOTIFY_CMD, bytes_field, encode_fields, string_field, varint_field,
    };
    use doudou_runtime::DefaultBrokerHandler;

    let dir = TempDir::new().expect("tempdir");
    let home = dir.path().join("home");
    let root = dir.path().join("project");
    create_profile(&home, &root, "work", None).expect("profile");
    let paths = profile_paths(&home, &root, "work").expect("paths");

    let multi = MultiTabFakeSession::authenticated(paths);
    let chat_page = multi.chat_page();
    let creator_page = multi.creator_page();
    let web_page = multi.web_page();

    let chat_capture = chat_page.capture_buffer();
    chat_capture.record_ws_created("ws-frontier", "wss://frontier-im.douyin.com/ws/v2");

    creator_page.push_fetch_result(
        "/janus/douyin/creator/pc/work_list",
        Ok(FetchResponse {
            status: 200,
            ok: true,
            headers: BTreeMap::new(),
            body_text: Some(
                json!({
                    "status_code": 0,
                    "has_more": false,
                    "max_cursor": 0,
                    "aweme_list": [{
                        "aweme_id": "7700000000000000001",
                        "desc": "Creator work 1",
                        "create_time": 1_700_000_000,
                        "statistics": { "comment_count": 3 }
                    }]
                })
                .to_string(),
            ),
            body_base64: None,
        }),
    );

    let config = BrokerServerConfig::new(home.clone(), root.clone(), "work")
        .with_fake_browser(true)
        .with_idle_timeout(Duration::from_secs(60));
    let server = Arc::new(
        BrokerServer::start_with_session(
            config,
            multi.session().for_domain(TabDomain::Chat),
            Some(Arc::new(DefaultBrokerHandler)),
        )
        .await
        .expect("start multi-tab broker"),
    );

    // Watch with limit=20 and timeout_seconds=30.0 (simulating `chat watch --follow` defaults):
    // when 1 event arrives after 35ms, eager micro-batch flush MUST return in < 600ms (never 30s!).
    let watch_started = std::time::Instant::now();
    let srv_watch = Arc::clone(&server);
    let watch_handle = tokio::spawn(async move {
        srv_watch
            .execute(&json!({
                "request_id": "eager-watch-1",
                "command": "chat.watch",
                "semantics": "read",
                "params": {
                    "timeout_seconds": 30.0,
                    "limit": 20,
                    "eager": true,
                    "coalesce_ms": 25,
                },
            }))
            .await
    });

    // Concurrently execute Creator Studio `video.works.list` and Web `page.open` while watching!
    let creator_works_req = json!({
        "request_id": "creator-works-1",
        "command": "video.works.list",
        "semantics": "read",
        "params": { "count": 10 },
    });
    let web_open_req = json!({
        "request_id": "web-open-1",
        "command": "page.open",
        "semantics": "control",
        "params": { "url": "https://www.douyin.com/video/7700000000000000001" },
    });
    let (works_resp, web_open_resp) = tokio::join!(
        server.execute(&creator_works_req),
        server.execute(&web_open_req),
    );
    assert_eq!(works_resp["ok"], true, "works_resp={works_resp}");
    assert_eq!(
        works_resp["result"]["works"].as_array().map(Vec::len),
        Some(1)
    );
    assert_eq!(web_open_resp["ok"], true, "web_open_resp={web_open_resp}");

    // Deliver a single Frontier WS message while limit=20 and timeout=30s.
    tokio::time::sleep(Duration::from_millis(35)).await;
    let msg_body = encode_fields(&[
        string_field(1, "group-1"),
        varint_field(3, 888),
        varint_field(6, 7),
        string_field(8, r#"{"text":"instant follow flush"}"#),
        varint_field(10, 1_700_000_000_888),
    ]);
    let notify = encode_fields(&[
        string_field(2, "group-1"),
        varint_field(3, 2),
        bytes_field(5, msg_body),
    ]);
    let im_resp = encode_fields(&[
        varint_field(1, u64::from(NEW_MSG_NOTIFY_CMD)),
        varint_field(3, 0),
        bytes_field(6, encode_fields(&[bytes_field(NEW_MSG_NOTIFY_CMD, notify)])),
    ]);
    let ws_payload = encode_fields(&[
        varint_field(1, 888),
        varint_field(3, 5),
        varint_field(4, 1),
        bytes_field(8, im_resp),
    ]);
    chat_capture.push_ws_frame(CapturedWebSocketFrame {
        request_id: "ws-frontier".into(),
        url: "wss://frontier-im.douyin.com/ws/v2".into(),
        opcode: 2,
        payload: ws_payload,
        timestamp: "2026-01-01T00:00:05Z".into(),
    });

    let watch_resp = watch_handle.await.expect("join eager watch");
    let watch_elapsed = watch_started.elapsed();
    assert_eq!(watch_resp["ok"], true, "watch_resp={watch_resp}");
    assert_eq!(watch_resp["result"]["event_count"], 1);
    assert_eq!(
        watch_resp["result"]["events"][0]["message"]["text"],
        "instant follow flush"
    );
    assert!(
        watch_elapsed < Duration::from_secs(1),
        "eager watch must flush in milliseconds instead of waiting 30s (elapsed={watch_elapsed:?})"
    );

    // Zero navigation stomping across all 3 tabs!
    assert!(
        chat_page.navigations().is_empty(),
        "Chat tab must NEVER navigate away from /chat: {:?}",
        chat_page.navigations()
    );
    assert!(
        creator_page
            .navigations()
            .iter()
            .all(|u| u.starts_with("https://creator.douyin.com/")),
        "Creator tab must ONLY visit creator.douyin.com: {:?}",
        creator_page.navigations()
    );
    assert_eq!(
        web_page.navigations(),
        vec!["https://www.douyin.com/video/7700000000000000001".to_owned()],
        "Web tab must NEVER open /chat"
    );

    // Multi-tab status telemetry reports all 3 open tabs accurately.
    let status_resp = server
        .execute(&json!({
            "request_id": "multi-status-1",
            "command": "session.status",
            "semantics": "read",
            "params": {},
        }))
        .await;
    assert_eq!(status_resp["ok"], true);
    let tabs = &status_resp["result"]["browser"]["tabs"];
    assert_eq!(tabs["chat"]["open"], true);
    assert_eq!(tabs["chat"]["page_url"], "https://www.douyin.com/chat");
    assert_eq!(
        tabs["chat"]["active_ws_urls"],
        json!(["wss://frontier-im.douyin.com/ws/v2"])
    );
    assert_eq!(tabs["creator"]["open"], true);
    assert_eq!(tabs["web"]["open"], true);

    // Simulate dead/crashed Creator tab and verify automatic recreation without touching Chat or Web.
    creator_page
        .close()
        .await
        .expect("simulate creator tab crash");
    assert!(creator_page.is_closed());
    {
        let mut creator_guard = server.domain_session(TabDomain::Creator).lock().await;
        let recreated = creator_guard
            .ensure_page()
            .await
            .expect("recreate creator tab");
        assert!(!recreated.is_closed());
    }
    assert_eq!(multi.recreation_count(TabDomain::Creator), 1);
    assert!(!chat_page.is_closed());
    assert!(!web_page.is_closed());

    let recreated_creator_page = multi.creator_page();
    assert!(!recreated_creator_page.is_closed());

    // Unified graceful shutdown closes every open domain tab cleanly.
    server.close().await;
    assert!(chat_page.is_closed());
    assert!(recreated_creator_page.is_closed());
    assert!(web_page.is_closed());
}

#[tokio::test]
async fn cross_domain_commands_run_in_parallel_without_lock_contention_and_status_is_lock_free() {
    let dir = TempDir::new().expect("tempdir");
    let home = dir.path().join("home");
    let root = dir.path().join("project");
    create_profile(&home, &root, "work", None).expect("profile");

    let creator_entered = Arc::new(Notify::new());
    let creator_release = Arc::new(Notify::new());
    let entered_ref = Arc::clone(&creator_entered);
    let release_ref = Arc::clone(&creator_release);

    let handler = Arc::new(FnBrokerHandler::new(
        move |command, _params, session, _home, _root, _profile| {
            let entered_ref = Arc::clone(&entered_ref);
            let release_ref = Arc::clone(&release_ref);
            async move {
                let domain = session.lock().await.domain();
                match command.as_str() {
                    "video.works.list" => {
                        entered_ref.notify_one();
                        release_ref.notified().await;
                        Ok(Some(json!({ "domain": domain.as_str() })))
                    }
                    "messages.collect" | "videos.collect" => {
                        Ok(Some(json!({ "domain": domain.as_str() })))
                    }
                    _ => Ok(None),
                }
            }
        },
    ));

    let config = BrokerServerConfig::new(home.clone(), root.clone(), "work")
        .with_fake_browser(true)
        .with_idle_timeout(Duration::from_secs(60));
    let server = Arc::new(
        BrokerServer::start(config, Some(handler))
            .await
            .expect("start broker"),
    );

    // Hold Creator domain lock on `video.works.list`.
    let srv_creator = Arc::clone(&server);
    let creator_task = tokio::spawn(async move {
        srv_creator
            .execute(&json!({
                "request_id": "slow-creator-1",
                "command": "video.works.list",
                "semantics": "read",
                "params": {},
            }))
            .await
    });
    creator_entered.notified().await;

    // While Creator lock is held, Chat (`messages.collect`), Web (`videos.collect`), and `status`
    // MUST complete immediately without waiting on Creator!
    let fast_start = std::time::Instant::now();
    let fast_chat_req = json!({
        "request_id": "fast-chat-1",
        "command": "messages.collect",
        "semantics": "read",
        "params": {},
    });
    let fast_web_req = json!({
        "request_id": "fast-web-1",
        "command": "videos.collect",
        "semantics": "read",
        "params": {},
    });
    let fast_status_req = json!({
        "request_id": "fast-status-1",
        "command": "status",
        "semantics": "read",
        "params": {},
    });
    let (chat_res, web_res, status_res) = tokio::join!(
        server.execute(&fast_chat_req),
        server.execute(&fast_web_req),
        server.execute(&fast_status_req),
    );
    assert!(
        fast_start.elapsed() < Duration::from_millis(500),
        "Chat, Web, and status must not block behind Creator lock"
    );
    assert_eq!(chat_res["result"]["domain"], "chat");
    assert_eq!(web_res["result"]["domain"], "web");
    assert_eq!(status_res["result"]["domain_locks"]["creator"], true);
    assert_eq!(
        status_res["result"]["active_requests"],
        json!(["slow-creator-1"])
    );

    creator_release.notify_one();
    let creator_res = creator_task.await.expect("join creator");
    assert_eq!(creator_res["result"]["domain"], "creator");

    server.close().await;
}

#[tokio::test]
async fn chat_watch_honors_timeouts_above_90s_and_flags_prior_session_cursor_gaps() {
    use doudou_cdp::{CapturedWebSocketFrame, CdpPageOps as _};
    use doudou_protocol::{
        NEW_MSG_NOTIFY_CMD, bytes_field, encode_fields, string_field, varint_field,
    };
    use doudou_runtime::DefaultBrokerHandler;

    assert!(
        (command_timeout_seconds("chat.watch", &json!({ "timeout_seconds": 180.0 })) - 225.0).abs()
            < f64::EPSILON
    );
    assert!(
        (command_timeout_seconds("chat.watch", &json!({ "timeout_seconds": 300.0 })) - 345.0).abs()
            < f64::EPSILON
    );

    let dir = TempDir::new().expect("tempdir");
    let home = dir.path().join("home");
    let root = dir.path().join("project");
    create_profile(&home, &root, "work", None).expect("profile");
    let paths = profile_paths(&home, &root, "work").expect("paths");

    let fake = FakeBrowserSession::authenticated(paths);
    let capture = fake.fake_page().capture_buffer();
    capture.record_ws_created("ws-1", "wss://frontier-im.douyin.com/ws/v2");
    let msg_body = encode_fields(&[
        string_field(1, "group-1"),
        varint_field(3, 55),
        varint_field(6, 7),
        string_field(8, r#"{"text":"after restart"}"#),
        varint_field(10, 1_700_000_000_055),
    ]);
    let notify = encode_fields(&[
        string_field(2, "group-1"),
        varint_field(3, 2),
        bytes_field(5, msg_body),
    ]);
    let im_resp = encode_fields(&[
        varint_field(1, u64::from(NEW_MSG_NOTIFY_CMD)),
        varint_field(3, 0),
        bytes_field(6, encode_fields(&[bytes_field(NEW_MSG_NOTIFY_CMD, notify)])),
    ]);
    capture.push_ws_frame(CapturedWebSocketFrame {
        request_id: "ws-1".into(),
        url: "wss://frontier-im.douyin.com/ws/v2".into(),
        opcode: 2,
        payload: encode_fields(&[
            varint_field(1, 55),
            varint_field(3, 5),
            varint_field(4, 1),
            bytes_field(8, im_resp),
        ]),
        timestamp: "2026-01-01T00:00:01Z".into(),
    });

    let config = BrokerServerConfig::new(home.clone(), root.clone(), "work")
        .with_fake_browser(true)
        .with_idle_timeout(Duration::from_secs(60));
    let server = BrokerServer::start_with_session(
        config,
        fake.into_chrome_session(),
        Some(Arc::new(DefaultBrokerHandler)),
    )
    .await
    .expect("start broker");

    let client = BrokerClient::new(&home, &root, "work").expect("client");
    // Pass timeout_seconds = 180.0 (> 90s) AND a stale high cursor from a prior session (999 > 1):
    // must report gap_detected=true and still deliver frame 0 immediately via eager flush!
    let resp = client
        .request_async_with_timeout(
            "chat.watch",
            json!({
                "timeout_seconds": 180.0,
                "limit": 20,
                "since_cursor": 999,
                "eager": true,
            }),
            CommandSemantics::Read,
            None,
            false,
            Some(225.0),
        )
        .await
        .expect("chat.watch with >90s timeout must succeed");
    assert_eq!(resp["result"]["gap_detected"], true);
    assert_eq!(resp["result"]["event_count"], 1);
    assert_eq!(
        resp["result"]["events"][0]["message"]["text"],
        "after restart"
    );
    assert_eq!(resp["result"]["next_cursor"], 1);

    server.close().await;
}

#[tokio::test]
async fn url_routing_write_error_classification_and_pre_send_connect_failure_are_sound() {
    use doudou_cdp::MultiTabFakeSession;
    use doudou_core::{atomic_write_json, atomic_write_text};
    use doudou_runtime::{BROKER_DESCRIPTOR_SCHEMA, process_identity};

    let dir = TempDir::new().expect("tempdir");
    let home = dir.path().join("home");
    let root = dir.path().join("project");
    create_profile(&home, &root, "work", None).expect("profile");
    let paths = profile_paths(&home, &root, "work").expect("paths");

    // 1. Pre-send TCP connect failure to an unused dead port must return BROKER_CONNECT_FAILED
    // with write_started=false (never falsely poisoning a plan before sending bytes).
    let dead_listener = std::net::TcpListener::bind("127.0.0.1:0").expect("bind ephemeral");
    let dead_port = dead_listener.local_addr().unwrap().port();
    drop(dead_listener);
    let self_pid = std::process::id();
    let self_start = process_identity(self_pid).and_then(|p| p.start);
    atomic_write_text(&paths.broker_token, "tok-1", None).unwrap();
    atomic_write_json(
        &paths.broker_descriptor,
        &json!({
            "schema": BROKER_DESCRIPTOR_SCHEMA,
            "data_root": paths.data_root.display().to_string(),
            "profile_id": paths.profile_id,
            "pid": self_pid,
            "process_start": self_start,
            "endpoint": { "host": "127.0.0.1", "port": dead_port },
        }),
        None,
    )
    .unwrap();
    let dead_client = BrokerClient::new(&home, &root, "work").expect("client");
    let connect_err = dead_client
        .request_async(
            "chat.send.execute",
            json!({ "plan_id": "plan-never-sent" }),
            CommandSemantics::Write,
            Some("req-dead-port"),
            false,
        )
        .await
        .expect_err("dead port must fail connect");
    assert_eq!(connect_err.code, "BROKER_CONNECT_FAILED");
    assert_ne!(
        connect_err
            .details
            .as_ref()
            .and_then(|d| d.get("write_started"))
            .and_then(Value::as_bool),
        Some(true)
    );
    let _ = std::fs::remove_file(&paths.broker_descriptor);
    let _ = std::fs::remove_file(&paths.broker_token);

    // 2. Multi-tab `page.open` URL path normalization + `result_known` write classification.
    let multi = MultiTabFakeSession::authenticated(paths.clone());
    let chat_page = multi.chat_page();
    let creator_page = multi.creator_page();
    let web_page = multi.web_page();

    let handler = Arc::new(FnBrokerHandler::new(
        |command, _params, _session, _home, _root, _profile| async move {
            match command.as_str() {
                "test.write.post_send_drift" => Err(DoudouError::new(
                    "PROTOCOL_SCHEMA_DRIFTED",
                    "post-send readback drifted",
                )
                .mark_write_started()),
                "test.write.known_business_reject" => Err(DoudouError::new(
                    "VIDEO_WRITE_FAILED",
                    "explicit status_code != 0",
                )
                .with_details(json!({ "result_known": true, "status_code": 3_002_290 }))
                .mark_write_started()),
                _ => Ok(None),
            }
        },
    ));

    let config = BrokerServerConfig::new(home.clone(), root.clone(), "work")
        .with_fake_browser(true)
        .with_idle_timeout(Duration::from_secs(60));
    let server =
        BrokerServer::start_with_session(config, multi.into_chrome_session(), Some(handler))
            .await
            .expect("start broker");

    // `/./chat` normalizes to `/chat` -> must route strictly to TabDomain::Chat!
    let open_dot_chat = server
        .execute(&json!({
            "request_id": "open-dot-chat",
            "command": "page.open",
            "semantics": "control",
            "params": { "url": "https://www.douyin.com/./chat" },
        }))
        .await;
    assert_eq!(open_dot_chat["ok"], true, "{open_dot_chat}");
    assert!(
        chat_page
            .navigations()
            .iter()
            .any(|u| u == "https://www.douyin.com/chat" || u == "https://www.douyin.com/./chat")
    );
    assert!(
        !web_page.navigations().iter().any(|u| u.contains("/chat")),
        "web tab must never receive /./chat navigation"
    );

    // `/chat_other` does NOT have path `/chat` -> must route strictly to TabDomain::Web!
    let open_chat_other = server
        .execute(&json!({
            "request_id": "open-chat-other",
            "command": "page.open",
            "semantics": "control",
            "params": { "url": "https://www.douyin.com/chat_other" },
        }))
        .await;
    assert_eq!(open_chat_other["ok"], true, "{open_chat_other}");
    assert!(
        web_page
            .navigations()
            .iter()
            .any(|u| u == "https://www.douyin.com/chat_other")
    );
    assert!(
        !chat_page
            .navigations()
            .iter()
            .any(|u| u == "https://www.douyin.com/chat_other"),
        "chat tab must never receive /chat_other navigation"
    );

    // `https://creator.douyin.com/...` routes strictly to TabDomain::Creator, while custom ports or untrusted hosts fail with BROKER_URL_NOT_ALLOWED!
    let open_creator = server
        .execute(&json!({
            "request_id": "open-creator",
            "command": "page.open",
            "semantics": "control",
            "params": { "url": "https://creator.douyin.com/creator-micro/content/collection/manage" },
        }))
        .await;
    assert_eq!(open_creator["ok"], true, "{open_creator}");
    assert!(
        creator_page
            .navigations()
            .iter()
            .any(|u| u == "https://creator.douyin.com/creator-micro/content/collection/manage")
    );
    assert!(
        !chat_page
            .navigations()
            .iter()
            .any(|u| u.contains("creator.douyin.com"))
            && !web_page
                .navigations()
                .iter()
                .any(|u| u.contains("creator.douyin.com")),
        "creator.douyin.com navigation must stay isolated on TabDomain::Creator"
    );
    let open_bad_port = server
        .execute(&json!({
            "request_id": "open-bad-port",
            "command": "page.open",
            "semantics": "control",
            "params": { "url": "https://www.douyin.com:8443/chat" },
        }))
        .await;
    assert_eq!(open_bad_port["ok"], false);
    assert_eq!(open_bad_port["error"]["code"], "BROKER_URL_NOT_ALLOWED");

    // Post-send PROTOCOL_SCHEMA_DRIFTED without result_known=true MUST become WRITE_RESULT_UNKNOWN!
    let drift_resp = server
        .execute(&json!({
            "request_id": "write-drift-1",
            "command": "test.write.post_send_drift",
            "semantics": "write",
            "params": {},
        }))
        .await;
    assert_eq!(drift_resp["ok"], false);
    assert_eq!(drift_resp["error"]["code"], "WRITE_RESULT_UNKNOWN");
    assert_eq!(
        drift_resp["error"]["details"]["cause_code"],
        "PROTOCOL_SCHEMA_DRIFTED"
    );

    // Explicit business error with result_known=true stays deterministic VIDEO_WRITE_FAILED!
    let biz_resp = server
        .execute(&json!({
            "request_id": "write-biz-1",
            "command": "test.write.known_business_reject",
            "semantics": "write",
            "params": {},
        }))
        .await;
    assert_eq!(biz_resp["ok"], false);
    assert_eq!(biz_resp["error"]["code"], "VIDEO_WRITE_FAILED");

    server.close().await;
}

#[tokio::test]
async fn chat_watch_auto_takeover_recovery_downgrades_exclusive_lock_without_self_deadlock() {
    use doudou_runtime::DefaultBrokerHandler;

    let dir = TempDir::new().expect("tempdir");
    let home = dir.path().join("home");
    let root = dir.path().join("project");
    create_profile(&home, &root, "work", None).expect("profile");
    let paths = profile_paths(&home, &root, "work").expect("paths");

    let page = Arc::new(FakeCdpPage::new());
    page.set_url("https://www.douyin.com/chat");
    // 1st call (`watch_with_domain_lock` -> `ensure_authenticated(FailFast)`): verification visible.
    // 2nd call (`dispatch_with_read_recovery` -> `detect_verification_kind`): sms_code visible.
    // 3rd call (`InteractiveTakeover`): challenge cleared, chat ready, then retry succeeds!
    page.push_eval_result("second-verify-mask", json!("sms_code"));
    page.push_eval_result("second-verify-mask", json!("sms_code"));
    page.push_eval_result("second-verify-mask", Value::Null);
    page.push_eval_result("conversation-item", json!(true));
    page.push_eval_result("second-verify-mask", Value::Null);
    page.push_eval_result("conversation-item", json!(true));
    let session = FakeBrowserSession::from_page(paths, page).into_chrome_session();

    let config = BrokerServerConfig::new(home.clone(), root.clone(), "work")
        .with_fake_browser(true)
        .with_auto_takeover_on_read(true)
        .with_takeover_timeout(Duration::from_secs(3))
        .with_idle_timeout(Duration::from_secs(60));
    let server =
        BrokerServer::start_with_session(config, session, Some(Arc::new(DefaultBrokerHandler)))
            .await
            .expect("start broker");

    let started = std::time::Instant::now();
    let resp = server
        .execute(&json!({
            "request_id": "watch-takeover-1",
            "command": "chat.watch",
            "semantics": "read",
            "params": {
                "timeout_seconds": 0.15,
                "limit": 1,
            },
        }))
        .await;
    assert_eq!(resp["ok"], true, "watch recovery failed: {resp}");
    assert!(
        started.elapsed() < Duration::from_secs(3),
        "chat.watch must not self-deadlock on chat_lock after ExclusiveAll takeover"
    );
    assert!(!server.is_command_locked());

    server.close().await;
}

#[tokio::test]
async fn video_interaction_never_bypasses_creator_lock_when_creator_tab_opens_concurrently() {
    use std::collections::BTreeMap;

    use doudou_cdp::{FetchResponse, MultiTabFakeSession, TabDomain};
    use doudou_runtime::features::video::{execute_interaction_with_creator, plan_comment};
    use tokio::sync::Mutex as AsyncMutex;

    let dir = TempDir::new().expect("tempdir");
    let home = dir.path().join("home");
    let root = dir.path().join("project");
    create_profile(&home, &root, "work", None).expect("profile");
    let paths = profile_paths(&home, &root, "work").expect("paths");

    let multi = MultiTabFakeSession::authenticated(paths);
    let creator_page = multi.creator_page();
    let web_page = multi.web_page();

    let web_sess = Arc::new(AsyncMutex::new(multi.session().for_domain(TabDomain::Web)));
    let creator_sess = Arc::new(AsyncMutex::new(
        multi.session().for_domain(TabDomain::Creator),
    ));

    // Simulate a concurrent Creator command opening `TabDomain::Creator` on `creator.douyin.com`
    // and holding `creator_sess` locked right now!
    {
        let mut cg = creator_sess.lock().await;
        cg.navigate_douyin("https://creator.douyin.com/creator-micro/content/manage")
            .await
            .expect("open creator tab");
    }
    let _held_creator_guard = creator_sess.lock().await;

    // Script the main-site `www.douyin.com` comment create handshake + POST on `web_page`.
    web_page.set_url("https://www.douyin.com/video/7700000000000000009");
    web_page.push_fetch_result(
        "/aweme/v1/web/comment/publish",
        Ok(FetchResponse {
            status: 200,
            ok: true,
            headers: BTreeMap::from([(
                "x-ware-csrf-token".into(),
                "0,fake_csrf_token_value".into(),
            )]),
            body_text: Some(String::new()),
            body_base64: None,
        }),
    );
    web_page.push_fetch_result(
        "/aweme/v1/web/comment/publish",
        Ok(FetchResponse {
            status: 200,
            ok: true,
            headers: BTreeMap::new(),
            body_text: Some(
                json!({
                    "status_code": 0,
                    "comment": {
                        "cid": "c-web-only",
                        "text": "hello safe web",
                        "aweme_id": "7700000000000000009",
                    }
                })
                .to_string(),
            ),
            body_base64: None,
        }),
    );

    let preview = plan_comment(
        &home,
        &root,
        "work",
        &json!({
            "sec_uid": "MS4w_creator_owner",
            "aweme_id": "7700000000000000009",
            "text": "hello safe web",
        }),
    )
    .expect("plan comment");
    let plan_id = preview["plan"]["plan_id"].as_str().unwrap().to_owned();

    // Passing `creator_session: None` (when `creator_lock` was NOT acquired) MUST NOT touch
    // `creator_page` even though `has_open_tab(TabDomain::Creator)` is now `true`!
    let exec = execute_interaction_with_creator(
        &web_sess,
        None,
        &home,
        &root,
        "work",
        "video.comment.create",
        &json!({ "plan_id": plan_id }),
    )
    .await
    .expect("execute on web tab without touching creator tab");
    assert_eq!(exec["write_origin"], "www");
    assert!(
        creator_page.fetches().is_empty(),
        "creator_page must receive zero fetches when creator_lock was not acquired"
    );
}

#[tokio::test]
async fn hung_chat_tab_cdp_timeout_self_heals_read_watch_without_disturbing_web_tab() {
    use doudou_cdp::{
        CdpPageOps as _, ChromeSession, Cookie, DomainPageFactory, SessionMode, TabDomain,
    };
    use doudou_core::DoudouError;
    use doudou_runtime::DefaultBrokerHandler;

    let dir = TempDir::new().expect("tempdir");
    let home = dir.path().join("home");
    let root = dir.path().join("project");
    create_profile(&home, &root, "work", None).expect("profile");
    let paths = profile_paths(&home, &root, "work").expect("paths");

    let make_auth_page = |url: &str| {
        let p = Arc::new(FakeCdpPage::new());
        p.set_url(url);
        p.set_cookies(vec![Cookie {
            name: "sessionid".into(),
            value: "valid".into(),
            domain: ".douyin.com".into(),
            path: "/".into(),
            expires: -1.0,
            http_only: true,
            secure: true,
            same_site: None,
        }]);
        p.push_eval_result("chat", json!(true));
        p.push_eval_result("verify", json!(false));
        p
    };

    let hung_chat = make_auth_page("https://www.douyin.com/chat");
    hung_chat.set_current_url_error(Some(DoudouError::new(
        "CDP_COMMAND_TIMEOUT",
        "Timed out waiting for CDP command Runtime.evaluate.",
    )));
    let fresh_chat = make_auth_page("https://www.douyin.com/chat");
    fresh_chat
        .capture_buffer()
        .record_ws_created("ws-fresh", "wss://frontier-im.douyin.com/ws/v2");
    let healthy_web = make_auth_page("https://www.douyin.com/");

    let chat_created = Arc::new(AtomicUsize::new(0));
    let chat_created_f = Arc::clone(&chat_created);
    let hung_chat_f = Arc::clone(&hung_chat);
    let fresh_chat_f = Arc::clone(&fresh_chat);
    let healthy_web_f = Arc::clone(&healthy_web);

    let factory: DomainPageFactory = Arc::new(move |domain| match domain {
        TabDomain::Chat => {
            let n = chat_created_f.fetch_add(1, Ordering::SeqCst);
            if n == 0 {
                Arc::clone(&hung_chat_f) as Arc<dyn doudou_cdp::CdpPageOps>
            } else {
                Arc::clone(&fresh_chat_f) as Arc<dyn doudou_cdp::CdpPageOps>
            }
        }
        TabDomain::Web | TabDomain::Creator => {
            Arc::clone(&healthy_web_f) as Arc<dyn doudou_cdp::CdpPageOps>
        }
    });

    let mut session = ChromeSession::with_domain_page_factory(paths, factory, SessionMode::Fake);
    // Open sibling Web tab beforehand to prove Chat tab reset leaves Web untouched.
    let mut web_handle = session.for_domain(TabDomain::Web);
    let _ = web_handle.ensure_page().await.expect("open web tab");
    let _ = session.ensure_page().await.expect("open hung chat tab");

    let config = BrokerServerConfig::new(home.clone(), root.clone(), "work")
        .with_fake_browser(true)
        .with_idle_timeout(Duration::from_secs(60));
    let server =
        BrokerServer::start_with_session(config, session, Some(Arc::new(DefaultBrokerHandler)))
            .await
            .expect("start broker");

    let watch_resp = server
        .execute(&json!({
            "request_id": "watch-heal-1",
            "command": "chat.watch",
            "semantics": "read",
            "params": { "timeout_seconds": 0.15, "limit": 5 },
        }))
        .await;
    assert_eq!(
        watch_resp["ok"], true,
        "chat.watch must self-heal hung Chat tab on first call: {watch_resp}"
    );
    assert_eq!(watch_resp["result"]["frontier_connected"], true);
    assert_eq!(
        chat_created.load(Ordering::SeqCst),
        2,
        "broker must recreate hung Chat tab once"
    );
    assert!(
        hung_chat.navigations().is_empty(),
        "ensure_origin must NOT swallow CDP_COMMAND_TIMEOUT and call goto() on the hung page"
    );
    assert!(
        hung_chat.is_closed(),
        "evicted hung Chat tab must be closed"
    );
    assert!(
        !healthy_web.is_closed(),
        "healthy sibling Web tab must remain untouched during Chat tab recovery"
    );

    server.close().await;
}

#[tokio::test]
async fn write_command_never_replays_on_cdp_timeout_and_doctor_flags_unresponsive_tab() {
    use std::path::Path;

    use async_trait::async_trait;
    use doudou_core::{DoudouError, Result};
    use doudou_runtime::{BrokerHandler, DoctorOptions, doctor};
    use tokio::sync::Mutex as AsyncMutex;

    struct WriteTimeoutHandler {
        calls: Arc<AtomicUsize>,
    }

    #[async_trait]
    impl BrokerHandler for WriteTimeoutHandler {
        async fn handle(
            &self,
            command: &str,
            _params: &Value,
            _session: &Arc<AsyncMutex<doudou_cdp::ChromeSession>>,
            _home: &Path,
            _data_root: &Path,
            _profile_name: &str,
        ) -> Result<Option<Value>> {
            if command == "chat.send.execute" {
                self.calls.fetch_add(1, Ordering::SeqCst);
                return Err(DoudouError::new(
                    "CDP_COMMAND_TIMEOUT",
                    "Timed out waiting for CDP command Runtime.evaluate.",
                )
                .mark_write_started());
            }
            Ok(None)
        }
    }

    let dir = TempDir::new().expect("tempdir");
    let home = dir.path().join("home");
    let root = dir.path().join("project");
    create_profile(&home, &root, "work", None).expect("profile");
    let paths = profile_paths(&home, &root, "work").expect("paths");

    let fake = FakeBrowserSession::authenticated(paths);
    let page = Arc::clone(fake.fake_page());
    page.set_url("https://www.douyin.com/chat");

    let calls = Arc::new(AtomicUsize::new(0));
    let config = BrokerServerConfig::new(home.clone(), root.clone(), "work")
        .with_fake_browser(true)
        .with_idle_timeout(Duration::from_secs(60));
    let server = BrokerServer::start_with_session(
        config,
        fake.into_chrome_session(),
        Some(Arc::new(WriteTimeoutHandler {
            calls: Arc::clone(&calls),
        })),
    )
    .await
    .expect("start broker");

    // 1. Write command failing with CDP_COMMAND_TIMEOUT must NEVER replay and must return WRITE_RESULT_UNKNOWN.
    let resp = server
        .execute(&json!({
            "request_id": "write-no-replay-1",
            "command": "chat.send.execute",
            "semantics": "write",
            "params": { "plan_id": "p1" },
        }))
        .await;
    assert_eq!(resp["ok"], false);
    assert_eq!(resp["error"]["code"], "WRITE_RESULT_UNKNOWN");
    assert_eq!(
        calls.load(Ordering::SeqCst),
        1,
        "write command MUST NOT auto-retry on CDP_COMMAND_TIMEOUT"
    );

    // 2. When an open tab stops responding to current_url(), doctor must report degraded + unhealthy broker.
    page.set_current_url_error(Some(DoudouError::new(
        "CDP_COMMAND_TIMEOUT",
        "Timed out waiting for CDP command Runtime.evaluate.",
    )));
    let degraded = doctor(&home, &root, &DoctorOptions::new())
        .await
        .expect("doctor degraded");
    assert_eq!(degraded["brokers"]["ok"], false);
    assert_eq!(degraded["status"], "degraded");
    assert_eq!(degraded["brokers"]["items"][0]["responsive"], true);
    assert_eq!(degraded["brokers"]["items"][0]["browser_healthy"], false);
    assert_eq!(degraded["brokers"]["items"][0]["healthy"], false);
    assert_eq!(
        degraded["brokers"]["items"][0]["unresponsive_tabs"],
        json!(["chat"])
    );

    // 3. Once the tab responds again, broker health returns to true.
    page.set_current_url_error(None);
    let recovered = doctor(&home, &root, &DoctorOptions::new())
        .await
        .expect("doctor recovered");
    assert_eq!(recovered["brokers"]["ok"], true);
    assert_eq!(recovered["brokers"]["items"][0]["browser_healthy"], true);
    assert_eq!(recovered["brokers"]["items"][0]["healthy"], true);

    server.close().await;
}

#[tokio::test]
async fn live_watch_runs_concurrently_on_web_tab_without_blocking_chat() {
    use doudou_cdp::{
        CdpPageOps as _, ChromeSession, Cookie, DomainPageFactory, FakeCdpPage, SessionMode,
        TabDomain,
    };
    use doudou_runtime::DefaultBrokerHandler;

    let dir = TempDir::new().expect("tempdir");
    let home = dir.path().join("home");
    let root = dir.path().join("project");
    create_profile(&home, &root, "work", None).expect("profile");
    let paths = profile_paths(&home, &root, "work").expect("paths");

    let make_auth_page = |url: &str| {
        let p = Arc::new(FakeCdpPage::new());
        p.set_url(url);
        p.set_cookies(vec![Cookie {
            name: "sessionid".into(),
            value: "valid".into(),
            domain: ".douyin.com".into(),
            path: "/".into(),
            expires: -1.0,
            http_only: true,
            secure: true,
            same_site: None,
        }]);
        p.push_eval_result("chat", json!(true));
        p.push_eval_result("verify", json!(false));
        p
    };

    let chat_page = make_auth_page("https://www.douyin.com/chat");
    chat_page
        .capture_buffer()
        .record_ws_created("ws-im", "wss://frontier-im.douyin.com/ws/v2");
    let web_page = make_auth_page("https://www.douyin.com/jingxuan");
    web_page
        .capture_buffer()
        .record_ws_created("ws-fpc", "wss://frontier-pc.douyin.com/ws/v2");
    let mut headers = std::collections::BTreeMap::new();
    headers.insert("content-type".to_owned(), "application/json".to_owned());
    web_page.push_fetch_result(
        "/webcast/web/feed/follow/",
        Ok(doudou_cdp::FetchResponse {
            status: 200,
            ok: true,
            headers,
            body_text: Some(json!({ "status_code": 0, "data": { "data": [] } }).to_string()),
            body_base64: None,
        }),
    );

    let chat_f = Arc::clone(&chat_page);
    let web_f = Arc::clone(&web_page);
    let factory: DomainPageFactory = Arc::new(move |domain| match domain {
        TabDomain::Chat => Arc::clone(&chat_f) as Arc<dyn doudou_cdp::CdpPageOps>,
        TabDomain::Web | TabDomain::Creator => {
            Arc::clone(&web_f) as Arc<dyn doudou_cdp::CdpPageOps>
        }
    });

    let session = ChromeSession::with_domain_page_factory(paths, factory, SessionMode::Fake);
    let config = BrokerServerConfig::new(home.clone(), root.clone(), "work")
        .with_fake_browser(true)
        .with_idle_timeout(Duration::from_secs(60));
    let server = Arc::new(
        BrokerServer::start_with_session(config, session, Some(Arc::new(DefaultBrokerHandler)))
            .await
            .expect("start broker"),
    );

    let srv1 = Arc::clone(&server);
    let live_task = tokio::spawn(async move {
        srv1.execute(&json!({
            "request_id": "live-watch-concurrent-1",
            "command": "live.watch",
            "semantics": "read",
            "params": { "timeout_seconds": 0.4, "poll_interval_seconds": 5.0 }
        }))
        .await
    });

    // While live.watch is running on TabDomain::Web, chat.watch on TabDomain::Chat must complete quickly.
    tokio::time::sleep(Duration::from_millis(60)).await;
    let status = server
        .execute(&json!({
            "request_id": "status-while-live-watch",
            "command": "status",
            "semantics": "control",
            "params": {}
        }))
        .await;
    assert!(
        status["result"]["active_watchers"].as_u64().unwrap_or(0) >= 1,
        "live.watch should register in active_watchers: {status}"
    );

    let chat_resp = server
        .execute(&json!({
            "request_id": "chat-watch-concurrent-1",
            "command": "chat.watch",
            "semantics": "read",
            "params": { "timeout_seconds": 0.1, "limit": 5 }
        }))
        .await;
    assert_eq!(
        chat_resp["ok"], true,
        "chat.watch should not be blocked: {chat_resp}"
    );
    assert_eq!(chat_resp["result"]["frontier_connected"], true);

    let live_resp = live_task.await.expect("live task join");
    assert_eq!(
        live_resp["ok"], true,
        "live.watch must succeed: {live_resp}"
    );
    assert_eq!(
        live_resp["result"]["channels"]["frontier_pc_connected"],
        true
    );

    server.close().await;
}
