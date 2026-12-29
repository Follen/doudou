//! Command-line argument tree for `doudou` with rich self-describing help,
//! examples, aliases, and error-code guidance.

use std::path::PathBuf;

use clap::{Args, Parser, Subcommand, ValueEnum};

/// Root CLI definition for `doudou`.
#[derive(Debug, Parser)]
#[command(
    name = "doudou",
    version,
    about = "Self-describing Douyin Chrome CDP CLI for chat, video, profile, and broker automation.",
    long_about = "Doudou controls local Chrome profiles over native Rust CDP (never invoking Runtime.enable) to read Douyin group/direct chats, stranger message requests, images, users, videos, and comments, and to execute confirmed two-phase protocol and UI writes.\n\nStorage boundaries:\n  - Browser profiles & broker state live in OS AppData (%LOCALAPPDATA%\\doudou, ~/Library/Application Support/doudou, or ~/.local/share/doudou), overridable via --home or DOUDOU_HOME.\n  - Collected chats, media, write plans, receipts, and diagnostics live under <data-root>/message/profiles/<name>/, defaulting to <doudou_home> (OS AppData) and overridable via --data-root or DOUDOU_DATA_ROOT.\n\nOutput contract:\n  - All runtime commands emit compact NDJSON lines on stdout: started -> result (or error).\n  - Discovery commands (`cli search`, `cli schema`) output directly for fast agent and human inspection.",
    after_help = "QUICK START:\n  doudou doctor\n  doudou profile list\n  doudou profile create --profile work --display-name \"Work\"\n  doudou session login --profile work\n  doudou conversations refresh --profile work --kind all --inbox all\n  doudou cli search \"send\"\n  doudou cli schema protocol send",
    propagate_version = true
)]
pub struct Cli {
    /// Override user-level Doudou home directory (defaults to `DOUDOU_HOME` or OS `AppData`).
    #[arg(
        long,
        global = true,
        value_name = "DIR",
        help_heading = "Global Options",
        help = "Override user-level Doudou AppData home (profiles/ and brokers/)",
        long_help = "Override the user-level Doudou home directory holding browser profiles (profiles/<name>/) and global broker registrations (brokers/). Priority: --home > DOUDOU_HOME > OS AppData (%LOCALAPPDATA%\\doudou, ~/Library/Application Support/doudou, ~/.local/share/doudou)."
    )]
    pub home: Option<PathBuf>,

    /// Override business data root (defaults to `DOUDOU_DATA_ROOT` or `<doudou_home>`).
    #[arg(
        long = "data-root",
        global = true,
        value_name = "DIR",
        help_heading = "Global Options",
        help = "Override business data root (message/profiles/<name>/; defaults to --home / OS AppData)",
        long_help = "Override the business data root where message/profiles/<name>/ records, media, write plans, receipts, and diagnostics are stored. Priority: --data-root > DOUDOU_DATA_ROOT > <doudou_home> (OS AppData)."
    )]
    pub data_root: Option<PathBuf>,

    /// Additional Chrome launch flags (e.g. `--no-sandbox --disable-gpu`); also read from `DOUDOU_CHROME_FLAGS`.
    #[arg(
        long = "chrome-flags",
        global = true,
        allow_hyphen_values = true,
        value_name = "FLAGS",
        help_heading = "Global Options",
        help = "Extra Chrome launch flags (or set DOUDOU_CHROME_FLAGS); root auto-adds --no-sandbox",
        long_help = "Whitespace-separated extra CLI flags forwarded when launching Chrome (also read from DOUDOU_CHROME_FLAGS). Running as root on Unix automatically appends --no-sandbox and --disable-dev-shm-usage. --enable-automation is always rejected."
    )]
    pub chrome_flags: Option<String>,

    /// Subcommand to execute.
    #[command(subcommand)]
    pub command: Commands,
}

/// Top-level `doudou` commands.
#[derive(Debug, Subcommand)]
pub enum Commands {
    /// Inspect runtime readiness, OS AppData/data-root writability, Chrome discovery, profiles, and brokers.
    #[command(
        long_about = "Check environment health before operating on profiles. Verifies OS AppData (--home / DOUDOU_HOME) and --data-root (DOUDOU_DATA_ROOT, defaulting to <doudou_home>) writability, discovers local Chrome/Chromium/Edge binaries, lists profiles and active brokers, and optionally runs a live headless Chrome CDP launch probe without Runtime.enable.\n\nRejects legacy Profile/ directory casing with LEGACY_UNSUPPORTED before probing.",
        after_help = "EXAMPLES:\n  doudou doctor\n  doudou doctor --launch-probe\n  doudou doctor --profile work --chrome-binary \"C:\\Program Files\\Google\\Chrome\\Application\\chrome.exe\"\n\nERROR CODES: LEGACY_UNSUPPORTED, CHROME_NOT_FOUND, CHROME_LAUNCH_FAILED, CDP_CONNECT_FAILED, PROFILE_NOT_FOUND"
    )]
    Doctor(DoctorArgs),

    /// Create, list, inspect, log in, or delete Chrome profiles in OS `AppData`.
    #[command(
        long_about = "Manage isolated Douyin Chrome profiles stored under <doudou_home>/profiles/<name>/ (schema doudou.profile.v3, runtime chrome-rust, chrome-config.json). Collected records live under <data_root>/message/profiles/<name>/ (defaulting to <doudou_home>).",
        after_help = "EXAMPLES:\n  doudou profile list\n  doudou profile create --profile work --display-name \"Work Account\"\n  doudou profile status --profile work\n  doudou profile login --profile work --timeout 600\n  doudou profile delete --profile work --with-messages\n\nERROR CODES: PROFILE_EXISTS, PROFILE_NOT_FOUND, PROFILE_LOCKED, PROFILE_METADATA_MISMATCH, LEGACY_UNSUPPORTED"
    )]
    Profile {
        /// Profile operation to execute.
        #[command(subcommand)]
        command: ProfileCommand,
    },

    /// Check login/IM status, refresh IM initialization, run interactive login, or close a profile session.
    #[command(
        long_about = "Control the authenticated Douyin browser session for a profile. Supports checking browser/login/verification/IM-init status, refreshing IM initialization without re-login, launching interactive headed login takeover, or cleanly closing the session.",
        after_help = "EXAMPLES:\n  doudou session status --profile work\n  doudou session refresh --profile work\n  doudou session login --profile work --timeout 600\n  doudou session close --profile work\n\nERROR CODES: AUTH_LOGIN_REQUIRED, LOGIN_REQUIRED, VERIFICATION_REQUIRED, PROFILE_NOT_FOUND, BROKER_NOT_RUNNING"
    )]
    Session {
        /// Session operation to execute.
        #[command(subcommand)]
        command: SessionCommand,
    },

    /// Inspect, ping, start, stop, or serve per-profile loopback TCP broker processes.
    #[command(
        long_about = "Manage long-lived per-profile broker processes registered in <doudou_home>/brokers/. Normal read/write commands auto-start their broker via `doudou broker serve`; use these commands for explicit lifecycle inspection or shutdown.",
        after_help = "EXAMPLES:\n  doudou broker list\n  doudou broker status --profile work\n  doudou broker ping --profile work\n  doudou broker stop --profile work\n  doudou broker stop-all\n\nERROR CODES: BROKER_NOT_RUNNING, BROKER_START_FAILED, BROKER_START_TIMEOUT, BROKER_STOP_TIMEOUT, BROKER_AUTH_FAILED"
    )]
    Broker {
        /// Broker operation to execute.
        #[command(subcommand)]
        command: BrokerCommand,
    },

    /// Refresh, resolve, or select Douyin IM conversations (established chats and stranger message requests).
    #[command(
        long_about = "Query Douyin IM conversations from the authenticated browser protocol context. Supports filtering by conversation kind (all|group|direct) and inbox source (all|established|request for stranger message requests). Stranger requests are strictly read-only.",
        after_help = "EXAMPLES:\n  doudou conversations refresh --profile work --kind all --inbox all\n  doudou conversations refresh --profile work --inbox request --force\n  doudou conversations resolve --profile work --target \"Alpha Team\"\n  doudou conversations select --profile work --selection \"1,3-5\" --refreshed-at 2026-11-25T00:00:00.000Z\n\nERROR CODES: RECIPIENT_NOT_FOUND, CONVERSATION_AMBIGUOUS, CONVERSATION_SNAPSHOT_DRIFTED, INVALID_CONVERSATION_RANGE, CONVERSATION_NUMBER_OUT_OF_RANGE"
    )]
    Conversations {
        /// Conversation operation to execute.
        #[command(subcommand)]
        command: ConversationsCommand,
    },

    /// Collect historical and recent messages (plus encrypted images) for a single conversation.
    #[command(
        long_about = "Collect messages for one conversation at a time via Douyin IM Protobuf reads (including stranger request inbox cmd 1002). Defaults to local midnight through now when --from and --to are omitted.",
        after_help = "EXAMPLES:\n  doudou messages collect --profile work --conversation \"Alpha Team\"\n  doudou messages collect --profile work --conversation 0:1:10:20 --from 2026-11-25T00:00:00+08:00 --to 2026-11-25T23:59:59+08:00 --max-pages 50\n  doudou messages collect --profile work --conversation \"Alpha Team\" --skip-images\n\nERROR CODES: RECIPIENT_NOT_FOUND, CONVERSATION_AMBIGUOUS, MEDIA_MD5_MISMATCH, PROTOCOL_SCHEMA_DRIFTED, RATE_LIMITED"
    )]
    Messages {
        /// Message operation to execute.
        #[command(subcommand)]
        command: MessagesCommand,
    },

    /// Two-phase chat writes (send, send-batch, reply) and headed protocol traffic capture.
    #[command(
        long_about = "Create and confirm single-use write plans for chat text, image, reply, and batch messages, or capture a live Protobuf send exchange for diagnostics.\n\nTwo-phase safety: omit --confirm to create a preview plan; after user confirmation, re-run with --confirm --plan-id <id>. Never retry WRITE_RESULT_UNKNOWN automatically; verify with read-only `messages collect` first.",
        after_help = "EXAMPLES:\n  doudou protocol send --profile work --recipient \"Alpha Team\" --text \"Hello\"\n  doudou protocol send --profile work --recipient \"Alpha Team\" --image ./photo.png\n  doudou protocol send --profile work --confirm --plan-id plan-...\n  doudou protocol reply --profile work --recipient \"Alpha Team\" --message msg-1 --text \"Got it\"\n  doudou protocol send-batch --profile work --conversation-ids \"id1,id2\" --text \"Notice\"\n  doudou protocol capture --profile work --timeout 300\n\nERROR CODES: PLAN_ID_REQUIRED, PLAN_NOT_FOUND, PLAN_EXPIRED, PLAN_DRIFTED, PLAN_ALREADY_USED, STRANGER_WRITE_UNSUPPORTED, MENTION_REQUIRES_GROUP, WRITE_RESULT_UNKNOWN"
    )]
    Protocol {
        /// Protocol write or capture operation.
        #[command(subcommand)]
        command: ProtocolCommand,
    },

    /// Chat interaction writes (like, send, reply, send-batch/batch) and chat UI diagnostics.
    #[command(
        long_about = "Execute two-phase chat message likes, sends, replies, batch sends, or chat page UI diagnostics. Every write command generates a single-use preview plan unless --confirm --plan-id <id> is passed.",
        after_help = "EXAMPLES:\n  doudou chat like --profile work --conversation \"Alpha Team\" --message msg-123\n  doudou chat like --profile work --confirm --plan-id plan-...\n  doudou chat send --profile work --recipient \"Alpha Team\" --text \"Hi\"\n  doudou chat diagnose --profile work --conversation \"Alpha Team\"\n\nERROR CODES: PLAN_ID_REQUIRED, PLAN_ALREADY_USED, STRANGER_WRITE_UNSUPPORTED, MESSAGE_TARGET_NOT_VISIBLE, WRITE_RESULT_UNKNOWN, PAGE_ADAPTER_DRIFTED"
    )]
    Chat {
        /// Chat operation to execute.
        #[command(subcommand)]
        command: ChatCommand,
    },

    /// Monitor Douyin live broadcasts (special-follow / live-push readiness check, dual-channel WS + fallback watch).
    #[command(
        long_about = "Check anchor special-follow / live-push notification readiness and monitor live-stream start/end events via dual-channel delivery: fast-path WebSocket pushes (`frontier-pc`, `bytelink100-ws`, and optional `frontier-im` live share cards) combined with chunked fallback HTTP polling (`check_user_live_status` / `webcast/web/feed/follow`).",
        after_help = "EXAMPLES:\n  doudou live status --profile work --uid 77559066785\n  doudou live status --profile work\n  doudou live watch --profile work --uid 77559066785 --follow\n  doudou live watch --profile work --target Rurutia.wow --poll-interval 20 --follow\n\nERROR CODES: INVALID_PARAMS, LIVE_STATUS_CHECK_FAILED, LIVE_FEED_FOLLOW_FAILED, LIVE_PROFILE_FAILED, AUTH_LOGIN_REQUIRED, VERIFICATION_REQUIRED"
    )]
    Live {
        /// Live monitoring operation to execute.
        #[command(subcommand)]
        command: LiveCommand,
    },

    /// Resolve a Douyin ID (`unique_id`) into structured identity metadata (uid, `sec_uid`, nickname).
    #[command(
        long_about = "Resolve a Douyin ID (`unique_id`) to its canonical `sec_uid`, `uid`, and profile metadata. Fails closed with LEGACY_UNSUPPORTED if unversioned legacy identity records exist under the profile.",
        after_help = "EXAMPLES:\n  doudou identity resolve --profile work --douyin-id Rurutia.wow\n\nERROR CODES: LEGACY_UNSUPPORTED, IDENTITY_NOT_FOUND, PROTOCOL_SCHEMA_DRIFTED, RATE_LIMITED"
    )]
    Identity {
        /// Identity operation to execute.
        #[command(subcommand)]
        command: IdentityCommand,
    },

    /// Collect all videos published by a Douyin user identified by --douyin-id.
    #[command(
        long_about = "Collect a user's video list into <data_root>/message/profiles/<name>/content/users/<sec_uid>/. Uses cached identity when available or resolves --douyin-id automatically.",
        after_help = "EXAMPLES:\n  doudou videos collect --profile work --douyin-id Rurutia.wow --max-pages 100\n\nERROR CODES: IDENTITY_NOT_FOUND, PROTOCOL_SCHEMA_DRIFTED, RATE_LIMITED, VERIFICATION_REQUIRED"
    )]
    Videos {
        /// User videos operation to execute.
        #[command(subcommand)]
        command: VideosCommand,
    },

    /// Publish videos, list Creator Studio works, collect details/comments, or run confirmed comment/like writes.
    #[command(
        long_about = "End-to-end Douyin video workflows: two-phase confirmed Creator Studio video publishing (with covers, hashtags, visibility, scheduling, POI, mix, chapters, declarations), Creator Studio works readback, single-video detail/comment tree collection, and confirmed comment/reply/like writes.",
        after_help = "EXAMPLES:\n  doudou video publish --profile work --file demo.mp4 --title \"标题\" --tags 旅行,美食   # 预览发布（默认私密）\n  doudou video publish --profile work --confirm --plan-id plan-...                      # 确认单次发布\n  doudou video works --profile work --count 20                                          # 查看创作者作品列表\n  doudou video collect --profile work --sec-uid MS4w... --aweme-id 7300000000000000000  # 采集视频与评论\n  doudou video comment --profile work --sec-uid MS4w... --aweme-id 7300... --text \"赞\"\n\nERROR CODES: VIDEO_FILE_NOT_FOUND, CREATOR_AUTH_UNAVAILABLE, UPLOAD_FAILED, TRANSCODE_TIMEOUT, WRITE_VERIFICATION_REQUIRED, VIDEO_WRITE_FAILED, VIDEO_TARGET_REQUIRED, COMMENT_TEXT_REQUIRED, PLAN_ID_REQUIRED, PLAN_ALREADY_USED, WRITE_RESULT_UNKNOWN"
    )]
    Video {
        /// Video operation to execute.
        #[command(subcommand)]
        command: VideoCommand,
    },

    /// Probe live Douyin page UI components and detect DOM/selector adapter drift.
    #[command(
        name = "page-doctor",
        visible_aliases = ["ui-probe", "diagnose"],
        long_about = "Run bounded UI component contract checks against the current Douyin chat or video page and persist a diagnostic report under diagnostics/page-doctor/. Passing --conversation opens that chat and validates composer/send controls without typing or sending.",
        after_help = "EXAMPLES:\n  doudou page-doctor --profile work\n  doudou page-doctor --profile work --conversation \"Alpha Team\"\n  doudou ui-probe --profile work\n\nERROR CODES: PAGE_ADAPTER_DRIFTED, PAGE_DOCTOR_STAGE_TIMEOUT, AUTH_LOGIN_REQUIRED, VERIFICATION_REQUIRED"
    )]
    PageDoctor(PageDoctorArgs),

    /// Self-describing CLI discovery: search commands, inspect the full command tree, dump JSON schema, or browse error codes.
    #[command(
        long_about = "Introspect the live `doudou` command tree directly from clap metadata. Use `cli search` (English or Chinese intent) to locate commands/flags/errors, `cli tree` for a one-shot overview of every subcommand, `cli schema` for machine-readable JSON schemas, and `cli errors` for the stable error code handbook.",
        after_help = "EXAMPLES:\n  doudou cli search \"发视频\"         # 按中文意图检索\n  doudou cli search \"send\" --json   # JSON 检索结果\n  doudou cli tree                   # 一览全部子命令\n  doudou cli tree --filter write    # 仅看两阶段写命令\n  doudou cli schema video publish   # 导出单命令 JSON Schema\n  doudou cli errors WRITE           # 查询写安全相关错误码"
    )]
    Cli {
        /// Introspection subcommand.
        #[command(subcommand)]
        command: CliMetaCommand,
    },

    /// Persistent read-only NDJSON stdio session: run multiple read commands in one process.
    #[command(
        long_about = "Read newline-delimited JSON requests from stdin ({\"id\": \"1\", \"args\": [\"doctor\"]}) and write one JSON response per line on stdout, reusing a single process and async runtime for fast multi-command agent sessions. Strictly restricted to read-only inspection and collection commands; writes and lifecycle commands must be invoked directly.",
        after_help = "EXAMPLES:\n  printf '{\"id\":\"1\",\"args\":[\"doctor\"]}\\n{\"id\":\"2\",\"args\":[\"profile\",\"list\"]}\\n' | doudou stdio\n\nERROR CODES: INVALID_JSON, INVALID_ARGUMENTS, STDIO_READ_ONLY"
    )]
    Stdio,
}

