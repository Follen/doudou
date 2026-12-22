//! Cross-platform process identity and liveness inspection.

#[cfg(not(windows))]
use std::process::Command;
use std::sync::OnceLock;

use chrono::{DateTime, NaiveDateTime, Utc};
use serde::{Deserialize, Serialize};
use serde_json::Value;

/// Tolerance window in seconds when comparing process creation timestamps across queries.
const START_TIME_TOLERANCE_SECONDS: f64 = 2.0;

/// OS process identity snapshot used to detect PID reuse across lock and broker files.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProcessIdentity {
    /// Operating system process identifier.
    pub pid: u32,
    /// UTC ISO-8601 process creation timestamp when available from the OS.
    pub start: Option<String>,
    /// Optional command line string when available.
    pub command: Option<String>,
}

impl ProcessIdentity {
    /// Construct a process identity with explicit fields.
    pub fn new(pid: u32, start: Option<String>, command: Option<String>) -> Self {
        Self {
            pid,
            start,
            command,
        }
    }
}

/// Parse UTF-8 JSON emitted by the Windows `Get-CimInstance Win32_Process` helper.
pub fn parse_windows_process_json(stdout: &str) -> Option<ProcessIdentity> {
    let trimmed = stdout.trim();
    if trimmed.is_empty() {
        return None;
    }
    let parsed: Value = serde_json::from_str(trimmed).ok()?;
    let pid = parsed
        .get("pid")
        .and_then(Value::as_u64)
        .and_then(|v| u32::try_from(v).ok())?;
    if pid == 0 {
        return None;
    }
    let start = parsed
        .get("start")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(ToOwned::to_owned);
    let command = parsed
        .get("command")
        .and_then(Value::as_str)
        .map(ToOwned::to_owned);
    Some(ProcessIdentity {
        pid,
        start,
        command,
    })
}

/// Build the Windows `PowerShell` command script used to inspect `pid` with pinned UTF-8 output.
pub fn windows_process_query_script(pid: u32) -> String {
    format!(
        "[Console]::OutputEncoding = [System.Text.UTF8Encoding]::new($false); \
         $p = Get-CimInstance Win32_Process -Filter \"ProcessId = {pid}\"; \
         if ($null -eq $p) {{ exit 3 }}; \
         $o = [ordered]@{{ pid=[int]$p.ProcessId; start=[string]$p.CreationDate.ToUniversalTime().ToString(\"o\"); command=[string]$p.CommandLine }}; \
         $o | ConvertTo-Json -Compress"
    )
}

/// Return `true` when a Linux `/proc/<pid>/stat` line indicates a zombie (`'Z'`) process.
pub fn proc_stat_is_zombie(stat_content: &str) -> bool {
    let Some(close_paren) = stat_content.rfind(')') else {
        return false;
    };
    let rest = stat_content.get(close_paren + 2..).unwrap_or_default();
    rest.split_whitespace().next() == Some("Z")
}

/// Compute a kernel-immutable UTC RFC 3339 process creation timestamp from Linux
/// `/proc/<pid>/stat` field 22 (`starttime` in clock ticks since boot), `/proc/stat`
/// `btime` (boot epoch seconds), and `sysconf(_SC_CLK_TCK)` (`clk_tck`).
///
/// Unlike `/proc/<pid>` VFS inode `mtime` (which Linux `proc_pid_make_inode` resets to
/// `current_time` whenever the `/proc/<pid>` dentry is evicted and re-instantiated in
/// `dcache`), `task->start_time` + `btime` is immutable for the entire lifetime of `pid`.
#[must_use]
pub fn parse_proc_stat_start_rfc3339(
    pid_stat_content: &str,
    system_stat_content: &str,
    clk_tck: u64,
) -> Option<String> {
    if clk_tck == 0 {
        return None;
    }
    let close_paren = pid_stat_content.rfind(')')?;
    let rest = pid_stat_content.get(close_paren + 2..)?;
    // After `(comm)`, `rest.split_whitespace()` starts at field 3 (`state`), so field 22
    // (`starttime`) is at 0-based index `22 - 3 = 19`.
    let starttime_ticks: u64 = rest.split_whitespace().nth(19)?.parse().ok()?;
    let btime_secs: i64 = system_stat_content.lines().find_map(|line| {
        let mut parts = line.split_whitespace();
        if parts.next()? == "btime" {
            parts.next()?.parse::<i64>().ok().filter(|&secs| secs > 0)
        } else {
            None
        }
    })?;

    let offset_ms = (u128::from(starttime_ticks) * 1000) / u128::from(clk_tck);
    let total_ms = i128::from(btime_secs)
        .checked_mul(1000)?
        .checked_add(i128::try_from(offset_ms).ok()?)?;
    let total_ms_i64 = i64::try_from(total_ms).ok()?;
    DateTime::<Utc>::from_timestamp_millis(total_ms_i64).map(|dt| dt.to_rfc3339())
}

