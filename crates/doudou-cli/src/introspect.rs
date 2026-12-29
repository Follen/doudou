//! Self-describing CLI introspection: `cli search`, `cli schema`, `cli tree`, `cli errors`,
//! and `bit`-style structured root help.
//!
//! All command paths, aliases, flags, defaults, possible values, and help text are extracted
//! directly from `Cli::command()` so discovery output can never drift from actual CLI parsing.

use std::collections::{BTreeMap, BTreeSet};
use std::fmt::Write as _;

use clap::{Arg, ArgAction, Command, CommandFactory as _};
use doudou_core::{DoudouError, Result};
use serde::Serialize;
use serde_json::{Value, json};

use crate::args::{Cli, CliTreeFilter};

/// Schema version identifier emitted by `doudou cli schema`.
pub const CLI_SCHEMA_VERSION: &str = "doudou.cli-schema.v1";
/// Schema version identifier emitted by `doudou cli tree --json`.
pub const CLI_TREE_SCHEMA_VERSION: &str = "doudou.cli-tree.v1";
/// Schema version identifier emitted by `doudou cli errors --json`.
pub const CLI_ERRORS_SCHEMA_VERSION: &str = "doudou.cli-errors.v1";

/// Detailed documentation for one enum value accepted by a CLI argument.
#[derive(Debug, Clone, Serialize)]
pub struct PossibleValueDoc {
    pub name: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub help: Option<String>,
}

/// Machine-readable description of a single CLI argument or flag.
#[derive(Debug, Clone, Serialize)]
pub struct ArgSchema {
    pub id: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub long: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub short: Option<char>,
    pub positional: bool,
    pub required: bool,
    pub takes_value: bool,
    pub multiple: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub value_name: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub help_heading: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub env: Option<String>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub default_values: Vec<String>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub possible_values: Vec<String>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub possible_value_details: Vec<PossibleValueDoc>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub help: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub long_help: Option<String>,
}

/// Machine-readable description of a CLI command or subcommand.
#[derive(Debug, Clone, Serialize)]
pub struct CommandSchema {
    pub path: String,
    pub name: String,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub aliases: Vec<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub about: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub zh_summary: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub long_about: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub examples: Option<String>,
    pub semantics: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub broker_command: Option<String>,
    pub two_phase_write: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub readback_command: Option<String>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub workflow: Vec<String>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub related_error_codes: Vec<String>,
    pub args: Vec<ArgSchema>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub subcommands: Vec<CommandSchema>,
}

/// Stable error code catalog entry included in `cli schema` and searchable via `cli search`.
#[derive(Debug, Clone, Serialize)]
pub struct ErrorCodeDoc {
    pub code: &'static str,
    pub category: &'static str,
    pub description: &'static str,
    pub recovery: &'static str,
}

/// Ranked command match returned by `doudou cli search`.
#[derive(Debug, Clone, Serialize)]
pub struct SearchMatch {
    pub path: String,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub aliases: Vec<String>,
    pub about: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub zh_summary: Option<String>,
    pub semantics: String,
    pub two_phase_write: bool,
    pub score: u32,
    pub matched_in: Vec<String>,
    pub key_flags: Vec<String>,
}

/// Full structured output returned by `doudou cli search --json`.
#[derive(Debug, Clone, Serialize)]
pub struct SearchResponse {
    pub query: String,
    pub total_matches: usize,
    pub matches: Vec<SearchMatch>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub matched_error_codes: Vec<ErrorCodeDoc>,
}

/// Compact leaf command entry emitted by `doudou cli tree`.
#[derive(Debug, Clone, Serialize)]
pub struct TreeCommandEntry {
    pub path: String,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub aliases: Vec<String>,
    pub semantics: String,
    pub two_phase_write: bool,
    pub about: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub zh_summary: Option<String>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub key_flags: Vec<String>,
}

/// Top-level command group emitted by `doudou cli tree`.
#[derive(Debug, Clone, Serialize)]
pub struct TreeGroup {
    pub name: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub zh_summary: Option<String>,
    pub commands: Vec<TreeCommandEntry>,
}

/// Structured response emitted by `doudou cli tree --json`.
#[derive(Debug, Clone, Serialize)]
pub struct TreeResponse {
    pub schema: &'static str,
    pub version: &'static str,
    pub filter: String,
    pub total_commands: usize,
    pub groups: Vec<TreeGroup>,
}

/// Error catalog entry enriched with related command paths for `doudou cli errors`.
#[derive(Debug, Clone, Serialize)]
pub struct ErrorCatalogEntry {
    pub code: &'static str,
    pub category: &'static str,
    pub description: &'static str,
    pub recovery: &'static str,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub commands: Vec<String>,
}

/// Structured response emitted by `doudou cli errors --json`.
#[derive(Debug, Clone, Serialize)]
pub struct ErrorCatalogResponse {
    pub schema: &'static str,
    pub version: &'static str,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub query: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub category: Option<String>,
    pub total: usize,
    pub categories: Vec<String>,
    pub errors: Vec<ErrorCatalogEntry>,
}

#[derive(Debug, Clone, Copy)]
struct CommandContract {
    semantics: &'static str,
    broker_command: Option<&'static str>,
    two_phase_write: bool,
    error_codes: &'static [&'static str],
    keywords: &'static [&'static str],
}

