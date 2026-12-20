//! Persistent read-only NDJSON stdio session (`doudou stdio`) for multi-command agents.
//!
//! Allows an agent or script to launch `doudou` once and execute multiple read-only
//! commands over stdin/stdout without paying per-command OS process creation overhead.

use std::io::{BufRead as _, Write as _};
use std::path::{Path, PathBuf};

use clap::Parser as _;
use doudou_core::{DoudouError, doudou_home, resolve_data_root};
use serde::Deserialize;
use serde_json::{Value, json};

use crate::args::{
    BrokerCommand, ChatCommand, Cli, CliMetaCommand, Commands, ProfileCommand, SessionAuthCommand,
    SessionCommand, VideoCommand,
};
use crate::dispatch::{command_name, dispatch_with_options};
use crate::introspect::{build_schema, build_tree, query_errors, search_cli};

/// Single NDJSON request line consumed by `doudou stdio`.
#[derive(Debug, Deserialize)]
pub struct StdioRequest {
    /// Caller-supplied correlation identifier echoed verbatim in the response line.
    #[serde(default)]
    pub id: Value,
    /// CLI arguments as would follow `doudou` (e.g. `["doctor"]` or `["profile", "status", "--profile", "work"]`).
    pub args: Vec<String>,
    /// Optional per-request `--home` override (overridden by `--home` inside `args`).
    #[serde(default)]
    pub home: Option<PathBuf>,
    /// Optional per-request `--data-root` override (overridden by `--data-root` inside `args`).
    #[serde(default)]
    pub data_root: Option<PathBuf>,
}

/// Return `true` when `command` is a read-only / local inspection command permitted in `doudou stdio`.
pub const fn is_stdio_read_only(command: &Commands) -> bool {
    match command {
        Commands::Doctor(_)
        | Commands::Conversations { .. }
        | Commands::Messages { .. }
        | Commands::Identity { .. }
        | Commands::Videos { .. }
        | Commands::PageDoctor(_)
        | Commands::Cli { .. } => true,
        Commands::Profile { command } => {
            matches!(
                command,
                ProfileCommand::List | ProfileCommand::Status { .. }
            )
        }
        Commands::Broker { command } => matches!(
            command,
            BrokerCommand::List | BrokerCommand::Status { .. } | BrokerCommand::Ping { .. }
        ),
        Commands::Session { command } => matches!(
            command,
            SessionCommand::Status { .. }
                | SessionCommand::Auth {
                    command: SessionAuthCommand::Status { .. }
                }
        ),
        Commands::Video { command } => matches!(
            command,
            VideoCommand::Collect(_)
                | VideoCommand::Works(_)
                | VideoCommand::Mixes(_)
                | VideoCommand::Games(_)
                | VideoCommand::Pois(_)
                | VideoCommand::Tags(_)
                | VideoCommand::ItemInfo(_)
                | VideoCommand::Comments(_)
        ),
        Commands::Chat { command } => matches!(command, ChatCommand::Diagnose(_)),
        Commands::Protocol { .. } | Commands::Stdio => false,
    }
}

fn error_response(id: &Value, command: Option<&str>, err: &DoudouError) -> Value {
    let mut error_obj = json!({
        "code": err.code,
        "message": err.message,
    });
    if let Some(details) = err.details.as_ref().filter(|v| !v.is_null())
        && let Some(map) = error_obj.as_object_mut()
    {
        map.insert("details".to_owned(), details.clone());
    }
    let mut envelope = json!({
        "id": id,
        "ok": false,
        "exit_code": err.exit_code,
        "error": error_obj,
    });
    if let Some(cmd) = command
        && let Some(map) = envelope.as_object_mut()
    {
        map.insert("command".to_owned(), json!(cmd));
    }
    envelope
}

