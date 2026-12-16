//! Chat feature services: conversations, message collection, send/reply/image/like plans & execution.

use std::fs;
use std::future::Future;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use chrono::{DateTime, Duration as ChronoDuration, Utc};
use doudou_cdp::{AuthPolicy, ChromeSession, EvalWorld};
use doudou_core::{
    DoudouError, Result, absolutize_path, default_local_message_window, expand_tilde,
    infer_self_uid, resolve_conversation, resolve_conversation_by_id, resolve_message,
    sha256_bytes,
};
use doudou_protocol::{
    DEFAULT_LIKE_PROPERTY_KEY, SendMessageReference, SendTextMessageParams, SetPropertyParams,
    build_reference_hint, build_send_text_message_request, build_set_property_request,
    parse_send_request, parse_send_response, parse_set_property_response, property_has_user,
};
use doudou_storage::{
    DEFAULT_PLAN_TTL_SECONDS, ReceiptKind, TerminalPlanStatus, WritePlan, complete_plan,
    confirm_plan, create_plan, load_plan, read_conversation_index, read_messages, write_receipt,
};
use serde_json::{Value, json};
use tokio::sync::Mutex as AsyncMutex;

use crate::reads::chat::{
    collect_messages, collect_messages_for_target, ensure_im_envelope_and_tickets,
    list_conversations, refresh_session_index, resolve_session_self_uid,
};

const SEND_ENDPOINT: &str = "https://imapi.douyin.com/v1/message/send";
const LIKE_ENDPOINT: &str = "https://imapi.douyin.com/v1/message/set_property";

fn plan_number(value: &Value, field: &str) -> Result<u64> {
    value
        .as_u64()
        .or_else(|| value.as_str()?.parse().ok())
        .ok_or_else(|| DoudouError::new("INVALID_PLAN", format!("Invalid {field} in chat plan.")))
}

struct ChatTarget {
    id: String,
    short_id: u64,
    kind: u64,
}

impl ChatTarget {
    fn from_plan(payload: &Value) -> Result<Self> {
        let conversation = &payload["conversation"];
        let id = value_as_string(conversation.get("conversation_id"));
        if id.trim().is_empty() {
            return Err(DoudouError::new("INVALID_PLAN", "Missing conversation ID."));
        }
        Ok(Self {
            id,
            short_id: plan_number(
                &conversation["conversation_short_id"],
                "conversation_short_id",
            )?,
            kind: conversation
                .get("conversation_type")
                .filter(|v| !v.is_null())
                .map_or(Ok(1), |v| plan_number(v, "conversation_type"))?,
        })
    }

    async fn envelope_and_ticket(&self, session: &mut ChromeSession) -> Result<(Vec<u8>, String)> {
        let (envelope, mut tickets) = ensure_im_envelope_and_tickets(session).await?;
        let ticket = tickets
            .remove(&self.id)
            .filter(|s| !s.trim().is_empty())
            .ok_or_else(|| {
                DoudouError::new(
                    "CONVERSATION_TICKET_MISSING",
                    "No live ticket was found for the confirmed conversation.",
                )
            })?;
        session.ensure_authenticated(AuthPolicy::FailFast).await?;
        Ok((envelope, ticket))
    }
}

fn client_message_id() -> String {
    let mut bytes = rand::random::<[u8; 16]>();
    bytes[6] = (bytes[6] & 0x0f) | 0x40;
    bytes[8] = (bytes[8] & 0x3f) | 0x80;
    let uuid = u128::from_be_bytes(bytes);
    format!(
        "{:08x}-{:04x}-{:04x}-{:04x}-{:012x}",
        uuid >> 96,
        (uuid >> 80) as u16,
        (uuid >> 64) as u16,
        (uuid >> 48) as u16,
        uuid & 0xffff_ffff_ffff
    )
}

fn reply_reference(reply: &Value) -> Result<SendMessageReference> {
    let text = reply["text"].as_str().unwrap_or_default();
    let kind = reply
        .get("message_type")
        .filter(|v| !v.is_null())
        .map_or(Ok(7), |v| plan_number(v, "reply.message_type"))?;
    let content = match &reply["content"] {
        Value::String(raw) => raw.clone(),
        Value::Null => json!({"text": text}).to_string(),
        value => value.to_string(),
    };
    Ok(SendMessageReference {
        referenced_message_id: plan_number(&reply["message_id"], "reply.message_id")?,
        hint: build_reference_hint(
            text,
            &content,
            kind,
            &value_as_string(reply.pointer("/sender/uid")),
            reply
                .pointer("/sender/sec_uid")
                .and_then(Value::as_str)
                .unwrap_or_default(),
            reply
                .pointer("/sender/nickname")
                .and_then(Value::as_str)
                .unwrap_or_default(),
        ),
        ref_message_type: kind,
        referenced_message_status: 0,
    })
}

fn check_write_response(http_status: u16, parsed: &Value, business_field: &str) -> Result<()> {
    if ["/gateway/decision", "/gateway/data/decision"]
        .iter()
        .any(|path| {
            parsed
                .pointer(path)
                .and_then(Value::as_str)
                .is_some_and(|s| s.eq_ignore_ascii_case("KICK"))
        })
    {
        return Err(DoudouError::new(
            "WRITE_VERIFICATION_REQUIRED",
            "The write reached an account verification gateway.",
        )
        .with_details(json!({"gateway_decision": "KICK"})));
    }
    if http_status != 200
        || !parsed["gateway"].is_null()
        || parsed["protobuf_status"].as_i64() != Some(0)
        || parsed[business_field].as_u64() != Some(0)
    {
        return Err(DoudouError::new("WRITE_RESULT_UNKNOWN", "The server did not confirm the chat write.")
            .with_details(json!({"http_status": http_status, "protobuf_status": parsed["protobuf_status"], business_field: parsed[business_field]})));
    }
    Ok(())
}

fn send_receipt(
    plan_id: &str,
    client_id: &str,
    req: &[u8],
    http_status: u16,
    resp: &[u8],
    dom_operations: u32,
) -> Result<Value> {
    let parsed = parse_send_response(resp)?;
    check_write_response(http_status, &parsed, "business_status")?;
    let echo = parsed["client_message_id"].as_str();
    if !parsed["server_message_id"]
        .as_str()
        .is_some_and(|s| !s.is_empty() && s != "0")
        || echo.is_some_and(|s| s != client_id)
        || (dom_operations > 0 && echo.is_none())
    {
        return Err(DoudouError::new(
            "WRITE_RESULT_UNKNOWN",
            "The send acknowledgement did not identify the confirmed message.",
        ));
    }
    Ok(json!({
        "status": "sent", "plan_id": plan_id, "dom_operations": dom_operations, "protocol_direct": dom_operations == 0,
        "verification": {
            "passed": true, "server_message_id": parsed["server_message_id"], "client_message_id": client_id,
            "protobuf_status": parsed["protobuf_status"], "business_status": parsed["business_status"],
            "request_sha256": sha256_bytes(req), "response_sha256": sha256_bytes(resp)
        }
    }))
}

async fn send_text(
    session: &mut ChromeSession,
    plan_id: &str,
    payload: &Value,
    target: &ChatTarget,
) -> Result<Value> {
    let text = payload["text"]
        .as_str()
        .filter(|text| !text.trim().is_empty())
        .ok_or_else(|| DoudouError::new("INVALID_PLAN", "Missing text in send plan."))?;
    let reference = match &payload["reply"] {
        Value::Object(_) => Some(reply_reference(&payload["reply"])?),
        Value::Null if payload["mode"] != "reply" => None,
        _ => {
            return Err(DoudouError::new(
                "INVALID_PLAN",
                "Missing or invalid reply target.",
            ));
        }
    };
    let (envelope, ticket) = target.envelope_and_ticket(session).await?;
    let client_id = client_message_id();
    let params = SendTextMessageParams {
        conversation_id: &target.id,
        conversation_type: target.kind,
        conversation_short_id: target.short_id,
        text,
        ticket: &ticket,
        client_message_id: &client_id,
        reference,
    };
    let req = build_send_text_message_request(&envelope, &params, None)?;
    let (status, resp) = session
        .post_protobuf_once(SEND_ENDPOINT, &req)
        .await
        .map_err(DoudouError::mark_write_started)?;
    send_receipt(plan_id, &client_id, &req, status, &resp, 0)
        .map_err(DoudouError::mark_write_started)
}

// The web composer hides its native file input on some Chrome builds. Bind it only
// after the selected row matches the confirmed conversation.
const IMAGE_ROW: &str = r#"((id, name, duplicate) => () => {
        const matches = [...document.querySelectorAll('[data-e2e="conversation-item"]')].filter(row => {
            const attrs = ['data-conversation-id', 'data-conv-id', 'data-session-id'];
            const ids = [row, ...row.querySelectorAll('[data-conversation-id],[data-conv-id],[data-session-id]')]
                .flatMap(node => attrs.map(attr => node.getAttribute(attr))).filter(Boolean);
            if (ids.length) return ids.includes(id);
            const rowId = row.getAttribute('data-id') || row.id;
            if (rowId) return rowId === id;
            return !duplicate && name && row.innerText.split('\n').some(line => line.trim() === name);
        });
        return matches.length === 1 ? matches[0] : null;
})"#;

