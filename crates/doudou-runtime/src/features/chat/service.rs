//! Chat feature services: conversations, message collection, send/reply/image/like plans & execution.

use std::fs::File;
use std::future::Future;
use std::io::Read as _;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use chrono::{DateTime, Duration as ChronoDuration, Utc};
use doudou_cdp::{AuthPolicy, ChromeSession, FetchRequest};
use doudou_core::{
    DoudouError, Result, absolutize_path, default_local_message_window, expand_tilde,
    infer_self_uid, io::sha256_file, resolve_conversation, resolve_conversation_by_id,
    resolve_message, sha256_bytes,
};
use doudou_protocol::{
    ConversationRef, DEFAULT_LIKE_PROPERTY_KEY, GET_CONVERSATION_INFO_LIST_V2_CMD,
    GET_MESSAGE_BY_ID_CMD, GET_TICKET_CMD, ImImageFormat, MentionSpan, SendImageMessageParams,
    SendImagePayload, SendMessageReference, SendTextMessageParams, SendVideoMessageParams,
    SendVideoPayload, SetPropertyParams, VodUploadEndpoints, build_command_request,
    build_get_conversation_info_list_v2_request, build_get_message_by_id_request,
    build_get_ticket_request, build_reference_hint, build_send_image_message_request,
    build_send_text_message_with_mentions_request, build_send_video_message_request,
    build_set_property_request, build_web_api_url, detect_image, extract_messages, im_endpoint,
    messages_request, parse_get_conversation_info_list_v2_response,
    parse_get_message_by_id_response, parse_get_ticket_response, parse_im_upload_config,
    parse_send_response, parse_set_property_response, response_body, upload_im_image_to_vod,
    upload_im_video_to_vod, web_path, with_envelope_inbox_type,
};
use doudou_storage::{
    DEFAULT_PLAN_TTL_SECONDS, ReceiptKind, TerminalPlanStatus, WritePlan, complete_plan,
    confirm_plan, create_plan, load_plan, merge_messages_with_existing, read_conversation_index,
    read_messages, write_receipt,
};
use serde_json::{Value, json};
use tokio::sync::Mutex as AsyncMutex;

use crate::reads::chat::{
    GET_MESSAGES_ENDPOINT, collect_messages, collect_messages_for_target,
    ensure_im_envelope_and_tickets, hydrate_group_participants, list_conversations,
    refresh_session_index, resolve_session_self_uid,
};

const SEND_ENDPOINT: &str = "https://imapi.douyin.com/v1/message/send";
const LIKE_ENDPOINT: &str = "https://imapi.douyin.com/v1/message/set_property";
const DOUYIN_ORIGIN: &str = "https://www.douyin.com/";
const CHAT_PAGE_URL: &str = "https://www.douyin.com/chat";
const IM_UPLOAD_APP_ID: &str = "6383";
const MAX_CHAT_IMAGE_BYTES: u64 = 50 * 1024 * 1024;
const MAX_CHAT_VIDEO_BYTES: u64 = 4_u64 << 30;

pub(super) fn plan_number(value: &Value, field: &str) -> Result<u64> {
    value
        .as_u64()
        .or_else(|| value.as_str()?.parse().ok())
        .ok_or_else(|| DoudouError::new("INVALID_PLAN", format!("Invalid {field} in chat plan.")))
}

pub(super) struct ChatTarget {
    pub(super) id: String,
    pub(super) short_id: u64,
    pub(super) kind: u64,
    pub(super) inbox_type: Option<u64>,
    pub(super) is_stranger_request: bool,
}

/// Apply a non-zero conversation `inbox_type` onto outer IM `Request` field `6`.
///
/// Douyin Web's `get_by_user_init` envelope already carries the live session's primary
/// `inbox_type` (typically `1`); omitted/zero `inbox_type` fields on conversation records must
/// NEVER clobber the captured envelope's authentic `inbox_type`.
pub(super) fn apply_target_inbox_type(envelope: Vec<u8>, inbox_type: Option<u64>) -> Vec<u8> {
    let Some(inbox) = inbox_type.filter(|&v| v > 0) else {
        return envelope;
    };
    with_envelope_inbox_type(&envelope, inbox).unwrap_or(envelope)
}

impl ChatTarget {
    pub(super) fn from_plan(payload: &Value) -> Result<Self> {
        let conversation = &payload["conversation"];
        let id = value_as_string(conversation.get("conversation_id"));
        if id.trim().is_empty() {
            return Err(DoudouError::new("INVALID_PLAN", "Missing conversation ID."));
        }
        let inbox_type = conversation
            .get("inbox_type")
            .and_then(Value::as_u64)
            .or_else(|| {
                conversation
                    .pointer("/core_info/inbox_type")
                    .and_then(Value::as_u64)
            });
        let is_stranger_request = conversation.get("inbox").and_then(Value::as_str)
            == Some("request")
            || payload
                .get("stranger_request")
                .and_then(Value::as_bool)
                .unwrap_or(false);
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
            inbox_type,
            is_stranger_request,
        })
    }

    pub(super) async fn envelope_and_ticket(
        &self,
        session: &mut ChromeSession,
    ) -> Result<(Vec<u8>, String)> {
        let (raw_envelope, mut tickets) = ensure_im_envelope_and_tickets(session).await?;
        let envelope = apply_target_inbox_type(raw_envelope, self.inbox_type);
        let mut ticket = tickets.remove(&self.id).filter(|s| !s.trim().is_empty());
        if ticket.is_none() {
            let conv_ref = ConversationRef {
                conversation_id: &self.id,
                conversation_short_id: self.short_id,
                conversation_type: self.kind,
            };
            if let Ok(req) = build_get_conversation_info_list_v2_request(
                &envelope,
                std::slice::from_ref(&conv_ref),
                None,
            ) && let Some(ep) = im_endpoint(GET_CONVERSATION_INFO_LIST_V2_CMD)
                && let Ok((200, resp)) = session.post_protobuf(ep, &req).await
                && let Ok(parsed) = parse_get_conversation_info_list_v2_response(&resp)
            {
                ticket = parsed
                    .pointer("/conversations/0/ticket")
                    .and_then(Value::as_str)
                    .filter(|s| !s.trim().is_empty())
                    .map(str::to_owned);
            }
            if ticket.is_none() {
                let to_id = if self.kind == 1 {
                    let parts: Vec<u64> = self
                        .id
                        .split(':')
                        .skip(2)
                        .filter_map(|p| p.parse::<u64>().ok())
                        .collect();
                    let self_uid = resolve_session_self_uid(session)
                        .await
                        .and_then(|s| s.parse::<u64>().ok());
                    parts
                        .into_iter()
                        .find(|uid| Some(*uid) != self_uid)
                        .unwrap_or(0)
                } else {
                    0
                };
                if let Ok(req) = build_get_ticket_request(&envelope, &conv_ref, to_id, None)
                    && let Some(ep) = im_endpoint(GET_TICKET_CMD)
                    && let Ok((200, resp)) = session.post_protobuf(ep, &req).await
                    && let Ok(parsed) = parse_get_ticket_response(&resp)
                {
                    ticket = parsed
                        .get("ticket")
                        .and_then(Value::as_str)
                        .filter(|s| !s.trim().is_empty())
                        .map(str::to_owned);
                }
            }
        }
        // Douyin Web `StrangerConversation` sends via cmd 100 without requiring a pre-fetched
        // ticket (`SendMessageRequestBody` omits field 7 when ticket is empty). Established
        // conversations still strictly require a live ticket.
        let ticket = match ticket {
            Some(t) => t,
            None if self.is_stranger_request => String::new(),
            None => {
                return Err(DoudouError::new(
                    "CONVERSATION_TICKET_MISSING",
                    "No live ticket was found for the confirmed conversation.",
                ));
            }
        };
        session.ensure_authenticated(AuthPolicy::FailFast).await?;
        Ok((envelope, ticket))
    }
}

/// Fetch a live conversation by exact `conversation_id` via `610 GET_CONVERSATION_INFO_LIST_V2`
/// when it is not yet present in the cached `session-index` (for example, a brand-new group
/// created via `609 CREATE_CONVERSATION_V2`). Enriches participant display names from `known_convs`.
pub(super) async fn fetch_live_conversation_by_id(
    session: &mut ChromeSession,
    conversation_id: &str,
    known_convs: &[Value],
) -> Option<Value> {
    let trimmed = conversation_id.trim();
    if trimmed.is_empty() {
        return None;
    }
    let (short_id, conv_type) = if let Ok(numeric) = trimmed.parse::<u64>() {
        (numeric, 2u64)
    } else if trimmed.starts_with("0:1:") {
        (0u64, 1u64)
    } else {
        return None;
    };
    let (base_envelope, _) = ensure_im_envelope_and_tickets(session).await.ok()?;
    let ep = im_endpoint(GET_CONVERSATION_INFO_LIST_V2_CMD)?;
    let conv_ref = ConversationRef {
        conversation_id: trimmed,
        conversation_short_id: short_id,
        conversation_type: conv_type,
    };
    let mut found_info: Option<(Value, Option<u64>)> = None;
    let probe_inboxes: [Option<u64>; 3] = [None, Some(1), Some(0)];
    for inbox in probe_inboxes {
        let env = match inbox {
            None => base_envelope.clone(),
            Some(v) => with_envelope_inbox_type(&base_envelope, v)
                .unwrap_or_else(|_| base_envelope.clone()),
        };
        let Ok(req) = build_get_conversation_info_list_v2_request(
            &env,
            std::slice::from_ref(&conv_ref),
            None,
        ) else {
            continue;
        };
        let Ok((200, resp)) = session.post_protobuf(ep, &req).await else {
            continue;
        };
        let Ok(parsed) = parse_get_conversation_info_list_v2_response(&resp) else {
            continue;
        };
        if parsed["protobuf_status"].as_i64() == Some(0)
            && let Some(first) = parsed.pointer("/conversations/0")
        {
            let reported_inbox = first
                .get("inbox_type")
                .and_then(Value::as_u64)
                .or_else(|| {
                    first
                        .pointer("/core_info/inbox_type")
                        .and_then(Value::as_u64)
                })
                .filter(|&v| v > 0)
                .or_else(|| inbox.filter(|&v| v > 0));
            found_info = Some((first.clone(), reported_inbox));
            break;
        }
    }
    let (info, resolved_inbox_type) = found_info?;
    let id = info["conversation_id"]
        .as_str()
        .filter(|s| !s.is_empty())
        .unwrap_or(trimmed);
    let resolved_short = info["conversation_short_id"]
        .as_str()
        .filter(|s| !s.is_empty() && *s != "0")
        .map_or_else(|| short_id.to_string(), str::to_owned);
    let resolved_type = info["conversation_type"].as_u64().unwrap_or(conv_type);
    let kind = if resolved_type == 2 {
        "group"
    } else {
        "direct"
    };
    let display_name = info
        .pointer("/core_info/name")
        .and_then(Value::as_str)
        .filter(|s| !s.trim().is_empty())
        .unwrap_or(id);

    let mut known_users: std::collections::HashMap<String, Value> =
        std::collections::HashMap::new();
    for conv in known_convs {
        if let Some(parts) = conv
            .pointer("/participants/participants")
            .and_then(Value::as_array)
        {
            for p in parts {
                let uid = value_as_string(p.get("uid"));
                if !uid.is_empty() {
                    known_users.entry(uid).or_insert_with(|| p.clone());
                }
            }
        }
    }
    let mut participants = info["participants"].clone();
    if let Some(arr) = participants
        .get_mut("participants")
        .and_then(Value::as_array_mut)
    {
        for p in arr.iter_mut() {
            let uid = value_as_string(p.get("uid"));
            if let Some(known) = known_users.get(&uid)
                && let Some(obj) = p.as_object_mut()
            {
                for field in [
                    "nickname",
                    "display_name",
                    "unique_id",
                    "remark_name",
                    "sec_uid",
                ] {
                    let missing = obj
                        .get(field)
                        .and_then(Value::as_str)
                        .is_none_or(|s| s.trim().is_empty());
                    if missing && let Some(val) = known.get(field).filter(|v| !v.is_null()) {
                        obj.insert(field.to_owned(), val.clone());
                    }
                }
            }
        }
    }

    Some(json!({
        "conversation_id": id,
        "conversation_short_id": resolved_short,
        "conversation_type": resolved_type,
        "kind": kind,
        "inbox": "established",
        "inbox_type": resolved_inbox_type,
        "display_name": display_name,
        "participants": participants,
        "core_info": info["core_info"],
        "setting_info": info["setting_info"],
    }))
}