/// Arguments for `doudou doctor`.
#[derive(Debug, Args)]
pub struct DoctorArgs {
    /// Launch a real headless Chrome into a temp profile and verify isolated-world CDP eval without Runtime.enable.
    #[arg(long = "launch-probe", conflicts_with = "skip_launch")]
    pub launch_probe: bool,

    /// Legacy no-op alias kept for backwards compatibility with Python CLI invocations.
    #[arg(long = "skip-launch", hide = true)]
    pub skip_launch: bool,

    /// Optional explicit Chrome/Chromium/Edge binary path to validate and probe.
    #[arg(long = "chrome-binary", value_name = "PATH")]
    pub chrome_binary: Option<PathBuf>,

    /// Optional profile name to inspect alongside overall environment health.
    #[arg(long, value_name = "NAME")]
    pub profile: Option<String>,
}

/// Subcommands under `doudou profile`.
#[derive(Debug, Subcommand)]
pub enum ProfileCommand {
    /// List all current-schema (`doudou.profile.v3`) profiles with lock, chat, content, and write summaries.
    #[command(
        after_help = "EXAMPLE:\n  doudou profile list\n  doudou --home /tmp/doudou-home profile list"
    )]
    List,

    /// Create a new Chrome profile under `<doudou_home>/profiles/<name>/` and initialize project message folders.
    #[command(
        after_help = "EXAMPLE:\n  doudou profile create --profile work --display-name \"Work Account\""
    )]
    Create {
        /// Profile identifier (encoded safely for filesystem storage).
        #[arg(long, value_name = "NAME")]
        profile: String,

        /// Human-friendly display label stored in `profile.json`.
        #[arg(long = "display-name", value_name = "LABEL")]
        display_name: Option<String>,
    },

    /// Show profile metadata, storage paths (OS `AppData` + project records), and live broker status if running.
    #[command(
        visible_aliases = ["show", "info"],
        after_help = "EXAMPLE:\n  doudou profile status --profile work\n  doudou profile show --profile work"
    )]
    Status {
        /// Profile name.
        #[arg(long, value_name = "NAME")]
        profile: String,
    },

    /// Open a headed Chrome window for interactive Douyin login takeover and record verified login status.
    #[command(after_help = "EXAMPLE:\n  doudou profile login --profile work --timeout 600")]
    Login {
        /// Profile name.
        #[arg(long, value_name = "NAME")]
        profile: String,

        /// Maximum wait time in seconds for interactive login completion.
        #[arg(long, default_value_t = 600.0, value_name = "SECONDS")]
        timeout: f64,
    },

    /// Delete a profile from OS `AppData` (and optionally its project-local message records).
    #[command(
        after_help = "EXAMPLES:\n  doudou profile delete --profile work\n  doudou profile delete --profile work --with-messages"
    )]
    Delete {
        /// Profile name.
        #[arg(long, value_name = "NAME")]
        profile: String,

        /// Also delete `<data_root>/message/profiles/<name>/` collected records.
        #[arg(long = "with-messages")]
        with_messages: bool,
    },
}

/// Subcommands under `doudou session`.
#[derive(Debug, Subcommand)]
pub enum SessionCommand {
    /// Report browser mode, login state, visible verification challenge, IM init capture, and takeover status.
    #[command(after_help = "EXAMPLE:\n  doudou session status --profile work")]
    Status {
        /// Profile name.
        #[arg(long, value_name = "NAME")]
        profile: String,
    },

    /// Refresh Douyin IM initialization and conversation index without re-running interactive login.
    #[command(after_help = "EXAMPLE:\n  doudou session refresh --profile work")]
    Refresh {
        /// Profile name.
        #[arg(long, value_name = "NAME")]
        profile: String,
    },

    /// Switch to headed Chrome (or run headless QR login with `--headless`) and wait for user login.
    #[command(
        after_help = "EXAMPLES:\n  doudou session login --profile work --timeout 600\n  doudou session login --profile work --headless --timeout 180"
    )]
    Login {
        /// Profile name.
        #[arg(long, value_name = "NAME")]
        profile: String,

        /// Maximum wait time in seconds for login completion.
        #[arg(long, default_value_t = 600.0, value_name = "SECONDS")]
        timeout: f64,

        /// Keep Chrome headless, save the Douyin login QR PNG to disk, emit a `qr_code` event, and wait for scan completion.
        #[arg(long)]
        headless: bool,

        /// Print a scannable Unicode QR code to stderr (auto-enabled on interactive TTYs when `--headless` is set).
        #[arg(long = "terminal-qr")]
        terminal_qr: bool,
    },

    /// Non-blocking headless QR code and SMS authentication controls (ideal for agents, SSH, and servers).
    #[command(
        long_about = "Drive headless QR code and SMS login inside the profile's background broker without opening a local Chrome window.\n\nTypical agent/SSH flow:\n  1. `doudou session auth start --profile work` -> saves QR PNG and returns immediately while keeping the page alive.\n  2. Display the QR PNG to the user, or switch to SMS with `doudou session auth sms-send --profile work --phone <digits>`.\n  3. Poll with `doudou session auth status` / `wait`, or submit SMS code with `doudou session auth sms-verify --profile work --code <digits>`.",
        after_help = "EXAMPLES:\n  doudou session auth start --profile work\n  doudou session auth status --profile work\n  doudou session auth refresh-qr --profile work\n  doudou session auth sms-send --profile work --phone 13800138000\n  doudou session auth sms-verify --profile work --code-stdin\n  doudou session auth wait --profile work --timeout 180"
    )]
    Auth {
        /// Headless authentication operation.
        #[command(subcommand)]
        command: SessionAuthCommand,
    },

    /// Gracefully close the profile's active browser session and stop its broker process.
    #[command(after_help = "EXAMPLE:\n  doudou session close --profile work")]
    Close {
        /// Profile name.
        #[arg(long, value_name = "NAME")]
        profile: String,
    },
}

/// Subcommands under `doudou session auth`.
#[derive(Debug, Subcommand)]
pub enum SessionAuthCommand {
    /// Open Douyin in headless Chrome, save the login QR code PNG, and return immediately while keeping the page alive.
    #[command(after_help = "EXAMPLE:\n  doudou session auth start --profile work")]
    Start {
        /// Profile name.
        #[arg(long, value_name = "NAME")]
        profile: String,

        /// Force reloading the Douyin login page even if already on douyin.com.
        #[arg(long)]
        reload: bool,

        /// Print a scannable Unicode QR code to stderr while keeping stdout pure NDJSON.
        #[arg(long = "terminal-qr")]
        terminal_qr: bool,
    },

    /// Check live headless authentication status (`authenticated`, `qr_ready`, `qr_scanned`, `qr_expired`, `sms_required`, `verification_required`).
    #[command(after_help = "EXAMPLE:\n  doudou session auth status --profile work")]
    Status {
        /// Profile name.
        #[arg(long, value_name = "NAME")]
        profile: String,
    },

    /// Refresh an expired or stale login QR code in headless Chrome and save the updated PNG.
    #[command(
        name = "refresh-qr",
        after_help = "EXAMPLE:\n  doudou session auth refresh-qr --profile work"
    )]
    RefreshQr {
        /// Profile name.
        #[arg(long, value_name = "NAME")]
        profile: String,

        /// Print a scannable Unicode QR code to stderr while keeping stdout pure NDJSON.
        #[arg(long = "terminal-qr")]
        terminal_qr: bool,
    },

    /// Request an SMS verification code on the live headless login or secondary-verify modal.
    #[command(
        name = "sms-send",
        after_help = "EXAMPLES:\n  doudou session auth sms-send --profile work --phone 13800138000\n  doudou session auth sms-send --profile work"
    )]
    SmsSend {
        /// Profile name.
        #[arg(long, value_name = "NAME")]
        profile: String,

        /// Phone number to enter before clicking '获取验证码' (omit during secondary SMS verification when already prefilled).
        #[arg(long, value_name = "PHONE")]
        phone: Option<String>,
    },

    /// Submit a user-received SMS verification code on the live headless login or secondary-verify modal.
    #[command(
        name = "sms-verify",
        after_help = "EXAMPLES:\n  doudou session auth sms-verify --profile work --code 123456\n  echo 123456 | doudou session auth sms-verify --profile work --code-stdin"
    )]
    SmsVerify {
        /// Profile name.
        #[arg(long, value_name = "NAME")]
        profile: String,

        /// Verification code digits (prefer `--code-stdin` when calling from scripts/agents to avoid argv exposure).
        #[arg(long, value_name = "CODE", conflicts_with = "code_stdin")]
        code: Option<String>,

        /// Read the SMS verification code from standard input instead of command-line arguments.
        #[arg(long = "code-stdin")]
        code_stdin: bool,
    },

    /// Wait until the active headless QR/SMS session finishes authenticating, requests SMS, or expires.
    #[command(after_help = "EXAMPLE:\n  doudou session auth wait --profile work --timeout 180")]
    Wait {
        /// Profile name.
        #[arg(long, value_name = "NAME")]
        profile: String,

        /// Maximum wait time in seconds.
        #[arg(long, default_value_t = 180.0, value_name = "SECONDS")]
        timeout: f64,

        /// Disable automatic QR code refresh when the QR expires during wait.
        #[arg(long = "no-auto-refresh")]
        no_auto_refresh: bool,
    },

    /// Export authenticated Douyin session cookies (`doudou.auth-bundle.v1`) for transfer to a headless server or container.
    #[command(
        after_help = "EXAMPLES:\n  doudou session auth export --profile work --output ./douyin-auth.json\n  doudou session auth export --profile work --stdout | ssh server doudou session auth import --profile default --stdin"
    )]
    Export {
        /// Profile name.
        #[arg(long, value_name = "NAME")]
        profile: String,

        /// Write the `doudou.auth-bundle.v1` JSON file with `0600` permissions (stdout emits metadata only, never secrets).
        #[arg(long, value_name = "PATH", conflicts_with = "stdout")]
        output: Option<PathBuf>,

        /// Include the raw `doudou.auth-bundle.v1` JSON inside the result payload for piping directly into `session auth import --stdin`.
        #[arg(long)]
        stdout: bool,
    },

    /// Import a Douyin auth cookie bundle (`doudou.auth-bundle.v1` or cookie-editor JSON) into a profile and verify the live session.
    #[command(
        after_help = "EXAMPLES:\n  doudou session auth import --profile default --input ./douyin-auth.json\n  cat douyin-auth.json | doudou session auth import --profile default --stdin"
    )]
    Import {
        /// Profile name.
        #[arg(long, value_name = "NAME")]
        profile: String,

        /// Path to a `doudou.auth-bundle.v1` or browser cookie JSON file.
        #[arg(long, value_name = "PATH", conflicts_with = "stdin")]
        input: Option<PathBuf>,

        /// Read the cookie bundle JSON from standard input instead of a file path.
        #[arg(long)]
        stdin: bool,
    },
}

/// Subcommands under `doudou broker`.
#[derive(Debug, Subcommand)]
pub enum BrokerCommand {
    /// List all live brokers registered under `<doudou_home>/brokers/` and prune stale entries.
    #[command(after_help = "EXAMPLE:\n  doudou broker list")]
    List,

    /// Query broker status for one profile without auto-starting it.
    #[command(after_help = "EXAMPLE:\n  doudou broker status --profile work")]
    Status {
        /// Profile name.
        #[arg(long, value_name = "NAME")]
        profile: String,
    },

    /// Ping a profile's broker (auto-starting it if not yet running).
    #[command(after_help = "EXAMPLE:\n  doudou broker ping --profile work")]
    Ping {
        /// Profile name.
        #[arg(long, value_name = "NAME")]
        profile: String,
    },

    /// Gracefully stop a profile's running broker and wait until its lock and descriptor clear.
    #[command(after_help = "EXAMPLE:\n  doudou broker stop --profile work")]
    Stop {
        /// Profile name.
        #[arg(long, value_name = "NAME")]
        profile: String,
    },

    /// Gracefully stop every live broker registered under `<doudou_home>/brokers/`.
    #[command(name = "stop-all", after_help = "EXAMPLE:\n  doudou broker stop-all")]
    StopAll,

    /// Start a profile broker (optionally with an in-memory fake browser) and return its status.
    #[command(
        name = "test-start",
        after_help = "EXAMPLE:\n  doudou broker test-start --profile work --fake-browser"
    )]
    TestStart {
        /// Profile name.
        #[arg(long, value_name = "NAME")]
        profile: String,

        /// Run with an in-memory fake authenticated browser session instead of launching Chrome.
        #[arg(long = "fake-browser")]
        fake_browser: bool,
    },

    /// Run the per-profile loopback TCP broker server in the foreground (invoked by auto-launcher).
    #[command(
        long_about = "Serve the authenticated loopback TCP JSON-line broker for a single profile until idle timeout, shutdown RPC, or Ctrl-C. Invoked automatically by `BrokerLauncher` when runtime commands need a broker.",
        after_help = "EXAMPLE:\n  doudou broker serve --profile work --idle-timeout 1200"
    )]
    Serve {
        /// Profile name.
        #[arg(long, value_name = "NAME")]
        profile: String,

        /// Idle timeout in seconds before the broker exits automatically.
        #[arg(
            long = "idle-timeout",
            default_value_t = 1200.0,
            value_name = "SECONDS"
        )]
        idle_timeout: f64,

        /// Use an in-memory fake browser session instead of launching Chrome.
        #[arg(long = "fake-browser")]
        fake_browser: bool,

        /// Optional explicit Chrome executable override.
        #[arg(long = "chrome-binary", value_name = "PATH")]
        chrome_binary: Option<PathBuf>,
    },
}