const PREPARE_IMAGE_UPLOAD: &str = r#"(async (findRow, clicked) => {
    const until = Date.now() + 15000;
    let reset = false;
    while (Date.now() < until) {
        const row = findRow();
        if (row?.className.includes('conversationConversationItemcurConversation')) {
            if (document.querySelector('[role="dialog"] .MsgInputSendFileModalbox')) return null;
            const inputs = document.querySelectorAll('[data-e2e="msg-input"] input[type=file]:not(:disabled)');
            if (inputs.length === 1) return { clicked, onlyFileInput: document.querySelectorAll('input[type=file]').length === 1 };
        } else if (row && !clicked) {
            row.scrollIntoView({block: 'nearest'});
            row.click();
            clicked = true;
        } else if (!row && !clicked) {
            let list = document.querySelector('[data-e2e="conversation-item"]')?.parentElement;
            while (list && list !== document.body && list.scrollHeight <= list.clientHeight + 1) list = list.parentElement;
            if (list && list !== document.body) {
                list.scrollTop = reset ? list.scrollTop + Math.max(100, list.clientHeight * 0.8) : 0;
                reset = true;
            }
        }
        await new Promise(resolve => setTimeout(resolve, 100));
    }
    return null;
})"#;

const CONFIRM_IMAGE_PREVIEW: &str = r#"(filename => {
    const dialogs = document.querySelectorAll('[role="dialog"]:has(.MsgInputSendFileModalbox img)');
    if (dialogs.length !== 1 || !dialogs[0].innerText.split('\n').some(line => line.trim() === filename)) return false;
    const buttons = dialogs[0].querySelectorAll('button.MsgInputSendFileModalbtnSure:not(:disabled)');
    if (buttons.length !== 1 || !buttons[0].getClientRects().length) return false;
    buttons[0].click();
    return true;
})"#;

async fn send_image(
    session: &mut ChromeSession,
    plan_id: &str,
    payload: &Value,
    target: &ChatTarget,
) -> Result<Value> {
    let path = Path::new(payload["image_path"].as_str().unwrap_or_default());
    if !path.is_file() {
        return Err(DoudouError::new(
            "IMAGE_NOT_FOUND",
            "The confirmed image file is missing.",
        ));
    }
    let bytes = fs::read(path).map_err(|e| {
        DoudouError::new(
            "IO_ERROR",
            format!("Could not read the confirmed image: {e}"),
        )
    })?;
    if payload.pointer("/image/sha256").and_then(Value::as_str)
        != Some(sha256_bytes(&bytes).as_str())
    {
        return Err(DoudouError::new(
            "PLAN_DRIFTED",
            "The confirmed image file has changed.",
        ));
    }
    session.navigate_douyin("/chat").await?;
    session.ensure_authenticated(AuthPolicy::FailFast).await?;
    upload_image(session, plan_id, payload, target, path).await
}

async fn upload_image(
    session: &mut ChromeSession,
    plan_id: &str,
    payload: &Value,
    target: &ChatTarget,
    path: &Path,
) -> Result<Value> {
    let page = session.ensure_page().await?;
    let name = &payload["conversation"]["display_name"];
    let duplicate = payload["conversation"]["display_name_duplicate_count"]
        .as_u64()
        .is_some_and(|count| count > 1);
    let find_row = format!("{IMAGE_ROW}({}, {name}, {duplicate})", json!(target.id));
    let mut clicked = false;
    for node in session
        .ax_tree()
        .await?
        .iter()
        .filter(|n| !n.disabled && !n.ignored && Some(n.name.as_str()) == name.as_str())
        .filter_map(|n| n.backend_dom_node_id)
    {
        if let Ok(Some((x, y))) = page.content_quad_center(node).await {
            let hit = format!(
                "(row => !!row && !row.className.includes('conversationConversationItemcurConversation') && row.contains(document.elementFromPoint({x}, {y})))({find_row}())"
            );
            if page.eval_json(&hit, EvalWorld::Isolated).await? == true {
                session.click_ax_node(node).await?;
                clicked = true;
                break;
            }
        }
    }
    let script = format!("{PREPARE_IMAGE_UPLOAD}({find_row}, {clicked})");
    let prepared = page.eval_json(&script, EvalWorld::Isolated).await?;
    let only_input = prepared["onlyFileInput"].as_bool().ok_or_else(|| {
        DoudouError::new(
            "PAGE_ADAPTER_DRIFTED",
            "Could not select the confirmed conversation and its image input.",
        )
    })?;
    let nodes = session.ax_tree().await?;
    let mut inputs = nodes
        .iter()
        .filter(|n| {
            !n.ignored
                && !n.disabled
                && n.role == "button"
                && matches!(n.name.as_str(), "选择文件" | "Choose File" | "Choose Files")
        })
        .filter_map(|n| n.backend_dom_node_id);
    let node = inputs
        .next()
        .filter(|_| only_input && inputs.next().is_none());
    let capture = page
        .enable_network_capture(vec![SEND_ENDPOINT.to_owned()])
        .await?;
    let is_send = |ex: &doudou_cdp::CapturedNetworkExchange| {
        ex.method.eq_ignore_ascii_case("POST") && ex.url.split('?').next() == Some(SEND_ENDPOINT)
    };
    let previous: std::collections::HashSet<_> = capture
        .collect_map(|ex| is_send(ex).then(|| ex.request_id.clone()))
        .into_iter()
        .collect();
    let files = [path.to_path_buf()];
    let filename = json!(
        path.file_name()
            .and_then(|n| n.to_str())
            .unwrap_or_default()
    );
    let preview = format!("{CONFIRM_IMAGE_PREVIEW}({filename})");
    async {
        if let Some(id) = node {
            page.set_file_input_files_by_backend_node(id, &files)
                .await?;
        } else {
            page.set_file_input_files(
                r#"[data-e2e="msg-input"] input[type=file]:not(:disabled)"#,
                &files,
            )
            .await?;
        }
        let deadline = tokio::time::Instant::now() + Duration::from_secs(30);
        let mut clicked = false;
        while tokio::time::Instant::now() < deadline {
            let exchanges =
                capture.filter_cloned(|ex| is_send(ex) && !previous.contains(&ex.request_id));
            match exchanges.as_slice() {
                [] if !clicked => {
                    clicked = page.eval_json(&preview, EvalWorld::Isolated).await? == true;
                }
                [ex] => {
                    if let (Some(req), Some(resp), Some(status)) =
                        (&ex.request_body, &ex.response_body, ex.status)
                    {
                        return send_receipt(
                            plan_id,
                            &image_client_id(req, target)?,
                            req,
                            status,
                            resp,
                            1 + u32::from(prepared["clicked"] == true) + u32::from(clicked),
                        );
                    }
                }
                [] => {}
                _ => break,
            }
            capture.wait_change(Duration::from_millis(150)).await;
        }
        Err(DoudouError::new(
            "WRITE_RESULT_UNKNOWN",
            "Could not verify one image send receipt.",
        ))
    }
    .await
    .map_err(DoudouError::mark_write_started)
}

fn image_client_id(req: &[u8], target: &ChatTarget) -> Result<String> {
    let sent = parse_send_request(req)?;
    let resource = &sent["content"]["resource_url"];
    if sent["conversation_id"] != target.id
        || plan_number(&sent["conversation_short_id"], "conversation_short_id").ok()
            != Some(target.short_id)
        || sent["conversation_type"] != target.kind
        || sent["message_type"] != 27
        || sent["content"]["aweType"] != 2702
        || !sent["referenced_message_id"].is_null()
        || !["oid", "skey"]
            .iter()
            .all(|k| resource[k].as_str().is_some_and(|s| !s.is_empty()))
    {
        return Err(DoudouError::new(
            "WRITE_RESULT_UNKNOWN",
            "The image request did not match the confirmed plan.",
        ));
    }
    sent["client_message_id"]
        .as_str()
        .filter(|s| !s.is_empty())
        .map(str::to_owned)
        .ok_or_else(|| {
            DoudouError::new(
                "WRITE_RESULT_UNKNOWN",
                "The image request has no client message ID.",
            )
        })
}

/// RAII drop guard ensuring an [`doudou_storage::PlanStatus::Executing`] plan is transitioned
/// to [`TerminalPlanStatus::Unknown`] if the enclosing async future is cancelled/dropped mid-flight.
#[derive(Debug)]
pub struct PlanExecutionGuard {
    home: PathBuf,
    data_root: PathBuf,
    profile: String,
    plan_id: String,
    active: bool,
}

