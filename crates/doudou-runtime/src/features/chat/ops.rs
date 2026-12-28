//! Extended protocol-direct Chat services: recall, delete, mark-read, read-index, core-info,
//! conversation settings, group management, voice-to-text audio recognition, and real-time WS watch.

use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

use doudou_cdp::{AuthPolicy, ChromeSession};
use doudou_core::{
    DoudouError, IdentityCache, Result, resolve_conversation, resolve_conversation_by_id,
    resolve_message, sha256_bytes,
};
use doudou_protocol::{
    ADD_PARTICIPANTS_CMD, AudioRecognitionParams, BATCH_GET_READ_INDEX_CMD,
    BATCH_MARK_CONVERSATION_READ_CMD, CREATE_CONVERSATION_V2_CMD, ConversationRef,
    CreateConversationParams, DELETE_CONVERSATION_CMD, DELETE_MESSAGE_CMD,
    DELETE_STRANGER_CONVERSATION_CMD, DELETE_STRANGER_MESSAGE_CMD, DISSOLVE_CONVERSATION_CMD,
    GET_CONVERSATION_CORE_INFO_CMD, GET_CONVERSATION_INFO_LIST_V2_CMD, GET_MESSAGE_BY_ID_CMD,
    GET_READ_INDEX_V3_CMD, LEAVE_CONVERSATION_CMD, MARK_ALL_STRANGER_READ_CMD,
    MARK_CONVERSATION_READ_CMD, MARK_STRANGER_READ_CMD, MarkConversationReadParams,
    RECALL_MESSAGE_CMD, SET_CONVERSATION_SETTING_CMD, SetConversationSettingParams,
    build_add_participants_request, build_audio_recognition_request_json,
    build_batch_get_read_index_request, build_batch_mark_conversation_read_request,
    build_create_conversation_request, build_delete_conversation_request,
    build_delete_message_request, build_delete_stranger_conversation_request,
    build_delete_stranger_message_request, build_dissolve_conversation_request,
    build_get_conversation_core_info_request, build_get_conversation_info_list_v2_request,
    build_get_message_by_id_request, build_get_read_index_v3_request,
    build_leave_conversation_request, build_mark_all_stranger_read_request,
    build_mark_conversation_read_request, build_mark_stranger_read_request,
    build_recall_message_request, build_set_conversation_setting_request, build_web_api_url,
    im_endpoint, parse_add_participants_response, parse_audio_recognition_response,
    parse_batch_get_read_index_response, parse_conversation_core_info_response,
    parse_create_conversation_response, parse_frontier_push_notify,
    parse_get_conversation_info_list_v2_response, parse_get_message_by_id_response,
    parse_get_read_index_v3_response, parse_im_ack_response, parse_recall_message_response,
    parse_set_conversation_setting_response, web_path,
};
use doudou_storage::{DEFAULT_PLAN_TTL_SECONDS, ReceiptKind, create_plan, read_messages};
use serde_json::{Value, json};
use tokio::sync::Mutex as AsyncMutex;

use crate::reads::chat::{
    ensure_im_envelope_and_tickets, refresh_session_index, resolve_session_self_uid,
};

use super::service::{
    ChatTarget, apply_target_inbox_type, check_write_response, client_message_id,
    execute_chat_plan, fetch_live_conversation_by_id, plan_number, value_as_string,
};

const DOUYIN_ORIGIN: &str = "https://www.douyin.com/";
const CHAT_PAGE_URL: &str = "https://www.douyin.com/chat";

async fn resolve_target_conversation(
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
        .or_else(|| params.get("conversation"))
        .and_then(Value::as_str)
        .ok_or_else(|| DoudouError::new("INVALID_PARAMS", "Missing target conversation."))?;
    let target_by_id = params
        .get("target_by_id")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    if target_by_id {
        match resolve_conversation_by_id(convs, target) {
            Ok(conv) => Ok(conv),
            Err(err) if err.code == "RECIPIENT_NOT_FOUND" => {
                let mut guard = session.lock().await;
                fetch_live_conversation_by_id(&mut guard, target, convs)
                    .await
                    .ok_or(err)
            }
            Err(err) => Err(err),
        }
    } else {
        resolve_conversation(convs, target)
    }
}

fn require_plan_id(params: &Value) -> Result<&str> {
    params
        .get("plan_id")
        .and_then(Value::as_str)
        .filter(|s| !s.trim().is_empty())
        .ok_or_else(|| DoudouError::new("PLAN_NOT_FOUND", "Missing plan_id."))
}

fn parse_uid_list(params: &Value, field: &str) -> Result<Vec<u64>> {
    let raw = params
        .get(field)
        .and_then(Value::as_array)
        .ok_or_else(|| DoudouError::new("INVALID_PARAMS", format!("Missing {field} list.")))?;
    let mut uids = Vec::new();
    for item in raw {
        let uid = plan_number(item, field)?;
        if uid > 0 && !uids.contains(&uid) {
            uids.push(uid);
        }
    }
    if uids.is_empty() {
        return Err(DoudouError::new(
            "INVALID_PARAMS",
            format!("At least one valid numeric UID is required in {field}."),
        ));
    }
    Ok(uids)
}

fn is_stranger(conv: &Value) -> bool {
    conv.get("inbox").and_then(Value::as_str) == Some("request")
}

async fn ensure_envelope(session: &mut ChromeSession) -> Result<Vec<u8>> {
    let (envelope, _) = ensure_im_envelope_and_tickets(session).await?;
    session.ensure_authenticated(AuthPolicy::FailFast).await?;
    Ok(envelope)
}

async fn ensure_envelope_for_target(
    session: &mut ChromeSession,
    target: &ChatTarget,
) -> Result<Vec<u8>> {
    let envelope = ensure_envelope(session).await?;
    Ok(apply_target_inbox_type(envelope, target.inbox_type))
}

/// Preview recalling a sent message (`702 RECALL_MESSAGE`).
pub async fn plan_recall(
    session: &Arc<AsyncMutex<ChromeSession>>,
    home: &Path,
    data_root: &Path,
    profile: &str,
    params: &Value,
) -> Result<Value> {
    let conversation =
        resolve_target_conversation(session, home, data_root, profile, params).await?;
    if is_stranger(&conversation) {
        return Err(DoudouError::new(
            "STRANGER_WRITE_UNSUPPORTED",
            "Message recall is only supported in established conversations.",
        ));
    }
    let query = params
        .get("message")
        .and_then(Value::as_str)
        .ok_or_else(|| DoudouError::new("INVALID_PARAMS", "Missing message selector."))?;
    let messages = read_messages(home, data_root, profile, &conversation)?;
    let message = resolve_message(&messages, query)?;
    let plan = create_plan(
        home,
        data_root,
        profile,
        "chat.message.recall",
        json!({
            "conversation": conversation,
            "message": {
                "message_id": message.get("message_id").cloned().unwrap_or(Value::Null),
                "text": message.get("text").cloned().unwrap_or(Value::Null),
                "message_type": message.get("message_type").cloned().unwrap_or(Value::Null),
            },
        }),
        DEFAULT_PLAN_TTL_SECONDS,
    )?;
    Ok(json!({ "status": "confirmation_required", "plan": plan }))
}