/// Filter for conversation type.
#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum)]
pub enum ConversationKindFilter {
    /// Include both direct messages and group chats.
    All,
    /// Only group chats (`conversation_type = 2`).
    Group,
    /// Only direct messages (`conversation_type = 1`).
    Direct,
}

impl ConversationKindFilter {
    /// Return the wire protocol label expected by the broker.
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::All => "all",
            Self::Group => "group",
            Self::Direct => "direct",
        }
    }
}

/// Filter for conversation inbox source (established vs. stranger message requests).
#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum)]
pub enum InboxFilter {
    /// Merge established conversations and read-only stranger message requests.
    All,
    /// Only established conversations (writable).
    Established,
    /// Only stranger message requests (strictly read-only).
    Request,
}

impl InboxFilter {
    /// Return the wire protocol label expected by the broker.
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::All => "all",
            Self::Established => "established",
            Self::Request => "request",
        }
    }
}

/// Subcommands under `doudou conversations`.
#[derive(Debug, Subcommand)]
pub enum ConversationsCommand {
    /// Refresh and list conversations (established chats and stranger message requests).
    #[command(
        after_help = "EXAMPLES:\n  doudou conversations refresh --profile work --kind all --inbox all\n  doudou conversations refresh --profile work --kind group --inbox established --force\n  doudou conversations refresh --profile work --inbox request"
    )]
    Refresh {
        /// Profile name.
        #[arg(long, value_name = "NAME")]
        profile: String,

        /// Filter by conversation kind (`all`, `group`, `direct`).
        #[arg(long, value_enum, default_value_t = ConversationKindFilter::All)]
        kind: ConversationKindFilter,

        /// Filter by inbox source (`all`, `established`, `request` for stranger message requests).
        #[arg(long, value_enum, default_value_t = InboxFilter::All)]
        inbox: InboxFilter,

        /// Force a live protocol refresh even if the cached session index is fresh.
        #[arg(long)]
        force: bool,
    },

    /// Resolve a conversation ID or display name unambiguously against the conversation index.
    #[command(
        after_help = "EXAMPLE:\n  doudou conversations resolve --profile work --target \"Alpha Team\""
    )]
    Resolve {
        /// Profile name.
        #[arg(long, value_name = "NAME")]
        profile: String,

        /// Conversation ID or display name substring.
        #[arg(long, value_name = "ID_OR_NAME")]
        target: String,
    },

    /// Select numbered conversations from a specific `refreshed_at` snapshot (e.g. `1,3-5` or `all`).
    #[command(
        after_help = "EXAMPLE:\n  doudou conversations select --profile work --selection \"1,3-5\" --refreshed-at 2026-11-25T00:00:00.000Z"
    )]
    Select {
        /// Profile name.
        #[arg(long, value_name = "NAME")]
        profile: String,

        /// Selection expression (`all`, `全部`, or 1-based comma/range list like `1,3-5`).
        #[arg(long, value_name = "EXPR")]
        selection: String,

        /// Snapshot timestamp from `conversations refresh` to prevent index drift.
        #[arg(long = "refreshed-at", value_name = "RFC3339")]
        refreshed_at: String,
    },
}

/// Subcommands under `doudou messages`.
#[derive(Debug, Subcommand)]
pub enum MessagesCommand {
    /// Collect messages (and optionally decrypt/download images) for a single conversation.
    #[command(
        after_help = "EXAMPLES:\n  doudou messages collect --profile work --conversation \"Alpha Team\"\n  doudou messages collect --profile work --conversation 0:1:10:20 --from 2026-11-25T00:00:00+08:00 --to 2026-11-25T18:00:00+08:00 --max-pages 50 --skip-images"
    )]
    Collect {
        /// Profile name.
        #[arg(long, value_name = "NAME")]
        profile: String,

        /// Single conversation ID or unambiguous display name (stranger requests supported read-only).
        #[arg(long, value_name = "ID_OR_NAME")]
        conversation: String,

        /// Lower bound timestamp (RFC3339). Defaults with --to to local midnight through now.
        #[arg(long = "from", value_name = "RFC3339")]
        from_time: Option<String>,

        /// Upper bound timestamp (RFC3339). Defaults with --from to local midnight through now.
        #[arg(long = "to", value_name = "RFC3339")]
        to_time: Option<String>,

        /// Maximum pagination requests to fetch.
        #[arg(long = "max-pages", default_value_t = 100, value_name = "N")]
        max_pages: usize,

        /// Skip downloading and AES-GCM decrypting message images.
        #[arg(long = "skip-images")]
        skip_images: bool,
    },
}

/// Shared arguments for `protocol send` and `chat send`.
#[derive(Debug, Args)]
pub struct SendArgs {
    /// Profile name.
    #[arg(long, value_name = "NAME")]
    pub profile: String,

    /// Conversation display name or ID (alternative to --conversation-id).
    #[arg(long, value_name = "CONVERSATION")]
    pub recipient: Option<String>,

    /// Explicit conversation ID (takes precedence over --recipient).
    #[arg(long = "conversation-id", value_name = "ID")]
    pub conversation_id: Option<String>,

    /// Message text body to preview or send.
    #[arg(long, value_name = "TEXT")]
    pub text: Option<String>,

    /// Local image file path to attach and send (two-phase confirmed).
    #[arg(long, value_name = "PATH")]
    pub image: Option<PathBuf>,

    /// Local video file path (MP4) to encrypt, upload, and send (two-phase confirmed).
    #[arg(long, value_name = "PATH")]
    pub video: Option<PathBuf>,

    /// Optional JPEG cover image check-pic attached when sending `--video`.
    #[arg(long, value_name = "PATH")]
    pub cover: Option<PathBuf>,

    /// Group member UID(s) or display name(s) to `@mention` in a group text message (comma-separated or repeatable).
    #[arg(long = "at", action = clap::ArgAction::Append, value_name = "MEMBER")]
    pub at: Vec<String>,

    /// Optional message ID or text snippet to reply to.
    #[arg(long, value_name = "MESSAGE")]
    pub reply: Option<String>,

    /// Execute a previously created write plan once (requires --plan-id).
    #[arg(long)]
    pub confirm: bool,

    /// Single-use write plan ID returned by the preview step.
    #[arg(long = "plan-id", value_name = "ID")]
    pub plan_id: Option<String>,
}

/// Shared arguments for `protocol send-batch` and `chat send-batch`.
#[derive(Debug, Args)]
pub struct SendBatchArgs {
    /// Profile name.
    #[arg(long, value_name = "NAME")]
    pub profile: String,

    /// Comma-separated conversation names or IDs.
    #[arg(long, value_name = "CSV")]
    pub recipients: Option<String>,

    /// Comma-separated explicit conversation IDs (takes precedence over --recipients).
    #[arg(long = "conversation-ids", value_name = "CSV")]
    pub conversation_ids: Option<String>,

    /// Message text body sent to each target (spaced by >= 5s; stops on first failure).
    #[arg(long, value_name = "TEXT")]
    pub text: Option<String>,

    /// Execute a previously created batch write plan once (requires --plan-id).
    #[arg(long)]
    pub confirm: bool,

    /// Single-use batch write plan ID returned by the preview step.
    #[arg(long = "plan-id", value_name = "ID")]
    pub plan_id: Option<String>,
}

/// Shared arguments for `protocol reply` and `chat reply`.
#[derive(Debug, Args)]
pub struct ReplyArgs {
    /// Profile name.
    #[arg(long, value_name = "NAME")]
    pub profile: String,

    /// Conversation display name or ID.
    #[arg(long, value_name = "CONVERSATION")]
    pub recipient: Option<String>,

    /// Explicit conversation ID (takes precedence over --recipient).
    #[arg(long = "conversation-id", value_name = "ID")]
    pub conversation_id: Option<String>,

    /// Target message ID or unambiguous text snippet from collected records (required when previewing; omit with --confirm --plan-id).
    #[arg(long, value_name = "MESSAGE")]
    pub message: Option<String>,

    /// Reply text body (mutually exclusive with --image and --video).
    #[arg(long, value_name = "TEXT")]
    pub text: Option<String>,

    /// Local image file path to attach and send as a reply (mutually exclusive with --text and --video).
    #[arg(long, value_name = "PATH")]
    pub image: Option<PathBuf>,

    /// Local video file path (MP4) to attach and send as a reply (mutually exclusive with --text and --image).
    #[arg(long, value_name = "PATH")]
    pub video: Option<PathBuf>,

    /// Optional JPEG cover image check-pic attached when replying with `--video`.
    #[arg(long, value_name = "PATH")]
    pub cover: Option<PathBuf>,

    /// Group member UID(s) or display name(s) to `@mention` in a group text reply.
    #[arg(long = "at", action = clap::ArgAction::Append, value_name = "MEMBER")]
    pub at: Vec<String>,

    /// Execute a previously created reply write plan once (requires --plan-id).
    #[arg(long)]
    pub confirm: bool,

    /// Single-use write plan ID returned by the preview step.
    #[arg(long = "plan-id", value_name = "ID")]
    pub plan_id: Option<String>,
}

/// Subcommands under `doudou protocol`.
#[derive(Debug, Subcommand)]
pub enum ProtocolCommand {
    /// Preview or confirm sending a chat text, reply, or image message.
    #[command(
        after_help = "EXAMPLES:\n  doudou protocol send --profile work --recipient \"Alpha Team\" --text \"Hello\"\n  doudou protocol send --profile work --recipient \"Alpha Team\" --image ./photo.png\n  doudou protocol send --profile work --recipient \"Alpha Team\" --image ./photo.png --reply msg-1\n  doudou protocol send --profile work --confirm --plan-id plan-..."
    )]
    Send(SendArgs),

    /// Preview or confirm sending the same text message to multiple conversations sequentially.
    #[command(
        name = "send-batch",
        after_help = "EXAMPLES:\n  doudou protocol send-batch --profile work --conversation-ids \"id1,id2\" --text \"Notice\"\n  doudou protocol send-batch --profile work --confirm --plan-id plan-..."
    )]
    SendBatch(SendBatchArgs),

    /// Preview or confirm replying to a specific collected chat message.
    #[command(
        after_help = "EXAMPLES:\n  doudou protocol reply --profile work --recipient \"Alpha Team\" --message msg-1 --text \"Got it\"\n  doudou protocol reply --profile work --recipient \"Alpha Team\" --message msg-1 --image ./photo.png\n  doudou protocol reply --profile work --confirm --plan-id plan-..."
    )]
    Reply(ReplyArgs),

    /// Open headed Chrome and capture one real `/v1/message/send` Protobuf request/response pair.
    #[command(after_help = "EXAMPLE:\n  doudou protocol capture --profile work --timeout 300")]
    Capture {
        /// Profile name.
        #[arg(long, value_name = "NAME")]
        profile: String,

        /// Maximum wait time in seconds to observe one complete send exchange.
        #[arg(long, default_value_t = 600.0, value_name = "SECONDS")]
        timeout: f64,
    },
}

/// Arguments for `doudou chat like`.
#[derive(Debug, Args)]
pub struct ChatLikeArgs {
    /// Profile name.
    #[arg(long, value_name = "NAME")]
    pub profile: String,

    /// Conversation ID or unambiguous display name (must be established, not a stranger request).
    #[arg(long, value_name = "ID_OR_NAME")]
    pub conversation: Option<String>,

    /// Message ID or unambiguous text snippet from collected records.
    #[arg(long, value_name = "MESSAGE")]
    pub message: Option<String>,

    /// Remove the reaction instead of adding it (`remove = true`).
    #[arg(long)]
    pub unlike: bool,

    /// Custom IM reaction property key (defaults to `se:[爱心]`).
    #[arg(long, value_name = "KEY")]
    pub reaction: Option<String>,

    /// Execute a previously created like write plan once (requires --plan-id).
    #[arg(long)]
    pub confirm: bool,

    /// Single-use write plan ID returned by the preview step.
    #[arg(long = "plan-id", value_name = "ID")]
    pub plan_id: Option<String>,
}

/// Arguments for `doudou chat recall` and `doudou chat delete-message`.
#[derive(Debug, Args)]
pub struct ChatMessageTargetWriteArgs {
    /// Profile name.
    #[arg(long, value_name = "NAME")]
    pub profile: String,

    /// Conversation display name or ID.
    #[arg(long, value_name = "CONVERSATION")]
    pub conversation: Option<String>,

    /// Explicit conversation ID (takes precedence over --conversation).
    #[arg(long = "conversation-id", value_name = "ID")]
    pub conversation_id: Option<String>,

    /// Target message ID or unambiguous text snippet.
    #[arg(long, value_name = "MESSAGE")]
    pub message: Option<String>,

    /// Execute a previously created write plan once (requires --plan-id).
    #[arg(long)]
    pub confirm: bool,

    /// Single-use write plan ID returned by the preview step.
    #[arg(long = "plan-id", value_name = "ID")]
    pub plan_id: Option<String>,
}

/// Arguments for `doudou chat delete-conversation`.
#[derive(Debug, Args)]
pub struct ChatConversationWriteArgs {
    /// Profile name.
    #[arg(long, value_name = "NAME")]
    pub profile: String,

    /// Conversation display name or ID.
    #[arg(long, value_name = "CONVERSATION")]
    pub conversation: Option<String>,

    /// Explicit conversation ID.
    #[arg(long = "conversation-id", value_name = "ID")]
    pub conversation_id: Option<String>,

    /// Execute a previously created write plan once (requires --plan-id).
    #[arg(long)]
    pub confirm: bool,

    /// Single-use write plan ID returned by the preview step.
    #[arg(long = "plan-id", value_name = "ID")]
    pub plan_id: Option<String>,
}

/// Arguments for `doudou chat mark-read`.
#[derive(Debug, Args)]
pub struct ChatMarkReadArgs {
    /// Profile name.
    #[arg(long, value_name = "NAME")]
    pub profile: String,

    /// Single conversation name or ID.
    #[arg(long, value_name = "CONVERSATION")]
    pub conversation: Option<String>,

    /// Comma-separated conversation names or IDs.
    #[arg(long, value_name = "CSV")]
    pub conversations: Option<String>,

    /// Single explicit conversation ID.
    #[arg(long = "conversation-id", value_name = "ID")]
    pub conversation_id: Option<String>,

    /// Comma-separated explicit conversation IDs.
    #[arg(long = "conversation-ids", value_name = "CSV")]
    pub conversation_ids: Option<String>,

    /// Explicit read message index (defaults to highest collected index).
    #[arg(long = "read-index", value_name = "N")]
    pub read_index: Option<u64>,

    /// Mark all stranger message requests read (`1007`).
    #[arg(long = "all-strangers")]
    pub all_strangers: bool,

    /// Execute a previously created mark-read plan once.
    #[arg(long)]
    pub confirm: bool,

    /// Single-use write plan ID.
    #[arg(long = "plan-id", value_name = "ID")]
    pub plan_id: Option<String>,
}

/// Arguments for `doudou chat setting`.
#[derive(Debug, Args)]
pub struct ChatSettingArgs {
    /// Profile name.
    #[arg(long, value_name = "NAME")]
    pub profile: String,

    /// Conversation display name or ID.
    #[arg(long, value_name = "CONVERSATION")]
    pub conversation: Option<String>,

    /// Explicit conversation ID.
    #[arg(long = "conversation-id", value_name = "ID")]
    pub conversation_id: Option<String>,

    /// Stick conversation on top (`true` or `false`).
    #[arg(long, value_name = "BOOL")]
    pub pin: Option<bool>,

    /// Mute conversation notifications (`true` or `false`).
    #[arg(long, value_name = "BOOL")]
    pub mute: Option<bool>,

    /// Mark conversation as favorite (`true` or `false`).
    #[arg(long, value_name = "BOOL")]
    pub favorite: Option<bool>,

    /// Raw IM push status integer.
    #[arg(long = "push-status", value_name = "N")]
    pub push_status: Option<u64>,

    /// Execute a previously created setting plan once.
    #[arg(long)]
    pub confirm: bool,

    /// Single-use write plan ID.
    #[arg(long = "plan-id", value_name = "ID")]
    pub plan_id: Option<String>,
}