fn command_contract(path: &str) -> CommandContract {
    match path {
        "doctor" => CommandContract {
            semantics: "local",
            broker_command: None,
            two_phase_write: false,
            error_codes: &[
                "LEGACY_UNSUPPORTED",
                "CHROME_NOT_FOUND",
                "CHROME_LAUNCH_FAILED",
                "CDP_CONNECT_FAILED",
                "PROFILE_NOT_FOUND",
            ],
            keywords: &[
                "health",
                "chrome",
                "appdata",
                "doudou_home",
                "cdp",
                "probe",
                "readiness",
            ],
        },
        "profile list" => CommandContract {
            semantics: "local",
            broker_command: None,
            two_phase_write: false,
            error_codes: &["LEGACY_UNSUPPORTED", "IO_ERROR"],
            keywords: &["appdata", "profiles", "accounts", "lock", "doudou_home"],
        },
        "profile create" => CommandContract {
            semantics: "local",
            broker_command: None,
            two_phase_write: false,
            error_codes: &[
                "PROFILE_EXISTS",
                "LEGACY_UNSUPPORTED",
                "INVALID_PATH_SEGMENT",
            ],
            keywords: &["appdata", "new", "chrome-config", "v3", "doudou_home"],
        },
        "profile status" => CommandContract {
            semantics: "local",
            broker_command: Some("status"),
            two_phase_write: false,
            error_codes: &[
                "PROFILE_NOT_FOUND",
                "PROFILE_METADATA_MISMATCH",
                "LEGACY_UNSUPPORTED",
            ],
            keywords: &["show", "info", "appdata", "broker", "paths"],
        },
        "profile login" => CommandContract {
            semantics: "control",
            broker_command: Some("login.wait"),
            two_phase_write: false,
            error_codes: &[
                "PROFILE_NOT_FOUND",
                "AUTH_LOGIN_REQUIRED",
                "LOGIN_REQUIRED",
                "VERIFICATION_REQUIRED",
                "BROKER_START_TIMEOUT",
            ],
            keywords: &["qrcode", "auth", "headed", "takeover", "signin"],
        },
        "session login" => CommandContract {
            semantics: "control",
            broker_command: Some("login.wait"),
            two_phase_write: false,
            error_codes: &[
                "PROFILE_NOT_FOUND",
                "AUTH_LOGIN_REQUIRED",
                "AUTH_LOGIN_TIMEOUT",
                "AUTH_QR_NOT_READY",
                "AUTH_QR_REJECTED",
                "LOGIN_REQUIRED",
                "VERIFICATION_REQUIRED",
                "BROKER_START_TIMEOUT",
            ],
            keywords: &[
                "qrcode", "qr", "headless", "sms", "auth", "headed", "takeover", "signin",
            ],
        },
        "profile delete" => CommandContract {
            semantics: "local",
            broker_command: None,
            two_phase_write: false,
            error_codes: &["PROFILE_NOT_FOUND", "PROFILE_LOCKED", "LEGACY_UNSUPPORTED"],
            keywords: &["remove", "appdata", "cleanup", "messages"],
        },
        "session status" => CommandContract {
            semantics: "read",
            broker_command: Some("session.status"),
            two_phase_write: false,
            error_codes: &[
                "PROFILE_NOT_FOUND",
                "AUTH_LOGIN_REQUIRED",
                "VERIFICATION_REQUIRED",
                "BROKER_NOT_RUNNING",
            ],
            keywords: &["login", "takeover", "headless", "im", "auth"],
        },
        "session refresh" => CommandContract {
            semantics: "control",
            broker_command: Some("session.refresh"),
            two_phase_write: false,
            error_codes: &[
                "AUTH_LOGIN_REQUIRED",
                "LOGIN_REQUIRED",
                "VERIFICATION_REQUIRED",
            ],
            keywords: &["im", "init", "index", "reconnect"],
        },
        "session auth start" => CommandContract {
            semantics: "control",
            broker_command: Some("session.auth.start"),
            two_phase_write: false,
            error_codes: &[
                "PROFILE_NOT_FOUND",
                "AUTH_QR_NOT_READY",
                "AUTH_QR_REJECTED",
                "VERIFICATION_REQUIRED",
            ],
            keywords: &["headless", "qr", "qrcode", "scan", "login", "sms", "auth"],
        },
        "session auth status" => CommandContract {
            semantics: "read",
            broker_command: Some("session.auth.status"),
            two_phase_write: false,
            error_codes: &["PROFILE_NOT_FOUND", "BROKER_NOT_RUNNING"],
            keywords: &["headless", "qr", "qrcode", "scan", "sms", "login", "status"],
        },
        "session auth refresh-qr" => CommandContract {
            semantics: "control",
            broker_command: Some("session.auth.refresh_qr"),
            two_phase_write: false,
            error_codes: &["PROFILE_NOT_FOUND", "AUTH_QR_NOT_READY", "AUTH_QR_REJECTED"],
            keywords: &["headless", "qr", "qrcode", "refresh", "expired", "login"],
        },
        "session auth sms-send" => CommandContract {
            semantics: "control",
            broker_command: Some("session.auth.sms_send"),
            two_phase_write: false,
            error_codes: &[
                "PROFILE_NOT_FOUND",
                "AUTH_SMS_FORM_NOT_FOUND",
                "AUTH_SMS_BUTTON_NOT_FOUND",
                "AUTH_SMS_SEND_FAILED",
                "VERIFICATION_REQUIRED",
            ],
            keywords: &["headless", "sms", "phone", "otp", "code", "login"],
        },
        "session auth sms-verify" => CommandContract {
            semantics: "control",
            broker_command: Some("session.auth.sms_verify"),
            two_phase_write: false,
            error_codes: &[
                "MISSING_ARGUMENT",
                "AUTH_SMS_FORM_NOT_FOUND",
                "AUTH_SMS_VERIFY_FAILED",
                "VERIFICATION_REQUIRED",
            ],
            keywords: &["headless", "sms", "otp", "code", "verify", "login"],
        },
        "session auth wait" => CommandContract {
            semantics: "control",
            broker_command: Some("session.auth.wait"),
            two_phase_write: false,
            error_codes: &[
                "AUTH_LOGIN_TIMEOUT",
                "AUTH_QR_REJECTED",
                "VERIFICATION_REQUIRED",
                "PROFILE_NOT_FOUND",
            ],
            keywords: &["headless", "qr", "qrcode", "scan", "wait", "login"],
        },
        "session auth export" => CommandContract {
            semantics: "control",
            broker_command: Some("session.auth.export"),
            two_phase_write: false,
            error_codes: &[
                "PROFILE_NOT_FOUND",
                "LOGIN_REQUIRED",
                "MISSING_ARGUMENT",
                "IO_ERROR",
            ],
            keywords: &[
                "cookie",
                "cookies",
                "export",
                "bundle",
                "transfer",
                "container",
                "docker",
                "auth",
                "login",
            ],
        },
        "session auth import" => CommandContract {
            semantics: "control",
            broker_command: Some("session.auth.import"),
            two_phase_write: false,
            error_codes: &[
                "PROFILE_NOT_FOUND",
                "MISSING_ARGUMENT",
                "AUTH_BUNDLE_INVALID",
                "AUTH_BUNDLE_MISSING_SESSION",
                "AUTH_IMPORT_REJECTED",
                "VERIFICATION_REQUIRED",
                "IO_ERROR",
            ],
            keywords: &[
                "cookie",
                "cookies",
                "import",
                "bundle",
                "transfer",
                "container",
                "docker",
                "headless",
                "auth",
                "login",
            ],
        },
        "session close" => CommandContract {
            semantics: "control",
            broker_command: Some("shutdown"),
            two_phase_write: false,
            error_codes: &["PROFILE_NOT_FOUND", "BROKER_STOP_TIMEOUT"],
            keywords: &["close", "stop", "shutdown", "chrome"],
        },
        "broker list" => CommandContract {
            semantics: "local",
            broker_command: None,
            two_phase_write: false,
            error_codes: &["IO_ERROR"],
            keywords: &["daemon", "running", "appdata", "processes"],
        },
        "broker status" => CommandContract {
            semantics: "local",
            broker_command: Some("status"),
            two_phase_write: false,
            error_codes: &["PROFILE_NOT_FOUND", "BROKER_NOT_RUNNING"],
            keywords: &["daemon", "health", "pid"],
        },
        "broker ping" => CommandContract {
            semantics: "read",
            broker_command: Some("ping"),
            two_phase_write: false,
            error_codes: &["BROKER_START_FAILED", "BROKER_CONNECT_FAILED"],
            keywords: &["pong", "liveness", "daemon"],
        },
        "broker stop" => CommandContract {
            semantics: "control",
            broker_command: Some("shutdown"),
            two_phase_write: false,
            error_codes: &["BROKER_STOP_TIMEOUT", "PROFILE_NOT_FOUND"],
            keywords: &["shutdown", "kill", "daemon"],
        },
        "broker stop-all" => CommandContract {
            semantics: "control",
            broker_command: Some("shutdown"),
            two_phase_write: false,
            error_codes: &["IO_ERROR"],
            keywords: &["shutdown", "all", "cleanup"],
        },
        "broker test-start" => CommandContract {
            semantics: "control",
            broker_command: Some("status"),
            two_phase_write: false,
            error_codes: &["BROKER_START_FAILED", "BROKER_START_TIMEOUT"],
            keywords: &["fake-browser", "smoke", "start"],
        },
        "broker serve" => CommandContract {
            semantics: "control",
            broker_command: None,
            two_phase_write: false,
            error_codes: &["PROFILE_LOCKED", "BROKER_BIND_FAILED", "PROFILE_NOT_FOUND"],
            keywords: &["daemon", "tcp", "server", "loopback"],
        },
        "conversations refresh" => CommandContract {
            semantics: "read",
            broker_command: Some("conversations.refresh"),
            two_phase_write: false,
            error_codes: &[
                "AUTH_LOGIN_REQUIRED",
                "PROTOCOL_SCHEMA_DRIFTED",
                "RATE_LIMITED",
            ],
            keywords: &[
                "chat", "group", "direct", "stranger", "request", "inbox", "list",
            ],
        },
        "conversations resolve" => CommandContract {
            semantics: "read",
            broker_command: Some("conversations.refresh"),
            two_phase_write: false,
            error_codes: &["RECIPIENT_NOT_FOUND", "CONVERSATION_AMBIGUOUS"],
            keywords: &["chat", "find", "lookup", "stranger"],
        },
        "conversations select" => CommandContract {
            semantics: "read",
            broker_command: Some("conversations.refresh"),
            two_phase_write: false,
            error_codes: &[
                "CONVERSATION_SNAPSHOT_DRIFTED",
                "INVALID_CONVERSATION_RANGE",
                "CONVERSATION_NUMBER_OUT_OF_RANGE",
            ],
            keywords: &["chat", "pick", "range", "index"],
        },
        "messages collect" => CommandContract {
            semantics: "read",
            broker_command: Some("messages.collect"),
            two_phase_write: false,
            error_codes: &[
                "INVALID_TIMESTAMP",
                "INVALID_TIME_WINDOW",
                "RECIPIENT_NOT_FOUND",
                "CONVERSATION_AMBIGUOUS",
                "MESSAGE_COLLECT_FAILED",
                "MESSAGE_PAGE_LIMIT",
                "MEDIA_MD5_MISMATCH",
                "MEDIA_URL_UNTRUSTED",
                "USER_INFO_LOOKUP_FAILED",
                "USER_INFO_RESPONSE_EMPTY",
                "USER_INFO_RESPONSE_INVALID",
                "PROTOCOL_SCHEMA_DRIFTED",
                "RATE_LIMITED",
            ],
            keywords: &[
                "chat", "history", "stranger", "request", "images", "aes-gcm", "protobuf",
            ],
        },
        "protocol send" | "chat send" => CommandContract {
            semantics: "write",
            broker_command: Some("chat.send.preview / chat.send.execute"),
            two_phase_write: true,
            error_codes: &[
                "PLAN_ID_REQUIRED",
                "PLAN_NOT_FOUND",
                "PLAN_EXPIRED",
                "PLAN_DRIFTED",
                "PLAN_ALREADY_USED",
                "STRANGER_WRITE_UNSUPPORTED",
                "SEND_PAYLOAD_INVALID",
                "MENTION_REQUIRES_GROUP",
                "MENTION_TARGET_NOT_FOUND",
                "MENTION_TARGET_AMBIGUOUS",
                "PARTICIPANT_LIST_FAILED",
                "IMAGE_NOT_FOUND",
                "IMAGE_TOO_LARGE",
                "VIDEO_FILE_NOT_FOUND",
                "VIDEO_FILE_TOO_LARGE",
                "UPLOAD_FAILED",
                "CONVERSATION_TICKET_MISSING",
                "CONVERSATION_TARGET_AMBIGUOUS",
                "MESSAGE_TARGET_AMBIGUOUS",
                "WRITE_RESULT_UNKNOWN",
            ],
            keywords: &[
                "message", "text", "image", "photo", "video", "mention", "at", "reply", "plan",
                "confirm",
            ],
        },
        "protocol send-batch" | "chat send-batch" => CommandContract {
            semantics: "write",
            broker_command: Some("chat.send.batch.preview / chat.send.batch.execute"),
            two_phase_write: true,
            error_codes: &[
                "PLAN_ID_REQUIRED",
                "PLAN_NOT_FOUND",
                "PLAN_EXPIRED",
                "PLAN_DRIFTED",
                "PLAN_ALREADY_USED",
                "BATCH_TOO_LARGE",
                "STRANGER_WRITE_UNSUPPORTED",
                "CONVERSATION_TARGET_AMBIGUOUS",
                "CHAT_COMPOSER_NOT_EMPTY",
                "WRITE_RESULT_UNKNOWN",
            ],
            keywords: &[
                "batch",
                "broadcast",
                "bulk",
                "multiple",
                "send",
                "plan",
                "confirm",
            ],
        },
        "protocol reply" | "chat reply" => CommandContract {
            semantics: "write",
            broker_command: Some("chat.send.preview / chat.send.execute"),
            two_phase_write: true,
            error_codes: &[
                "MISSING_ARGUMENT",
                "PLAN_ID_REQUIRED",
                "PLAN_ALREADY_USED",
                "SEND_PAYLOAD_INVALID",
                "MENTION_REQUIRES_GROUP",
                "MENTION_TARGET_NOT_FOUND",
                "MENTION_TARGET_AMBIGUOUS",
                "PARTICIPANT_LIST_FAILED",
                "IMAGE_NOT_FOUND",
                "IMAGE_TOO_LARGE",
                "VIDEO_FILE_NOT_FOUND",
                "VIDEO_FILE_TOO_LARGE",
                "UPLOAD_FAILED",
                "CONVERSATION_TICKET_MISSING",
                "CONVERSATION_TARGET_AMBIGUOUS",
                "MESSAGE_TARGET_AMBIGUOUS",
                "STRANGER_WRITE_UNSUPPORTED",
                "WRITE_RESULT_UNKNOWN",
            ],
            keywords: &[
                "quote", "respond", "message", "image", "photo", "video", "mention", "at", "send",
                "plan", "confirm",
            ],
        },
        "protocol capture" => CommandContract {
            semantics: "control",
            broker_command: Some("protocol.capture"),
            two_phase_write: false,
            error_codes: &["CAPTURE_INCOMPLETE", "AUTH_LOGIN_REQUIRED"],
            keywords: &["protobuf", "network", "debug", "diagnose", "capture"],
        },
        "chat like" => CommandContract {
            semantics: "write",
            broker_command: Some("chat.like.preview / chat.like.execute"),
            two_phase_write: true,
            error_codes: &[
                "PLAN_ID_REQUIRED",
                "PLAN_ALREADY_USED",
                "STRANGER_WRITE_UNSUPPORTED",
                "CONVERSATION_TARGET_AMBIGUOUS",
                "MESSAGE_TARGET_AMBIGUOUS",
                "SELF_IDENTITY_UNRESOLVED",
                "WRITE_RESULT_UNKNOWN",
            ],
            keywords: &[
                "reaction", "love", "heart", "unlike", "emoji", "message", "plan", "confirm",
            ],
        },
        "chat recall" => CommandContract {
            semantics: "write",
            broker_command: Some("chat.message.recall.preview / chat.message.recall.execute"),
            two_phase_write: true,
            error_codes: &[
                "PLAN_ID_REQUIRED",
                "PLAN_ALREADY_USED",
                "STRANGER_WRITE_UNSUPPORTED",
                "MESSAGE_TARGET_AMBIGUOUS",
                "WRITE_RESULT_UNKNOWN",
            ],
            keywords: &["recall", "undo", "revoke", "message", "plan", "confirm"],
        },
        "chat delete-message" => CommandContract {
            semantics: "write",
            broker_command: Some("chat.message.delete.preview / chat.message.delete.execute"),
            two_phase_write: true,
            error_codes: &[
                "PLAN_ID_REQUIRED",
                "PLAN_ALREADY_USED",
                "MESSAGE_TARGET_AMBIGUOUS",
                "WRITE_RESULT_UNKNOWN",
            ],
            keywords: &["delete", "remove", "message", "stranger", "plan", "confirm"],
        },
        "chat delete-conversation" => CommandContract {
            semantics: "write",
            broker_command: Some(
                "chat.conversation.delete.preview / chat.conversation.delete.execute",
            ),
            two_phase_write: true,
            error_codes: &[
                "PLAN_ID_REQUIRED",
                "PLAN_ALREADY_USED",
                "CONVERSATION_TARGET_AMBIGUOUS",
                "WRITE_RESULT_UNKNOWN",
            ],
            keywords: &[
                "delete",
                "remove",
                "conversation",
                "stranger",
                "plan",
                "confirm",
            ],
        },
        "chat mark-read" => CommandContract {
            semantics: "write",
            broker_command: Some(
                "chat.conversation.mark_read.preview / chat.conversation.mark_read.execute",
            ),
            two_phase_write: true,
            error_codes: &[
                "PLAN_ID_REQUIRED",
                "PLAN_ALREADY_USED",
                "CONVERSATION_TARGET_AMBIGUOUS",
                "WRITE_RESULT_UNKNOWN",
            ],
            keywords: &[
                "read", "unread", "badge", "stranger", "batch", "plan", "confirm",
            ],
        },
        "chat setting" => CommandContract {
            semantics: "write",
            broker_command: Some(
                "chat.conversation.setting.preview / chat.conversation.setting.execute",
            ),
            two_phase_write: true,
            error_codes: &[
                "PLAN_ID_REQUIRED",
                "PLAN_ALREADY_USED",
                "STRANGER_WRITE_UNSUPPORTED",
                "CONVERSATION_TARGET_AMBIGUOUS",
                "WRITE_RESULT_UNKNOWN",
            ],
            keywords: &[
                "pin", "stick", "mute", "favorite", "setting", "plan", "confirm",
            ],
        },
        "chat group-create" => CommandContract {
            semantics: "write",
            broker_command: Some("chat.group.create.preview / chat.group.create.execute"),
            two_phase_write: true,
            error_codes: &[
                "PLAN_ID_REQUIRED",
                "PLAN_ALREADY_USED",
                "WRITE_RESULT_UNKNOWN",
            ],
            keywords: &["group", "create", "members", "plan", "confirm"],
        },
        "chat group-add" => CommandContract {
            semantics: "write",
            broker_command: Some("chat.group.add.preview / chat.group.add.execute"),
            two_phase_write: true,
            error_codes: &[
                "PLAN_ID_REQUIRED",
                "PLAN_ALREADY_USED",
                "CONVERSATION_TARGET_AMBIGUOUS",
                "WRITE_RESULT_UNKNOWN",
            ],
            keywords: &["group", "invite", "add", "members", "plan", "confirm"],
        },
        "chat group-leave" => CommandContract {
            semantics: "write",
            broker_command: Some("chat.group.leave.preview / chat.group.leave.execute"),
            two_phase_write: true,
            error_codes: &[
                "PLAN_ID_REQUIRED",
                "PLAN_ALREADY_USED",
                "CONVERSATION_TARGET_AMBIGUOUS",
                "WRITE_RESULT_UNKNOWN",
            ],
            keywords: &["group", "leave", "quit", "dissolve", "plan", "confirm"],
        },
        "chat audio-text" => CommandContract {
            semantics: "read",
            broker_command: Some("chat.message.audio_text"),
            two_phase_write: false,
            error_codes: &[
                "AUDIO_RECOGNITION_FAILED",
                "MEDIA_RESOURCE_MISSING",
                "MESSAGE_TARGET_AMBIGUOUS",
            ],
            keywords: &["voice", "audio", "asr", "transcript", "speech", "text"],
        },
        "chat read-index" => CommandContract {
            semantics: "read",
            broker_command: Some("chat.conversation.read_index"),
            two_phase_write: false,
            error_codes: &["CONVERSATION_TARGET_AMBIGUOUS", "PROTOCOL_SCHEMA_DRIFTED"],
            keywords: &["read", "receipt", "index", "participants", "seen"],
        },
        "chat core-info" => CommandContract {
            semantics: "read",
            broker_command: Some("chat.conversation.core_info"),
            two_phase_write: false,
            error_codes: &["CONVERSATION_TARGET_AMBIGUOUS", "PROTOCOL_SCHEMA_DRIFTED"],
            keywords: &["group", "info", "notice", "owner", "metadata"],
        },
        "chat watch" => CommandContract {
            semantics: "read",
            broker_command: Some("chat.watch"),
            two_phase_write: false,
            error_codes: &[
                "AUTH_LOGIN_REQUIRED",
                "LOGIN_REQUIRED",
                "VERIFICATION_REQUIRED",
                "BROKER_STOPPING",
                "PROTOCOL_SCHEMA_DRIFTED",
            ],
            keywords: &[
                "watch",
                "stream",
                "follow",
                "ndjson",
                "cursor",
                "push",
                "websocket",
                "frontier",
                "realtime",
                "listen",
                "recall",
                "p2p",
                "stranger",
            ],
        },
        "live status" => CommandContract {
            semantics: "read",
            broker_command: Some("live.status"),
            two_phase_write: false,
            error_codes: &[
                "INVALID_PARAMS",
                "LIVE_STATUS_CHECK_FAILED",
                "LIVE_FEED_FOLLOW_FAILED",
                "LIVE_PROFILE_FAILED",
                "AUTH_LOGIN_REQUIRED",
                "VERIFICATION_REQUIRED",
            ],
            keywords: &[
                "live",
                "stream",
                "status",
                "broadcast",
                "anchor",
                "special-follow",
                "push-status",
                "webcast",
                "room",
                "web_rid",
            ],
        },
        "live watch" => CommandContract {
            semantics: "read",
            broker_command: Some("live.watch"),
            two_phase_write: false,
            error_codes: &[
                "INVALID_PARAMS",
                "LIVE_STATUS_CHECK_FAILED",
                "LIVE_FEED_FOLLOW_FAILED",
                "LIVE_PROFILE_FAILED",
                "AUTH_LOGIN_REQUIRED",
                "VERIFICATION_REQUIRED",
                "BROKER_STOPPING",
            ],
            keywords: &[
                "live",
                "watch",
                "notify",
                "notification",
                "push",
                "websocket",
                "frontier-pc",
                "bytelink",
                "special-follow",
                "broadcast",
                "anchor",
                "fallback",
                "follow",
                "ndjson",
            ],
        },
        "identity resolve" => CommandContract {
            semantics: "read",
            broker_command: Some("identity.resolve"),
            two_phase_write: false,
            error_codes: &[
                "LEGACY_UNSUPPORTED",
                "IDENTITY_NOT_FOUND",
                "IDENTITY_AMBIGUOUS",
                "IDENTITY_LOOKUP_FAILED",
                "IDENTITY_RESPONSE_EMPTY",
                "IDENTITY_RESPONSE_INVALID",
                "PROTOCOL_SCHEMA_DRIFTED",
            ],
            keywords: &["user", "douyin-id", "unique_id", "sec_uid", "uid"],
        },
        "videos collect" => CommandContract {
            semantics: "read",
            broker_command: Some("videos.collect"),
            two_phase_write: false,
            error_codes: &[
                "IDENTITY_NOT_FOUND",
                "IDENTITY_AMBIGUOUS",
                "IDENTITY_LOOKUP_FAILED",
                "VIDEO_COLLECT_FAILED",
                "VIDEO_RESPONSE_EMPTY",
                "VIDEO_RESPONSE_INVALID",
                "VIDEO_PAGE_LIMIT",
                "PROTOCOL_SCHEMA_DRIFTED",
                "RATE_LIMITED",
                "VERIFICATION_REQUIRED",
            ],
            keywords: &["user", "author", "aweme", "feed", "posts"],
        },
        "video collect" => CommandContract {
            semantics: "read",
            broker_command: Some("video.collect"),
            two_phase_write: false,
            error_codes: &[
                "VIDEO_TARGET_REQUIRED",
                "VIDEO_DETAIL_FAILED",
                "VIDEO_DETAIL_RESPONSE_EMPTY",
                "VIDEO_DETAIL_RESPONSE_INVALID",
                "VIDEO_DETAIL_MISMATCH",
                "COMMENT_COLLECT_FAILED",
                "COMMENT_RESPONSE_EMPTY",
                "COMMENT_RESPONSE_INVALID",
                "COMMENT_PAGE_LIMIT",
                "INVALID_COMMENT_CHECKPOINT",
                "INVALID_COMMENT_RECORD",
                "MEDIA_URL_UNTRUSTED",
                "PROTOCOL_SCHEMA_DRIFTED",
                "RATE_LIMITED",
            ],
            keywords: &[
                "aweme",
                "comments",
                "replies",
                "detail",
                "cover",
                "incremental",
                "skip-cover",
            ],
        },
        "video publish" => CommandContract {
            semantics: "write",
            broker_command: Some("video.publish.execute"),
            two_phase_write: true,
            error_codes: &[
                "PROFILE_NOT_FOUND",
                "LEGACY_UNSUPPORTED",
                "PLAN_ID_REQUIRED",
                "PLAN_ALREADY_USED",
                "PLAN_DRIFTED",
                "IMAGE_NOT_FOUND",
                "IMAGE_TOO_LARGE",
                "VIDEO_FILE_NOT_FOUND",
                "VIDEO_FILE_TOO_LARGE",
                "MIX_NOT_FOUND",
                "MIX_AMBIGUOUS",
                "GAME_ANCHOR_NOT_FOUND",
                "GAME_ANCHOR_AMBIGUOUS",
                "POI_NOT_FOUND",
                "CREATOR_AUTH_UNAVAILABLE",
                "UPLOAD_FAILED",
                "TRANSCODE_TIMEOUT",
                "WRITE_VERIFICATION_REQUIRED",
                "VIDEO_WRITE_FAILED",
                "WRITE_RESULT_UNKNOWN",
            ],
            keywords: &[
                "publish",
                "upload",
                "creator",
                "cover",
                "schedule",
                "visibility",
                "hashtag",
                "mix",
                "playlist",
                "game",
                "anchor",
                "poi",
                "confirm",
            ],
        },
        "video works" => CommandContract {
            semantics: "read",
            broker_command: Some("video.works.list"),
            two_phase_write: false,
            error_codes: &["CREATOR_AUTH_UNAVAILABLE", "PROTOCOL_SCHEMA_DRIFTED"],
            keywords: &["creator", "works", "list", "readback", "publish"],
        },
        "video mixes" => CommandContract {
            semantics: "read",
            broker_command: Some("video.mixes.list"),
            two_phase_write: false,
            error_codes: &[
                "CREATOR_AUTH_UNAVAILABLE",
                "CREATOR_MIX_LIST_FAILED",
                "PROTOCOL_SCHEMA_DRIFTED",
            ],
            keywords: &[
                "creator",
                "mix",
                "mixes",
                "playlist",
                "collection",
                "list",
                "all",
            ],
        },
        "video mix-detail" => CommandContract {
            semantics: "read",
            broker_command: Some("video.mix.detail"),
            two_phase_write: false,
            error_codes: &[
                "INVALID_PARAMS",
                "MIX_NOT_FOUND",
                "MIX_AMBIGUOUS",
                "CREATOR_AUTH_UNAVAILABLE",
                "CREATOR_MIX_LIST_FAILED",
                "CREATOR_MIX_DETAIL_FAILED",
                "PROTOCOL_SCHEMA_DRIFTED",
            ],
            keywords: &[
                "creator",
                "mix",
                "detail",
                "collection",
                "playlist",
                "cover",
                "visibility",
                "info",
            ],
        },
        "video mix-items" => CommandContract {
            semantics: "read",
            broker_command: Some("video.mix.items"),
            two_phase_write: false,
            error_codes: &[
                "INVALID_PARAMS",
                "MIX_NOT_FOUND",
                "MIX_AMBIGUOUS",
                "CREATOR_AUTH_UNAVAILABLE",
                "CREATOR_MIX_LIST_FAILED",
                "CREATOR_MIX_ITEMS_FAILED",
                "PROTOCOL_SCHEMA_DRIFTED",
            ],
            keywords: &[
                "creator",
                "mix",
                "items",
                "episodes",
                "works",
                "collection",
                "playlist",
                "order",
            ],
        },
        "video mix-create" => CommandContract {
            semantics: "write",
            broker_command: Some("video.mix.create.preview / video.mix.create.execute"),
            two_phase_write: true,
            error_codes: &[
                "INVALID_PARAMS",
                "IMAGE_NOT_FOUND",
                "IMAGE_TOO_LARGE",
                "MEDIA_PROCESSING_FAILED",
                "PLAN_ID_REQUIRED",
                "PLAN_DRIFTED",
                "PLAN_ALREADY_USED",
                "CREATOR_AUTH_UNAVAILABLE",
                "UPLOAD_FAILED",
                "CSRF_TOKEN_UNAVAILABLE",
                "VIDEO_WRITE_FAILED",
                "WRITE_VERIFICATION_REQUIRED",
                "WRITE_RESULT_UNKNOWN",
            ],
            keywords: &[
                "creator",
                "mix",
                "create",
                "new",
                "collection",
                "playlist",
                "cover",
                "episodes",
                "confirm",
            ],
        },
        "video mix-update" => CommandContract {
            semantics: "write",
            broker_command: Some("video.mix.update.preview / video.mix.update.execute"),
            two_phase_write: true,
            error_codes: &[
                "INVALID_PARAMS",
                "MIX_NOT_FOUND",
                "MIX_AMBIGUOUS",
                "IMAGE_NOT_FOUND",
                "IMAGE_TOO_LARGE",
                "MEDIA_PROCESSING_FAILED",
                "PLAN_ID_REQUIRED",
                "PLAN_DRIFTED",
                "PLAN_ALREADY_USED",
                "CREATOR_AUTH_UNAVAILABLE",
                "CREATOR_MIX_LIST_FAILED",
                "CREATOR_MIX_DETAIL_FAILED",
                "PROTOCOL_SCHEMA_DRIFTED",
                "UPLOAD_FAILED",
                "CSRF_TOKEN_UNAVAILABLE",
                "VIDEO_WRITE_FAILED",
                "WRITE_VERIFICATION_REQUIRED",
                "WRITE_RESULT_UNKNOWN",
            ],
            keywords: &[
                "creator",
                "mix",
                "update",
                "edit",
                "rename",
                "title",
                "description",
                "cover",
                "visibility",
                "public",
                "private",
                "collection",
                "confirm",
            ],
        },
        "video mix-items-edit" => CommandContract {
            semantics: "write",
            broker_command: Some("video.mix.items.edit.preview / video.mix.items.edit.execute"),
            two_phase_write: true,
            error_codes: &[
                "INVALID_PARAMS",
                "MIX_NOT_FOUND",
                "MIX_AMBIGUOUS",
                "MIX_ITEM_NOT_FOUND",
                "PLAN_ID_REQUIRED",
                "PLAN_ALREADY_USED",
                "CREATOR_AUTH_UNAVAILABLE",
                "CREATOR_MIX_LIST_FAILED",
                "CREATOR_MIX_DETAIL_FAILED",
                "CREATOR_MIX_ITEMS_FAILED",
                "PROTOCOL_SCHEMA_DRIFTED",
                "CSRF_TOKEN_UNAVAILABLE",
                "VIDEO_WRITE_FAILED",
                "WRITE_VERIFICATION_REQUIRED",
                "WRITE_RESULT_UNKNOWN",
            ],
            keywords: &[
                "creator",
                "mix",
                "items",
                "episodes",
                "edit",
                "add",
                "remove",
                "reorder",
                "sort",
                "collection",
                "confirm",
            ],
        },
        "video mix-reorder" => CommandContract {
            semantics: "write",
            broker_command: Some("video.mix.reorder.preview / video.mix.reorder.execute"),
            two_phase_write: true,
            error_codes: &[
                "INVALID_PARAMS",
                "MIX_NOT_FOUND",
                "MIX_AMBIGUOUS",
                "PLAN_ID_REQUIRED",
                "PLAN_ALREADY_USED",
                "CREATOR_AUTH_UNAVAILABLE",
                "CREATOR_MIX_LIST_FAILED",
                "CREATOR_MIX_DETAIL_FAILED",
                "PROTOCOL_SCHEMA_DRIFTED",
                "CSRF_TOKEN_UNAVAILABLE",
                "VIDEO_WRITE_FAILED",
                "WRITE_VERIFICATION_REQUIRED",
                "WRITE_RESULT_UNKNOWN",
            ],
            keywords: &[
                "creator",
                "mix",
                "reorder",
                "swap",
                "sort",
                "order",
                "collection",
                "confirm",
            ],
        },
        "video mix-delete" => CommandContract {
            semantics: "write",
            broker_command: Some("video.mix.delete.preview / video.mix.delete.execute"),
            two_phase_write: true,
            error_codes: &[
                "INVALID_PARAMS",
                "MIX_NOT_FOUND",
                "MIX_AMBIGUOUS",
                "PLAN_ID_REQUIRED",
                "PLAN_ALREADY_USED",
                "CREATOR_AUTH_UNAVAILABLE",
                "CREATOR_MIX_LIST_FAILED",
                "CREATOR_MIX_DETAIL_FAILED",
                "PROTOCOL_SCHEMA_DRIFTED",
                "CSRF_TOKEN_UNAVAILABLE",
                "VIDEO_WRITE_FAILED",
                "WRITE_VERIFICATION_REQUIRED",
                "WRITE_RESULT_UNKNOWN",
            ],
            keywords: &[
                "creator",
                "mix",
                "delete",
                "destroy",
                "remove",
                "collection",
                "confirm",
            ],
        },
        "video games" => CommandContract {
            semantics: "read",
            broker_command: Some("video.games.search"),
            two_phase_write: false,
            error_codes: &[
                "CREATOR_AUTH_UNAVAILABLE",
                "CREATOR_GAME_SEARCH_FAILED",
                "PROTOCOL_SCHEMA_DRIFTED",
            ],
            keywords: &[
                "creator", "game", "games", "anchor", "anchors", "tag", "13017", "search",
            ],
        },
        "video pois" => CommandContract {
            semantics: "read",
            broker_command: Some("video.pois.search"),
            two_phase_write: false,
            error_codes: &[
                "CREATOR_AUTH_UNAVAILABLE",
                "CREATOR_POI_SEARCH_FAILED",
                "INVALID_PARAMS",
                "PROTOCOL_SCHEMA_DRIFTED",
            ],
            keywords: &["creator", "poi", "location", "place", "search"],
        },
        "video tags" => CommandContract {
            semantics: "read",
            broker_command: Some("video.tags.search"),
            two_phase_write: false,
            error_codes: &[
                "CREATOR_AUTH_UNAVAILABLE",
                "INVALID_PARAMS",
                "PROTOCOL_SCHEMA_DRIFTED",
            ],
            keywords: &[
                "creator",
                "tag",
                "tags",
                "hashtag",
                "hashtags",
                "challenge",
                "search",
            ],
        },
        "video item-info" => CommandContract {
            semantics: "read",
            broker_command: Some("video.item.info"),
            two_phase_write: false,
            error_codes: &[
                "VIDEO_TARGET_REQUIRED",
                "CREATOR_AUTH_UNAVAILABLE",
                "CREATOR_ITEM_INFO_FAILED",
                "PROTOCOL_SCHEMA_DRIFTED",
            ],
            keywords: &["creator", "item", "detail", "anchor", "mix", "info", "work"],
        },
        "video delete" => CommandContract {
            semantics: "write",
            broker_command: Some("video.delete.preview / video.delete.execute"),
            two_phase_write: true,
            error_codes: &[
                "PROFILE_NOT_FOUND",
                "LEGACY_UNSUPPORTED",
                "VIDEO_TARGET_REQUIRED",
                "PLAN_ID_REQUIRED",
                "PLAN_ALREADY_USED",
                "CREATOR_AUTH_UNAVAILABLE",
                "VIDEO_WRITE_FAILED",
                "WRITE_RESULT_UNKNOWN",
            ],
            keywords: &["creator", "work", "delete", "remove", "plan", "confirm"],
        },
        "video comments" => CommandContract {
            semantics: "read",
            broker_command: Some("video.comments.list"),
            two_phase_write: false,
            error_codes: &[
                "CREATOR_AUTH_UNAVAILABLE",
                "CREATOR_COMMENTS_FAILED",
                "PROTOCOL_SCHEMA_DRIFTED",
                "INVALID_PARAMS",
            ],
            keywords: &[
                "creator",
                "comments",
                "unreplied",
                "replies",
                "global",
                "filter",
                "fast",
                "question",
                "hot",
            ],
        },
        "video comment" => CommandContract {
            semantics: "write",
            broker_command: Some("video.interaction.preview / video.interaction.execute"),
            two_phase_write: true,
            error_codes: &[
                "VIDEO_TARGET_REQUIRED",
                "COMMENT_TEXT_REQUIRED",
                "IMAGE_NOT_FOUND",
                "IMAGE_TOO_LARGE",
                "UPLOAD_FAILED",
                "PLAN_ID_REQUIRED",
                "PLAN_DRIFTED",
                "PLAN_ALREADY_USED",
                "WRITE_RESULT_UNKNOWN",
            ],
            keywords: &[
                "post", "write", "image", "photo", "picture", "plan", "confirm",
            ],
        },
        "video reply" => CommandContract {
            semantics: "write",
            broker_command: Some("video.interaction.preview / video.interaction.execute"),
            two_phase_write: true,
            error_codes: &[
                "VIDEO_TARGET_REQUIRED",
                "COMMENT_TEXT_REQUIRED",
                "IMAGE_NOT_FOUND",
                "IMAGE_TOO_LARGE",
                "UPLOAD_FAILED",
                "COMMENT_TARGET_NOT_FOUND",
                "COMMENT_TARGET_DRIFTED",
                "COMMENT_TARGET_AMBIGUOUS",
                "COMMENT_TARGET_NOT_VISIBLE",
                "INVALID_COMMENT_RECORD",
                "PLAN_ID_REQUIRED",
                "PLAN_DRIFTED",
                "PLAN_ALREADY_USED",
                "WRITE_RESULT_UNKNOWN",
            ],
            keywords: &[
                "comment", "respond", "image", "photo", "picture", "plan", "confirm",
            ],
        },
        "video comment-delete" => CommandContract {
            semantics: "write",
            broker_command: Some("video.interaction.preview / video.interaction.execute"),
            two_phase_write: true,
            error_codes: &[
                "VIDEO_TARGET_REQUIRED",
                "COMMENT_TARGET_NOT_FOUND",
                "INVALID_COMMENT_RECORD",
                "PLAN_ID_REQUIRED",
                "PLAN_ALREADY_USED",
                "WRITE_RESULT_UNKNOWN",
            ],
            keywords: &["comment", "delete", "remove", "block", "plan", "confirm"],
        },
        "video digg" => CommandContract {
            semantics: "write",
            broker_command: Some("video.interaction.preview / video.interaction.execute"),
            two_phase_write: true,
            error_codes: &[
                "VIDEO_TARGET_REQUIRED",
                "PLAN_ID_REQUIRED",
                "PLAN_ALREADY_USED",
                "WRITE_RESULT_UNKNOWN",
            ],
            keywords: &[
                "video", "like", "unlike", "digg", "heart", "plan", "confirm",
            ],
        },
        "video favorite" => CommandContract {
            semantics: "write",
            broker_command: Some("video.interaction.preview / video.interaction.execute"),
            two_phase_write: true,
            error_codes: &[
                "VIDEO_TARGET_REQUIRED",
                "PLAN_ID_REQUIRED",
                "PLAN_ALREADY_USED",
                "WRITE_RESULT_UNKNOWN",
            ],
            keywords: &[
                "video",
                "favorite",
                "unfavorite",
                "bookmark",
                "collect",
                "star",
                "plan",
                "confirm",
            ],
        },
        "video like" => CommandContract {
            semantics: "write",
            broker_command: Some("video.interaction.preview / video.interaction.execute"),
            two_phase_write: true,
            error_codes: &[
                "VIDEO_TARGET_REQUIRED",
                "COMMENT_TARGET_NOT_FOUND",
                "COMMENT_TARGET_DRIFTED",
                "COMMENT_TARGET_AMBIGUOUS",
                "COMMENT_TARGET_NOT_VISIBLE",
                "COMMENT_LIKE_STATE_UNKNOWN",
                "PLAN_ID_REQUIRED",
                "PLAN_ALREADY_USED",
                "WRITE_RESULT_UNKNOWN",
            ],
            keywords: &["comment", "digg", "heart", "plan", "confirm"],
        },
        "page-doctor" | "chat diagnose" => CommandContract {
            semantics: "read",
            broker_command: Some("page.doctor"),
            two_phase_write: false,
            error_codes: &[
                "IO_ERROR",
                "INVALID_JSON",
                "PAGE_ADAPTER_DRIFTED",
                "PAGE_DOCTOR_STAGE_TIMEOUT",
                "AUTH_LOGIN_REQUIRED",
            ],
            keywords: &[
                "ui-probe",
                "diagnose",
                "selector",
                "dom",
                "drift",
                "components",
            ],
        },
        "update" => CommandContract {
            semantics: "launcher",
            broker_command: None,
            two_phase_write: false,
            error_codes: &["UPDATE_FAILED", "LAUNCHER_ARGUMENT_INVALID"],
            keywords: &[
                "update", "upgrade", "npm", "npx", "release", "version", "latest",
            ],
        },
        "uninstall" => CommandContract {
            semantics: "launcher",
            broker_command: None,
            two_phase_write: false,
            error_codes: &[
                "DOUDOU_UNINSTALL_FAILED",
                "BROKER_STOP_FAILED",
                "LAUNCHER_ARGUMENT_INVALID",
            ],
            keywords: &["uninstall", "remove", "cleanup", "npm", "skill", "binary"],
        },
        "cli search" | "cli schema" | "cli tree" | "cli errors" => CommandContract {
            semantics: "meta",
            broker_command: None,
            two_phase_write: false,
            error_codes: &["UNKNOWN_COMMAND"],
            keywords: &[
                "discover",
                "help",
                "introspect",
                "json",
                "flags",
                "errors",
                "tree",
                "list",
                "catalog",
            ],
        },
        "stdio" => CommandContract {
            semantics: "read",
            broker_command: None,
            two_phase_write: false,
            error_codes: &[
                "INVALID_JSON",
                "INVALID_REQUEST",
                "INVALID_ARGUMENTS",
                "STDIO_READ_ONLY",
            ],
            keywords: &[
                "batch", "pipe", "ndjson", "session", "fast", "agent", "stdin", "stdout",
            ],
        },
        _ => CommandContract {
            semantics: "group",
            broker_command: None,
            two_phase_write: false,
            error_codes: &[],
            keywords: &[],
        },
    }
}