impl PlanExecutionGuard {
    /// Activate the guard for a plan that has just been confirmed into `Executing`.
    pub fn new(home: &Path, data_root: &Path, profile: &str, plan_id: &str) -> Self {
        Self {
            home: home.to_path_buf(),
            data_root: data_root.to_path_buf(),
            profile: profile.to_owned(),
            plan_id: plan_id.to_owned(),
            active: true,
        }
    }

    /// Disarm the guard after explicitly completing the plan.
    pub fn defuse(&mut self) {
        self.active = false;
    }
}

impl Drop for PlanExecutionGuard {
    fn drop(&mut self) {
        if self.active {
            let _ = complete_plan(
                &self.home,
                &self.data_root,
                &self.profile,
                &self.plan_id,
                TerminalPlanStatus::Unknown,
                None,
            );
        }
    }
}

fn value_as_string(value: Option<&Value>) -> String {
    match value {
        Some(Value::String(s)) => s.clone(),
        Some(Value::Number(n)) => n.to_string(),
        Some(Value::Bool(b)) => b.to_string(),
        _ => String::new(),
    }
}

/// Verify that a sent message appears with matching ID, type, text, and reference in protocol read-back.
pub fn verify_send_readback(payload: &Value, result: &Value, messages: &[Value]) -> Value {
    let server_id = value_as_string(result.pointer("/verification/server_message_id"));
    let matches: Vec<&Value> = messages
        .iter()
        .filter(|item| value_as_string(item.get("message_id")) == server_id)
        .collect();
    let message = (matches.len() == 1).then(|| matches[0]);
    let mode = payload
        .get("mode")
        .and_then(Value::as_str)
        .unwrap_or("text");
    let expected_type: u64 = if mode == "image" { 27 } else { 7 };

    let text_match = message.is_some_and(|msg| {
        if mode == "image" {
            return true;
        }
        let actual_norm = msg
            .get("text")
            .and_then(Value::as_str)
            .unwrap_or("")
            .replace("\r\n", "\n");
        let expected_norm = payload
            .get("text")
            .and_then(Value::as_str)
            .unwrap_or("")
            .replace("\r\n", "\n");
        actual_norm.contains(&expected_norm)
            || actual_norm.contains(expected_norm.trim_end_matches('\n'))
    });
    let reply_obj = payload.get("reply").filter(|v| !v.is_null());
    let reference_match = message.is_some_and(|msg| match reply_obj {
        None => {
            let actual_ref = value_as_string(msg.get("reply_to_message_id"));
            actual_ref.is_empty() || actual_ref == "0"
        }
        Some(reply) => {
            value_as_string(msg.get("reply_to_message_id"))
                == value_as_string(reply.get("message_id"))
        }
    });
    let msg_type_match = message
        .is_some_and(|msg| msg.get("message_type").and_then(Value::as_u64) == Some(expected_type));
    let conv_match = message.is_some_and(|msg| {
        value_as_string(msg.get("conversation_id"))
            == value_as_string(payload.pointer("/conversation/conversation_id"))
    });
    let passed = !server_id.is_empty()
        && matches.len() == 1
        && conv_match
        && msg_type_match
        && text_match
        && reference_match;

    json!({
        "passed": passed,
        "server_message_id": server_id,
        "matches": matches.len(),
        "message_type_match": msg_type_match,
        "text_match": text_match,
        "reference_match": reference_match,
    })
}

/// Verify that a liked chat message shows `self_uid` in its protocol `property_list`.
pub fn verify_like_readback(payload: &Value, messages: &[Value]) -> Value {
    let message_id = value_as_string(payload.pointer("/message/message_id"));
    let self_uid = value_as_string(payload.get("self_uid"));
    let matches: Vec<&Value> = messages
        .iter()
        .filter(|item| value_as_string(item.get("message_id")) == message_id)
        .collect();
    let liked = matches.len() == 1
        && matches[0]
            .get("property_list")
            .is_some_and(|props| property_has_user(Some(props), &self_uid));
    json!({
        "passed": liked,
        "message_id": message_id,
        "matches": matches.len(),
        "self_uid": self_uid,
        "user_liked": liked,
    })
}

#[allow(clippy::too_many_arguments)]
pub(crate) async fn collect_readback_for_message(
    session: &Arc<AsyncMutex<ChromeSession>>,
    home: &Path,
    data_root: &Path,
    profile: &str,
    conversation: &Value,
    since_ms: Option<i64>,
    target_message_id: Option<&str>,
    target_index: Option<u64>,
) -> Result<(Value, Vec<Value>)> {
    let now = Utc::now();
    let lower = match since_ms {
        Some(ms) if ms > 0 => DateTime::from_timestamp_millis(ms).map_or_else(
            || now - ChronoDuration::minutes(10),
            |dt| dt - ChronoDuration::minutes(1),
        ),
        _ => now - ChronoDuration::minutes(10),
    };
    let upper = now + ChronoDuration::minutes(2);
    let lower_rfc3339 = lower.to_rfc3339();
    let upper_rfc3339 = upper.to_rfc3339();
    let conv_id = value_as_string(conversation.get("conversation_id"));
    let target_mid = target_message_id.map(str::trim).filter(|s| !s.is_empty());

    let run = {
        let mut guard = session.lock().await;
        if let (Some(mid), Some(idx)) = (target_mid, target_index.filter(|v| *v > 0)) {
            let anchored = collect_messages_for_target(
                &mut guard,
                home,
                data_root,
                profile,
                &conv_id,
                Some(&lower_rfc3339),
                Some(&upper_rfc3339),
                3,
                false,
                Some(mid),
                Some(idx.saturating_add(1)),
            )
            .await;
            match anchored {
                Ok(run)
                    if run
                        .get("target_message_found")
                        .and_then(Value::as_bool)
                        .unwrap_or(false) =>
                {
                    run
                }
                _ => {
                    collect_messages_for_target(
                        &mut guard,
                        home,
                        data_root,
                        profile,
                        &conv_id,
                        Some(&lower_rfc3339),
                        Some(&upper_rfc3339),
                        100,
                        false,
                        Some(mid),
                        None,
                    )
                    .await?
                }
            }
        } else {
            let max_pages = if target_mid.is_some() { 100 } else { 10 };
            collect_messages_for_target(
                &mut guard,
                home,
                data_root,
                profile,
                &conv_id,
                Some(&lower_rfc3339),
                Some(&upper_rfc3339),
                max_pages,
                false,
                target_mid,
                None,
            )
            .await?
        }
    };
    if target_mid.is_some()
        && !run
            .get("target_message_found")
            .and_then(Value::as_bool)
            .unwrap_or(false)
    {
        return Ok((run, Vec::new()));
    }
    let stored = read_messages(home, data_root, profile, conversation)?;
    Ok((run, stored))
}

/// List conversations filtered by `kind` (`all|direct|group`) and `inbox` (`all|established|request`).
pub async fn conversations(
    session: &Arc<AsyncMutex<ChromeSession>>,
    home: &Path,
    data_root: &Path,
    profile: &str,
    force: bool,
    kind: &str,
    inbox: &str,
) -> Result<Value> {
    let mut guard = session.lock().await;
    list_conversations(&mut guard, home, data_root, profile, force, kind, inbox).await
}

/// Collect messages for `params["target"]`, defaulting to the local-midnight-to-now window.
pub async fn collect(
    session: &Arc<AsyncMutex<ChromeSession>>,
    home: &Path,
    data_root: &Path,
    profile: &str,
    params: &Value,
) -> Result<Value> {
    let target = params
        .get("target")
        .and_then(Value::as_str)
        .ok_or_else(|| DoudouError::new("INVALID_PARAMS", "Missing target conversation."))?;
    let mut from_time = params
        .get("from")
        .and_then(Value::as_str)
        .map(ToOwned::to_owned);
    let mut to_time = params
        .get("to")
        .and_then(Value::as_str)
        .map(ToOwned::to_owned);
    if from_time.is_none() && to_time.is_none() {
        let (start, end) = default_local_message_window();
        from_time = Some(start);
        to_time = Some(end);
    }
    let max_pages = params
        .get("max_pages")
        .and_then(Value::as_u64)
        .map_or(100, |v| v as usize);
    let download_images = !params
        .get("skip_images")
        .and_then(Value::as_bool)
        .unwrap_or(false);

    let mut result = {
        let mut guard = session.lock().await;
        collect_messages(
            &mut guard,
            home,
            data_root,
            profile,
            target,
            from_time.as_deref(),
            to_time.as_deref(),
            max_pages,
            download_images,
        )
        .await?
    };
    if let Some(obj) = result.as_object_mut() {
        obj.insert(
            "requested_window".to_owned(),
            json!({ "from": from_time, "to": to_time }),
        );
    }
    Ok(result)
}