pub(super) fn client_message_id() -> String {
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

fn strip_volatile_cdn_url_lists(value: &Value) -> Value {
    match value {
        Value::Object(map) => {
            let mut cleaned = serde_json::Map::with_capacity(map.len());
            for (k, v) in map {
                if matches!(
                    k.as_str(),
                    "large_url_list"
                        | "medium_url_list"
                        | "origin_url_list"
                        | "thumb_url_list"
                        | "url_list"
                ) {
                    continue;
                }
                cleaned.insert(k.clone(), strip_volatile_cdn_url_lists(v));
            }
            Value::Object(cleaned)
        }
        Value::Array(arr) => Value::Array(arr.iter().map(strip_volatile_cdn_url_lists).collect()),
        other => other.clone(),
    }
}

fn compact_refmsg_content(raw_content: &Value, fallback_text: &str) -> String {
    const MAX_REFMSG_CONTENT_BYTES: usize = 640;

    let parsed_obj = match raw_content {
        Value::Null => return json!({ "text": fallback_text }).to_string(),
        Value::String(raw) => {
            if let Ok(val @ Value::Object(_)) = serde_json::from_str::<Value>(raw) {
                val
            } else {
                if raw.len() <= MAX_REFMSG_CONTENT_BYTES {
                    return raw.clone();
                }
                let mut end = MAX_REFMSG_CONTENT_BYTES;
                while end > 0 && !raw.is_char_boundary(end) {
                    end -= 1;
                }
                return raw[..end].to_owned();
            }
        }
        other => other.clone(),
    };

    let stripped = strip_volatile_cdn_url_lists(&parsed_obj);
    let encoded = stripped.to_string();
    if encoded.len() <= MAX_REFMSG_CONTENT_BYTES {
        return encoded;
    }

    if let Value::Object(map) = stripped {
        let mut slim = serde_json::Map::new();
        for key in [
            "aweType",
            "type",
            "text",
            "itemId",
            "item_id",
            "content_title",
            "description",
            "md5",
            "cover_width",
            "cover_height",
            "width",
            "height",
            "from_gallery",
            "resource_url",
            "poster",
            "video",
        ] {
            if let Some(val) = map.get(key) {
                slim.insert(key.to_owned(), val.clone());
            }
        }
        let slim_str = Value::Object(slim).to_string();
        if slim_str.len() <= MAX_REFMSG_CONTENT_BYTES {
            return slim_str;
        }
    }

    json!({ "text": fallback_text }).to_string()
}

fn reply_reference(reply: &Value) -> Result<SendMessageReference> {
    let kind = reply
        .get("message_type")
        .filter(|v| !v.is_null())
        .map_or(Ok(7), |v| plan_number(v, "reply.message_type"))?;
    let summary_text = reply["text"]
        .as_str()
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| match kind {
            27 => "[图片]",
            30 => "[视频]",
            5 => "[表情]",
            17 | 109 | 501 => "[语音]",
            _ => reply
                .pointer("/content/content_title")
                .or_else(|| reply.pointer("/content/description"))
                .or_else(|| reply.pointer("/content/text"))
                .and_then(Value::as_str)
                .unwrap_or_default(),
        });
    let content = compact_refmsg_content(&reply["content"], summary_text);
    let referenced_message_id = plan_number(&reply["message_id"], "reply.message_id")?;
    let parse_opt_u64 = |ptr: &str| -> Option<u64> {
        reply
            .pointer(ptr)
            .and_then(|v| v.as_u64().or_else(|| v.as_str()?.parse().ok()))
            .filter(|&v| v > 0)
    };
    let (root_message_id, root_message_conv_index) =
        if reply.get("reference_info").is_some_and(Value::is_object) {
            (
                parse_opt_u64("/reference_info/root_message_id")
                    .or_else(|| parse_opt_u64("/reference_info/referenced_message_id")),
                parse_opt_u64("/reference_info/root_message_conv_index"),
            )
        } else if let Some(conv_idx) = parse_opt_u64("/index_in_conversation") {
            (Some(referenced_message_id), Some(conv_idx))
        } else {
            (None, None)
        };
    Ok(SendMessageReference {
        referenced_message_id,
        hint: build_reference_hint(
            summary_text,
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
        root_message_id,
        root_message_conv_index,
        ext: Vec::new(),
    })
}

fn send_business_status_name(status: Option<u64>) -> Option<&'static str> {
    match status? {
        0 => Some("SEND_SUCCEED"),
        1 => Some("USER_NOT_IN_CONVERSATION"),
        2 => Some("CHECK_CONV_NOT_PASS"),
        3 => Some("CHECK_MSG_NOT_PASS"),
        4 => Some("CHECK_MSG_NOT_PASS_BUT_SELF_VISIBLE"),
        _ => None,
    }
}

pub(super) fn check_write_response(
    http_status: u16,
    parsed: &Value,
    business_field: &str,
) -> Result<()> {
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
    let check_code_failed = parsed
        .get("check_code")
        .and_then(Value::as_i64)
        .is_some_and(|code| code != 0);
    if http_status != 200
        || !parsed["gateway"].is_null()
        || parsed["protobuf_status"].as_i64() != Some(0)
        || parsed[business_field].as_u64() != Some(0)
        || check_code_failed
    {
        let mut details = serde_json::Map::new();
        details.insert("http_status".to_owned(), json!(http_status));
        details.insert(
            "protobuf_status".to_owned(),
            parsed["protobuf_status"].clone(),
        );
        details.insert(
            "status_text".to_owned(),
            parsed.get("status_text").cloned().unwrap_or(Value::Null),
        );
        details.insert(business_field.to_owned(), parsed[business_field].clone());
        if business_field == "business_status"
            && let Some(name) = send_business_status_name(parsed[business_field].as_u64())
        {
            details.insert("business_status_name".to_owned(), json!(name));
        }
        details.insert(
            "check_code".to_owned(),
            parsed.get("check_code").cloned().unwrap_or(Value::Null),
        );
        let check_message = parsed.get("check_message").cloned().unwrap_or(Value::Null);
        if let Some(raw_msg) = check_message.as_str()
            && let Ok(parsed_cm) = serde_json::from_str::<Value>(raw_msg)
            && let Some(decision_conf) = parsed_cm.get("decision_conf")
        {
            details.insert("decision_conf".to_owned(), decision_conf.clone());
        }
        details.insert("check_message".to_owned(), check_message);
        details.insert(
            "extra_info".to_owned(),
            parsed.get("extra_info").cloned().unwrap_or(Value::Null),
        );
        details.insert("gateway".to_owned(), parsed["gateway"].clone());
        return Err(DoudouError::new(
            "WRITE_RESULT_UNKNOWN",
            "The server did not confirm the chat write.",
        )
        .with_details(Value::Object(details)));
    }
    Ok(())
}

