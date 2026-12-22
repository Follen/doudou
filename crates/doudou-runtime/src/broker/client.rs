//! Async TCP broker client with 16 MiB frame limit enforcement and strict write non-replay.

use std::fs::{self, OpenOptions};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::Mutex;
use std::time::{Duration, Instant};

use doudou_core::{DoudouError, ProfilePaths, Result, absolutize_path, random_id, read_json};
use doudou_storage::load_profile;
use serde_json::{Value, json};
use tokio::io::{AsyncWriteExt as _, BufReader};
use tokio::net::TcpStream;

use crate::broker::protocol::{
    CommandSemantics, MAX_COMMAND_TIMEOUT_SECONDS, MAX_FRAME_BYTES, MIN_COMMAND_TIMEOUT_SECONDS,
    command_timeout_seconds, read_bounded_line,
};
use crate::broker::registry::descriptor_is_live;
use crate::process::{ProcessIdentity, process_identity, same_process};

/// Re-exported response frame byte limit (16 MiB) matching Python's `BROKER_RESPONSE_LIMIT_BYTES`.
pub const BROKER_RESPONSE_LIMIT_BYTES: usize = MAX_FRAME_BYTES;

/// Configuration for spawning a detached background broker executable on demand.
#[derive(Debug, Clone)]
pub struct BrokerLauncher {
    /// Executable path to spawn (defaults to current binary).
    pub executable: PathBuf,
    /// Arguments placed before `--home`, `--data-root`, `--profile`, `--idle-timeout`.
    pub prefix_args: Vec<String>,
}

impl BrokerLauncher {
    /// Build a launcher targeting the current executable with subcommand arguments (e.g. `["broker", "serve"]`).
    pub fn current_exe(prefix_args: Vec<String>) -> Result<Self> {
        let executable = std::env::current_exe().map_err(|err| {
            DoudouError::new(
                "IO_ERROR",
                format!("Failed resolving current executable path: {err}"),
            )
        })?;
        Ok(Self {
            executable,
            prefix_args,
        })
    }
}

/// Client communicating with a per-profile loopback TCP [`super::BrokerServer`].
pub struct BrokerClient {
    home: PathBuf,
    data_root: PathBuf,
    profile_name: String,
    paths: ProfilePaths,
    start_timeout: Duration,
    fake_browser: bool,
    launcher: Option<BrokerLauncher>,
    last_process_identity: Mutex<Option<ProcessIdentity>>,
    launcher_process_identity: Mutex<Option<ProcessIdentity>>,
}

impl std::fmt::Debug for BrokerClient {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("BrokerClient")
            .field("profile_id", &self.paths.profile_id)
            .field("data_root", &self.data_root)
            .field("fake_browser", &self.fake_browser)
            .finish_non_exhaustive()
    }
}

impl BrokerClient {
    /// Construct a client for an existing profile under `(home, data_root)`.
    pub fn new(home: &Path, data_root: &Path, profile_name: &str) -> Result<Self> {
        let home = absolutize_path(home);
        let data_root = absolutize_path(data_root);
        let (meta, paths) = load_profile(&home, &data_root, profile_name)?;
        let canonical_profile_name = meta
            .get("profile_name")
            .and_then(Value::as_str)
            .filter(|s| !s.trim().is_empty())
            .unwrap_or(profile_name)
            .to_owned();
        Ok(Self {
            home,
            data_root,
            profile_name: canonical_profile_name,
            paths,
            start_timeout: Duration::from_secs(90),
            fake_browser: false,
            launcher: None,
            last_process_identity: Mutex::new(None),
            launcher_process_identity: Mutex::new(None),
        })
    }

    /// Return the canonical profile name resolved from `profile.json`.
    pub fn profile_name(&self) -> &str {
        &self.profile_name
    }

    /// Construct a client directly from an already-encoded stored `profile_id` (such as from
    /// `<home>/brokers/*.json`) without re-encoding special characters like spaces or `~`.
    pub fn from_stored_profile_id(home: &Path, data_root: &Path, profile_id: &str) -> Result<Self> {
        let home = absolutize_path(home);
        let data_root = absolutize_path(data_root);
        let paths = doudou_core::stored_profile_paths(&home, &data_root, profile_id)?;
        let profile_name = read_json(&paths.metadata, true)
            .ok()
            .flatten()
            .and_then(|meta| {
                meta.get("profile_name")
                    .and_then(Value::as_str)
                    .map(ToOwned::to_owned)
            })
            .unwrap_or_else(|| profile_id.to_owned());
        Ok(Self {
            home,
            data_root,
            profile_name,
            paths,
            start_timeout: Duration::from_secs(90),
            fake_browser: false,
            launcher: None,
            last_process_identity: Mutex::new(None),
            launcher_process_identity: Mutex::new(None),
        })
    }