/// Execute a confirmed `chat.message.recall` plan (`702`) with `211` readback check.
pub async fn execute_recall(
    session: &Arc<AsyncMutex<ChromeSession>>,
    home: &Path,
    data_root: &Path,
    profile: &str,
    params: &Value,
) -> Result<Value> {
    let plan_id = require_plan_id(params)?;
    execute_chat_plan(
        home,
        data_root,
        profile,
        plan_id,
        "chat.message.recall",
        ReceiptKind::Interaction,
        |plan| async move {
            let target = ChatTarget::from_plan(&plan.payload)?;
            let message_id =
                plan_number(&plan.payload["message"]["message_id"], "message.message_id")?;
            let conv_ref = ConversationRef {
                conversation_id: &target.id,
                conversation_short_id: target.short_id,
                conversation_type: target.kind,
            };
            let mut guard = session.lock().await;
            let envelope = ensure_envelope_for_target(&mut guard, &target).await?;
            let req = build_recall_message_request(&envelope, &conv_ref, message_id, None)?;
            let endpoint = im_endpoint(RECALL_MESSAGE_CMD).expect("recall endpoint");
            let (status, resp) = guard
                .post_protobuf_once(endpoint, &req)
                .await
                .map_err(DoudouError::mark_write_started)?;
            let parsed =
                parse_recall_message_response(&resp).map_err(DoudouError::mark_write_started)?;
            check_write_response(status, &parsed, "business_status")
                .map_err(DoudouError::mark_write_started)?;

            // Best-effort single-message verification via cmd 211.
            let check_req = build_get_message_by_id_request(&envelope, &conv_ref, message_id, None)
                .map_err(DoudouError::mark_write_started)?;
            let check_endpoint = im_endpoint(GET_MESSAGE_BY_ID_CMD).expect("get_by_id endpoint");
            let recheck = match guard.post_protobuf(check_endpoint, &check_req).await {
                Ok((200, body)) => parse_get_message_by_id_response(&body).ok(),
                _ => None,
            };
            Ok(json!({
                "status": "recalled",
                "plan_id": plan.plan_id,
                "dom_operations": 0,
                "protocol_direct": true,
                "toast": parsed["toast"],
                "verification": {
                    "server_message_id": message_id.to_string(),
                    "protobuf_status": parsed["protobuf_status"],
                    "request_sha256": sha256_bytes(&req),
                    "response_sha256": sha256_bytes(&resp),
                    "message_recheck": recheck,
                }
            }))
        },
    )
    .await
}

/// Preview deleting a message (`701` established or `1003` stranger).
pub async fn plan_delete_message(
    session: &Arc<AsyncMutex<ChromeSession>>,
    home: &Path,
    data_root: &Path,
    profile: &str,
    params: &Value,
) -> Result<Value> {
    let conversation =
        resolve_target_conversation(session, home, data_root, profile, params).await?;
    let query = params
        .get("message")
        .and_then(Value::as_str)
        .ok_or_else(|| DoudouError::new("INVALID_PARAMS", "Missing message selector."))?;
    let messages = read_messages(home, data_root, profile, &conversation)?;
    let message = resolve_message(&messages, query)?;
    let plan = create_plan(
        home,
        data_root,
        profile,
        "chat.message.delete",
        json!({
            "conversation": conversation,
            "stranger": is_stranger(&conversation),
            "message": {
                "message_id": message.get("message_id").cloned().unwrap_or(Value::Null),
                "text": message.get("text").cloned().unwrap_or(Value::Null),
            },
        }),
        DEFAULT_PLAN_TTL_SECONDS,
    )?;
    Ok(json!({ "status": "confirmation_required", "plan": plan }))
}

/// Execute a confirmed `chat.message.delete` plan (`701` or `1003`).
pub async fn execute_delete_message(
    session: &Arc<AsyncMutex<ChromeSession>>,
    home: &Path,
    data_root: &Path,
    profile: &str,
    params: &Value,
) -> Result<Value> {
    let plan_id = require_plan_id(params)?;
    execute_chat_plan(
        home,
        data_root,
        profile,
        plan_id,
        "chat.message.delete",
        ReceiptKind::Interaction,
        |plan| async move {
            let target = ChatTarget::from_plan(&plan.payload)?;
            let message_id =
                plan_number(&plan.payload["message"]["message_id"], "message.message_id")?;
            let stranger = plan
                .payload
                .get("stranger")
                .and_then(Value::as_bool)
                .unwrap_or(false);
            let mut guard = session.lock().await;
            let envelope = ensure_envelope_for_target(&mut guard, &target).await?;
            let (cmd, req) = if stranger {
                (
                    DELETE_STRANGER_MESSAGE_CMD,
                    build_delete_stranger_message_request(
                        &envelope,
                        target.short_id,
                        message_id,
                        None,
                    )?,
                )
            } else {
                let conv_ref = ConversationRef {
                    conversation_id: &target.id,
                    conversation_short_id: target.short_id,
                    conversation_type: target.kind,
                };
                (
                    DELETE_MESSAGE_CMD,
                    build_delete_message_request(&envelope, &conv_ref, message_id, None)?,
                )
            };
            let endpoint = im_endpoint(cmd).expect("delete message endpoint");
            let (status, resp) = guard
                .post_protobuf_once(endpoint, &req)
                .await
                .map_err(DoudouError::mark_write_started)?;
            let parsed =
                parse_im_ack_response(&resp, cmd).map_err(DoudouError::mark_write_started)?;
            check_write_response(status, &parsed, "business_status")
                .map_err(DoudouError::mark_write_started)?;
            Ok(json!({
                "status": "deleted",
                "plan_id": plan.plan_id,
                "stranger": stranger,
                "dom_operations": 0,
                "protocol_direct": true,
                "verification": {
                    "server_message_id": message_id.to_string(),
                    "protobuf_status": parsed["protobuf_status"],
                    "request_sha256": sha256_bytes(&req),
                    "response_sha256": sha256_bytes(&resp),
                }
            }))
        },
    )
    .await
}

/// Preview deleting a conversation (`603` established or `1004` stranger).
pub async fn plan_delete_conversation(
    session: &Arc<AsyncMutex<ChromeSession>>,
    home: &Path,
    data_root: &Path,
    profile: &str,
    params: &Value,
) -> Result<Value> {
    let conversation =
        resolve_target_conversation(session, home, data_root, profile, params).await?;
    let plan = create_plan(
        home,
        data_root,
        profile,
        "chat.conversation.delete",
        json!({
            "conversation": conversation,
            "stranger": is_stranger(&conversation),
        }),
        DEFAULT_PLAN_TTL_SECONDS,
    )?;
    Ok(json!({ "status": "confirmation_required", "plan": plan }))
}