#[cfg(target_os = "linux")]
fn linux_clk_tck() -> Option<u64> {
    // `_SC_CLK_TCK` is ABI-fixed to `2` across all Linux architectures in both glibc and musl.
    const SC_CLK_TCK: std::ffi::c_int = 2;
    static CLK_TCK: OnceLock<Option<u64>> = OnceLock::new();
    unsafe extern "C" {
        fn sysconf(name: std::ffi::c_int) -> std::ffi::c_long;
    }
    *CLK_TCK.get_or_init(|| {
        // SAFETY: `sysconf(_SC_CLK_TCK)` is a thread-safe POSIX libc query taking a plain integer
        // constant with no pointers or side effects beyond `errno` on failure (`-1`).
        let raw = unsafe { sysconf(SC_CLK_TCK) };
        u64::try_from(raw).ok().filter(|&v| v > 0)
    })
}

/// Return a cached [`ProcessIdentity`] for the current running process.
pub fn current_process_identity() -> ProcessIdentity {
    static CURRENT: OnceLock<ProcessIdentity> = OnceLock::new();
    CURRENT
        .get_or_init(|| {
            let pid = std::process::id();
            query_process_identity_uncached(pid).unwrap_or_else(|| ProcessIdentity {
                pid,
                start: Some(doudou_core::utc_now()),
                command: None,
            })
        })
        .clone()
}

/// Inspect the OS for a live process with identifier `pid`.
///
/// Returns `None` when `pid == 0`, the process does not exist, or it is a Linux zombie.
pub fn process_identity(pid: u32) -> Option<ProcessIdentity> {
    if pid == 0 {
        return None;
    }
    if pid == std::process::id() {
        return Some(current_process_identity());
    }
    query_process_identity_uncached(pid)
}

/// Convert a Windows `FILETIME` (100-nanosecond ticks since `1601-01-01T00:00:00Z`) to UTC RFC 3339.
pub fn filetime_ticks_to_rfc3339(ticks: u64) -> Option<String> {
    const WINDOWS_TO_UNIX_EPOCH_TICKS: u64 = 116_444_736_000_000_000;
    let unix_ticks = ticks.checked_sub(WINDOWS_TO_UNIX_EPOCH_TICKS)?;
    let secs = i64::try_from(unix_ticks / 10_000_000).ok()?;
    let nanos = u32::try_from((unix_ticks % 10_000_000) * 100).ok()?;
    DateTime::<Utc>::from_timestamp(secs, nanos).map(|dt| dt.to_rfc3339())
}

/// Decide whether a Windows process handle should be treated as still alive.
///
/// Fails closed (`true`) when `WaitForSingleObject` returns `WAIT_FAILED` or
/// `GetExitCodeProcess` fails, so transient OS query failures never prune a live broker.
#[cfg(any(windows, test))]
fn win32_handle_is_alive(
    has_sync: bool,
    wait_result: u32,
    exit_code_ok: bool,
    exit_code: u32,
) -> bool {
    const WAIT_OBJECT_0: u32 = 0x0000_0000;
    const STILL_ACTIVE: u32 = 259;

    if has_sync {
        wait_result != WAIT_OBJECT_0
    } else {
        !exit_code_ok || exit_code == STILL_ACTIVE
    }
}

