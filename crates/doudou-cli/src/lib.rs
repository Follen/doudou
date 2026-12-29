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
    BrokerCommand, ChatCommand, Cli, CliMetaCommand, CliTreeFilter, Commands,
    ConversationKindFilter, ConversationsCommand, CreatorMixVisibilityArg, DoctorArgs,
    IdentityCommand, InboxFilter, LiveCommand, LiveStatusArgs, LiveWatchArgs, MessagesCommand,
    PageDoctorArgs, ProfileCommand, ProtocolCommand, ReplyArgs, SendArgs, SendBatchArgs,
    SessionAuthCommand, SessionCommand, VideoCommand, VideoVisibility, VideosCommand,
};
pub use dispatch::{
    command_name, dispatch, dispatch_with_options, dispatch_with_roots, resolve_roots,
};
pub use introspect::{
    ArgSchema, CLI_ERRORS_SCHEMA_VERSION, CLI_SCHEMA_VERSION, CLI_TREE_SCHEMA_VERSION,
    CommandSchema, ErrorCatalogEntry, ErrorCatalogResponse, ErrorCodeDoc, PossibleValueDoc,
    SearchMatch, SearchResponse, TreeCommandEntry, TreeGroup, TreeResponse, build_schema,
    build_tree, error_code_catalog, format_errors_text, format_search_text, format_tree_text,
    query_errors, render_root_help, search_cli,
};

/// Normalize legacy top-level `-version` into `--version` before `clap` parsing (including when
/// combined with global `--home` / `--data-root` flags) without touching subcommand arguments.
pub fn normalize_cli_args<I, S>(raw_args: I) -> Vec<std::ffi::OsString>
where
    I: IntoIterator<Item = S>,
    S: Into<std::ffi::OsString>,
{
    let mut out: Vec<std::ffi::OsString> = raw_args.into_iter().map(Into::into).collect();
    let mut idx = 1usize;
    while idx < out.len() {
        let arg = out[idx].to_string_lossy();
        if arg == "--" {
            break;
        }
        if arg == "--home" || arg == "--data-root" || arg == "--chrome-flags" {
            idx += 2;
            continue;
        }
        if arg.starts_with("--home=")
            || arg.starts_with("--data-root=")
            || arg.starts_with("--chrome-flags=")
        {
            idx += 1;
            continue;
        }
        if arg == "-version" {
            out[idx] = std::ffi::OsString::from("--version");
            break;
        }
        if !arg.starts_with('-') {
            break;
        }
        idx += 1;
    }
    out
}

pub(crate) fn is_root_overview_request(args: &[std::ffi::OsString]) -> bool {
    if args.len() <= 1 {
        return true;
    }
    let mut idx = 1usize;
    while idx < args.len() {
        let arg = args[idx].to_string_lossy();
        if arg == "--home" || arg == "--data-root" {
            let Some(next) = args.get(idx + 1).map(|v| v.to_string_lossy()) else {
                return false;
            };
            if next.starts_with('-') {
                return false;
            }
            idx += 2;
            continue;
        }
        if arg == "--chrome-flags" {
            let Some(next) = args.get(idx + 1).map(|v| v.to_string_lossy()) else {
                return false;
            };
            if matches!(next.as_ref(), "-h" | "--help") {
                return false;
            }
            idx += 2;
            continue;
        }
        if arg.starts_with("--home=")
            || arg.starts_with("--data-root=")
            || arg.starts_with("--chrome-flags=")
        {
            idx += 1;
            continue;
        }
        if matches!(arg.as_ref(), "-h" | "--help") {
            return true;
        }
        if arg == "help" && idx + 1 == args.len() {
            return true;
        }
        return false;
    }
    false
}

fn parse_cli_or_exit(raw_args: Vec<std::ffi::OsString>) -> std::result::Result<Cli, i32> {
    let normalized = normalize_cli_args(raw_args);
    if is_root_overview_request(&normalized) {
        let stdout = std::io::stdout();
        let mut handle = stdout.lock();
        let _ = write!(handle, "{}", render_root_help());
        return Err(0);
    }

    match Cli::try_parse_from(normalized) {
        Ok(cli) => Ok(cli),
        Err(err) => {
            let is_help_or_version = matches!(
                err.kind(),
                clap::error::ErrorKind::DisplayHelp | clap::error::ErrorKind::DisplayVersion
            );
            let _ = err.print();
            if !is_help_or_version {
                let stderr = std::io::stderr();
                let mut handle = stderr.lock();
                let _ = writeln!(
                    handle,
                    "\n提示 / Tip: 运行 `doudou cli search \"<意图>\"` 或 `doudou cli tree` 查找命令；运行 `doudou <命令> -h` 查看参数。"
                );
            }
            Err(if is_help_or_version {
                0
            } else {
                err.exit_code()
            })
        }
    }
}

/// Execute the `doudou` CLI synchronously, avoiding Tokio multi-thread pool startup for
/// `--version`, `--help`, `cli search`/`cli schema`/`cli tree`/`cli errors`, and single-flight CLI commands.
pub fn run_sync() -> i32 {
    disable_std_handle_inheritance();
    let cli = match parse_cli_or_exit(std::env::args_os().collect()) {
        Ok(cli) => cli,
        Err(code) => return code,
    };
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
        Ok(rt) => rt.block_on(Box::pin(run_parsed(&cli))),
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
    let cli = match parse_cli_or_exit(std::env::args_os().collect()) {
        Ok(cli) => cli,
        Err(code) => return code,
    };
    Box::pin(run_parsed(&cli)).await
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
        return stdio::run_stdio_session_with_options(
            cli.home.as_deref(),
            cli.data_root.as_deref(),
            cli.chrome_flags.as_deref(),
        )
        .await;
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

    match dispatch_with_options(&cli.command, &home, &data_root, cli.chrome_flags.as_deref()).await
    {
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
        CliMetaCommand::Tree { filter, json } => {
            let tree = build_tree(*filter);
            let stdout = std::io::stdout();
            let mut handle = stdout.lock();
            if *json {
                match serde_json::to_string_pretty(&tree) {
                    Ok(rendered) => {
                        let _ = writeln!(handle, "{rendered}");
                        0
                    }
                    Err(err) => {
                        let error = doudou_core::DoudouError::new(
                            "JSON_SERIALIZE_ERROR",
                            format!("Failed serializing CLI tree: {err}"),
                        );
                        emit(&error.as_event());
                        error.exit_code
                    }
                }
            } else {
                let _ = write!(handle, "{}", format_tree_text(&tree));
                0
            }
        }
        CliMetaCommand::Errors {
            query,
            category,
            json,
        } => {
            let joined = query.join(" ");
            let resp = query_errors(
                (!joined.trim().is_empty()).then_some(joined.as_str()),
                category.as_deref(),
            );
            let stdout = std::io::stdout();
            let mut handle = stdout.lock();
            if *json {
                match serde_json::to_string_pretty(&resp) {
                    Ok(rendered) => {
                        let _ = writeln!(handle, "{rendered}");
                        0
                    }
                    Err(err) => {
                        let error = doudou_core::DoudouError::new(
                            "JSON_SERIALIZE_ERROR",
                            format!("Failed serializing error catalog: {err}"),
                        );
                        emit(&error.as_event());
                        error.exit_code
                    }
                }
            } else {
                let _ = write!(handle, "{}", format_errors_text(&resp));
                0
            }
        }
    }
}