/// Execute a confirmed `chat.conversation.delete` plan (`603` or `1004`).
pub async fn execute_delete_conversation(
    session: &Arc<AsyncMutex<ChromeSession>>,
    home: &Path,
    data_root: &Path,
    profile: &str,
    params: &Value,
) -> Result<Value> {
    let plan_id = require_plan_id(params)?;
    execute_chat_plan(
        home,
        data_root,
        profile,
        plan_id,
        "chat.conversation.delete",
        ReceiptKind::Interaction,
        |plan| async move {
            let target = ChatTarget::from_plan(&plan.payload)?;
            let stranger = plan
                .payload
                .get("stranger")
                .and_then(Value::as_bool)
                .unwrap_or(false);
            let mut guard = session.lock().await;
            let envelope = ensure_envelope_for_target(&mut guard, &target).await?;
            let (cmd, req) = if stranger {
                (
                    DELETE_STRANGER_CONVERSATION_CMD,
                    build_delete_stranger_conversation_request(&envelope, target.short_id, None)?,
                )
            } else {
                let conv_ref = ConversationRef {
                    conversation_id: &target.id,
                    conversation_short_id: target.short_id,
                    conversation_type: target.kind,
                };
                let last_idx = plan
                    .payload
                    .pointer("/conversation/last_message_index")
                    .and_then(|v| v.as_u64().or_else(|| v.as_str()?.parse().ok()))
                    .unwrap_or(0);
                (
                    DELETE_CONVERSATION_CMD,
                    build_delete_conversation_request(&envelope, &conv_ref, last_idx, 0, None)?,
                )
            };
            let endpoint = im_endpoint(cmd).expect("delete conversation endpoint");
            let (status, resp) = guard
                .post_protobuf_once(endpoint, &req)
                .await
                .map_err(DoudouError::mark_write_started)?;
            let parsed =
                parse_im_ack_response(&resp, cmd).map_err(DoudouError::mark_write_started)?;
            check_write_response(status, &parsed, "business_status")
                .map_err(DoudouError::mark_write_started)?;
            Ok(json!({
                "status": "deleted",
                "plan_id": plan.plan_id,
                "conversation_id": target.id,
                "stranger": stranger,
                "dom_operations": 0,
                "protocol_direct": true,
                "verification": {
                    "protobuf_status": parsed["protobuf_status"],
                    "request_sha256": sha256_bytes(&req),
                    "response_sha256": sha256_bytes(&resp),
                }
            }))
        },
    )
    .await
}

/// Preview marking one or more conversations read (`2002`/`2105` established, `1006`/`1007` stranger).
pub async fn plan_mark_read(
    session: &Arc<AsyncMutex<ChromeSession>>,
    home: &Path,
    data_root: &Path,
    profile: &str,
    params: &Value,
) -> Result<Value> {
    let all_strangers = params
        .get("all_strangers")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    if all_strangers {
        let plan = create_plan(
            home,
            data_root,
            profile,
            "chat.conversation.mark_read",
            json!({ "mode": "all_strangers" }),
            DEFAULT_PLAN_TTL_SECONDS,
        )?;
        return Ok(json!({ "status": "confirmation_required", "plan": plan }));
    }
    let refreshed = {
        let mut guard = session.lock().await;
        refresh_session_index(&mut guard, home, data_root, profile, false).await?
    };
    let convs = refreshed
        .pointer("/index/conversations")
        .and_then(Value::as_array)
        .map_or(&[][..], Vec::as_slice);
    let targets: Vec<String> = params
        .get("targets")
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
    let targets_by_id = params
        .get("targets_by_id")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    if targets.is_empty() {
        return Err(DoudouError::new(
            "INVALID_PARAMS",
            "Pass --conversation / --conversations or --all-strangers.",
        ));
    }
    let mut resolved = Vec::new();
    for t in &targets {
        let c = if targets_by_id {
            resolve_conversation_by_id(convs, t)?
        } else {
            resolve_conversation(convs, t)?
        };
        let mut read_index = params
            .get("read_index")
            .and_then(|v| v.as_u64().or_else(|| v.as_str()?.parse().ok()))
            .unwrap_or(0);
        let mut read_index_v2 = params
            .get("read_index_v2")
            .and_then(|v| v.as_u64().or_else(|| v.as_str()?.parse().ok()))
            .unwrap_or(0);
        if (read_index == 0 || read_index_v2 == 0)
            && let Ok(msgs) = read_messages(home, data_root, profile, &c)
        {
            if read_index == 0 {
                read_index = msgs
                    .iter()
                    .filter_map(|m| {
                        m.get("index_in_conversation")
                            .and_then(|v| v.as_u64().or_else(|| v.as_str()?.parse().ok()))
                    })
                    .max()
                    .unwrap_or(0);
            }
            if read_index_v2 == 0 {
                read_index_v2 = msgs
                    .iter()
                    .filter_map(|m| {
                        m.get("index_in_conversation_v2")
                            .and_then(|v| v.as_u64().or_else(|| v.as_str()?.parse().ok()))
                    })
                    .max()
                    .unwrap_or(read_index);
            }
        }
        if read_index_v2 == 0 {
            read_index_v2 = read_index;
        }
        resolved.push(json!({
            "conversation": c,
            "stranger": is_stranger(&c),
            "read_index": read_index,
            "read_index_v2": read_index_v2,
        }));
    }
    let has_stranger = resolved.iter().any(|r| r["stranger"] == true);
    let has_established = resolved.iter().any(|r| r["stranger"] == false);
    if has_stranger && has_established {
        return Err(DoudouError::new(
            "INVALID_PARAMS",
            "Cannot mix established conversations and stranger requests in one mark-read plan.",
        ));
    }
    if has_stranger && resolved.len() > 1 {
        return Err(DoudouError::new(
            "INVALID_PARAMS",
            "Mark stranger conversations read one at a time or use --all-strangers.",
        ));
    }
    let mode = if has_stranger {
        "stranger"
    } else if resolved.len() > 1 {
        "batch"
    } else {
        "single"
    };
    let plan = create_plan(
        home,
        data_root,
        profile,
        "chat.conversation.mark_read",
        json!({ "mode": mode, "items": resolved }),
        DEFAULT_PLAN_TTL_SECONDS,
    )?;
    Ok(json!({ "status": "confirmation_required", "plan": plan }))
}