#[cfg(windows)]
fn query_process_identity_uncached(pid: u32) -> Option<ProcessIdentity> {
    const PROCESS_QUERY_LIMITED_INFORMATION: u32 = 0x1000;
    const SYNCHRONIZE: u32 = 0x0010_0000;
    const ERROR_ACCESS_DENIED: u32 = 5;

    #[repr(C)]
    #[derive(Default)]
    struct FileTime {
        low_date_time: u32,
        high_date_time: u32,
    }

    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn OpenProcess(dw_desired_access: u32, b_inherit_handle: i32, dw_process_id: u32) -> isize;
        fn GetLastError() -> u32;
        fn WaitForSingleObject(h_handle: isize, dw_milliseconds: u32) -> u32;
        fn GetExitCodeProcess(h_process: isize, lp_exit_code: *mut u32) -> i32;
        fn GetProcessTimes(
            h_process: isize,
            lp_creation_time: *mut FileTime,
            lp_exit_time: *mut FileTime,
            lp_kernel_time: *mut FileTime,
            lp_user_time: *mut FileTime,
        ) -> i32;
        fn CloseHandle(h_object: isize) -> i32;
    }

    // SAFETY: Standard Win32 kernel32 calls with null-checked handle closed unconditionally.
    unsafe {
        let mut has_sync = true;
        let mut handle = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION | SYNCHRONIZE, 0, pid);
        if handle == 0 && GetLastError() == ERROR_ACCESS_DENIED {
            has_sync = false;
            handle = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, pid);
            if handle == 0 && GetLastError() == ERROR_ACCESS_DENIED {
                // Process exists at a higher integrity level; fail closed as live to avoid
                // reclaiming an active lock or descriptor across UAC boundaries.
                return Some(ProcessIdentity {
                    pid,
                    start: None,
                    command: None,
                });
            }
        }
        if handle == 0 {
            return None;
        }
        let still_running = if has_sync {
            win32_handle_is_alive(true, WaitForSingleObject(handle, 0), false, 0)
        } else {
            let mut exit_code: u32 = 0;
            let ok = GetExitCodeProcess(handle, &raw mut exit_code) != 0;
            win32_handle_is_alive(false, 0, ok, exit_code)
        };
        if !still_running {
            let _ = CloseHandle(handle);
            return None;
        }
        let mut creation = FileTime::default();
        let mut exit_t = FileTime::default();
        let mut kernel_t = FileTime::default();
        let mut user_t = FileTime::default();
        let got_times = GetProcessTimes(
            handle,
            &raw mut creation,
            &raw mut exit_t,
            &raw mut kernel_t,
            &raw mut user_t,
        );
        let _ = CloseHandle(handle);

        let start = if got_times != 0 {
            let ticks =
                (u64::from(creation.high_date_time) << 32) | u64::from(creation.low_date_time);
            filetime_ticks_to_rfc3339(ticks)
        } else {
            None
        };
        Some(ProcessIdentity {
            pid,
            start,
            command: None,
        })
    }
}

/// Parse `LC_ALL=C TZ=UTC ps -p <pid> -o state=,lstart=` output into `(is_zombie, utc_rfc3339_start)`.
pub fn parse_ps_state_lstart(stdout: &str) -> Option<(bool, Option<String>)> {
    let line = stdout.lines().find(|l| !l.trim().is_empty())?.trim();
    let mut parts = line.split_whitespace();
    let state = parts.next()?;
    let is_zombie = state.starts_with('Z');
    // `lstart` format is `<Weekday> <Mon> <Day> <HH:MM:SS> <YYYY>`; drop `<Weekday>`.
    let _weekday = parts.next();
    let rest = parts.collect::<Vec<_>>().join(" ");
    let start = NaiveDateTime::parse_from_str(&rest, "%b %e %H:%M:%S %Y")
        .or_else(|_| NaiveDateTime::parse_from_str(&rest, "%b %d %H:%M:%S %Y"))
        .ok()
        .map(|naive| DateTime::<Utc>::from_naive_utc_and_offset(naive, Utc).to_rfc3339());
    Some((is_zombie, start))
}

#[cfg(not(windows))]
fn query_ps_process_identity(pid: u32) -> Option<ProcessIdentity> {
    let output = Command::new("ps")
        .env("LC_ALL", "C")
        .env("TZ", "UTC")
        .args(["-p", &pid.to_string(), "-o", "state=,lstart="])
        .output()
        .ok()?;
    if !output.status.success() {
        return None;
    }
    let stdout = String::from_utf8_lossy(&output.stdout);
    let (is_zombie, start) = parse_ps_state_lstart(&stdout)?;
    if is_zombie {
        return None;
    }
    Some(ProcessIdentity {
        pid,
        start,
        command: None,
    })
}