/// Arguments for `doudou chat group-create`.
#[derive(Debug, Args)]
pub struct ChatGroupCreateArgs {
    /// Profile name.
    #[arg(long, value_name = "NAME")]
    pub profile: String,

    /// Comma-separated numeric participant UIDs.
    #[arg(long, value_name = "CSV_UIDS")]
    pub members: Option<String>,

    /// Optional initial group name.
    #[arg(long, value_name = "NAME")]
    pub name: Option<String>,

    /// Optional group description.
    #[arg(long, value_name = "TEXT")]
    pub description: Option<String>,

    /// Execute a previously created group-create plan once.
    #[arg(long)]
    pub confirm: bool,

    /// Single-use write plan ID.
    #[arg(long = "plan-id", value_name = "ID")]
    pub plan_id: Option<String>,
}

/// Arguments for `doudou chat group-add`.
#[derive(Debug, Args)]
pub struct ChatGroupAddArgs {
    /// Profile name.
    #[arg(long, value_name = "NAME")]
    pub profile: String,

    /// Group display name or ID.
    #[arg(long, value_name = "CONVERSATION")]
    pub conversation: Option<String>,

    /// Explicit group conversation ID.
    #[arg(long = "conversation-id", value_name = "ID")]
    pub conversation_id: Option<String>,

    /// Comma-separated numeric participant UIDs to add.
    #[arg(long, value_name = "CSV_UIDS")]
    pub members: Option<String>,

    /// Execute a previously created group-add plan once.
    #[arg(long)]
    pub confirm: bool,

    /// Single-use write plan ID.
    #[arg(long = "plan-id", value_name = "ID")]
    pub plan_id: Option<String>,
}

/// Arguments for `doudou chat group-leave`.
#[derive(Debug, Args)]
pub struct ChatGroupLeaveArgs {
    /// Profile name.
    #[arg(long, value_name = "NAME")]
    pub profile: String,

    /// Group display name or ID.
    #[arg(long, value_name = "CONVERSATION")]
    pub conversation: Option<String>,

    /// Explicit group conversation ID.
    #[arg(long = "conversation-id", value_name = "ID")]
    pub conversation_id: Option<String>,

    /// Dissolve the group instead of leaving (owner only, `614`).
    #[arg(long)]
    pub dissolve: bool,

    /// Execute a previously created group-leave plan once.
    #[arg(long)]
    pub confirm: bool,

    /// Single-use write plan ID.
    #[arg(long = "plan-id", value_name = "ID")]
    pub plan_id: Option<String>,
}

/// Arguments for `doudou chat audio-text`.
#[derive(Debug, Args)]
pub struct ChatAudioTextArgs {
    /// Profile name.
    #[arg(long, value_name = "NAME")]
    pub profile: String,

    /// Conversation display name or ID.
    #[arg(long, value_name = "CONVERSATION")]
    pub conversation: Option<String>,

    /// Explicit conversation ID.
    #[arg(long = "conversation-id", value_name = "ID")]
    pub conversation_id: Option<String>,

    /// Voice message ID from collected records.
    #[arg(long, value_name = "MESSAGE")]
    pub message: String,
}

/// Arguments for `doudou chat read-index` and `doudou chat core-info`.
#[derive(Debug, Args)]
pub struct ChatConversationReadArgs {
    /// Profile name.
    #[arg(long, value_name = "NAME")]
    pub profile: String,

    /// Conversation display name or ID.
    #[arg(long, value_name = "CONVERSATION")]
    pub conversation: Option<String>,

    /// Explicit conversation ID.
    #[arg(long = "conversation-id", value_name = "ID")]
    pub conversation_id: Option<String>,
}

/// Arguments for `doudou chat watch`.
#[derive(Debug, Args)]
pub struct ChatWatchArgs {
    /// Profile name.
    #[arg(long, value_name = "NAME")]
    pub profile: String,

    /// Optional explicit conversation ID filter.
    #[arg(long = "conversation-id", value_name = "ID")]
    pub conversation_id: Option<String>,

    /// Maximum wait duration in seconds (default 30, max 300).
    #[arg(long, default_value_t = 30.0, value_name = "SECONDS")]
    pub timeout: f64,

    /// Maximum number of push events to collect before returning.
    #[arg(long, default_value_t = 20, value_name = "N")]
    pub limit: u64,

    /// Include already-buffered WebSocket frames from the active session.
    #[arg(long = "include-buffered")]
    pub include_buffered: bool,

    /// Resume reading WebSocket frames from a previously returned `next_cursor` sequence number.
    #[arg(long = "since-cursor", value_name = "CURSOR")]
    pub since_cursor: Option<u64>,

    /// Comma-separated event type filter (e.g. `new_message,message_recalled,command,p2p_message,stranger_new_message,message_property_updated`).
    #[arg(long = "event-types", value_name = "TYPES")]
    pub event_types: Option<String>,

    /// Stream incoming events continuously as newline-delimited JSON (NDJSON) until Ctrl-C.
    #[arg(long)]
    pub follow: bool,
}

/// Subcommands under `doudou chat`.
#[derive(Debug, Subcommand)]
pub enum ChatCommand {
    /// Preview or confirm liking, unliking, or reacting to a collected chat message (verified by protocol read-back).
    #[command(
        after_help = "EXAMPLES:\n  doudou chat like --profile work --conversation \"Alpha Team\" --message msg-1\n  doudou chat like --profile work --conversation \"Alpha Team\" --message msg-1 --unlike\n  doudou chat like --profile work --conversation \"Alpha Team\" --message msg-1 --reaction \"se:[赞]\"\n  doudou chat like --profile work --confirm --plan-id plan-..."
    )]
    Like(Box<ChatLikeArgs>),

    /// Preview or confirm recalling a sent chat message (`702 RECALL_MESSAGE`).
    #[command(
        after_help = "EXAMPLES:\n  doudou chat recall --profile work --conversation-id 12345 --message msg-1\n  doudou chat recall --profile work --confirm --plan-id plan-..."
    )]
    Recall(Box<ChatMessageTargetWriteArgs>),

    /// Preview or confirm deleting a chat or stranger message (`701` / `1003`).
    #[command(
        name = "delete-message",
        after_help = "EXAMPLES:\n  doudou chat delete-message --profile work --conversation-id 12345 --message msg-1\n  doudou chat delete-message --profile work --confirm --plan-id plan-..."
    )]
    DeleteMessage(Box<ChatMessageTargetWriteArgs>),

    /// Preview or confirm deleting an established or stranger conversation (`603` / `1004`).
    #[command(
        name = "delete-conversation",
        after_help = "EXAMPLES:\n  doudou chat delete-conversation --profile work --conversation-id 12345\n  doudou chat delete-conversation --profile work --confirm --plan-id plan-..."
    )]
    DeleteConversation(Box<ChatConversationWriteArgs>),

    /// Preview or confirm marking one or more conversations read (`2002` / `2105` / `1006` / `1007`).
    #[command(
        name = "mark-read",
        after_help = "EXAMPLES:\n  doudou chat mark-read --profile work --conversation-id 12345\n  doudou chat mark-read --profile work --conversation-ids 12345,67890\n  doudou chat mark-read --profile work --all-strangers\n  doudou chat mark-read --profile work --confirm --plan-id plan-..."
    )]
    MarkRead(Box<ChatMarkReadArgs>),

    /// Preview or confirm updating conversation pin/mute/favorite settings (`921`).
    #[command(
        after_help = "EXAMPLES:\n  doudou chat setting --profile work --conversation-id 12345 --pin true --mute false\n  doudou chat setting --profile work --confirm --plan-id plan-..."
    )]
    Setting(Box<ChatSettingArgs>),

    /// Preview or confirm creating a new group conversation (`609 CREATE_CONVERSATION_V2`).
    #[command(
        name = "group-create",
        after_help = "EXAMPLES:\n  doudou chat group-create --profile work --members 1001,1002 --name \"Raid Team\"\n  doudou chat group-create --profile work --confirm --plan-id plan-..."
    )]
    GroupCreate(Box<ChatGroupCreateArgs>),

    /// Preview or confirm adding participants to an existing group (`650`).
    #[command(
        name = "group-add",
        after_help = "EXAMPLES:\n  doudou chat group-add --profile work --conversation-id 12345 --members 1001,1002\n  doudou chat group-add --profile work --confirm --plan-id plan-..."
    )]
    GroupAdd(Box<ChatGroupAddArgs>),

    /// Preview or confirm leaving (`652`) or dissolving (`614`) a group conversation.
    #[command(
        name = "group-leave",
        after_help = "EXAMPLES:\n  doudou chat group-leave --profile work --conversation-id 12345\n  doudou chat group-leave --profile work --conversation-id 12345 --dissolve\n  doudou chat group-leave --profile work --confirm --plan-id plan-..."
    )]
    GroupLeave(Box<ChatGroupLeaveArgs>),

    /// Transcribe a collected voice message via Douyin Web audio recognition (read-only).
    #[command(
        name = "audio-text",
        after_help = "EXAMPLE:\n  doudou chat audio-text --profile work --conversation-id 12345 --message msg-1"
    )]
    AudioText(Box<ChatAudioTextArgs>),

    /// Query participant read indices for a conversation (`2038`, read-only).
    #[command(
        name = "read-index",
        after_help = "EXAMPLE:\n  doudou chat read-index --profile work --conversation-id 12345"
    )]
    ReadIndex(Box<ChatConversationReadArgs>),

    /// Query live conversation core info (`901`, read-only).
    #[command(
        name = "core-info",
        after_help = "EXAMPLE:\n  doudou chat core-info --profile work --conversation-id 12345"
    )]
    CoreInfo(Box<ChatConversationReadArgs>),

    /// Watch real-time incoming IM WebSocket push events (`500`/`504`/`1099`, read-only, non-blocking).
    #[command(
        after_help = "EXAMPLES:\n  doudou chat watch --profile work --timeout 30 --limit 10\n  doudou chat watch --profile work --since-cursor 42 --event-types new_message,message_recalled\n  doudou chat watch --profile work --follow"
    )]
    Watch(Box<ChatWatchArgs>),

    /// Preview or confirm sending a chat text, reply, or image message (alias of `protocol send`).
    #[command(
        after_help = "EXAMPLES:\n  doudou chat send --profile work --recipient \"Alpha Team\" --text \"Hello\"\n  doudou chat send --profile work --confirm --plan-id plan-..."
    )]
    Send(Box<SendArgs>),

    /// Preview or confirm replying to a collected chat message (alias of `protocol reply`).
    #[command(
        after_help = "EXAMPLES:\n  doudou chat reply --profile work --recipient \"Alpha Team\" --message msg-1 --text \"Got it\"\n  doudou chat reply --profile work --confirm --plan-id plan-..."
    )]
    Reply(Box<ReplyArgs>),

    /// Preview or confirm sending a text message to multiple conversations (alias of `protocol send-batch`).
    #[command(
        name = "send-batch",
        visible_alias = "batch",
        after_help = "EXAMPLES:\n  doudou chat batch --profile work --conversation-ids \"id1,id2\" --text \"Notice\"\n  doudou chat batch --profile work --confirm --plan-id plan-..."
    )]
    SendBatch(Box<SendBatchArgs>),

    /// Run chat UI component drift diagnostics (alias of `page-doctor`).
    #[command(
        after_help = "EXAMPLE:\n  doudou chat diagnose --profile work --conversation \"Alpha Team\""
    )]
    Diagnose(Box<PageDoctorArgs>),
}

/// Subcommands under `doudou identity`.
#[derive(Debug, Subcommand)]
pub enum IdentityCommand {
    /// Resolve a Douyin ID (`unique_id`) to `sec_uid`, `uid`, and profile metadata.
    #[command(
        after_help = "EXAMPLE:\n  doudou identity resolve --profile work --douyin-id Rurutia.wow"
    )]
    Resolve {
        /// Profile name.
        #[arg(long, value_name = "NAME")]
        profile: String,

        /// Douyin ID (`unique_id`, not display nickname or `sec_uid`).
        #[arg(long = "douyin-id", value_name = "DOUYIN_ID")]
        douyin_id: String,
    },
}

/// Arguments for `doudou live status`.
#[derive(Debug, Args)]
pub struct LiveStatusArgs {
    /// Profile name.
    #[arg(long, value_name = "NAME")]
    pub profile: String,

    /// One or more target anchor numeric UIDs (repeatable or comma-separated).
    #[arg(long = "uid", value_delimiter = ',', value_name = "UID")]
    pub uids: Vec<String>,

    /// One or more target anchor `sec_uid`s (repeatable or comma-separated).
    #[arg(long = "sec-uid", value_delimiter = ',', value_name = "SEC_UID")]
    pub sec_uids: Vec<String>,

    /// One or more targets auto-detected as UID, `sec_uid`, or Douyin ID handle (repeatable or comma-separated).
    #[arg(long = "target", value_delimiter = ',', value_name = "TARGET")]
    pub targets: Vec<String>,

    /// Distribution scene ID for `check_user_live_status` (default `254`).
    #[arg(long = "scene", default_value_t = 254, value_name = "ID")]
    pub distribution_scene: u32,
}

/// Arguments for `doudou live watch`.
#[derive(Debug, Args)]
pub struct LiveWatchArgs {
    /// Profile name.
    #[arg(long, value_name = "NAME")]
    pub profile: String,

    /// Optional target anchor numeric UIDs to watch (repeatable or comma-separated). Omit to watch all followed anchors.
    #[arg(long = "uid", value_delimiter = ',', value_name = "UID")]
    pub uids: Vec<String>,

    /// Optional target anchor `sec_uid`s to watch (repeatable or comma-separated).
    #[arg(long = "sec-uid", value_delimiter = ',', value_name = "SEC_UID")]
    pub sec_uids: Vec<String>,

    /// Optional targets auto-detected as UID, `sec_uid`, or Douyin ID handle (repeatable or comma-separated).
    #[arg(long = "target", value_delimiter = ',', value_name = "TARGET")]
    pub targets: Vec<String>,

    /// Maximum wait duration per watch window in seconds (default 30, max 300).
    #[arg(long, default_value_t = 30.0, value_name = "SECONDS")]
    pub timeout: f64,

    /// Fallback HTTP poll interval in seconds (default 20, range 5..120).
    #[arg(long = "poll-interval", default_value_t = 20.0, value_name = "SECONDS")]
    pub poll_interval: f64,

    /// Maximum number of live events to collect per window before returning.
    #[arg(long, default_value_t = 20, value_name = "N")]
    pub limit: u64,

    /// Emit `live_started` immediately for targets already live at startup instead of seeding them as baseline.
    #[arg(long = "emit-initial")]
    pub emit_initial: bool,

    /// Disable cross-verified IM live-share card detection (`frontier-im` message types 21/76/84/1013/1021).
    #[arg(long = "no-im-cards")]
    pub no_im_cards: bool,

    /// Include already-buffered WebSocket frames from the active `web` tab session.
    #[arg(long = "include-buffered")]
    pub include_buffered: bool,

    /// Resume reading `web` tab WebSocket frames from a previously returned `next_cursor`.
    #[arg(long = "since-cursor", value_name = "CURSOR")]
    pub since_cursor: Option<u64>,

    /// Distribution scene ID for `check_user_live_status` (default `254`).
    #[arg(long = "scene", default_value_t = 254, value_name = "ID")]
    pub distribution_scene: u32,

    /// Stream live-start and live-end events continuously as NDJSON until Ctrl-C.
    #[arg(long)]
    pub follow: bool,
}

/// Subcommands under `doudou live`.
#[derive(Debug, Subcommand)]
pub enum LiveCommand {
    /// Check anchor special-follow / live-push notification readiness and current live status.
    #[command(
        after_help = "EXAMPLES:\n  doudou live status --profile work --uid 77559066785\n  doudou live status --profile work --target Rurutia.wow\n  doudou live status --profile work"
    )]
    Status(Box<LiveStatusArgs>),

    /// Watch live-start and live-end events via dual-channel WebSocket (`frontier-pc` + `bytelink` + IM cards) with fallback polling.
    #[command(
        after_help = "EXAMPLES:\n  doudou live watch --profile work --uid 77559066785 --timeout 30\n  doudou live watch --profile work --uid 77559066785 --poll-interval 20 --follow\n  doudou live watch --profile work --follow"
    )]
    Watch(Box<LiveWatchArgs>),
}