pub(crate) fn annotate_display_name_duplicates(
    conversation: &mut Value,
    all_conversations: &[Value],
) {
    let display_name = conversation
        .get("display_name")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty());
    let Some(display_name) = display_name else {
        return;
    };
    let count = all_conversations
        .iter()
        .filter(|item| {
            item.get("display_name")
                .and_then(Value::as_str)
                .map(str::trim)
                == Some(display_name)
        })
        .count();
    if count > 0
        && let Some(obj) = conversation.as_object_mut()
    {
        obj.insert("display_name_duplicate_count".to_owned(), json!(count));
    }
}

/// Create a confirmation-required write plan for sending a chat text, reply, or image message.
pub async fn plan_send(
    session: &Arc<AsyncMutex<ChromeSession>>,
    home: &Path,
    data_root: &Path,
    profile: &str,
    params: &Value,
) -> Result<Value> {
    if params
        .get("at")
        .is_some_and(|v| !v.is_null() && v.as_array().is_none_or(|a| !a.is_empty()))
    {
        return Err(DoudouError::new(
            "MENTION_UNSUPPORTED",
            "Group mentions are not supported.",
        ));
    }
    let refreshed = {
        let mut guard = session.lock().await;
        refresh_session_index(&mut guard, home, data_root, profile, false).await?
    };
    let convs = refreshed
        .pointer("/index/conversations")
        .and_then(Value::as_array)
        .map_or(&[][..], Vec::as_slice);
    let target = params
        .get("target")
        .and_then(Value::as_str)
        .ok_or_else(|| DoudouError::new("INVALID_PARAMS", "Missing target conversation."))?;
    let target_by_id = params
        .get("target_by_id")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let mut conversation = if target_by_id {
        resolve_conversation_by_id(convs, target)?
    } else {
        resolve_conversation(convs, target)?
    };
    annotate_display_name_duplicates(&mut conversation, convs);
    plan_send_for_conversation(home, data_root, profile, &conversation, params)
}

/// Create a send plan given an already-resolved `conversation` record (useful for direct testing).
pub fn plan_send_for_conversation(
    home: &Path,
    data_root: &Path,
    profile: &str,
    conversation: &Value,
    params: &Value,
) -> Result<Value> {
    if conversation.get("inbox").and_then(Value::as_str) == Some("request") {
        return Err(DoudouError::new(
            "STRANGER_WRITE_UNSUPPORTED",
            "Message requests are read-only and cannot be used for send plans.",
        ));
    }
    let text = params
        .get("text")
        .and_then(Value::as_str)
        .filter(|s| !s.trim().is_empty());
    let image = params
        .get("image")
        .and_then(Value::as_str)
        .filter(|s| !s.trim().is_empty());
    if text.is_some() == image.is_some() {
        return Err(DoudouError::new(
            "SEND_PAYLOAD_INVALID",
            "Exactly one of text or image is required.",
        ));
    }

    let mut payload = json!({
        "conversation": conversation,
        "mode": if image.is_some() { "image" } else { "text" },
    });

    if let Some(image_raw) = image {
        if params
            .get("reply")
            .and_then(Value::as_str)
            .is_some_and(|s| !s.trim().is_empty())
        {
            return Err(DoudouError::new(
                "IMAGE_REPLY_UNSUPPORTED",
                "Replying with an image is not supported; send a text reply or send the image without --reply.",
            ));
        }
        let source = absolutize_path(&expand_tilde(Path::new(image_raw)));
        if !source.is_file() {
            return Err(
                DoudouError::new("IMAGE_NOT_FOUND", "The image file does not exist.")
                    .with_details(json!({ "path": source.display().to_string() })),
            );
        }
        let bytes = fs::read(&source).map_err(|err| {
            DoudouError::new(
                "IO_ERROR",
                format!("Failed reading image {}: {err}", source.display()),
            )
        })?;
        let name = source
            .file_name()
            .and_then(|n| n.to_str())
            .unwrap_or("image");
        if let Some(obj) = payload.as_object_mut() {
            obj.insert("image_path".to_owned(), json!(source.display().to_string()));
            obj.insert(
                "image".to_owned(),
                json!({
                    "name": name,
                    "bytes": bytes.len(),
                    "sha256": sha256_bytes(&bytes),
                }),
            );
        }
    } else if let Some(text_str) = text {
        if let Some(obj) = payload.as_object_mut() {
            obj.insert("text".to_owned(), json!(text_str));
        }
        if let Some(reply_query) = params
            .get("reply")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
        {
            let messages = read_messages(home, data_root, profile, conversation)?;
            let target_msg = resolve_message(&messages, reply_query)?;
            if let Some(obj) = payload.as_object_mut() {
                obj.insert(
                    "reply".to_owned(),
                    json!({
                        "message_id": target_msg.get("message_id").cloned().unwrap_or(Value::Null),
                        "text": target_msg["text"],
                        "message_type": target_msg["message_type"],
                        "content": target_msg["content"],
                        "sender": target_msg.get("sender").cloned().unwrap_or(Value::Null),
                    }),
                );
                obj.insert("mode".to_owned(), json!("reply"));
            }
        }
    }

    let plan = create_plan(
        home,
        data_root,
        profile,
        "chat.send",
        payload,
        DEFAULT_PLAN_TTL_SECONDS,
    )?;
    Ok(json!({
        "status": "confirmation_required",
        "plan": plan,
    }))
}

/// Execute a confirmed `chat.send` plan with an injectable send+readback runner.
///
/// Enforces the strict single-use `confirm_plan -> Executing -> complete_plan(Sent|Failed|Unknown)`
/// invariant with a [`PlanExecutionGuard`] so cancellation or mid-flight crash never allows replay.
pub async fn execute_send_with<F, Fut>(
    home: &Path,
    data_root: &Path,
    profile: &str,
    plan_id: &str,
    runner: F,
) -> Result<Value>
where
    F: FnOnce(WritePlan) -> Fut,
    Fut: Future<Output = Result<Value>>,
{
    execute_chat_plan(
        home,
        data_root,
        profile,
        plan_id,
        "chat.send",
        ReceiptKind::Send,
        runner,
    )
    .await
}

async fn execute_chat_plan<F, Fut>(
    home: &Path,
    data_root: &Path,
    profile: &str,
    plan_id: &str,
    operation: &str,
    receipt_kind: ReceiptKind,
    runner: F,
) -> Result<Value>
where
    F: FnOnce(WritePlan) -> Fut,
    Fut: Future<Output = Result<Value>>,
{
    let stored = load_plan(home, data_root, profile, plan_id, Some(operation))?;
    if operation == "chat.send"
        && stored
            .payload
            .get("mention")
            .is_some_and(|v| !v.is_null() && v.as_bool() != Some(false))
    {
        return Err(DoudouError::new(
            "MENTION_UNSUPPORTED",
            "This stored plan uses a group mention and can no longer be executed.",
        ));
    }
    let confirmed = confirm_plan(
        home,
        data_root,
        profile,
        plan_id,
        operation,
        &stored.payload,
    )?;
    let mut guard = PlanExecutionGuard::new(home, data_root, profile, &confirmed.plan_id);

    match runner(confirmed.clone()).await {
        Ok(mut result) => {
            let mark_if_dispatched = |err: DoudouError| {
                if result["status"] == "already_liked" {
                    err
                } else {
                    err.mark_write_started()
                }
            };
            let mut receipt_record = result.as_object().cloned().unwrap_or_default();
            receipt_record.insert("plan_id".to_owned(), json!(confirmed.plan_id));
            let files = write_receipt(
                home,
                data_root,
                profile,
                "chat",
                operation,
                &Value::Object(receipt_record),
                receipt_kind,
            )
            .map_err(mark_if_dispatched)?;
            let receipt_rel = files.get("receipt").and_then(Value::as_str);
            let _ = complete_plan(
                home,
                data_root,
                profile,
                &confirmed.plan_id,
                TerminalPlanStatus::Sent,
                receipt_rel,
            )
            .map_err(mark_if_dispatched)?;
            guard.defuse();
            if let Some(obj) = result.as_object_mut() {
                obj.insert("files".to_owned(), files);
            }
            Ok(result)
        }
        Err(err) => {
            let terminal = if err.is_write_started() {
                TerminalPlanStatus::Unknown
            } else {
                TerminalPlanStatus::Failed
            };
            let _ = complete_plan(home, data_root, profile, &confirmed.plan_id, terminal, None);
            guard.defuse();
            Err(err)
        }
    }
}

