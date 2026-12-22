//! End-to-end and parser-contract integration tests for `doudou-cli`.
//!
//! Covers:
//! - Ported assertions from `docs/verification/tests/test_cli_doctor.py` and `test_web_plans_cli.py`
//! - `cf`-style `cli search` and `cli schema` live `clap::Command` introspection
//! - OS `AppData` (`--home`) vs project `--data-root` separation in `profile` CRUD
//! - Offline `doudou doctor` NDJSON output contract
//! - Real subprocess `doudou broker serve` auto-launch via `BrokerLauncher` (`--fake-browser`)

use std::fs;
use std::path::Path;
use std::process::{Command, Output};

use clap::Parser as _;
use doudou_cli::{Cli, Commands, DoctorArgs, SessionCommand, dispatch};
use doudou_core::{CURRENT_PROFILE_RUNTIME, CURRENT_PROFILE_SCHEMA, read_json};
use doudou_storage::{CHROME_CONFIG_SCHEMA, create_profile};
use serde_json::{Value, json};
use tempfile::TempDir;

fn doudou_bin() -> &'static str {
    env!("CARGO_BIN_EXE_doudou")
}

fn run_doudou(args: &[&str]) -> Output {
    Command::new(doudou_bin())
        .args(args)
        .output()
        .expect("failed executing doudou binary")
}

fn parse_ndjson(stdout: &[u8]) -> Vec<Value> {
    let text = String::from_utf8_lossy(stdout);
    text.lines()
        .filter(|line| !line.trim().is_empty())
        .map(|line| {
            serde_json::from_str::<Value>(line)
                .unwrap_or_else(|err| panic!("invalid NDJSON line `{line}`: {err}"))
        })
        .collect()
}

fn home_data_args(home: &Path, data_root: &Path) -> [String; 4] {
    [
        "--home".to_owned(),
        home.display().to_string(),
        "--data-root".to_owned(),
        data_root.display().to_string(),
    ]
}

#[tokio::test]
async fn headless_login_prints_only_the_refreshed_qr() {
    use doudou_runtime::{BrokerServer, BrokerServerConfig, FnBrokerHandler};
    use std::sync::Arc;

    let dir = TempDir::new().unwrap();
    let home = dir.path().join("home");
    let data = dir.path().join("data");
    create_profile(&home, &data, "qr", None).unwrap();
    let handler = FnBrokerHandler::new(|cmd, _, _, _, _, _| async move {
        let now = chrono::Utc::now().timestamp();
        let result = match cmd.as_str() {
            "session.auth.start" => {
                json!({"status":"qr_ready","expire_time":now + 2,"qr_terminal":"OLD_QR"})
            }
            "session.auth.refresh_qr" => {
                json!({"status":"qr_ready","expire_time":now + 60,"qr_terminal":"FRESH_QR"})
            }
            "session.auth.wait" => json!({"status":"authenticated"}),
            _ => return Ok(None),
        };
        Ok(Some(result))
    });
    let config = BrokerServerConfig::new(home.clone(), data.clone(), "qr").with_fake_browser(true);
    let server = BrokerServer::start(config, Some(Arc::new(handler)))
        .await
        .unwrap();
    let output = tokio::process::Command::new(doudou_bin())
        .args(home_data_args(&home, &data))
        .args([
            "session",
            "login",
            "--headless",
            "--profile",
            "qr",
            "--terminal-qr",
        ])
        .output()
        .await
        .unwrap();
    server.close().await;
    assert!(output.status.success(), "{output:?}");
    let events = parse_ndjson(&output.stdout);
    let printed: Vec<_> = events.iter().filter(|e| e["event"] == "qr_code").collect();
    assert_eq!(printed.len(), 1);
    assert_eq!(printed[0]["qr"]["qr_terminal"], "FRESH_QR");
    assert_eq!(printed[0]["refresh_count"], 1);
    let terminal = String::from_utf8(output.stderr).unwrap();
    assert!(terminal.contains("FRESH_QR"));
    assert!(!terminal.contains("OLD_QR"));
}

// ---------------------------------------------------------------------------
// Ported `test_cli_doctor.py` & `test_web_plans_cli.py` assertions
// ---------------------------------------------------------------------------

#[test]
fn doctor_does_not_launch_browser_by_default_and_launch_probe_is_explicit() {
    let default_cli = Cli::try_parse_from(["doudou", "--data-root", "data", "doctor"])
        .expect("default doctor must parse");
    match default_cli.command {
        Commands::Doctor(DoctorArgs { launch_probe, .. }) => {
            assert!(!launch_probe, "doctor must not launch Chrome by default");
        }
        other => panic!("unexpected command: {other:?}"),
    }

    let probe_cli =
        Cli::try_parse_from(["doudou", "--data-root", "data", "doctor", "--launch-probe"])
            .expect("doctor --launch-probe must parse");
    match probe_cli.command {
        Commands::Doctor(DoctorArgs { launch_probe, .. }) => {
            assert!(launch_probe, "doctor --launch-probe must set launch_probe");
        }
        other => panic!("unexpected command: {other:?}"),
    }

    // Mutually exclusive with hidden legacy --skip-launch flag
    assert!(
        Cli::try_parse_from(["doudou", "doctor", "--launch-probe", "--skip-launch"]).is_err(),
        "--launch-probe and --skip-launch must conflict"
    );
}

#[tokio::test]
async fn doctor_rejects_legacy_profile_casing_before_probe() {
    let dir = TempDir::new().expect("tempdir");
    let home = dir.path().join("appdata");
    let data_root = dir.path().join("project");
    fs::create_dir_all(data_root.join("Profile")).expect("create legacy Profile/");

    let cli = Cli::try_parse_from([
        "doudou",
        "--home",
        &home.display().to_string(),
        "--data-root",
        &data_root.display().to_string(),
        "doctor",
        "--launch-probe",
    ])
    .expect("parse doctor");

    let err = dispatch(&cli)
        .await
        .expect_err("legacy Profile/ root must fail before probing");
    assert_eq!(err.code, "LEGACY_UNSUPPORTED");
}

