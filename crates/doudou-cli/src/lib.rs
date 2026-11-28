//! Self-describing `doudou` CLI crate combining 100% Python CLI parity with
//! `cf`-style live `clap::Command` introspection (`cli search` and `cli schema`).

pub mod args;
pub mod dispatch;
pub mod introspect;
pub mod stdio;

use std::io::Write as _;

use clap::Parser as _;
use doudou_core::emit;
use serde_json::{Value, json};

pub use args::{
    BrokerCommand, ChatCommand, Cli, CliMetaCommand, Commands, ConversationKindFilter,
    ConversationsCommand, DoctorArgs, IdentityCommand, InboxFilter, MessagesCommand,
    PageDoctorArgs, ProfileCommand, ProtocolCommand, ReplyArgs, SendArgs, SendBatchArgs,
    SessionAuthCommand, SessionCommand, VideoCommand, VideosCommand,
};
pub use dispatch::{command_name, dispatch, dispatch_with_roots, resolve_roots};
pub use introspect::{
    ArgSchema, CLI_SCHEMA_VERSION, CommandSchema, ErrorCodeDoc, SearchMatch, SearchResponse,
    build_schema, error_code_catalog, format_search_text, search_cli,
};

fn handle_legacy_version_flag() -> Option<i32> {
    let mut args = std::env::args_os();
    let _bin = args.next();
    if let (Some(first), None) = (args.next(), args.next())
        && first == "-version"
    {
        let _ = writeln!(std::io::stdout(), "doudou {}", env!("CARGO_PKG_VERSION"));
        return Some(0);
    }
    None
}

/// Execute the `doudou` CLI synchronously, avoiding Tokio multi-thread pool startup for
/// `--version`, `--help`, `cli search`/`cli schema`, and single-flight CLI commands.
pub fn run_sync() -> i32 {
    disable_std_handle_inheritance();
    if let Some(code) = handle_legacy_version_flag() {
        return code;
    }
    let cli = Cli::parse();
    if let Commands::Cli { command } = &cli.command {
        return run_meta(command);
    }

    let is_broker_serve = matches!(
        &cli.command,
        Commands::Broker {
            command: BrokerCommand::Serve { .. }
        }
    );
    let runtime = if is_broker_serve {
        tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .enable_all()
            .build()
    } else {
        tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
    };

    match runtime {
        Ok(rt) => rt.block_on(run_parsed(&cli)),
        Err(err) => {
            let error = doudou_core::DoudouError::new(
                "RUNTIME_INIT_FAILED",
                format!("Failed initializing async runtime: {err}"),
            );
            emit(&error.as_event());
            error.exit_code
        }
    }
}

/// Execute the `doudou` CLI from process arguments and return the POSIX/Windows exit code.
pub async fn run() -> i32 {
    disable_std_handle_inheritance();
    if let Some(code) = handle_legacy_version_flag() {
        return code;
    }
    let cli = Cli::parse();
    run_parsed(&cli).await
}

/// Prevent detached child processes (such as `doudou broker serve` or Chrome) from inheriting
/// the caller's stdout/stderr capture pipes on Windows, which would otherwise block pipe EOF.
#[cfg(windows)]
fn disable_std_handle_inheritance() {
    const STD_INPUT_HANDLE: u32 = 0xFFFF_FFF6;
    const STD_OUTPUT_HANDLE: u32 = 0xFFFF_FFF5;
    const STD_ERROR_HANDLE: u32 = 0xFFFF_FFF4;
    const HANDLE_FLAG_INHERIT: u32 = 0x0000_0001;

    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn GetStdHandle(n_std_handle: u32) -> isize;
        fn SetHandleInformation(h_object: isize, dw_mask: u32, dw_flags: u32) -> i32;
    }

    for std_handle in [STD_INPUT_HANDLE, STD_OUTPUT_HANDLE, STD_ERROR_HANDLE] {
        // SAFETY: `GetStdHandle` and `SetHandleInformation` are standard Win32 kernel32 APIs;
        // null (0) and `INVALID_HANDLE_VALUE` (-1) are excluded before modifying handle flags.
        unsafe {
            let handle = GetStdHandle(std_handle);
            if handle != 0 && handle != -1 {
                let _ = SetHandleInformation(handle, HANDLE_FLAG_INHERIT, 0);
            }
        }
    }
}

#[cfg(not(windows))]
fn disable_std_handle_inheritance() {}

/// Execute an already-parsed [`Cli`] instance, emitting NDJSON for runtime commands or
/// direct output for `cli search` / `cli schema`, and return the exit code.
pub async fn run_parsed(cli: &Cli) -> i32 {
    if let Commands::Cli { command } = &cli.command {
        return run_meta(command);
    }
    if matches!(&cli.command, Commands::Stdio) {
        return stdio::run_stdio_session(cli.home.as_deref(), cli.data_root.as_deref()).await;
    }

    let (home, data_root) = match resolve_roots(cli) {
        Ok(roots) => roots,
        Err(err) => {
            emit(&err.as_event());
            return err.exit_code;
        }
    };

    emit(&json!({
        "event": "started",
        "command": command_name(&cli.command),
        "home": home.display().to_string(),
        "data_root": data_root.display().to_string(),
        "version": env!("CARGO_PKG_VERSION"),
    }));

    match dispatch_with_roots(&cli.command, &home, &data_root).await {
        Ok(result) => {
            let non_ok = matches!(
                result.get("status").and_then(Value::as_str),
                Some("failed" | "unknown")
            );
            emit(&json!({
                "event": "result",
                "result": result,
            }));
            i32::from(non_ok)
        }
        Err(err) => {
            emit(&err.as_event());
            err.exit_code
        }
    }
}

fn run_meta(command: &CliMetaCommand) -> i32 {
    match command {
        CliMetaCommand::Search { query, json, limit } => {
            let joined = query.join(" ");
            let response = search_cli(&joined, *limit);
            let stdout = std::io::stdout();
            let mut handle = stdout.lock();
            if *json {
                match serde_json::to_string_pretty(&response) {
                    Ok(rendered) => {
                        let _ = writeln!(handle, "{rendered}");
                        0
                    }
                    Err(err) => {
                        let error = doudou_core::DoudouError::new(
                            "JSON_SERIALIZE_ERROR",
                            format!("Failed serializing search output: {err}"),
                        );
                        emit(&error.as_event());
                        error.exit_code
                    }
                }
            } else {
                let _ = write!(handle, "{}", format_search_text(&response));
                0
            }
        }
        CliMetaCommand::Schema { command } => match build_schema(command) {
            Ok(schema) => {
                let stdout = std::io::stdout();
                let mut handle = stdout.lock();
                match serde_json::to_string_pretty(&schema) {
                    Ok(rendered) => {
                        let _ = writeln!(handle, "{rendered}");
                        0
                    }
                    Err(err) => {
                        let error = doudou_core::DoudouError::new(
                            "JSON_SERIALIZE_ERROR",
                            format!("Failed serializing CLI schema: {err}"),
                        );
                        emit(&error.as_event());
                        error.exit_code
                    }
                }
            }
            Err(err) => {
                emit(&err.as_event());
                err.exit_code
            }
        },
    }
}