pub(crate) async fn run_send_readback<ReadbackFut>(
    plan_id: Option<&str>,
    payload: &Value,
    mut result: Value,
    readback_fut: ReadbackFut,
) -> Result<Value>
where
    ReadbackFut: Future<Output = Result<(Value, Vec<Value>)>>,
{
    let (read_run, messages) = readback_fut
        .await
        .map_err(DoudouError::mark_write_started)?;
    let mut readback = verify_send_readback(payload, &result, &messages);
    if let Some(rb_obj) = readback.as_object_mut() {
        rb_obj.insert(
            "collect_run_id".to_owned(),
            read_run.get("run_id").cloned().unwrap_or(Value::Null),
        );
    }
    let passed = readback
        .get("passed")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    if let Some(obj) = result.as_object_mut() {
        let ver = obj
            .entry("verification".to_owned())
            .or_insert_with(|| json!({}));
        if let Some(ver_obj) = ver.as_object_mut() {
            ver_obj.insert("protocol_recheck".to_owned(), readback.clone());
        }
    }
    if !passed {
        let mut details = serde_json::Map::new();
        if let Some(pid) = plan_id {
            details.insert("plan_id".to_owned(), json!(pid));
        }
        details.insert("write_started".to_owned(), json!(true));
        details.insert("protocol_recheck".to_owned(), readback);
        return Err(DoudouError::new(
            "WRITE_RESULT_UNKNOWN",
            "The page send succeeded but protocol read-back did not confirm it.",
        )
        .with_details(Value::Object(details)));
    }
    Ok(result)
}

/// Execute a confirmed `chat.send` write plan with injectable send and protocol read-back hooks.
pub async fn execute_send_with_readback<SendFn, SendFut, ReadbackFn, ReadbackFut>(
    home: &Path,
    data_root: &Path,
    profile: &str,
    plan_id: &str,
    send_fn: SendFn,
    readback_fn: ReadbackFn,
) -> Result<Value>
where
    SendFn: FnOnce(WritePlan) -> SendFut,
    SendFut: Future<Output = Result<Value>>,
    ReadbackFn: FnOnce(WritePlan) -> ReadbackFut,
    ReadbackFut: Future<Output = Result<(Value, Vec<Value>)>>,
{
    execute_send_with(home, data_root, profile, plan_id, move |plan| async move {
        let result = send_fn(plan.clone()).await?;
        let plan_id = plan.plan_id.clone();
        let payload = plan.payload.clone();
        run_send_readback(Some(&plan_id), &payload, result, readback_fn(plan)).await
    })
    .await
}

pub(super) async fn send_and_read_back(
    session: &Arc<AsyncMutex<ChromeSession>>,
    home: &Path,
    data_root: &Path,
    profile: &str,
    plan_id: &str,
    payload: &Value,
) -> Result<Value> {
    let target = ChatTarget::from_plan(payload)?;
    let result = {
        let mut guard = session.lock().await;
        match payload["mode"].as_str().unwrap_or("text") {
            "text" | "reply" => send_text(&mut guard, plan_id, payload, &target).await?,
            "image" => send_image(&mut guard, plan_id, payload, &target).await?,
            _ => return Err(DoudouError::new("INVALID_PLAN", "Unknown chat send mode.")),
        }
    };
    let message_id = value_as_string(result.pointer("/verification/server_message_id"));
    run_send_readback(
        Some(plan_id),
        payload,
        result,
        collect_readback_for_message(
            session,
            home,
            data_root,
            profile,
            &payload["conversation"],
            None,
            Some(&message_id),
            None,
        ),
    )
    .await
}

/// Execute a confirmed chat send and verify the server message against a separate read.
pub async fn execute_send(
    session: &Arc<AsyncMutex<ChromeSession>>,
    home: &Path,
    data_root: &Path,
    profile: &str,
    params: &Value,
) -> Result<Value> {
    let plan_id = params
        .get("plan_id")
        .and_then(Value::as_str)
        .ok_or_else(|| DoudouError::new("PLAN_NOT_FOUND", "Missing plan_id."))?;
    execute_send_with(home, data_root, profile, plan_id, |plan| async move {
        send_and_read_back(
            session,
            home,
            data_root,
            profile,
            &plan.plan_id,
            &plan.payload,
        )
        .await
    })
    .await
}

/// Create a confirmation-required write plan for liking a collected chat message.
pub async fn plan_like(
    session: &Arc<AsyncMutex<ChromeSession>>,
    home: &Path,
    data_root: &Path,
    profile: &str,
    params: &Value,
) -> Result<Value> {
    let (refreshed, session_self_uid) = {
        let mut guard = session.lock().await;
        let refreshed = refresh_session_index(&mut guard, home, data_root, profile, false).await?;
        let self_uid = resolve_session_self_uid(&mut guard).await;
        (refreshed, self_uid)
    };
    let convs = refreshed
        .pointer("/index/conversations")
        .and_then(Value::as_array)
        .map_or(&[][..], Vec::as_slice);
    let target = params
        .get("target")
        .and_then(Value::as_str)
        .ok_or_else(|| DoudouError::new("INVALID_PARAMS", "Missing target conversation."))?;
    let target_by_id = params
        .get("target_by_id")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let conversation = if target_by_id {
        resolve_conversation_by_id(convs, target)?
    } else {
        resolve_conversation(convs, target)?
    };
    let mut effective_params = params.clone();
    let has_explicit_self_uid = effective_params
        .get("self_uid")
        .and_then(Value::as_str)
        .map(str::trim)
        .is_some_and(|s| !s.is_empty() && s != "0");
    if !has_explicit_self_uid
        && let Some(uid) = session_self_uid
        && let Some(obj) = effective_params.as_object_mut()
    {
        obj.insert("self_uid".to_owned(), json!(uid));
    }
    plan_like_for_conversation(
        home,
        data_root,
        profile,
        convs,
        &conversation,
        &effective_params,
    )
}

/// Create a message-like plan given an already-resolved conversation index and target conversation.
pub fn plan_like_for_conversation(
    home: &Path,
    data_root: &Path,
    profile: &str,
    all_conversations: &[Value],
    conversation: &Value,
    params: &Value,
) -> Result<Value> {
    if conversation.get("inbox").and_then(Value::as_str) == Some("request") {
        return Err(DoudouError::new(
            "STRANGER_WRITE_UNSUPPORTED",
            "Message requests are read-only and cannot be used for like plans.",
        ));
    }
    let query = params
        .get("message")
        .and_then(Value::as_str)
        .ok_or_else(|| DoudouError::new("INVALID_PARAMS", "Missing message selector."))?;
    let messages = read_messages(home, data_root, profile, conversation)?;
    let message = resolve_message(&messages, query)?;
    let self_uid = params
        .get("self_uid")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty() && *s != "0")
        .map(ToOwned::to_owned)
        .or_else(|| infer_self_uid(all_conversations))
        .ok_or_else(|| {
            DoudouError::new(
                "SELF_IDENTITY_UNRESOLVED",
                "The current account UID could not be derived from the active session or IM protocol index.",
            )
        })?;
    let already_liked = property_has_user(message.get("property_list"), &self_uid);

    let text_duplicate_count = message.get("text").and_then(Value::as_str).map_or(0, |t| {
        messages
            .iter()
            .filter(|m| m.get("text").and_then(Value::as_str) == Some(t))
            .count()
    });

    let mut annotated_conversation = conversation.clone();
    annotate_display_name_duplicates(&mut annotated_conversation, all_conversations);

    let plan = create_plan(
        home,
        data_root,
        profile,
        "chat.message.like",
        json!({
            "conversation": annotated_conversation,
            "message": {
                "message_id": message.get("message_id").cloned().unwrap_or(Value::Null),
                "index_in_conversation": message.get("index_in_conversation").cloned().unwrap_or(Value::Null),
                "text": message.get("text").cloned().unwrap_or(Value::Null),
                "text_duplicate_count": text_duplicate_count,
                "property_list": message.get("property_list").cloned().unwrap_or(Value::Null),
                "ext": {"s:client_message_id": message.pointer("/ext/s:client_message_id")},
                "create_time_ms": message.get("create_time_ms").cloned().unwrap_or(Value::Null),
            },
            "self_uid": self_uid,
            "already_liked": already_liked,
        }),
        DEFAULT_PLAN_TTL_SECONDS,
    )?;
    Ok(json!({
        "status": "confirmation_required",
        "plan": plan,
    }))
}

/// Execute a confirmed `chat.message.like` write plan with injectable write and read-back hooks.
pub async fn execute_like_with_readback<LikeFn, LikeFut, ReadbackFn, ReadbackFut>(
    home: &Path,
    data_root: &Path,
    profile: &str,
    plan_id: &str,
    like_fn: LikeFn,
    readback_fn: ReadbackFn,
) -> Result<Value>
where
    LikeFn: FnOnce(WritePlan) -> LikeFut,
    LikeFut: Future<Output = Result<Value>>,
    ReadbackFn: FnOnce(WritePlan, Option<i64>) -> ReadbackFut,
    ReadbackFut: Future<Output = Result<(Value, Vec<Value>)>>,
{
    execute_chat_plan(
        home,
        data_root,
        profile,
        plan_id,
        "chat.message.like",
        ReceiptKind::Interaction,
        |confirmed| async move {
            let result = like_fn(confirmed.clone()).await?;
            let since_ms = like_since_ms(&confirmed.payload);
            let readback = readback_fn(confirmed.clone(), since_ms);
            run_like_readback(&confirmed, result, readback).await
        },
    )
    .await
}

fn like_since_ms(payload: &Value) -> Option<i64> {
    payload
        .pointer("/message/create_time_ms")
        .and_then(Value::as_i64)
        .filter(|v| *v > 0)
}