/// Subcommands under `doudou videos`.
#[derive(Debug, Subcommand)]
pub enum VideosCommand {
    /// Collect all videos published by a user identified by `--douyin-id`.
    #[command(
        after_help = "EXAMPLE:\n  doudou videos collect --profile work --douyin-id Rurutia.wow --max-pages 100"
    )]
    Collect {
        /// Profile name.
        #[arg(long, value_name = "NAME")]
        profile: String,

        /// Douyin ID (`unique_id`).
        #[arg(long = "douyin-id", value_name = "DOUYIN_ID")]
        douyin_id: String,

        /// Maximum video list pages to fetch.
        #[arg(long = "max-pages", default_value_t = 1000, value_name = "N")]
        max_pages: usize,
    },
}

/// Visibility level for Creator Studio video publishing.
#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum)]
pub enum VideoVisibility {
    /// Only visible to yourself (safe default). / 仅自己可见（安全默认）
    Private,
    /// Visible to everyone on Douyin. / 公开所有人可见
    Public,
    /// Visible only to mutual friends. / 仅互相关注朋友可见
    Friends,
}

impl VideoVisibility {
    /// Wire value expected by `plan_publish`.
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Private => "private",
            Self::Public => "public",
            Self::Friends => "friends",
        }
    }
}

/// Filter for `doudou cli tree`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum)]
pub enum CliTreeFilter {
    /// Show all commands. / 全部命令
    All,
    /// Read-only queries and collection commands. / 只读查询与采集
    Read,
    /// Two-phase confirmed write commands. / 两阶段写操作
    Write,
    /// Session/broker lifecycle control commands. / 会话与进程控制
    Control,
    /// Offline local inspection and profile management. / 本地配置与体检
    Local,
    /// CLI self-discovery meta commands. / CLI 自解释命令
    Meta,
    /// npm/npx launcher managed commands. / 启动器维护命令
    Launcher,
}

impl CliTreeFilter {
    /// Lowercase filter label.
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::All => "all",
            Self::Read => "read",
            Self::Write => "write",
            Self::Control => "control",
            Self::Local => "local",
            Self::Meta => "meta",
            Self::Launcher => "launcher",
        }
    }
}

/// Creator Studio comment status filter for `doudou video comments`.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, ValueEnum)]
pub enum CreatorCommentFilter {
    /// All comments. / 全部评论
    #[default]
    All,
    /// Unreplied comments awaiting creator reply. / 未回复评论
    Unreplied,
    /// Comments containing audience questions. / 包含问题
    Question,
    /// Potentially unfriendly / spam comments. / 可能打扰
    Disturb,
}

impl CreatorCommentFilter {
    /// Lowercase API filter label.
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::All => "all",
            Self::Unreplied => "unreplied",
            Self::Question => "question",
            Self::Disturb => "disturb",
        }
    }
}

/// Creator Studio commenter audience filter for `doudou video comments`.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, ValueEnum)]
pub enum CreatorCommentCrowd {
    /// All audiences. / 全部人群
    #[default]
    All,
    /// Followers / fans. / 粉丝
    Fans,
    /// Mutual-follow friends. / 互关朋友
    Friend,
    /// Accounts I follow. / 我关注的
    Following,
    /// Long-form comments. / 长评
    Long,
}

impl CreatorCommentCrowd {
    /// Lowercase API crowd label.
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::All => "all",
            Self::Fans => "fans",
            Self::Friend => "friend",
            Self::Following => "following",
            Self::Long => "long",
        }
    }
}

/// Creator Studio comment sort order for `doudou video comments`.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, ValueEnum)]
pub enum CreatorCommentSort {
    /// Newest first (`CreateTimeDesc`). / 按最新时间
    #[default]
    Latest,
    /// Oldest first (`CreateTimeAsc`). / 按最早时间
    Oldest,
    /// Most liked first (`DiggDesc`). / 按点赞热度
    Hot,
    /// Creator Studio smart opinion ranking (`OpinionRankAsc`). / 按智能排序
    Smart,
}

impl CreatorCommentSort {
    /// Lowercase API sort label.
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Latest => "latest",
            Self::Oldest => "oldest",
            Self::Hot => "hot",
            Self::Smart => "smart",
        }
    }
}

/// Creator Studio publish options.
#[derive(Debug, Args)]
pub struct PublishArgs {
    /// Profile signed in to Creator Studio (required when previewing or confirming).
    #[arg(
        long,
        value_name = "NAME",
        help_heading = "Target",
        required_unless_present = "confirm",
        help = "Profile signed in to Creator Studio / 已登录创作者中心的 Profile 名称"
    )]
    pub profile: Option<String>,

    /// Local video file path (required when previewing; up to 16 GiB).
    #[arg(
        long,
        value_name = "PATH",
        help_heading = "Target",
        help = "Local video file (required on preview, <= 16 GiB) / 本地视频文件路径（预览必填，上限 16 GiB）"
    )]
    pub file: Option<PathBuf>,

    /// Short title displayed above the video description.
    #[arg(
        long,
        default_value = "",
        value_name = "TITLE",
        help_heading = "Metadata",
        help = "Short title shown on the video / 作品短标题（可选，留空则不设置）"
    )]
    pub title: String,

    /// Video description body shown before appended `#hashtags`.
    #[arg(
        long,
        default_value = "",
        value_name = "TEXT",
        help_heading = "Metadata",
        help = "Video caption text before hashtags / 作品正文简介（话题标签会自动拼接在末尾）"
    )]
    pub caption: String,

    /// Hashtag names, comma-separated or repeated (leading `#` is stripped automatically).
    #[arg(
        long,
        value_delimiter = ',',
        value_name = "TAG[,TAG...]",
        help_heading = "Metadata",
        help = "Hashtag names, comma-separated or repeated (e.g. --tags travel,food) / 话题标签（逗号分隔或多次传参，自动去 #）"
    )]
    pub tags: Vec<String>,

    /// Vertical custom cover image (local jpg/png/webp uploaded via `ImageX` on confirm).
    #[arg(
        long,
        value_name = "IMAGE",
        help_heading = "Cover",
        help = "Vertical cover image (local jpg/png/webp) / 自定义竖版封面（本地图片，确认时自动上传 ImageX）"
    )]
    pub cover: Option<PathBuf>,

    /// Landscape custom cover image (local jpg/png/webp uploaded via `ImageX` on confirm).
    #[arg(
        long = "horizontal-cover",
        value_name = "IMAGE",
        help_heading = "Cover",
        help = "Landscape 16:9 cover image (local jpg/png/webp) / 自定义横版封面（本地图片，确认时自动上传 ImageX）"
    )]
    pub horizontal_cover: Option<PathBuf>,

    /// Auto poster frame timestamp offset in milliseconds when no custom cover is supplied.
    #[arg(
        long = "cover-delay",
        default_value_t = 0,
        value_name = "MS",
        help_heading = "Cover",
        help = "Auto cover frame offset in milliseconds / 自动截帧封面偏移（毫秒，未传自定义封面时生效）"
    )]
    pub cover_delay: u64,

    /// Audience visibility setting (defaults to `private` for safe publishing).
    #[arg(
        long,
        value_enum,
        default_value_t = VideoVisibility::Private,
        value_name = "LEVEL",
        help_heading = "Publishing",
        help = "Who can view the video (default: private) / 可见范围（默认 private 仅自己可见）"
    )]
    pub visibility: VideoVisibility,

    /// Allow viewers to save/download this video.
    #[arg(
        long = "allow-download",
        help_heading = "Publishing",
        help = "Allow viewers to download this video / 允许观众保存下载（默认关闭）"
    )]
    pub allow_download: bool,

    /// Future RFC3339 timestamp with timezone offset for scheduled publishing.
    #[arg(
        long = "schedule-at",
        value_name = "RFC3339",
        help_heading = "Publishing",
        help = "Scheduled publish time in RFC3339 with offset (e.g. 2026-12-20T18:00:00+08:00) / 定时发布时间（带时区的未来时间）"
    )]
    pub schedule_at: Option<String>,

    /// Sync the published video to Toutiao.
    #[arg(
        long = "sync-toutiao",
        help_heading = "Publishing",
        help = "Also sync this video to Toutiao / 同步发布到今日头条"
    )]
    pub sync_toutiao: bool,

    /// Location POI identifier.
    #[arg(
        long = "poi-id",
        value_name = "POI_ID",
        conflicts_with = "poi_query",
        help_heading = "Location, Mix & Advanced",
        help = "Tagged location POI ID / 定位 POI ID"
    )]
    pub poi_id: Option<String>,

    /// Display name for the tagged location.
    #[arg(
        long = "poi-name",
        value_name = "NAME",
        help_heading = "Location, Mix & Advanced",
        help = "Display name for the tagged location / 定位展示名称"
    )]
    pub poi_name: Option<String>,

    /// Search and auto-attach a location POI by keyword at preview time.
    #[arg(
        long = "poi-query",
        value_name = "KEYWORDS",
        conflicts_with = "poi_id",
        help_heading = "Location, Mix & Advanced",
        help = "Search and attach a location POI by keyword / 按关键词搜索并挂载定位"
    )]
    pub poi_query: Option<String>,

    /// Creator mix / playlist identifier.
    #[arg(
        long = "mix-id",
        value_name = "MIX_ID",
        conflicts_with = "mix_name",
        help_heading = "Location, Mix & Advanced",
        help = "Creator playlist (mix) ID / 合集 ID"
    )]
    pub mix_id: Option<String>,

    /// Creator mix / playlist name (auto-resolved to `mix_id` and default order at preview time).
    #[arg(
        long = "mix-name",
        value_name = "NAME",
        conflicts_with = "mix_id",
        help_heading = "Location, Mix & Advanced",
        help = "Creator playlist (mix) name (auto-resolves mix_id and next order) / 按合集名称直接选择合集（预览时自动解析 ID 与默认集数序号）"
    )]
    pub mix_name: Option<String>,

    /// Position index inside the creator mix / playlist (defaults to next slot for `--mix-name`, or 0 for `--mix-id`).
    #[arg(
        long = "mix-order",
        value_name = "N",
        help_heading = "Location, Mix & Advanced",
        help = "Position index inside the playlist / 合集内排序序号（省略时 --mix-name 自动追加到末尾）"
    )]
    pub mix_order: Option<u64>,

    /// Game tag / anchor name (e.g. `魔兽世界`), resolved via Creator Studio game search at preview time.
    #[arg(
        long,
        value_name = "GAME_NAME",
        conflicts_with = "anchor_json",
        help_heading = "Location, Mix & Advanced",
        help = "Attach a game anchor tag by name (e.g. --game 魔兽世界) / 挂载游戏标签（如 --game 魔兽世界，预览时自动搜索匹配）"
    )]
    pub game: Option<String>,

    /// Raw anchor JSON object or `@path` (`{"id":"...","type":13017,"content":"..."}`).
    #[arg(
        long = "anchor-json",
        value_name = "JSON|@PATH",
        conflicts_with = "game",
        help_heading = "Location, Mix & Advanced",
        help = "Explicit anchor tag JSON object or @path / 显式传入锚点标签 JSON 或 @文件路径"
    )]
    pub anchor_json: Option<String>,

    /// Trending hotspot title linked to the video.
    #[arg(
        long,
        default_value = "",
        value_name = "SENTENCE",
        help_heading = "Metadata",
        help = "Trending hotspot sentence associated with the video / 关联热点词条"
    )]
    pub hotspot: String,

    /// Douyin background music identifier.
    #[arg(
        long = "music-id",
        default_value = "",
        value_name = "ID",
        help_heading = "Metadata",
        help = "Douyin music ID / 关联音乐 ID"
    )]
    pub music_id: String,

    /// Content declaration JSON object or `@path` (e.g. `{"is_ai_generated":true}` or `@declare.json`).
    #[arg(
        long = "declare-json",
        value_name = "JSON|@PATH",
        help_heading = "Location, Mix & Advanced",
        help = "Declaration JSON object or @path (e.g. '{\"is_ai_generated\":true}') / 自主声明 JSON 或 @文件路径"
    )]
    pub declare_json: Option<String>,

    /// Chapter markers JSON array or `@path` (`[{"desc":"Intro","timestamp_ms":0,"detail":"..."}]`).
    #[arg(
        long = "chapters-json",
        value_name = "JSON|@PATH",
        help_heading = "Location, Mix & Advanced",
        help = "Chapter list JSON array or @path ([{\"desc\":\"...\",\"timestamp_ms\":0}]) / 章节数组 JSON 或 @文件路径"
    )]
    pub chapters_json: Option<String>,

    /// Deep-merge raw JSON object or `@path` into `create_v2` `item` (warning: may override visibility).
    #[arg(
        long = "extra-json",
        value_name = "JSON|@PATH",
        help_heading = "Location, Mix & Advanced",
        help = "Deep-merge JSON object or @path into item payload (can override visibility) / 透传合并进 create_v2 item 的 JSON 或 @文件路径"
    )]
    pub extra_json: Option<String>,

    /// Execute a previously created single-use publish plan once (only saved plan settings are used).
    #[arg(
        long,
        help_heading = "Two-Phase Confirmation",
        help = "Execute the saved publish plan once (requires --plan-id) / 确认执行一次已生成的发布计划（仅使用计划中锁定的参数）"
    )]
    pub confirm: bool,

    /// Single-use write plan ID returned by the preview step.
    #[arg(
        long = "plan-id",
        value_name = "ID",
        help_heading = "Two-Phase Confirmation",
        help = "Single-use plan ID returned by preview / 预览阶段返回的一次性计划 ID"
    )]
    pub plan_id: Option<String>,
}

/// Arguments for `doudou video comments`.
#[derive(Debug, Args)]
pub struct VideoCommentsArgs {
    /// Profile signed in to Creator Studio.
    #[arg(
        long,
        value_name = "NAME",
        help_heading = "Target",
        help = "Profile signed in to Creator Studio / 已登录创作者中心的 Profile 名称"
    )]
    pub profile: String,
    /// Optional single work `aweme_id`; omit to scan across all works with comments.
    #[arg(
        long = "aweme-id",
        value_name = "AWEME_ID",
        help_heading = "Target",
        help = "Single work aweme_id (omit to scan across all commented works) / 指定作品 ID（省略则跨全账号有评论作品拉取）"
    )]
    pub aweme_id: Option<String>,
    /// Comment status filter (`all`, `unreplied`, `question`, `disturb`).
    #[arg(
        long,
        value_enum,
        default_value_t = CreatorCommentFilter::All,
        help_heading = "Filter & Sort",
        help = "Comment status filter / 评论状态筛选（all/unreplied/question/disturb）"
    )]
    pub filter: CreatorCommentFilter,
    /// Commenter audience filter (`all`, `fans`, `friend`, `following`, `long`).
    #[arg(
        long,
        value_enum,
        default_value_t = CreatorCommentCrowd::All,
        help_heading = "Filter & Sort",
        help = "Commenter audience filter / 评论人群筛选（all/fans/friend/following/long）"
    )]
    pub crowd: CreatorCommentCrowd,
    /// Sort order (`latest`, `oldest`, `hot`, `smart`).
    #[arg(
        long,
        value_enum,
        default_value_t = CreatorCommentSort::Latest,
        help_heading = "Filter & Sort",
        help = "Sort order / 排序方式（latest/oldest/hot/smart）"
    )]
    pub sort: CreatorCommentSort,
    /// Optional server-side keyword filter.
    #[arg(
        long,
        default_value = "",
        value_name = "TEXT",
        help_heading = "Filter & Sort",
        help = "Keyword filter matched by Creator Studio / 按关键词筛选评论"
    )]
    pub keyword: String,
    /// Fetch nested reply threads for comments with replies.
    #[arg(
        long = "include-replies",
        help_heading = "Pagination & Depth",
        help = "Also fetch nested replies via Creator Studio reply API / 同时拉取楼中楼二级回复"
    )]
    pub include_replies: bool,
    /// Comments per page per work (1..=50).
    #[arg(
        long,
        default_value_t = 20,
        value_name = "N",
        help_heading = "Pagination & Depth",
        help = "Comments per page (1..=50) / 每页拉取条数（1..=50）"
    )]
    pub count: u64,
    /// Starting cursor when querying a single `--aweme-id`.
    #[arg(
        long,
        default_value_t = 0,
        value_name = "CURSOR",
        help_heading = "Pagination & Depth",
        help = "Starting cursor (single-work mode) / 起始游标（单作品模式）"
    )]
    pub cursor: u64,
    /// Max comment pages to fetch per work (default: 1 in all-works mode, 5 in single-work mode).
    #[arg(
        long = "max-pages",
        value_name = "N",
        help_heading = "Pagination & Depth",
        help = "Max comment pages per work (1..=50) / 每个作品最多翻页数（1..=50）"
    )]
    pub max_pages: Option<u64>,
    /// Max commented works to scan when `--aweme-id` is omitted (1..=100).
    #[arg(
        long = "max-works",
        default_value_t = 20,
        value_name = "N",
        help_heading = "Pagination & Depth",
        help = "Max works with comments to scan in all-works mode (1..=100) / 全账号模式最多扫描的有评论作品数"
    )]
    pub max_works: u64,
    /// Max reply pages per comment thread when `--include-replies` is enabled (1..=20).
    #[arg(
        long = "max-reply-pages",
        default_value_t = 3,
        value_name = "N",
        help_heading = "Pagination & Depth",
        help = "Max reply pages per thread when --include-replies is set / 每条主评论最多拉取的回复页数"
    )]
    pub max_reply_pages: u64,
}