fn parse_check_message_meta(check_message: Option<&str>) -> (Option<i64>, Option<i64>) {
    let Some(raw) = check_message.map(str::trim).filter(|s| !s.is_empty()) else {
        return (None, None);
    };
    let Ok(parsed) = serde_json::from_str::<Value>(raw) else {
        return (None, None);
    };
    let status_code = parsed
        .get("status_code")
        .and_then(|v| v.as_i64().or_else(|| v.as_str()?.trim().parse().ok()));
    let raw_check_code = parsed
        .get("raw_check_code")
        .and_then(|v| v.as_i64().or_else(|| v.as_str()?.trim().parse().ok()));
    (status_code, raw_check_code)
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
    let check_message = parsed
        .get("check_message")
        .and_then(Value::as_str)
        .filter(|s| !s.trim().is_empty());
    let (check_msg_status, check_msg_raw_code) = parse_check_message_meta(check_message);
    let mut verification = json!({
        "passed": true,
        "server_message_id": parsed["server_message_id"],
        "client_message_id": client_id,
        "protobuf_status": parsed["protobuf_status"],
        "business_status": parsed["business_status"],
        "request_sha256": sha256_bytes(req),
        "response_sha256": sha256_bytes(resp),
    });
    if let Some(obj) = verification.as_object_mut() {
        if let Some(cc) = parsed.get("check_code").filter(|v| !v.is_null()) {
            obj.insert("check_code".to_owned(), cc.clone());
        }
        if let Some(cm) = check_message {
            obj.insert("check_message".to_owned(), json!(cm));
        }
        if let Some(sc) = check_msg_status.filter(|&v| v != 0) {
            obj.insert("check_message_status_code".to_owned(), json!(sc));
        }
        if let Some(rc) = check_msg_raw_code.filter(|&v| v != 0) {
            obj.insert("check_message_raw_check_code".to_owned(), json!(rc));
        }
    }
    Ok(json!({
        "status": "sent",
        "plan_id": plan_id,
        "dom_operations": dom_operations,
        "protocol_direct": dom_operations == 0,
        "verification": verification,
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
    let mentions: Vec<MentionSpan> = payload
        .get("mentions")
        .and_then(Value::as_array)
        .map(|items| {
            items
                .iter()
                .map(|m| {
                    Ok(MentionSpan {
                        uid: plan_number(&m["uid"], "mentions.uid")?,
                        location: m["location"].as_u64().unwrap_or(0) as usize,
                        length: m["length"].as_u64().unwrap_or(0) as usize,
                    })
                })
                .collect::<Result<Vec<_>>>()
        })
        .transpose()?
        .unwrap_or_default();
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
    let req = build_send_text_message_with_mentions_request(&envelope, &params, &mentions, None)?;
    let (status, resp) = session
        .post_protobuf_once(SEND_ENDPOINT, &req)
        .await
        .map_err(DoudouError::mark_write_started)?;
    send_receipt(plan_id, &client_id, &req, status, &resp, 0)
        .map_err(DoudouError::mark_write_started)
}

fn detect_im_image_format(path: &Path, bytes: &[u8]) -> ImImageFormat {
    let magic_gif = detect_image(bytes).is_ok_and(|(ext, _)| ext == "gif");
    let ext_gif = path
        .extension()
        .and_then(|ext| ext.to_str())
        .is_some_and(|ext| ext.eq_ignore_ascii_case("gif"));
    if magic_gif || ext_gif {
        ImImageFormat::Gif
    } else {
        ImImageFormat::Standard
    }
}

fn inspect_chat_image_file(
    path: &Path,
    missing_msg: &str,
    empty_msg: &str,
    invalid_magic_msg: Option<&str>,
) -> Result<(u64, &'static str, &'static str, ImImageFormat, String)> {
    let metadata = path.metadata().map_err(|_| {
        DoudouError::new("IMAGE_NOT_FOUND", missing_msg)
            .with_details(json!({ "path": path.display().to_string() }))
    })?;
    if !metadata.is_file() {
        return Err(DoudouError::new("IMAGE_NOT_FOUND", missing_msg)
            .with_details(json!({ "path": path.display().to_string() })));
    }
    let size = metadata.len();
    if size == 0 {
        return Err(DoudouError::new("SEND_PAYLOAD_INVALID", empty_msg));
    }
    if size > MAX_CHAT_IMAGE_BYTES {
        return Err(DoudouError::new(
            "IMAGE_TOO_LARGE",
            format!("Image exceeds 50 MiB ({size} bytes > {MAX_CHAT_IMAGE_BYTES} bytes)."),
        )
        .with_details(json!({
            "path": path.display().to_string(),
            "size_bytes": size,
            "max_bytes": MAX_CHAT_IMAGE_BYTES,
        })));
    }
    let mut header = [0_u8; 32];
    let header_len = File::open(path)
        .and_then(|mut f| f.read(&mut header))
        .map_err(|e| {
            DoudouError::new(
                "IO_ERROR",
                format!("Failed reading image {}: {e}", path.display()),
            )
        })?;
    let (format_str, mime) = match (detect_image(&header[..header_len]), invalid_magic_msg) {
        (Ok(pair), _) => pair,
        (Err(_), Some(msg)) => {
            return Err(DoudouError::new("SEND_PAYLOAD_INVALID", msg)
                .with_details(json!({ "path": path.display().to_string() })));
        }
        (Err(_), None) => ("bin", "application/octet-stream"),
    };
    let im_format = detect_im_image_format(path, &header[..header_len]);
    let sha256 = sha256_file(path).map_err(|e| {
        DoudouError::new(
            "IO_ERROR",
            format!("Failed hashing image {}: {e}", path.display()),
        )
    })?;
    Ok((size, format_str, mime, im_format, sha256))
}

fn inspect_chat_video_file(
    path: &Path,
    missing_msg: &str,
    empty_msg: &str,
) -> Result<(u64, String)> {
    let metadata = path.metadata().map_err(|_| {
        DoudouError::new("VIDEO_FILE_NOT_FOUND", missing_msg)
            .with_details(json!({ "path": path.display().to_string() }))
    })?;
    if !metadata.is_file() {
        return Err(DoudouError::new("VIDEO_FILE_NOT_FOUND", missing_msg)
            .with_details(json!({ "path": path.display().to_string() })));
    }
    let size = metadata.len();
    if size == 0 {
        return Err(DoudouError::new("SEND_PAYLOAD_INVALID", empty_msg));
    }
    if size > MAX_CHAT_VIDEO_BYTES {
        return Err(DoudouError::new(
            "VIDEO_FILE_TOO_LARGE",
            format!("Video exceeds 4 GiB ({size} bytes > {MAX_CHAT_VIDEO_BYTES} bytes)."),
        )
        .with_details(json!({
            "path": path.display().to_string(),
            "size_bytes": size,
            "max_bytes": MAX_CHAT_VIDEO_BYTES,
        })));
    }
    let sha256 = sha256_file(path).map_err(|e| {
        DoudouError::new(
            "IO_ERROR",
            format!("Failed hashing video {}: {e}", path.display()),
        )
    })?;
    Ok((size, sha256))
}

async fn send_image(
    session: &mut ChromeSession,
    plan_id: &str,
    payload: &Value,
    target: &ChatTarget,
) -> Result<Value> {
    send_image_with_endpoints(session, plan_id, payload, target, None).await
}

async fn send_image_with_endpoints(
    session: &mut ChromeSession,
    plan_id: &str,
    payload: &Value,
    target: &ChatTarget,
    endpoints_override: Option<&VodUploadEndpoints>,
) -> Result<Value> {
    let path = Path::new(payload["image_path"].as_str().unwrap_or_default());
    let (_, _, _, format, actual_sha256) = match inspect_chat_image_file(
        path,
        "The confirmed image file is missing.",
        "The confirmed image file has changed.",
        None,
    ) {
        Ok(info) => info,
        Err(err)
            if matches!(
                err.code.as_str(),
                "SEND_PAYLOAD_INVALID" | "IMAGE_TOO_LARGE"
            ) =>
        {
            return Err(DoudouError::new(
                "PLAN_DRIFTED",
                "The confirmed image file has changed.",
            ));
        }
        Err(err) => return Err(err),
    };
    if payload.pointer("/image/sha256").and_then(Value::as_str) != Some(actual_sha256.as_str()) {
        return Err(DoudouError::new(
            "PLAN_DRIFTED",
            "The confirmed image file has changed.",
        ));
    }
    let reference = match &payload["reply"] {
        Value::Object(_) => Some(reply_reference(&payload["reply"])?),
        Value::Null if payload["mode"] != "image_reply" => None,
        _ => {
            return Err(DoudouError::new(
                "INVALID_PLAN",
                "Missing or invalid reply target.",
            ));
        }
    };
    let (envelope, ticket) = target.envelope_and_ticket(session).await?;
    session.ensure_origin(DOUYIN_ORIGIN, CHAT_PAGE_URL).await?;

    let config_path = web_path("im_upload_config").unwrap_or("/aweme/v1/web/im/upload/config/v2");
    let config_url = build_web_api_url(config_path, &[]);
    let config_resp = session
        .page_fetch(&FetchRequest::get_text(&config_url).with_timeout_ms(15_000))
        .await?;
    let config_json: Value = config_resp
        .body_text
        .as_deref()
        .filter(|_| config_resp.ok)
        .and_then(|s| serde_json::from_str(s).ok())
        .ok_or_else(|| {
            DoudouError::new(
                "UPLOAD_FAILED",
                "Failed to fetch IM image upload credentials.",
            )
            .with_details(json!({
                "stage": "im_upload_config",
                "http_status": config_resp.status,
            }))
        })?;
    let auth = parse_im_upload_config(&config_json)?;

    let uid = resolve_session_self_uid(session)
        .await
        .or_else(|| infer_self_uid(std::slice::from_ref(&payload["conversation"])))
        .unwrap_or_default();
    let endpoints = if let Some(custom) = endpoints_override {
        VodUploadEndpoints {
            vod_base: custom.vod_base.clone(),
            imagex_base: custom.imagex_base.clone(),
            region: custom.region.clone(),
            app_id: IM_UPLOAD_APP_ID.to_owned(),
            space_name: auth.space_name.clone(),
            image_service_id: custom.image_service_id.clone(),
            tos_scheme_override: custom.tos_scheme_override.clone(),
        }
    } else {
        VodUploadEndpoints {
            app_id: IM_UPLOAD_APP_ID.to_owned(),
            space_name: auth.space_name.clone(),
            ..Default::default()
        }
    };
    let client = reqwest::Client::builder()
        .redirect(reqwest::redirect::Policy::none())
        .connect_timeout(Duration::from_secs(15))
        .timeout(Duration::from_secs(60))
        .build()
        .map_err(|_| DoudouError::new("UPLOAD_FAILED", "Cannot initialize upload client."))?;
    let uploaded =
        upload_im_image_to_vod(&client, &endpoints, &auth.sts, &uid, path, format).await?;

    let client_id = client_message_id();
    let params = SendImageMessageParams {
        conversation_id: &target.id,
        conversation_type: target.kind,
        conversation_short_id: target.short_id,
        image: SendImagePayload {
            oid: &uploaded.oid,
            skey: &uploaded.skey,
            md5: &uploaded.md5,
            data_size: uploaded.data_size,
            cover_width: uploaded.cover_width,
            cover_height: uploaded.cover_height,
            awe_type: uploaded.awe_type,
        },
        ticket: &ticket,
        client_message_id: &client_id,
        reference,
    };
    let req = build_send_image_message_request(&envelope, &params, None)?;
    let (status, resp) = session
        .post_protobuf_once(SEND_ENDPOINT, &req)
        .await
        .map_err(DoudouError::mark_write_started)?;
    let mut receipt = send_receipt(plan_id, &client_id, &req, status, &resp, 0)
        .map_err(DoudouError::mark_write_started)?;
    if let Some(obj) = receipt.as_object_mut() {
        obj.insert(
            "image_upload".to_owned(),
            json!({
                "oid": uploaded.oid,
                "md5": uploaded.md5,
                "data_size": uploaded.data_size,
                "cover_width": uploaded.cover_width,
                "cover_height": uploaded.cover_height,
                "awe_type": uploaded.awe_type,
            }),
        );
    }
    Ok(receipt)
}

async fn send_video(
    session: &mut ChromeSession,
    plan_id: &str,
    payload: &Value,
    target: &ChatTarget,
) -> Result<Value> {
    send_video_with_endpoints(session, plan_id, payload, target, None).await
}

async fn send_video_with_endpoints(
    session: &mut ChromeSession,
    plan_id: &str,
    payload: &Value,
    target: &ChatTarget,
    endpoints_override: Option<&VodUploadEndpoints>,
) -> Result<Value> {
    let path = Path::new(payload["video_path"].as_str().unwrap_or_default());
    let (_, actual_video_sha256) = match inspect_chat_video_file(
        path,
        "The confirmed video file is missing.",
        "The confirmed video file has changed.",
    ) {
        Ok(info) => info,
        Err(err)
            if matches!(
                err.code.as_str(),
                "SEND_PAYLOAD_INVALID" | "VIDEO_FILE_TOO_LARGE"
            ) =>
        {
            return Err(DoudouError::new(
                "PLAN_DRIFTED",
                "The confirmed video file has changed.",
            ));
        }
        Err(err) => return Err(err),
    };
    if payload.pointer("/video/sha256").and_then(Value::as_str)
        != Some(actual_video_sha256.as_str())
    {
        return Err(DoudouError::new(
            "PLAN_DRIFTED",
            "The confirmed video file has changed.",
        ));
    }
    let cover_path_opt = payload
        .get("cover_path")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .map(PathBuf::from);
    if let Some(cover_path) = &cover_path_opt {
        let (_, _, _, _, actual_cover_sha256) = match inspect_chat_image_file(
            cover_path,
            "The confirmed video cover image is missing.",
            "The confirmed cover image file has changed.",
            None,
        ) {
            Ok(info) => info,
            Err(err)
                if matches!(
                    err.code.as_str(),
                    "SEND_PAYLOAD_INVALID" | "IMAGE_TOO_LARGE"
                ) =>
            {
                return Err(DoudouError::new(
                    "PLAN_DRIFTED",
                    "The confirmed cover image file has changed.",
                ));
            }
            Err(err) => return Err(err),
        };
        if payload.pointer("/cover/sha256").and_then(Value::as_str)
            != Some(actual_cover_sha256.as_str())
        {
            return Err(DoudouError::new(
                "PLAN_DRIFTED",
                "The confirmed cover image file has changed.",
            ));
        }
    }
    let reference = match &payload["reply"] {
        Value::Object(_) => Some(reply_reference(&payload["reply"])?),
        Value::Null if payload["mode"] != "video_reply" => None,
        _ => {
            return Err(DoudouError::new(
                "INVALID_PLAN",
                "Missing or invalid reply target.",
            ));
        }
    };
    let (envelope, ticket) = target.envelope_and_ticket(session).await?;
    session.ensure_origin(DOUYIN_ORIGIN, CHAT_PAGE_URL).await?;

    let config_path = web_path("im_upload_config").unwrap_or("/aweme/v1/web/im/upload/config/v2");
    let config_url = build_web_api_url(config_path, &[]);
    let config_resp = session
        .page_fetch(&FetchRequest::get_text(&config_url).with_timeout_ms(15_000))
        .await?;
    let config_json: Value = config_resp
        .body_text
        .as_deref()
        .filter(|_| config_resp.ok)
        .and_then(|s| serde_json::from_str(s).ok())
        .ok_or_else(|| {
            DoudouError::new(
                "UPLOAD_FAILED",
                "Failed to fetch IM video upload credentials.",
            )
            .with_details(json!({
                "stage": "im_upload_config",
                "http_status": config_resp.status,
            }))
        })?;
    let auth = parse_im_upload_config(&config_json)?;

    let uid = resolve_session_self_uid(session)
        .await
        .or_else(|| infer_self_uid(std::slice::from_ref(&payload["conversation"])))
        .unwrap_or_default();
    // Douyin Web's `@pc-im/im` uploader (`1904` / `61437`) ALWAYS uses `public_image_config`
    // STS & `public_image_config.space_name` for BOTH the encrypted video AND the check-pic
    // STS (with `inner_image_config.space_name` as the check-pic space). Using `video_config`
    // uploads the video into the wrong VOD space and causes `imapi` to reject `type=30` with 500.
    let video_sts = &auth.sts;
    let video_space = auth.space_name.clone();
    let endpoints = if let Some(custom) = endpoints_override {
        VodUploadEndpoints {
            vod_base: custom.vod_base.clone(),
            imagex_base: custom.imagex_base.clone(),
            region: custom.region.clone(),
            app_id: IM_UPLOAD_APP_ID.to_owned(),
            space_name: video_space,
            image_service_id: custom.image_service_id.clone(),
            tos_scheme_override: custom.tos_scheme_override.clone(),
        }
    } else {
        VodUploadEndpoints {
            app_id: IM_UPLOAD_APP_ID.to_owned(),
            space_name: video_space,
            ..Default::default()
        }
    };
    let client = reqwest::Client::builder()
        .redirect(reqwest::redirect::Policy::none())
        .connect_timeout(Duration::from_secs(15))
        .timeout(Duration::from_secs(120))
        .build()
        .map_err(|_| DoudouError::new("UPLOAD_FAILED", "Cannot initialize upload client."))?;
    let check_pic = cover_path_opt
        .as_deref()
        .zip(auth.inner_image_space.as_deref())
        .map(|(p, space)| (space, p));
    let uploaded =
        upload_im_video_to_vod(&client, &endpoints, video_sts, &uid, path, check_pic).await?;

    let client_id = client_message_id();
    let params = SendVideoMessageParams {
        conversation_id: &target.id,
        conversation_type: target.kind,
        conversation_short_id: target.short_id,
        video: SendVideoPayload {
            tkey: &uploaded.tkey,
            skey: &uploaded.skey,
            md5: &uploaded.md5,
            poster_oid: &uploaded.poster_oid,
            poster_skey: &uploaded.poster_skey,
            poster_md5: &uploaded.poster_md5,
            width: uploaded.width,
            height: uploaded.height,
            check_pics: &uploaded.check_pics,
        },
        ticket: &ticket,
        client_message_id: &client_id,
        reference,
    };
    let req = build_send_video_message_request(&envelope, &params, None)?;
    let (status, resp) = session
        .post_protobuf_once(SEND_ENDPOINT, &req)
        .await
        .map_err(DoudouError::mark_write_started)?;
    let mut receipt = send_receipt(plan_id, &client_id, &req, status, &resp, 0).map_err(|err| {
        let mut details = err
            .details
            .as_ref()
            .and_then(Value::as_object)
            .cloned()
            .unwrap_or_default();
        details.insert(
            "video_upload".to_owned(),
            json!({
                "tkey": uploaded.tkey,
                "skey_len": uploaded.skey.len(),
                "poster_oid": uploaded.poster_oid,
                "poster_skey_len": uploaded.poster_skey.len(),
                "width": uploaded.width,
                "height": uploaded.height,
                "check_pics": uploaded.check_pics,
            }),
        );
        DoudouError::new(err.code, err.message)
            .with_details(Value::Object(details))
            .mark_write_started()
    })?;
    if let Some(obj) = receipt.as_object_mut() {
        obj.insert(
            "video_upload".to_owned(),
            json!({
                "tkey": uploaded.tkey,
                "md5": uploaded.md5,
                "poster_oid": uploaded.poster_oid,
                "width": uploaded.width,
                "height": uploaded.height,
                "check_pics": uploaded.check_pics,
            }),
        );
    }
    Ok(receipt)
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

pub(super) fn value_as_string(value: Option<&Value>) -> String {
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
    let is_image_mode = matches!(mode, "image" | "image_reply");
    let is_video_mode = matches!(mode, "video" | "video_reply");
    let expected_type: u64 = if is_image_mode {
        27
    } else if is_video_mode {
        30
    } else {
        7
    };

    let text_match = message.is_some_and(|msg| {
        if is_image_mode || is_video_mode {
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
    let image_oid_match = if is_image_mode {
        match (
            result
                .pointer("/image_upload/oid")
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty()),
            message
                .and_then(|msg| msg.pointer("/content/resource_url/oid"))
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty()),
        ) {
            (Some(expected), Some(actual)) => expected == actual,
            _ => true,
        }
    } else {
        true
    };
    let video_tkey_match = if is_video_mode {
        match (
            result
                .pointer("/video_upload/tkey")
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty()),
            message
                .and_then(|msg| {
                    msg.pointer("/content/video/tkey")
                        .or_else(|| msg.pointer("/content/tkey"))
                })
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty()),
        ) {
            (Some(expected), Some(actual)) => expected == actual,
            _ => true,
        }
    } else {
        true
    };
    let conv_match = message.is_some_and(|msg| {
        value_as_string(msg.get("conversation_id"))
            == value_as_string(payload.pointer("/conversation/conversation_id"))
    });
    let delivery_matched = !server_id.is_empty()
        && matches.len() == 1
        && conv_match
        && msg_type_match
        && text_match
        && reference_match
        && image_oid_match
        && video_tkey_match;

    let im_callback_status_code = message
        .and_then(|msg| msg.pointer("/ext/im_callback_status_code"))
        .and_then(|v| {
            v.as_i64()
                .or_else(|| v.as_str()?.trim().parse::<i64>().ok())
        })
        .or_else(|| {
            result
                .pointer("/verification/check_message_status_code")
                .and_then(Value::as_i64)
        });
    let s_visible = message
        .and_then(|msg| msg.pointer("/ext/s:visible"))
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(ToOwned::to_owned);
    let visible_code = message
        .and_then(|msg| msg.pointer("/ext/visible_code"))
        .map(|v| value_as_string(Some(v)))
        .filter(|s| !s.trim().is_empty());
    let sender_uid = message
        .map(|msg| value_as_string(msg.pointer("/sender/uid")))
        .unwrap_or_default();
    let visible_uids: Vec<&str> = s_visible
        .as_deref()
        .map(|raw| {
            raw.split(',')
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .collect()
        })
        .unwrap_or_default();
    let s_visible_self_only = !visible_uids.is_empty()
        && visible_uids.len() == 1
        && (sender_uid.is_empty() || visible_uids[0] == sender_uid);
    let visible_code_self_only = visible_code.as_deref() == Some("1");
    let callback_shadow_muted = im_callback_status_code == Some(7523);
    let self_only = s_visible_self_only || visible_code_self_only || callback_shadow_muted;
    let callback_status_ok = im_callback_status_code.is_none_or(|code| code == 0);
    let passed = delivery_matched && !self_only && callback_status_ok;

    json!({
        "passed": passed,
        "delivery_matched": delivery_matched,
        "server_message_id": server_id,
        "matches": matches.len(),
        "message_type_match": msg_type_match,
        "text_match": text_match,
        "reference_match": reference_match,
        "image_oid_match": image_oid_match,
        "video_tkey_match": video_tkey_match,
        "self_only": self_only,
        "visibility_ok": !self_only,
        "callback_status_ok": callback_status_ok,
        "im_callback_status_code": im_callback_status_code,
        "visible_code": visible_code,
        "s_visible": s_visible,
    })
}

fn property_key_has_user(property_list: Option<&Value>, key: &str, uid: &str) -> bool {
    let Some(map) = property_list.and_then(Value::as_object) else {
        return false;
    };
    let has_in_key = |k: &str| {
        map.get(k)
            .and_then(|g| g.get("items"))
            .and_then(Value::as_array)
            .is_some_and(|items| {
                items.iter().any(|item| {
                    item.get("uid")
                        .and_then(Value::as_str)
                        .or_else(|| item.get("idempotent_id").and_then(Value::as_str))
                        == Some(uid)
                })
            })
    };
    if has_in_key(key) {
        return true;
    }
    key == DEFAULT_LIKE_PROPERTY_KEY && has_in_key("e:love")
}

/// Verify that a liked/unliked chat message shows the expected reaction state in `property_list`.
pub fn verify_like_readback(payload: &Value, messages: &[Value]) -> Value {
    let message_id = value_as_string(payload.pointer("/message/message_id"));
    let self_uid = value_as_string(payload.get("self_uid"));
    let remove = payload
        .get("remove")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let property_key = payload
        .get("property_key")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .unwrap_or(DEFAULT_LIKE_PROPERTY_KEY);
    let matches: Vec<&Value> = messages
        .iter()
        .filter(|item| value_as_string(item.get("message_id")) == message_id)
        .collect();
    let present = matches.len() == 1
        && matches[0]
            .get("property_list")
            .is_some_and(|props| property_key_has_user(Some(props), property_key, &self_uid));
    let passed = matches.len() == 1 && (if remove { !present } else { present });
    json!({
        "passed": passed,
        "message_id": message_id,
        "matches": matches.len(),
        "self_uid": self_uid,
        "property_key": property_key,
        "remove": remove,
        "user_liked": present,
    })
}

async fn direct_readback_message(
    session: &mut ChromeSession,
    home: &Path,
    data_root: &Path,
    profile: &str,
    conversation: &Value,
    target_mid: &str,
) -> Option<(&'static str, Vec<Value>)> {
    let conv_id = value_as_string(conversation.get("conversation_id"));
    let short_id = conversation
        .get("conversation_short_id")
        .and_then(|v| v.as_u64().or_else(|| v.as_str()?.parse().ok()))
        .unwrap_or(0);
    let conv_type = conversation
        .get("conversation_type")
        .and_then(Value::as_u64)
        .unwrap_or(1);
    let inbox_type = conversation
        .get("inbox_type")
        .and_then(Value::as_u64)
        .or_else(|| {
            conversation
                .pointer("/core_info/inbox_type")
                .and_then(Value::as_u64)
        });
    let (raw_envelope, _) = ensure_im_envelope_and_tickets(session).await.ok()?;
    let envelope = apply_target_inbox_type(raw_envelope, inbox_type);
    let conv_ref = ConversationRef {
        conversation_id: &conv_id,
        conversation_short_id: short_id,
        conversation_type: conv_type,
    };

    // 1. Direct single-message lookup via cmd 211 (GET_MESSAGE_BY_ID), which works across both
    //    stranger and freshly upgraded established conversations.
    if let Ok(msg_id_num) = target_mid.parse::<u64>()
        && msg_id_num > 0
        && let Ok(req) = build_get_message_by_id_request(&envelope, &conv_ref, msg_id_num, None)
        && let Some(ep) = im_endpoint(GET_MESSAGE_BY_ID_CMD)
        && let Ok((200, resp)) = session.post_protobuf(ep, &req).await
        && let Ok(parsed) = parse_get_message_by_id_response(&resp)
        && parsed["protobuf_status"].as_i64() == Some(0)
        && let Some(msg) = parsed.get("message").filter(|v| v.is_object())
        && value_as_string(msg.get("message_id")) == target_mid
    {
        let msgs = vec![msg.clone()];
        let _ = merge_messages_with_existing(home, data_root, profile, conversation, &msgs, None);
        return Some(("get_message_by_id", msgs));
    }

    // 2. Fallback to cmd 301 (GET_MESSAGES_BY_CONVERSATION): replying to a stranger message
    //    request upgrades the thread to established (`50010 MODE_CHANGE`), so cmd 1002 may
    //    return empty while cmd 301 immediately contains the sent message.
    let body = messages_request(&conv_id, conv_type, short_id, 0, 20, 1);
    if let Ok(req) = build_command_request(&envelope, 301, &body, None)
        && let Ok((200, resp)) = session.post_protobuf(GET_MESSAGES_ENDPOINT, &req).await
        && let Ok(im_resp) = response_body(&resp, 301)
        && im_resp.gateway.is_none()
        && im_resp.status == 0
        && let Some(payload) = im_resp.body
    {
        let extracted = extract_messages(&payload, &conv_id);
        if extracted
            .iter()
            .any(|m| value_as_string(m.get("message_id")) == target_mid)
        {
            let _ = merge_messages_with_existing(
                home,
                data_root,
                profile,
                conversation,
                &extracted,
                None,
            );
            return Some(("established_messages_fallback", extracted));
        }
    }

    None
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
    Box::pin(async move {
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
        let is_request = conversation.get("inbox").and_then(Value::as_str) == Some("request");

        let run_result = {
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
                        Ok(run)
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
                        .await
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
                .await
            }
        };

        let found_in_collect = run_result
            .as_ref()
            .ok()
            .and_then(|run| run.get("target_message_found").and_then(Value::as_bool))
            .unwrap_or(false);

        if let Some(mid) = target_mid
            && (!found_in_collect)
            && (is_request || run_result.is_ok())
        {
            let mut guard = session.lock().await;
            if let Some((source, msgs)) =
                direct_readback_message(&mut guard, home, data_root, profile, conversation, mid)
                    .await
            {
                let mut run = run_result.unwrap_or_else(|_| json!({}));
                if let Some(obj) = run.as_object_mut() {
                    obj.insert("target_message_found".to_owned(), json!(true));
                    obj.insert("readback_source".to_owned(), json!(source));
                }
                return Ok((run, msgs));
            }
        }

        let run = run_result?;
        if target_mid.is_some() && !found_in_collect {
            return Ok((run, Vec::new()));
        }
        let stored = read_messages(home, data_root, profile, conversation)?;
        Ok((run, stored))
    })
    .await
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

/// Create a confirmation-required write plan for sending a chat text, reply, image, video, or `@mention` message.
pub async fn plan_send(
    session: &Arc<AsyncMutex<ChromeSession>>,
    home: &Path,
    data_root: &Path,
    profile: &str,
    params: &Value,
) -> Result<Value> {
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
        match resolve_conversation_by_id(convs, target) {
            Ok(conv) => conv,
            Err(err) if err.code == "RECIPIENT_NOT_FOUND" => {
                let mut guard = session.lock().await;
                fetch_live_conversation_by_id(&mut guard, target, convs)
                    .await
                    .ok_or(err)?
            }
            Err(err) => return Err(err),
        }
    } else {
        resolve_conversation(convs, target)?
    };
    annotate_display_name_duplicates(&mut conversation, convs);

    let has_mentions = params
        .get("at")
        .and_then(Value::as_array)
        .is_some_and(|arr| {
            arr.iter()
                .filter_map(Value::as_str)
                .any(|s| !s.trim().trim_start_matches('@').is_empty())
        });
    if has_mentions {
        let is_group = conversation
            .get("conversation_type")
            .and_then(Value::as_u64)
            == Some(2)
            || conversation.get("kind").and_then(Value::as_str) == Some("group");
        if !is_group {
            return Err(DoudouError::new(
                "MENTION_REQUIRES_GROUP",
                "Group @mentions are only supported in group conversations.",
            ));
        }
        let needs_hydration = conversation
            .pointer("/participants/has_more")
            .and_then(Value::as_bool)
            .unwrap_or(false)
            || conversation
                .pointer("/participants/participants")
                .and_then(Value::as_array)
                .is_none_or(|parts| {
                    parts.is_empty()
                        || parts.iter().any(|p| {
                            let has_sec_uid = p
                                .get("sec_uid")
                                .and_then(Value::as_str)
                                .is_some_and(|s| !s.trim().is_empty());
                            let has_name = ["nickname", "display_name", "alias", "name"]
                                .iter()
                                .any(|k| {
                                    p.get(*k)
                                        .and_then(Value::as_str)
                                        .is_some_and(|s| !s.trim().is_empty())
                                });
                            has_sec_uid && !has_name
                        })
                });
        if needs_hydration {
            let mut guard = session.lock().await;
            hydrate_group_participants(&mut guard, home, data_root, profile, &mut conversation)
                .await?;
        }
    }

    plan_send_for_conversation(home, data_root, profile, &conversation, params)
}

fn find_inline_mention_pos(
    base_text: &str,
    nickname: &str,
    token: &str,
    all_member_names: &[String],
    claimed_ranges: &[(usize, usize)],
) -> Option<(usize, usize)> {
    let nick_ends_ascii_word = nickname
        .chars()
        .next_back()
        .is_some_and(|ch| ch.is_ascii_alphanumeric() || ch == '_');
    let mut search_from = 0usize;
    while search_from < base_text.len() {
        let rel = base_text[search_from..].find(token)?;
        let start = search_from + rel;
        let end = start + token.len();
        search_from = start + 1;
        while search_from < base_text.len() && !base_text.is_char_boundary(search_from) {
            search_from += 1;
        }

        if claimed_ranges
            .iter()
            .any(|&(c_start, c_end)| start < c_end && c_start < end)
        {
            continue;
        }

        // Reject mid-email or mid-handle `@` such as `bob@Alice.com`.
        if base_text[..start]
            .chars()
            .next_back()
            .is_some_and(|ch| ch.is_ascii_alphanumeric() || ch == '_')
        {
            continue;
        }

        // Reject ASCII handle continuations such as `@Alice` inside `@Alice123` or `@Alice_2`.
        if nick_ends_ascii_word
            && base_text[end..]
                .chars()
                .next()
                .is_some_and(|ch| ch.is_ascii_alphanumeric() || ch == '_')
        {
            continue;
        }

        // Reject matching the prefix of a longer known group-member name (e.g. `@小王` inside `@小王总`).
        let after_at = &base_text[start + 1..];
        let matches_longer_member = all_member_names.iter().any(|other| {
            if other.len() <= nickname.len() || !after_at.starts_with(other.as_str()) {
                return false;
            }
            let other_ends_ascii = other
                .chars()
                .next_back()
                .is_some_and(|ch| ch.is_ascii_alphanumeric() || ch == '_');
            !other_ends_ascii
                || !after_at[other.len()..]
                    .chars()
                    .next()
                    .is_some_and(|ch| ch.is_ascii_alphanumeric() || ch == '_')
        });
        if matches_longer_member {
            continue;
        }

        let has_trailing_space = base_text[end..].starts_with(' ');
        let claimed_end = end + usize::from(has_trailing_space);
        return Some((start, claimed_end));
    }
    None
}

fn resolve_group_mentions(
    conversation: &Value,
    raw_at: &[String],
    base_text: &str,
) -> Result<(String, Vec<Value>)> {
    let is_group = conversation
        .get("conversation_type")
        .and_then(Value::as_u64)
        == Some(2)
        || conversation.get("kind").and_then(Value::as_str) == Some("group");
    if !is_group {
        return Err(DoudouError::new(
            "MENTION_REQUIRES_GROUP",
            "Group @mentions are only supported in group conversations.",
        ));
    }
    let participants = conversation
        .pointer("/participants/participants")
        .and_then(Value::as_array)
        .map_or(&[][..], Vec::as_slice);

    let mut all_member_names: Vec<String> = Vec::new();
    for p in participants {
        for key in ["alias", "nickname", "display_name", "remark_name", "name"] {
            if let Some(val) = p
                .get(key)
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
                && !all_member_names.iter().any(|existing| existing == val)
            {
                all_member_names.push(val.to_owned());
            }
        }
    }

    let mut resolved = Vec::new();
    for query in raw_at {
        let q = query.trim().trim_start_matches('@');
        if q.is_empty() {
            continue;
        }
        let mut matched: Option<(u64, String)> = None;
        let mut exact_matches: Vec<(u64, String)> = Vec::new();
        for p in participants {
            let uid = p
                .get("uid")
                .and_then(|v| v.as_u64().or_else(|| v.as_str()?.parse().ok()));
            let Some(uid) = uid else { continue };
            let name = [
                "alias",
                "nickname",
                "display_name",
                "remark_name",
                "name",
                "unique_id",
            ]
            .iter()
            .find_map(|k| {
                p.get(*k)
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
            })
            .map_or_else(|| uid.to_string(), str::to_owned);
            let sec_uid_matches = p
                .get("sec_uid")
                .and_then(Value::as_str)
                .map(str::trim)
                .is_some_and(|s| !s.is_empty() && s == q);
            if uid.to_string() == q || sec_uid_matches {
                matched = Some((uid, name));
                break;
            }
            let candidates = [
                p.get("alias").and_then(Value::as_str),
                p.get("nickname").and_then(Value::as_str),
                p.get("display_name").and_then(Value::as_str),
                p.get("remark_name").and_then(Value::as_str),
                p.get("name").and_then(Value::as_str),
                p.get("unique_id").and_then(Value::as_str),
            ];
            if candidates.iter().flatten().any(|c| c.trim() == q)
                && !exact_matches
                    .iter()
                    .any(|(existing_uid, _)| *existing_uid == uid)
            {
                exact_matches.push((uid, name));
            }
        }
        if matched.is_none() {
            if exact_matches.len() == 1 {
                matched = exact_matches.into_iter().next();
            } else if exact_matches.len() > 1 {
                return Err(DoudouError::new(
                    "MENTION_TARGET_AMBIGUOUS",
                    format!("Multiple group members matched @{q}; pass an explicit numeric UID."),
                ));
            } else if participants.is_empty()
                && let Ok(uid) = q.parse::<u64>()
                && uid > 0
            {
                matched = Some((uid, uid.to_string()));
            } else {
                return Err(DoudouError::new(
                    "MENTION_TARGET_NOT_FOUND",
                    format!("Could not find group member @{q} in conversation participants."),
                ));
            }
        }
        if let Some(pair) = matched {
            if !all_member_names.iter().any(|existing| existing == &pair.1) {
                all_member_names.push(pair.1.clone());
            }
            resolved.push(pair);
        }
    }

    let mut match_order: Vec<usize> = (0..resolved.len()).collect();
    match_order.sort_by(|&a, &b| {
        resolved[b]
            .1
            .len()
            .cmp(&resolved[a].1.len())
            .then_with(|| a.cmp(&b))
    });
    let mut inline_matches: Vec<Option<(usize, bool)>> = vec![None; resolved.len()];
    let mut claimed_ranges: Vec<(usize, usize)> = Vec::new();
    for idx in match_order {
        let nickname = &resolved[idx].1;
        let token = format!("@{nickname}");
        if let Some((byte_pos, claimed_end)) = find_inline_mention_pos(
            base_text,
            nickname,
            &token,
            &all_member_names,
            &claimed_ranges,
        ) {
            claimed_ranges.push((byte_pos, claimed_end));
            let has_trailing_space = claimed_end > byte_pos + token.len();
            inline_matches[idx] = Some((byte_pos, has_trailing_space));
        }
    }

    let mut prefix = String::new();
    let mut mentions_json = Vec::with_capacity(resolved.len());
    let mut utf16_cursor: usize = 0;
    for (idx, (uid, nickname)) in resolved.into_iter().enumerate() {
        let token = format!("@{nickname}");
        let len_utf16 = token.encode_utf16().count();
        if let Some((byte_pos, has_trailing_space)) = inline_matches[idx] {
            let loc_utf16 = base_text[..byte_pos].encode_utf16().count();
            let span_len = len_utf16 + usize::from(has_trailing_space);
            mentions_json.push(json!({
                "uid": uid.to_string(),
                "nickname": nickname,
                "location": loc_utf16,
                "length": span_len,
                "prefixed": false,
            }));
        } else {
            let span_len = len_utf16 + 1;
            mentions_json.push(json!({
                "uid": uid.to_string(),
                "nickname": nickname,
                "location": utf16_cursor,
                "length": span_len,
                "prefixed": true,
            }));
            prefix.push_str(&token);
            prefix.push(' ');
            utf16_cursor += span_len;
        }
    }
    let prefix_utf16 = prefix.encode_utf16().count();
    for item in &mut mentions_json {
        if item["prefixed"] == false {
            let orig = item["location"].as_u64().unwrap_or(0) as usize;
            item["location"] = json!(orig + prefix_utf16);
        }
        if let Some(obj) = item.as_object_mut() {
            obj.remove("prefixed");
        }
    }
    let final_text = if prefix.is_empty() {
        base_text.to_owned()
    } else {
        format!("{prefix}{base_text}")
    };
    Ok((final_text, mentions_json))
}

/// Create a send plan given an already-resolved `conversation` record (useful for direct testing).
pub fn plan_send_for_conversation(
    home: &Path,
    data_root: &Path,
    profile: &str,
    conversation: &Value,
    params: &Value,
) -> Result<Value> {
    let is_stranger_request = conversation.get("inbox").and_then(Value::as_str) == Some("request");
    let text = params
        .get("text")
        .and_then(Value::as_str)
        .filter(|s| !s.trim().is_empty());
    let image = params
        .get("image")
        .and_then(Value::as_str)
        .filter(|s| !s.trim().is_empty());
    let video = params
        .get("video")
        .and_then(Value::as_str)
        .filter(|s| !s.trim().is_empty());
    let payload_kinds =
        usize::from(text.is_some()) + usize::from(image.is_some()) + usize::from(video.is_some());
    if payload_kinds != 1 {
        return Err(DoudouError::new(
            "SEND_PAYLOAD_INVALID",
            "Exactly one of text, image, or video is required.",
        ));
    }
    let raw_at: Vec<String> = params
        .get("at")
        .and_then(Value::as_array)
        .map(|arr| {
            arr.iter()
                .filter_map(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_owned)
                .collect()
        })
        .unwrap_or_default();
    if !raw_at.is_empty() && text.is_none() {
        return Err(DoudouError::new(
            "SEND_PAYLOAD_INVALID",
            "Group @mentions (--at) require a --text message.",
        ));
    }
    if is_stranger_request && (image.is_some() || video.is_some() || !raw_at.is_empty()) {
        return Err(DoudouError::new(
            "STRANGER_WRITE_UNSUPPORTED",
            "Message requests only support text and reply sends; image, video, and group mentions are unsupported.",
        ));
    }

    let base_mode = if image.is_some() {
        "image"
    } else if video.is_some() {
        "video"
    } else {
        "text"
    };
    let mut payload = json!({
        "conversation": conversation,
        "mode": base_mode,
    });
    if is_stranger_request && let Some(obj) = payload.as_object_mut() {
        obj.insert("stranger_request".to_owned(), json!(true));
        obj.insert(
            "platform_note".to_owned(),
            json!("Replying to a stranger message request submits cmd 100 directly and may upgrade the thread to established; Douyin platform anti-spam/single-message limits still apply."),
        );
    }

    if let Some(image_raw) = image {
        let source = absolutize_path(&expand_tilde(Path::new(image_raw)));
        let (size_bytes, format, mime, _, sha256) = inspect_chat_image_file(
            &source,
            "The image file does not exist.",
            "The image file is empty.",
            Some(
                "Unsupported or unrecognized image format (expected PNG, JPEG, GIF, WebP, or HEIC).",
            ),
        )?;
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
                    "bytes": size_bytes,
                    "format": format,
                    "mime": mime,
                    "sha256": sha256,
                }),
            );
        }
    } else if let Some(video_raw) = video {
        let source = absolutize_path(&expand_tilde(Path::new(video_raw)));
        let (video_size_bytes, video_sha256) = inspect_chat_video_file(
            &source,
            "The video file does not exist.",
            "The video file is empty.",
        )?;
        let name = source
            .file_name()
            .and_then(|n| n.to_str())
            .unwrap_or("video.mp4");
        if let Some(obj) = payload.as_object_mut() {
            obj.insert("video_path".to_owned(), json!(source.display().to_string()));
            obj.insert(
                "video".to_owned(),
                json!({
                    "name": name,
                    "bytes": video_size_bytes,
                    "sha256": video_sha256,
                }),
            );
        }
        if let Some(cover_raw) = params
            .get("cover")
            .and_then(Value::as_str)
            .filter(|s| !s.trim().is_empty())
        {
            let cover_src = absolutize_path(&expand_tilde(Path::new(cover_raw)));
            let (cover_size_bytes, cformat, cmime, _, cover_sha256) = inspect_chat_image_file(
                &cover_src,
                "The cover image file does not exist.",
                "The cover image file is empty.",
                Some("Unsupported or unrecognized cover image format."),
            )?;
            if let Some(obj) = payload.as_object_mut() {
                obj.insert(
                    "cover_path".to_owned(),
                    json!(cover_src.display().to_string()),
                );
                obj.insert(
                    "cover".to_owned(),
                    json!({
                        "bytes": cover_size_bytes,
                        "format": cformat,
                        "mime": cmime,
                        "sha256": cover_sha256,
                    }),
                );
            }
        }
    } else if let Some(text_str) = text {
        let (final_text, mentions) = if raw_at.is_empty() {
            (text_str.to_owned(), Vec::new())
        } else {
            resolve_group_mentions(conversation, &raw_at, text_str)?
        };
        if let Some(obj) = payload.as_object_mut() {
            obj.insert("text".to_owned(), json!(final_text));
            if !mentions.is_empty() {
                obj.insert("mentions".to_owned(), Value::Array(mentions));
            }
        }
    }

    if let Some(reply_query) = params
        .get("reply")
        .and_then(Value::as_str)
        .filter(|s| !s.trim().is_empty())
    {
        let mut messages = read_messages(home, data_root, profile, conversation)?;
        if messages.is_empty()
            && is_stranger_request
            && let Some(summary) = conversation.get("last_message").filter(|v| v.is_object())
            && !value_as_string(summary.get("message_id")).is_empty()
        {
            messages.push(summary.clone());
        }
        let target_msg = resolve_message(&messages, reply_query)?;
        let reply_mode = match base_mode {
            "image" => "image_reply",
            "video" => "video_reply",
            _ => "reply",
        };
        if let Some(obj) = payload.as_object_mut() {
            obj.insert(
                "reply".to_owned(),
                json!({
                    "message_id": target_msg.get("message_id").cloned().unwrap_or(Value::Null),
                    "index_in_conversation": target_msg.get("index_in_conversation").cloned().unwrap_or(Value::Null),
                    "text": target_msg["text"],
                    "message_type": target_msg["message_type"],
                    "content": target_msg["content"],
                    "sender": target_msg.get("sender").cloned().unwrap_or(Value::Null),
                    "reference_info": target_msg.get("reference_info").cloned().unwrap_or(Value::Null),
                }),
            );
            obj.insert("mode".to_owned(), json!(reply_mode));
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

pub(super) async fn execute_chat_plan<F, Fut>(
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
            "This stored plan uses a legacy DOM group mention and can no longer be executed; create a new plan.",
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
                if matches!(
                    result["status"].as_str(),
                    Some("already_liked" | "already_unliked")
                ) {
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
    let delivery_matched = readback
        .get("delivery_matched")
        .and_then(Value::as_bool)
        .unwrap_or(passed);
    let self_only = readback
        .get("self_only")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let callback_status_ok = readback
        .get("callback_status_ok")
        .and_then(Value::as_bool)
        .unwrap_or(true);
    let im_callback_status_code = readback
        .get("im_callback_status_code")
        .cloned()
        .unwrap_or(Value::Null);
    let visible_code = readback.get("visible_code").cloned().unwrap_or(Value::Null);
    let s_visible = readback.get("s_visible").cloned().unwrap_or(Value::Null);

    if let Some(obj) = result.as_object_mut() {
        let ver = obj
            .entry("verification".to_owned())
            .or_insert_with(|| json!({}));
        if let Some(ver_obj) = ver.as_object_mut() {
            ver_obj.insert("protocol_recheck".to_owned(), readback.clone());
            ver_obj.insert("self_only".to_owned(), json!(self_only));
            if !im_callback_status_code.is_null() {
                ver_obj.insert(
                    "im_callback_status_code".to_owned(),
                    im_callback_status_code.clone(),
                );
            }
            if !visible_code.is_null() {
                ver_obj.insert("visible_code".to_owned(), visible_code.clone());
            }
            if !s_visible.is_null() {
                ver_obj.insert("s_visible".to_owned(), s_visible.clone());
            }
        }
    }

    if delivery_matched && (!passed || self_only || !callback_status_ok) {
        let (status_label, warning_code, warning_message) = if self_only {
            (
                "sent_self_only",
                "MESSAGE_VISIBLE_TO_SELF_ONLY",
                "Douyin persisted the message but restricted visibility to the sender only (shadow-muted via im_callback_status_code=7523 / s:visible / visible_code=1); other participants cannot see it.",
            )
        } else {
            (
                "sent_restricted",
                "MESSAGE_CALLBACK_RESTRICTED",
                "Douyin persisted the message with a non-zero im_callback_status_code; delivery or visibility may be restricted.",
            )
        };
        if let Some(obj) = result.as_object_mut() {
            obj.insert("status".to_owned(), json!(status_label));
            obj.insert("warning_code".to_owned(), json!(warning_code));
            obj.insert("warning_message".to_owned(), json!(warning_message));
            if let Some(ver_obj) = obj.get_mut("verification").and_then(Value::as_object_mut) {
                ver_obj.insert("passed".to_owned(), json!(false));
                ver_obj.insert("warning_code".to_owned(), json!(warning_code));
            }
        }
        return Ok(result);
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
    Box::pin(async move {
        let target = ChatTarget::from_plan(payload)?;
        let result = {
            let mut guard = session.lock().await;
            match payload["mode"].as_str().unwrap_or("text") {
                "text" | "reply" => send_text(&mut guard, plan_id, payload, &target).await?,
                "image" | "image_reply" => {
                    send_image(&mut guard, plan_id, payload, &target).await?
                }
                "video" | "video_reply" => {
                    send_video(&mut guard, plan_id, payload, &target).await?
                }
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
    })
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
    let remove = params
        .get("remove")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let property_key = params
        .get("property_key")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or(DEFAULT_LIKE_PROPERTY_KEY);
    let already_present =
        property_key_has_user(message.get("property_list"), property_key, &self_uid);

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
            "property_key": property_key,
            "remove": remove,
            "already_liked": if remove { !already_present } else { already_present },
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
    let remove = plan
        .payload
        .get("remove")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let property_key = plan
        .payload
        .get("property_key")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .unwrap_or(DEFAULT_LIKE_PROPERTY_KEY);
    let (envelope, ticket) = target.envelope_and_ticket(session).await?;
    let params = SetPropertyParams {
        conversation_id: &target.id,
        conversation_type: target.kind,
        conversation_short_id: target.short_id,
        server_message_id: message_id,
        client_message_id: client_id,
        ticket: &ticket,
        property_key,
        idempotent_id: uid,
        remove,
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
        json!({"status": if remove { "unliked" } else { "liked" }, "plan_id": plan.plan_id,
        "property_key": property_key, "remove": remove,
        "dom_operations": 0, "protocol_direct": true,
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
        |plan| Box::pin(like_and_read_back(session, home, data_root, profile, plan)),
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
        let remove = plan
            .payload
            .get("remove")
            .and_then(Value::as_bool)
            .unwrap_or(false);
        return Ok(json!({
            "status": if remove { "already_unliked" } else { "already_liked" },
            "plan_id": plan.plan_id,
            "dom_operations": 0,
            "network": {"requests": [], "responses": []},
            "verification": {"passed": true, "already_liked": !remove, "already_unliked": remove, "source": "protocol_plan"}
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
        encode_fields, get_field, parse_send_request, string_field, text_value, varint_field,
    };
    use doudou_storage::{
        PlanStatus, create_profile, merge_messages, write_conversation_index,
        write_session_index_snapshot,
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

        fn readback_with_type(&self, msg_type: u64, content: &str, extra: &[Field]) {
            let mut fields = vec![
                string_field(1, "chat"),
                varint_field(3, 42),
                varint_field(6, msg_type),
                string_field(8, content),
                varint_field(10, 1_700_000_000_000),
            ];
            fields.extend_from_slice(extra);
            self.respond(
                crate::reads::chat::GET_MESSAGES_ENDPOINT,
                &wire_response(301, &[bytes_field(1, encode_fields(&fields))]),
            );
        }

        fn readback(&self, extra: &[Field]) {
            self.readback_with_type(7, r#"{"text":"hello"}"#, extra);
        }

        async fn execute(&self, plan: &WritePlan) -> Result<Value> {
            let args = json!({"plan_id":plan.plan_id});
            if plan.operation == "chat.message.like" {
                execute_like(&self.session, &self.home, &self.root, "test", &args).await
            } else {
                execute_send(&self.session, &self.home, &self.root, "test", &args).await
            }
        }

        async fn execute_image_with_endpoints(
            &self,
            plan: &WritePlan,
            endpoints: &VodUploadEndpoints,
        ) -> Result<Value> {
            execute_send_with(&self.home, &self.root, "test", &plan.plan_id, |confirmed| {
                let session = Arc::clone(&self.session);
                let home = self.home.clone();
                let root = self.root.clone();
                let endpoints = VodUploadEndpoints {
                    vod_base: endpoints.vod_base.clone(),
                    imagex_base: endpoints.imagex_base.clone(),
                    region: endpoints.region.clone(),
                    app_id: endpoints.app_id.clone(),
                    space_name: endpoints.space_name.clone(),
                    image_service_id: endpoints.image_service_id.clone(),
                    tos_scheme_override: endpoints.tos_scheme_override.clone(),
                };
                async move {
                    let target = ChatTarget::from_plan(&confirmed.payload)?;
                    let result = {
                        let mut guard = session.lock().await;
                        send_image_with_endpoints(
                            &mut guard,
                            &confirmed.plan_id,
                            &confirmed.payload,
                            &target,
                            Some(&endpoints),
                        )
                        .await?
                    };
                    let message_id =
                        value_as_string(result.pointer("/verification/server_message_id"));
                    run_send_readback(
                        Some(&confirmed.plan_id),
                        &confirmed.payload,
                        result,
                        collect_readback_for_message(
                            &session,
                            &home,
                            &root,
                            "test",
                            &confirmed.payload["conversation"],
                            None,
                            Some(&message_id),
                            None,
                        ),
                    )
                    .await
                }
            })
            .await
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

    async fn spawn_mock_im_vod_server(
        expected_policy: &'static str,
        img_format: &'static str,
        source_md5: String,
        secret_key: &'static str,
    ) -> (VodUploadEndpoints, tokio::task::JoinHandle<()>) {
        use tokio::io::{AsyncBufReadExt as _, AsyncReadExt as _, AsyncWriteExt as _, BufReader};

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let host = listener.local_addr().unwrap().to_string();
        let base = format!("http://{host}");
        let server = tokio::spawn(async move {
            for step in [
                "ApplyUploadInner",
                "/upload/v1/tos-cn-o-00061/staging",
                "CommitUploadInner",
            ] {
                let (stream, _) = listener.accept().await.unwrap();
                let mut reader = BufReader::new(stream);
                let mut headers = String::new();
                while !headers.ends_with("\r\n\r\n") {
                    assert!(reader.read_line(&mut headers).await.unwrap() > 0);
                }
                let request_line = headers.lines().next().unwrap();
                assert!(request_line.contains(step), "{headers}");
                if step == "ApplyUploadInner" {
                    assert!(request_line.contains("FileType=image"), "{request_line}");
                    assert!(
                        request_line.contains("SpaceName=zhenzhen"),
                        "{request_line}"
                    );
                    assert!(request_line.contains("NeedFallback=true"), "{request_line}");
                }
                let lower = headers.to_ascii_lowercase();
                let len: usize = lower
                    .lines()
                    .find_map(|l| l.strip_prefix("content-length: "))
                    .unwrap_or("0")
                    .parse()
                    .unwrap();
                let mut body = vec![0; len];
                reader.read_exact(&mut body).await.unwrap();
                if step == "CommitUploadInner" {
                    let parsed: Value = serde_json::from_slice(&body).unwrap();
                    assert_eq!(parsed["Functions"][0]["name"], "Encryption");
                    assert_eq!(
                        parsed["Functions"][0]["input"]["Config"]["copies"],
                        "cipher_v2"
                    );
                    assert_eq!(
                        parsed["Functions"][0]["input"]["PolicyParams"]["policy-set"],
                        expected_policy
                    );
                }
                let reply = match step {
                    "ApplyUploadInner" => json!({
                        "Result": {
                            "InnerUploadAddress": {
                                "UploadNodes": [{
                                    "UploadHost": host,
                                    "SessionKey": "im-session-key",
                                    "StoreInfos": [{
                                        "StoreUri": "tos-cn-o-00061/staging",
                                        "Auth": "im-tos-auth"
                                    }]
                                }]
                            }
                        }
                    }),
                    "CommitUploadInner" => json!({
                        "Result": {
                            "Results": [{
                                "Encryption": {
                                    "Uri": "tos-cn-o-00061/encrypted-oid",
                                    "SecretKey": secret_key,
                                    "SourceMd5": source_md5,
                                    "Extra": {
                                        "img_size": "24",
                                        "img_width": "2416",
                                        "img_height": "1800",
                                        "img_format": img_format
                                    }
                                }
                            }]
                        }
                    }),
                    _ => json!({ "code": 2000 }),
                }
                .to_string();
                reader
                    .get_mut()
                    .write_all(
                        format!(
                            "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{reply}",
                            reply.len()
                        )
                        .as_bytes(),
                    )
                    .await
                    .unwrap();
            }
        });
        (
            VodUploadEndpoints {
                vod_base: base,
                tos_scheme_override: Some("http".into()),
                ..Default::default()
            },
            server,
        )
    }

    #[tokio::test]
    async fn image_and_image_reply_upload_via_vod_and_send_through_im_protocol() {
        for (reply, filename, bytes, policy, img_format, expected_awe_type, expected_md5) in [
            (
                false,
                "talents.png",
                b"\x89PNG\r\n\x1a\nfake-png-content".as_slice(),
                "check,thumb,medium,large",
                "png",
                2702_u64,
                "baa00d50e0b3526be6b48335725d7c54",
            ),
            (
                true,
                "anim.gif",
                b"GIF89a-fake-gif-content!".as_slice(),
                "still",
                "gif",
                2703_u64,
                "1f5e8cf187cfa07b7e81020abde6eb67",
            ),
        ] {
            let chat = Chat::new();
            let path = chat.home.join(filename);
            std::fs::write(&path, bytes).unwrap();
            let conv = Chat::conversation();
            if reply {
                merge_messages(
                    &chat.home,
                    &chat.root,
                    "test",
                    &conv,
                    &[json!({
                        "message_id": "21",
                        "text": "quoted",
                        "message_type": 7,
                        "content": {"text": "quoted"},
                        "sender": {"uid": "88", "sec_uid": "s88", "nickname": "Alice"}
                    })],
                )
                .unwrap();
            }
            let planned = plan_send_for_conversation(
                &chat.home,
                &chat.root,
                "test",
                &conv,
                &json!({
                    "image": path.display().to_string(),
                    "reply": if reply { json!("21") } else { Value::Null },
                }),
            )
            .unwrap();
            let plan_id = planned["plan"]["plan_id"].as_str().unwrap();
            assert_eq!(
                planned["plan"]["payload"]["mode"],
                if reply { "image_reply" } else { "image" }
            );
            assert_eq!(planned["plan"]["payload"]["image"]["format"], img_format);
            let plan =
                load_plan(&chat.home, &chat.root, "test", plan_id, Some("chat.send")).unwrap();

            let (endpoints, server) = spawn_mock_im_vod_server(
                policy,
                img_format,
                expected_md5.to_owned(),
                "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef",
            )
            .await;
            chat.page.push_fetch_result(
                "im/upload/config/v2",
                Ok(FetchResponse {
                    status: 200,
                    ok: true,
                    headers: BTreeMap::new(),
                    body_text: Some(
                        json!({
                            "public_image_config": {
                                "space_name": "zhenzhen",
                                "access_key_id": "im-ak",
                                "secret_access_key": "im-sk",
                                "session_token": "im-st",
                                "expire_at": 1_800_000_000_000_u64
                            }
                        })
                        .to_string(),
                    ),
                    body_base64: None,
                }),
            );
            let ack = wire_response(SEND_MESSAGE_CMD, &[varint_field(1, 42), varint_field(3, 0)]);
            chat.respond(SEND_ENDPOINT, &ack);
            let mut extra = Vec::new();
            if reply {
                extra.push(bytes_field(18, encode_fields(&[varint_field(1, 21)])));
            }
            chat.readback_with_type(
                27,
                r#"{"aweType":2702,"resource_url":{"oid":"tos-cn-o-00061/encrypted-oid"}}"#,
                &extra,
            );

            let result = chat
                .execute_image_with_endpoints(&plan, &endpoints)
                .await
                .unwrap();
            server.await.unwrap();

            let requests = chat.requests(SEND_ENDPOINT);
            assert_eq!(requests.len(), 1);
            let wire = parse_send_request(&requests[0]).unwrap();
            assert_eq!(wire["conversation_id"], "chat");
            assert_eq!(wire["message_type"], 27);
            assert_eq!(wire["content"]["aweType"], expected_awe_type);
            assert_eq!(
                wire["content"]["resource_url"]["oid"],
                "tos-cn-o-00061/encrypted-oid"
            );
            assert_eq!(wire["content"]["cover_width"], 2416);
            assert_eq!(wire["content"]["cover_height"], 1800);
            assert_eq!(
                wire["referenced_message_id"],
                if reply { json!("21") } else { Value::Null }
            );
            if reply {
                assert_eq!(wire["reference_info"]["hint"]["refmsg_uid"], "88");
            }
            assert_eq!(result["status"], "sent");
            assert_eq!(result["protocol_direct"], true);
            assert_eq!(result["dom_operations"], 0);
            assert_eq!(result["verification"]["server_message_id"], "42");
            assert_eq!(result["verification"]["protocol_recheck"]["passed"], true);
            assert_eq!(
                result["image_upload"]["oid"],
                "tos-cn-o-00061/encrypted-oid"
            );
            assert!(result["image_upload"].get("skey").is_none());
            assert_eq!(chat.status(&plan), PlanStatus::Sent);
            assert_eq!(chat.page.navigations().len(), 0);
        }
    }

    #[tokio::test]
    async fn image_upload_auth_failure_leaves_plan_failed_without_sending() {
        let chat = Chat::new();
        let path = chat.home.join("photo.png");
        let bytes = b"\x89PNG\r\n\x1a\nfake";
        std::fs::write(&path, bytes).unwrap();
        let plan = chat.plan(
            "chat.send",
            json!({
                "mode": "image",
                "image_path": path,
                "image": {"sha256": sha256_bytes(bytes)}
            }),
        );
        chat.page.push_fetch_result(
            "im/upload/config/v2",
            Ok(FetchResponse {
                status: 500,
                ok: false,
                headers: BTreeMap::new(),
                body_text: Some("error".into()),
                body_base64: None,
            }),
        );
        let err = chat.execute(&plan).await.unwrap_err();
        assert_eq!(err.code, "UPLOAD_FAILED");
        assert!(!err.is_write_started());
        assert_eq!(chat.requests(SEND_ENDPOINT).len(), 0);
        assert_eq!(chat.status(&plan), PlanStatus::Failed);
    }

    #[tokio::test]
    async fn image_validation_and_vod_integrity_failures_block_before_dispatch() {
        let chat = Chat::new();
        let conv = Chat::conversation();
        let empty = chat.home.join("empty.png");
        std::fs::write(&empty, b"").unwrap();
        assert_eq!(
            plan_send_for_conversation(
                &chat.home,
                &chat.root,
                "test",
                &conv,
                &json!({ "image": empty.display().to_string() })
            )
            .unwrap_err()
            .code,
            "SEND_PAYLOAD_INVALID"
        );
        let text_file = chat.home.join("not_image.png");
        std::fs::write(&text_file, b"plain text not an image").unwrap();
        assert_eq!(
            plan_send_for_conversation(
                &chat.home,
                &chat.root,
                "test",
                &conv,
                &json!({ "image": text_file.display().to_string() })
            )
            .unwrap_err()
            .code,
            "SEND_PAYLOAD_INVALID"
        );

        let valid_png = chat.home.join("valid.png");
        let bytes = b"\x89PNG\r\n\x1a\nfake-png-content";
        std::fs::write(&valid_png, bytes).unwrap();
        for (bad_md5, bad_skey) in [
            (
                "00000000000000000000000000000000",
                "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef",
            ),
            ("baa00d50e0b3526be6b48335725d7c54", "short-key"),
        ] {
            let case_chat = Chat::new();
            let plan = case_chat.plan(
                "chat.send",
                json!({
                    "mode": "image",
                    "image_path": valid_png,
                    "image": {"sha256": sha256_bytes(bytes)}
                }),
            );
            let (endpoints, server) = spawn_mock_im_vod_server(
                "check,thumb,medium,large",
                "png",
                bad_md5.to_owned(),
                bad_skey,
            )
            .await;
            case_chat.page.push_fetch_result(
                "im/upload/config/v2",
                Ok(FetchResponse {
                    status: 200,
                    ok: true,
                    headers: BTreeMap::new(),
                    body_text: Some(
                        json!({
                            "public_image_config_v2": {
                                "space_name": "zhenzhen",
                                "access_key_id": "im-ak",
                                "secret_access_key": "im-sk",
                                "session_token": "im-st",
                                "expire_at": 1_800_000_000_000_u64
                            }
                        })
                        .to_string(),
                    ),
                    body_base64: None,
                }),
            );
            let err = case_chat
                .execute_image_with_endpoints(&plan, &endpoints)
                .await
                .unwrap_err();
            server.await.unwrap();
            assert_eq!(err.code, "UPLOAD_FAILED");
            assert!(!err.is_write_started());
            assert_eq!(case_chat.requests(SEND_ENDPOINT).len(), 0);
            assert_eq!(case_chat.status(&plan), PlanStatus::Failed);
        }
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

    #[test]
    fn chat_media_preflight_enforces_size_bounds_without_contiguous_file_allocation() {
        let dir = tempfile::tempdir().unwrap();
        let big_img = dir.path().join("oversized.png");
        let file = File::create(&big_img).unwrap();
        file.set_len(MAX_CHAT_IMAGE_BYTES + 1).unwrap();
        let err =
            inspect_chat_image_file(&big_img, "missing", "empty", Some("bad magic")).unwrap_err();
        assert_eq!(err.code, "IMAGE_TOO_LARGE");

        let big_vid = dir.path().join("oversized.mp4");
        let vfile = File::create(&big_vid).unwrap();
        vfile.set_len(MAX_CHAT_VIDEO_BYTES + 1).unwrap();
        let verr = inspect_chat_video_file(&big_vid, "missing", "empty").unwrap_err();
        assert_eq!(verr.code, "VIDEO_FILE_TOO_LARGE");
    }
}