async fn run_like_readback(
    confirmed: &WritePlan,
    mut result: Value,
    readback: impl Future<Output = Result<(Value, Vec<Value>)>>,
) -> Result<Value> {
    let write_started = result["status"] != "already_liked";
    let (read_run, messages) = readback.await.map_err(|err| {
        if write_started {
            err.mark_write_started()
        } else {
            err
        }
    })?;
    let mut readback = verify_like_readback(&confirmed.payload, &messages);
    if let Some(rb_obj) = readback.as_object_mut() {
        rb_obj.insert(
            "collect_run_id".to_owned(),
            read_run.get("run_id").cloned().unwrap_or(Value::Null),
        );
    }
    let passed = readback
        .get("passed")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    if let Some(obj) = result.as_object_mut() {
        let ver = obj
            .entry("verification".to_owned())
            .or_insert_with(|| json!({}));
        if let Some(ver_obj) = ver.as_object_mut() {
            ver_obj.insert("protocol_recheck".to_owned(), readback.clone());
            ver_obj.insert("passed".to_owned(), json!(passed));
            ver_obj.insert("pending_protocol_recheck".to_owned(), json!(false));
        }
    }
    if !passed {
        return Err(DoudouError::new(
            "WRITE_RESULT_UNKNOWN",
            "The message-like action was not confirmed by protocol read-back.",
        )
        .with_details(json!({
            "plan_id": confirmed.plan_id,
            "write_started": write_started,
            "protocol_recheck": readback,
        })));
    }
    Ok(result)
}

async fn set_like(session: &mut ChromeSession, plan: &WritePlan, uid: &str) -> Result<Value> {
    let target = ChatTarget::from_plan(&plan.payload)?;
    let message_id = plan_number(&plan.payload["message"]["message_id"], "message.message_id")?;
    let client_id = plan
        .payload
        .pointer("/message/ext/s:client_message_id")
        .and_then(Value::as_str)
        .unwrap_or_default();
    let (envelope, ticket) = target.envelope_and_ticket(session).await?;
    let params = SetPropertyParams {
        conversation_id: &target.id,
        conversation_type: target.kind,
        conversation_short_id: target.short_id,
        server_message_id: message_id,
        client_message_id: client_id,
        ticket: &ticket,
        property_key: DEFAULT_LIKE_PROPERTY_KEY,
        idempotent_id: uid,
        remove: false,
    };
    let request = build_set_property_request(&envelope, &params, None)?;
    let (status, resp) = session
        .post_protobuf_once(LIKE_ENDPOINT, &request)
        .await
        .map_err(DoudouError::mark_write_started)?;
    let parsed = parse_set_property_response(&resp).map_err(DoudouError::mark_write_started)?;
    check_write_response(status, &parsed, "modify_status")
        .map_err(DoudouError::mark_write_started)?;
    Ok(
        json!({"status": "liked", "plan_id": plan.plan_id, "dom_operations": 0, "protocol_direct": true,
        "verification": {"protobuf_status": parsed["protobuf_status"], "modify_status": parsed["modify_status"],
            "server_message_id": message_id.to_string(), "client_message_id": client_id,
            "request_sha256": sha256_bytes(&request), "response_sha256": sha256_bytes(&resp)}}),
    )
}

/// Execute a confirmed `chat.message.like` write plan with protocol read-back verification.
pub async fn execute_like(
    session: &Arc<AsyncMutex<ChromeSession>>,
    home: &Path,
    data_root: &Path,
    profile: &str,
    params: &Value,
) -> Result<Value> {
    let plan_id = params
        .get("plan_id")
        .and_then(Value::as_str)
        .ok_or_else(|| DoudouError::new("PLAN_NOT_FOUND", "Missing plan_id."))?;
    execute_chat_plan(
        home,
        data_root,
        profile,
        plan_id,
        "chat.message.like",
        ReceiptKind::Interaction,
        |plan| like_and_read_back(session, home, data_root, profile, plan),
    )
    .await
}

async fn like_and_read_back(
    session: &Arc<AsyncMutex<ChromeSession>>,
    home: &Path,
    data_root: &Path,
    profile: &str,
    mut plan: WritePlan,
) -> Result<Value> {
    if plan.payload["already_liked"] == true {
        return Ok(json!({
            "status": "already_liked",
            "plan_id": plan.plan_id,
            "dom_operations": 0,
            "network": {"requests": [], "responses": []},
            "verification": {"passed": true, "already_liked": true, "source": "protocol_plan"}
        }));
    }
    let mut uid = value_as_string(plan.payload.get("self_uid"));
    if uid.trim().is_empty() || uid == "0" {
        let index = read_conversation_index(home, data_root, profile)?;
        uid = index
            .as_ref()
            .and_then(|v| v["conversations"].as_array())
            .and_then(|rows| infer_self_uid(rows))
            .ok_or_else(|| {
                DoudouError::new(
                    "SELF_IDENTITY_UNRESOLVED",
                    "The conversation index does not identify the current account.",
                )
            })?;
        plan.payload["self_uid"] = json!(uid);
    }
    let result = {
        let mut guard = session.lock().await;
        set_like(&mut guard, &plan, &uid).await?
    };
    let message_id = value_as_string(plan.payload.pointer("/message/message_id"));
    let target_index = plan_number(
        &plan.payload["message"]["index_in_conversation"],
        "index_in_conversation",
    )
    .ok();
    let readback = collect_readback_for_message(
        session,
        home,
        data_root,
        profile,
        &plan.payload["conversation"],
        like_since_ms(&plan.payload),
        Some(&message_id),
        target_index,
    );
    run_like_readback(&plan, result, readback).await
}

#[cfg(test)]
mod tests {
    use super::*;
    use base64::{Engine, engine::general_purpose::STANDARD};
    use doudou_cdp::{CapturedNetworkExchange, FakeBrowserSession, FakeCdpPage, FetchResponse};
    use doudou_protocol::{
        Field, INIT_V2_CMD, SEND_MESSAGE_CMD, SET_PROPERTY_CMD, bytes_field, decode_fields,
        encode_fields, get_field, string_field, text_value, varint_field,
    };
    use doudou_storage::{
        PlanStatus, create_profile, write_conversation_index, write_session_index_snapshot,
    };
    use std::collections::BTreeMap;
    use tempfile::TempDir;

    fn wire_response(cmd: u32, fields: &[Field]) -> Vec<u8> {
        encode_fields(&[
            varint_field(1, u64::from(cmd)),
            varint_field(3, 0),
            bytes_field(6, encode_fields(&[bytes_field(cmd, encode_fields(fields))])),
        ])
    }

    fn nested(data: &[u8], number: u32) -> Vec<u8> {
        let fields = decode_fields(data).unwrap();
        get_field(&fields, number, Some(2))
            .unwrap()
            .as_bytes()
            .unwrap()
            .to_owned()
    }

    fn ticket_response(id: &str) -> Vec<u8> {
        wire_response(
            INIT_V2_CMD,
            &[bytes_field(
                1,
                encode_fields(&[
                    string_field(1, id),
                    varint_field(2, 12),
                    varint_field(3, 1),
                    string_field(4, "test-ticket"),
                ]),
            )],
        )
    }

    fn exchange(url: &str, response: Option<Vec<u8>>) -> CapturedNetworkExchange {
        CapturedNetworkExchange {
            request_id: "test-sync".into(),
            url: url.into(),
            method: "POST".into(),
            status: Some(200),
            request_body: Some(encode_fields(&[
                varint_field(1, 500),
                string_field(3, "test-sdk"),
            ])),
            response_body: response,
            timestamp: doudou_core::utc_now(),
            mime_type: None,
            resource_type: None,
            request_headers: BTreeMap::new(),
            response_headers: BTreeMap::new(),
        }
    }

    struct Chat {
        _dir: TempDir,
        home: PathBuf,
        root: PathBuf,
        session: Arc<AsyncMutex<ChromeSession>>,
        page: Arc<FakeCdpPage>,
    }

    impl Chat {
        fn new() -> Self {
            let dir = TempDir::new().unwrap();
            let home = dir.path().join("home");
            let root = dir.path().join("data");
            create_profile(&home, &root, "test", None).unwrap();
            write_conversation_index(&home, &root, "test", &[Self::conversation()]).unwrap();
            write_session_index_snapshot(
                &home,
                &root,
                "test",
                &json!({"completed_at": doudou_core::utc_now(), "inbox_count": 0}),
            )
            .unwrap();
            let fake = FakeBrowserSession::authenticated(
                doudou_core::profile_paths(&home, &root, "test").unwrap(),
            );
            let page = Arc::clone(fake.fake_page());
            page.push_captured_exchange(exchange(
                "https://imapi.douyin.com/v2/message/get_by_user_init",
                Some(ticket_response("chat")),
            ));
            Self {
                _dir: dir,
                home,
                root,
                page,
                session: Arc::new(AsyncMutex::new(fake.into_chrome_session())),
            }
        }