/// Complete catalog of stable machine-readable Doudou error codes.
pub fn error_code_catalog() -> Vec<ErrorCodeDoc> {
    vec![
        ErrorCodeDoc {
            code: "AUTH_QR_NOT_READY",
            category: "AUTH",
            description: "The headless Douyin login page did not render a QR code or SMS form within the wait budget.",
            recovery: "Retry `doudou session auth start --profile <name> --reload` or fall back to headed `doudou session login`.",
        },
        ErrorCodeDoc {
            code: "AUTH_QR_REJECTED",
            category: "AUTH",
            description: "Douyin Passport rejected the QR login request (for example error_code 4031 on cloud/datacenter IPs).",
            recovery: "Stop retrying QR login; run doudou on a local residential/desktop host, configure a non-datacenter proxy via `--chrome-flags`, or sign in locally and transfer cookies via `doudou session auth export` / `import` (note flagged datacenter IPs may still receive gateway KICK).",
        },
        ErrorCodeDoc {
            code: "AUTH_SMS_SEND_FAILED",
            category: "AUTH",
            description: "Douyin rejected the SMS verification code request (e.g. invalid phone or rate limit).",
            recovery: "Inspect the error message, verify the phone number, or use QR code login instead.",
        },
        ErrorCodeDoc {
            code: "AUTH_SMS_VERIFY_FAILED",
            category: "AUTH",
            description: "Douyin rejected the submitted SMS code or timed out confirming login.",
            recovery: "Request a fresh SMS code with `doudou session auth sms-send` or switch to QR login.",
        },
        ErrorCodeDoc {
            code: "AUTH_LOGIN_TIMEOUT",
            category: "AUTH",
            description: "Headless QR/SMS authentication did not complete within the configured timeout.",
            recovery: "Refresh the QR code with `doudou session auth refresh-qr` or re-run `doudou session auth wait`.",
        },
        ErrorCodeDoc {
            code: "AUTH_BUNDLE_INVALID",
            category: "AUTH",
            description: "The supplied auth cookie bundle is malformed, oversized, uses an unsupported schema, or contains non-Douyin cookie domains.",
            recovery: "Export a fresh bundle with `doudou session auth export --profile <name> --output <file>` and ensure all cookies target `douyin.com` or `*.douyin.com`.",
        },
        ErrorCodeDoc {
            code: "AUTH_BUNDLE_MISSING_SESSION",
            category: "AUTH",
            description: "The supplied auth cookie bundle does not contain any Douyin session cookie (`sessionid`, `sessionid_ss`, `sid_tt`, or `uid_tt`).",
            recovery: "Sign in on a local desktop first (`doudou session login`) and re-export with `doudou session auth export`.",
        },
        ErrorCodeDoc {
            code: "AUTH_IMPORT_REJECTED",
            category: "AUTH",
            description: "Imported Douyin cookies were rejected or expired and did not establish a valid `/chat` session.",
            recovery: "Re-authenticate on a local desktop and export fresh cookies, or run `doudou session login --headless`.",
        },
        ErrorCodeDoc {
            code: "PROFILE_EXISTS",
            category: "PROFILE",
            description: "A profile with the same encoded profile_id already exists under doudou_home.",
            recovery: "Reuse the existing profile from `doudou profile list` or choose another name.",
        },
        ErrorCodeDoc {
            code: "PROFILE_NOT_FOUND",
            category: "PROFILE",
            description: "The requested profile does not exist under <doudou_home>/profiles/.",
            recovery: "Run `doudou profile list` or create it with `doudou profile create --profile <name>`.",
        },
        ErrorCodeDoc {
            code: "PROFILE_LOCKED",
            category: "PROFILE",
            description: "Another live broker or browser process currently holds the profile lock.",
            recovery: "Wait for the active command to complete or inspect via `doudou broker list`.",
        },
        ErrorCodeDoc {
            code: "PROFILE_METADATA_MISMATCH",
            category: "PROFILE",
            description: "profile.json profile_id does not match its directory name.",
            recovery: "Inspect profile.json under <doudou_home>/profiles/<name>/ before continuing.",
        },
        ErrorCodeDoc {
            code: "LEGACY_UNSUPPORTED",
            category: "PROFILE",
            description: "Legacy Profile/ casing, pre-v3 Camoufox profile metadata, or unversioned identity records were detected.",
            recovery: "Use a clean data root or fresh `doudou.profile.v3` profile; legacy files are never mutated automatically.",
        },
        ErrorCodeDoc {
            code: "PLAN_ID_REQUIRED",
            category: "PLAN",
            description: "`--confirm` was passed without `--plan-id <id>`.",
            recovery: "Run the command without `--confirm` first, show the preview to the user, then pass `--confirm --plan-id <id>`.",
        },
        ErrorCodeDoc {
            code: "PLAN_NOT_FOUND",
            category: "PLAN",
            description: "The specified write plan file does not exist under message/profiles/<name>/plans/.",
            recovery: "Create a fresh preview plan before confirming.",
        },
        ErrorCodeDoc {
            code: "PLAN_EXPIRED",
            category: "PLAN",
            description: "The write plan exceeded its TTL before confirmation.",
            recovery: "Generate a fresh preview plan and ask the user to confirm again.",
        },
        ErrorCodeDoc {
            code: "PLAN_DRIFTED",
            category: "PLAN",
            description: "The confirmed payload hash or referenced input artifact (such as an image file) changed after the write plan was previewed.",
            recovery: "Never reuse a stale plan for changed parameters or files; re-run the preview command without `--confirm` to generate a fresh plan.",
        },
        ErrorCodeDoc {
            code: "PLAN_ALREADY_USED",
            category: "PLAN",
            description: "The single-use write plan is already executing or in a terminal state (sent/failed/unknown).",
            recovery: "Do NOT retry automatically; verify external state via read-only commands first.",
        },
        ErrorCodeDoc {
            code: "PLAN_OPERATION_MISMATCH",
            category: "PLAN",
            description: "The plan_id belongs to a different write operation than the invoked command.",
            recovery: "Run the matching command for the plan's operation or create a new plan.",
        },
        ErrorCodeDoc {
            code: "WRITE_RESULT_UNKNOWN",
            category: "WRITE",
            description: "An external write may have been submitted before a disconnect, timeout, or read-back mismatch.",
            recovery: "STOP and verify with read-only `messages collect`, `video collect` or `video works`. Never auto-retry.",
        },
        ErrorCodeDoc {
            code: "STRANGER_WRITE_UNSUPPORTED",
            category: "WRITE",
            description: "Attempted an unsupported write (image/video send, group @mention, batch send, like, recall, or setting update) inside a stranger message request.",
            recovery: "Message requests only support single text/reply sends (`chat send` / `chat reply` / `protocol send` / `protocol reply`); other writes require an established conversation.",
        },
        ErrorCodeDoc {
            code: "MENTION_UNSUPPORTED",
            category: "WRITE",
            description: "Legacy pre-protocol write plan requested an unsupported `@` mention shape (`--at` group text mentions are supported in current plans).",
            recovery: "Create a fresh preview plan with `doudou protocol send --at <uid_or_name> --text ...` inside a group conversation.",
        },
        ErrorCodeDoc {
            code: "AUTH_LOGIN_REQUIRED",
            category: "AUTH",
            description: "The Chrome profile is not logged into Douyin.",
            recovery: "Run `doudou session login --profile <name>` for interactive headed login.",
        },
        ErrorCodeDoc {
            code: "LOGIN_REQUIRED",
            category: "AUTH",
            description: "Douyin rejected the operation because authentication cookies expired or are missing.",
            recovery: "Run `doudou session login --profile <name>` and re-check `doudou session status`.",
        },
        ErrorCodeDoc {
            code: "VERIFICATION_REQUIRED",
            category: "AUTH",
            description: "Douyin presented a captcha/SMS/risk challenge blocking automated execution.",
            recovery: "Complete the challenge during headed takeover or inspect `doudou session status`.",
        },
        ErrorCodeDoc {
            code: "PROTOCOL_SCHEMA_DRIFTED",
            category: "PROTOCOL",
            description: "Douyin Web or IM protocol response shape diverged from the verified contract.",
            recovery: "Run `doudou page-doctor` or `doudou protocol capture` to collect fresh evidence.",
        },
        ErrorCodeDoc {
            code: "RATE_LIMITED",
            category: "PROTOCOL",
            description: "Douyin returned HTTP 429 or throttling status.",
            recovery: "Back off and retry read-only collection later with smaller `--max-pages`.",
        },
        ErrorCodeDoc {
            code: "MEDIA_MD5_MISMATCH",
            category: "PROTOCOL",
            description: "Downloaded or AES-GCM decrypted image failed MD5 integrity verification.",
            recovery: "Re-collect the conversation or inspect the saved media metadata.",
        },
        ErrorCodeDoc {
            code: "PAGE_ADAPTER_DRIFTED",
            category: "UI",
            description: "Live Douyin DOM selectors or element geometry no longer match the UI component contract.",
            recovery: "Run `doudou page-doctor --profile <name>` to inspect component drift findings.",
        },
        ErrorCodeDoc {
            code: "MESSAGE_TARGET_NOT_VISIBLE",
            category: "UI",
            description: "The target chat message could not be unambiguously located in the visible DOM.",
            recovery: "Ensure the conversation is collected and the message is reachable in recent chat history.",
        },
        ErrorCodeDoc {
            code: "COMMENT_TARGET_NOT_VISIBLE",
            category: "UI",
            description: "The target video comment could not be unambiguously located in the visible DOM.",
            recovery: "Re-collect video comments and verify the comment still exists.",
        },
        ErrorCodeDoc {
            code: "UI_OCCLUDED",
            category: "UI",
            description: "A blocking modal, header, or overlay occluded the verified click target.",
            recovery: "Inspect with `doudou page-doctor` before retrying.",
        },
        ErrorCodeDoc {
            code: "BROKER_NOT_RUNNING",
            category: "BROKER",
            description: "No live broker process is currently running for the specified profile.",
            recovery: "Any business command will auto-start the broker, or run `doudou broker ping --profile <name>`.",
        },
        ErrorCodeDoc {
            code: "BROKER_START_FAILED",
            category: "BROKER",
            description: "Failed to spawn the detached `doudou broker serve` process.",
            recovery: "Run `doudou doctor --launch-probe` and inspect `broker.stderr.log` under the profile runtime dir.",
        },
        ErrorCodeDoc {
            code: "BROKER_START_TIMEOUT",
            category: "BROKER",
            description: "Spawned broker did not publish its descriptor within the startup timeout.",
            recovery: "Check `stderr_tail` in the error details and verify Chrome health via `doudou doctor --launch-probe`.",
        },
        ErrorCodeDoc {
            code: "BROKER_STOP_TIMEOUT",
            category: "BROKER",
            description: "Broker did not release its OS process and lock within the shutdown timeout.",
            recovery: "Check `doudou broker list` and stop lingering processes.",
        },
        ErrorCodeDoc {
            code: "CHROME_NOT_FOUND",
            category: "BROWSER",
            description: "No Chrome, Chromium, or Edge binary was discovered on the host.",
            recovery: "Install Google Chrome or set `DOUDOU_CHROME_BIN` / `--chrome-binary`.",
        },
        ErrorCodeDoc {
            code: "COMMENT_LIKE_STATE_UNKNOWN",
            category: "WRITE",
            description: "The current like state of the target comment could not be confirmed from the page control; clicking was refused to avoid undoing an existing like.",
            recovery: "Re-collect the video comments with `doudou video collect` or inspect the comment in the browser, then preview again.",
        },
        ErrorCodeDoc {
            code: "COMMENT_TARGET_AMBIGUOUS",
            category: "WRITE",
            description: "Multiple comments share the same text and author and the page DOM did not confirm the target comment cid.",
            recovery: "Verify the target comment in the browser or re-collect comments before retrying.",
        },
        ErrorCodeDoc {
            code: "CONVERSATION_TARGET_AMBIGUOUS",
            category: "WRITE",
            description: "Multiple conversations share the same display name and the page DOM did not confirm the target conversation_id.",
            recovery: "Disambiguate the contact name or verify the active conversation in the browser before retrying.",
        },
        ErrorCodeDoc {
            code: "MESSAGE_TARGET_AMBIGUOUS",
            category: "WRITE",
            description: "Multiple messages in the conversation share the same text and the page DOM did not confirm the target message_id.",
            recovery: "Verify the target message on screen or reply/like manually to avoid targeting the wrong duplicate message.",
        },
        ErrorCodeDoc {
            code: "CHAT_COMPOSER_NOT_EMPTY",
            category: "WRITE",
            description: "The chat composer already contains an unsent text draft or an active reply quote.",
            recovery: "Send or clear the existing draft/reply quote in Douyin chat before confirming the CLI write.",
        },
        ErrorCodeDoc {
            code: "AUDIO_RECOGNITION_FAILED",
            category: "MEDIA",
            description: "Douyin Web audio recognition rejected the voice message or returned a non-zero status.",
            recovery: "Verify the target message is a valid voice message and re-collect before retrying.",
        },
        ErrorCodeDoc {
            code: "MEDIA_RESOURCE_MISSING",
            category: "MEDIA",
            description: "The collected message payload does not contain the required media URI or tkey for transcription or download.",
            recovery: "Re-collect the conversation with `doudou messages collect` and verify the target message carries valid media metadata.",
        },
        ErrorCodeDoc {
            code: "MENTION_TARGET_NOT_FOUND",
            category: "CHAT",
            description: "No group participant matched the supplied `--at` member name or UID.",
            recovery: "Refresh conversations and pass an exact group member nickname or numeric UID.",
        },
        ErrorCodeDoc {
            code: "MENTION_TARGET_AMBIGUOUS",
            category: "CHAT",
            description: "Multiple group participants matched the supplied `--at` member name.",
            recovery: "Pass the exact numeric UID of the target member in `--at`.",
        },
        ErrorCodeDoc {
            code: "IMAGE_REPLY_UNSUPPORTED",
            category: "WRITE",
            description: "Legacy write plan requested an unsupported image reply shape (`--image` with `--reply` is supported via direct IM protocol in current plans).",
            recovery: "Create a fresh preview plan with `doudou protocol send --image <path> --reply <message_id>` or `doudou protocol reply --image <path> --message <message_id>`.",
        },
        ErrorCodeDoc {
            code: "BATCH_TOO_LARGE",
            category: "WRITE",
            description: "The batch send target count exceeds the maximum broker execution timeout budget.",
            recovery: "Split the targets into smaller batches within the reported `max_targets` limit.",
        },
        ErrorCodeDoc {
            code: "INVALID_TIME_WINDOW",
            category: "INPUT",
            description: "The `--from` timestamp is later than the `--to` timestamp.",
            recovery: "Pass a `--from` timestamp earlier than or equal to `--to`.",
        },
        ErrorCodeDoc {
            code: "MISSING_ARGUMENT",
            category: "INPUT",
            description: "A required command argument (such as a target conversation or `--message` for reply preview) was omitted or empty.",
            recovery: "Run `doudou cli schema <command>` or `doudou <command> --help` and supply the required non-empty argument.",
        },
        ErrorCodeDoc {
            code: "INVALID_ARGUMENTS",
            category: "INPUT",
            description: "The supplied CLI flags or stdio arguments failed argument parsing.",
            recovery: "Inspect the error message or run `doudou cli schema <command>` for valid flags and values.",
        },
        ErrorCodeDoc {
            code: "INVALID_JSON",
            category: "INPUT",
            description: "A JSON input line or stored metadata file could not be parsed as valid JSON.",
            recovery: "Fix the malformed JSON payload or inspect the referenced file on disk.",
        },
        ErrorCodeDoc {
            code: "INVALID_REQUEST",
            category: "INPUT",
            description: "A `doudou stdio` JSON request did not match the expected schema (for example, `args` was not an array of strings).",
            recovery: "Send one JSON object per line with `args` as a string array, e.g. `{\"id\":1,\"args\":[\"doctor\"]}`.",
        },
        ErrorCodeDoc {
            code: "INVALID_PATH_SEGMENT",
            category: "INPUT",
            description: "A profile name or identifier could not be encoded into a safe filesystem path segment.",
            recovery: "Use a non-empty profile name without path traversal segments.",
        },
        ErrorCodeDoc {
            code: "INVALID_TIMESTAMP",
            category: "INPUT",
            description: "A `--from` or `--to` timestamp is not a valid RFC 3339 / ISO-8601 date-time string.",
            recovery: "Pass ISO-8601 timestamps with timezone offsets (e.g. `2026-11-28T00:00:00+08:00`).",
        },
        ErrorCodeDoc {
            code: "UNKNOWN_COMMAND",
            category: "INPUT",
            description: "The requested command path does not match any registered CLI command.",
            recovery: "Run `doudou cli search <query>` or `doudou --help` to list valid commands.",
        },
        ErrorCodeDoc {
            code: "STDIO_READ_ONLY",
            category: "INPUT",
            description: "A write or lifecycle mutation command was sent to the read-only `doudou stdio` session.",
            recovery: "Invoke write or lifecycle commands directly via `doudou <command>` instead of `doudou stdio`.",
        },
        ErrorCodeDoc {
            code: "IO_ERROR",
            category: "STORAGE",
            description: "Reading or writing a local file or directory under `doudou_home` or `data_root` failed.",
            recovery: "Verify directory permissions, disk space, and file locks via `doudou doctor`.",
        },
        ErrorCodeDoc {
            code: "CHROME_LAUNCH_FAILED",
            category: "BROWSER",
            description: "Starting or validating the configured Chrome/Chromium/Edge executable failed.",
            recovery: "Verify `DOUDOU_CHROME_BIN` / `--chrome-binary` points to a real runnable browser executable and run `doudou doctor --launch-probe`.",
        },
        ErrorCodeDoc {
            code: "CDP_CONNECT_FAILED",
            category: "BROWSER",
            description: "Connecting to Chrome's local WebSocket DevTools endpoint failed.",
            recovery: "Stop stale brokers (`doudou broker stop-all`), verify Chrome launches cleanly with `doudou doctor --launch-probe`, and retry.",
        },
        ErrorCodeDoc {
            code: "BROKER_BIND_FAILED",
            category: "BROKER",
            description: "The per-profile broker could not bind a loopback TCP listener on `127.0.0.1`.",
            recovery: "Check local loopback networking permissions or firewall settings and retry.",
        },
        ErrorCodeDoc {
            code: "BROKER_CONNECT_FAILED",
            category: "BROKER",
            description: "The CLI could not connect to a running profile broker on its registered loopback port.",
            recovery: "Run `doudou broker status --profile <name>` or `doudou broker stop --profile <name>` and retry.",
        },
        ErrorCodeDoc {
            code: "AUTH_SMS_BUTTON_NOT_FOUND",
            category: "AUTH",
            description: "The Douyin login modal did not expose a visible SMS verification tab or send-code button.",
            recovery: "Retry `doudou session auth start --profile <name> --reload` or use QR login instead.",
        },
        ErrorCodeDoc {
            code: "AUTH_SMS_FORM_NOT_FOUND",
            category: "AUTH",
            description: "The SMS verification code input or submit button is not visible on the current login page.",
            recovery: "Request a code first with `doudou session auth sms-send` or switch to headed `doudou session login`.",
        },
        ErrorCodeDoc {
            code: "RECIPIENT_NOT_FOUND",
            category: "CHAT",
            description: "No conversation in the refreshed index matched the supplied conversation ID or display name.",
            recovery: "Run `doudou conversations refresh --profile <name> --force` and pick an exact `conversation_id`.",
        },
        ErrorCodeDoc {
            code: "CONVERSATION_AMBIGUOUS",
            category: "CHAT",
            description: "Multiple conversations matched the supplied display name substring.",
            recovery: "Re-run using the exact `conversation_id` from the returned candidates list.",
        },
        ErrorCodeDoc {
            code: "CONVERSATION_NUMBER_OUT_OF_RANGE",
            category: "CHAT",
            description: "A numbered index in `--selection` is outside `1..=count` for the current conversation list.",
            recovery: "Use numbers within the list returned by `doudou conversations refresh`.",
        },
        ErrorCodeDoc {
            code: "INVALID_CONVERSATION_RANGE",
            category: "CHAT",
            description: "A range in `--selection` is malformed or has a start greater than its end.",
            recovery: "Use ascending 1-based ranges such as `1,3-5` or `all`.",
        },
        ErrorCodeDoc {
            code: "CONVERSATION_SNAPSHOT_DRIFTED",
            category: "CHAT",
            description: "The conversation list changed since the `--refreshed-at` snapshot token was captured.",
            recovery: "Re-run `doudou conversations refresh` and select from the new snapshot token.",
        },
        ErrorCodeDoc {
            code: "SELF_IDENTITY_UNRESOLVED",
            category: "CHAT",
            description: "The logged-in account's numeric UID could not be resolved from the live session or IM index.",
            recovery: "Refresh the session with `doudou session refresh --profile <name>` and retry.",
        },
        ErrorCodeDoc {
            code: "IMAGE_NOT_FOUND",
            category: "WRITE",
            description: "The local image file supplied via `--image` does not exist or is not a regular file.",
            recovery: "Verify the image file path and re-run the preview command.",
        },
        ErrorCodeDoc {
            code: "REPLY_TARGET_NOT_VISIBLE",
            category: "WRITE",
            description: "The target chat message could not be scrolled into view on the Douyin chat page.",
            recovery: "Open or collect the conversation again and confirm the message still exists before re-planning.",
        },
        ErrorCodeDoc {
            code: "CAPTURE_INCOMPLETE",
            category: "PROTOCOL",
            description: "Protocol network capture ended before the expected IM or web exchanges were observed.",
            recovery: "Retry with a longer `--timeout` or verify the session is authenticated.",
        },
        ErrorCodeDoc {
            code: "IDENTITY_NOT_FOUND",
            category: "VIDEO",
            description: "No Douyin user matched the requested Douyin ID or handle.",
            recovery: "Verify the exact Douyin ID / handle and ensure the profile is logged in.",
        },
        ErrorCodeDoc {
            code: "VIDEO_TARGET_REQUIRED",
            category: "VIDEO",
            description: "A required `--sec-uid` or `--aweme-id` video target argument was omitted.",
            recovery: "Pass both `--sec-uid` and `--aweme-id` from `doudou videos collect`.",
        },
        ErrorCodeDoc {
            code: "VIDEO_DETAIL_MISMATCH",
            category: "VIDEO",
            description: "The loaded video's `aweme_id` or author `sec_uid` does not match the requested arguments.",
            recovery: "Verify `--sec-uid` and `--aweme-id` belong to the same video from `doudou videos collect`.",
        },
        ErrorCodeDoc {
            code: "MESSAGE_PAGE_LIMIT",
            category: "CHAT",
            description: "Message collection reached the configured `--max-pages` limit before reaching the start of the time window.",
            recovery: "Increase `--max-pages` or narrow the `--from` / `--to` time range and re-run `doudou messages collect`.",
        },
        ErrorCodeDoc {
            code: "VIDEO_PAGE_LIMIT",
            category: "VIDEO",
            description: "User video list collection reached the configured `--max-pages` limit while more videos remained.",
            recovery: "Increase `--max-pages` and re-run `doudou videos collect`.",
        },
        ErrorCodeDoc {
            code: "COMMENT_PAGE_LIMIT",
            category: "VIDEO",
            description: "Video comment or reply collection reached the configured `--max-pages` limit while more pages remained.",
            recovery: "Increase `--max-pages` and re-run `doudou video collect` (progress resumes from the saved checkpoint).",
        },
        ErrorCodeDoc {
            code: "VIDEO_FILE_NOT_FOUND",
            category: "VIDEO",
            description: "The video is missing, empty or unreadable.",
            recovery: "Provide a non-empty regular file with --file.",
        },
        ErrorCodeDoc {
            code: "VIDEO_FILE_TOO_LARGE",
            category: "VIDEO",
            description: "The video exceeds 16 GiB.",
            recovery: "Reduce the file size and preview again.",
        },
        ErrorCodeDoc {
            code: "CREATOR_AUTH_UNAVAILABLE",
            category: "VIDEO",
            description: "Creator Studio did not provide account or upload access.",
            recovery: "Check the profile login and Creator Studio access.",
        },
        ErrorCodeDoc {
            code: "CREATOR_COMMENTS_FAILED",
            category: "VIDEO",
            description: "Creator Studio rejected the comment management query with a non-zero status_code.",
            recovery: "Verify the work aweme_id and filter parameters, or check Creator Studio session status.",
        },
        ErrorCodeDoc {
            code: "CREATOR_MIX_LIST_FAILED",
            category: "VIDEO",
            description: "Creator Studio rejected the mix/playlist list query.",
            recovery: "Verify `--status` (default 2) and Creator Studio login status.",
        },
        ErrorCodeDoc {
            code: "MIX_NOT_FOUND",
            category: "VIDEO",
            description: "No Creator Studio mix matched the supplied `--mix-name` or `--mix-id`.",
            recovery: "Run `doudou video mixes --profile <name> --all` to list all draft, reviewing, public, and private mix names and IDs.",
        },
        ErrorCodeDoc {
            code: "MIX_AMBIGUOUS",
            category: "VIDEO",
            description: "Multiple Creator Studio mixes matched the supplied `--mix-name`.",
            recovery: "Pass the exact `--mix-name` or an explicit `--mix-id` from `doudou video mixes --profile <name> --all`.",
        },
        ErrorCodeDoc {
            code: "CREATOR_GAME_SEARCH_FAILED",
            category: "VIDEO",
            description: "Creator Studio rejected the game anchor search query.",
            recovery: "Check Creator Studio session status and retry `doudou video games`.",
        },
        ErrorCodeDoc {
            code: "GAME_ANCHOR_NOT_FOUND",
            category: "VIDEO",
            description: "No attachable Creator Studio game anchor matched `--game`.",
            recovery: "Run `doudou video games --profile <name> --query <keyword>` to check attachable game names.",
        },
        ErrorCodeDoc {
            code: "GAME_ANCHOR_AMBIGUOUS",
            category: "VIDEO",
            description: "Multiple attachable game anchors matched `--game` without a unique exact match.",
            recovery: "Pass the exact game title from `doudou video games` or pass `--anchor-json`.",
        },
        ErrorCodeDoc {
            code: "CREATOR_POI_SEARCH_FAILED",
            category: "VIDEO",
            description: "Creator Studio rejected the location POI search query.",
            recovery: "Check the keyword and Creator Studio login status before retrying `doudou video pois`.",
        },
        ErrorCodeDoc {
            code: "POI_NOT_FOUND",
            category: "VIDEO",
            description: "No Douyin location POI matched `--poi-query`.",
            recovery: "Run `doudou video pois --profile <name> --query <keyword>` with a broader location keyword.",
        },
        ErrorCodeDoc {
            code: "CREATOR_ITEM_INFO_FAILED",
            category: "VIDEO",
            description: "Creator Studio rejected the single-work detail query.",
            recovery: "Verify the `--aweme-id` belongs to the signed-in Creator Studio account.",
        },
        ErrorCodeDoc {
            code: "INVALID_PARAMS",
            category: "CLI",
            description: "One or more command or broker request parameters are invalid or unsupported.",
            recovery: "Run `doudou cli schema <command>` or `doudou <command> --help` to inspect valid parameter values.",
        },
        ErrorCodeDoc {
            code: "UPLOAD_FAILED",
            category: "VIDEO",
            description: "A video or cover transfer failed before submission.",
            recovery: "Check connectivity and media files before creating a new plan.",
        },
        ErrorCodeDoc {
            code: "TRANSCODE_TIMEOUT",
            category: "VIDEO",
            description: "The uploaded video was not ready in time.",
            recovery: "Check the video format before making a new plan.",
        },
        ErrorCodeDoc {
            code: "WRITE_VERIFICATION_REQUIRED",
            category: "VIDEO",
            description: "Creator Studio blocked publication for verification.",
            recovery: "Complete verification in the browser and preview again.",
        },
        ErrorCodeDoc {
            code: "VIDEO_WRITE_FAILED",
            category: "VIDEO",
            description: "Creator Studio rejected the video.",
            recovery: "Correct the reported issue before creating a new plan.",
        },
        ErrorCodeDoc {
            code: "COMMENT_TEXT_REQUIRED",
            category: "WRITE",
            description: "A non-empty `--text` body is required when creating or replying to a video comment.",
            recovery: "Provide a non-empty `--text` argument and re-run preview.",
        },
        ErrorCodeDoc {
            code: "COMMENT_TARGET_NOT_FOUND",
            category: "WRITE",
            description: "The specified `--comment-id` was not found uniquely in the collected video comments.",
            recovery: "Run `doudou video collect` for the video first and pass an exact collected `cid`.",
        },
        ErrorCodeDoc {
            code: "CSRF_TOKEN_UNAVAILABLE",
            category: "WRITE",
            description: "The pre-send HEAD handshake did not return a valid `x-ware-csrf-token` header.",
            recovery: "Confirm the Profile session is authenticated and create a fresh write plan.",
        },
        ErrorCodeDoc {
            code: "CONVERSATION_TICKET_MISSING",
            category: "WRITE",
            description: "No live IM conversation ticket was found for the target conversation before sending.",
            recovery: "Run `doudou conversations refresh --profile <name> --force` and create a fresh write plan.",
        },
        ErrorCodeDoc {
            code: "AX_NODE_NOT_VISIBLE",
            category: "CDP",
            description: "The resolved Accessibility Tree node had no visible content quad in the viewport.",
            recovery: "Re-check `doudou session auth status` or inspect the active page state.",
        },
        ErrorCodeDoc {
            code: "COMMENT_TARGET_DRIFTED",
            category: "WRITE",
            description: "An expected comment attribute (`--comment-text`, `--digg-count`, or `--already-liked`) does not match the collected record.",
            recovery: "Re-collect the video comments with `doudou video collect` and verify the target comment before re-planning.",
        },
        ErrorCodeDoc {
            code: "PAGE_DOCTOR_STAGE_TIMEOUT",
            category: "DIAGNOSTICS",
            description: "A UI probe stage in `page-doctor` / `chat diagnose` exceeded its bounded timeout.",
            recovery: "Verify network connectivity and login state, then retry `doudou page-doctor`.",
        },
        ErrorCodeDoc {
            code: "LAUNCHER_ARGUMENT_INVALID",
            category: "INPUT",
            description: "An invalid or incomplete flag was passed to the npm/npx `doudou` launcher.",
            recovery: "Run `doudou update --help` or `doudou uninstall --help` and supply valid flags.",
        },
        ErrorCodeDoc {
            code: "UPDATE_FAILED",
            category: "LAUNCHER",
            description: "Checking for or installing a newer `@follenfang/doudou` npm release failed.",
            recovery: "Check npm registry connectivity or run `npm install -g @follenfang/doudou@latest`.",
        },
        ErrorCodeDoc {
            code: "DOUDOU_UNINSTALL_FAILED",
            category: "LAUNCHER",
            description: "Uninstalling managed Skill files, cached binaries, or the global npm package failed.",
            recovery: "Stop any running Doudou brokers (`doudou broker stop-all`) and retry `doudou uninstall`.",
        },
        ErrorCodeDoc {
            code: "BROKER_STOP_FAILED",
            category: "LAUNCHER",
            description: "One or more running Doudou brokers could not be stopped during uninstall, so cached binaries were preserved.",
            recovery: "Stop running brokers with `doudou broker stop-all` or inspect `doudou doctor`, then re-run `doudou uninstall`.",
        },
        ErrorCodeDoc {
            code: "BROKER_STOPPING",
            category: "BROKER",
            description: "The broker shut down while a non-write command was in flight.",
            recovery: "Restart or re-run the command once the Profile broker is idle or restarted.",
        },
        ErrorCodeDoc {
            code: "BROKER_COMMAND_TIMEOUT",
            category: "BROKER",
            description: "A broker command timed out either in the queue or while executing.",
            recovery: "Check `doudou broker status --profile <name>` and retry read-only commands; for writes, never retry blindly.",
        },
        ErrorCodeDoc {
            code: "BROKER_AUTH_FAILED",
            category: "BROKER",
            description: "Broker RPC request failed loopback token authentication.",
            recovery: "Run `doudou broker stop --profile <name>` to clear stale broker descriptors and retry.",
        },
        ErrorCodeDoc {
            code: "BROKER_BROWSER_UNAVAILABLE",
            category: "BROKER",
            description: "The Profile broker could not attach to or launch its managed Chrome instance.",
            recovery: "Run `doudou doctor --launch-probe` and `doudou broker stop --profile <name>` before retrying.",
        },
        ErrorCodeDoc {
            code: "BROKER_COMMAND_UNKNOWN",
            category: "BROKER",
            description: "The broker received an unrecognized RPC command name.",
            recovery: "Ensure CLI and running broker versions match (`doudou broker stop-all`).",
        },
        ErrorCodeDoc {
            code: "BROKER_DESCRIPTOR_INVALID",
            category: "BROKER",
            description: "The persisted broker descriptor JSON on disk is malformed or incomplete.",
            recovery: "Run `doudou broker stop --profile <name>` to clean up stale broker state.",
        },
        ErrorCodeDoc {
            code: "BROKER_DISCONNECTED",
            category: "BROKER",
            description: "The TCP connection to the Profile broker closed before a response arrived.",
            recovery: "Check `doudou broker status --profile <name>`; if a write was in flight, inspect read-only state before creating a new plan.",
        },
        ErrorCodeDoc {
            code: "BROKER_FRAME_TOO_LARGE",
            category: "BROKER",
            description: "An incoming broker RPC request exceeded the maximum allowed frame size.",
            recovery: "Reduce payload size or split large batch operations into smaller requests.",
        },
        ErrorCodeDoc {
            code: "BROKER_IO_ERROR",
            category: "BROKER",
            description: "A loopback socket I/O error occurred while talking to the Profile broker.",
            recovery: "Check `doudou broker status --profile <name>` and retry.",
        },
        ErrorCodeDoc {
            code: "BROKER_REQUEST_INVALID",
            category: "BROKER",
            description: "The broker received a malformed RPC request envelope.",
            recovery: "Verify CLI flags or RPC parameters and retry.",
        },
        ErrorCodeDoc {
            code: "BROKER_RESPONSE_INVALID",
            category: "BROKER",
            description: "The client received a malformed JSON response from the Profile broker.",
            recovery: "Stop and restart the broker with `doudou broker stop --profile <name>`.",
        },
        ErrorCodeDoc {
            code: "BROKER_RESPONSE_TOO_LARGE",
            category: "BROKER",
            description: "A broker RPC response exceeded the maximum allowed frame size.",
            recovery: "Narrow query limits (`--limit`, `--max-pages`, `--max-works`) and retry.",
        },
        ErrorCodeDoc {
            code: "BROKER_TOKEN_MISSING",
            category: "BROKER",
            description: "The broker authentication token file is missing on disk.",
            recovery: "Run `doudou broker stop --profile <name>` to cleanly reset the broker.",
        },
        ErrorCodeDoc {
            code: "BROKER_URL_NOT_ALLOWED",
            category: "BROKER",
            description: "A requested page navigation URL is outside the allowed Douyin domains.",
            recovery: "Use a `https://www.douyin.com/...` or `https://creator.douyin.com/...` URL.",
        },
        ErrorCodeDoc {
            code: "INVALID_BROKER_REGISTRATION",
            category: "BROKER",
            description: "A broker registry entry file is corrupted or points to invalid metadata.",
            recovery: "Run `doudou broker stop-all` to prune stale registry entries.",
        },
        ErrorCodeDoc {
            code: "CDP_COMMAND_ERROR",
            category: "CDP",
            description: "Chrome DevTools Protocol returned an error for a command.",
            recovery: "Check `doudou session status --profile <name>` or restart the broker.",
        },
        ErrorCodeDoc {
            code: "CDP_COMMAND_TIMEOUT",
            category: "CDP",
            description: "A Chrome DevTools Protocol command timed out waiting for a browser response.",
            recovery: "Check browser responsiveness via `doudou broker status --profile <name>` or restart the broker.",
        },
        ErrorCodeDoc {
            code: "CDP_DISCONNECTED",
            category: "CDP",
            description: "The native CDP WebSocket connection to Chrome closed unexpectedly.",
            recovery: "Restart the broker with `doudou broker stop --profile <name>` and retry.",
        },
        ErrorCodeDoc {
            code: "CDP_DOM_ERROR",
            category: "CDP",
            description: "A DOM or accessibility lookup over CDP failed.",
            recovery: "Run `doudou page-doctor --profile <name>` to inspect page readiness.",
        },
        ErrorCodeDoc {
            code: "CDP_ERROR",
            category: "CDP",
            description: "General Chrome DevTools Protocol transport error.",
            recovery: "Run `doudou doctor --launch-probe` to verify Chrome CDP health.",
        },
        ErrorCodeDoc {
            code: "CDP_EVAL_ERROR",
            category: "CDP",
            description: "In-page JavaScript evaluation threw an exception or failed in isolated/main world.",
            recovery: "Verify the page loaded completely and retry.",
        },
        ErrorCodeDoc {
            code: "CDP_NAVIGATION_ERROR",
            category: "CDP",
            description: "Page navigation over CDP failed.",
            recovery: "Check network connectivity and retry.",
        },
        ErrorCodeDoc {
            code: "CDP_NAVIGATION_TIMEOUT",
            category: "CDP",
            description: "Waiting for page navigation readiness exceeded its timeout.",
            recovery: "Check network connectivity or retry `doudou session status --profile <name>`.",
        },
        ErrorCodeDoc {
            code: "CDP_SCREENSHOT_ERROR",
            category: "CDP",
            description: "Capturing a page screenshot over CDP failed.",
            recovery: "Ensure the target page is active and retry.",
        },
        ErrorCodeDoc {
            code: "CDP_STEALTH_VIOLATION",
            category: "CDP",
            description: "A forbidden CDP method (`Runtime.enable` or `Console.enable`) was blocked by stealth policy.",
            recovery: "This is a built-in safety invariant; report a bug if encountered.",
        },
        ErrorCodeDoc {
            code: "CDP_TARGET_ERROR",
            category: "CDP",
            description: "Creating, attaching, or closing a Chrome target tab over CDP failed.",
            recovery: "Restart the Profile broker with `doudou broker stop --profile <name>`.",
        },
        ErrorCodeDoc {
            code: "CHROME_STEALTH_VIOLATION",
            category: "BROWSER",
            description: "Forbidden Chrome launch flags such as `--enable-automation` were rejected by stealth policy.",
            recovery: "Remove `--enable-automation` from `DOUDOU_CHROME_FLAGS` or `--chrome-flags`.",
        },
        ErrorCodeDoc {
            code: "DEVTOOLS_DISCOVERY_TIMEOUT",
            category: "BROWSER",
            description: "Timed out discovering Chrome's DevTools WebSocket endpoint after launch.",
            recovery: "Run `doudou doctor --launch-probe` to verify Chrome can start cleanly.",
        },
        ErrorCodeDoc {
            code: "DEVTOOLS_PORT_INVALID",
            category: "BROWSER",
            description: "Chrome's `DevToolsActivePort` file contained an invalid port or path.",
            recovery: "Ensure no orphaned Chrome process holds the profile directory and retry.",
        },
        ErrorCodeDoc {
            code: "IM_INITIALIZATION_FAILED",
            category: "CHAT",
            description: "Douyin IM initialization (`cmd 203`) returned an empty or non-zero status response.",
            recovery: "Check `doudou session status --profile <name>` and re-authenticate if cookies expired.",
        },
        ErrorCodeDoc {
            code: "IM_INITIALIZATION_MISSING",
            category: "CHAT",
            description: "Timed out waiting for Chrome's `/chat` page to emit a live IM protocol envelope.",
            recovery: "Verify login state via `doudou session status --profile <name>` or run `doudou session refresh --profile <name>`.",
        },
        ErrorCodeDoc {
            code: "STRANGER_CONVERSATIONS_FAILED",
            category: "CHAT",
            description: "Fetching stranger message-request conversations (`cmd 1001`) returned a protocol error.",
            recovery: "Check login state and retry `doudou conversations refresh --profile <name> --force`.",
        },
        ErrorCodeDoc {
            code: "STRANGER_PAGE_CURSOR_STALLED",
            category: "CHAT",
            description: "Stranger inbox pagination cursor repeated without advancing.",
            recovery: "Retry `doudou conversations refresh --profile <name> --force`.",
        },
        ErrorCodeDoc {
            code: "STRANGER_PAGE_LIMIT",
            category: "CHAT",
            description: "Stranger inbox pagination reached its safety page limit.",
            recovery: "Inspect stranger inbox size or retry after clearing old message requests.",
        },
        ErrorCodeDoc {
            code: "MESSAGE_COLLECT_FAILED",
            category: "CHAT",
            description: "Fetching conversation message history (`cmd 301` or `1002`) failed.",
            recovery: "Verify login state and retry `doudou messages collect`.",
        },
        ErrorCodeDoc {
            code: "MESSAGE_CURSOR_STALLED",
            category: "CHAT",
            description: "Message history pagination cursor stopped advancing.",
            recovery: "Retry `doudou messages collect` with an explicit time window or smaller page count.",
        },
        ErrorCodeDoc {
            code: "MESSAGE_NOT_FOUND",
            category: "CHAT",
            description: "No collected message matched the supplied message ID or text selector.",
            recovery: "Run `doudou messages collect --profile <name> --conversation <target>` first and pass the exact `message_id`.",
        },
        ErrorCodeDoc {
            code: "LIVE_STATUS_CHECK_FAILED",
            category: "LIVE",
            description: "Douyin `/webcast/distribution/check_user_live_status/` returned a non-zero business status code (e.g. `10011` on invalid parameters).",
            recovery: "Verify login state via `doudou session status --profile <name>` and retry `doudou live status`.",
        },
        ErrorCodeDoc {
            code: "LIVE_FEED_FOLLOW_FAILED",
            category: "LIVE",
            description: "Douyin `/webcast/web/feed/follow/` returned a non-zero status code when querying followed live rooms.",
            recovery: "Verify login state via `doudou session status --profile <name>` and retry `doudou live status`.",
        },
        ErrorCodeDoc {
            code: "LIVE_PROFILE_FAILED",
            category: "LIVE",
            description: "Douyin `/aweme/v1/web/user/profile/other/` returned a non-zero status code while checking anchor special-follow status.",
            recovery: "Verify the target `sec_uid` / UID and login session, then retry `doudou live status`.",
        },
        ErrorCodeDoc {
            code: "LIVE_ROOM_INFO_FAILED",
            category: "LIVE",
            description: "Douyin `/webcast/room/info_by_user/` returned a non-zero status code while enriching live room metadata.",
            recovery: "Retry `doudou live status --profile <name> --uid <uid>` or inspect broker health via `doudou doctor`.",
        },
        ErrorCodeDoc {
            code: "MESSAGE_AMBIGUOUS",
            category: "CHAT",
            description: "Multiple collected messages matched the supplied text query.",
            recovery: "Pass the exact numeric `message_id` from `messages collect`.",
        },
        ErrorCodeDoc {
            code: "PARTICIPANT_LIST_FAILED",
            category: "CHAT",
            description: "Fetching group participant metadata (`cmd 605`) failed.",
            recovery: "Check login state and retry `doudou conversations refresh --profile <name> --force`.",
        },
        ErrorCodeDoc {
            code: "MENTION_REQUIRES_GROUP",
            category: "CHAT",
            description: "`--at` (`@` mention) is only valid in group conversations (`conversation_type = 2`).",
            recovery: "Remove `--at` for direct messages or target a group conversation.",
        },
        ErrorCodeDoc {
            code: "MENTION_MEMBER_NOT_FOUND",
            category: "CHAT",
            description: "No group participant matched the requested `--at` target.",
            recovery: "Refresh the conversation (`doudou conversations refresh --force`) and pass the member's numeric UID or exact nickname in `--at`.",
        },
        ErrorCodeDoc {
            code: "MENTION_MEMBER_AMBIGUOUS",
            category: "CHAT",
            description: "Multiple group participants matched the requested `--at` target.",
            recovery: "Pass the member's exact numeric UID in `--at` instead of a nickname.",
        },
        ErrorCodeDoc {
            code: "MEDIA_MD5_INVALID",
            category: "PROTOCOL",
            description: "A chat media attachment declared a malformed MD5 hex digest.",
            recovery: "Re-collect the message or skip image downloads with `--skip-images`.",
        },
        ErrorCodeDoc {
            code: "MEDIA_SIZE_MISMATCH",
            category: "PROTOCOL",
            description: "Decrypted chat image byte size did not match the declared `data_size`.",
            recovery: "Re-collect the message to retry downloading the encrypted attachment.",
        },
        ErrorCodeDoc {
            code: "MEDIA_PROCESSING_FAILED",
            category: "PROTOCOL",
            description: "Failed downloading, AES-GCM decrypting, or identifying the format of a media attachment.",
            recovery: "Verify the file is a valid image/video or retry collection.",
        },
        ErrorCodeDoc {
            code: "PROTOCOL_TRANSPORT_TIMEOUT",
            category: "PROTOCOL",
            description: "An in-page HTTP or Protobuf request exceeded its bounded transport timeout.",
            recovery: "Retry read-only commands; for writes, inspect read-only state before creating a new plan.",
        },
        ErrorCodeDoc {
            code: "PROTOCOL_NETWORK_ERROR",
            category: "PROTOCOL",
            description: "An in-page network fetch failed due to connectivity, CORS, or aborted transport.",
            recovery: "Check network connectivity and active browser page origin, then retry.",
        },
        ErrorCodeDoc {
            code: "PROTOCOL_DECODE_ERROR",
            category: "PROTOCOL",
            description: "Failed decoding a binary Protobuf or base64 protocol payload.",
            recovery: "Check for upstream schema changes with `doudou page-doctor`.",
        },
        ErrorCodeDoc {
            code: "PROTOCOL_ENDPOINT_INVALID",
            category: "PROTOCOL",
            description: "A constructed protocol URL or endpoint path was invalid.",
            recovery: "Verify command parameters and target IDs.",
        },
        ErrorCodeDoc {
            code: "INVALID_PROTOBUF",
            category: "PROTOCOL",
            description: "Malformed or truncated Protobuf wire bytes.",
            recovery: "Verify the upstream IM response or refresh session state.",
        },
        ErrorCodeDoc {
            code: "UPSTREAM_UNAVAILABLE",
            category: "PROTOCOL",
            description: "Douyin upstream servers returned HTTP 5xx.",
            recovery: "Wait briefly and retry read-only commands; for writes, check read-only state first.",
        },
        ErrorCodeDoc {
            code: "OFFLINE",
            category: "PROTOCOL",
            description: "Browser network stack reported offline status.",
            recovery: "Restore internet connectivity and retry.",
        },
        ErrorCodeDoc {
            code: "HTTP_CLIENT_ERROR",
            category: "PROTOCOL",
            description: "Failed constructing or executing an outbound HTTP upload/download request.",
            recovery: "Check system TLS/network configuration and retry.",
        },
        ErrorCodeDoc {
            code: "VIDEO_CURSOR_STALLED",
            category: "VIDEO",
            description: "User video list pagination cursor did not advance.",
            recovery: "Retry `doudou videos collect` or cap `--max-pages`.",
        },
        ErrorCodeDoc {
            code: "COMMENT_CURSOR_STALLED",
            category: "VIDEO",
            description: "Video comment pagination cursor did not advance.",
            recovery: "Retry `doudou video collect` or inspect comments via `doudou video comments`.",
        },
        ErrorCodeDoc {
            code: "VIDEO_DETAIL_INVALID",
            category: "VIDEO",
            description: "Video detail payload or SSR `#RENDER_DATA` could not be parsed as valid JSON.",
            recovery: "Verify the video exists and retry `doudou video collect`.",
        },
        ErrorCodeDoc {
            code: "VIDEO_DETAIL_RESPONSE_EMPTY",
            category: "VIDEO",
            description: "Douyin returned an empty response body for video detail lookup.",
            recovery: "Check login/verification state and retry.",
        },
        ErrorCodeDoc {
            code: "INVALID_PLAN",
            category: "PLAN",
            description: "A stored write plan is missing required fields or has an invalid payload shape.",
            recovery: "Discard the corrupted plan and create a fresh preview plan.",
        },
        ErrorCodeDoc {
            code: "INVALID_PLAN_TRANSITION",
            category: "PLAN",
            description: "Attempted an illegal write-plan state transition (plans are strictly single-use).",
            recovery: "Create a new preview plan before confirming again.",
        },
        ErrorCodeDoc {
            code: "BATCH_PLAN_INVALID",
            category: "PLAN",
            description: "A batch send write plan has an invalid target list or payload.",
            recovery: "Create a new batch preview plan with valid targets.",
        },
        ErrorCodeDoc {
            code: "SEND_PAYLOAD_INVALID",
            category: "WRITE",
            description: "An outgoing chat write payload failed pre-send validation.",
            recovery: "Verify message text, media path, and target conversation before re-planning.",
        },
        ErrorCodeDoc {
            code: "PAGE_WRITE_REQUEST_DRIFTED",
            category: "WRITE",
            description: "The outgoing page write request fields did not match the confirmed plan.",
            recovery: "Abort and inspect read-only state before creating a new plan.",
        },
        ErrorCodeDoc {
            code: "COMMENT_COMPOSER_EMPTY",
            category: "WRITE",
            description: "Comment write had no text or image content.",
            recovery: "Provide `--text` or `--image` when planning a comment.",
        },
        ErrorCodeDoc {
            code: "COMPOSER_PLAN_MISMATCH",
            category: "WRITE",
            description: "Composer contents diverged from the confirmed write plan.",
            recovery: "Re-create the plan and confirm again.",
        },
        ErrorCodeDoc {
            code: "PROFILE_IN_USE",
            category: "PROFILE",
            description: "The target Profile is currently locked by another active broker or browser process.",
            recovery: "Wait for the active process or run `doudou broker stop --profile <name>`.",
        },
        ErrorCodeDoc {
            code: "SMS_VERIFY_DISABLED",
            category: "AUTH",
            description: "SMS verification login is disabled or unavailable on the current login screen.",
            recovery: "Use QR login (`doudou session login --profile <name> --headless`) or cookie import (`session auth import`).",
        },
        ErrorCodeDoc {
            code: "INVALID_CONVERSATION",
            category: "INPUT",
            description: "A conversation record or identifier failed schema validation.",
            recovery: "Refresh conversations with `doudou conversations refresh --profile <name> --force`.",
        },
        ErrorCodeDoc {
            code: "INVALID_DOUYIN_ORIGIN",
            category: "INPUT",
            description: "A URL did not belong to an allowed Douyin HTTPS origin.",
            recovery: "Pass a valid `https://www.douyin.com/...` or `https://creator.douyin.com/...` URL.",
        },
        ErrorCodeDoc {
            code: "INVALID_IDENTITY",
            category: "INPUT",
            description: "A user identity record is missing required identifiers (`uid`/`sec_uid`/`unique_id`).",
            recovery: "Re-resolve the identity via `doudou identity resolve`.",
        },
        ErrorCodeDoc {
            code: "INVALID_MESSAGE",
            category: "INPUT",
            description: "A message record failed schema validation.",
            recovery: "Re-collect messages with `doudou messages collect`.",
        },
        ErrorCodeDoc {
            code: "INVALID_VIDEO",
            category: "INPUT",
            description: "A video record failed schema validation.",
            recovery: "Re-collect the video with `doudou video collect`.",
        },
        ErrorCodeDoc {
            code: "INVALID_SNAPSHOT",
            category: "INPUT",
            description: "A conversation snapshot timestamp (`--refreshed-at`) is malformed.",
            recovery: "Run `doudou conversations refresh --profile <name>` and pass the returned `refreshed_at` timestamp to `--refreshed-at`.",
        },
        ErrorCodeDoc {
            code: "INVALID_SEND_INTERVAL",
            category: "INPUT",
            description: "The `interval_seconds` parameter for batch send is outside the allowed range (`>= 5.0` seconds).",
            recovery: "Specify a finite batch pacing interval of at least 5 seconds.",
        },
        ErrorCodeDoc {
            code: "INVALID_URL",
            category: "INPUT",
            description: "A supplied URL could not be parsed.",
            recovery: "Check URL syntax and retry.",
        },
        ErrorCodeDoc {
            code: "UNSUPPORTED_COMMAND",
            category: "INPUT",
            description: "The requested command or IM protocol opcode is not supported.",
            recovery: "Run `doudou cli tree` or `doudou cli search <query>` to list supported commands.",
        },
        ErrorCodeDoc {
            code: "INCOMPLETE_JSONL_LINE",
            category: "STORAGE",
            description: "A JSONL storage file ended with a truncated line.",
            recovery: "Re-collect the affected resource to atomically rewrite the JSONL store.",
        },
        ErrorCodeDoc {
            code: "INVALID_JSONL",
            category: "STORAGE",
            description: "A JSONL storage file contained malformed JSON.",
            recovery: "Inspect or re-collect the affected data directory.",
        },
        ErrorCodeDoc {
            code: "JSON_SERIALIZE_ERROR",
            category: "STORAGE",
            description: "Failed serializing a structured JSON payload.",
            recovery: "Check input data validity and retry.",
        },
        ErrorCodeDoc {
            code: "RUNTIME_INIT_FAILED",
            category: "BROKER",
            description: "Failed initializing the async Tokio runtime or broker internals.",
            recovery: "Verify OS resource limits and retry.",
        },
        ErrorCodeDoc {
            code: "INTERNAL_ERROR",
            category: "BROKER",
            description: "An unexpected internal error occurred.",
            recovery: "Inspect error details and retry or report an issue.",
        },
        ErrorCodeDoc {
            code: "BROKER_REQUEST_FAILED",
            category: "BROKER",
            description: "The Profile broker returned an unspecified error response.",
            recovery: "Inspect `doudou broker status --profile <name>` and the returned error message.",
        },
        ErrorCodeDoc {
            code: "LOGIN_TIMEOUT",
            category: "AUTH",
            description: "Interactive headed login takeover did not complete within the `--timeout` window.",
            recovery: "Re-run `doudou session login --profile <name>` with a larger `--timeout` and finish signing in.",
        },
        ErrorCodeDoc {
            code: "VERIFICATION_TIMEOUT",
            category: "AUTH",
            description: "An interactive security/captcha verification challenge was not completed within the wait timeout.",
            recovery: "Complete the verification challenge via `doudou session login --profile <name>` and retry.",
        },
        ErrorCodeDoc {
            code: "IDENTITY_AMBIGUOUS",
            category: "VIDEO",
            description: "Multiple Douyin user profiles matched the requested Douyin ID without an exact unique match.",
            recovery: "Verify the exact `unique_id` (Douyin ID) of the target account and retry `doudou identity resolve`.",
        },
        ErrorCodeDoc {
            code: "IDENTITY_LOOKUP_FAILED",
            category: "VIDEO",
            description: "Douyin user search/profile lookup returned a non-zero business status.",
            recovery: "Check login/verification state via `doudou session status --profile <name>` and retry.",
        },
        ErrorCodeDoc {
            code: "IDENTITY_RESPONSE_EMPTY",
            category: "VIDEO",
            description: "Douyin returned an empty response body for user identity lookup.",
            recovery: "Verify network connectivity and login status, then retry `doudou identity resolve`.",
        },
        ErrorCodeDoc {
            code: "IDENTITY_RESPONSE_INVALID",
            category: "VIDEO",
            description: "Douyin user identity lookup returned non-JSON or malformed payload bytes.",
            recovery: "Check `doudou session status --profile <name>` for verification challenges and retry.",
        },
        ErrorCodeDoc {
            code: "VIDEO_COLLECT_FAILED",
            category: "VIDEO",
            description: "Douyin user video list API returned a non-zero business status.",
            recovery: "Verify login state and `--douyin-id`, then retry `doudou videos collect`.",
        },
        ErrorCodeDoc {
            code: "VIDEO_RESPONSE_EMPTY",
            category: "VIDEO",
            description: "Douyin returned an empty response body when fetching a user's video list.",
            recovery: "Check `doudou session status --profile <name>` and retry `doudou videos collect`.",
        },
        ErrorCodeDoc {
            code: "VIDEO_RESPONSE_INVALID",
            category: "VIDEO",
            description: "Douyin user video list API returned non-JSON or malformed payload bytes.",
            recovery: "Check for verification challenges via `doudou session status --profile <name>` and retry.",
        },
        ErrorCodeDoc {
            code: "VIDEO_DETAIL_FAILED",
            category: "VIDEO",
            description: "Douyin video detail API returned a non-zero business status (e.g. deleted or private video).",
            recovery: "Verify `--aweme-id` is accessible to the signed-in Profile and retry `doudou video collect`.",
        },
        ErrorCodeDoc {
            code: "VIDEO_DETAIL_RESPONSE_INVALID",
            category: "VIDEO",
            description: "Douyin video detail API returned non-JSON or malformed payload bytes.",
            recovery: "Check `doudou session status --profile <name>` and retry `doudou video collect`.",
        },
        ErrorCodeDoc {
            code: "COMMENT_COLLECT_FAILED",
            category: "VIDEO",
            description: "Douyin comment or reply list API returned a non-zero business status.",
            recovery: "Check login/verification state and re-run `doudou video collect` (resumes from checkpoint).",
        },
        ErrorCodeDoc {
            code: "COMMENT_RESPONSE_EMPTY",
            category: "VIDEO",
            description: "Douyin returned an empty response body for a comment or reply page request.",
            recovery: "Wait briefly and re-run `doudou video collect` to resume from the saved checkpoint.",
        },
        ErrorCodeDoc {
            code: "COMMENT_RESPONSE_INVALID",
            category: "VIDEO",
            description: "Douyin comment or reply API returned non-JSON or malformed payload bytes.",
            recovery: "Check `doudou session status --profile <name>` for verification challenges and retry.",
        },
        ErrorCodeDoc {
            code: "USER_INFO_LOOKUP_FAILED",
            category: "CHAT",
            description: "Douyin IM participant user-info batch lookup returned a non-zero business status.",
            recovery: "Verify login status via `doudou session status --profile <name>` and retry.",
        },
        ErrorCodeDoc {
            code: "USER_INFO_RESPONSE_EMPTY",
            category: "CHAT",
            description: "Douyin IM participant user-info lookup returned an empty response body.",
            recovery: "Retry `doudou conversations refresh` or `doudou messages collect`.",
        },
        ErrorCodeDoc {
            code: "USER_INFO_RESPONSE_INVALID",
            category: "CHAT",
            description: "Douyin IM participant user-info lookup returned non-JSON or malformed payload bytes.",
            recovery: "Check `doudou session status --profile <name>` and retry.",
        },
        ErrorCodeDoc {
            code: "MEDIA_URL_UNTRUSTED",
            category: "PROTOCOL",
            description: "A media download URL was rejected because it was non-HTTPS, pointed to a raw IP, or used an untrusted non-Douyin/ByteDance host.",
            recovery: "Inspect the upstream media metadata; Doudou refuses non-official media hosts to prevent SSRF.",
        },
        ErrorCodeDoc {
            code: "COMMENT_EDITOR_NOT_EMPTY",
            category: "WRITE",
            description: "The video comment editor already contains an unsent draft.",
            recovery: "Clear the existing comment draft or use direct protocol comment commands.",
        },
        ErrorCodeDoc {
            code: "CONVERSATION_UI_AMBIGUOUS",
            category: "UI",
            description: "Multiple conversation rows in the page UI matched the target name.",
            recovery: "Use an explicit `--conversation-id` from `doudou conversations refresh`.",
        },
        ErrorCodeDoc {
            code: "MENTION_TARGET_NOT_VISIBLE",
            category: "UI",
            description: "The target group member could not be located in the visible mention picker UI.",
            recovery: "Refresh conversations (`doudou conversations refresh --force`) and pass the member's numeric UID via `--at`.",
        },
        ErrorCodeDoc {
            code: "INVALID_COMMENT_CHECKPOINT",
            category: "STORAGE",
            description: "A persisted `comments.partial.jsonl` checkpoint file failed comment schema validation.",
            recovery: "Delete or re-run `doudou video collect` cleanly to rebuild the comment checkpoint.",
        },
        ErrorCodeDoc {
            code: "INVALID_COMMENT_RECORD",
            category: "STORAGE",
            description: "A persisted `comments.jsonl` record failed comment schema validation.",
            recovery: "Re-collect the video comments via `doudou video collect --profile <name> --sec-uid <sec_uid> --aweme-id <id>`.",
        },
        ErrorCodeDoc {
            code: "SKILL_INSTALL_FAILED",
            category: "LAUNCHER",
            description: "The npm/npx `doudou` launcher failed writing or syncing managed `SKILL.md` files into the target agent directory.",
            recovery: "Verify write permissions on the agent skills directory or pass `--target` / run `doudou doctor`.",
        },
        ErrorCodeDoc {
            code: "BINARY_INSTALL_FAILED",
            category: "LAUNCHER",
            description: "The npm/npx `doudou` launcher failed installing or caching the platform-native `doudou` binary.",
            recovery: "Check network access to GitHub Releases and write permissions under `DOUDOU_HOME/bin`, or set `DOUDOU_BINARY`.",
        },
        ErrorCodeDoc {
            code: "BINARY_LAUNCH_FAILED",
            category: "LAUNCHER",
            description: "The npm/npx `doudou` launcher located the native `doudou` executable but failed spawning it.",
            recovery: "Verify executable permissions and OS compatibility on the cached binary, or reinstall with `doudou update --force`.",
        },
        ErrorCodeDoc {
            code: "UNSUPPORTED_PLATFORM",
            category: "LAUNCHER",
            description: "No prebuilt `doudou` release archive is published for the current OS/CPU architecture.",
            recovery: "Build from source with `cargo install --path crates/doudou-cli` and point `DOUDOU_BINARY` at the built binary.",
        },
        ErrorCodeDoc {
            code: "BINARY_DOWNLOAD_FAILED",
            category: "LAUNCHER",
            description: "Downloading the `doudou` release archive or `SHA256SUMS.txt` from GitHub Releases failed or timed out.",
            recovery: "Check internet/proxy connectivity or override `DOUDOU_RELEASE_BASE_URL` / `DOUDOU_BINARY`.",
        },
        ErrorCodeDoc {
            code: "BINARY_EXTRACT_FAILED",
            category: "LAUNCHER",
            description: "Extracting the downloaded `doudou` release `.zip` or `.tar.gz` archive failed.",
            recovery: "Verify free disk space and `tar` / PowerShell `Expand-Archive` availability, then retry.",
        },
        ErrorCodeDoc {
            code: "BINARY_NOT_FOUND",
            category: "LAUNCHER",
            description: "`DOUDOU_BINARY` points to a non-existent file or the extracted release archive did not contain the expected binary.",
            recovery: "Unset `DOUDOU_BINARY` to use the managed cache or point it to an existing `doudou` executable.",
        },
        ErrorCodeDoc {
            code: "BINARY_CHECKSUM_MISSING",
            category: "LAUNCHER",
            description: "`SHA256SUMS.txt` for the requested release did not contain an entry for this platform's archive.",
            recovery: "Verify the release assets on GitHub or update `@follenfang/doudou` to the latest published version.",
        },
        ErrorCodeDoc {
            code: "BINARY_CHECKSUM_MISMATCH",
            category: "LAUNCHER",
            description: "The downloaded `doudou` release archive SHA-256 digest did not match `SHA256SUMS.txt`.",
            recovery: "Retry on a trusted network connection; refusing execution protects against corrupted or tampered downloads.",
        },
        ErrorCodeDoc {
            code: "IMAGE_TOO_LARGE",
            category: "INPUT",
            description: "The supplied local image file exceeds the endpoint's maximum permitted size (e.g. 5 MiB for Creator Studio mix covers).",
            recovery: "Compress or resize the cover image below 5 MiB (1080x1080 JPEG/PNG recommended) and generate a new preview plan.",
        },
        ErrorCodeDoc {
            code: "CREATOR_MIX_DETAIL_FAILED",
            category: "VIDEO",
            description: "Creator Studio rejected `/web/api/mix/detail/` with a non-zero business status code.",
            recovery: "Verify the target `--mix-id` exists under the signed-in creator account with `doudou video mixes --profile <name> --all`.",
        },
        ErrorCodeDoc {
            code: "CREATOR_MIX_ITEMS_FAILED",
            category: "VIDEO",
            description: "Creator Studio rejected `/web/api/mix/item/list/` with a non-zero business status code.",
            recovery: "Verify the target mix exists via `doudou video mixes --profile <name> --all`.",
        },
        ErrorCodeDoc {
            code: "MIX_ITEM_NOT_FOUND",
            category: "VIDEO",
            description: "An episode `aweme_id` passed to `video mix-items-edit --remove` is not currently present in the target mix.",
            recovery: "Inspect current mix episodes first with `doudou video mix-items --profile <name> --mix-id <id>`.",
        },
    ]
}