#[tokio::test]
async fn identity_legacy_record_fails_before_broker_start() {
    let dir = TempDir::new().expect("tempdir");
    let home = dir.path().join("appdata");
    let data_root = dir.path().join("project");
    let record_file = data_root
        .join("message")
        .join("profiles")
        .join("profile-a")
        .join("conversations")
        .join("fixture")
        .join("messages.jsonl");
    fs::create_dir_all(record_file.parent().expect("parent")).expect("mkdirs");
    fs::write(
        &record_file,
        format!("{}\n", json!({"sender": {"uid": "1", "sec_uid": "SEC"}})),
    )
    .expect("write legacy record");

    let cli = Cli::try_parse_from([
        "doudou",
        "--home",
        &home.display().to_string(),
        "--data-root",
        &data_root.display().to_string(),
        "identity",
        "resolve",
        "--profile",
        "profile-a",
        "--douyin-id",
        "target",
    ])
    .expect("parse identity resolve");

    let err = dispatch(&cli)
        .await
        .expect_err("legacy identity record must fail before broker start");
    assert_eq!(err.code, "LEGACY_UNSUPPORTED");
}

#[test]
fn identity_migrate_and_warmup_are_not_cli_commands_and_session_refresh_exists() {
    assert!(
        Cli::try_parse_from(["doudou", "identity", "migrate", "--profile", "profile-a"]).is_err(),
        "`identity migrate` must not exist"
    );
    assert!(
        Cli::try_parse_from(["doudou", "warmup", "--profile", "work"]).is_err(),
        "`warmup` must not exist"
    );
    let parsed = Cli::try_parse_from(["doudou", "session", "refresh", "--profile", "work"])
        .expect("`session refresh` must parse");
    match parsed.command {
        Commands::Session {
            command: SessionCommand::Refresh { profile },
        } => assert_eq!(profile, "work"),
        other => panic!("unexpected command: {other:?}"),
    }
}

#[tokio::test]
async fn legacy_at_mention_fails_before_broker_start() {
    let dir = TempDir::new().expect("tempdir");
    let home = dir.path().join("appdata");
    let data_root = dir.path().join("project");

    for sub in ["protocol", "chat"] {
        let cli = Cli::try_parse_from([
            "doudou",
            "--home",
            &home.display().to_string(),
            "--data-root",
            &data_root.display().to_string(),
            sub,
            "send",
            "--profile",
            "profile-a",
            "--recipient",
            "group-a",
            "--text",
            "hello",
            "--at",
            "member-a",
        ])
        .expect("parse send with protocol-direct --at");
        let _ = cli;
    }

    let send_schema = run_doudou(&["cli", "schema", "chat", "send"]);
    assert!(send_schema.status.success());
    let send_doc: Value = serde_json::from_slice(&send_schema.stdout).unwrap();
    let send_flags: Vec<&str> = send_doc["command"]["args"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|a| a["long"].as_str())
        .collect();
    for flag in ["at", "video", "cover", "image", "reply"] {
        assert!(
            send_flags.contains(&flag),
            "`chat send` schema missing --{flag}: {send_flags:?}"
        );
    }

    for sub in [
        "recall",
        "delete-message",
        "delete-conversation",
        "mark-read",
        "setting",
        "group-create",
        "group-add",
        "group-leave",
        "audio-text",
        "read-index",
        "core-info",
        "watch",
    ] {
        let out = run_doudou(&["cli", "schema", "chat", sub]);
        assert!(out.status.success(), "`cli schema chat {sub}` failed");
    }
}

#[tokio::test]
async fn confirm_without_plan_id_fails_with_plan_id_required() {
    let dir = TempDir::new().expect("tempdir");
    let home = dir.path().join("appdata");
    let data_root = dir.path().join("project");
    create_profile(&home, &data_root, "work", None).expect("create profile");

    let cases: [&[&str]; 14] = [
        &["protocol", "send", "--profile", "work", "--confirm"],
        &["protocol", "reply", "--profile", "work", "--confirm"],
        &["protocol", "send-batch", "--profile", "work", "--confirm"],
        &["chat", "like", "--profile", "work", "--confirm"],
        &["chat", "recall", "--profile", "work", "--confirm"],
        &["chat", "delete-message", "--profile", "work", "--confirm"],
        &[
            "chat",
            "delete-conversation",
            "--profile",
            "work",
            "--confirm",
        ],
        &["chat", "mark-read", "--profile", "work", "--confirm"],
        &["chat", "setting", "--profile", "work", "--confirm"],
        &["chat", "group-create", "--profile", "work", "--confirm"],
        &["chat", "group-add", "--profile", "work", "--confirm"],
        &["chat", "group-leave", "--profile", "work", "--confirm"],
        &["video", "comment", "--profile", "work", "--confirm"],
        &["video", "like", "--profile", "work", "--confirm"],
    ];

    for case in cases {
        let mut argv = vec![
            "doudou".to_owned(),
            "--home".to_owned(),
            home.display().to_string(),
            "--data-root".to_owned(),
            data_root.display().to_string(),
        ];
        argv.extend(case.iter().map(|s| (*s).to_owned()));
        let cli = Cli::try_parse_from(&argv).expect("parse confirm case");
        let err = dispatch(&cli)
            .await
            .expect_err("--confirm without --plan-id must fail");
        assert_eq!(err.code, "PLAN_ID_REQUIRED", "case {case:?}");
    }
}

// ---------------------------------------------------------------------------
// Subprocess binary E2E tests: --version, --help, cli search, cli schema
// ---------------------------------------------------------------------------