        fn conversation() -> Value {
            json!({"conversation_id":"chat", "conversation_type":1, "conversation_short_id":"12",
                "participants":{"participants":[{"uid":"99"}]}, "kind":"direct","display_name":"Chat"})
        }

        fn plan(&self, operation: &str, mut payload: Value) -> WritePlan {
            payload["conversation"] = Self::conversation();
            create_plan(
                &self.home,
                &self.root,
                "test",
                operation,
                payload,
                DEFAULT_PLAN_TTL_SECONDS,
            )
            .unwrap()
        }

        fn status(&self, plan: &WritePlan) -> PlanStatus {
            load_plan(&self.home, &self.root, "test", &plan.plan_id, None)
                .unwrap()
                .status
        }

        fn respond(&self, endpoint: &str, bytes: &[u8]) {
            self.page.push_fetch_result(
                endpoint,
                Ok(FetchResponse {
                    status: 200,
                    ok: true,
                    headers: BTreeMap::new(),
                    body_text: None,
                    body_base64: Some(STANDARD.encode(bytes)),
                }),
            );
        }

        fn requests(&self, endpoint: &str) -> Vec<Vec<u8>> {
            self.page
                .fetches()
                .into_iter()
                .filter(|req| req.url == endpoint)
                .map(|req| STANDARD.decode(req.body_base64.unwrap()).unwrap())
                .collect()
        }

        fn readback(&self, extra: &[Field]) {
            let mut fields = vec![
                string_field(1, "chat"),
                varint_field(3, 42),
                varint_field(6, 7),
                string_field(8, r#"{"text":"hello"}"#),
                varint_field(10, 1_700_000_000_000),
            ];
            fields.extend_from_slice(extra);
            self.respond(
                crate::reads::chat::GET_MESSAGES_ENDPOINT,
                &wire_response(301, &[bytes_field(1, encode_fields(&fields))]),
            );
        }

        async fn execute(&self, plan: &WritePlan) -> Result<Value> {
            let args = json!({"plan_id":plan.plan_id});
            if plan.operation == "chat.message.like" {
                execute_like(&self.session, &self.home, &self.root, "test", &args).await
            } else {
                execute_send(&self.session, &self.home, &self.root, "test", &args).await
            }
        }
    }

    #[tokio::test]
    async fn text_and_reply_use_one_protocol_send_and_read_back_the_server_id() {
        let uuid = regex::Regex::new(
            r"^[0-9a-f]{8}-[0-9a-f]{4}-4[0-9a-f]{3}-[89ab][0-9a-f]{3}-[0-9a-f]{12}$",
        )
        .unwrap();
        for reply in [false, true] {
            let chat = Chat::new();
            let mut payload = json!({"mode":"text","text":"hello"});
            let mut fields = Vec::new();
            if reply {
                payload["mode"] = json!("reply");
                payload["reply"] = json!({"message_id":"21","text":"quoted","message_type":7,"content":{"text":"quoted"},"sender":{"uid":"88","sec_uid":"s88","nickname":"Alice"}});
                fields.push(bytes_field(18, encode_fields(&[varint_field(1, 21)])));
            }
            let plan = chat.plan("chat.send", payload);
            let ack = wire_response(SEND_MESSAGE_CMD, &[varint_field(1, 42), varint_field(3, 0)]);
            chat.respond(SEND_ENDPOINT, &ack);
            chat.readback(&fields);
            let result = chat.execute(&plan).await.unwrap();
            let requests = chat.requests(SEND_ENDPOINT);
            assert_eq!(requests.len(), 1);
            let wire = parse_send_request(&requests[0]).unwrap();
            assert_eq!(wire["conversation_id"], "chat");
            assert_eq!(wire["content"]["text"], "hello");
            assert_eq!(
                wire["referenced_message_id"],
                if reply { json!("21") } else { Value::Null }
            );
            if reply {
                assert_eq!(wire["reference_info"]["hint"]["refmsg_uid"], "88");
                assert_eq!(
                    wire["reference_info"]["hint"]["refmsg_content"],
                    r#"{"text":"quoted"}"#
                );
            }
            let id = wire["client_message_id"].as_str().unwrap();
            assert!(uuid.is_match(id), "unexpected client message ID {id}");
            assert_eq!(result["status"], "sent");
            assert_eq!(result["protocol_direct"], true);
            assert_eq!(result["dom_operations"], 0);
            let verification = &result["verification"];
            assert_eq!(verification["server_message_id"], "42");
            assert_eq!(verification["client_message_id"], id);
            assert_eq!(verification["request_sha256"], sha256_bytes(&requests[0]));
            assert_eq!(verification["response_sha256"], sha256_bytes(&ack));
            assert_eq!(verification["protocol_recheck"]["passed"], true);
            assert_eq!(chat.status(&plan), PlanStatus::Sent);
        }
    }

    #[tokio::test]
    async fn batch_item_persists_a_verified_protocol_receipt() {
        let chat = Chat::new();
        let plan = chat.plan(
            "chat.send.batch",
            json!({
                "tasks": [{"conversation": Chat::conversation(), "mode": "text", "text": "hello"}],
                "interval_seconds": 5.0
            }),
        );
        chat.respond(
            SEND_ENDPOINT,
            &wire_response(SEND_MESSAGE_CMD, &[varint_field(1, 42), varint_field(3, 0)]),
        );
        chat.readback(&[]);
        let result = crate::features::chat::execute_batch(
            &chat.session,
            &chat.home,
            &chat.root,
            "test",
            &json!({"plan_id": plan.plan_id}),
        )
        .await
        .unwrap();
        let item = &result["results"][0];
        assert_eq!(item["protocol_direct"], true);
        assert_eq!(item["verification"]["protocol_recheck"]["passed"], true);
        assert!(
            chat.root
                .join(item["files"]["receipt"].as_str().unwrap())
                .is_file()
        );
        assert_eq!(chat.requests(SEND_ENDPOINT).len(), 1);
        assert_eq!(chat.status(&plan), PlanStatus::Sent);
    }

    #[tokio::test]
    async fn like_adds_the_confirmed_property_and_already_liked_skips_transport() {
        let chat = Chat::new();
        let mut payload =
            json!({"message":{"message_id":"42", "ext":{"s:client_message_id":"source-uuid"}}});
        let plan = chat.plan("chat.message.like", payload.clone());
        chat.respond(
            LIKE_ENDPOINT,
            &wire_response(SET_PROPERTY_CMD, &[varint_field(1, 0)]),
        );
        let item = bytes_field(1, encode_fields(&[varint_field(1, 99)]));
        chat.readback(&[bytes_field(
            15,
            encode_fields(&[
                string_field(1, "se:[爱心]"),
                bytes_field(2, encode_fields(&[item])),
            ]),
        )]);
        let result = chat.execute(&plan).await.unwrap();
        assert_eq!(result["status"], "liked");
        assert_eq!(result["dom_operations"], 0);
        assert_eq!(result["verification"]["protocol_recheck"]["self_uid"], "99");
        assert_eq!(result["verification"]["passed"], true);
        let writes = chat.requests(LIKE_ENDPOINT);
        assert_eq!(writes.len(), 1);
        let update = nested(&nested(&writes[0], 8), SET_PROPERTY_CMD);
        assert_eq!(nested(&update, 2), b"test-ticket");
        let message = nested(&update, 1);
        assert_eq!(nested(&message, 5), b"source-uuid");
        let action = decode_fields(&nested(&message, 6)).unwrap();
        assert_eq!(get_field(&action, 1, Some(0)).unwrap().as_varint(), Some(0));
        assert_eq!(
            text_value(get_field(&action, 2, Some(2))).as_deref(),
            Some("se:[爱心]")
        );
        assert_eq!(
            text_value(get_field(&action, 4, Some(2))).as_deref(),
            Some("99")
        );
        payload["already_liked"] = json!(true);
        let noop = chat.plan("chat.message.like", payload);
        let before = chat.page.fetches().len();
        assert_eq!(
            chat.execute(&noop).await.unwrap()["status"],
            "already_liked"
        );
        assert_eq!(chat.page.fetches().len(), before);
    }