    /// Override the maximum time spent waiting for a newly spawned broker to publish its descriptor.
    #[must_use]
    pub fn with_start_timeout(mut self, timeout: Duration) -> Self {
        self.start_timeout = timeout;
        self
    }

    /// Enable fake-browser mode when spawning a broker subprocess.
    #[must_use]
    pub fn with_fake_browser(mut self, fake: bool) -> Self {
        self.fake_browser = fake;
        self
    }

    /// Provide an explicit [`BrokerLauncher`] for auto-starting detached broker processes.
    #[must_use]
    pub fn with_launcher(mut self, launcher: BrokerLauncher) -> Self {
        self.launcher = Some(launcher);
        self
    }

    /// Return the resolved profile paths.
    pub fn paths(&self) -> &ProfilePaths {
        &self.paths
    }

    /// Read and validate the live broker descriptor for this profile, pruning stale files.
    pub fn descriptor(&self) -> Option<Value> {
        let descriptor = read_json(&self.paths.broker_descriptor, true)
            .ok()
            .flatten()?;
        if descriptor_is_live(&descriptor, &self.data_root, &self.paths.profile_id) {
            if !self.paths.broker_token.is_file() {
                return None;
            }
            let pid = descriptor
                .get("pid")
                .and_then(Value::as_u64)
                .and_then(|v| u32::try_from(v).ok())
                .unwrap_or(0);
            let start = descriptor
                .get("process_start")
                .and_then(Value::as_str)
                .map(ToOwned::to_owned);
            *self
                .last_process_identity
                .lock()
                .expect("last_process_identity lock poisoned") =
                Some(ProcessIdentity::new(pid, start, None));
            return Some(descriptor);
        }
        if descriptor.get("profile_id").and_then(Value::as_str)
            == Some(self.paths.profile_id.as_str())
        {
            let _ = fs::remove_file(&self.paths.broker_descriptor);
            let _ = fs::remove_file(&self.paths.broker_token);
        }
        None
    }