/// Execute a confirmed `chat.conversation.mark_read` plan.
pub async fn execute_mark_read(
    session: &Arc<AsyncMutex<ChromeSession>>,
    home: &Path,
    data_root: &Path,
    profile: &str,
    params: &Value,
) -> Result<Value> {
    let plan_id = require_plan_id(params)?;
    execute_chat_plan(
        home,
        data_root,
        profile,
        plan_id,
        "chat.conversation.mark_read",
        ReceiptKind::Interaction,
        |plan| async move {
            let mode = plan.payload["mode"].as_str().unwrap_or("single");
            let mut guard = session.lock().await;
            let envelope = ensure_envelope(&mut guard).await?;
            let (cmd, req) = match mode {
                "all_strangers" => (
                    MARK_ALL_STRANGER_READ_CMD,
                    build_mark_all_stranger_read_request(&envelope, None)?,
                ),
                "stranger" => {
                    let item = &plan.payload["items"][0];
                    let target = ChatTarget::from_plan(item)?;
                    (
                        MARK_STRANGER_READ_CMD,
                        build_mark_stranger_read_request(&envelope, target.short_id, None)?,
                    )
                }
                "batch" => {
                    let items = plan.payload["items"]
                        .as_array()
                        .ok_or_else(|| DoudouError::new("INVALID_PLAN", "Missing items."))?;
                    let mut targets = Vec::with_capacity(items.len());
                    let mut indices = Vec::with_capacity(items.len());
                    for item in items {
                        targets.push(ChatTarget::from_plan(item)?);
                        let idx = item["read_index"].as_u64().unwrap_or(0);
                        let idx_v2 = item["read_index_v2"].as_u64().unwrap_or(idx);
                        indices.push((idx, idx_v2));
                    }
                    let entries: Vec<MarkConversationReadParams<'_>> = targets
                        .iter()
                        .zip(indices.iter())
                        .map(|(t, &(idx, idx_v2))| MarkConversationReadParams {
                            conversation: ConversationRef {
                                conversation_id: &t.id,
                                conversation_short_id: t.short_id,
                                conversation_type: t.kind,
                            },
                            read_message_index: idx,
                            conv_unread_count: 0,
                            total_unread_count: 0,
                            read_message_index_v2: idx_v2,
                            read_badge_count: 0,
                        })
                        .collect();
                    (
                        BATCH_MARK_CONVERSATION_READ_CMD,
                        build_batch_mark_conversation_read_request(&envelope, &entries, None)?,
                    )
                }
                _ => {
                    let item = &plan.payload["items"][0];
                    let target = ChatTarget::from_plan(item)?;
                    let idx = item["read_index"].as_u64().unwrap_or(0);
                    let idx_v2 = item["read_index_v2"].as_u64().unwrap_or(idx);
                    (
                        MARK_CONVERSATION_READ_CMD,
                        build_mark_conversation_read_request(
                            &envelope,
                            &MarkConversationReadParams {
                                conversation: ConversationRef {
                                    conversation_id: &target.id,
                                    conversation_short_id: target.short_id,
                                    conversation_type: target.kind,
                                },
                                read_message_index: idx,
                                conv_unread_count: 0,
                                total_unread_count: 0,
                                read_message_index_v2: idx_v2,
                                read_badge_count: 0,
                            },
                            None,
                        )?,
                    )
                }
            };
            let endpoint = im_endpoint(cmd).expect("mark read endpoint");
            let (status, resp) = guard
                .post_protobuf_once(endpoint, &req)
                .await
                .map_err(DoudouError::mark_write_started)?;
            let parsed =
                parse_im_ack_response(&resp, cmd).map_err(DoudouError::mark_write_started)?;
            check_write_response(status, &parsed, "business_status")
                .map_err(DoudouError::mark_write_started)?;
            Ok(json!({
                "status": "marked_read",
                "plan_id": plan.plan_id,
                "mode": mode,
                "dom_operations": 0,
                "protocol_direct": true,
                "verification": {
                    "protobuf_status": parsed["protobuf_status"],
                    "request_sha256": sha256_bytes(&req),
                    "response_sha256": sha256_bytes(&resp),
                }
            }))
        },
    )
    .await
}

/// Preview updating conversation settings (`921 SET_CONVERSATION_SETTING_INFO`: pin/mute/favorite).
pub async fn plan_conversation_setting(
    session: &Arc<AsyncMutex<ChromeSession>>,
    home: &Path,
    data_root: &Path,
    profile: &str,
    params: &Value,
) -> Result<Value> {
    let conversation =
        resolve_target_conversation(session, home, data_root, profile, params).await?;
    if is_stranger(&conversation) {
        return Err(DoudouError::new(
            "STRANGER_WRITE_UNSUPPORTED",
            "Conversation settings are only supported on established conversations.",
        ));
    }
    let stick_on_top = params.get("stick_on_top").and_then(Value::as_bool);
    let mute = params.get("mute").and_then(Value::as_bool);
    let favorite = params.get("favorite").and_then(Value::as_bool);
    let push_status = params.get("push_status").and_then(Value::as_u64);
    if stick_on_top.is_none() && mute.is_none() && favorite.is_none() && push_status.is_none() {
        return Err(DoudouError::new(
            "INVALID_PARAMS",
            "Specify at least one setting: --pin, --mute, --favorite, or --push-status.",
        ));
    }
    let plan = create_plan(
        home,
        data_root,
        profile,
        "chat.conversation.setting",
        json!({
            "conversation": conversation,
            "stick_on_top": stick_on_top,
            "mute": mute,
            "favorite": favorite,
            "push_status": push_status,
        }),
        DEFAULT_PLAN_TTL_SECONDS,
    )?;
    Ok(json!({ "status": "confirmation_required", "plan": plan }))
}

/// Execute a confirmed `chat.conversation.setting` plan (`921`).
pub async fn execute_conversation_setting(
    session: &Arc<AsyncMutex<ChromeSession>>,
    home: &Path,
    data_root: &Path,
    profile: &str,
    params: &Value,
) -> Result<Value> {
    let plan_id = require_plan_id(params)?;
    execute_chat_plan(
        home,
        data_root,
        profile,
        plan_id,
        "chat.conversation.setting",
        ReceiptKind::Interaction,
        |plan| async move {
            let target = ChatTarget::from_plan(&plan.payload)?;
            let mut guard = session.lock().await;
            let envelope = ensure_envelope_for_target(&mut guard, &target).await?;
            let req = build_set_conversation_setting_request(
                &envelope,
                &SetConversationSettingParams {
                    conversation: ConversationRef {
                        conversation_id: &target.id,
                        conversation_short_id: target.short_id,
                        conversation_type: target.kind,
                    },
                    stick_on_top: plan.payload.get("stick_on_top").and_then(Value::as_bool),
                    mute: plan.payload.get("mute").and_then(Value::as_bool),
                    favorite: plan.payload.get("favorite").and_then(Value::as_bool),
                    push_status: plan.payload.get("push_status").and_then(Value::as_u64),
                },
                None,
            )?;
            let endpoint =
                im_endpoint(SET_CONVERSATION_SETTING_CMD).expect("set_setting_info endpoint");
            let (status, resp) = guard
                .post_protobuf_once(endpoint, &req)
                .await
                .map_err(DoudouError::mark_write_started)?;
            let parsed = parse_set_conversation_setting_response(&resp)
                .map_err(DoudouError::mark_write_started)?;
            check_write_response(status, &parsed, "business_status")
                .map_err(DoudouError::mark_write_started)?;
            Ok(json!({
                "status": "updated",
                "plan_id": plan.plan_id,
                "dom_operations": 0,
                "protocol_direct": true,
                "setting_info": parsed["setting_info"],
                "verification": {
                    "protobuf_status": parsed["protobuf_status"],
                    "business_status": parsed["business_status"],
                    "request_sha256": sha256_bytes(&req),
                    "response_sha256": sha256_bytes(&resp),
                }
            }))
        },
    )
    .await
}

