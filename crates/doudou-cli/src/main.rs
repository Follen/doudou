//! `doudou` binary entrypoint.

use std::process::ExitCode;

fn main() -> ExitCode {
    let code = doudou_cli::run_sync();
    u8::try_from(code).map_or(ExitCode::FAILURE, ExitCode::from)
}