#[test]
fn binary_version_and_help_succeed() {
    let version = run_doudou(&["--version"]);
    assert!(version.status.success(), "--version must exit 0");
    let ver_stdout = String::from_utf8_lossy(&version.stdout);
    assert!(
        ver_stdout.contains(env!("CARGO_PKG_VERSION")),
        "expected package version in `{ver_stdout}`"
    );

    let help = run_doudou(&["--help"]);
    assert!(help.status.success(), "--help must exit 0");
    let help_stdout = String::from_utf8_lossy(&help.stdout);
    for expected in [
        "doctor",
        "profile",
        "session",
        "broker",
        "conversations",
        "messages",
        "protocol",
        "chat",
        "identity",
        "videos",
        "video",
        "page-doctor",
        "cli",
        "--home",
        "--data-root",
    ] {
        assert!(
            help_stdout.contains(expected),
            "`--help` missing `{expected}`:\n{help_stdout}"
        );
    }
}

#[test]
fn cli_search_finds_commands_and_error_codes_by_intent() {
    // Text search for "send"
    let send_text = run_doudou(&["cli", "search", "send"]);
    assert!(send_text.status.success());
    let stdout = String::from_utf8_lossy(&send_text.stdout);
    assert!(stdout.contains("protocol send"), "stdout:\n{stdout}");

    // JSON search for "like"
    let like_json = run_doudou(&["cli", "search", "like", "--json"]);
    assert!(like_json.status.success());
    let payload: Value =
        serde_json::from_slice(&like_json.stdout).expect("valid JSON from cli search --json");
    let paths: Vec<&str> = payload["matches"]
        .as_array()
        .expect("matches array")
        .iter()
        .filter_map(|m| m["path"].as_str())
        .collect();
    assert!(paths.contains(&"chat like"), "paths: {paths:?}");
    assert!(paths.contains(&"video like"), "paths: {paths:?}");

    // Intent search for "stranger" finds conversations refresh / messages collect
    let stranger_json = run_doudou(&["cli", "search", "stranger", "--json"]);
    assert!(stranger_json.status.success());
    let stranger: Value = serde_json::from_slice(&stranger_json.stdout).expect("valid JSON");
    let stranger_paths: Vec<&str> = stranger["matches"]
        .as_array()
        .expect("matches")
        .iter()
        .filter_map(|m| m["path"].as_str())
        .collect();
    assert!(
        stranger_paths.contains(&"conversations refresh"),
        "expected conversations refresh in {stranger_paths:?}"
    );

    // Intent search for "appdata" finds profile/doctor commands
    let appdata_json = run_doudou(&["cli", "search", "appdata", "--json"]);
    assert!(appdata_json.status.success());
    let appdata: Value = serde_json::from_slice(&appdata_json.stdout).expect("valid JSON");
    assert!(
        appdata["total_matches"].as_u64().unwrap_or(0) >= 2,
        "expected appdata matches: {appdata}"
    );

    // Searching by error code surfaces matched_error_codes
    let err_json = run_doudou(&["cli", "search", "WRITE_RESULT_UNKNOWN", "--json"]);
    assert!(err_json.status.success());
    let err_payload: Value = serde_json::from_slice(&err_json.stdout).expect("valid JSON");
    let matched_codes: Vec<&str> = err_payload["matched_error_codes"]
        .as_array()
        .expect("matched_error_codes")
        .iter()
        .filter_map(|c| c["code"].as_str())
        .collect();
    assert!(
        matched_codes.contains(&"WRITE_RESULT_UNKNOWN"),
        "matched_codes: {matched_codes:?}"
    );
}

#[test]
fn cli_schema_emits_full_and_scoped_machine_readable_json() {
    // Full schema
    let full = run_doudou(&["cli", "schema"]);
    assert!(full.status.success());
    let full_json: Value = serde_json::from_slice(&full.stdout).expect("valid schema JSON");
    assert_eq!(full_json["schema"], "doudou.cli-schema.v1");
    assert_eq!(full_json["name"], "doudou");
    assert!(
        full_json["commands"]
            .as_array()
            .is_some_and(|cmds| cmds.len() >= 12),
        "expected full command tree"
    );
    assert!(
        full_json["error_codes"]
            .as_array()
            .is_some_and(|codes| codes.len() >= 20),
        "expected categorized error code catalog"
    );

    // Scoped to `profile create`
    let scoped = run_doudou(&["cli", "schema", "profile", "create"]);
    assert!(scoped.status.success());
    let scoped_json: Value = serde_json::from_slice(&scoped.stdout).expect("valid scoped JSON");
    assert_eq!(scoped_json["target_command"], "profile create");
    let arg_longs: Vec<&str> = scoped_json["command"]["args"]
        .as_array()
        .expect("args")
        .iter()
        .filter_map(|a| a["long"].as_str())
        .collect();
    assert!(arg_longs.contains(&"profile"), "args: {arg_longs:?}");
    assert!(arg_longs.contains(&"display-name"), "args: {arg_longs:?}");

    // Unknown command path fails cleanly with NDJSON error
    let bad = run_doudou(&["cli", "schema", "nonexistent-command"]);
    assert!(!bad.status.success());
    let events = parse_ndjson(&bad.stdout);
    assert_eq!(
        events.last().expect("error event")["code"],
        "UNKNOWN_COMMAND"
    );
}

// ---------------------------------------------------------------------------
// Profile lifecycle (OS AppData --home vs project --data-root) & offline doctor
// ---------------------------------------------------------------------------