#[derive(Debug, Clone, Copy)]
struct CommandGuidance {
    zh_summary: &'static str,
    zh_keywords: &'static [&'static str],
    readback_command: Option<&'static str>,
    workflow: &'static [&'static str],
}

fn command_guidance(path: &str) -> Option<CommandGuidance> {
    Some(match path {
        "doctor" => CommandGuidance {
            zh_summary: "环境体检：检查 AppData、数据目录权限、Chrome 路径、Profile 与 Broker 状态",
            zh_keywords: &["体检", "环境", "诊断", "自检", "浏览器", "路径", "权限"],
            readback_command: None,
            workflow: &[
                "运行 `doudou doctor` 确认 status=ok 且 Chrome 已就绪",
                "需要实测隔离世界 CDP 启动时附加 `--launch-probe`",
            ],
        },
        "profile list" => CommandGuidance {
            zh_summary: "列出全部 v3 浏览器 Profile 及其锁状态与数据摘要",
            zh_keywords: &["账号", "配置", "列表", "查看", "多账号", "档案"],
            readback_command: None,
            workflow: &[],
        },
        "profile create" => CommandGuidance {
            zh_summary: "新建隔离的 Chrome Profile 与消息数据目录",
            zh_keywords: &["新建", "创建", "账号", "配置", "初始化"],
            readback_command: None,
            workflow: &[],
        },
        "profile status" => CommandGuidance {
            zh_summary: "查看单个 Profile 元数据、存储路径与 Broker 运行态",
            zh_keywords: &["状态", "详情", "信息", "账号", "配置", "路径"],
            readback_command: None,
            workflow: &[],
        },
        "profile login" => CommandGuidance {
            zh_summary: "打开有头浏览器窗口进行交互式登录接管",
            zh_keywords: &["登录", "扫码", "接管", "窗口", "认证", "账号"],
            readback_command: Some("session status"),
            workflow: &[],
        },
        "profile delete" => CommandGuidance {
            zh_summary: "删除空闲 Profile（可选同时清理本地消息数据）",
            zh_keywords: &["删除", "移除", "清理", "注销", "账号", "配置"],
            readback_command: None,
            workflow: &[],
        },
        "session status" => CommandGuidance {
            zh_summary: "检查登录态、风控验证状态与 IM 初始化状态",
            zh_keywords: &["会话", "登录状态", "在线", "风控", "检查"],
            readback_command: None,
            workflow: &[],
        },
        "session refresh" => CommandGuidance {
            zh_summary: "在不重新登录的前提下刷新 IM 协议初始化状态",
            zh_keywords: &["刷新", "重连", "会话", "初始化"],
            readback_command: None,
            workflow: &[],
        },
        "session login" => CommandGuidance {
            zh_summary: "执行有头接管登录或 `--headless` 无头扫码登录",
            zh_keywords: &["登录", "扫码", "二维码", "无头", "短信", "认证", "会话"],
            readback_command: Some("session status"),
            workflow: &[
                "本地桌面登录：运行 `doudou session login --profile <name>`",
                "无头扫码登录：运行 `doudou session login --profile <name> --headless --terminal-qr`",
                "云主机遇 AUTH_QR_REJECTED 时改走本地登录后 `session auth export` / `import`",
            ],
        },
        "session auth start" => CommandGuidance {
            zh_summary: "启动无头登录并获取二维码（PNG/终端字符码）",
            zh_keywords: &["无头", "扫码", "二维码", "登录", "开始", "认证"],
            readback_command: Some("session auth status"),
            workflow: &[],
        },
        "session auth status" => CommandGuidance {
            zh_summary: "查看当前无头登录二维码或短信验证状态",
            zh_keywords: &["无头", "扫码", "状态", "登录", "认证"],
            readback_command: None,
            workflow: &[],
        },
        "session auth refresh-qr" => CommandGuidance {
            zh_summary: "刷新过期的无头登录二维码",
            zh_keywords: &["刷新", "二维码", "过期", "扫码", "登录"],
            readback_command: None,
            workflow: &[],
        },
        "session auth sms-send" => CommandGuidance {
            zh_summary: "在无头登录页触发发送手机短信验证码",
            zh_keywords: &["短信", "手机", "验证码", "发送", "登录"],
            readback_command: None,
            workflow: &[],
        },
        "session auth sms-verify" => CommandGuidance {
            zh_summary: "提交短信验证码完成无头登录（支持 `--code-stdin`）",
            zh_keywords: &["短信", "验证码", "验证", "提交", "登录"],
            readback_command: Some("session status"),
            workflow: &[],
        },
        "session auth wait" => CommandGuidance {
            zh_summary: "阻塞等待无头扫码登录完成（支持自动刷新过期二维码）",
            zh_keywords: &["等待", "扫码", "二维码", "无头", "登录"],
            readback_command: Some("session status"),
            workflow: &[],
        },
        "session auth export" => CommandGuidance {
            zh_summary: "导出当前已登录 Profile 的抖音 Cookie 迁移包",
            zh_keywords: &["导出", "迁移", "登录态", "凭证", "容器", "远程"],
            readback_command: None,
            workflow: &[],
        },
        "session auth import" => CommandGuidance {
            zh_summary: "导入 Cookie 迁移包并在无头浏览器中验证登录态",
            zh_keywords: &["导入", "迁移", "登录态", "凭证", "容器", "远程"],
            readback_command: Some("session status"),
            workflow: &[],
        },
        "session close" => CommandGuidance {
            zh_summary: "干净关闭 Profile 对应的 Broker 与浏览器会话",
            zh_keywords: &["关闭", "退出", "停止", "释放", "会话"],
            readback_command: None,
            workflow: &[],
        },
        "broker list" => CommandGuidance {
            zh_summary: "列出本机全部已注册的 Profile Broker 常驻进程",
            zh_keywords: &["进程", "后台", "服务", "常驻", "列表"],
            readback_command: None,
            workflow: &[],
        },
        "broker status" => CommandGuidance {
            zh_summary: "查看单个 Profile Broker 的 PID、端口与健康态",
            zh_keywords: &["进程", "后台", "状态", "端口", "健康"],
            readback_command: None,
            workflow: &[],
        },
        "broker ping" => CommandGuidance {
            zh_summary: "探活指定 Profile 的 Broker（未运行时自动拉起）",
            zh_keywords: &["探活", "心跳", "连接", "进程", "后台"],
            readback_command: None,
            workflow: &[],
        },
        "broker stop" => CommandGuidance {
            zh_summary: "停止单个 Profile 的 Broker 与其托管的 Chrome",
            zh_keywords: &["停止", "关闭", "进程", "后台", "释放"],
            readback_command: None,
            workflow: &[],
        },
        "broker stop-all" => CommandGuidance {
            zh_summary: "停止当前 home 下全部运行中的 Broker 进程",
            zh_keywords: &["全部停止", "清理", "进程", "后台", "关闭"],
            readback_command: None,
            workflow: &[],
        },
        "broker test-start" => CommandGuidance {
            zh_summary: "启动 Broker 用于冒烟测试（支持 `--fake-browser`）",
            zh_keywords: &["启动", "冒烟", "测试", "进程"],
            readback_command: None,
            workflow: &[],
        },
        "broker serve" => CommandGuidance {
            zh_summary: "前台运行单 Profile 的本地回环 TCP Broker 服务",
            zh_keywords: &["服务", "监听", "常驻", "进程"],
            readback_command: None,
            workflow: &[],
        },
        "conversations refresh" => CommandGuidance {
            zh_summary: "刷新群聊、私聊与陌生人消息请求列表",
            zh_keywords: &[
                "会话",
                "群聊",
                "私聊",
                "聊天列表",
                "陌生人",
                "消息请求",
                "收件箱",
                "刷新",
            ],
            readback_command: None,
            workflow: &[],
        },
        "conversations resolve" => CommandGuidance {
            zh_summary: "按名称或会话 ID 精确解析目标会话",
            zh_keywords: &["会话", "查找", "搜索", "联系人", "解析", "聊天"],
            readback_command: None,
            workflow: &[],
        },
        "conversations select" => CommandGuidance {
            zh_summary: "按刷新快照编号或范围（如 1,3-5）批量选择会话",
            zh_keywords: &["会话", "选择", "范围", "编号", "快照"],
            readback_command: None,
            workflow: &[],
        },
        "messages collect" => CommandGuidance {
            zh_summary: "采集单个会话的历史与近期消息及加密图片",
            zh_keywords: &[
                "消息",
                "聊天记录",
                "历史",
                "采集",
                "私聊",
                "群聊",
                "陌生人",
                "图片",
            ],
            readback_command: None,
            workflow: &[],
        },
        "protocol send" | "chat send" => CommandGuidance {
            zh_summary: "两阶段安全发送聊天文本、群 @ 提及、图片或视频消息",
            zh_keywords: &[
                "发消息",
                "发送",
                "私聊",
                "群聊",
                "聊天",
                "图片",
                "视频",
                "文字",
                "提及",
                "艾特",
            ],
            readback_command: Some("messages collect"),
            workflow: &[
                "第一步：不带 `--confirm` 运行命令生成一次性预览计划并向用户展示",
                "第二步：经用户明确确认后，传 `--confirm --plan-id <id>` 执行一次",
                "如遇 WRITE_RESULT_UNKNOWN，禁止重试，先用 `doudou messages collect` 核对",
            ],
        },
        "protocol send-batch" | "chat send-batch" => CommandGuidance {
            zh_summary: "两阶段安全向多个会话批量发送相同消息",
            zh_keywords: &["群发", "批量", "发消息", "广播", "多会话"],
            readback_command: Some("messages collect"),
            workflow: &[
                "第一步：不带 `--confirm` 预览全部目标会话并向用户确认",
                "第二步：传 `--confirm --plan-id <id>` 顺序发送一次",
                "如遇 WRITE_RESULT_UNKNOWN，禁止重试，先逐个只读核对",
            ],
        },
        "protocol reply" | "chat reply" => CommandGuidance {
            zh_summary: "两阶段安全引用回复单条聊天消息（支持文字、群 @、图片或视频）",
            zh_keywords: &[
                "回复", "引用", "聊天", "消息", "图片", "视频", "艾特", "私聊", "群聊",
            ],
            readback_command: Some("messages collect"),
            workflow: &[
                "第一步：先用 `messages collect` 拿到目标消息 ID，不带 `--confirm` 生成回复预览",
                "第二步：经用户确认后传 `--confirm --plan-id <id>` 执行一次",
            ],
        },
        "protocol capture" => CommandGuidance {
            zh_summary: "有头抓包录制聊天协议往返流量用于排障",
            zh_keywords: &["抓包", "协议", "排障", "调试", "网络"],
            readback_command: None,
            workflow: &[],
        },
        "chat like" => CommandGuidance {
            zh_summary: "两阶段安全点赞/取消点赞/表态单条聊天消息",
            zh_keywords: &[
                "点赞",
                "取消点赞",
                "表态",
                "表情",
                "聊天",
                "消息",
                "红心",
                "互动",
            ],
            readback_command: Some("messages collect"),
            workflow: &[
                "第一步：不带 `--confirm` 预览目标消息与操作（可传 `--unlike` 或 `--reaction`）",
                "第二步：经用户确认后传 `--confirm --plan-id <id>` 执行一次并协议回查",
            ],
        },
        "chat recall" => CommandGuidance {
            zh_summary: "两阶段安全撤回已发送聊天消息",
            zh_keywords: &["撤回", "撤销", "消息", "群聊", "私聊"],
            readback_command: Some("messages collect"),
            workflow: &[
                "第一步：不带 `--confirm` 预览待撤回消息",
                "第二步：确认后传 `--confirm --plan-id <id>` 协议撤回",
            ],
        },
        "chat delete-message" => CommandGuidance {
            zh_summary: "两阶段安全删除聊天或陌生人单条消息",
            zh_keywords: &["删除消息", "删消息", "陌生人", "聊天"],
            readback_command: Some("messages collect"),
            workflow: &[
                "第一步：不带 `--confirm` 预览待删除消息",
                "第二步：确认后传 `--confirm --plan-id <id>` 协议删除",
            ],
        },
        "chat delete-conversation" => CommandGuidance {
            zh_summary: "两阶段安全删除会话或陌生人会话",
            zh_keywords: &["删除会话", "删会话", "清空聊天", "陌生人"],
            readback_command: Some("conversations refresh"),
            workflow: &[
                "第一步：不带 `--confirm` 预览目标会话",
                "第二步：确认后传 `--confirm --plan-id <id>` 执行一次",
            ],
        },
        "chat mark-read" => CommandGuidance {
            zh_summary: "两阶段标记单/多会话或全部陌生人消息已读",
            zh_keywords: &["已读", "清红点", "未读", "陌生人", "批量已读"],
            readback_command: Some("conversations refresh"),
            workflow: &[
                "第一步：不带 `--confirm` 预览已读目标与 index",
                "第二步：确认后传 `--confirm --plan-id <id>` 标记已读",
            ],
        },
        "chat setting" => CommandGuidance {
            zh_summary: "两阶段设置会话置顶、免打扰或收藏",
            zh_keywords: &["置顶", "免打扰", "静音", "收藏", "会话设置"],
            readback_command: Some("conversations refresh"),
            workflow: &[
                "第一步：传 `--pin`/`--mute`/`--favorite` 预览变更",
                "第二步：确认后传 `--confirm --plan-id <id>` 写入设置",
            ],
        },
        "chat group-create" => CommandGuidance {
            zh_summary: "两阶段协议创建群聊",
            zh_keywords: &["建群", "拉群", "创建群聊", "群组"],
            readback_command: Some("conversations refresh"),
            workflow: &[
                "第一步：传 `--members <uids>` 与可选 `--name` 生成建群计划",
                "第二步：确认后传 `--confirm --plan-id <id>` 执行创建",
            ],
        },
        "chat group-add" => CommandGuidance {
            zh_summary: "两阶段协议邀请成员进群",
            zh_keywords: &["拉人", "进群", "邀请成员", "加群"],
            readback_command: Some("conversations refresh"),
            workflow: &[
                "第一步：传目标群与 `--members <uids>` 预览邀请计划",
                "第二步：确认后传 `--confirm --plan-id <id>` 执行",
            ],
        },
        "chat group-leave" => CommandGuidance {
            zh_summary: "两阶段协议退群或解散群聊",
            zh_keywords: &["退群", "解散群", "退出群聊"],
            readback_command: Some("conversations refresh"),
            workflow: &[
                "第一步：预览退群或 `--dissolve` 解散计划",
                "第二步：确认后传 `--confirm --plan-id <id>` 执行",
            ],
        },
        "chat audio-text" => CommandGuidance {
            zh_summary: "调用抖音官方语音识别将聊天语音转为文字",
            zh_keywords: &["语音转文字", "语音识别", "音频", "转写"],
            readback_command: None,
            workflow: &[],
        },
        "chat read-index" => CommandGuidance {
            zh_summary: "查询会话成员已读水位线（已读索引）",
            zh_keywords: &["已读水位", "已读回执", "谁看了", "read index"],
            readback_command: None,
            workflow: &[],
        },
        "chat core-info" => CommandGuidance {
            zh_summary: "查询会话实时核心信息（群名/公告/群主）",
            zh_keywords: &["群信息", "群公告", "群主", "会话详情"],
            readback_command: None,
            workflow: &[],
        },
        "chat watch" => CommandGuidance {
            zh_summary: "非阻塞实时监听抖音 IM Frontier WebSocket 推送（500/504/1099，支持断点游标、事件过滤与 --follow NDJSON 流式输出，不阻塞并发发消息）",
            zh_keywords: &[
                "实时监听",
                "推送",
                "websocket",
                "frontier",
                "新消息",
                "撤回",
                "流式",
                "游标",
                "watch",
                "follow",
            ],
            readback_command: None,
            workflow: &[
                "单次拉取并获取断点游标：`doudou chat watch --profile <name> --timeout 30`",
                "按游标无丢帧续传：`doudou chat watch --profile <name> --since-cursor <next_cursor>`",
                "持续流式 NDJSON 监听：`doudou chat watch --profile <name> --follow`（可与 `chat send` 并发运行）",
            ],
        },
        "live status" => CommandGuidance {
            zh_summary: "查询目标主播是否已开启特别关注/开播提醒开关，并批量探测当前开播状态、room_id、web_rid 与直播间链接（不传目标时拉取全部关注开播流）",
            zh_keywords: &[
                "直播",
                "开播",
                "开播状态",
                "特别关注",
                "开播提醒",
                "主播",
                "房间",
                "live",
            ],
            readback_command: None,
            workflow: &[
                "检查指定主播特别关注状态与是否正在开播：`doudou live status --profile <name> --uid <uid>`",
                "查看当前账号全部已关注正在开播的主播：`doudou live status --profile <name>`",
            ],
        },
        "live watch" => CommandGuidance {
            zh_summary: "双通道实时监控抖音开播提醒：启动时先核查目标特别关注/开播推送状态，快路径监听 frontier-pc + bytelink100-ws + IM 直播卡片，兜底定时轮询批量查开播接口并按 (anchor_uid, room_id) 严格去重",
            zh_keywords: &[
                "开播提醒",
                "开播监控",
                "直播监控",
                "直播推送",
                "特别关注",
                "长连接",
                "websocket",
                "frontier-pc",
                "bytelink",
                "下播",
                "live",
            ],
            readback_command: None,
            workflow: &[
                "持续盯指定主播开播与下播（含启动前特别关注核查）：`doudou live watch --profile <name> --uid <uid> --follow`",
                "持续监控当前账号全部已关注主播开播：`doudou live watch --profile <name> --follow`",
                "单次窗口探测并获取断点游标：`doudou live watch --profile <name> --uid <uid> --timeout 30`",
            ],
        },
        "identity resolve" => CommandGuidance {
            zh_summary: "将抖音号（unique_id）解析为 sec_uid、uid 与昵称",
            zh_keywords: &["抖音号", "用户", "解析", "主页", "作者", "身份"],
            readback_command: None,
            workflow: &[],
        },
        "videos collect" => CommandGuidance {
            zh_summary: "按抖音号分页采集指定作者发布的全部视频列表",
            zh_keywords: &["作者", "用户", "视频列表", "作品", "采集", "主页"],
            readback_command: None,
            workflow: &[],
        },
        "video collect" => CommandGuidance {
            zh_summary: "采集单个视频的元数据、封面与完整评论/回复树",
            zh_keywords: &["视频", "详情", "评论", "回复", "封面", "采集"],
            readback_command: None,
            workflow: &[],
        },
        "video publish" => CommandGuidance {
            zh_summary: "两阶段安全发布本地视频到抖音创作者平台（默认私密，支持封面/话题/定时/合集直选/游戏标签/定位/章节/声明）",
            zh_keywords: &[
                "发视频",
                "发布",
                "投稿",
                "上传",
                "作品",
                "封面",
                "竖版封面",
                "横版封面",
                "话题",
                "标签",
                "游戏标签",
                "游戏手柄",
                "锚点",
                "魔兽世界",
                "定时",
                "合集",
                "选合集",
                "章节",
                "定位",
                "地点",
                "头条",
                "声明",
                "创作者",
                "私密",
                "公开",
            ],
            readback_command: Some("video works"),
            workflow: &[
                "可选前置查询：`doudou video mixes` 查合集、`doudou video games --query <游戏名>` 查游戏标签、`doudou video pois --query <地点>` 查定位",
                "第一步：不带 `--confirm` 运行 `doudou video publish --profile <name> --file <mp4> [--mix-name <合集名>] [--game <游戏名>] ...` 本地校验并生成预览计划（默认 visibility=private）",
                "第二步：向用户确认视频、标题、合集、游戏标签、封面与可见范围后，传 `--confirm --plan-id <id>` 执行 VOD/ImageX 上传与发布",
                "第三步：发布完成或遇 WRITE_RESULT_UNKNOWN 时，运行 `doudou video works --profile <name>` 或 `video item-info` 只读回查",
            ],
        },
        "video works" => CommandGuidance {
            zh_summary: "分页读取创作者平台作品列表（含私密/审核中/定时作品，用于发布后回查）",
            zh_keywords: &[
                "作品",
                "稿件",
                "列表",
                "回查",
                "创作者",
                "视频",
                "状态",
                "发布结果",
            ],
            readback_command: None,
            workflow: &[],
        },
        "video mixes" => CommandGuidance {
            zh_summary: "读取创作者中心合集列表（含 mix_id、合集名、状态、cover_uri、集数与播放/收藏数据，支持 `--all` 查全状态）",
            zh_keywords: &[
                "合集",
                "合集列表",
                "选合集",
                "系列",
                "播单",
                "创作者",
                "全部合集",
            ],
            readback_command: None,
            workflow: &[],
        },
        "video mix-detail" => CommandGuidance {
            zh_summary: "查询创作者中心单个合集详情（标题、简介、封面 URI、公开范围、集数与处罚状态）",
            zh_keywords: &[
                "合集详情",
                "查合集",
                "合集信息",
                "合集状态",
                "合集封面",
                "创作者",
            ],
            readback_command: None,
            workflow: &[],
        },
        "video mix-items" => CommandGuidance {
            zh_summary: "按集数顺序读取创作者中心单个合集内的全部作品列表",
            zh_keywords: &[
                "合集作品",
                "合集视频",
                "合集分集",
                "集数",
                "剧集列表",
                "合集内容",
                "创作者",
            ],
            readback_command: None,
            workflow: &[],
        },
        "video mix-create" => CommandGuidance {
            zh_summary: "两阶段纯协议创建创作者中心新合集（支持标题、简介、本地封面 ImageX 上传与初始作品排序）",
            zh_keywords: &[
                "创建合集",
                "新建合集",
                "合集创建",
                "合集编辑",
                "合集管理",
                "合集封面",
                "创作者",
            ],
            readback_command: Some("video mixes"),
            workflow: &[
                "第一步：不带 `--confirm` 运行 `doudou video mix-create --profile <name> --title <2-20字> [--desc <5-200字>] [--cover <图片>] [--items <aweme_ids>]` 生成预览计划",
                "第二步：经用户确认后传 `--confirm --plan-id <id>` 单次执行并自动回查合集状态",
            ],
        },
        "video mix-update" => CommandGuidance {
            zh_summary: "两阶段纯协议编辑合集元信息与公开范围（修改标题/简介/封面/公开或仅自己可见，未传字段自动保留现值）",
            zh_keywords: &[
                "合集编辑",
                "编辑合集",
                "修改合集",
                "更新合集",
                "合集改名",
                "合集简介",
                "合集封面",
                "合集权限",
                "合集私密",
                "合集公开",
                "创作者",
            ],
            readback_command: Some("video mix-detail"),
            workflow: &[
                "第一步：不带 `--confirm` 运行 `doudou video mix-update --profile <name> (--mix-id <id> | --mix-name <名>) [--title ...] [--desc ... | --clear-desc] [--cover ...] [--visibility public|private]` 预览变更前后对比",
                "第二步：经用户确认后传 `--confirm --plan-id <id>` 单次执行并回查 `video mix-detail`",
            ],
        },
        "video mix-items-edit" => CommandGuidance {
            zh_summary: "两阶段纯协议管理合集内作品（增删作品、指定位置插入与集数顺序重排）",
            zh_keywords: &[
                "合集编辑",
                "合集作品管理",
                "合集加视频",
                "合集删视频",
                "合集排序",
                "调整集数",
                "作品排序",
                "添加进合集",
                "移出合集",
                "创作者",
            ],
            readback_command: Some("video mix-items"),
            workflow: &[
                "可选前置查询：`doudou video mix-items --profile <name> --mix-name <合集名>` 查看当前集数顺序",
                "第一步：不带 `--confirm` 传 `--add` / `--remove`（可配 `--position`）或完整 `--items` 生成分集变更预览计划",
                "第二步：经用户确认后传 `--confirm --plan-id <id>` 单次执行并自动回查最新集数顺序",
            ],
        },
        "video mix-reorder" => CommandGuidance {
            zh_summary: "两阶段纯协议调整创作者中心两个合集之间的展示排序",
            zh_keywords: &["合集排序", "合集顺序", "调整合集位置", "合集管理", "创作者"],
            readback_command: Some("video mixes"),
            workflow: &[
                "第一步：传 `--mix-name-a`/`--mix-id-a` 与 `--mix-name-b`/`--mix-id-b` 生成合集排序预览计划",
                "第二步：经用户确认后传 `--confirm --plan-id <id>` 执行一次",
            ],
        },
        "video mix-delete" => CommandGuidance {
            zh_summary: "两阶段纯协议删除创作者中心合集（仅解散合集，不删除合集内原视频）",
            zh_keywords: &[
                "删除合集",
                "删合集",
                "解散合集",
                "移除合集",
                "合集管理",
                "创作者",
            ],
            readback_command: Some("video mixes"),
            workflow: &[
                "第一步：不带 `--confirm` 预览待删除合集的 ID、名称与当前集数并向用户确认",
                "第二步：经用户确认后传 `--confirm --plan-id <id>` 执行删除并回查 `video mixes --all`",
            ],
        },
        "video games" => CommandGuidance {
            zh_summary: "搜索或浏览创作者中心可挂载的游戏标签/锚点（如魔兽世界，type 13017）",
            zh_keywords: &[
                "游戏",
                "游戏标签",
                "锚点",
                "游戏手柄",
                "挂载",
                "魔兽世界",
                "搜索游戏",
            ],
            readback_command: None,
            workflow: &[],
        },
        "video pois" => CommandGuidance {
            zh_summary: "搜索抖音创作者中心可挂载的地点定位 POI",
            zh_keywords: &["定位", "地点", "位置", "地址", "搜索地点", "挂载定位"],
            readback_command: None,
            workflow: &[],
        },
        "video tags" => CommandGuidance {
            zh_summary: "搜索抖音话题标签建议与话题 ID（cid）",
            zh_keywords: &["话题", "标签", "搜索话题", "热门话题", "挑战"],
            readback_command: None,
            workflow: &[],
        },
        "video item-info" => CommandGuidance {
            zh_summary: "查询创作者中心单条作品的完整详情（含合集、游戏锚点、状态与统计数据）",
            zh_keywords: &[
                "作品详情",
                "单条作品",
                "核对",
                "锚点信息",
                "合集信息",
                "创作者",
            ],
            readback_command: None,
            workflow: &[],
        },
        "video delete" => CommandGuidance {
            zh_summary: "两阶段安全删除创作者中心已发布或私密作品（带作品列表回查）",
            zh_keywords: &["删除作品", "删视频", "移除作品", "创作者"],
            readback_command: Some("video works"),
            workflow: &[
                "第一步：不带 `--confirm` 生成作品删除预览计划并向用户确认",
                "第二步：传 `--confirm --plan-id <id>` 执行删除并自动回查 `video works`",
            ],
        },
        "video comments" => CommandGuidance {
            zh_summary: "秒级拉取创作者中心跨作品或单作品评论（支持仅未回复/人群/排序/关键词/楼中楼）",
            zh_keywords: &[
                "创作者评论",
                "全局评论",
                "评论管理",
                "未回复",
                "待回复",
                "查评论",
                "批量评论",
                "楼中楼",
                "回复",
                "快速",
            ],
            readback_command: None,
            workflow: &[],
        },
        "video comment" => CommandGuidance {
            zh_summary: "两阶段安全在指定视频下发表一级评论（支持纯文字、纯图片或图文评论）",
            zh_keywords: &[
                "评论",
                "发评论",
                "评论发图",
                "图片评论",
                "发图片",
                "留言",
                "视频",
                "互动",
            ],
            readback_command: Some("video collect"),
            workflow: &[
                "第一步：不带 `--confirm` 运行命令（传 `--text`、`--image` 或两者皆传）生成评论预览计划",
                "第二步：经用户确认后传 `--confirm --plan-id <id>` 执行一次并用 `video collect` 回查",
            ],
        },
        "video reply" => CommandGuidance {
            zh_summary: "两阶段安全回复已采集的某条视频评论（支持纯文字、纯图片或图文回复）",
            zh_keywords: &[
                "回复评论",
                "回复发图",
                "评论发图",
                "图片回复",
                "回复",
                "评论",
                "视频",
                "互动",
            ],
            readback_command: Some("video collect"),
            workflow: &[
                "第一步：先 `video collect` 取得评论 cid，不带 `--confirm` 生成回复预览计划（支持 `--image`）",
                "第二步：经用户确认后传 `--confirm --plan-id <id>` 执行一次",
            ],
        },
        "video comment-delete" => CommandGuidance {
            zh_summary: "两阶段安全删除指定视频评论（支持 `--block` 同时在创作者中心拉黑评论者）",
            zh_keywords: &["删评论", "删除评论", "拉黑", "屏蔽", "评论管理", "互动"],
            readback_command: Some("video comments"),
            workflow: &[
                "第一步：不带 `--confirm` 生成评论删除预览计划（需拉黑时加 `--block`）",
                "第二步：经用户确认后传 `--confirm --plan-id <id>` 执行一次",
            ],
        },
        "video digg" => CommandGuidance {
            zh_summary: "两阶段安全给视频点赞或取消点赞（`--unlike`）",
            zh_keywords: &["点赞视频", "视频点赞", "红心", "取消点赞", "互动"],
            readback_command: None,
            workflow: &[
                "第一步：不带 `--confirm` 生成视频点赞/取消点赞预览计划",
                "第二步：经用户确认后传 `--confirm --plan-id <id>` 执行一次",
            ],
        },
        "video favorite" => CommandGuidance {
            zh_summary: "两阶段安全收藏或取消收藏指定视频（`--unfavorite`）",
            zh_keywords: &["收藏", "收藏视频", "取消收藏", "书签", "互动"],
            readback_command: None,
            workflow: &[
                "第一步：不带 `--confirm` 生成视频收藏/取消收藏预览计划",
                "第二步：经用户确认后传 `--confirm --plan-id <id>` 执行一次",
            ],
        },
        "video like" => CommandGuidance {
            zh_summary: "两阶段安全点赞已采集的视频评论（带协议回查防误取消）",
            zh_keywords: &["点赞", "评论点赞", "红心", "视频", "互动"],
            readback_command: Some("video collect"),
            workflow: &[
                "第一步：先 `video collect` 取得评论 cid，不带 `--confirm` 生成点赞预览计划",
                "第二步：经用户确认后传 `--confirm --plan-id <id>` 执行一次",
            ],
        },
        "page-doctor" | "chat diagnose" => CommandGuidance {
            zh_summary: "探测抖音页面组件与 DOM 选择器是否漂移并输出诊断报告",
            zh_keywords: &["页面体检", "诊断", "排查", "组件", "选择器", "漂移"],
            readback_command: None,
            workflow: &[],
        },
        "cli search" => CommandGuidance {
            zh_summary: "按中英文自然语言意图检索命令、参数与错误码",
            zh_keywords: &["搜索", "检索", "查命令", "帮助", "意图", "自解释"],
            readback_command: None,
            workflow: &[],
        },
        "cli schema" => CommandGuidance {
            zh_summary: "导出由 clap 实时内省生成的机器可读 JSON Schema",
            zh_keywords: &["契约", "结构", "参数", "文档", "自解释"],
            readback_command: None,
            workflow: &[],
        },
        "cli tree" => CommandGuidance {
            zh_summary: "一览全部子命令树、读写属性与核心参数（支持按语义过滤）",
            zh_keywords: &["命令树", "总览", "全部命令", "目录", "列表", "自解释"],
            readback_command: None,
            workflow: &[],
        },
        "cli errors" => CommandGuidance {
            zh_summary: "按分类或关键词查阅稳定错误码手册、恢复建议及关联命令",
            zh_keywords: &["错误码", "报错", "异常", "恢复", "排错", "手册"],
            readback_command: None,
            workflow: &[],
        },
        "stdio" => CommandGuidance {
            zh_summary: "常驻只读 NDJSON 管道模式：单进程连续执行多条只读命令",
            zh_keywords: &["管道", "常驻", "批量只读", "低延迟", "会话"],
            readback_command: None,
            workflow: &[],
        },
        "update" => CommandGuidance {
            zh_summary: "检查或升级全局 @follenfang/doudou 与托管 Skill（保留本地数据）",
            zh_keywords: &["更新", "升级", "最新版本"],
            readback_command: None,
            workflow: &[],
        },
        "uninstall" => CommandGuidance {
            zh_summary: "停止 Broker 并卸载全局 @follenfang/doudou 与缓存二进制（保留本地数据）",
            zh_keywords: &["卸载", "移除", "清理"],
            readback_command: None,
            workflow: &[],
        },
        _ => return None,
    })
}