    #[tokio::test]
    async fn established_refresh_keeps_requests_without_marking_them_fresh() {
        let chat = Chat::new();
        let mut session = chat.session.lock().await;
        let endpoint = crate::reads::chat::STRANGER_CONVERSATIONS_ENDPOINT;
        let mut request = Chat::conversation();
        request["conversation_id"] = json!("old-request");
        request["inbox"] = json!("request");
        let mut accepted = Chat::conversation();
        accepted["inbox"] = json!("request");
        write_conversation_index(&chat.home, &chat.root, "test", &[request, accepted]).unwrap();
        let list = list_conversations(
            &mut session,
            &chat.home,
            &chat.root,
            "test",
            true,
            "all",
            "established",
        )
        .await
        .unwrap();
        assert_eq!(list["count"], 1);
        assert_eq!(list["conversations"][0]["conversation_id"], "chat");
        assert!(chat.requests(endpoint).is_empty());
        let saved = doudou_storage::read_conversation_index(&chat.home, &chat.root, "test")
            .unwrap()
            .unwrap();
        assert_eq!(saved["count"], 2);
        let cached = list_conversations(
            &mut session,
            &chat.home,
            &chat.root,
            "test",
            false,
            "all",
            "established",
        )
        .await
        .unwrap();
        assert_eq!(cached["source"], "cache");
        assert!(
            saved["conversations"]
                .as_array()
                .unwrap()
                .iter()
                .any(|row| row["conversation_id"] == "old-request")
        );
        chat.respond(endpoint, &wire_response(1000, &[]));
        let full = refresh_session_index(&mut session, &chat.home, &chat.root, "test", false)
            .await
            .unwrap();
        assert_eq!(full["source"], "live");
        assert_eq!(chat.requests(endpoint).len(), 1);
    }

    #[tokio::test]
    async fn warm_sync_bootstraps_tickets_and_refreshes_the_conversation_index() {
        let chat = Chat::new();
        let mut session = chat.session.lock().await;
        session.capture_buffer().clear();
        chat.page.push_captured_exchange(exchange(
            "https://imapi.douyin.com/v3/message/get_user_message",
            None,
        ));
        let init = "https://imapi.douyin.com/v2/message/get_by_user_init";
        chat.respond(init, &ticket_response("chat"));
        let (envelope, tickets) = ensure_im_envelope_and_tickets(&mut session).await.unwrap();
        assert_eq!(envelope, session.captured_im_envelope().unwrap());
        assert_eq!(tickets["chat"], "test-ticket");
        let requests = chat.requests(init);
        assert_eq!(requests.len(), 1);
        let fields = decode_fields(&requests[0]).unwrap();
        assert_eq!(
            get_field(&fields, 1, Some(0)).unwrap().as_varint(),
            Some(203)
        );
        assert_eq!(
            text_value(get_field(&fields, 3, Some(2))).as_deref(),
            Some("test-sdk")
        );
        chat.respond(
            crate::reads::chat::STRANGER_CONVERSATIONS_ENDPOINT,
            &wire_response(1000, &[]),
        );
        let index = refresh_session_index(&mut session, &chat.home, &chat.root, "test", true)
            .await
            .unwrap();
        assert_eq!(
            index["index"]["conversations"][0]["conversation_id"],
            "chat"
        );
        assert!(!index.to_string().contains("test-ticket"));
        assert_eq!(chat.page.navigations().len(), 0);
    }

    #[tokio::test]
    async fn changed_and_missing_images_fail_before_upload() {
        let chat = Chat::new();
        let path = chat.home.join("fixture.png");
        for (contents, code) in [(None, "IMAGE_NOT_FOUND"), (Some("changed"), "PLAN_DRIFTED")] {
            if let Some(contents) = contents {
                std::fs::write(&path, contents).unwrap();
            }
            let plan = chat.plan("chat.send", json!({"mode":"image","image_path":path,"image":{"sha256":sha256_bytes(b"original")}}));
            let err = chat.execute(&plan).await.unwrap_err();
            assert_eq!(err.code, code);
            assert!(!err.is_write_started());
            assert_eq!(chat.status(&plan), PlanStatus::Failed);
        }
        assert_eq!(chat.page.navigations().len(), 0);
    }

    #[tokio::test]
    #[ignore = "requires locally installed Chrome"]
    async fn image_selects_the_recipient_uploads_and_confirms_on_a_local_page() {
        let dir = tempfile::tempdir().unwrap();
        let paths = doudou_core::profile_paths(dir.path(), dir.path(), "fixture").unwrap();
        let mut session = ChromeSession::new(doudou_cdp::SessionConfig::new(paths));
        let page = session.ensure_page().await.unwrap();
        page.eval_json(r#"
            document.body.innerHTML = '<div role="list"><button data-e2e="conversation-item" data-conversation-id="other">Alice</button><button data-e2e="conversation-item" data-conversation-id="chat">Alice</button></div><div data-e2e="msg-input"><input type=file></div>';
            const rows = document.querySelectorAll('button');
            rows.forEach(row => row.onclick = () => row.classList.add('conversationConversationItemcurConversation'));
            const input = document.querySelector('input');
            input.onchange = () => {
                const dialog = document.createElement('div');
                dialog.setAttribute('role', 'dialog');
                dialog.innerHTML = '<div class="MsgInputSendFileModalbox"><img><div></div></div><button class="MsgInputSendFileModalbtnSure">发送</button>';
                dialog.querySelector('img + div').textContent = input.files[0].name;
                dialog.querySelector('button').onclick = () => document.title = document.querySelector('button.conversationConversationItemcurConversation').dataset.conversationId + '/' + input.files[0].name;
                document.body.appendChild(dialog);
            };
            true
        "#, EvalWorld::Isolated).await.unwrap();
        let path = dir.path().join("local.png");
        std::fs::write(&path, b"fixture").unwrap();
        let payload = json!({"conversation":{"conversation_id":"chat","display_name":"Alice","display_name_duplicate_count":2,"conversation_short_id":"12"}});
        let target = ChatTarget::from_plan(&payload).unwrap();
        let capture = session.capture_buffer();
        let fixture_receipt = async {
            while page.title().await.unwrap() != "chat/local.png" {
                tokio::time::sleep(Duration::from_millis(50)).await;
            }
            let response = wire_response(
                SEND_MESSAGE_CMD,
                &[
                    varint_field(1, 42),
                    varint_field(3, 0),
                    string_field(4, "image-id"),
                ],
            );
            let mut ex = exchange(SEND_ENDPOINT, Some(response));
            let fields = [
                string_field(1, "chat"),
                varint_field(2, 1),
                varint_field(3, 12),
                string_field(
                    4,
                    r#"{"aweType":2702,"resource_url":{"oid":"o","skey":"s"}}"#,
                ),
                varint_field(6, 27),
                string_field(8, "image-id"),
            ];
            ex.request_body = Some(
                doudou_protocol::build_command_request(
                    &[],
                    SEND_MESSAGE_CMD,
                    &encode_fields(&fields),
                    Some(1),
                )
                .unwrap(),
            );
            capture.upsert(ex);
            Ok(())
        };
        let run = tokio::time::timeout(Duration::from_secs(20), async {
            tokio::try_join!(
                upload_image(&mut session, "image", &payload, &target, &path),
                fixture_receipt
            )
        })
        .await;
        session.close().await.unwrap();
        let (result, ()) = run.unwrap().unwrap();
        assert_eq!(result["verification"]["server_message_id"], "42");
        assert_eq!(result["protocol_direct"], false);
        assert_eq!(result["dom_operations"], 3);
    }

    #[tokio::test]
    async fn missing_ticket_fails_before_dispatch() {
        let chat = Chat::new();
        chat.page.push_captured_exchange(exchange(
            "https://imapi.douyin.com/v2/message/get_by_user_init",
            Some(ticket_response("other")),
        ));
        let plan = chat.plan("chat.send", json!({"mode":"text", "text":"hello"}));
        let error = chat.execute(&plan).await.unwrap_err();
        assert_eq!(error.code, "CONVERSATION_TICKET_MISSING");
        assert!(!error.is_write_started());
        assert_eq!(chat.requests(SEND_ENDPOINT).len(), 0);
        assert_eq!(chat.status(&plan), PlanStatus::Failed);
    }

    #[tokio::test]
    async fn dispatched_failures_are_unknown_and_never_replayed() {
        for (operation, endpoint, response) in [
            ("chat.send", SEND_ENDPOINT, vec![0xff]),
            (
                "chat.send",
                SEND_ENDPOINT,
                wire_response(SEND_MESSAGE_CMD, &[varint_field(3, 0)]),
            ),
            (
                "chat.send",
                SEND_ENDPOINT,
                br#"{"decision":"KICK"}"#.to_vec(),
            ),
            (
                "chat.message.like",
                LIKE_ENDPOINT,
                wire_response(SET_PROPERTY_CMD, &[varint_field(1, 1)]),
            ),
            (
                "chat.message.like",
                LIKE_ENDPOINT,
                br#"{"decision":"KICK"}"#.to_vec(),
            ),
        ] {
            let chat = Chat::new();
            chat.respond(endpoint, &response);
            let plan = chat.plan(
                operation,
                json!({"mode":"text","text":"hello","message":{"message_id":42},"self_uid":"99"}),
            );
            let err = chat.execute(&plan).await.unwrap_err();
            if response.starts_with(b"{") {
                assert_eq!(err.code, "WRITE_VERIFICATION_REQUIRED");
            }
            assert!(err.is_write_started());
            assert_eq!(chat.status(&plan), PlanStatus::Unknown);
            assert!(chat.execute(&plan).await.is_err());
            assert_eq!(chat.requests(endpoint).len(), 1);
        }
    }
}