    /// Read the per-broker secret token with a short retry window while startup settles.
    pub async fn token(&self) -> Result<String> {
        let deadline = Instant::now() + Duration::from_secs(1);
        while Instant::now() < deadline {
            if let Ok(raw) = fs::read_to_string(&self.paths.broker_token) {
                let trimmed = raw.trim().to_owned();
                if !trimmed.is_empty() {
                    return Ok(trimmed);
                }
            }
            let current = read_json(&self.paths.broker_descriptor, true)
                .ok()
                .flatten();
            let still_live = current
                .as_ref()
                .is_some_and(|d| descriptor_is_live(d, &self.data_root, &self.paths.profile_id));
            if !still_live {
                break;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        Err(DoudouError::new(
            "BROKER_TOKEN_MISSING",
            format!(
                "Broker token file not available: {}",
                self.paths.broker_token.display()
            ),
        ))
    }

    /// Ensure a live broker is running for this profile, spawning one if configured and absent.
    pub async fn ensure_started(&self) -> Result<Value> {
        if let Some(desc) = self.descriptor() {
            return Ok(desc);
        }
        if let Some(current) = read_json(&self.paths.broker_descriptor, true)
            .ok()
            .flatten()
            && descriptor_is_live(&current, &self.data_root, &self.paths.profile_id)
        {
            let deadline = Instant::now() + Duration::from_secs(1);
            while Instant::now() < deadline {
                if let Some(desc) = self.descriptor() {
                    return Ok(desc);
                }
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        }

        let launcher = match &self.launcher {
            Some(l) => l.clone(),
            None => BrokerLauncher::current_exe(vec!["broker".to_owned(), "serve".to_owned()])?,
        };

        fs::create_dir_all(&self.paths.runtime).map_err(|err| {
            DoudouError::new(
                "IO_ERROR",
                format!("Failed creating broker runtime dir: {err}"),
            )
        })?;
        let idle_seconds =
            std::env::var("DOUDOU_BROKER_IDLE_SECONDS").unwrap_or_else(|_| "1200".to_owned());

        let build_cmd = |extra_flags: u32| -> Result<Command> {
            let stdout = OpenOptions::new()
                .create(true)
                .append(true)
                .open(&self.paths.broker_stdout)
                .map_err(|err| {
                    DoudouError::new(
                        "IO_ERROR",
                        format!("Failed opening broker stdout log: {err}"),
                    )
                })?;
            let stderr = OpenOptions::new()
                .create(true)
                .append(true)
                .open(&self.paths.broker_stderr)
                .map_err(|err| {
                    DoudouError::new(
                        "IO_ERROR",
                        format!("Failed opening broker stderr log: {err}"),
                    )
                })?;

            let mut cmd = Command::new(&launcher.executable);
            cmd.args(&launcher.prefix_args)
                .args([
                    "--home",
                    &self.home.display().to_string(),
                    "--data-root",
                    &self.data_root.display().to_string(),
                    "--profile",
                    &self.profile_name,
                    "--idle-timeout",
                    &idle_seconds,
                ])
                .current_dir(&self.data_root)
                .stdin(Stdio::null())
                .stdout(Stdio::from(stdout))
                .stderr(Stdio::from(stderr));
            if self.fake_browser {
                cmd.arg("--fake-browser");
            }
            #[cfg(windows)]
            {
                use std::os::windows::process::CommandExt as _;
                const CREATE_NO_WINDOW: u32 = 0x0800_0000;
                const CREATE_NEW_PROCESS_GROUP: u32 = 0x0000_0200;
                cmd.creation_flags(CREATE_NO_WINDOW | CREATE_NEW_PROCESS_GROUP | extra_flags);
            }
            #[cfg(unix)]
            {
                use std::os::unix::process::CommandExt as _;
                let _ = extra_flags;
                // Detach the long-lived broker into its own process group so parent shell/agent
                // teardown signals (SIGINT/SIGHUP) do not kill an active headless auth session.
                cmd.process_group(0);
            }
            #[cfg(not(any(windows, unix)))]
            let _ = extra_flags;
            Ok(cmd)
        };

        #[cfg(windows)]
        let mut child = {
            const CREATE_BREAKAWAY_FROM_JOB: u32 = 0x0100_0000;
            match build_cmd(CREATE_BREAKAWAY_FROM_JOB)?.spawn() {
                Ok(child) => child,
                Err(err) if err.raw_os_error() == Some(5) => {
                    build_cmd(0)?.spawn().map_err(|fallback_err| {
                        DoudouError::new(
                            "BROKER_START_FAILED",
                            format!("Failed spawning broker process: {fallback_err}"),
                        )
                    })?
                }
                Err(err) => {
                    return Err(DoudouError::new(
                        "BROKER_START_FAILED",
                        format!("Failed spawning broker process: {err}"),
                    ));
                }
            }
        };

        #[cfg(not(windows))]
        let mut child = build_cmd(0)?.spawn().map_err(|err| {
            DoudouError::new(
                "BROKER_START_FAILED",
                format!("Failed spawning broker process: {err}"),
            )
        })?;
        *self
            .launcher_process_identity
            .lock()
            .expect("launcher_process_identity lock poisoned") = process_identity(child.id());

        let deadline = Instant::now() + self.start_timeout;
        let mut poll_ms = 5u64;
        while Instant::now() < deadline {
            if let Some(desc) = self.descriptor() {
                return Ok(desc);
            }
            if let Ok(Some(status)) = child.try_wait() {
                // Another broker process may have raced us and published its descriptor.
                if let Some(desc) = self.descriptor() {
                    return Ok(desc);
                }
                let tail = read_tail_lossy(&self.paths.broker_stderr, 4000);
                return Err(DoudouError::new(
                    "BROKER_START_FAILED",
                    format!("The Profile broker exited before becoming ready (status: {status})."),
                )
                .with_details(json!({
                    "exit_code": status.code(),
                    "stderr_tail": tail,
                })));
            }
            tokio::time::sleep(Duration::from_millis(poll_ms)).await;
            poll_ms = (poll_ms * 2).min(100);
        }

        let tail = read_tail_lossy(&self.paths.broker_stderr, 4000);
        Err(DoudouError::new(
            "BROKER_START_TIMEOUT",
            "The Profile broker did not become ready before the timeout.",
        )
        .with_details(json!({ "stderr_tail": tail })))
    }

    /// Send one RPC request to this profile's broker (auto-starting it when `start` is `true`).
    pub async fn request_async(
        &self,
        command: &str,
        params: Value,
        semantics: CommandSemantics,
        request_id: Option<&str>,
        start: bool,
    ) -> Result<Value> {
        self.request_async_with_timeout(command, params, semantics, request_id, start, None)
            .await
    }

    /// Send one RPC request to this profile's broker with an explicit total command timeout override.
    pub async fn request_async_with_timeout(
        &self,
        command: &str,
        params: Value,
        semantics: CommandSemantics,
        request_id: Option<&str>,
        start: bool,
        timeout_override_seconds: Option<f64>,
    ) -> Result<Value> {
        let descriptor = if start {
            self.ensure_started().await?
        } else {
            self.descriptor().ok_or_else(|| {
                DoudouError::new("BROKER_NOT_RUNNING", "The Profile broker is not running.")
            })?
        };

        let host = descriptor
            .pointer("/endpoint/host")
            .and_then(Value::as_str)
            .ok_or_else(|| {
                DoudouError::new(
                    "BROKER_DESCRIPTOR_INVALID",
                    "Broker descriptor missing host.",
                )
            })?;
        let port = descriptor
            .pointer("/endpoint/port")
            .and_then(Value::as_u64)
            .and_then(|v| u16::try_from(v).ok())
            .ok_or_else(|| {
                DoudouError::new(
                    "BROKER_DESCRIPTOR_INVALID",
                    "Broker descriptor missing port.",
                )
            })?;
        let token = self.token().await?;

        Self::send_to_endpoint_with_options(
            host,
            port,
            &token,
            command,
            params,
            semantics,
            request_id,
            Some(&self.data_root),
            timeout_override_seconds,
        )
        .await
    }

    /// Send a single framed JSON-line request directly to `(host, port)` with `token`.
    ///
    /// Enforces [`BROKER_RESPONSE_LIMIT_BYTES`] (16 MiB) and never replays write requests.
    pub async fn send_to_endpoint(
        host: &str,
        port: u16,
        token: &str,
        command: &str,
        params: Value,
        semantics: CommandSemantics,
        request_id: Option<&str>,
    ) -> Result<Value> {
        Self::send_to_endpoint_with_options(
            host, port, token, command, params, semantics, request_id, None, None,
        )
        .await
    }

    #[allow(clippy::too_many_arguments)]
    async fn send_to_endpoint_with_options(
        host: &str,
        port: u16,
        token: &str,
        command: &str,
        params: Value,
        semantics: CommandSemantics,
        request_id: Option<&str>,
        data_root: Option<&Path>,
        timeout_override_seconds: Option<f64>,
    ) -> Result<Value> {
        let req_id = request_id.map_or_else(|| random_id("request"), ToOwned::to_owned);
        let timeout_secs = timeout_override_seconds
            .filter(|v| v.is_finite())
            .unwrap_or_else(|| command_timeout_seconds(command, &params))
            .clamp(MIN_COMMAND_TIMEOUT_SECONDS, MAX_COMMAND_TIMEOUT_SECONDS);
        let mut payload = json!({
            "token": token,
            "request_id": req_id,
            "command": command,
            "semantics": semantics.as_str(),
            "params": params,
            "command_timeout_seconds": timeout_secs,
        });
        if let Some(root) = data_root
            && let Some(obj) = payload.as_object_mut()
        {
            obj.insert("data_root".to_owned(), json!(root.display().to_string()));
        }

        let connect_result = if let Ok(ip) = host.parse::<std::net::IpAddr>() {
            TcpStream::connect(std::net::SocketAddr::new(ip, port)).await
        } else {
            TcpStream::connect((host, port)).await
        };
        let stream = connect_result.map_err(|err| {
            // Connecting to the local broker TCP socket happens strictly before any request bytes
            // are transmitted (`write_started` is guaranteed `false`).
            DoudouError::new(
                "BROKER_CONNECT_FAILED",
                format!("Failed connecting to broker at {host}:{port}: {err}"),
            )
            .with_details(json!({
                "request_id": req_id,
                "write_started": false,
            }))
        })?;
        let _ = stream.set_nodelay(true);

        let (read_half, mut write_half) = stream.into_split();
        let mut encoded = serde_json::to_vec(&payload).map_err(|err| {
            DoudouError::new(
                "JSON_SERIALIZE_ERROR",
                format!("Failed serializing broker request: {err}"),
            )
        })?;
        encoded.push(b'\n');

        write_half.write_all(&encoded).await.map_err(|err| {
            if semantics == CommandSemantics::Write {
                DoudouError::new(
                    "WRITE_RESULT_UNKNOWN",
                    "The broker write connection failed; the request was not replayed.",
                )
                .with_details(json!({ "request_id": req_id, "write_started": true }))
            } else {
                DoudouError::new(
                    "BROKER_IO_ERROR",
                    format!("Failed writing broker request: {err}"),
                )
            }
        })?;
        let _ = write_half.flush().await;

        let mut reader = BufReader::new(read_half);
        let read_timeout = Duration::from_secs_f64(timeout_secs + 5.0);
        let read_result = tokio::time::timeout(
            read_timeout,
            read_bounded_line(&mut reader, BROKER_RESPONSE_LIMIT_BYTES),
        )
        .await;

        // Always shut down the write half cleanly so the server sees EOF.
        let _ = write_half.shutdown().await;

        let line = match read_result {
            Err(_) => {
                if semantics == CommandSemantics::Write {
                    return Err(DoudouError::new(
                        "WRITE_RESULT_UNKNOWN",
                        "The broker response timed out after a write may have started; it was not replayed.",
                    )
                    .with_details(json!({
                        "request_id": req_id,
                        "timeout_seconds": timeout_secs,
                        "write_started": true,
                    })));
                }
                return Err(DoudouError::new(
                    "BROKER_COMMAND_TIMEOUT",
                    "The broker response exceeded its total time limit.",
                )
                .with_details(json!({
                    "request_id": req_id,
                    "timeout_seconds": timeout_secs,
                })));
            }
            Ok(Err(err)) if err.code == "BROKER_FRAME_TOO_LARGE" => {
                if semantics == CommandSemantics::Write {
                    return Err(DoudouError::new(
                        "WRITE_RESULT_UNKNOWN",
                        "The broker response exceeded the client limit after the write started; it was not replayed.",
                    )
                    .with_details(json!({
                        "request_id": req_id,
                        "response_limit_bytes": BROKER_RESPONSE_LIMIT_BYTES,
                        "write_started": true,
                    })));
                }
                return Err(DoudouError::new(
                    "BROKER_RESPONSE_TOO_LARGE",
                    "The broker response exceeded the client limit.",
                )
                .with_details(json!({
                    "request_id": req_id,
                    "response_limit_bytes": BROKER_RESPONSE_LIMIT_BYTES,
                })));
            }
            Ok(Err(err)) => return Err(err),
            Ok(Ok(None)) => {
                if semantics == CommandSemantics::Write {
                    return Err(DoudouError::new(
                        "WRITE_RESULT_UNKNOWN",
                        "The broker disconnected after the write started; the request was not replayed.",
                    )
                    .with_details(json!({ "request_id": req_id, "write_started": true })));
                }
                return Err(DoudouError::new(
                    "BROKER_DISCONNECTED",
                    "The broker disconnected before returning a response.",
                ));
            }
            Ok(Ok(Some(bytes))) => bytes,
        };

        let response: Value = serde_json::from_slice(&line).map_err(|err| {
            DoudouError::new(
                "BROKER_RESPONSE_INVALID",
                format!("Broker returned invalid JSON response: {err}"),
            )
        })?;

        if !response.get("ok").and_then(Value::as_bool).unwrap_or(false) {
            let error = response.get("error").unwrap_or(&Value::Null);
            let code = error
                .get("code")
                .and_then(Value::as_str)
                .unwrap_or("BROKER_REQUEST_FAILED");
            let message = error
                .get("message")
                .and_then(Value::as_str)
                .unwrap_or("Broker request failed.");
            let mut out = DoudouError::new(code, message);
            if let Some(details) = error.get("details").filter(|v| !v.is_null()) {
                out = out.with_details(details.clone());
            }
            return Err(out);
        }

        Ok(response)
    }

    /// Wait until the broker descriptor, lock file, and observed OS process have all exited.
    pub async fn wait_stopped(&self, timeout: Duration) -> bool {
        let deadline = Instant::now() + timeout;
        while Instant::now() < deadline {
            let last_stopped = {
                let expected = self
                    .last_process_identity
                    .lock()
                    .expect("last_process_identity lock poisoned")
                    .clone();
                match expected {
                    // If the broker ran in-process (same PID as the caller), judge by descriptor + lock cleanup.
                    Some(exp) if exp.pid == std::process::id() => true,
                    Some(exp) => !same_process(Some(&exp), process_identity(exp.pid).as_ref()),
                    None => true,
                }
            };
            let launcher_stopped = {
                let expected = self
                    .launcher_process_identity
                    .lock()
                    .expect("launcher_process_identity lock poisoned")
                    .clone();
                match expected {
                    Some(exp) if exp.pid == std::process::id() => true,
                    Some(exp) => !same_process(Some(&exp), process_identity(exp.pid).as_ref()),
                    None => true,
                }
            };
            if !self.paths.broker_descriptor.exists()
                && !self.paths.lock.exists()
                && last_stopped
                && launcher_stopped
            {
                return true;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        false
    }
}

/// Read up to the last `max_bytes` of `path` safely without panicking on UTF-8 character boundaries.
fn read_tail_lossy(path: &Path, max_bytes: usize) -> String {
    use std::io::{Read as _, Seek as _, SeekFrom};

    let Ok(mut file) = fs::File::open(path) else {
        return String::new();
    };
    let Ok(len) = file.metadata().map(|m| m.len()) else {
        return String::new();
    };
    let start = len.saturating_sub(max_bytes as u64);
    if start > 0 && file.seek(SeekFrom::Start(start)).is_err() {
        return String::new();
    }
    let mut buf = Vec::with_capacity(max_bytes.min(len as usize));
    if file.read_to_end(&mut buf).is_err() {
        return String::new();
    }
    // If we sliced into the middle of a multi-byte UTF-8 sequence, skip up to 3 continuation bytes.
    let mut skip = 0;
    while skip < buf.len().min(3) && (buf[skip] & 0b1100_0000) == 0b1000_0000 {
        skip += 1;
    }
    String::from_utf8_lossy(&buf[skip..]).into_owned()
}

#[cfg(test)]
mod tests {
    use super::*;
    use doudou_storage::create_profile;
    use tempfile::tempdir;

    #[test]
    fn read_tail_lossy_handles_multibyte_chinese_boundary_without_panic() {
        let dir = tempdir().expect("tempdir");
        let path = dir.path().join("broker.stderr.log");
        // Each Chinese character is 3 UTF-8 bytes; 2000 chars = 6000 bytes so 4000 lands mid-char.
        let content = "中文错误日志".repeat(350);
        fs::write(&path, &content).expect("write stderr log");
        let tail = read_tail_lossy(&path, 4000);
        assert_ne!(tail, "");
        assert!(tail.len() <= 4000);
        assert!(tail.ends_with("中文错误日志"));
    }

    #[tokio::test]
    async fn ensure_started_fails_fast_when_child_exits_early() {
        let dir = tempdir().expect("tempdir");
        let home = dir.path().join("home");
        let data_root = dir.path().join("data");
        let _ = create_profile(&home, &data_root, "work", Some("Work")).expect("create profile");

        #[cfg(windows)]
        let launcher = BrokerLauncher {
            executable: PathBuf::from("cmd.exe"),
            prefix_args: vec!["/C".to_owned(), "exit 7".to_owned()],
        };
        #[cfg(not(windows))]
        let launcher = BrokerLauncher {
            executable: PathBuf::from("sh"),
            prefix_args: vec!["-c".to_owned(), "exit 7".to_owned()],
        };

        let client = BrokerClient::new(&home, &data_root, "work")
            .expect("client")
            .with_launcher(launcher)
            .with_start_timeout(Duration::from_secs(30));

        let started = Instant::now();
        let err = client
            .ensure_started()
            .await
            .expect_err("early exit must fail fast");
        assert_eq!(err.code, "BROKER_START_FAILED");
        assert!(
            started.elapsed() < Duration::from_secs(5),
            "should fail fast instead of waiting 30s, elapsed={:?}",
            started.elapsed()
        );
    }
}