/// Arguments for `doudou video collect`.
#[derive(Debug, Args)]
pub struct VideoCollectArgs {
    /// Profile name.
    #[arg(long, value_name = "NAME")]
    pub profile: String,
    /// Author `sec_uid` from `identity resolve`.
    #[arg(long = "sec-uid", value_name = "SEC_UID")]
    pub sec_uid: String,
    /// Target video `aweme_id`.
    #[arg(long = "aweme-id", value_name = "AWEME_ID")]
    pub aweme_id: String,
    /// Maximum comment/reply pages to fetch.
    #[arg(long = "max-pages", default_value_t = 1000, value_name = "N")]
    pub max_pages: usize,
    /// Stop early when reaching already-stored comments and skip unchanged reply threads.
    #[arg(
        long,
        help = "Incremental refresh: stop early on known comments and skip already-complete reply threads / 增量采集（遇到已入库评论提前停止并跳过未变化楼中楼）"
    )]
    pub incremental: bool,
    /// Skip downloading the video cover image (`cover.bin`).
    #[arg(
        long = "skip-cover",
        help = "Skip downloading cover image bytes / 跳过封面图片下载以提速"
    )]
    pub skip_cover: bool,
}

/// Arguments for `doudou video comment`.
#[derive(Debug, Args)]
pub struct VideoCommentArgs {
    /// Profile name.
    #[arg(long, value_name = "NAME")]
    pub profile: String,
    /// Author `sec_uid`.
    #[arg(long = "sec-uid", value_name = "SEC_UID")]
    pub sec_uid: Option<String>,
    /// Target video `aweme_id`.
    #[arg(long = "aweme-id", value_name = "AWEME_ID")]
    pub aweme_id: Option<String>,
    /// Comment text body (optional when `--image` is provided).
    #[arg(long, value_name = "TEXT")]
    pub text: Option<String>,
    /// Local image file path to attach to the comment (jpg/png/webp/gif; supports pure-image or text+image comments).
    #[arg(long, value_name = "PATH")]
    pub image: Option<PathBuf>,
    /// Execute a previously created comment write plan once (requires --plan-id).
    #[arg(long)]
    pub confirm: bool,
    /// Single-use write plan ID returned by the preview step.
    #[arg(long = "plan-id", value_name = "ID")]
    pub plan_id: Option<String>,
}

/// Arguments for `doudou video reply`.
#[derive(Debug, Args)]
pub struct VideoReplyArgs {
    /// Profile name.
    #[arg(long, value_name = "NAME")]
    pub profile: String,
    /// Author `sec_uid`.
    #[arg(long = "sec-uid", value_name = "SEC_UID")]
    pub sec_uid: Option<String>,
    /// Target video `aweme_id`.
    #[arg(long = "aweme-id", value_name = "AWEME_ID")]
    pub aweme_id: Option<String>,
    /// Reply text body (optional when `--image` is provided).
    #[arg(long, value_name = "TEXT")]
    pub text: Option<String>,
    /// Local image file path to attach to the reply (jpg/png/webp/gif; supports pure-image or text+image replies).
    #[arg(long, value_name = "PATH")]
    pub image: Option<PathBuf>,
    /// Target comment `cid` from collected video comments.
    #[arg(long = "comment-id", value_name = "CID")]
    pub comment_id: Option<String>,
    /// Optional expected comment text used to detect drift before confirmation.
    #[arg(long = "comment-text", value_name = "TEXT")]
    pub comment_text: Option<String>,
    /// Execute a previously created reply write plan once (requires --plan-id).
    #[arg(long)]
    pub confirm: bool,
    /// Single-use write plan ID returned by the preview step.
    #[arg(long = "plan-id", value_name = "ID")]
    pub plan_id: Option<String>,
}

/// Arguments for `doudou video like`.
#[derive(Debug, Args)]
pub struct VideoLikeArgs {
    /// Profile name.
    #[arg(long, value_name = "NAME")]
    pub profile: String,
    /// Author `sec_uid`.
    #[arg(long = "sec-uid", value_name = "SEC_UID")]
    pub sec_uid: Option<String>,
    /// Target video `aweme_id`.
    #[arg(long = "aweme-id", value_name = "AWEME_ID")]
    pub aweme_id: Option<String>,
    /// Target comment `cid` from collected video comments.
    #[arg(long = "comment-id", value_name = "CID")]
    pub comment_id: Option<String>,
    /// Optional expected comment text used to detect drift before confirmation.
    #[arg(long = "comment-text", value_name = "TEXT")]
    pub comment_text: Option<String>,
    /// Optional expected digg count used to detect drift before confirmation.
    #[arg(long = "digg-count", value_name = "N")]
    pub digg_count: Option<u64>,
    /// Assert that the comment was already liked in the collected snapshot.
    #[arg(long = "already-liked")]
    pub already_liked: bool,
    /// Execute a previously created like write plan once (requires --plan-id).
    #[arg(long)]
    pub confirm: bool,
    /// Single-use write plan ID returned by the preview step.
    #[arg(long = "plan-id", value_name = "ID")]
    pub plan_id: Option<String>,
}

/// Arguments for `doudou video comment-delete`.
#[derive(Debug, Args)]
pub struct VideoCommentDeleteArgs {
    /// Profile name.
    #[arg(long, value_name = "NAME")]
    pub profile: String,
    /// Target video `aweme_id`.
    #[arg(long = "aweme-id", value_name = "AWEME_ID")]
    pub aweme_id: Option<String>,
    /// Target comment `cid` to delete.
    #[arg(long = "comment-id", value_name = "CID")]
    pub comment_id: Option<String>,
    /// Also block the commenter via Creator Studio comment management.
    #[arg(long)]
    pub block: bool,
    /// Execute a previously created delete plan once (requires --plan-id).
    #[arg(long)]
    pub confirm: bool,
    /// Single-use write plan ID returned by the preview step.
    #[arg(long = "plan-id", value_name = "ID")]
    pub plan_id: Option<String>,
}

/// Arguments for `doudou video digg`.
#[derive(Debug, Args)]
pub struct VideoDiggArgs {
    /// Profile name.
    #[arg(long, value_name = "NAME")]
    pub profile: String,
    /// Target video `aweme_id`.
    #[arg(long = "aweme-id", value_name = "AWEME_ID")]
    pub aweme_id: Option<String>,
    /// Cancel an existing like instead of liking.
    #[arg(long)]
    pub unlike: bool,
    /// Execute a previously created digg plan once (requires --plan-id).
    #[arg(long)]
    pub confirm: bool,
    /// Single-use write plan ID returned by the preview step.
    #[arg(long = "plan-id", value_name = "ID")]
    pub plan_id: Option<String>,
}

/// Arguments for `doudou video favorite`.
#[derive(Debug, Args)]
pub struct VideoFavoriteArgs {
    /// Profile name.
    #[arg(long, value_name = "NAME")]
    pub profile: String,
    /// Target video `aweme_id`.
    #[arg(long = "aweme-id", value_name = "AWEME_ID")]
    pub aweme_id: Option<String>,
    /// Remove from favorites instead of favoriting.
    #[arg(long)]
    pub unfavorite: bool,
    /// Execute a previously created favorite plan once (requires --plan-id).
    #[arg(long)]
    pub confirm: bool,
    /// Single-use write plan ID returned by the preview step.
    #[arg(long = "plan-id", value_name = "ID")]
    pub plan_id: Option<String>,
}

/// Arguments for `doudou video delete`.
#[derive(Debug, Args)]
pub struct VideoDeleteArgs {
    /// Profile signed in to Creator Studio.
    #[arg(long, value_name = "NAME")]
    pub profile: String,
    /// Target work `aweme_id` (required on preview).
    #[arg(long = "aweme-id", value_name = "AWEME_ID")]
    pub aweme_id: Option<String>,
    /// Execute a previously created delete plan once (requires --plan-id).
    #[arg(long)]
    pub confirm: bool,
    /// Single-use write plan ID returned by the preview step.
    #[arg(long = "plan-id", value_name = "ID")]
    pub plan_id: Option<String>,
}

/// Arguments for `doudou video works` / `mixes` / `games` / `pois` / `tags` / `item-info`.
#[derive(Debug, Args)]
pub struct VideoWorksArgs {
    /// Profile signed in to Creator Studio.
    #[arg(long, value_name = "NAME")]
    pub profile: String,
    /// Creator Studio work status filter (0 = all works).
    #[arg(long, default_value_t = 0, value_name = "STATUS")]
    pub status: u64,
    /// Number of works per page.
    #[arg(long, default_value_t = 20, value_name = "N")]
    pub count: u64,
    /// Previous page's `max_cursor`, or 0 for the first page.
    #[arg(long, default_value_t = 0, value_name = "CURSOR")]
    pub cursor: u64,
}

#[derive(Debug, Args)]
pub struct VideoMixesArgs {
    /// Profile signed in to Creator Studio.
    #[arg(long, value_name = "NAME")]
    pub profile: String,
    /// Mix status filter (2 = active/published mixes; ignored when `--all` is passed).
    #[arg(long, default_value_t = 2, value_name = "STATUS")]
    pub status: u64,
    /// Include all mix states (`0,1,2,3,6`: draft, reviewing, public, private/self-see, live replay).
    #[arg(
        long,
        help = "List mixes across all states (draft/reviewing/public/private/live-replay) / 查询全部状态合集（含待发布/审核中/已发布/仅自己可见）"
    )]
    pub all: bool,
    /// Number of mixes per page.
    #[arg(long, default_value_t = 20, value_name = "N")]
    pub count: u64,
    /// Previous page's cursor, or 0 for the first page.
    #[arg(long, default_value_t = 0, value_name = "CURSOR")]
    pub cursor: u64,
}

/// Visibility setting for `doudou video mix-update --visibility`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum)]
pub enum CreatorMixVisibilityArg {
    /// Publicly visible to all users (`set_status = 2`).
    #[value(help = "Publicly visible to everyone / 所有人可见")]
    Public,
    /// Private / visible only to the creator (`set_status = 3`).
    #[value(help = "Visible only to the creator / 仅自己可见")]
    Private,
}

impl CreatorMixVisibilityArg {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Public => "public",
            Self::Private => "private",
        }
    }
}

/// Arguments for `doudou video mix-detail`.
#[derive(Debug, Args)]
pub struct VideoMixDetailArgs {
    /// Profile signed in to Creator Studio.
    #[arg(long, value_name = "NAME")]
    pub profile: String,
    /// Target mix ID (`mix_id`).
    #[arg(long = "mix-id", value_name = "MIX_ID", conflicts_with = "mix_name")]
    pub mix_id: Option<String>,
    /// Target mix name (resolved unambiguously across all mix states).
    #[arg(long = "mix-name", value_name = "NAME", conflicts_with = "mix_id")]
    pub mix_name: Option<String>,
}

/// Arguments for `doudou video mix-items`.
#[derive(Debug, Args)]
pub struct VideoMixItemsArgs {
    /// Profile signed in to Creator Studio.
    #[arg(long, value_name = "NAME")]
    pub profile: String,
    /// Target mix ID (`mix_id`).
    #[arg(long = "mix-id", value_name = "MIX_ID", conflicts_with = "mix_name")]
    pub mix_id: Option<String>,
    /// Target mix name (resolved unambiguously across all mix states).
    #[arg(long = "mix-name", value_name = "NAME", conflicts_with = "mix_id")]
    pub mix_name: Option<String>,
    /// Number of episodes per page (`1..=50`).
    #[arg(long, default_value_t = 20, value_name = "N")]
    pub count: u64,
    /// Previous page's cursor, or 0 for the first page.
    #[arg(long, default_value_t = 0, value_name = "CURSOR")]
    pub cursor: u64,
}

/// Arguments for `doudou video mix-create`.
#[derive(Debug, Args)]
pub struct VideoMixCreateArgs {
    /// Profile signed in to Creator Studio.
    #[arg(long, value_name = "NAME")]
    pub profile: String,
    /// Mix title (`2..=20` characters, required on preview).
    #[arg(
        long,
        value_name = "TITLE",
        help = "Mix title (2..=20 chars) / 合集标题（2-20 字）"
    )]
    pub title: Option<String>,
    /// Optional mix description (`""` or `5..=200` characters).
    #[arg(
        long,
        value_name = "DESC",
        help = "Optional mix description (5..=200 chars when set) / 合集简介（留空或 5-200 字）"
    )]
    pub desc: Option<String>,
    /// Optional local cover image path (`<= 5 MiB`, uploaded via Creator Studio `ImageX`).
    #[arg(
        long,
        value_name = "PATH",
        conflicts_with = "cover_uri",
        help = "Local cover image file (<= 5 MiB, best 1080x1080) / 本地合集封面图（不超过 5M）"
    )]
    pub cover: Option<PathBuf>,
    /// Optional existing Creator Studio `ImageX` cover URI (`tos-cn-i-...`).
    #[arg(
        long = "cover-uri",
        value_name = "URI",
        conflicts_with = "cover",
        help = "Existing ImageX cover URI / 已有封面 URI"
    )]
    pub cover_uri: Option<String>,
    /// Optional ordered episode `aweme_id`s (comma-separated or repeatable).
    #[arg(
        long = "items",
        action = clap::ArgAction::Append,
        value_delimiter = ',',
        value_name = "AWEME_IDS",
        help = "Initial ordered episode aweme_ids (comma-separated or repeatable) / 初始合集内作品 ID 列表（按顺序）"
    )]
    pub items: Vec<String>,
    /// Execute a previously created mix-create plan once (requires `--plan-id`).
    #[arg(long)]
    pub confirm: bool,
    /// Single-use write plan ID returned by the preview step.
    #[arg(long = "plan-id", value_name = "ID")]
    pub plan_id: Option<String>,
}