/// Execute a single parsed [`StdioRequest`] and return its NDJSON response object.
pub async fn execute_stdio_request(
    req: StdioRequest,
    default_home: Option<&Path>,
    default_data_root: Option<&Path>,
) -> Value {
    let id = req.id;
    let argv = crate::normalize_cli_args(std::iter::once("doudou".to_owned()).chain(req.args));
    let parsed = match Cli::try_parse_from(argv) {
        Ok(cli) => cli,
        Err(err) => {
            if matches!(
                err.kind(),
                clap::error::ErrorKind::DisplayHelp | clap::error::ErrorKind::DisplayVersion
            ) {
                return json!({
                    "id": id,
                    "ok": true,
                    "exit_code": 0,
                    "result": {
                        "output": err.to_string(),
                    },
                });
            }
            let mut doudou_err = DoudouError::new("INVALID_ARGUMENTS", err.to_string());
            doudou_err.exit_code = 2;
            return error_response(&id, None, &doudou_err);
        }
    };

    let cmd_name = command_name(&parsed.command);
    if !is_stdio_read_only(&parsed.command) {
        let err = DoudouError::new(
            "STDIO_READ_ONLY",
            format!(
                "Command `{cmd_name}` is not permitted in persistent `doudou stdio` mode; invoke write or lifecycle commands directly."
            ),
        );
        return error_response(&id, Some(cmd_name), &err);
    }

    if let Commands::Cli { command } = &parsed.command {
        return match command {
            CliMetaCommand::Search { query, limit, .. } => {
                let response = search_cli(&query.join(" "), *limit);
                match serde_json::to_value(response) {
                    Ok(result) => json!({
                        "id": id,
                        "ok": true,
                        "command": cmd_name,
                        "exit_code": 0,
                        "result": result,
                    }),
                    Err(err) => {
                        let doudou_err = DoudouError::new(
                            "JSON_SERIALIZE_ERROR",
                            format!("Failed serializing search output: {err}"),
                        );
                        error_response(&id, Some(cmd_name), &doudou_err)
                    }
                }
            }
            CliMetaCommand::Schema { command } => match build_schema(command) {
                Ok(result) => json!({
                    "id": id,
                    "ok": true,
                    "command": cmd_name,
                    "exit_code": 0,
                    "result": result,
                }),
                Err(err) => error_response(&id, Some(cmd_name), &err),
            },
            CliMetaCommand::Tree { filter, .. } => {
                let tree = build_tree(*filter);
                match serde_json::to_value(tree) {
                    Ok(result) => json!({
                        "id": id,
                        "ok": true,
                        "command": cmd_name,
                        "exit_code": 0,
                        "result": result,
                    }),
                    Err(err) => {
                        let doudou_err = DoudouError::new(
                            "JSON_SERIALIZE_ERROR",
                            format!("Failed serializing CLI tree: {err}"),
                        );
                        error_response(&id, Some(cmd_name), &doudou_err)
                    }
                }
            }
            CliMetaCommand::Errors {
                query, category, ..
            } => {
                let joined = query.join(" ");
                let resp = query_errors(
                    (!joined.trim().is_empty()).then_some(joined.as_str()),
                    category.as_deref(),
                );
                match serde_json::to_value(resp) {
                    Ok(result) => json!({
                        "id": id,
                        "ok": true,
                        "command": cmd_name,
                        "exit_code": 0,
                        "result": result,
                    }),
                    Err(err) => {
                        let doudou_err = DoudouError::new(
                            "JSON_SERIALIZE_ERROR",
                            format!("Failed serializing error catalog: {err}"),
                        );
                        error_response(&id, Some(cmd_name), &doudou_err)
                    }
                }
            }
        };
    }

    let home_override = parsed
        .home
        .as_deref()
        .or(req.home.as_deref())
        .or(default_home);
    let data_root_override = parsed
        .data_root
        .as_deref()
        .or(req.data_root.as_deref())
        .or(default_data_root);
    let home = doudou_home(home_override);
    let data_root = resolve_data_root(data_root_override, &home);

    match dispatch_with_options(
        &parsed.command,
        &home,
        &data_root,
        parsed.chrome_flags.as_deref(),
    )
    .await
    {
        Ok(result) => {
            let failed = result.get("status").and_then(Value::as_str) == Some("failed");
            json!({
                "id": id,
                "ok": true,
                "command": cmd_name,
                "exit_code": i32::from(failed),
                "result": result,
            })
        }
        Err(err) => error_response(&id, Some(cmd_name), &err),
    }
}