fn top_level_module_summary_zh(name: &str) -> &'static str {
    match name {
        "doctor" => "环境体检（AppData/数据目录权限 / Chrome 探测 / 隔离世界 CDP 自检）",
        "profile" => "浏览器配置管理（列表 / 创建 / 状态 / 登录 / 删除）",
        "session" => "登录与会话控制（状态 / 刷新 / 无头扫码与短信登录 / Cookie 导入导出 / 关闭）",
        "broker" => "常驻进程管理（列表 / 状态 / 探活 / 停止 / 启动服务）",
        "conversations" => "会话列表管理（刷新群聊私聊与陌生人请求 / 名称解析 / 编号选择）",
        "messages" => "消息采集（单会话历史与近期消息 / AES-GCM 加密图片下载）",
        "protocol" => "协议级聊天写操作与抓包（两阶段发送 / 批量发送 / 回复 / 流量抓包）",
        "chat" => "聊天互动与诊断（两阶段点赞 / 发送 / 回复 / 批量发送 / 页面诊断）",
        "live" => {
            "直播开播监控（特别关注与推送开关核查 / frontier-pc + bytelink 长连 / 批量接口兜底）"
        }
        "identity" => "抖音号解析（unique_id -> uid / sec_uid / 昵称元数据）",
        "videos" => "作者作品列表采集（按抖音号分页采集全部视频）",
        "video" => {
            "视频与合集全链路（发布含合集直选/游戏标签/定位 / 合集创建编辑增删排序 / 作品与游戏/POI/话题查询 / 全局评论管理 / 评论发图回复点赞删除 / 视频点赞收藏删除）"
        }
        "page-doctor" => "页面组件体检（DOM 选择器漂移检测，别名 ui-probe / diagnose）",
        "cli" => "CLI 自解释发现（中英文意图检索 / 全命令树 / JSON Schema / 错误码手册）",
        "stdio" => "常驻只读 NDJSON 管道（单进程连续执行多条只读命令）",
        "update" => "升级检查与更新（npm/npx 启动器命令）",
        "uninstall" => "停止进程并卸载（npm/npx 启动器命令，保留 AppData 数据）",
        _ => "",
    }
}