/// Arguments for `doudou video mix-update`.
#[derive(Debug, Args)]
pub struct VideoMixUpdateArgs {
    /// Profile signed in to Creator Studio.
    #[arg(long, value_name = "NAME")]
    pub profile: String,
    /// Target mix ID (`mix_id`).
    #[arg(long = "mix-id", value_name = "MIX_ID", conflicts_with = "mix_name")]
    pub mix_id: Option<String>,
    /// Target mix name (resolved unambiguously at preview time).
    #[arg(long = "mix-name", value_name = "NAME", conflicts_with = "mix_id")]
    pub mix_name: Option<String>,
    /// Updated mix title (`2..=20` characters; omit to keep existing title).
    #[arg(
        long,
        value_name = "TITLE",
        help = "New mix title (2..=20 chars; omit to keep current) / 新合集标题（2-20 字，省略则保持不变）"
    )]
    pub title: Option<String>,
    /// Updated mix description (`5..=200` characters; omit to keep existing description).
    #[arg(
        long,
        value_name = "DESC",
        conflicts_with = "clear_desc",
        help = "New mix description (5..=200 chars; omit to keep current) / 新合集简介（5-200 字，省略则保持不变）"
    )]
    pub desc: Option<String>,
    /// Clear the mix description to empty (`""`).
    #[arg(
        long = "clear-desc",
        conflicts_with = "desc",
        help = "Clear mix description to empty / 清空合集简介"
    )]
    pub clear_desc: bool,
    /// New local cover image file (`<= 5 MiB`, uploaded via `ImageX`).
    #[arg(
        long,
        value_name = "PATH",
        conflicts_with = "cover_uri",
        help = "New local cover image file (<= 5 MiB) / 新本地合集封面图"
    )]
    pub cover: Option<PathBuf>,
    /// New `ImageX` cover URI (omit both `--cover` and `--cover-uri` to keep current cover).
    #[arg(
        long = "cover-uri",
        value_name = "URI",
        conflicts_with = "cover",
        help = "New ImageX cover URI / 新封面 URI"
    )]
    pub cover_uri: Option<String>,
    /// Update mix visibility (`public` = 所有人可见, `private` = 仅自己可见).
    #[arg(
        long,
        value_enum,
        value_name = "VISIBILITY",
        help = "Update mix visibility (public or private) / 合集公开范围（public 所有人可见 / private 仅自己可见）"
    )]
    pub visibility: Option<CreatorMixVisibilityArg>,
    /// Execute a previously created mix-update plan once (requires `--plan-id`).
    #[arg(long)]
    pub confirm: bool,
    /// Single-use write plan ID returned by the preview step.
    #[arg(long = "plan-id", value_name = "ID")]
    pub plan_id: Option<String>,
}

/// Arguments for `doudou video mix-items-edit`.
#[derive(Debug, Args)]
pub struct VideoMixItemsEditArgs {
    /// Profile signed in to Creator Studio.
    #[arg(long, value_name = "NAME")]
    pub profile: String,
    /// Target mix ID (`mix_id`).
    #[arg(long = "mix-id", value_name = "MIX_ID", conflicts_with = "mix_name")]
    pub mix_id: Option<String>,
    /// Target mix name (resolved unambiguously at preview time).
    #[arg(long = "mix-name", value_name = "NAME", conflicts_with = "mix_id")]
    pub mix_name: Option<String>,
    /// Explicit full ordered list of episode `aweme_id`s (replaces/reorders the mix's episode list).
    #[arg(
        long = "items",
        action = clap::ArgAction::Append,
        value_delimiter = ',',
        value_name = "AWEME_IDS",
        conflicts_with_all = ["add", "remove", "position"],
        help = "Full ordered list of episode aweme_ids / 指定完整目标作品顺序列表（重排或整体替换）"
    )]
    pub items: Vec<String>,
    /// Episode `aweme_id`s to add (appended at end, or inserted at 1-based `--position`).
    #[arg(
        long = "add",
        action = clap::ArgAction::Append,
        value_delimiter = ',',
        value_name = "AWEME_IDS",
        help = "Episode aweme_ids to add / 新增进合集的作品 ID（默认追加末尾，可配 --position）"
    )]
    pub add: Vec<String>,
    /// Existing episode `aweme_id`s to remove from the mix.
    #[arg(
        long = "remove",
        action = clap::ArgAction::Append,
        value_delimiter = ',',
        value_name = "AWEME_IDS",
        help = "Existing episode aweme_ids to remove / 从合集中移除的作品 ID"
    )]
    pub remove: Vec<String>,
    /// Optional 1-based insertion index when adding episodes via `--add`.
    #[arg(
        long,
        value_name = "1_BASED_INDEX",
        help = "1-based insertion index for --add (1 = first episode) / 新增作品插入位置（从 1 开始）"
    )]
    pub position: Option<u64>,
    /// Execute a previously created mix-items-edit plan once (requires `--plan-id`).
    #[arg(long)]
    pub confirm: bool,
    /// Single-use write plan ID returned by the preview step.
    #[arg(long = "plan-id", value_name = "ID")]
    pub plan_id: Option<String>,
}

/// Arguments for `doudou video mix-reorder`.
#[derive(Debug, Args)]
pub struct VideoMixReorderArgs {
    /// Profile signed in to Creator Studio.
    #[arg(long, value_name = "NAME")]
    pub profile: String,
    /// First mix ID (`mix_id_a`).
    #[arg(
        long = "mix-id-a",
        value_name = "MIX_ID",
        conflicts_with = "mix_name_a"
    )]
    pub mix_id_a: Option<String>,
    /// First mix name (`mix_name_a`).
    #[arg(long = "mix-name-a", value_name = "NAME", conflicts_with = "mix_id_a")]
    pub mix_name_a: Option<String>,
    /// Second mix ID (`mix_id_b`).
    #[arg(
        long = "mix-id-b",
        value_name = "MIX_ID",
        conflicts_with = "mix_name_b"
    )]
    pub mix_id_b: Option<String>,
    /// Second mix name (`mix_name_b`).
    #[arg(long = "mix-name-b", value_name = "NAME", conflicts_with = "mix_id_b")]
    pub mix_name_b: Option<String>,
    /// Execute a previously created mix-reorder plan once (requires `--plan-id`).
    #[arg(long)]
    pub confirm: bool,
    /// Single-use write plan ID returned by the preview step.
    #[arg(long = "plan-id", value_name = "ID")]
    pub plan_id: Option<String>,
}

/// Arguments for `doudou video mix-delete`.
#[derive(Debug, Args)]
pub struct VideoMixDeleteArgs {
    /// Profile signed in to Creator Studio.
    #[arg(long, value_name = "NAME")]
    pub profile: String,
    /// Target mix ID (`mix_id`).
    #[arg(long = "mix-id", value_name = "MIX_ID", conflicts_with = "mix_name")]
    pub mix_id: Option<String>,
    /// Target mix name (resolved unambiguously at preview time).
    #[arg(long = "mix-name", value_name = "NAME", conflicts_with = "mix_id")]
    pub mix_name: Option<String>,
    /// Execute a previously created mix-delete plan once (requires `--plan-id`).
    #[arg(long)]
    pub confirm: bool,
    /// Single-use write plan ID returned by the preview step.
    #[arg(long = "plan-id", value_name = "ID")]
    pub plan_id: Option<String>,
}

#[derive(Debug, Args)]
pub struct VideoGamesArgs {
    /// Profile signed in to Creator Studio.
    #[arg(long, value_name = "NAME")]
    pub profile: String,
    /// Optional game name keyword (e.g. `魔兽世界`); omit to browse recommended games.
    #[arg(long, default_value = "", value_name = "KEYWORD")]
    pub query: String,
    /// Maximum number of games to return (1..=50).
    #[arg(long, default_value_t = 20, value_name = "N")]
    pub limit: u64,
    /// Starting offset when browsing without `--query`.
    #[arg(long, default_value_t = 0, value_name = "OFFSET")]
    pub offset: u64,
}

#[derive(Debug, Args)]
pub struct VideoPoisArgs {
    /// Profile signed in to Creator Studio.
    #[arg(long, value_name = "NAME")]
    pub profile: String,
    /// Location search keyword.
    #[arg(long, value_name = "KEYWORDS")]
    pub query: String,
    /// Results per page (1..=50).
    #[arg(long, default_value_t = 10, value_name = "N")]
    pub count: u64,
    /// 1-based result page.
    #[arg(long, default_value_t = 1, value_name = "PAGE")]
    pub page: u64,
}

#[derive(Debug, Args)]
pub struct VideoTagsArgs {
    /// Profile signed in to Creator Studio.
    #[arg(long, value_name = "NAME")]
    pub profile: String,
    /// Hashtag search keyword (leading `#` stripped automatically).
    #[arg(long, value_name = "KEYWORD")]
    pub query: String,
}

#[derive(Debug, Args)]
pub struct VideoItemInfoArgs {
    /// Profile signed in to Creator Studio.
    #[arg(long, value_name = "NAME")]
    pub profile: String,
    /// Target work `aweme_id`.
    #[arg(long = "aweme-id", value_name = "AWEME_ID")]
    pub aweme_id: String,
}