/// Preview creating a group conversation (`609 CREATE_CONVERSATION_V2`).
pub fn plan_group_create(
    home: &Path,
    data_root: &Path,
    profile: &str,
    params: &Value,
) -> Result<Value> {
    let members = parse_uid_list(params, "members")?;
    let name = params
        .get("name")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty());
    let description = params
        .get("description")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty());
    let plan = create_plan(
        home,
        data_root,
        profile,
        "chat.group.create",
        json!({
            "members": members.iter().map(ToString::to_string).collect::<Vec<_>>(),
            "name": name,
            "description": description,
            "idempotent_id": client_message_id(),
        }),
        DEFAULT_PLAN_TTL_SECONDS,
    )?;
    Ok(json!({ "status": "confirmation_required", "plan": plan }))
}

/// Execute a confirmed `chat.group.create` plan (`609`).
pub async fn execute_group_create(
    session: &Arc<AsyncMutex<ChromeSession>>,
    home: &Path,
    data_root: &Path,
    profile: &str,
    params: &Value,
) -> Result<Value> {
    let plan_id = require_plan_id(params)?;
    execute_chat_plan(
        home,
        data_root,
        profile,
        plan_id,
        "chat.group.create",
        ReceiptKind::Interaction,
        |plan| async move {
            let mut members = parse_uid_list(&plan.payload, "members")?;
            let idempotent = plan
                .payload
                .get("idempotent_id")
                .and_then(Value::as_str)
                .unwrap_or(&plan.plan_id);
            let mut guard = session.lock().await;
            let envelope = ensure_envelope(&mut guard).await?;
            if let Some(self_uid) = resolve_session_self_uid(&mut guard)
                .await
                .and_then(|s| s.parse::<u64>().ok())
                && self_uid > 0
                && !members.contains(&self_uid)
            {
                members.push(self_uid);
            }
            let req = build_create_conversation_request(
                &envelope,
                &CreateConversationParams {
                    conversation_type: 2,
                    participants: &members,
                    persistent: true,
                    idempotent_id: idempotent,
                    name: plan.payload.get("name").and_then(Value::as_str),
                    avatar_url: None,
                    description: plan.payload.get("description").and_then(Value::as_str),
                    biz_ext: &[],
                },
                None,
            )?;
            let endpoint = im_endpoint(CREATE_CONVERSATION_V2_CMD).expect("create conv endpoint");
            let (status, resp) = guard
                .post_protobuf_once(endpoint, &req)
                .await
                .map_err(DoudouError::mark_write_started)?;
            let parsed = parse_create_conversation_response(&resp)
                .map_err(DoudouError::mark_write_started)?;
            check_write_response(status, &parsed, "business_status")
                .map_err(DoudouError::mark_write_started)?;
            let created_id_ok = parsed["conversation"]
                .get("conversation_id")
                .and_then(Value::as_str)
                .is_some_and(|s| !s.trim().is_empty());
            if !created_id_ok {
                return Err(DoudouError::new(
                    "WRITE_RESULT_UNKNOWN",
                    "Group creation response did not include a created conversation_id.",
                )
                .with_details(json!({
                    "check_code": parsed["check_code"],
                    "check_message": parsed["check_message"],
                }))
                .mark_write_started());
            }
            Ok(json!({
                "status": "created",
                "plan_id": plan.plan_id,
                "dom_operations": 0,
                "protocol_direct": true,
                "conversation": parsed["conversation"],
                "verification": {
                    "protobuf_status": parsed["protobuf_status"],
                    "business_status": parsed["business_status"],
                    "request_sha256": sha256_bytes(&req),
                    "response_sha256": sha256_bytes(&resp),
                }
            }))
        },
    )
    .await
}

/// Preview adding participants to a group (`650 ADD_CONVERSATION_PARTICIPANTS`).
pub async fn plan_group_add(
    session: &Arc<AsyncMutex<ChromeSession>>,
    home: &Path,
    data_root: &Path,
    profile: &str,
    params: &Value,
) -> Result<Value> {
    let conversation =
        resolve_target_conversation(session, home, data_root, profile, params).await?;
    if conversation
        .get("conversation_type")
        .and_then(Value::as_u64)
        != Some(2)
        && conversation.get("kind").and_then(Value::as_str) != Some("group")
    {
        return Err(DoudouError::new(
            "INVALID_PARAMS",
            "Adding participants is only supported for group conversations.",
        ));
    }
    let members = parse_uid_list(params, "members")?;
    let plan = create_plan(
        home,
        data_root,
        profile,
        "chat.group.add",
        json!({
            "conversation": conversation,
            "members": members.iter().map(ToString::to_string).collect::<Vec<_>>(),
        }),
        DEFAULT_PLAN_TTL_SECONDS,
    )?;
    Ok(json!({ "status": "confirmation_required", "plan": plan }))
}

/// Execute a confirmed `chat.group.add` plan (`650`).
pub async fn execute_group_add(
    session: &Arc<AsyncMutex<ChromeSession>>,
    home: &Path,
    data_root: &Path,
    profile: &str,
    params: &Value,
) -> Result<Value> {
    let plan_id = require_plan_id(params)?;
    execute_chat_plan(
        home,
        data_root,
        profile,
        plan_id,
        "chat.group.add",
        ReceiptKind::Interaction,
        |plan| async move {
            let target = ChatTarget::from_plan(&plan.payload)?;
            let members = parse_uid_list(&plan.payload, "members")?;
            let mut guard = session.lock().await;
            let envelope = ensure_envelope_for_target(&mut guard, &target).await?;
            let req = build_add_participants_request(
                &envelope,
                &ConversationRef {
                    conversation_id: &target.id,
                    conversation_short_id: target.short_id,
                    conversation_type: target.kind,
                },
                &members,
                &[],
                None,
            )?;
            let endpoint = im_endpoint(ADD_PARTICIPANTS_CMD).expect("add participants endpoint");
            let (status, resp) = guard
                .post_protobuf_once(endpoint, &req)
                .await
                .map_err(DoudouError::mark_write_started)?;
            let parsed =
                parse_add_participants_response(&resp).map_err(DoudouError::mark_write_started)?;
            check_write_response(status, &parsed, "business_status")
                .map_err(DoudouError::mark_write_started)?;
            Ok(json!({
                "status": "added",
                "plan_id": plan.plan_id,
                "dom_operations": 0,
                "protocol_direct": true,
                "success_participants": parsed["success_participants"],
                "failed_participants": parsed["failed_participants"],
                "verification": {
                    "protobuf_status": parsed["protobuf_status"],
                    "business_status": parsed["business_status"],
                    "request_sha256": sha256_bytes(&req),
                    "response_sha256": sha256_bytes(&resp),
                }
            }))
        },
    )
    .await
}