#[cfg(not(windows))]
fn query_process_identity_uncached(pid: u32) -> Option<ProcessIdentity> {
    use std::fs;
    use std::path::Path;

    if Path::new("/proc").is_dir() {
        let proc_dir = format!("/proc/{pid}");
        let proc_path = Path::new(&proc_dir);
        if !proc_path.exists() {
            return None;
        }
        let stat_text = fs::read_to_string(proc_path.join("stat")).ok()?;
        if proc_stat_is_zombie(&stat_text) {
            return None;
        }
        #[cfg(target_os = "linux")]
        let proc_start = linux_clk_tck().and_then(|clk_tck| {
            let system_stat = fs::read_to_string("/proc/stat").ok()?;
            parse_proc_stat_start_rfc3339(&stat_text, &system_stat, clk_tck)
        });
        #[cfg(not(target_os = "linux"))]
        let proc_start: Option<String> = None;

        if let Some(start) = proc_start {
            return Some(ProcessIdentity {
                pid,
                start: Some(start),
                command: None,
            });
        }
        if let Some(ps_identity) = query_ps_process_identity(pid) {
            return Some(ps_identity);
        }
        return Some(ProcessIdentity {
            pid,
            start: None,
            command: None,
        });
    }

    // Unix platforms without /proc (e.g. macOS): query state and UTC start time via `ps`.
    if let Some(ps_identity) = query_ps_process_identity(pid) {
        return Some(ps_identity);
    }

    // Final fallback when `ps` is unavailable: probe via `kill -0`.
    let status = Command::new("kill")
        .args(["-0", &pid.to_string()])
        .status()
        .ok()?;
    if !status.success() {
        return None;
    }
    Some(ProcessIdentity {
        pid,
        start: None,
        command: None,
    })
}

/// Compare two process identities, accounting for PID reuse via start timestamps within 2 seconds.
pub fn same_process(expected: Option<&ProcessIdentity>, actual: Option<&ProcessIdentity>) -> bool {
    let (Some(left), Some(right)) = (expected, actual) else {
        return false;
    };
    if left.pid != right.pid {
        return false;
    }
    let (Some(left_start), Some(right_start)) = (&left.start, &right.start) else {
        return true;
    };
    let Ok(left_dt) = DateTime::parse_from_rfc3339(left_start) else {
        return false;
    };
    let Ok(right_dt) = DateTime::parse_from_rfc3339(right_start) else {
        return false;
    };
    let delta = left_dt
        .with_timezone(&Utc)
        .signed_duration_since(right_dt.with_timezone(&Utc));
    let seconds = delta.num_milliseconds().abs() as f64 / 1000.0;
    seconds < START_TIME_TOLERANCE_SECONDS
}