fn global_arg_env(id: &str) -> Option<&'static str> {
    match id {
        "home" => Some("DOUDOU_HOME"),
        "data_root" => Some("DOUDOU_DATA_ROOT"),
        "chrome_flags" => Some("DOUDOU_CHROME_FLAGS"),
        _ => None,
    }
}

fn launcher_command_schemas() -> Vec<CommandSchema> {
    let update_guidance = command_guidance("update");
    let uninstall_guidance = command_guidance("uninstall");
    vec![
        CommandSchema {
            path: "update".to_owned(),
            name: "update".to_owned(),
            aliases: Vec::new(),
            about: Some(
                "Check for or install the latest @follenfang/doudou release (npm/npx launcher command; source-built Rust binaries update via `cargo install`)."
                    .to_owned(),
            ),
            zh_summary: update_guidance.map(|g| g.zh_summary.to_owned()),
            long_about: Some(
                "Handled by the npm/npx `@follenfang/doudou` launcher. Queries npm for the latest release and upgrades a global npm installation + managed Skill in place while preserving AppData profiles and collected messages."
                    .to_owned(),
            ),
            examples: Some("EXAMPLES:\n  doudou update --check\n  doudou update".to_owned()),
            semantics: "launcher".to_owned(),
            broker_command: None,
            two_phase_write: false,
            readback_command: None,
            workflow: Vec::new(),
            related_error_codes: vec![
                "UPDATE_FAILED".to_owned(),
                "LAUNCHER_ARGUMENT_INVALID".to_owned(),
            ],
            args: vec![ArgSchema {
                id: "check".to_owned(),
                long: Some("check".to_owned()),
                short: None,
                positional: false,
                required: false,
                takes_value: false,
                multiple: false,
                value_name: None,
                help_heading: None,
                env: None,
                default_values: Vec::new(),
                possible_values: Vec::new(),
                possible_value_details: Vec::new(),
                help: Some(
                    "Check npm latest version without modifying the installed package or Skill."
                        .to_owned(),
                ),
                long_help: None,
            }],
            subcommands: Vec::new(),
        },
        CommandSchema {
            path: "uninstall".to_owned(),
            name: "uninstall".to_owned(),
            aliases: Vec::new(),
            about: Some(
                "Stop running brokers, remove managed Skill files and cached binaries, and uninstall global @follenfang/doudou (npm/npx launcher command; preserves AppData profiles/messages)."
                    .to_owned(),
            ),
            zh_summary: uninstall_guidance.map(|g| g.zh_summary.to_owned()),
            long_about: Some(
                "Handled by the npm/npx `@follenfang/doudou` launcher. Stops active brokers first, removes managed Skill files and cached binaries if no live broker remains, and removes the global npm package when installed globally."
                    .to_owned(),
            ),
            examples: Some("EXAMPLE:\n  doudou uninstall".to_owned()),
            semantics: "launcher".to_owned(),
            broker_command: None,
            two_phase_write: false,
            readback_command: None,
            workflow: Vec::new(),
            related_error_codes: vec![
                "DOUDOU_UNINSTALL_FAILED".to_owned(),
                "BROKER_STOP_FAILED".to_owned(),
                "LAUNCHER_ARGUMENT_INVALID".to_owned(),
            ],
            args: Vec::new(),
            subcommands: Vec::new(),
        },
    ]
}