#[derive(Debug, Subcommand)]
pub enum VideoCommand {
    /// Preview or confirm publishing a video via Creator Studio (two-phase write, defaults to private).
    #[command(
        long_about = "Publish a local video via Douyin Creator Studio using two-phase write safety.\n\nPhase 1 (preview, omit --confirm): hashes the video and optional covers locally, validates metadata, resolves optional --mix-name / --game / --poi-query, and saves a single-use plan (no upload or publish occurs).\nPhase 2 (execute, pass --confirm --plan-id <id>): re-verifies file hashes, uploads media via VOD/ImageX, enables transcoding, and submits create_v2 once.\nOn WRITE_RESULT_UNKNOWN, never auto-retry; inspect with `doudou video works --profile <name>`.",
        after_help = "EXAMPLES:\n  doudou video publish --profile work --file movie.mp4 --title \"测试标题\" --tags 旅行,美食          # 第一步：生成预览计划（默认私密）\n  doudou video publish --profile work --file movie.mp4 --mix-name \"副本攻略\" --game \"魔兽世界\"      # 直选合集并挂载游戏标签预览\n  doudou video publish --profile work --file movie.mp4 --cover cover.jpg --visibility public        # 带封面与可见范围预览\n  doudou video publish --profile work --confirm --plan-id plan-...                                  # 第二步：用户确认后执行一次\n\nERROR CODES: PLAN_ID_REQUIRED, PLAN_ALREADY_USED, PLAN_DRIFTED, VIDEO_FILE_NOT_FOUND, VIDEO_FILE_TOO_LARGE, IMAGE_NOT_FOUND, IMAGE_TOO_LARGE, MIX_NOT_FOUND, MIX_AMBIGUOUS, GAME_ANCHOR_NOT_FOUND, GAME_ANCHOR_AMBIGUOUS, POI_NOT_FOUND, CREATOR_AUTH_UNAVAILABLE, UPLOAD_FAILED, TRANSCODE_TIMEOUT, WRITE_VERIFICATION_REQUIRED, VIDEO_WRITE_FAILED, WRITE_RESULT_UNKNOWN"
    )]
    Publish {
        #[command(flatten)]
        args: Box<PublishArgs>,
    },
    /// List Creator Studio works (paginated read-only query; also used for post-publish readback).
    #[command(
        long_about = "Read a page of works from Douyin Creator Studio (`/janus/douyin/creator/pc/work_list`), including private, scheduled, reviewing, and published videos. Use this to verify publication state after `video publish` or on `WRITE_RESULT_UNKNOWN`.",
        after_help = "EXAMPLES:\n  doudou video works --profile work                       # 查看最新 20 条创作者作品\n  doudou video works --profile work --count 50 --cursor 0 # 指定分页数量与游标\n\nERROR CODES: CREATOR_AUTH_UNAVAILABLE, PROTOCOL_SCHEMA_DRIFTED"
    )]
    Works(Box<VideoWorksArgs>),
    /// Fast Creator Studio comments query across all works or one work (supports unreplied/sort/replies).
    #[command(
        long_about = "Fast read-only query against Douyin Creator Studio's comment management APIs (`creator.douyin.com`) without visiting main-site `/video/<id>` pages.\n\nOmit `--aweme-id` to scan all recent works that have comments (skipping zero-comment works) and return a unified globally sorted comment feed in seconds. Pass `--filter unreplied` to pull only comments awaiting your reply, and `--include-replies` to attach nested reply threads.",
        after_help = "EXAMPLES:\n  doudou video comments --profile work                                           # 秒级拉取全账号有评论作品的最新评论\n  doudou video comments --profile work --filter unreplied --include-replies      # 仅拉取全部待回复评论及楼中楼回复\n  doudou video comments --profile work --aweme-id 7300000000000000000 --sort hot # 查看单个作品的热门评论\n\nERROR CODES: CREATOR_AUTH_UNAVAILABLE, CREATOR_COMMENTS_FAILED, PROTOCOL_SCHEMA_DRIFTED, INVALID_PARAMS"
    )]
    Comments(Box<VideoCommentsArgs>),
    /// Collect a video's detail, optional cover image, and complete comment/reply tree.
    #[command(
        long_about = "Collect a video's detail metadata, optional cover image, and full root + nested reply comment tree into local storage with resumable checkpoints.\n\nReuses an active `www.douyin.com` page via direct in-page fetch without full page reloads when possible. Pass `--incremental` to stop early on already-collected history and skip complete reply threads; pass `--skip-cover` to skip downloading `cover.bin`.",
        after_help = "EXAMPLES:\n  doudou video collect --profile work --sec-uid MS4w... --aweme-id 7300000000000000000\n  doudou video collect --profile work --sec-uid MS4w... --aweme-id 7300000000000000000 --incremental --skip-cover"
    )]
    Collect(Box<VideoCollectArgs>),
    /// List Creator Studio mixes / playlists (read-only query for `--mix-id` / `--mix-name`).
    #[command(
        long_about = "Read the signed-in creator's mixes/playlists from Douyin Creator Studio (`/web/api/mix/list/`), including mix_id, mix_name, status_label, cover_uri, episode count, and play/collect metrics. Pass `--all` to list across draft, reviewing, public, and private/self-see mixes.",
        after_help = "EXAMPLES:\n  doudou video mixes --profile work\n  doudou video mixes --profile work --all\n  doudou video mixes --profile work --count 50 --status 2\n\nERROR CODES: CREATOR_AUTH_UNAVAILABLE, CREATOR_MIX_LIST_FAILED, PROTOCOL_SCHEMA_DRIFTED"
    )]
    Mixes(Box<VideoMixesArgs>),
    /// Read a Creator Studio mix's metadata, visibility, cover URI, and episode stats.
    #[command(
        name = "mix-detail",
        long_about = "Read a single Creator Studio mix's metadata (`/web/api/mix/detail/`) by `--mix-id` or `--mix-name`, including title, description, cover_uri, visibility status, episode count, and punish status.",
        after_help = "EXAMPLES:\n  doudou video mix-detail --profile work --mix-id 7720671173280794666\n  doudou video mix-detail --profile work --mix-name \"副本攻略\"\n\nERROR CODES: INVALID_PARAMS, MIX_NOT_FOUND, MIX_AMBIGUOUS, CREATOR_AUTH_UNAVAILABLE, CREATOR_MIX_LIST_FAILED, CREATOR_MIX_DETAIL_FAILED, PROTOCOL_SCHEMA_DRIFTED"
    )]
    MixDetail(Box<VideoMixDetailArgs>),
    /// List episode works inside a Creator Studio mix in episode order.
    #[command(
        name = "mix-items",
        visible_alias = "mix-episodes",
        long_about = "List works inside a Creator Studio mix (`/web/api/mix/item/list/`) by `--mix-id` or `--mix-name`, returning episode numbers, aweme_ids, titles, cover URIs, and pagination cursors.",
        after_help = "EXAMPLES:\n  doudou video mix-items --profile work --mix-name \"副本攻略\"\n  doudou video mix-items --profile work --mix-id 7720671173280794666 --count 50 --cursor 0\n\nERROR CODES: INVALID_PARAMS, MIX_NOT_FOUND, MIX_AMBIGUOUS, CREATOR_AUTH_UNAVAILABLE, CREATOR_MIX_LIST_FAILED, CREATOR_MIX_ITEMS_FAILED, PROTOCOL_SCHEMA_DRIFTED"
    )]
    MixItems(Box<VideoMixItemsArgs>),
    /// Preview or confirm creating a Creator Studio mix / collection (two-phase write).
    #[command(
        name = "mix-create",
        long_about = "Create a new Creator Studio mix/collection (`/web/api/mix/create/`) using 100% protocol-direct two-phase write safety (`dom_operations: 0`). Supports `--title` (2..=20 chars), optional `--desc` (5..=200 chars), optional local `--cover` image (`<= 5 MiB`, uploaded via `ImageX`) or `--cover-uri`, and optional initial ordered `--items`.",
        after_help = "EXAMPLES:\n  doudou video mix-create --profile work --title \"魔兽副本攻略\" --desc \"从零开始的团本教学合集\" --cover ./cover.png --items 73001,73002\n  doudou video mix-create --profile work --confirm --plan-id plan-...\n\nERROR CODES: INVALID_PARAMS, IMAGE_NOT_FOUND, IMAGE_TOO_LARGE, MEDIA_PROCESSING_FAILED, PLAN_ID_REQUIRED, PLAN_DRIFTED, PLAN_ALREADY_USED, CREATOR_AUTH_UNAVAILABLE, UPLOAD_FAILED, CSRF_TOKEN_UNAVAILABLE, VIDEO_WRITE_FAILED, WRITE_VERIFICATION_REQUIRED, WRITE_RESULT_UNKNOWN"
    )]
    MixCreate(Box<VideoMixCreateArgs>),
    /// Preview or confirm updating a Creator Studio mix's title, description, cover, or visibility.
    #[command(
        name = "mix-update",
        visible_alias = "mix-edit",
        long_about = "Edit an existing Creator Studio mix's metadata or visibility (`/web/api/mix/update/`) using two-phase write safety. Unspecified fields (`--title`, `--desc`, `--cover`) automatically preserve the mix's current values fetched at preview time.",
        after_help = "EXAMPLES:\n  doudou video mix-update --profile work --mix-name \"副本攻略\" --title \"大秘境冲层攻略\" --visibility public\n  doudou video mix-update --profile work --mix-id 7720... --cover ./new_cover.jpg --desc \"更新后的完整赛季合集简介\"\n  doudou video mix-update --profile work --mix-id 7720... --visibility private\n  doudou video mix-update --profile work --confirm --plan-id plan-...\n\nERROR CODES: INVALID_PARAMS, MIX_NOT_FOUND, MIX_AMBIGUOUS, IMAGE_NOT_FOUND, IMAGE_TOO_LARGE, MEDIA_PROCESSING_FAILED, PLAN_ID_REQUIRED, PLAN_DRIFTED, PLAN_ALREADY_USED, CREATOR_AUTH_UNAVAILABLE, CREATOR_MIX_LIST_FAILED, CREATOR_MIX_DETAIL_FAILED, PROTOCOL_SCHEMA_DRIFTED, UPLOAD_FAILED, CSRF_TOKEN_UNAVAILABLE, VIDEO_WRITE_FAILED, WRITE_VERIFICATION_REQUIRED, WRITE_RESULT_UNKNOWN"
    )]
    MixUpdate(Box<VideoMixUpdateArgs>),
    /// Preview or confirm adding, removing, or reordering works inside a Creator Studio mix.
    #[command(
        name = "mix-items-edit",
        visible_alias = "mix-edit-items",
        long_about = "Add, remove, or reorder episode works in a Creator Studio mix (`/web/api/mix/item/editlist/`) using two-phase write safety. Pass `--add` (with optional 1-based `--position`) and/or `--remove` for incremental edits, or `--items` to specify the complete desired episode order.",
        after_help = "EXAMPLES:\n  doudou video mix-items-edit --profile work --mix-name \"副本攻略\" --add 73003,73004\n  doudou video mix-items-edit --profile work --mix-name \"副本攻略\" --remove 73001 --add 73005 --position 1\n  doudou video mix-items-edit --profile work --mix-id 7720... --items 73002,73001,73003\n  doudou video mix-items-edit --profile work --confirm --plan-id plan-...\n\nERROR CODES: INVALID_PARAMS, MIX_NOT_FOUND, MIX_AMBIGUOUS, MIX_ITEM_NOT_FOUND, PLAN_ID_REQUIRED, PLAN_ALREADY_USED, CREATOR_AUTH_UNAVAILABLE, CREATOR_MIX_LIST_FAILED, CREATOR_MIX_DETAIL_FAILED, CREATOR_MIX_ITEMS_FAILED, PROTOCOL_SCHEMA_DRIFTED, CSRF_TOKEN_UNAVAILABLE, VIDEO_WRITE_FAILED, WRITE_VERIFICATION_REQUIRED, WRITE_RESULT_UNKNOWN"
    )]
    MixItemsEdit(Box<VideoMixItemsEditArgs>),
    /// Preview or confirm swapping/updating display order between two Creator Studio mixes.
    #[command(
        name = "mix-reorder",
        long_about = "Update Creator Studio mix display ordering between two mixes (`/web/api/mix/order/update/`) using two-phase write safety.",
        after_help = "EXAMPLES:\n  doudou video mix-reorder --profile work --mix-name-a \"第一季\" --mix-name-b \"第二季\"\n  doudou video mix-reorder --profile work --confirm --plan-id plan-...\n\nERROR CODES: INVALID_PARAMS, MIX_NOT_FOUND, MIX_AMBIGUOUS, PLAN_ID_REQUIRED, PLAN_ALREADY_USED, CREATOR_AUTH_UNAVAILABLE, CREATOR_MIX_LIST_FAILED, CREATOR_MIX_DETAIL_FAILED, PROTOCOL_SCHEMA_DRIFTED, CSRF_TOKEN_UNAVAILABLE, VIDEO_WRITE_FAILED, WRITE_VERIFICATION_REQUIRED, WRITE_RESULT_UNKNOWN"
    )]
    MixReorder(Box<VideoMixReorderArgs>),
    /// Preview or confirm deleting a Creator Studio mix / collection (keeps underlying videos).
    #[command(
        name = "mix-delete",
        visible_alias = "mix-destroy",
        long_about = "Delete/destroy a Creator Studio mix (`/web/api/mix/destroy/`) using two-phase write confirmation and post-delete readback via `video mixes --all`.",
        after_help = "EXAMPLES:\n  doudou video mix-delete --profile work --mix-name \"旧合集\"\n  doudou video mix-delete --profile work --confirm --plan-id plan-...\n\nERROR CODES: INVALID_PARAMS, MIX_NOT_FOUND, MIX_AMBIGUOUS, PLAN_ID_REQUIRED, PLAN_ALREADY_USED, CREATOR_AUTH_UNAVAILABLE, CREATOR_MIX_LIST_FAILED, CREATOR_MIX_DETAIL_FAILED, PROTOCOL_SCHEMA_DRIFTED, CSRF_TOKEN_UNAVAILABLE, VIDEO_WRITE_FAILED, WRITE_VERIFICATION_REQUIRED, WRITE_RESULT_UNKNOWN"
    )]
    MixDelete(Box<VideoMixDeleteArgs>),
    /// Search or browse attachable Creator Studio game anchor tags (type `13017`, e.g. `魔兽世界`).
    #[command(
        visible_alias = "anchors",
        long_about = "Search or browse attachable Creator Studio game anchor tags (`/webcast/gamecp/mount_page/search` and `game_list`). Pass `--query` (e.g. `魔兽世界`) to search by game name, or omit `--query` to list recommended games. Returned `anchor` objects can be passed to `video publish --game <name>` or `--anchor-json`.",
        after_help = "EXAMPLES:\n  doudou video games --profile work --query \"魔兽世界\"\n  doudou video games --profile work --limit 20\n\nERROR CODES: CREATOR_AUTH_UNAVAILABLE, CREATOR_GAME_SEARCH_FAILED, PROTOCOL_SCHEMA_DRIFTED"
    )]
    Games(Box<VideoGamesArgs>),
    /// Search Creator Studio location POIs for video publishing (`--poi-id` / `--poi-query`).
    #[command(
        long_about = "Search Douyin location POIs (`/aweme/v1/poi/search/`) to inspect `poi_id`, `poi_name`, and address metadata before publishing.",
        after_help = "EXAMPLES:\n  doudou video pois --profile work --query \"北京\"\n\nERROR CODES: CREATOR_AUTH_UNAVAILABLE, CREATOR_POI_SEARCH_FAILED, INVALID_PARAMS, PROTOCOL_SCHEMA_DRIFTED"
    )]
    Pois(Box<VideoPoisArgs>),
    /// Search Creator Studio hashtag suggestions and view counts.
    #[command(
        visible_alias = "hashtags",
        long_about = "Query Douyin hashtag suggestions (`/aweme/v1/search/challengesug/`) to discover canonical hashtag names and `cid` values before publishing.",
        after_help = "EXAMPLES:\n  doudou video tags --profile work --query \"魔兽世界\"\n\nERROR CODES: CREATOR_AUTH_UNAVAILABLE, INVALID_PARAMS, PROTOCOL_SCHEMA_DRIFTED"
    )]
    Tags(Box<VideoTagsArgs>),
    /// Fetch detailed Creator Studio metadata for a single work (including mix and anchor info).
    #[command(
        name = "item-info",
        long_about = "Read a single Creator Studio work's full metadata (`/web/api/media/item/info/`), including attached `mix_info`, `anchor_info`, `statistics`, `status`, and `video_control`.",
        after_help = "EXAMPLES:\n  doudou video item-info --profile work --aweme-id 7300000000000000000\n\nERROR CODES: VIDEO_TARGET_REQUIRED, CREATOR_AUTH_UNAVAILABLE, CREATOR_ITEM_INFO_FAILED, PROTOCOL_SCHEMA_DRIFTED"
    )]
    ItemInfo(Box<VideoItemInfoArgs>),
    /// Preview or confirm deleting a Creator Studio work (two-phase write).
    #[command(
        long_about = "Delete a published or private work in Creator Studio (`/web/api/media/aweme/delete/`) using two-phase write confirmation with post-delete readback via `video works`.",
        after_help = "EXAMPLES:\n  doudou video delete --profile work --aweme-id 7300000000000000000\n  doudou video delete --profile work --confirm --plan-id plan-...\n\nERROR CODES: VIDEO_TARGET_REQUIRED, PLAN_ID_REQUIRED, PLAN_ALREADY_USED, CREATOR_AUTH_UNAVAILABLE, VIDEO_WRITE_FAILED, WRITE_RESULT_UNKNOWN"
    )]
    Delete(Box<VideoDeleteArgs>),
    /// Preview or confirm posting a top-level comment (text, image, or text+image) on a video.
    #[command(
        after_help = "EXAMPLES:\n  doudou video comment --profile work --sec-uid MS4w... --aweme-id 7300... --text \"Great video!\"\n  doudou video comment --profile work --sec-uid MS4w... --aweme-id 7300... --image ./pic.png\n  doudou video comment --profile work --sec-uid MS4w... --aweme-id 7300... --text \"看图\" --image ./pic.png\n  doudou video comment --profile work --confirm --plan-id plan-..."
    )]
    Comment(Box<VideoCommentArgs>),
    /// Preview or confirm replying (text, image, or text+image) to an existing collected video comment.
    #[command(
        after_help = "EXAMPLES:\n  doudou video reply --profile work --sec-uid MS4w... --aweme-id 7300... --comment-id 7400... --text \"Thanks!\"\n  doudou video reply --profile work --sec-uid MS4w... --aweme-id 7300... --comment-id 7400... --image ./pic.png\n  doudou video reply --profile work --confirm --plan-id plan-..."
    )]
    Reply(Box<VideoReplyArgs>),
    /// Preview or confirm deleting a video comment (optionally also blocking the commenter in Creator Studio).
    #[command(
        name = "comment-delete",
        after_help = "EXAMPLES:\n  doudou video comment-delete --profile work --aweme-id 7300... --comment-id 7400...\n  doudou video comment-delete --profile work --aweme-id 7300... --comment-id 7400... --block\n  doudou video comment-delete --profile work --confirm --plan-id plan-..."
    )]
    CommentDelete(Box<VideoCommentDeleteArgs>),
    /// Preview or confirm liking or unliking a video (two-phase write).
    #[command(
        after_help = "EXAMPLES:\n  doudou video digg --profile work --aweme-id 7300...\n  doudou video digg --profile work --aweme-id 7300... --unlike\n  doudou video digg --profile work --confirm --plan-id plan-..."
    )]
    Digg(Box<VideoDiggArgs>),
    /// Preview or confirm favoriting (bookmarking) or unfavoriting a video (two-phase write).
    #[command(
        visible_alias = "bookmark",
        after_help = "EXAMPLES:\n  doudou video favorite --profile work --aweme-id 7300...\n  doudou video favorite --profile work --aweme-id 7300... --unfavorite\n  doudou video favorite --profile work --confirm --plan-id plan-..."
    )]
    Favorite(Box<VideoFavoriteArgs>),
    /// Preview or confirm liking a collected video comment (verified by protocol read-back).
    #[command(
        after_help = "EXAMPLES:\n  doudou video like --profile work --sec-uid MS4w... --aweme-id 7300... --comment-id 7400...\n  doudou video like --profile work --confirm --plan-id plan-..."
    )]
    Like(Box<VideoLikeArgs>),
}

/// Arguments for `doudou page-doctor` / `ui-probe` / `diagnose`.
#[derive(Debug, Args)]
pub struct PageDoctorArgs {
    /// Profile name.
    #[arg(long, value_name = "NAME")]
    pub profile: String,

    /// Optional baseline report JSON file path for comparison.
    #[arg(long, value_name = "PATH")]
    pub baseline: Option<PathBuf>,

    /// Optional conversation name to open and probe composer/send controls (read-only, never sends).
    #[arg(long, value_name = "CONVERSATION")]
    pub conversation: Option<String>,
}

/// Self-describing discovery subcommands under `doudou cli`.
#[derive(Debug, Subcommand)]
pub enum CliMetaCommand {
    /// Search commands, aliases, flags, examples, and error codes by English or Chinese intent.
    #[command(
        after_help = "EXAMPLES:\n  doudou cli search \"发视频\"         # 中文意图检索\n  doudou cli search \"封面\"\n  doudou cli search \"send\" --json\n  doudou cli search \"WRITE_RESULT_UNKNOWN\""
    )]
    Search {
        /// Free-text search query (English or Chinese words matching command, flag, intent, or error code).
        #[arg(required = true, num_args = 1.., value_name = "QUERY")]
        query: Vec<String>,

        /// Emit structured machine-readable JSON instead of human-readable ranked output.
        #[arg(long)]
        json: bool,

        /// Maximum number of ranked command matches to return.
        #[arg(long, default_value_t = 12, value_name = "N")]
        limit: usize,
    },

    /// Emit machine-readable JSON schema introspected directly from the live `clap::Command` tree.
    #[command(
        after_help = "EXAMPLES:\n  doudou cli schema\n  doudou cli schema doctor\n  doudou cli schema video publish\n  doudou cli schema protocol send"
    )]
    Schema {
        /// Optional command path to scope the schema (e.g. `doctor`, `video publish`, `protocol send`).
        #[arg(value_name = "COMMAND")]
        command: Vec<String>,
    },

    /// Print a compact, scannable overview of every subcommand, its read/write semantics, and key flags.
    #[command(
        visible_aliases = ["list", "ls"],
        after_help = "EXAMPLES:\n  doudou cli tree                 # 列出全部命令树\n  doudou cli tree --filter write  # 只看两阶段写命令\n  doudou cli tree --json          # 导出紧凑 JSON 命令树"
    )]
    Tree {
        /// Filter commands by execution semantics.
        #[arg(long, value_enum, default_value_t = CliTreeFilter::All, value_name = "KIND")]
        filter: CliTreeFilter,

        /// Emit structured JSON instead of a human-readable tree.
        #[arg(long)]
        json: bool,
    },

    /// Browse or search the stable error-code catalog with recovery guidance and related commands.
    #[command(
        visible_aliases = ["error", "codes"],
        after_help = "EXAMPLES:\n  doudou cli errors                         # 查看全部错误码手册\n  doudou cli errors WRITE_RESULT_UNKNOWN    # 查询指定错误码\n  doudou cli errors --category VIDEO        # 按分类筛选错误码\n  doudou cli errors \"验证\" --json            # 按中文关键词筛选并输出 JSON"
    )]
    Errors {
        /// Optional search filter matching error code, category, description, recovery, or Chinese intent.
        #[arg(value_name = "QUERY")]
        query: Vec<String>,

        /// Filter by error category (e.g. AUTH, PLAN, WRITE, VIDEO, BROKER, CHAT, PROTOCOL, INPUT).
        #[arg(long, value_name = "CATEGORY")]
        category: Option<String>,

        /// Emit structured JSON instead of formatted text.
        #[arg(long)]
        json: bool,
    },
}