/// Return `true` when the recorded `pid` and optional `process_start` match a live OS process.
pub fn is_recorded_process_live(pid: u32, process_start: Option<&str>) -> bool {
    if pid == 0 {
        return false;
    }
    let expected = ProcessIdentity {
        pid,
        start: process_start.map(ToOwned::to_owned),
        command: None,
    };
    let actual = process_identity(pid);
    same_process(Some(&expected), actual.as_ref())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn windows_process_json_parses_utf8_and_handles_empty() {
        assert!(parse_windows_process_json("").is_none());
        assert!(parse_windows_process_json("   ").is_none());
        assert!(parse_windows_process_json("not json").is_none());

        let parsed = parse_windows_process_json(
            r#"{"pid":123,"start":"2026-08-04T00:00:00.0000000Z","command":"中文命令"}"#,
        )
        .expect("valid process json");
        assert_eq!(parsed.pid, 123);
        assert_eq!(parsed.command.as_deref(), Some("中文命令"));
    }

    #[test]
    fn windows_query_script_pins_utf8_encoding() {
        let script = windows_process_query_script(42);
        assert!(script.contains("UTF8Encoding]::new($false)"));
        assert!(script.contains("ProcessId = 42"));
    }

    #[test]
    fn same_process_handles_tolerance_and_pid_reuse() {
        let a = ProcessIdentity::new(100, Some("2026-11-25T10:00:00.000Z".to_owned()), None);
        let b = ProcessIdentity::new(100, Some("2026-11-25T10:00:01.500Z".to_owned()), None);
        let c = ProcessIdentity::new(100, Some("2026-11-25T10:00:05.000Z".to_owned()), None);
        let d = ProcessIdentity::new(101, Some("2026-11-25T10:00:00.000Z".to_owned()), None);

        assert!(same_process(Some(&a), Some(&b)));
        assert!(!same_process(Some(&a), Some(&c)));
        assert!(!same_process(Some(&a), Some(&d)));
        assert!(!same_process(Some(&a), None));
    }

    #[test]
    fn proc_stat_detects_zombies() {
        assert!(proc_stat_is_zombie("1234 (chrome (1)) Z 1 2 3"));
        assert!(!proc_stat_is_zombie("1234 (chrome) S 1 2 3"));
    }

    #[test]
    fn proc_stat_starttime_and_btime_produce_dcache_invariant_utc_timestamp() {
        // Field 2 `(comm)` intentionally includes spaces and nested `)` to test `rfind(')')`.
        // Fields 3..=21 (19 fields): S 1 1234 1234 0 -1 4194304 100 0 1 0 12 3 0 0 20 0 4 0
        // Field 22 (`starttime`): 36_050 ticks @ 100 Hz = 360.500s after `btime 1700000000`
        let pid_stat = "1234 (doudou (broker) worker) S 1 1234 1234 0 -1 4194304 100 0 1 0 12 3 0 0 20 0 4 0 36050 12345678 1024";
        let sys_stat = "cpu  100 0 50 1000\nctxt 99999\nbtime 1700000000\nprocesses 2048\n";
        let ts = parse_proc_stat_start_rfc3339(pid_stat, sys_stat, 100)
            .expect("valid Linux /proc/<pid>/stat + /proc/stat timestamp");
        let parsed = DateTime::parse_from_rfc3339(&ts).expect("rfc3339");
        assert_eq!(parsed.timestamp_millis(), 1_700_000_360_500);

        let id1 = ProcessIdentity::new(1234, Some(ts.clone()), None);
        let id2 = ProcessIdentity::new(1234, Some(ts), None);
        assert!(same_process(Some(&id1), Some(&id2)));

        assert!(parse_proc_stat_start_rfc3339(pid_stat, sys_stat, 0).is_none());
        assert!(parse_proc_stat_start_rfc3339("1234 (short) S 1 2", sys_stat, 100).is_none());
        assert!(parse_proc_stat_start_rfc3339(pid_stat, "cpu 1 2 3\n", 100).is_none());
    }

    #[test]
    fn ps_state_lstart_parses_utc_and_detects_zombies() {
        assert_eq!(
            parse_ps_state_lstart("Ss   Thu Nov  5 09:07:25 2026\n"),
            Some((false, Some("2026-11-05T09:07:25+00:00".to_owned())))
        );
        assert_eq!(
            parse_ps_state_lstart("S    Wed Nov 25 18:07:25 2026\n"),
            Some((false, Some("2026-11-25T18:07:25+00:00".to_owned())))
        );
        assert_eq!(
            parse_ps_state_lstart("Z+   Wed Nov 25 18:07:25 2026\n"),
            Some((true, Some("2026-11-25T18:07:25+00:00".to_owned())))
        );
        assert_eq!(parse_ps_state_lstart("   \n"), None);
    }

    #[test]
    fn filetime_ticks_convert_to_exact_utc_rfc3339() {
        assert_eq!(
            filetime_ticks_to_rfc3339(116_444_736_000_000_000).as_deref(),
            Some("1970-01-01T00:00:00+00:00")
        );
        assert!(filetime_ticks_to_rfc3339(100).is_none());
        let me = current_process_identity();
        assert_eq!(me.pid, std::process::id());
        assert!(me.start.is_some());
        assert!(is_recorded_process_live(me.pid, me.start.as_deref()));
    }

    #[test]
    fn win32_handle_liveness_fails_closed_on_query_errors() {
        const WAIT_OBJECT_0: u32 = 0x0000_0000;
        const WAIT_TIMEOUT: u32 = 0x0000_0102;
        const WAIT_FAILED: u32 = 0xFFFF_FFFF;
        const STILL_ACTIVE: u32 = 259;

        assert!(win32_handle_is_alive(true, WAIT_TIMEOUT, false, 0));
        assert!(win32_handle_is_alive(true, WAIT_FAILED, false, 0));
        assert!(!win32_handle_is_alive(true, WAIT_OBJECT_0, false, 0));

        assert!(win32_handle_is_alive(false, 0, true, STILL_ACTIVE));
        assert!(win32_handle_is_alive(false, 0, false, 0));
        assert!(!win32_handle_is_alive(false, 0, true, 0));
        assert!(!win32_handle_is_alive(false, 0, true, 1));
    }
}