/// Preview leaving (`652`) or dissolving (`614`) a group conversation.
pub async fn plan_group_leave(
    session: &Arc<AsyncMutex<ChromeSession>>,
    home: &Path,
    data_root: &Path,
    profile: &str,
    params: &Value,
) -> Result<Value> {
    let conversation =
        resolve_target_conversation(session, home, data_root, profile, params).await?;
    if conversation
        .get("conversation_type")
        .and_then(Value::as_u64)
        != Some(2)
        && conversation.get("kind").and_then(Value::as_str) != Some("group")
    {
        return Err(DoudouError::new(
            "INVALID_PARAMS",
            "Leave/dissolve is only supported for group conversations.",
        ));
    }
    let dissolve = params
        .get("dissolve")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let plan = create_plan(
        home,
        data_root,
        profile,
        "chat.group.leave",
        json!({
            "conversation": conversation,
            "dissolve": dissolve,
        }),
        DEFAULT_PLAN_TTL_SECONDS,
    )?;
    Ok(json!({ "status": "confirmation_required", "plan": plan }))
}

/// Execute a confirmed `chat.group.leave` plan (`652` or `614`).
pub async fn execute_group_leave(
    session: &Arc<AsyncMutex<ChromeSession>>,
    home: &Path,
    data_root: &Path,
    profile: &str,
    params: &Value,
) -> Result<Value> {
    let plan_id = require_plan_id(params)?;
    execute_chat_plan(
        home,
        data_root,
        profile,
        plan_id,
        "chat.group.leave",
        ReceiptKind::Interaction,
        |plan| async move {
            let target = ChatTarget::from_plan(&plan.payload)?;
            let dissolve = plan
                .payload
                .get("dissolve")
                .and_then(Value::as_bool)
                .unwrap_or(false);
            let conv_ref = ConversationRef {
                conversation_id: &target.id,
                conversation_short_id: target.short_id,
                conversation_type: target.kind,
            };
            let mut guard = session.lock().await;
            let envelope = ensure_envelope_for_target(&mut guard, &target).await?;
            let (cmd, req) = if dissolve {
                (
                    DISSOLVE_CONVERSATION_CMD,
                    build_dissolve_conversation_request(&envelope, &conv_ref, None)?,
                )
            } else {
                (
                    LEAVE_CONVERSATION_CMD,
                    build_leave_conversation_request(&envelope, &conv_ref, None)?,
                )
            };
            let endpoint = im_endpoint(cmd).expect("leave/dissolve endpoint");
            let (status, resp) = guard
                .post_protobuf_once(endpoint, &req)
                .await
                .map_err(DoudouError::mark_write_started)?;
            let parsed =
                parse_im_ack_response(&resp, cmd).map_err(DoudouError::mark_write_started)?;
            check_write_response(status, &parsed, "business_status")
                .map_err(DoudouError::mark_write_started)?;
            Ok(json!({
                "status": if dissolve { "dissolved" } else { "left" },
                "plan_id": plan.plan_id,
                "conversation_id": target.id,
                "dom_operations": 0,
                "protocol_direct": true,
                "verification": {
                    "protobuf_status": parsed["protobuf_status"],
                    "request_sha256": sha256_bytes(&req),
                    "response_sha256": sha256_bytes(&resp),
                }
            }))
        },
    )
    .await
}

/// Transcribe a collected voice message (`17`/`109`/`501`) using Douyin Web's audio recognition API.
pub async fn audio_text(
    session: &Arc<AsyncMutex<ChromeSession>>,
    home: &Path,
    data_root: &Path,
    profile: &str,
    params: &Value,
) -> Result<Value> {
    let conversation =
        resolve_target_conversation(session, home, data_root, profile, params).await?;
    let query = params
        .get("message")
        .and_then(Value::as_str)
        .ok_or_else(|| DoudouError::new("INVALID_PARAMS", "Missing message selector."))?;
    let messages = read_messages(home, data_root, profile, &conversation)?;
    let message = resolve_message(&messages, query)?;
    let msg_type = message
        .get("message_type")
        .and_then(Value::as_u64)
        .unwrap_or(0);
    if !matches!(msg_type, 17 | 109 | 501) {
        return Err(DoudouError::new(
            "INVALID_PARAMS",
            format!("Message type {msg_type} is not a voice message (expected 17, 109, or 501)."),
        ));
    }
    let content = message.get("content").unwrap_or(&Value::Null);
    let uri = content
        .pointer("/resource_url/uri")
        .or_else(|| content.get("tkey"))
        .and_then(Value::as_str)
        .unwrap_or_default();
    if uri.is_empty() {
        return Err(DoudouError::new(
            "MEDIA_RESOURCE_MISSING",
            "Voice message does not contain an audio URI or tkey.",
        ));
    }
    let skey = content
        .get("skey")
        .or_else(|| content.pointer("/resource_url/skey"))
        .and_then(Value::as_str)
        .unwrap_or_default();
    let sec_uid = message
        .pointer("/sender/sec_uid")
        .and_then(Value::as_str)
        .unwrap_or_default();
    let msg_id = value_as_string(message.get("message_id"));
    let conv_short_id = value_as_string(conversation.get("conversation_short_id"));
    let body = build_audio_recognition_request_json(&AudioRecognitionParams {
        uri,
        sec_uid,
        uuid: "",
        message_id: &msg_id,
        message_type: msg_type,
        skey,
        conv_short_id: &conv_short_id,
    });

    let mut guard = session.lock().await;
    guard.ensure_origin(DOUYIN_ORIGIN, CHAT_PAGE_URL).await?;
    guard.ensure_authenticated(AuthPolicy::FailFast).await?;
    let path =
        web_path("im_audio_recognition").unwrap_or("/aweme/v1/web/im/message/audio/recognition/");
    let url = build_web_api_url(path, &[]);
    let resp = guard.post_json_once(&url, &body.to_string()).await?;
    let parsed_json: Value = resp
        .body_text
        .as_deref()
        .filter(|_| resp.ok)
        .and_then(|s| serde_json::from_str(s).ok())
        .ok_or_else(|| {
            DoudouError::new(
                "AUDIO_RECOGNITION_FAILED",
                "Failed calling Douyin audio recognition endpoint.",
            )
            .with_details(json!({ "http_status": resp.status }))
        })?;
    let recognized = parse_audio_recognition_response(&parsed_json)?;
    Ok(json!({
        "status": "ok",
        "conversation_id": conversation["conversation_id"],
        "message_id": msg_id,
        "message_type": msg_type,
        "text": recognized["text"],
        "items": recognized["items"],
    }))
}