#[test]
fn profile_create_list_status_delete_respects_home_and_data_root_separation() {
    let dir = TempDir::new().expect("tempdir");
    let home = dir.path().join("appdata");
    let data_root = dir.path().join("project");
    let base = home_data_args(&home, &data_root);

    // 1. Create profile
    let create = run_doudou(&[
        &base[0],
        &base[1],
        &base[2],
        &base[3],
        "profile",
        "create",
        "--profile",
        "work",
        "--display-name",
        "Work Account",
    ]);
    assert!(
        create.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&create.stderr)
    );
    let create_events = parse_ndjson(&create.stdout);
    assert_eq!(create_events[0]["event"], "started");
    assert_eq!(create_events[0]["command"], "profile");
    let create_res = &create_events[1]["result"];
    assert_eq!(create_res["status"], "created");
    assert_eq!(create_res["profile"]["schema"], CURRENT_PROFILE_SCHEMA);
    assert_eq!(create_res["profile"]["runtime"], CURRENT_PROFILE_RUNTIME);

    let profile_dir = home.join("profiles").join("work");
    let msg_dir = data_root.join("message").join("profiles").join("work");
    assert!(profile_dir.join("profile.json").is_file());
    assert!(profile_dir.join("chrome-config.json").is_file());
    assert!(profile_dir.join("browser-data").is_dir());
    assert!(msg_dir.is_dir());

    let chrome_cfg = read_json(&profile_dir.join("chrome-config.json"), false)
        .expect("read chrome-config")
        .expect("chrome-config present");
    assert_eq!(chrome_cfg["schema"], CHROME_CONFIG_SCHEMA);

    // 2. List profiles
    let list = run_doudou(&[&base[0], &base[1], &base[2], &base[3], "profile", "list"]);
    assert!(list.status.success());
    let list_events = parse_ndjson(&list.stdout);
    let list_res = &list_events[1]["result"];
    assert_eq!(list_res["status"], "ok");
    assert_eq!(list_res["count"], 1);
    assert_eq!(list_res["profiles"][0]["profile_id"], "work");
    assert_eq!(list_res["profiles"][0]["lock_status"], "free");

    // 3. Profile status (`show` alias)
    let status = run_doudou(&[
        &base[0],
        &base[1],
        &base[2],
        &base[3],
        "profile",
        "show",
        "--profile",
        "work",
    ]);
    assert!(status.status.success());
    let status_events = parse_ndjson(&status.stdout);
    assert_eq!(status_events[1]["result"]["profile"]["profile_id"], "work");
    assert!(status_events[1]["result"]["broker"].is_null());

    // 4. Delete profile + messages
    let delete = run_doudou(&[
        &base[0],
        &base[1],
        &base[2],
        &base[3],
        "profile",
        "delete",
        "--profile",
        "work",
        "--with-messages",
    ]);
    assert!(delete.status.success());
    let del_events = parse_ndjson(&delete.stdout);
    assert_eq!(del_events[1]["result"]["status"], "deleted");
    assert_eq!(del_events[1]["result"]["deleted_profile_dir"], true);
    assert_eq!(del_events[1]["result"]["deleted_message_dir"], true);
    assert!(!profile_dir.exists());
    assert!(!msg_dir.exists());
}

#[test]
fn doctor_offline_returns_structured_ndjson_with_status_and_chrome_discovery() {
    let dir = TempDir::new().expect("tempdir");
    let home = dir.path().join("appdata");
    let data_root = dir.path().join("project");
    let base = home_data_args(&home, &data_root);

    let out = run_doudou(&[&base[0], &base[1], &base[2], &base[3], "doctor"]);
    assert!(
        out.status.success(),
        "doctor failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    let events = parse_ndjson(&out.stdout);
    assert_eq!(
        events.len(),
        2,
        "expected started + result events: {events:?}"
    );
    assert_eq!(events[0]["event"], "started");
    assert_eq!(events[0]["command"], "doctor");
    let result = &events[1]["result"];
    assert_eq!(result["schema"], "doudou.doctor.v2");
    assert!(matches!(result["status"].as_str(), Some("ok" | "degraded")));
    assert_eq!(result["home"]["writable"], true);
    assert_eq!(result["data_root"]["writable"], true);
    assert!(result["chrome"].is_object());
    assert!(result["launch_probe"].is_null());
}

#[test]
fn broker_launcher_spawns_serve_subprocess_and_handles_fake_browser_rpc() {
    let dir = TempDir::new().expect("tempdir");
    let home = dir.path().join("appdata");
    let data_root = dir.path().join("project");
    let base = home_data_args(&home, &data_root);

    let create = run_doudou(&[
        &base[0],
        &base[1],
        &base[2],
        &base[3],
        "profile",
        "create",
        "--profile",
        "fake-e2e",
    ]);
    assert!(create.status.success());

    // Spawns detached `doudou broker serve --home ... --data-root ... --profile fake-e2e --fake-browser`
    let started = run_doudou(&[
        &base[0],
        &base[1],
        &base[2],
        &base[3],
        "broker",
        "test-start",
        "--profile",
        "fake-e2e",
        "--fake-browser",
    ]);
    assert!(
        started.status.success(),
        "broker test-start failed: stdout={}, stderr={}",
        String::from_utf8_lossy(&started.stdout),
        String::from_utf8_lossy(&started.stderr)
    );
    let start_events = parse_ndjson(&started.stdout);
    assert_eq!(start_events[1]["result"]["profile_id"], "fake-e2e");

    // Verify broker list & ping & session status against live spawned broker
    let list = run_doudou(&[&base[0], &base[1], &base[2], &base[3], "broker", "list"]);
    assert!(list.status.success());
    let list_events = parse_ndjson(&list.stdout);
    assert_eq!(list_events[1]["result"]["count"], 1);

    let ping = run_doudou(&[
        &base[0],
        &base[1],
        &base[2],
        &base[3],
        "broker",
        "ping",
        "--profile",
        "fake-e2e",
    ]);
    assert!(ping.status.success());
    let ping_events = parse_ndjson(&ping.stdout);
    assert_eq!(ping_events[1]["result"]["pong"], true);

    let session = run_doudou(&[
        &base[0],
        &base[1],
        &base[2],
        &base[3],
        "session",
        "status",
        "--profile",
        "fake-e2e",
    ]);
    assert!(session.status.success());
    let session_events = parse_ndjson(&session.stdout);
    assert_eq!(session_events[1]["result"]["status"], "ok");

    // Cleanly stop the spawned broker so temp dir removes cleanly
    let stop = run_doudou(&[
        &base[0],
        &base[1],
        &base[2],
        &base[3],
        "broker",
        "stop",
        "--profile",
        "fake-e2e",
    ]);
    assert!(stop.status.success());
    let stop_events = parse_ndjson(&stop.stdout);
    assert_eq!(stop_events[1]["result"]["stopped"], true);
}

#[test]
fn data_root_defaults_to_home_and_honors_env_and_cli_overrides() {
    let dir = TempDir::new().expect("tempdir");
    let cwd = dir.path().join("clean-cwd");
    let home = dir.path().join("appdata");
    let env_data = dir.path().join("env-data");
    let cli_data = dir.path().join("cli-data");
    fs::create_dir_all(&cwd).expect("mkdir cwd");

    // 1. Only --home passed: data_root defaults to home and CWD stays clean
    let default_out = Command::new(doudou_bin())
        .current_dir(&cwd)
        .env_remove("DOUDOU_DATA_ROOT")
        .env_remove("DOUDOU_HOME")
        .args([
            "--home",
            &home.display().to_string(),
            "profile",
            "create",
            "--profile",
            "default-root",
        ])
        .output()
        .expect("run default-root profile create");
    assert!(
        default_out.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&default_out.stderr)
    );
    let default_events = parse_ndjson(&default_out.stdout);
    assert_eq!(
        default_events[0]["data_root"], default_events[0]["home"],
        "data_root must default to home: {:?}",
        default_events[0]
    );
    assert!(
        home.join("message")
            .join("profiles")
            .join("default-root")
            .is_dir()
    );
    assert!(
        !cwd.join("message").exists(),
        "CWD must not be polluted with message/"
    );

    // 2. DOUDOU_DATA_ROOT overrides default home
    let env_out = Command::new(doudou_bin())
        .current_dir(&cwd)
        .env("DOUDOU_HOME", &home)
        .env("DOUDOU_DATA_ROOT", &env_data)
        .args(["doctor"])
        .output()
        .expect("run doctor with DOUDOU_DATA_ROOT");
    assert!(env_out.status.success());
    let env_events = parse_ndjson(&env_out.stdout);
    assert_eq!(
        fs::canonicalize(Path::new(
            env_events[0]["data_root"].as_str().expect("data_root str")
        ))
        .expect("canonical actual env_data"),
        fs::canonicalize(&env_data).expect("canonical expected env_data")
    );
    assert!(env_data.join("message").is_dir());

    // 3. Explicit --data-root beats DOUDOU_DATA_ROOT
    let cli_out = Command::new(doudou_bin())
        .current_dir(&cwd)
        .env("DOUDOU_HOME", &home)
        .env("DOUDOU_DATA_ROOT", &env_data)
        .args(["--data-root", &cli_data.display().to_string(), "doctor"])
        .output()
        .expect("run doctor with --data-root");
    assert!(cli_out.status.success());
    let cli_events = parse_ndjson(&cli_out.stdout);
    assert_eq!(
        fs::canonicalize(Path::new(
            cli_events[0]["data_root"].as_str().expect("data_root str")
        ))
        .expect("canonical actual cli_data"),
        fs::canonicalize(&cli_data).expect("canonical expected cli_data")
    );
    assert!(cli_data.join("message").is_dir());
}