fn introspect_arg(arg: &Arg) -> Option<ArgSchema> {
    if arg.is_hide_set() {
        return None;
    }
    let id = arg.get_id().as_str();
    if matches!(id, "help" | "version") {
        return None;
    }
    let takes_value = arg.get_action().takes_values();
    let multiple = matches!(arg.get_action(), ArgAction::Append)
        || arg
            .get_num_args()
            .is_some_and(|range| range.max_values() > 1);
    let default_values: Vec<String> = arg
        .get_default_values()
        .iter()
        .map(|val| val.to_string_lossy().into_owned())
        .collect();
    let raw_possible_values: Vec<_> = arg
        .get_possible_values()
        .into_iter()
        .filter(|pv| !pv.is_hide_set())
        .collect();
    let possible_values: Vec<String> = raw_possible_values
        .iter()
        .map(|pv| pv.get_name().to_owned())
        .collect();
    let possible_value_details: Vec<PossibleValueDoc> = raw_possible_values
        .iter()
        .filter_map(|pv| {
            let help = pv.get_help().map(ToString::to_string);
            help.map(|help_text| PossibleValueDoc {
                name: pv.get_name().to_owned(),
                help: Some(help_text),
            })
        })
        .collect();
    let value_name = if takes_value {
        arg.get_value_names()
            .and_then(|names| names.first())
            .map(|name| name.as_str().to_owned())
    } else {
        None
    };

    Some(ArgSchema {
        id: id.to_owned(),
        long: arg.get_long().map(ToOwned::to_owned),
        short: arg.get_short(),
        positional: arg.is_positional(),
        required: arg.is_required_set(),
        takes_value,
        multiple,
        value_name,
        help_heading: arg.get_help_heading().map(ToOwned::to_owned),
        env: global_arg_env(id).map(ToOwned::to_owned),
        default_values,
        possible_values,
        possible_value_details,
        help: arg.get_help().map(ToString::to_string),
        long_help: arg.get_long_help().map(ToString::to_string),
    })
}

fn introspect_command(cmd: &Command, prefix: &[String], skip_globals: bool) -> CommandSchema {
    let mut path_parts = prefix.to_vec();
    if !prefix.is_empty() || cmd.get_name() != "doudou" {
        path_parts.push(cmd.get_name().to_owned());
    }
    let path = path_parts.join(" ");
    let contract = command_contract(&path);
    let guidance = command_guidance(&path);

    let args: Vec<ArgSchema> = cmd
        .get_arguments()
        .filter(|arg| !skip_globals || !arg.is_global_set())
        .filter_map(introspect_arg)
        .collect();

    let subcommands: Vec<CommandSchema> = cmd
        .get_subcommands()
        .filter(|sub| !sub.is_hide_set() && sub.get_name() != "help")
        .map(|sub| introspect_command(sub, &path_parts, true))
        .collect();

    let aliases: Vec<String> = cmd.get_visible_aliases().map(ToOwned::to_owned).collect();

    CommandSchema {
        path,
        name: cmd.get_name().to_owned(),
        aliases,
        about: cmd.get_about().map(ToString::to_string),
        zh_summary: guidance.map(|g| g.zh_summary.to_owned()),
        long_about: cmd.get_long_about().map(ToString::to_string),
        examples: cmd.get_after_help().map(ToString::to_string),
        semantics: contract.semantics.to_owned(),
        broker_command: contract.broker_command.map(ToOwned::to_owned),
        two_phase_write: contract.two_phase_write,
        readback_command: guidance.and_then(|g| g.readback_command.map(ToOwned::to_owned)),
        workflow: guidance
            .map(|g| g.workflow.iter().map(|s| (*s).to_owned()).collect())
            .unwrap_or_default(),
        related_error_codes: contract
            .error_codes
            .iter()
            .map(|code| (*code).to_owned())
            .collect(),
        args,
        subcommands,
    }
}

fn display_width(text: &str) -> usize {
    text.chars()
        .map(|c| {
            if is_cjk(c) || matches!(c as u32, 0x3000..=0x303F | 0xFF00..=0xFFEF) {
                2
            } else {
                1
            }
        })
        .sum()
}

fn pad_right_display(text: &str, width: usize) -> String {
    let w = display_width(text);
    let pad = width.saturating_sub(w);
    format!("{text}{}", " ".repeat(pad))
}

/// Render a `bit`-inspired, scannable root overview dynamically backed by `Cli::command()`.
pub fn render_root_help() -> String {
    let root = Cli::command();
    let version = env!("CARGO_PKG_VERSION");
    let mut out = String::new();

    let banner_w = 64usize;
    let line1 = pad_right_display(
        "  DOUDOU · 抖音原生 Rust CDP 命令行工具箱 & 自解释 Agent CLI",
        banner_w,
    );
    let line2 = pad_right_display(
        &format!("  doudou v{version} · Chat · Video · Publish · Auth · Broker"),
        banner_w,
    );
    let bar = "─".repeat(banner_w);

    let _ = writeln!(out);
    let _ = writeln!(out, "  ╭{bar}╮");
    let _ = writeln!(out, "  │{line1}│");
    let _ = writeln!(out, "  │{line2}│");
    let _ = writeln!(out, "  ╰{bar}╯");
    let _ = writeln!(out);

    let _ = writeln!(out, "  用法 Usage");
    let _ = writeln!(out, "    doudou [全局选项] <命令> [子命令] [参数]\n");

    let _ = writeln!(out, "  核心模块 Commands");
    for sub in root
        .get_subcommands()
        .filter(|sub| !sub.is_hide_set() && sub.get_name() != "help")
    {
        let name = sub.get_name();
        let zh = top_level_module_summary_zh(name);
        let fallback = sub.get_about().map(ToString::to_string).unwrap_or_default();
        let desc = if zh.is_empty() { fallback.as_str() } else { zh };
        let _ = writeln!(out, "    {name:<15} {desc}");
    }
    let _ = writeln!(out);

    let _ = writeln!(out, "  全局选项 Global Options");
    for arg in root
        .get_arguments()
        .filter(|arg| arg.is_global_set())
        .filter_map(introspect_arg)
    {
        let flag = match (&arg.long, &arg.value_name) {
            (Some(long), Some(val)) => format!("--{long} <{val}>"),
            (Some(long), None) => format!("--{long}"),
            _ => arg.id.clone(),
        };
        let desc = match arg.id.as_str() {
            "home" => "覆盖 Profile 与 Broker 目录（优先级: --home > DOUDOU_HOME > OS AppData）",
            "data_root" => {
                "覆盖业务数据目录 message/profiles/<name>/（默认与 --home 相同，支持 DOUDOU_DATA_ROOT）"
            }
            "chrome_flags" => {
                "追加 Chrome 启动参数（支持 DOUDOU_CHROME_FLAGS；自动拒绝 --enable-automation）"
            }
            _ => arg.help.as_deref().unwrap_or(""),
        };
        let _ = writeln!(out, "    {flag:<26} {desc}");
    }
    let _ = writeln!(
        out,
        "    {:<26} 显示帮助信息（支持子命令，如 `doudou video publish -h`）",
        "-h, --help"
    );
    let _ = writeln!(out, "    {:<26} 显示当前版本号\n", "-V, --version");

    let _ = writeln!(out, "  输出与安全契约 Contracts");
    let _ = writeln!(
        out,
        "    NDJSON 输出      运行时命令 stdout 逐行输出紧凑 JSON（started -> result / error）；cli 发现命令直接输出文本或单份 JSON"
    );
    let _ = writeln!(
        out,
        "    两阶段写安全     所有写操作先不带 --confirm 预览拿 plan_id，用户确认后凭 --confirm --plan-id <id> 单次执行"
    );
    let _ = writeln!(
        out,
        "    未知结果禁重试   遇 WRITE_RESULT_UNKNOWN 禁止自动重试，先用只读命令（messages collect / video works）核对\n"
    );

    let _ = writeln!(out, "  快捷示例 Quick Start");
    let examples = [
        ("doudou doctor", "检查本机环境、AppData 权限与 Chrome 状态"),
        ("doudou profile list", "查看已有账号 Profile 与锁状态"),
        (
            "doudou session login --profile work --headless",
            "无头扫码登录抖音账号",
        ),
        (
            "doudou conversations refresh --profile work --inbox all",
            "刷新群聊、私聊与陌生人请求列表",
        ),
        (
            "doudou video publish --profile work --file demo.mp4 --title \"标题\"",
            "预览发布视频（默认私密，不立即上传）",
        ),
        (
            "doudou video works --profile work",
            "查看创作者平台作品列表 / 发布后回查",
        ),
        (
            "doudou cli search \"发视频\"",
            "按中英文意图搜索命令、参数与错误码",
        ),
        ("doudou cli tree", "一览全部子命令、读写属性与核心参数"),
        (
            "doudou cli schema video publish",
            "导出单命令机器可读 JSON Schema",
        ),
        ("doudou cli errors WRITE", "查阅写安全错误码与恢复建议"),
    ];
    for (cmd, note) in examples {
        let _ = writeln!(out, "    {} # {note}", pad_right_display(cmd, 68));
    }
    let _ = writeln!(out);
    let _ = writeln!(
        out,
        "  提示: 输入 `doudou <命令> --help` 查看详细子命令与分组参数；输入 `doudou cli tree` 或 `doudou cli search \"<意图>\"` 快速探索。"
    );

    out
}

fn find_subcommand<'a>(root: &'a Command, tokens: &[String]) -> Option<(Vec<String>, &'a Command)> {
    let mut current = root;
    let mut resolved = Vec::new();
    for raw in tokens {
        let needle = raw.trim().to_lowercase();
        if needle.is_empty() || needle == "doudou" {
            continue;
        }
        let next = current.get_subcommands().find(|sub| {
            sub.get_name().eq_ignore_ascii_case(&needle)
                || sub
                    .get_all_aliases()
                    .any(|alias| alias.eq_ignore_ascii_case(&needle))
        })?;
        resolved.push(next.get_name().to_owned());
        current = next;
    }
    Some((resolved, current))
}

/// Build machine-readable JSON schema for the entire CLI or a specific subcommand path.
pub fn build_schema(command_path: &[String]) -> Result<Value> {
    let root = Cli::command();
    let global_flags: Vec<ArgSchema> = root
        .get_arguments()
        .filter(|arg| arg.is_global_set())
        .filter_map(introspect_arg)
        .collect();

    let errors = error_code_catalog();
    let mut errors_by_category: BTreeMap<&str, Vec<&ErrorCodeDoc>> = BTreeMap::new();
    for doc in &errors {
        errors_by_category
            .entry(doc.category)
            .or_default()
            .push(doc);
    }

    let contracts = json!({
        "storage_boundaries": {
            "doudou_home": {
                "override_flag": "--home <DIR>",
                "env_var": "DOUDOU_HOME",
                "defaults": {
                    "windows": "%LOCALAPPDATA%\\doudou",
                    "macos": "~/Library/Application Support/doudou",
                    "linux": "${XDG_DATA_HOME:-~/.local/share}/doudou"
                },
                "stores": ["profiles/<profile_id>/profile.json (doudou.profile.v3)", "profiles/<profile_id>/chrome-config.json", "profiles/<profile_id>/browser-data/", "brokers/<hash>.json"]
            },
            "data_root": {
                "override_flag": "--data-root <DIR>",
                "env_var": "DOUDOU_DATA_ROOT",
                "default": "doudou_home (OS AppData)",
                "stores": ["message/profiles/<profile_id>/conversations/", "message/profiles/<profile_id>/plans/", "message/profiles/<profile_id>/sends/", "message/profiles/<profile_id>/interactions/", "message/profiles/<profile_id>/diagnostics/"]
            }
        },
        "ndjson_contract": {
            "runtime_commands_stdout": "compact NDJSON (one JSON object per line)",
            "events": [
                {"event": "started", "fields": ["command", "home", "data_root", "version"]},
                {"event": "result", "fields": ["result"]},
                {"event": "error", "fields": ["code", "message", "details?"]}
            ],
            "meta_commands_stdout": "`cli schema`, `cli search --json`, `cli tree --json`, and `cli errors --json` emit direct JSON; text discovery commands emit formatted plain text."
        },
        "write_safety_contract": {
            "phase_1_preview": "Run any write command without --confirm to create a single-use plan (status=confirmation_required) and display the preview to the user.",
            "phase_2_execute": "After explicit user confirmation, re-run with --confirm --plan-id <id>. Plan atomically transitions confirmation_required -> executing -> sent|failed|unknown.",
            "unknown_handling": "On WRITE_RESULT_UNKNOWN, never auto-retry; verify via read-only `messages collect`, `video collect` or `video works` first."
        }
    });

    if command_path.is_empty() {
        let mut commands: Vec<CommandSchema> = root
            .get_subcommands()
            .filter(|sub| !sub.is_hide_set() && sub.get_name() != "help")
            .map(|sub| introspect_command(sub, &[], true))
            .collect();
        commands.extend(launcher_command_schemas());
        return Ok(json!({
            "schema": CLI_SCHEMA_VERSION,
            "name": root.get_name(),
            "version": env!("CARGO_PKG_VERSION"),
            "about": root.get_about().map(ToString::to_string),
            "long_about": root.get_long_about().map(ToString::to_string),
            "global_flags": global_flags,
            "contracts": contracts,
            "error_codes": errors,
            "error_categories": errors_by_category.keys().copied().collect::<Vec<_>>(),
            "commands": commands,
        }));
    }

    let normalized_tokens: Vec<String> = command_path
        .iter()
        .map(|t| t.trim().to_lowercase())
        .filter(|t| !t.is_empty() && t != "doudou")
        .collect();
    let schema = if let Some((resolved_path, target)) = find_subcommand(&root, command_path) {
        let prefix = if resolved_path.len() > 1 {
            &resolved_path[..resolved_path.len() - 1]
        } else {
            &[]
        };
        introspect_command(target, prefix, true)
    } else if normalized_tokens.len() == 1
        && let Some(launcher) = launcher_command_schemas()
            .into_iter()
            .find(|cmd| cmd.path == normalized_tokens[0])
    {
        launcher
    } else {
        return Err(DoudouError::new(
            "UNKNOWN_COMMAND",
            format!(
                "Unknown command path for schema: `{}`. Run `doudou cli search <query>` to discover commands.",
                command_path.join(" ")
            ),
        ));
    };
    let scoped_errors: Vec<&ErrorCodeDoc> = errors
        .iter()
        .filter(|doc| {
            schema
                .related_error_codes
                .iter()
                .any(|code| code == doc.code)
        })
        .collect();

    Ok(json!({
        "schema": CLI_SCHEMA_VERSION,
        "name": root.get_name(),
        "version": env!("CARGO_PKG_VERSION"),
        "target_command": schema.path,
        "global_flags": global_flags,
        "command": schema,
        "related_error_codes": scoped_errors,
        "ndjson_contract": contracts["ndjson_contract"],
        "write_safety_contract": contracts["write_safety_contract"],
    }))
}