/// Run the persistent stdin/stdout NDJSON read-only session until stdin reaches EOF.
pub async fn run_stdio_session(
    default_home: Option<&Path>,
    default_data_root: Option<&Path>,
) -> i32 {
    let stdin = std::io::stdin();
    let stdout = std::io::stdout();
    let mut reader = stdin.lock();
    let mut writer = stdout.lock();
    let mut line = String::new();

    loop {
        line.clear();
        match reader.read_line(&mut line) {
            Ok(0) => return 0,
            Ok(_) => {}
            Err(err) => {
                let doudou_err =
                    DoudouError::new("IO_ERROR", format!("Failed reading stdio request: {err}"));
                let resp = error_response(&Value::Null, None, &doudou_err);
                if let Ok(encoded) = serde_json::to_string(&resp) {
                    let _ = writeln!(writer, "{encoded}");
                    let _ = writer.flush();
                }
                return doudou_err.exit_code;
            }
        }

        let trimmed = line.trim_start_matches('\u{feff}').trim();
        if trimmed.is_empty() {
            continue;
        }

        let response = match serde_json::from_str::<Value>(trimmed) {
            Ok(raw) => {
                let preserved_id = raw.get("id").cloned().unwrap_or(Value::Null);
                match serde_json::from_value::<StdioRequest>(raw) {
                    Ok(req) => execute_stdio_request(req, default_home, default_data_root).await,
                    Err(err) => {
                        let mut doudou_err = DoudouError::new(
                            "INVALID_REQUEST",
                            format!("Invalid stdio request schema: {err}"),
                        );
                        doudou_err.exit_code = 2;
                        error_response(&preserved_id, None, &doudou_err)
                    }
                }
            }
            Err(err) => {
                let mut doudou_err = DoudouError::new(
                    "INVALID_JSON",
                    format!("Failed parsing stdio NDJSON request: {err}"),
                );
                doudou_err.exit_code = 2;
                error_response(&Value::Null, None, &doudou_err)
            }
        };

        let encoded = match serde_json::to_string(&response) {
            Ok(s) => s,
            Err(err) => {
                let doudou_err = DoudouError::new(
                    "JSON_SERIALIZE_ERROR",
                    format!("Failed serializing stdio response: {err}"),
                );
                serde_json::to_string(&error_response(&Value::Null, None, &doudou_err))
                    .unwrap_or_else(|_| {
                        r#"{"id":null,"ok":false,"exit_code":1,"error":{"code":"JSON_SERIALIZE_ERROR","message":"serialization failed"}}"#
                            .to_owned()
                    })
            }
        };

        if writeln!(writer, "{encoded}").is_err() || writer.flush().is_err() {
            return 0;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use doudou_storage::create_profile;
    use tempfile::tempdir;

    #[tokio::test]
    async fn stdio_executes_read_only_commands_and_blocks_writes() {
        let dir = tempdir().expect("tempdir");
        let home = dir.path().join("home");
        let data_root = dir.path().join("data");
        let _ = create_profile(&home, &data_root, "work", Some("Work")).expect("profile");

        let ok_resp = execute_stdio_request(
            StdioRequest {
                id: json!("req-1"),
                args: vec!["profile".to_owned(), "list".to_owned()],
                home: None,
                data_root: None,
            },
            Some(&home),
            Some(&data_root),
        )
        .await;
        assert_eq!(ok_resp["id"], json!("req-1"));
        assert_eq!(ok_resp["ok"], json!(true));
        assert_eq!(ok_resp["exit_code"], json!(0));
        assert_eq!(ok_resp["result"]["count"], json!(1));

        let blocked = execute_stdio_request(
            StdioRequest {
                id: json!("req-2"),
                args: vec![
                    "profile".to_owned(),
                    "delete".to_owned(),
                    "--profile".to_owned(),
                    "work".to_owned(),
                ],
                home: None,
                data_root: None,
            },
            Some(&home),
            Some(&data_root),
        )
        .await;
        assert_eq!(blocked["id"], json!("req-2"));
        assert_eq!(blocked["ok"], json!(false));
        assert_eq!(blocked["error"]["code"], json!("STDIO_READ_ONLY"));

        let schema_resp = execute_stdio_request(
            StdioRequest {
                id: json!(3),
                args: vec!["cli".to_owned(), "search".to_owned(), "stdio".to_owned()],
                home: None,
                data_root: None,
            },
            Some(&home),
            Some(&data_root),
        )
        .await;
        assert_eq!(schema_resp["ok"], json!(true));
        assert!(schema_resp["result"]["total_matches"].as_u64().unwrap_or(0) >= 1);

        let version_resp = execute_stdio_request(
            StdioRequest {
                id: json!("ver"),
                args: vec!["--version".to_owned()],
                home: None,
                data_root: None,
            },
            Some(&home),
            Some(&data_root),
        )
        .await;
        assert_eq!(version_resp["id"], json!("ver"));
        assert_eq!(version_resp["ok"], json!(true));
        assert_eq!(version_resp["exit_code"], json!(0));
        assert!(
            version_resp["result"]["output"]
                .as_str()
                .unwrap_or("")
                .starts_with("doudou ")
        );

        let diagnose_cli = Cli::try_parse_from(["doudou", "chat", "diagnose", "--profile", "work"])
            .expect("parse chat diagnose");
        assert!(is_stdio_read_only(&diagnose_cli.command));

        let legacy_ver_resp = execute_stdio_request(
            StdioRequest {
                id: json!("ver-legacy"),
                args: vec!["--home".to_owned(), ".".to_owned(), "-version".to_owned()],
                home: None,
                data_root: None,
            },
            Some(&home),
            Some(&data_root),
        )
        .await;
        assert_eq!(legacy_ver_resp["ok"], json!(true));
        assert_eq!(legacy_ver_resp["exit_code"], json!(0));
        assert!(
            legacy_ver_resp["result"]["output"]
                .as_str()
                .unwrap_or("")
                .starts_with("doudou ")
        );

        let send_cli = Cli::try_parse_from([
            "doudou",
            "chat",
            "send",
            "--profile",
            "work",
            "--recipient",
            "Alpha",
            "--text",
            "hi",
        ])
        .expect("parse chat send");
        assert!(!is_stdio_read_only(&send_cli.command));
    }
}