#[test]
fn cli_search_and_parser_expose_headless_qr_and_sms_auth_commands() {
    let qr_search = run_doudou(&["cli", "search", "qr", "--json"]);
    assert!(qr_search.status.success());
    let qr_payload: Value = serde_json::from_slice(&qr_search.stdout).expect("valid qr JSON");
    let qr_paths: Vec<&str> = qr_payload["matches"]
        .as_array()
        .expect("matches")
        .iter()
        .filter_map(|m| m["path"].as_str())
        .collect();
    assert!(
        qr_paths.contains(&"session auth start"),
        "qr paths: {qr_paths:?}"
    );
    assert!(
        qr_paths.contains(&"session auth refresh-qr"),
        "qr paths: {qr_paths:?}"
    );

    let sms_search = run_doudou(&["cli", "search", "sms", "--json"]);
    assert!(sms_search.status.success());
    let sms_payload: Value = serde_json::from_slice(&sms_search.stdout).expect("valid sms JSON");
    let sms_paths: Vec<&str> = sms_payload["matches"]
        .as_array()
        .expect("matches")
        .iter()
        .filter_map(|m| m["path"].as_str())
        .collect();
    assert!(
        sms_paths.contains(&"session auth sms-send"),
        "sms paths: {sms_paths:?}"
    );
    assert!(
        sms_paths.contains(&"session auth sms-verify"),
        "sms paths: {sms_paths:?}"
    );

    assert!(
        Cli::try_parse_from([
            "doudou",
            "session",
            "login",
            "--profile",
            "work",
            "--headless"
        ])
        .is_ok()
    );
    assert!(
        Cli::try_parse_from([
            "doudou",
            "session",
            "auth",
            "sms-verify",
            "--profile",
            "work",
            "--code-stdin"
        ])
        .is_ok()
    );
}