/// Query participant read indices for a conversation (`2000` v3 with `2038` batch fallback).
pub async fn read_index(
    session: &Arc<AsyncMutex<ChromeSession>>,
    home: &Path,
    data_root: &Path,
    profile: &str,
    params: &Value,
) -> Result<Value> {
    let conversation =
        resolve_target_conversation(session, home, data_root, profile, params).await?;
    let target = ChatTarget::from_plan(&json!({ "conversation": conversation }))?;
    let conv_ref = ConversationRef {
        conversation_id: &target.id,
        conversation_short_id: target.short_id,
        conversation_type: target.kind,
    };
    let mut guard = session.lock().await;
    let envelope = ensure_envelope_for_target(&mut guard, &target).await?;

    let req_v3 = build_get_read_index_v3_request(&envelope, &conv_ref, None)?;
    let ep_v3 = im_endpoint(GET_READ_INDEX_V3_CMD).expect("read_index_v3 endpoint");
    if let Ok((200, v3_resp)) = guard.post_protobuf(ep_v3, &req_v3).await
        && let Ok(parsed_v3) = parse_get_read_index_v3_response(&v3_resp)
        && parsed_v3["protobuf_status"].as_i64() == Some(0)
        && let Some(parts) = parsed_v3["participants"].as_array()
        && !parts.is_empty()
    {
        return Ok(json!({
            "status": "ok",
            "source_cmd": GET_READ_INDEX_V3_CMD,
            "conversation_id": target.id,
            "participants": parts,
            "conversations": [{
                "conversation_id": target.id,
                "conversation_short_id": target.short_id.to_string(),
                "participants": parts,
            }],
        }));
    }

    let req = build_batch_get_read_index_request(&envelope, &[conv_ref], "web", true, None)?;
    let endpoint = im_endpoint(BATCH_GET_READ_INDEX_CMD).expect("read_index endpoint");
    let (status, resp) = guard.post_protobuf(endpoint, &req).await?;
    let parsed = parse_batch_get_read_index_response(&resp)?;
    if status != 200 || parsed["protobuf_status"].as_i64() != Some(0) {
        return Err(DoudouError::new(
            "PROTOCOL_SCHEMA_DRIFTED",
            "Failed reading participant read indices.",
        )
        .with_details(json!({
            "http_status": status,
            "protobuf_status": parsed["protobuf_status"],
            "status_text": parsed["status_text"],
            "gateway": parsed["gateway"],
        })));
    }
    let participants = parsed
        .pointer("/conversations/0/participants")
        .cloned()
        .unwrap_or_else(|| json!([]));
    Ok(json!({
        "status": "ok",
        "source_cmd": BATCH_GET_READ_INDEX_CMD,
        "conversation_id": target.id,
        "participants": participants,
        "conversations": parsed["conversations"],
    }))
}

/// Query live conversation core metadata (`610 GET_CONVERSATION_INFO_LIST_V2` with `901` fallback).
pub async fn core_info(
    session: &Arc<AsyncMutex<ChromeSession>>,
    home: &Path,
    data_root: &Path,
    profile: &str,
    params: &Value,
) -> Result<Value> {
    let conversation =
        resolve_target_conversation(session, home, data_root, profile, params).await?;
    let target = ChatTarget::from_plan(&json!({ "conversation": conversation }))?;
    let conv_ref = ConversationRef {
        conversation_id: &target.id,
        conversation_short_id: target.short_id,
        conversation_type: target.kind,
    };
    let mut guard = session.lock().await;
    let envelope = ensure_envelope_for_target(&mut guard, &target).await?;

    let req_v2 = build_get_conversation_info_list_v2_request(
        &envelope,
        std::slice::from_ref(&conv_ref),
        None,
    )?;
    let ep_v2 = im_endpoint(GET_CONVERSATION_INFO_LIST_V2_CMD).expect("get_info_list_v2 endpoint");
    if let Ok((200, v2_resp)) = guard.post_protobuf(ep_v2, &req_v2).await
        && let Ok(parsed_v2) = parse_get_conversation_info_list_v2_response(&v2_resp)
        && parsed_v2["protobuf_status"].as_i64() == Some(0)
        && let Some(first) = parsed_v2
            .get("conversations")
            .and_then(Value::as_array)
            .and_then(|arr| arr.first())
    {
        return Ok(json!({
            "status": "ok",
            "source_cmd": GET_CONVERSATION_INFO_LIST_V2_CMD,
            "conversation_id": target.id,
            "core_info": first["core_info"],
            "setting_info": first["setting_info"],
            "participants_count": first["participants_count"],
            "is_participant": first["is_participant"],
            "badge_count": first["badge_count"],
        }));
    }

    let req = build_get_conversation_core_info_request(&envelope, &conv_ref, None)?;
    let endpoint = im_endpoint(GET_CONVERSATION_CORE_INFO_CMD).expect("core_info endpoint");
    let (status, resp) = guard.post_protobuf(endpoint, &req).await?;
    let parsed = parse_conversation_core_info_response(&resp)?;
    if status != 200 || parsed["protobuf_status"].as_i64() != Some(0) {
        return Err(DoudouError::new(
            "PROTOCOL_SCHEMA_DRIFTED",
            "Failed reading conversation core info.",
        )
        .with_details(json!({
            "http_status": status,
            "protobuf_status": parsed["protobuf_status"],
            "status_text": parsed["status_text"],
            "gateway": parsed["gateway"],
        })));
    }
    Ok(json!({
        "status": "ok",
        "source_cmd": GET_CONVERSATION_CORE_INFO_CMD,
        "conversation_id": target.id,
        "core_info": parsed["core_info"],
    }))
}

fn enrich_watch_event_sender(ev: &mut Value, cache: &IdentityCache) {
    let enriched_sender = ev.pointer("/message/sender").and_then(|sender| {
        sender.is_object().then(|| {
            let mut merged = cache.enrich(sender, "watch-cache");
            if let Some(obj) = merged.as_object_mut() {
                let display = obj.get("display_name").cloned().unwrap_or(Value::Null);
                obj.insert("name".to_owned(), display);
            }
            merged
        })
    });
    if let Some(sender) = enriched_sender {
        if let Some(msg_obj) = ev.get_mut("message").and_then(Value::as_object_mut) {
            msg_obj.insert("sender".to_owned(), sender.clone());
        }
        if let Some(ev_obj) = ev.as_object_mut() {
            ev_obj.insert("sender".to_owned(), sender);
        }
        return;
    }

    if let Some(p2p_uid) = ev
        .pointer("/p2p_message/sender_uid")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty() && *s != "0")
    {
        let mut merged = cache.enrich(&json!({ "uid": p2p_uid }), "watch-cache");
        if let Some(obj) = merged.as_object_mut() {
            let display = obj.get("display_name").cloned().unwrap_or(Value::Null);
            obj.insert("name".to_owned(), display);
        }
        if let Some(ev_obj) = ev.as_object_mut() {
            ev_obj.insert("sender".to_owned(), merged);
        }
    }
}