fn flatten_leaf_commands(schema: &CommandSchema, out: &mut Vec<CommandSchema>) {
    if schema.subcommands.is_empty() {
        out.push(schema.clone());
    } else {
        for sub in &schema.subcommands {
            flatten_leaf_commands(sub, out);
        }
    }
}

fn is_cjk(c: char) -> bool {
    matches!(
        c as u32,
        0x4E00..=0x9FFF | 0x3400..=0x4DBF | 0xF900..=0xFAFF
    )
}

fn tokenize(input: &str) -> Vec<String> {
    let mut tokens = Vec::new();
    for raw in input.split(|c: char| !c.is_alphanumeric() && c != '_') {
        if raw.is_empty() {
            continue;
        }
        let lower = raw.to_lowercase();
        let chars: Vec<char> = lower.chars().collect();
        if chars.iter().any(|&c| is_cjk(c)) {
            let mut idx = 0;
            while idx < chars.len() {
                if is_cjk(chars[idx]) {
                    let start = idx;
                    while idx < chars.len() && is_cjk(chars[idx]) {
                        idx += 1;
                    }
                    let run = &chars[start..idx];
                    let full: String = run.iter().collect();
                    push_unique(&mut tokens, &full);
                    if run.len() >= 2 {
                        for pair in run.windows(2) {
                            let bigram: String = pair.iter().collect();
                            push_unique(&mut tokens, &bigram);
                        }
                    }
                } else {
                    let start = idx;
                    while idx < chars.len() && !is_cjk(chars[idx]) {
                        idx += 1;
                    }
                    let ascii: String = chars[start..idx].iter().collect();
                    if !ascii.is_empty() {
                        push_unique(&mut tokens, &ascii);
                    }
                }
            }
        } else {
            push_unique(&mut tokens, &lower);
        }
    }
    tokens
}

fn error_category_zh_terms(category: &str) -> &'static [&'static str] {
    match category {
        "AUTH" => &["登录", "扫码", "短信", "认证", "验证", "凭证", "风控"],
        "PLAN" => &["计划", "确认", "两阶段", "过期", "漂移", "重放"],
        "WRITE" => &["写操作", "发送", "发布", "未知", "验证", "评论", "点赞"],
        "VIDEO" => &["视频", "发布", "上传", "转码", "封面", "创作者", "作品"],
        "BROKER" => &["进程", "后台", "服务", "超时", "连接"],
        "BROWSER" | "CDP" => &["浏览器", "chrome", "cdp", "启动"],
        "CHAT" => &["聊天", "会话", "私聊", "群聊", "消息", "陌生人"],
        "PROTOCOL" => &["协议", "限流", "漂移", "抓包", "校验"],
        "UI" | "DIAGNOSTICS" => &["页面", "组件", "选择器", "遮挡", "诊断"],
        "PROFILE" => &["账号", "配置", "锁", "旧版"],
        "INPUT" => &["参数", "输入", "格式", "命令"],
        "STORAGE" => &["磁盘", "文件", "权限", "存储"],
        "LAUNCHER" => &["更新", "卸载", "启动器"],
        _ => &[],
    }
}

fn error_matches_tokens(doc: &ErrorCodeDoc, query_lc: &str, tokens: &[String]) -> bool {
    let code_lc = doc.code.to_lowercase();
    let cat_lc = doc.category.to_lowercase();
    let desc_lc = doc.description.to_lowercase();
    let rec_lc = doc.recovery.to_lowercase();
    let zh_terms = error_category_zh_terms(doc.category);
    let token_matches = |tok: &str| {
        code_lc.contains(tok)
            || cat_lc.contains(tok)
            || desc_lc.contains(tok)
            || rec_lc.contains(tok)
            || zh_terms
                .iter()
                .any(|term| term.contains(tok) || tok.contains(term))
    };
    if !query_lc.is_empty() && (code_lc.contains(query_lc) || cat_lc == query_lc) {
        return true;
    }
    if tokens.is_empty() {
        return false;
    }
    let has_cjk = tokens.iter().any(|tok| tok.chars().any(is_cjk));
    if has_cjk {
        tokens.iter().any(|tok| token_matches(tok))
    } else {
        tokens.iter().all(|tok| token_matches(tok))
    }
}

fn score_command(cmd: &CommandSchema, raw_query: &str, tokens: &[String]) -> Option<SearchMatch> {
    let contract = command_contract(&cmd.path);
    let guidance = command_guidance(&cmd.path);
    let path_lc = cmd.path.to_lowercase();
    let aliases_lc: Vec<String> = cmd.aliases.iter().map(|a| a.to_lowercase()).collect();
    let about_lc = cmd.about.as_deref().unwrap_or("").to_lowercase();
    let zh_summary_lc = cmd.zh_summary.as_deref().unwrap_or("").to_lowercase();
    let long_about_lc = cmd.long_about.as_deref().unwrap_or("").to_lowercase();
    let examples_lc = cmd.examples.as_deref().unwrap_or("").to_lowercase();
    let flags_lc: Vec<String> = cmd
        .args
        .iter()
        .map(|arg| {
            let mut parts = Vec::new();
            if let Some(long) = &arg.long {
                parts.push(format!("--{long}"));
            }
            parts.push(arg.id.clone());
            if let Some(help) = &arg.help {
                parts.push(help.clone());
            }
            if let Some(long_help) = &arg.long_help {
                parts.push(long_help.clone());
            }
            parts.extend(arg.possible_values.clone());
            parts.join(" ").to_lowercase()
        })
        .collect();
    let errors_lc: Vec<String> = cmd
        .related_error_codes
        .iter()
        .map(|code| code.to_lowercase())
        .collect();
    let mut keywords_lc: Vec<String> = contract
        .keywords
        .iter()
        .map(|kw| kw.to_lowercase())
        .collect();
    if let Some(g) = guidance {
        keywords_lc.extend(g.zh_keywords.iter().map(|kw| kw.to_lowercase()));
    }

    let mut score = 0u32;
    let mut matched_fields = Vec::new();
    let mut matched_tokens = 0usize;

    let query_lc = raw_query.trim().to_lowercase();
    if path_lc == query_lc || aliases_lc.iter().any(|a| a == &query_lc) {
        score += 120;
        matched_fields.push("exact_command".to_owned());
    } else if !query_lc.is_empty() && path_lc.contains(&query_lc) {
        score += 70;
        matched_fields.push("command_path".to_owned());
    }
    if !query_lc.is_empty() && keywords_lc.iter().any(|k| k == &query_lc) {
        score += 90;
        push_unique(&mut matched_fields, "intent");
    }

    for token in tokens {
        let mut token_hit = false;
        if path_lc.split_whitespace().any(|seg| seg == token)
            || aliases_lc.iter().any(|a| a == token)
        {
            score += 55;
            token_hit = true;
            push_unique(&mut matched_fields, "command");
        } else if path_lc.contains(token) || aliases_lc.iter().any(|a| a.contains(token)) {
            score += 35;
            token_hit = true;
            push_unique(&mut matched_fields, "command");
        }
        if about_lc.contains(token) || zh_summary_lc.contains(token) {
            score += 24;
            token_hit = true;
            push_unique(&mut matched_fields, "summary");
        }
        if long_about_lc.contains(token) {
            score += 14;
            token_hit = true;
            push_unique(&mut matched_fields, "description");
        }
        if flags_lc.iter().any(|f| f.contains(token)) {
            score += 20;
            token_hit = true;
            push_unique(&mut matched_fields, "flags");
        }
        if keywords_lc.iter().any(|k| k == token) {
            score += 40;
            token_hit = true;
            push_unique(&mut matched_fields, "intent");
        } else if keywords_lc
            .iter()
            .any(|k| k.contains(token) || (token.chars().count() >= 2 && token.contains(k)))
        {
            score += 22;
            token_hit = true;
            push_unique(&mut matched_fields, "intent");
        }
        if errors_lc.iter().any(|e| e.contains(token)) {
            score += 18;
            token_hit = true;
            push_unique(&mut matched_fields, "error_codes");
        }
        if examples_lc.contains(token) {
            score += 8;
            token_hit = true;
            push_unique(&mut matched_fields, "examples");
        }
        if token_hit {
            matched_tokens += 1;
        }
    }

    if score == 0 {
        return None;
    }
    if !tokens.is_empty() && matched_tokens == tokens.len() {
        score += 30;
    }

    let key_flags = extract_key_flags(cmd, 6);

    Some(SearchMatch {
        path: cmd.path.clone(),
        aliases: cmd.aliases.clone(),
        about: cmd.about.clone().unwrap_or_default(),
        zh_summary: cmd.zh_summary.clone(),
        semantics: cmd.semantics.clone(),
        two_phase_write: cmd.two_phase_write,
        score,
        matched_in: matched_fields,
        key_flags,
    })
}

fn extract_key_flags(cmd: &CommandSchema, max_flags: usize) -> Vec<String> {
    cmd.args
        .iter()
        .filter_map(|arg| {
            arg.long
                .as_ref()
                .map(|long| format!("--{long}"))
                .or_else(|| {
                    arg.positional
                        .then(|| format!("<{}>", arg.id.to_uppercase()))
                })
        })
        .take(max_flags)
        .collect()
}

fn push_unique(items: &mut Vec<String>, label: &str) {
    if !items.iter().any(|existing| existing == label) {
        items.push(label.to_owned());
    }
}

fn all_top_level_schemas() -> Vec<CommandSchema> {
    let root = Cli::command();
    let mut top: Vec<CommandSchema> = root
        .get_subcommands()
        .filter(|sub| !sub.is_hide_set() && sub.get_name() != "help")
        .map(|sub| introspect_command(sub, &[], true))
        .collect();
    top.extend(launcher_command_schemas());
    top
}

/// Search across the live `clap::Command` tree and error catalog, returning ranked results.
pub fn search_cli(query: &str, limit: usize) -> SearchResponse {
    let tokens = tokenize(query);
    let mut leaves = Vec::new();
    for schema in all_top_level_schemas() {
        flatten_leaf_commands(&schema, &mut leaves);
    }

    let mut matches: Vec<SearchMatch> = leaves
        .iter()
        .filter_map(|cmd| score_command(cmd, query, &tokens))
        .collect();
    matches.sort_by(|left, right| {
        right
            .score
            .cmp(&left.score)
            .then_with(|| left.path.cmp(&right.path))
    });
    let total_matches = matches.len();
    matches.truncate(limit);

    let query_lc = query.trim().to_lowercase();
    let matched_error_codes: Vec<ErrorCodeDoc> = error_code_catalog()
        .into_iter()
        .filter(|doc| error_matches_tokens(doc, &query_lc, &tokens))
        .take(8)
        .collect();

    SearchResponse {
        query: query.to_owned(),
        total_matches,
        matches,
        matched_error_codes,
    }
}

/// Format [`SearchResponse`] as compact human/agent-readable ranked text.
pub fn format_search_text(response: &SearchResponse) -> String {
    let mut out = String::new();
    if response.total_matches == 0 && response.matched_error_codes.is_empty() {
        let _ = writeln!(
            out,
            "No commands or error codes matched \"{}\". Run `doudou cli tree`, `doudou --help`, or `doudou cli errors`.",
            response.query
        );
        return out;
    }

    let _ = writeln!(
        out,
        "Search results for \"{}\" ({} command match(es)):\n",
        response.query, response.total_matches
    );
    for item in &response.matches {
        let write_tag = if item.two_phase_write {
            " [2-phase write]"
        } else {
            ""
        };
        let alias_tag = if item.aliases.is_empty() {
            String::new()
        } else {
            format!(" (aliases: {})", item.aliases.join(", "))
        };
        let _ = writeln!(
            out,
            "  doudou {}{}{} [{}]",
            item.path, alias_tag, write_tag, item.semantics
        );
        if let Some(zh) = &item.zh_summary {
            let _ = writeln!(out, "    {zh}");
        }
        if !item.about.is_empty() {
            let _ = writeln!(out, "    {}", item.about);
        }
        if !item.key_flags.is_empty() {
            let _ = writeln!(out, "    flags: {}", item.key_flags.join(" "));
        }
    }

    if !response.matched_error_codes.is_empty() {
        let _ = writeln!(out, "\nMatching error codes:");
        for err in &response.matched_error_codes {
            let _ = writeln!(
                out,
                "  {} [{}]: {} -> {}",
                err.code, err.category, err.description, err.recovery
            );
        }
    }

    let _ = writeln!(
        out,
        "\nNext: run `doudou cli schema <command>` or `doudou <command> -h` for full parameter contracts."
    );
    out
}

/// Build a compact grouped command tree introspected directly from `Cli::command()`.
pub fn build_tree(filter: CliTreeFilter) -> TreeResponse {
    let filter_label = filter.as_str();
    let mut groups = Vec::new();
    let mut total_commands = 0usize;

    for top in all_top_level_schemas() {
        let mut leaves = Vec::new();
        flatten_leaf_commands(&top, &mut leaves);
        let commands: Vec<TreeCommandEntry> = leaves
            .into_iter()
            .filter(|cmd| filter == CliTreeFilter::All || cmd.semantics == filter_label)
            .map(|cmd| {
                let key_flags = extract_key_flags(&cmd, 8);
                TreeCommandEntry {
                    path: cmd.path,
                    aliases: cmd.aliases,
                    semantics: cmd.semantics,
                    two_phase_write: cmd.two_phase_write,
                    about: cmd.about.unwrap_or_default(),
                    zh_summary: cmd.zh_summary,
                    key_flags,
                }
            })
            .collect();
        if !commands.is_empty() {
            total_commands += commands.len();
            let zh = top_level_module_summary_zh(&top.name);
            groups.push(TreeGroup {
                name: top.name,
                zh_summary: (!zh.is_empty()).then(|| zh.to_owned()),
                commands,
            });
        }
    }

    TreeResponse {
        schema: CLI_TREE_SCHEMA_VERSION,
        version: env!("CARGO_PKG_VERSION"),
        filter: filter_label.to_owned(),
        total_commands,
        groups,
    }
}

/// Format [`TreeResponse`] as a crisp, scannable terminal command tree.
pub fn format_tree_text(tree: &TreeResponse) -> String {
    let mut out = String::new();
    let _ = writeln!(
        out,
        "doudou v{} — Command Tree ({} commands, filter={})\n",
        tree.version, tree.total_commands, tree.filter
    );
    for group in &tree.groups {
        if let Some(zh) = &group.zh_summary {
            let _ = writeln!(out, "  {} — {zh}", group.name);
        } else {
            let _ = writeln!(out, "  {}", group.name);
        }
        for cmd in &group.commands {
            let tag = if cmd.two_phase_write {
                "2-phase write"
            } else {
                cmd.semantics.as_str()
            };
            let summary = cmd.zh_summary.as_deref().unwrap_or(cmd.about.as_str());
            let _ = writeln!(out, "    doudou {:<24} [{:<13}]  {summary}", cmd.path, tag);
            if !cmd.key_flags.is_empty() {
                let _ = writeln!(out, "      flags: {}", cmd.key_flags.join(" "));
            }
        }
        let _ = writeln!(out);
    }
    let _ = writeln!(
        out,
        "Next: run `doudou <command> -h` for grouped flags, or `doudou cli schema <command>` for full JSON contract."
    );
    out
}

/// Query or browse the complete stable error-code catalog with related command cross-references.
pub fn query_errors(query: Option<&str>, category: Option<&str>) -> ErrorCatalogResponse {
    let mut code_to_commands: BTreeMap<String, BTreeSet<String>> = BTreeMap::new();
    for top in all_top_level_schemas() {
        let mut leaves = Vec::new();
        flatten_leaf_commands(&top, &mut leaves);
        for leaf in leaves {
            for code in leaf.related_error_codes {
                code_to_commands
                    .entry(code)
                    .or_default()
                    .insert(leaf.path.clone());
            }
        }
    }

    let trimmed_query = query
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(ToOwned::to_owned);
    let trimmed_category = category
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_uppercase);
    let query_lc = trimmed_query
        .as_deref()
        .map(str::to_lowercase)
        .unwrap_or_default();
    let tokens = trimmed_query.as_deref().map(tokenize).unwrap_or_default();

    let mut categories_set = BTreeSet::new();
    let mut errors = Vec::new();
    for doc in error_code_catalog() {
        categories_set.insert(doc.category.to_owned());
        if let Some(ref cat) = trimmed_category
            && !doc.category.eq_ignore_ascii_case(cat)
        {
            continue;
        }
        if trimmed_query.is_some() && !error_matches_tokens(&doc, &query_lc, &tokens) {
            continue;
        }
        let commands = code_to_commands
            .get(doc.code)
            .map(|set| set.iter().cloned().collect())
            .unwrap_or_default();
        errors.push(ErrorCatalogEntry {
            code: doc.code,
            category: doc.category,
            description: doc.description,
            recovery: doc.recovery,
            commands,
        });
    }

    ErrorCatalogResponse {
        schema: CLI_ERRORS_SCHEMA_VERSION,
        version: env!("CARGO_PKG_VERSION"),
        query: trimmed_query,
        category: trimmed_category,
        total: errors.len(),
        categories: categories_set.into_iter().collect(),
        errors,
    }
}

/// Format [`ErrorCatalogResponse`] as a categorized terminal handbook.
pub fn format_errors_text(resp: &ErrorCatalogResponse) -> String {
    let mut out = String::new();
    if resp.errors.is_empty() {
        let _ = writeln!(
            out,
            "No error codes matched. Available categories: {}",
            resp.categories.join(", ")
        );
        return out;
    }

    let _ = writeln!(
        out,
        "doudou v{} — Error Code Handbook ({} code(s))\n",
        resp.version, resp.total
    );
    let mut by_cat: BTreeMap<&str, Vec<&ErrorCatalogEntry>> = BTreeMap::new();
    for entry in &resp.errors {
        by_cat.entry(entry.category).or_default().push(entry);
    }
    for (cat, entries) in by_cat {
        let _ = writeln!(out, "  [{cat}]");
        for entry in entries {
            let _ = writeln!(out, "    {}", entry.code);
            let _ = writeln!(out, "      说明: {}", entry.description);
            let _ = writeln!(out, "      处理: {}", entry.recovery);
            if !entry.commands.is_empty() {
                let _ = writeln!(out, "      命令: {}", entry.commands.join(", "));
            }
        }
        let _ = writeln!(out);
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn error_catalog_is_unique_covers_all_contracts_and_has_no_stale_flags() {
        let catalog = error_code_catalog();
        let mut seen = BTreeSet::new();
        for entry in &catalog {
            assert_ne!(entry.code, "");
            assert_ne!(entry.category, "");
            assert_ne!(entry.description, "");
            assert_ne!(entry.recovery, "");
            assert!(
                seen.insert(entry.code),
                "duplicate error code in catalog: {}",
                entry.code
            );
            for stale_flag in ["--mention", "--no-images", "--snapshot", "--interval"] {
                assert!(
                    !entry.description.contains(stale_flag) && !entry.recovery.contains(stale_flag),
                    "error code {} contains stale CLI flag {stale_flag}",
                    entry.code
                );
            }
        }

        for required in [
            "IDENTITY_AMBIGUOUS",
            "IDENTITY_LOOKUP_FAILED",
            "IDENTITY_RESPONSE_EMPTY",
            "IDENTITY_RESPONSE_INVALID",
            "VIDEO_COLLECT_FAILED",
            "VIDEO_RESPONSE_EMPTY",
            "VIDEO_RESPONSE_INVALID",
            "VIDEO_DETAIL_FAILED",
            "VIDEO_DETAIL_RESPONSE_INVALID",
            "COMMENT_COLLECT_FAILED",
            "COMMENT_RESPONSE_EMPTY",
            "COMMENT_RESPONSE_INVALID",
            "USER_INFO_LOOKUP_FAILED",
            "USER_INFO_RESPONSE_EMPTY",
            "USER_INFO_RESPONSE_INVALID",
            "MEDIA_URL_UNTRUSTED",
            "INVALID_COMMENT_CHECKPOINT",
            "INVALID_COMMENT_RECORD",
            "MENTION_TARGET_NOT_VISIBLE",
            "SKILL_INSTALL_FAILED",
            "BINARY_INSTALL_FAILED",
            "BINARY_LAUNCH_FAILED",
            "UNSUPPORTED_PLATFORM",
            "BINARY_DOWNLOAD_FAILED",
            "BINARY_EXTRACT_FAILED",
            "BINARY_NOT_FOUND",
            "BINARY_CHECKSUM_MISSING",
            "BINARY_CHECKSUM_MISMATCH",
        ] {
            assert!(
                seen.contains(required),
                "missing required error code {required} in catalog"
            );
        }

        for det_code in doudou_runtime::DETERMINISTIC_WRITE_ERRORS {
            assert!(
                seen.contains(det_code),
                "DETERMINISTIC_WRITE_ERRORS code `{det_code}` missing from error_code_catalog"
            );
        }

        for top in all_top_level_schemas() {
            let mut leaves = Vec::new();
            flatten_leaf_commands(&top, &mut leaves);
            for leaf in leaves {
                for code in &leaf.related_error_codes {
                    assert!(
                        seen.contains(code.as_str()),
                        "command `{}` references undocumented error code `{code}`",
                        leaf.path
                    );
                }
                if let Some(examples) = &leaf.examples {
                    for line in examples.lines() {
                        if let Some(codes_csv) = line.trim().strip_prefix("ERROR CODES:") {
                            for raw_code in codes_csv.split(',') {
                                let code = raw_code.trim();
                                if !code.is_empty() {
                                    assert!(
                                        seen.contains(code),
                                        "command `{}` after_help ERROR CODES references undocumented error code `{code}`",
                                        leaf.path
                                    );
                                }
                            }
                        }
                    }
                }
            }
        }
    }
}