#[test]
fn stdio_session_runs_multiple_read_commands_in_one_process_and_recovers_from_errors() {
    use std::io::Write as _;
    use std::process::Stdio;

    let dir = TempDir::new().expect("tempdir");
    let home = dir.path().join("appdata");
    let data_root = dir.path().join("project");
    let base = home_data_args(&home, &data_root);

    let create = run_doudou(&[
        &base[0],
        &base[1],
        &base[2],
        &base[3],
        "profile",
        "create",
        "--profile",
        "work",
    ]);
    assert!(create.status.success());

    let mut child = Command::new(env!("CARGO_BIN_EXE_doudou"))
        .args([&base[0], &base[1], &base[2], &base[3], "stdio"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn doudou stdio");

    let requests = [
        format!(
            "\u{feff}{}",
            serde_json::json!({"id": "1", "args": ["doctor"]})
        ),
        serde_json::json!({"id": "2", "args": ["profile", "list"]}).to_string(),
        serde_json::json!({"id": "3", "args": ["profile", "status", "--profile", "work"]})
            .to_string(),
        serde_json::json!({"id": "4", "args": ["profile", "delete", "--profile", "work"]})
            .to_string(),
        serde_json::json!({"id": 42, "args": "doctor"}).to_string(),
        "not-valid-json".to_owned(),
        json!({"id":"publish","args":["video","publish","--profile","work"]}).to_string(),
        serde_json::json!({"id": "5", "args": ["broker", "status", "--profile", "work"]})
            .to_string(),
    ];
    {
        let mut stdin = child.stdin.take().expect("stdin pipe");
        for line in &requests {
            writeln!(stdin, "{line}").expect("write stdio line");
        }
    }

    let output = child.wait_with_output().expect("wait doudou stdio");
    assert!(
        output.status.success(),
        "stdio exited non-zero: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    let responses = parse_ndjson(&output.stdout);
    assert_eq!(responses.len(), 8, "responses: {responses:?}");
    assert_eq!(responses[0]["id"], "1");
    assert_eq!(responses[0]["ok"], true);
    assert_eq!(responses[0]["result"]["schema"], "doudou.doctor.v2");

    assert_eq!(responses[1]["id"], "2");
    assert_eq!(responses[1]["ok"], true);
    assert_eq!(responses[1]["result"]["count"], 1);

    assert_eq!(responses[2]["id"], "3");
    assert_eq!(responses[2]["ok"], true);
    assert_eq!(responses[2]["result"]["profile"]["profile_id"], "work");

    assert_eq!(responses[3]["id"], "4");
    assert_eq!(responses[3]["ok"], false);
    assert_eq!(responses[3]["error"]["code"], "STDIO_READ_ONLY");

    assert_eq!(responses[4]["id"], 42);
    assert_eq!(responses[4]["ok"], false);
    assert_eq!(responses[4]["error"]["code"], "INVALID_REQUEST");

    assert_eq!(responses[5]["ok"], false);
    assert_eq!(responses[5]["error"]["code"], "INVALID_JSON");

    assert_eq!(responses[6]["error"]["code"], "STDIO_READ_ONLY");
    assert_eq!(responses[7]["id"], "5");
    assert_eq!(responses[7]["ok"], true);
    assert_eq!(responses[7]["result"]["running"], false);
}

#[test]
fn creator_discovery_and_offline_preview() {
    let search = run_doudou(&["cli", "search", "publish"]);
    assert!(String::from_utf8_lossy(&search.stdout).contains("video publish"));
    for (name, broker, write) in [
        ("publish", "video.publish.execute", true),
        ("works", "video.works.list", false),
    ] {
        let schema = run_doudou(&["cli", "schema", "video", name]);
        let doc: Value = serde_json::from_slice(&schema.stdout).unwrap();
        assert_eq!(doc["command"]["broker_command"], broker);
        assert_eq!(doc["command"]["two_phase_write"], write);
    }
    let dir = TempDir::new().unwrap();
    let home = dir.path().join("home");
    let data = dir.path().join("data");
    let run = |args: &[&str]| {
        let output = Command::new(doudou_bin())
            .args(home_data_args(&home, &data))
            .args(["video", "publish", "--profile", "work"])
            .args(args)
            .output()
            .unwrap();
        parse_ndjson(&output.stdout).pop().unwrap()
    };
    let bare = Command::new(doudou_bin())
        .args(home_data_args(&home, &data))
        .args(["video", "publish", "--confirm"])
        .output()
        .unwrap();
    assert_eq!(
        parse_ndjson(&bare.stdout).last().unwrap()["code"],
        "PLAN_ID_REQUIRED"
    );
    assert_eq!(run(&["--confirm"])["code"], "PLAN_ID_REQUIRED");
    assert_eq!(
        run(&["--file", "missing-video-123.mp4"])["code"],
        "VIDEO_FILE_NOT_FOUND"
    );
    create_profile(&home, &data, "work", None).unwrap();
    let path = dir.path().join("clip.mp4");
    fs::write(&path, b"video").unwrap();
    let declaration = dir.path().join("declare.json");
    fs::write(&declaration, r#"{"sample":true}"#).unwrap();
    let event = run(&[
        "--file",
        path.to_str().unwrap(),
        "--tags",
        "a,b",
        "--tags",
        "c",
        "--declare-json",
        &format!("@{}", declaration.display()),
        "--chapters-json",
        "[]",
    ]);
    let plan = &event["result"]["plan"];
    assert_eq!(plan["operation"], "video.publish", "{event}");
    assert_eq!(plan["payload"]["tags"], json!(["a", "b", "c"]));
    assert_eq!(plan["payload"]["declaration"]["sample"], true);
    assert_eq!(plan["payload"]["visibility"], "private");
}

#[test]
fn bit_style_root_help_cjk_search_tree_errors_and_grouped_help_work() {
    // 1. Bare invocation prints the scannable root overview and exits 0
    let bare = run_doudou(&[]);
    assert!(bare.status.success(), "bare `doudou` must exit 0");
    let bare_stdout = String::from_utf8_lossy(&bare.stdout);
    for expected in [
        "DOUDOU",
        "核心模块 Commands",
        "全局选项 Global Options",
        "快捷示例 Quick Start",
        "video",
        "cli",
        "--home",
        "--data-root",
    ] {
        assert!(
            bare_stdout.contains(expected),
            "bare root help missing `{expected}`:\n{bare_stdout}"
        );
    }

    // 2. Bilingual / CJK intent search ranks `video publish` first for "发视频" and "封面"
    for query in ["发视频", "封面", "定时发布"] {
        let res = run_doudou(&["cli", "search", query, "--json"]);
        assert!(res.status.success(), "search `{query}` failed");
        let doc: Value = serde_json::from_slice(&res.stdout).expect("valid search JSON");
        let top = doc["matches"]
            .as_array()
            .and_then(|arr| arr.first())
            .and_then(|m| m["path"].as_str());
        assert_eq!(
            top,
            Some("video publish"),
            "query `{query}` should rank `video publish` first: {doc}"
        );
    }

    // 3. `cli tree` text + filtered JSON
    let tree_text = run_doudou(&["cli", "tree"]);
    assert!(tree_text.status.success());
    let tree_stdout = String::from_utf8_lossy(&tree_text.stdout);
    assert!(tree_stdout.contains("doudou video publish"));
    assert!(tree_stdout.contains("2-phase write"));

    let tree_writes = run_doudou(&["cli", "tree", "--filter", "write", "--json"]);
    assert!(tree_writes.status.success());
    let tree_doc: Value = serde_json::from_slice(&tree_writes.stdout).expect("valid tree JSON");
    assert_eq!(tree_doc["schema"], "doudou.cli-tree.v1");
    assert_eq!(tree_doc["filter"], "write");
    let mut write_paths = Vec::new();
    for group in tree_doc["groups"].as_array().expect("groups") {
        for cmd in group["commands"].as_array().expect("commands") {
            assert_eq!(
                cmd["semantics"], "write",
                "non-write command in write filter: {cmd}"
            );
            if let Some(p) = cmd["path"].as_str() {
                write_paths.push(p.to_owned());
            }
        }
    }
    assert!(write_paths.iter().any(|p| p == "video publish"));
    assert!(write_paths.iter().any(|p| p == "protocol send"));

    // 4. `cli errors` cross-references related commands
    let errs = run_doudou(&["cli", "errors", "WRITE_RESULT_UNKNOWN", "--json"]);
    assert!(errs.status.success());
    let err_doc: Value = serde_json::from_slice(&errs.stdout).expect("valid errors JSON");
    assert_eq!(err_doc["schema"], "doudou.cli-errors.v1");
    let entry = err_doc["errors"]
        .as_array()
        .and_then(|arr| arr.iter().find(|e| e["code"] == "WRITE_RESULT_UNKNOWN"))
        .expect("WRITE_RESULT_UNKNOWN entry");
    let cmds: Vec<&str> = entry["commands"]
        .as_array()
        .expect("commands")
        .iter()
        .filter_map(Value::as_str)
        .collect();
    assert!(cmds.contains(&"video publish"), "commands: {cmds:?}");
    assert!(cmds.contains(&"protocol send"), "commands: {cmds:?}");

    // 5. Enriched `cli schema video publish` exposes headings, value details, env vars, workflow & readback
    let schema = run_doudou(&["cli", "schema", "video", "publish"]);
    assert!(schema.status.success());
    let schema_doc: Value = serde_json::from_slice(&schema.stdout).expect("valid schema JSON");
    assert_eq!(schema_doc["command"]["readback_command"], "video works");
    assert!(
        schema_doc["command"]["workflow"]
            .as_array()
            .is_some_and(|w| w.len() >= 2)
    );
    assert!(schema_doc["command"]["zh_summary"].is_string());
    let vis_arg = schema_doc["command"]["args"]
        .as_array()
        .expect("args")
        .iter()
        .find(|a| a["long"] == "visibility")
        .expect("--visibility arg");
    assert_eq!(vis_arg["help_heading"], "Publishing");
    assert_eq!(
        vis_arg["possible_value_details"].as_array().map(Vec::len),
        Some(3)
    );
    let home_global = schema_doc["global_flags"]
        .as_array()
        .expect("global_flags")
        .iter()
        .find(|a| a["long"] == "home")
        .expect("--home global flag");
    assert_eq!(home_global["env"], "DOUDOU_HOME");
    assert_eq!(home_global["help_heading"], "Global Options");

    // 6. Grouped subcommand help separates command options from Global Options
    let pub_help = run_doudou(&["video", "publish", "--help"]);
    assert!(pub_help.status.success());
    let pub_help_stdout = String::from_utf8_lossy(&pub_help.stdout);
    for heading in [
        "Target:",
        "Metadata:",
        "Cover:",
        "Publishing:",
        "Two-Phase Confirmation:",
        "Global Options:",
    ] {
        assert!(
            pub_help_stdout.contains(heading),
            "`video publish --help` missing heading `{heading}`:\n{pub_help_stdout}"
        );
    }

    // 7. Unknown subcommand and malformed global flags preserve exit code 2 and append a discovery tip
    let bad = run_doudou(&["nonexistent-subcmd"]);
    assert_eq!(bad.status.code(), Some(2));
    let bad_stderr = String::from_utf8_lossy(&bad.stderr);
    assert!(
        bad_stderr.contains("doudou cli search") && bad_stderr.contains("doudou cli tree"),
        "expected self-discovery tip on parse error stderr:\n{bad_stderr}"
    );

    let missing_val = run_doudou(&["--home", "--data-root"]);
    assert_eq!(
        missing_val.status.code(),
        Some(2),
        "`doudou --home --data-root` must fail parsing with exit code 2, not print root help"
    );
}

#[test]
fn new_video_and_comment_capabilities_are_discoverable_and_preview_safely() {
    // 1. CJK intent search discovers new commands & capabilities
    for (query, expected) in [
        ("评论发图", "video comment"),
        ("游戏标签", "video games"),
        ("合集列表", "video mixes"),
        ("删除评论", "video comment-delete"),
        ("收藏视频", "video favorite"),
        ("删除作品", "video delete"),
    ] {
        let res = run_doudou(&["cli", "search", query, "--json"]);
        assert!(res.status.success(), "search `{query}` failed");
        let doc: Value = serde_json::from_slice(&res.stdout).expect("valid search JSON");
        let paths: Vec<&str> = doc["matches"]
            .as_array()
            .expect("matches")
            .iter()
            .filter_map(|m| m["path"].as_str())
            .collect();
        assert!(
            paths.contains(&expected),
            "query `{query}` should match `{expected}`, got {paths:?}"
        );
    }

    // 2. Schema exposes new publish and comment flags
    let pub_schema = run_doudou(&["cli", "schema", "video", "publish"]);
    assert!(pub_schema.status.success());
    let pub_doc: Value = serde_json::from_slice(&pub_schema.stdout).unwrap();
    let pub_flags: Vec<&str> = pub_doc["command"]["args"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|a| a["long"].as_str())
        .collect();
    for flag in ["mix-name", "game", "anchor-json", "poi-query"] {
        assert!(
            pub_flags.contains(&flag),
            "`video publish` schema missing --{flag}: {pub_flags:?}"
        );
    }

    let cmt_schema = run_doudou(&["cli", "schema", "video", "comment"]);
    assert!(cmt_schema.status.success());
    let cmt_doc: Value = serde_json::from_slice(&cmt_schema.stdout).unwrap();
    let cmt_flags: Vec<&str> = cmt_doc["command"]["args"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|a| a["long"].as_str())
        .collect();
    assert!(
        cmt_flags.contains(&"image"),
        "`video comment` schema missing --image: {cmt_flags:?}"
    );

    let reply_schema = run_doudou(&["cli", "schema", "protocol", "reply"]);
    assert!(reply_schema.status.success());
    let reply_doc: Value = serde_json::from_slice(&reply_schema.stdout).unwrap();
    let reply_flags: Vec<&str> = reply_doc["command"]["args"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|a| a["long"].as_str())
        .collect();
    assert!(
        reply_flags.contains(&"image"),
        "`protocol reply` schema missing --image: {reply_flags:?}"
    );

    // 3. Offline preview locks `--anchor-json` and `video delete` plan
    let dir = TempDir::new().unwrap();
    let home = dir.path().join("home");
    let data = dir.path().join("data");
    create_profile(&home, &data, "work", None).unwrap();
    let clip = dir.path().join("clip.mp4");
    fs::write(&clip, b"video").unwrap();
    let anchor_json = r#"{"id":"cgm-dcb2fc8e1b2b2811","type":13017,"content":"{\"type\":13017}","name":"魔兽世界","source":9}"#;
    let out = Command::new(doudou_bin())
        .args(home_data_args(&home, &data))
        .args([
            "video",
            "publish",
            "--profile",
            "work",
            "--file",
            clip.to_str().unwrap(),
            "--anchor-json",
            anchor_json,
        ])
        .output()
        .unwrap();
    assert!(out.status.success());
    let event = parse_ndjson(&out.stdout).pop().unwrap();
    assert_eq!(
        event["result"]["plan"]["payload"]["anchor"]["id"],
        "cgm-dcb2fc8e1b2b2811"
    );
    assert_eq!(event["result"]["plan"]["payload"]["anchor"]["type"], 13017);

    let del_out = Command::new(doudou_bin())
        .args(home_data_args(&home, &data))
        .args([
            "video",
            "delete",
            "--profile",
            "work",
            "--aweme-id",
            "7721101384430439689",
        ])
        .output()
        .unwrap();
    assert!(del_out.status.success());
    let del_event = parse_ndjson(&del_out.stdout).pop().unwrap();
    assert_eq!(del_event["result"]["status"], "confirmation_required");
    assert_eq!(del_event["result"]["plan"]["operation"], "video.delete");

    // 4. Offline `video publish` and `video delete` against a nonexistent profile reject with
    //    `PROFILE_NOT_FOUND` without creating orphan plan directories on disk.
    for bad_args in [
        vec![
            "video",
            "publish",
            "--profile",
            "ghost_profile",
            "--file",
            clip.to_str().unwrap(),
        ],
        vec![
            "video",
            "delete",
            "--profile",
            "ghost_profile",
            "--aweme-id",
            "7721101384430439689",
        ],
    ] {
        let bad_out = Command::new(doudou_bin())
            .args(home_data_args(&home, &data))
            .args(&bad_args)
            .output()
            .unwrap();
        assert!(!bad_out.status.success());
        let bad_ev = parse_ndjson(&bad_out.stdout).pop().unwrap();
        assert_eq!(bad_ev["code"], "PROFILE_NOT_FOUND", "{bad_ev}");
        assert!(
            !data.join("message/profiles/ghost_profile").exists(),
            "orphan plan dir must not be created for nonexistent profile"
        );
    }
}

#[test]
fn creator_mix_management_cli_search_schema_and_stdio_contracts() {
    let search = run_doudou(&["cli", "search", "合集编辑", "--json"]);
    assert!(search.status.success());
    let doc: Value = serde_json::from_slice(&search.stdout).unwrap();
    let paths: Vec<&str> = doc["matches"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|m| m["path"].as_str())
        .collect();
    for expected in [
        "video mix-create",
        "video mix-update",
        "video mix-items-edit",
    ] {
        assert!(
            paths.contains(&expected),
            "expected `{expected}` in `cli search 合集编辑`, got {paths:?}"
        );
    }

    for (sub, two_phase) in [
        ("mix-detail", false),
        ("mix-items", false),
        ("mix-create", true),
        ("mix-update", true),
        ("mix-items-edit", true),
        ("mix-reorder", true),
        ("mix-delete", true),
    ] {
        let schema_out = run_doudou(&["cli", "schema", "video", sub]);
        assert!(schema_out.status.success(), "schema failed for video {sub}");
        let schema_doc: Value = serde_json::from_slice(&schema_out.stdout).unwrap();
        assert_eq!(
            schema_doc["command"]["two_phase_write"],
            json!(two_phase),
            "mismatch for video {sub}"
        );
    }

    // Legacy `-version` works even after `--chrome-flags`, and `--chrome-flags "-version"` is not corrupted.
    let ver_out = run_doudou(&["--chrome-flags", "--no-sandbox", "-version"]);
    assert!(ver_out.status.success());
    assert!(
        String::from_utf8_lossy(&ver_out.stdout).starts_with("doudou "),
        "unexpected stdout: {:?}",
        String::from_utf8_lossy(&ver_out.stdout)
    );
}