/// Watch real-time incoming IM WebSocket push notifications (`500`/`504`/`1099`) from Chrome's
/// active `wss://frontier-im.douyin.com/ws/v2` connection via CDP `Network.webSocketFrameReceived`.
pub async fn watch(session: &Arc<AsyncMutex<ChromeSession>>, params: &Value) -> Result<Value> {
    watch_with_context(session, None, None, params).await
}

/// Variant of [`watch`] that holds `domain_lock` strictly during the initial `/chat` bootstrap
/// (respecting `ExclusiveAll` browser mode transitions) and releases it before waiting on WS frames.
pub async fn watch_with_domain_lock(
    session: &Arc<AsyncMutex<ChromeSession>>,
    domain_lock: Option<&Arc<AsyncMutex<()>>>,
    params: &Value,
) -> Result<Value> {
    watch_with_context(session, domain_lock, None, params).await
}

/// Variant of [`watch_with_domain_lock`] that also enriches incoming push event senders from the
/// profile's local read-only [`IdentityCache`] (without issuing network lookups).
pub async fn watch_with_context(
    session: &Arc<AsyncMutex<ChromeSession>>,
    domain_lock: Option<&Arc<AsyncMutex<()>>>,
    identity_ctx: Option<(&Path, &Path, &str)>,
    params: &Value,
) -> Result<Value> {
    let identity_cache = identity_ctx
        .and_then(|(home, data_root, profile)| IdentityCache::load(home, data_root, profile).ok());
    let timeout_seconds = params
        .get("timeout_seconds")
        .and_then(Value::as_f64)
        .unwrap_or(30.0)
        .clamp(0.1, 300.0);
    let limit = params
        .get("limit")
        .and_then(Value::as_u64)
        .unwrap_or(20)
        .clamp(1, 500) as usize;
    let filter_conv = params
        .get("conversation_id")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_owned);
    let include_buffered = params
        .get("include_buffered")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let eager = params.get("eager").and_then(Value::as_bool).unwrap_or(true);
    let explicit_coalesce_ms = params.get("coalesce_ms").and_then(Value::as_u64);
    let since_cursor = params.get("since_cursor").and_then(Value::as_u64);
    let event_types: Vec<String> = params
        .get("event_types")
        .and_then(Value::as_array)
        .map(|arr| {
            arr.iter()
                .filter_map(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_ascii_lowercase)
                .collect()
        })
        .unwrap_or_default();

    let (page, capture, is_fake) = {
        let _chat_domain_guard = match domain_lock {
            Some(lock) => Some(lock.lock().await),
            None => None,
        };
        let mut guard = session.lock().await;
        let is_fake = guard.mode() == doudou_cdp::SessionMode::Fake;
        guard.ensure_origin(CHAT_PAGE_URL, CHAT_PAGE_URL).await?;
        guard.ensure_authenticated(AuthPolicy::FailFast).await?;
        let page = guard.ensure_page().await?;
        let buf = page
            .enable_network_capture(vec!["frontier-im.douyin.com".to_owned()])
            .await?;
        (page, buf, is_fake)
    };
    let coalesce_ms = explicit_coalesce_ms
        .unwrap_or(if is_fake { 0 } else { 50 })
        .min(5_000);

    let mut cursor = match since_cursor {
        Some(c) => c,
        None if include_buffered => 0,
        None => capture.ws_cursor(),
    };
    let deadline = tokio::time::Instant::now() + Duration::from_secs_f64(timeout_seconds);
    let mut flush_deadline: Option<tokio::time::Instant> = None;
    let mut events = Vec::new();
    let mut frames_inspected: usize = 0;
    let mut gap_detected = false;
    let mut oldest_cursor: Option<u64> = None;
    let mut dropped_frames: u64 = 0;

    loop {
        let batch = capture.ws_frames_since_checked(cursor);
        if oldest_cursor.is_none() {
            oldest_cursor = Some(batch.oldest_cursor);
        }
        if batch.gap_detected {
            if !gap_detected {
                oldest_cursor = Some(batch.oldest_cursor);
            }
            gap_detected = true;
            dropped_frames = dropped_frames.saturating_add(batch.dropped_frames);
        }
        let mut hit_limit = false;
        for (seq, frame) in batch.frames {
            cursor = seq.saturating_add(1);
            frames_inspected += 1;
            if frame.opcode != 2 {
                continue;
            }
            if !frame.url.is_empty() && !frame.url.contains("frontier-im") {
                continue;
            }
            if let Ok(Some(mut ev)) = parse_frontier_push_notify(&frame.payload) {
                if let Some(ref wanted) = filter_conv {
                    let cid = ev["conversation_id"].as_str().unwrap_or_default();
                    if cid != wanted {
                        continue;
                    }
                }
                if !event_types.is_empty() {
                    let ev_type = ev["event"].as_str().unwrap_or_default();
                    if !event_types.iter().any(|t| t == ev_type) {
                        continue;
                    }
                }
                if let Some(ref cache) = identity_cache {
                    enrich_watch_event_sender(&mut ev, cache);
                }
                if let Some(obj) = ev.as_object_mut() {
                    obj.insert("cursor".to_owned(), json!(seq));
                    obj.insert("received_at".to_owned(), json!(frame.timestamp));
                }
                events.push(ev);
                if eager && flush_deadline.is_none() {
                    flush_deadline = Some(
                        (tokio::time::Instant::now() + Duration::from_millis(coalesce_ms))
                            .min(deadline),
                    );
                }
                if events.len() >= limit {
                    hit_limit = true;
                    break;
                }
            }
        }
        if !hit_limit {
            cursor = batch.next_cursor;
        }
        if hit_limit {
            break;
        }
        if eager && !events.is_empty() && coalesce_ms == 0 {
            break;
        }
        if page.is_closed() {
            break;
        }
        let now = tokio::time::Instant::now();
        let effective_deadline = flush_deadline.map_or(deadline, |fd| fd.min(deadline));
        if now >= effective_deadline {
            break;
        }
        let remaining = effective_deadline.saturating_duration_since(now);
        capture
            .wait_ws_since(cursor, remaining.min(Duration::from_millis(250)))
            .await;
    }

    let tab_closed = page.is_closed();
    let frontier_connected = !tab_closed
        && capture
            .active_ws_urls()
            .iter()
            .any(|u| u.contains("frontier-im"));

    Ok(json!({
        "status": "ok",
        "event_count": events.len(),
        "frames_inspected": frames_inspected,
        "next_cursor": cursor,
        "oldest_cursor": oldest_cursor.unwrap_or(cursor),
        "gap_detected": gap_detected,
        "dropped_frames": dropped_frames,
        "frontier_connected": frontier_connected,
        "tab_closed": tab_closed,
        "conversation_filter": filter_conv,
        "event_types_filter": if event_types.is_empty() { Value::Null } else { json!(event_types) },
        "events": events,
    }))
}
