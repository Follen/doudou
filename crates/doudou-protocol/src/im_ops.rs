//! Extended Douyin Web IM Protobuf operations, audio recognition helpers, and Frontier WebSocket push decoding.

use std::collections::BTreeMap;

use doudou_core::{DoudouError, Result};
use serde_json::{Value, json};

use crate::im::{
    build_command_request, build_command_request_with_body_field, map_entry_field,
    normalize_message_any, parse_map_entries, parse_participants_page, parse_reference_info,
    response_body,
};
use crate::protobuf::{
    Field, bytes_field, decode_fields, encode_fields, get_field, get_fields, string_field,
    text_value, varint_field,
};

pub const GET_MESSAGE_BY_ID_CMD: u32 = 211;
pub const NEW_MSG_NOTIFY_CMD: u32 = 500;
pub const NEW_P2P_MSG_NOTIFY_CMD: u32 = 504;
pub const DELETE_CONVERSATION_CMD: u32 = 603;
pub const CREATE_CONVERSATION_V2_CMD: u32 = 609;
pub const GET_CONVERSATION_INFO_LIST_V2_CMD: u32 = 610;
pub const DISSOLVE_CONVERSATION_CMD: u32 = 614;
pub const ADD_PARTICIPANTS_CMD: u32 = 650;
pub const LEAVE_CONVERSATION_CMD: u32 = 652;
pub const DELETE_MESSAGE_CMD: u32 = 701;
pub const RECALL_MESSAGE_CMD: u32 = 702;
pub const GET_CONVERSATION_CORE_INFO_CMD: u32 = 901;
pub const SET_CONVERSATION_SETTING_CMD: u32 = 921;
pub const DELETE_STRANGER_MESSAGE_CMD: u32 = 1003;
pub const DELETE_STRANGER_CONVERSATION_CMD: u32 = 1004;
pub const MARK_STRANGER_READ_CMD: u32 = 1006;
pub const MARK_ALL_STRANGER_READ_CMD: u32 = 1007;
pub const STRANGER_NEW_MSG_NOTIFY_CMD: u32 = 1099;
pub const GET_READ_INDEX_V3_CMD: u32 = 2000;
pub const MARK_CONVERSATION_READ_CMD: u32 = 2002;
pub const GET_TICKET_CMD: u32 = 2005;
pub const BATCH_GET_READ_INDEX_CMD: u32 = 2038;
pub const BATCH_MARK_CONVERSATION_READ_CMD: u32 = 2105;

const DELETE_STRANGER_MESSAGE_BODY_FIELD: u32 = 1002;
const DELETE_STRANGER_CONVERSATION_BODY_FIELD: u32 = 1003;
const MARK_STRANGER_READ_BODY_FIELD: u32 = 1005;
const MARK_ALL_STRANGER_READ_BODY_FIELD: u32 = 1006;
const MARK_CONVERSATION_READ_BODY_FIELD: u32 = 604;
const BATCH_MARK_CONVERSATION_READ_BODY_FIELD: u32 = 613;

/// Return the full `imapi.douyin.com` URL for a supported IM command ID.
pub fn im_endpoint(command: u32) -> Option<&'static str> {
    match command {
        100 => Some("https://imapi.douyin.com/v1/message/send"),
        211 => Some("https://imapi.douyin.com/v1/message/get_by_id"),
        603 => Some("https://imapi.douyin.com/v1/conversation/delete"),
        609 => Some("https://imapi.douyin.com/v2/conversation/create"),
        610 => Some("https://imapi.douyin.com/v2/conversation/get_info_list"),
        614 => Some("https://imapi.douyin.com/v1/conversation/dissolve"),
        650 => Some("https://imapi.douyin.com/v1/conversation/add_participants"),
        652 => Some("https://imapi.douyin.com/v1/conversation/leave"),
        701 => Some("https://imapi.douyin.com/v1/message/delete"),
        702 => Some("https://imapi.douyin.com/v1/message/recall"),
        705 => Some("https://imapi.douyin.com/v1/message/set_property"),
        901 => Some("https://imapi.douyin.com/v1/conversation/get_core_info"),
        921 => Some("https://imapi.douyin.com/v1/conversation/set_setting_info"),
        1003 => Some("https://imapi.douyin.com/v1/stranger/delete_message"),
        1004 => Some("https://imapi.douyin.com/v1/stranger/delete_conversation"),
        1006 => Some("https://imapi.douyin.com/v1/stranger/mark_read_conversation"),
        1007 => Some("https://imapi.douyin.com/v1/stranger/mark_read_all_conversations"),
        2000 => Some("https://imapi.douyin.com/v3/conversation/get_read_index"),
        2002 => Some("https://imapi.douyin.com/v3/conversation/mark_read"),
        2005 => Some("https://imapi.douyin.com/v1/conversation/get_ticket"),
        2038 => Some(
            "https://imapi.douyin.com/v1/conversation/batch_get_conversation_participants_readindex",
        ),
        2043 => Some("https://imapi.douyin.com/v1/message/get_message_by_init"),
        2105 => Some("https://imapi.douyin.com/v3/conversation/batch_mark_read"),
        _ => None,
    }
}

/// Conversation coordinates shared across IM requests.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ConversationRef<'a> {
    pub conversation_id: &'a str,
    pub conversation_short_id: u64,
    pub conversation_type: u64,
}

/// Parameters for `2002 MARK_CONVERSATION_READ_V3` or one entry of `2105 BATCH_MARK_CONVERSATION_READ_V3`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MarkConversationReadParams<'a> {
    pub conversation: ConversationRef<'a>,
    pub read_message_index: u64,
    pub conv_unread_count: u64,
    pub total_unread_count: u64,
    pub read_message_index_v2: u64,
    pub read_badge_count: u64,
}

/// Parameters for `921 SET_CONVERSATION_SETTING_INFO`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SetConversationSettingParams<'a> {
    pub conversation: ConversationRef<'a>,
    pub stick_on_top: Option<bool>,
    pub mute: Option<bool>,
    pub favorite: Option<bool>,
    pub push_status: Option<u64>,
}

/// Parameters for `609 CREATE_CONVERSATION_V2`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CreateConversationParams<'a> {
    pub conversation_type: u64,
    pub participants: &'a [u64],
    pub persistent: bool,
    pub idempotent_id: &'a str,
    pub name: Option<&'a str>,
    pub avatar_url: Option<&'a str>,
    pub description: Option<&'a str>,
    pub biz_ext: &'a [(String, String)],
}

/// Encode `702 RECALL_MESSAGE` (`RecallMessageRequestBody`).
pub fn build_recall_message_request(
    envelope: &[u8],
    conversation: &ConversationRef<'_>,
    server_message_id: u64,
    sequence: Option<u64>,
) -> Result<Vec<u8>> {
    let body = encode_fields(&[
        string_field(1, conversation.conversation_id),
        varint_field(2, conversation.conversation_short_id),
        varint_field(3, conversation.conversation_type),
        varint_field(4, server_message_id),
    ]);
    build_command_request(envelope, RECALL_MESSAGE_CMD, &body, sequence)
}

/// Parse `702 RECALL_MESSAGE` response (`RecallMessageResponseBody { 1: toast }`).
pub fn parse_recall_message_response(data: &[u8]) -> Result<Value> {
    let resp = response_body(data, RECALL_MESSAGE_CMD)?;
    if let Some(gw) = resp.gateway {
        return Ok(json!({
            "protobuf_status": resp.status,
            "status_text": resp.status_text,
            "gateway": gw,
            "business_status": Value::Null,
            "toast": Value::Null,
        }));
    }
    let toast = resp
        .body
        .as_deref()
        .and_then(|b| decode_fields(b).ok())
        .and_then(|fields| text_value(get_field(&fields, 1, Some(2))))
        .filter(|s| !s.trim().is_empty());
    Ok(json!({
        "protobuf_status": resp.status,
        "status_text": resp.status_text,
        "gateway": Value::Null,
        "business_status": if resp.status == 0 { json!(0) } else { Value::Null },
        "toast": toast,
    }))
}

/// Encode `701 DELETE_MESSAGE` (`DeleteMessageRequestBody`).
pub fn build_delete_message_request(
    envelope: &[u8],
    conversation: &ConversationRef<'_>,
    server_message_id: u64,
    sequence: Option<u64>,
) -> Result<Vec<u8>> {
    let body = encode_fields(&[
        string_field(1, conversation.conversation_id),
        varint_field(2, conversation.conversation_short_id),
        varint_field(3, conversation.conversation_type),
        varint_field(4, server_message_id),
    ]);
    build_command_request(envelope, DELETE_MESSAGE_CMD, &body, sequence)
}

/// Encode `1003 DELETE_STRANGER_MESSAGE` (body field `1002`).
pub fn build_delete_stranger_message_request(
    envelope: &[u8],
    conversation_short_id: u64,
    server_message_id: u64,
    sequence: Option<u64>,
) -> Result<Vec<u8>> {
    let body = encode_fields(&[
        varint_field(1, server_message_id),
        varint_field(2, conversation_short_id),
    ]);
    build_command_request_with_body_field(
        envelope,
        DELETE_STRANGER_MESSAGE_CMD,
        DELETE_STRANGER_MESSAGE_BODY_FIELD,
        &body,
        sequence,
    )
}

/// Encode `603 MARK_CONVERSATION_DELETE` (`DeleteConversationRequestBody`).
pub fn build_delete_conversation_request(
    envelope: &[u8],
    conversation: &ConversationRef<'_>,
    last_message_index: u64,
    badge_count: u64,
    sequence: Option<u64>,
) -> Result<Vec<u8>> {
    let mut fields = vec![
        string_field(1, conversation.conversation_id),
        varint_field(2, conversation.conversation_short_id),
        varint_field(3, conversation.conversation_type),
    ];
    if last_message_index > 0 {
        fields.push(varint_field(4, last_message_index));
    }
    if badge_count > 0 {
        fields.push(varint_field(6, badge_count));
    }
    build_command_request(
        envelope,
        DELETE_CONVERSATION_CMD,
        &encode_fields(&fields),
        sequence,
    )
}

/// Encode `1004 DELETE_STRANGER_CONVERSATION` (body field `1003`).
pub fn build_delete_stranger_conversation_request(
    envelope: &[u8],
    conversation_short_id: u64,
    sequence: Option<u64>,
) -> Result<Vec<u8>> {
    let body = encode_fields(&[varint_field(1, conversation_short_id)]);
    build_command_request_with_body_field(
        envelope,
        DELETE_STRANGER_CONVERSATION_CMD,
        DELETE_STRANGER_CONVERSATION_BODY_FIELD,
        &body,
        sequence,
    )
}

fn encode_mark_read_entry(params: &MarkConversationReadParams<'_>) -> Vec<u8> {
    let mut fields = vec![
        string_field(1, params.conversation.conversation_id),
        varint_field(2, params.conversation.conversation_short_id),
        varint_field(3, params.conversation.conversation_type),
        varint_field(4, params.read_message_index),
        varint_field(5, params.conv_unread_count),
        varint_field(6, params.total_unread_count),
        varint_field(7, params.read_message_index_v2),
    ];
    if params.read_badge_count > 0 {
        fields.push(varint_field(8, params.read_badge_count));
    }
    encode_fields(&fields)
}

/// Encode `2002 MARK_CONVERSATION_READ_V3` (body field `604`).
pub fn build_mark_conversation_read_request(
    envelope: &[u8],
    params: &MarkConversationReadParams<'_>,
    sequence: Option<u64>,
) -> Result<Vec<u8>> {
    let body = encode_mark_read_entry(params);
    build_command_request_with_body_field(
        envelope,
        MARK_CONVERSATION_READ_CMD,
        MARK_CONVERSATION_READ_BODY_FIELD,
        &body,
        sequence,
    )
}

/// Encode `2105 BATCH_MARK_CONVERSATION_READ_V3` (body field `613`).
pub fn build_batch_mark_conversation_read_request(
    envelope: &[u8],
    entries: &[MarkConversationReadParams<'_>],
    sequence: Option<u64>,
) -> Result<Vec<u8>> {
    let fields: Vec<Field> = entries
        .iter()
        .map(|entry| bytes_field(1, encode_mark_read_entry(entry)))
        .collect();
    build_command_request_with_body_field(
        envelope,
        BATCH_MARK_CONVERSATION_READ_CMD,
        BATCH_MARK_CONVERSATION_READ_BODY_FIELD,
        &encode_fields(&fields),
        sequence,
    )
}

/// Encode `1006 MARK_STRANGER_CONVERSATION_READ` (body field `1005`).
pub fn build_mark_stranger_read_request(
    envelope: &[u8],
    conversation_short_id: u64,
    sequence: Option<u64>,
) -> Result<Vec<u8>> {
    let body = encode_fields(&[varint_field(1, conversation_short_id)]);
    build_command_request_with_body_field(
        envelope,
        MARK_STRANGER_READ_CMD,
        MARK_STRANGER_READ_BODY_FIELD,
        &body,
        sequence,
    )
}

/// Encode `1007 MARK_ALL_STRANGER_CONVERSATIONS_READ` (body field `1006`).
pub fn build_mark_all_stranger_read_request(
    envelope: &[u8],
    sequence: Option<u64>,
) -> Result<Vec<u8>> {
    build_command_request_with_body_field(
        envelope,
        MARK_ALL_STRANGER_READ_CMD,
        MARK_ALL_STRANGER_READ_BODY_FIELD,
        &[],
        sequence,
    )
}

/// Encode `211 GET_MESSAGE_INFO_BY_SERVER_ID` (`GetMessageByIdRequestBody`).
pub fn build_get_message_by_id_request(
    envelope: &[u8],
    conversation: &ConversationRef<'_>,
    server_message_id: u64,
    sequence: Option<u64>,
) -> Result<Vec<u8>> {
    let body = encode_fields(&[
        string_field(1, conversation.conversation_id),
        varint_field(2, conversation.conversation_type),
        varint_field(3, conversation.conversation_short_id),
        varint_field(4, server_message_id),
    ]);
    build_command_request(envelope, GET_MESSAGE_BY_ID_CMD, &body, sequence)
}

/// Parse `211 GET_MESSAGE_INFO_BY_SERVER_ID` response into normalized message info.
pub fn parse_get_message_by_id_response(data: &[u8]) -> Result<Value> {
    let resp = response_body(data, GET_MESSAGE_BY_ID_CMD)?;
    if let Some(gw) = resp.gateway {
        return Ok(
            json!({ "protobuf_status": resp.status, "gateway": gw, "message": Value::Null }),
        );
    }
    let message = resp
        .body
        .as_deref()
        .and_then(|b| decode_fields(b).ok())
        .and_then(|fields| {
            let msg_info = get_field(&fields, 1, Some(2))?.as_bytes()?;
            let info_fields = decode_fields(msg_info).ok()?;
            let status = get_field(&info_fields, 1, Some(0)).and_then(Field::as_varint);
            let msg_bytes = get_field(&info_fields, 2, Some(2))?.as_bytes()?;
            let mut normalized = normalize_message_any(msg_bytes)?;
            if let Some(obj) = normalized.as_object_mut() {
                obj.insert("message_info_status".to_owned(), json!(status));
            }
            Some(normalized)
        });
    Ok(json!({
        "protobuf_status": resp.status,
        "status_text": resp.status_text,
        "gateway": Value::Null,
        "message": message,
    }))
}

/// Encode `2038 BATCH_GET_CONVERSATION_PARTICIPANTS_READINDEX`.
pub fn build_batch_get_read_index_request(
    envelope: &[u8],
    conversations: &[ConversationRef<'_>],
    request_from: &str,
    min_index_required: bool,
    sequence: Option<u64>,
) -> Result<Vec<u8>> {
    let mut fields = Vec::new();
    for conv in conversations {
        fields.push(string_field(1, conv.conversation_id));
    }
    for conv in conversations {
        fields.push(varint_field(2, conv.conversation_short_id));
    }
    if !request_from.is_empty() {
        fields.push(string_field(3, request_from));
    }
    if min_index_required {
        fields.push(varint_field(4, 1));
    }
    build_command_request(
        envelope,
        BATCH_GET_READ_INDEX_CMD,
        &encode_fields(&fields),
        sequence,
    )
}

/// Parse `2038 BATCH_GET_CONVERSATION_PARTICIPANTS_READINDEX` response.
pub fn parse_batch_get_read_index_response(data: &[u8]) -> Result<Value> {
    let resp = response_body(data, BATCH_GET_READ_INDEX_CMD)?;
    if let Some(gw) = resp.gateway {
        return Ok(json!({ "protobuf_status": resp.status, "gateway": gw, "conversations": [] }));
    }
    let mut conversations = Vec::new();
    if let Some(body) = resp.body.as_deref() {
        let fields = decode_fields(body)?;
        for entry in get_fields(&fields, 1, Some(2)) {
            let Some(entry_bytes) = entry.as_bytes() else {
                continue;
            };
            let Ok(ef) = decode_fields(entry_bytes) else {
                continue;
            };
            let conversation_id = text_value(get_field(&ef, 1, Some(2))).unwrap_or_default();
            let conversation_short_id = get_field(&ef, 2, Some(0))
                .and_then(Field::as_varint)
                .map(|v| v.to_string());
            let mut participants = Vec::new();
            for p in get_fields(&ef, 3, Some(2)) {
                let Some(pb) = p.as_bytes() else {
                    continue;
                };
                let Ok(pf) = decode_fields(pb) else {
                    continue;
                };
                participants.push(json!({
                    "uid": get_field(&pf, 1, Some(0)).and_then(Field::as_varint).map(|v| v.to_string()),
                    "sec_uid": text_value(get_field(&pf, 2, Some(2))),
                    "read_index": get_field(&pf, 3, Some(0)).and_then(Field::as_varint).map(|v| v.to_string()),
                    "read_index_v2": get_field(&pf, 4, Some(0)).and_then(Field::as_varint).map(|v| v.to_string()),
                    "min_index": get_field(&pf, 5, Some(0)).and_then(Field::as_varint).map(|v| v.to_string()),
                }));
            }
            conversations.push(json!({
                "conversation_id": conversation_id,
                "conversation_short_id": conversation_short_id,
                "participants": participants,
            }));
        }
    }
    Ok(json!({
        "protobuf_status": resp.status,
        "status_text": resp.status_text,
        "gateway": Value::Null,
        "conversations": conversations,
    }))
}

fn parse_participant_read_index(pb: &[u8]) -> Option<Value> {
    let pf = decode_fields(pb).ok()?;
    Some(json!({
        "uid": get_field(&pf, 1, Some(0)).and_then(Field::as_varint).map(|v| v.to_string()),
        "sec_uid": text_value(get_field(&pf, 2, Some(2))),
        "read_index": get_field(&pf, 3, Some(0)).and_then(Field::as_varint).map(|v| v.to_string()),
        "read_index_v2": get_field(&pf, 4, Some(0)).and_then(Field::as_varint).map(|v| v.to_string()),
        "min_index": get_field(&pf, 5, Some(0)).and_then(Field::as_varint).map(|v| v.to_string()),
    }))
}

/// Encode `2000 GET_CONVERSATION_PARTICIPANTS_READ_INDEX_V3`.
pub fn build_get_read_index_v3_request(
    envelope: &[u8],
    conversation: &ConversationRef<'_>,
    sequence: Option<u64>,
) -> Result<Vec<u8>> {
    let body = encode_fields(&[
        varint_field(1, conversation.conversation_short_id),
        varint_field(2, conversation.conversation_type),
        string_field(3, conversation.conversation_id),
    ]);
    build_command_request(envelope, GET_READ_INDEX_V3_CMD, &body, sequence)
}

/// Parse `2000 GET_CONVERSATION_PARTICIPANTS_READ_INDEX_V3` response.
pub fn parse_get_read_index_v3_response(data: &[u8]) -> Result<Value> {
    let resp = response_body(data, GET_READ_INDEX_V3_CMD)?;
    if let Some(gw) = resp.gateway {
        return Ok(json!({
            "protobuf_status": resp.status,
            "status_text": resp.status_text,
            "gateway": gw,
            "participants": [],
        }));
    }
    let mut participants = Vec::new();
    if let Some(body) = resp.body.as_deref() {
        let fields = decode_fields(body)?;
        for entry in get_fields(&fields, 1, Some(2)) {
            if let Some(pb) = entry.as_bytes()
                && let Some(parsed) = parse_participant_read_index(pb)
            {
                participants.push(parsed);
            }
        }
    }
    Ok(json!({
        "protobuf_status": resp.status,
        "status_text": resp.status_text,
        "gateway": Value::Null,
        "participants": participants,
    }))
}

/// Encode `2005 GET_TICKET` (`GetTicketRequestBody`, `ticket_type = 3` (`TICKET_TYPE_WEB`)).
pub fn build_get_ticket_request(
    envelope: &[u8],
    conversation: &ConversationRef<'_>,
    to_id: u64,
    sequence: Option<u64>,
) -> Result<Vec<u8>> {
    let mut fields = vec![
        varint_field(1, 3),
        varint_field(2, conversation.conversation_type),
    ];
    if to_id > 0 {
        fields.push(varint_field(4, to_id));
    }
    if conversation.conversation_short_id > 0 {
        fields.push(varint_field(5, conversation.conversation_short_id));
    }
    build_command_request(envelope, GET_TICKET_CMD, &encode_fields(&fields), sequence)
}

/// Parse `2005 GET_TICKET` response.
pub fn parse_get_ticket_response(data: &[u8]) -> Result<Value> {
    let resp = response_body(data, GET_TICKET_CMD)?;
    if let Some(gw) = resp.gateway {
        return Ok(json!({
            "protobuf_status": resp.status,
            "status_text": resp.status_text,
            "gateway": gw,
            "ticket": Value::Null,
        }));
    }
    let ticket = resp
        .body
        .as_deref()
        .and_then(|b| decode_fields(b).ok())
        .and_then(|fields| text_value(get_field(&fields, 1, Some(2))))
        .filter(|s| !s.trim().is_empty());
    Ok(json!({
        "protobuf_status": resp.status,
        "status_text": resp.status_text,
        "gateway": Value::Null,
        "ticket": ticket,
    }))
}

fn parse_core_info_bytes(raw: &[u8]) -> Option<Value> {
    let cf = decode_fields(raw).ok()?;
    Some(json!({
        "conversation_id": text_value(get_field(&cf, 1, Some(2))),
        "conversation_short_id": get_field(&cf, 2, Some(0)).and_then(Field::as_varint).map(|v| v.to_string()),
        "conversation_type": get_field(&cf, 3, Some(0)).and_then(Field::as_varint),
        "info_version": get_field(&cf, 4, Some(0)).and_then(Field::as_varint).map(|v| v.to_string()),
        "name": text_value(get_field(&cf, 5, Some(2))),
        "desc": text_value(get_field(&cf, 6, Some(2))),
        "icon": text_value(get_field(&cf, 7, Some(2))),
        "inbox_type": get_field(&cf, 8, Some(0)).and_then(Field::as_varint),
        "notice": text_value(get_field(&cf, 9, Some(2))),
        "ext": parse_map_entries(&cf, 11),
        "owner_uid": get_field(&cf, 12, Some(0)).and_then(Field::as_varint).map(|v| v.to_string()),
        "sec_owner": text_value(get_field(&cf, 13, Some(2))),
    }))
}

fn parse_setting_info_bytes(raw: &[u8]) -> Option<Value> {
    let sf = decode_fields(raw).ok()?;
    Some(json!({
        "conversation_id": text_value(get_field(&sf, 1, Some(2))),
        "conversation_short_id": get_field(&sf, 2, Some(0)).and_then(Field::as_varint).map(|v| v.to_string()),
        "conversation_type": get_field(&sf, 3, Some(0)).and_then(Field::as_varint),
        "min_index": get_field(&sf, 4, Some(0)).and_then(Field::as_varint).map(|v| v.to_string()),
        "read_index": get_field(&sf, 5, Some(0)).and_then(Field::as_varint).map(|v| v.to_string()),
        "mute": get_field(&sf, 6, Some(0)).and_then(Field::as_varint).is_some_and(|v| v != 0),
        "stick_on_top": get_field(&sf, 7, Some(0)).and_then(Field::as_varint).is_some_and(|v| v != 0),
        "inbox_type": get_field(&sf, 8, Some(0)).and_then(Field::as_varint),
        "setting_version": get_field(&sf, 10, Some(0)).and_then(Field::as_varint).map(|v| v.to_string()),
        "favorite": get_field(&sf, 11, Some(0)).and_then(Field::as_varint).is_some_and(|v| v != 0),
        "set_top_time": get_field(&sf, 12, Some(0)).and_then(Field::as_varint).map(|v| v.to_string()),
        "set_favorite_time": get_field(&sf, 13, Some(0)).and_then(Field::as_varint).map(|v| v.to_string()),
        "read_index_v2": get_field(&sf, 14, Some(0)).and_then(Field::as_varint).map(|v| v.to_string()),
        "min_index_v2": get_field(&sf, 15, Some(0)).and_then(Field::as_varint).map(|v| v.to_string()),
        "read_badge_count": get_field(&sf, 16, Some(0)).and_then(Field::as_varint),
        "push_status": get_field(&sf, 30, Some(0)).and_then(Field::as_varint),
        "ext": parse_map_entries(&sf, 9),
    }))
}

/// Encode `610 GET_CONVERSATION_INFO_LIST_V2` (`GetConversationInfoListV2RequestBody`).
pub fn build_get_conversation_info_list_v2_request(
    envelope: &[u8],
    conversations: &[ConversationRef<'_>],
    sequence: Option<u64>,
) -> Result<Vec<u8>> {
    let mut list_fields = Vec::with_capacity(conversations.len());
    for conv in conversations {
        let item = encode_fields(&[
            string_field(1, conv.conversation_id),
            varint_field(2, conv.conversation_short_id),
            varint_field(3, conv.conversation_type),
        ]);
        list_fields.push(bytes_field(1, item));
    }
    build_command_request(
        envelope,
        GET_CONVERSATION_INFO_LIST_V2_CMD,
        &encode_fields(&list_fields),
        sequence,
    )
}

/// Parse `610 GET_CONVERSATION_INFO_LIST_V2` response into normalized `ConversationInfoV2` entries.
pub fn parse_get_conversation_info_list_v2_response(data: &[u8]) -> Result<Value> {
    let resp = response_body(data, GET_CONVERSATION_INFO_LIST_V2_CMD)?;
    if let Some(gw) = resp.gateway {
        return Ok(json!({
            "protobuf_status": resp.status,
            "status_text": resp.status_text,
            "gateway": gw,
            "conversations": [],
        }));
    }
    let mut conversations = Vec::new();
    if let Some(body) = resp.body.as_deref() {
        let fields = decode_fields(body)?;
        for entry in get_fields(&fields, 1, Some(2)) {
            let Some(raw) = entry.as_bytes() else {
                continue;
            };
            let Ok(cf) = decode_fields(raw) else {
                continue;
            };
            let participants = get_field(&cf, 6, Some(2))
                .and_then(Field::as_bytes)
                .map_or_else(
                    || json!({"participants": [], "has_more": false, "cursor": "0"}),
                    parse_participants_page,
                );
            let core_info = get_field(&cf, 50, Some(2))
                .and_then(Field::as_bytes)
                .and_then(parse_core_info_bytes)
                .unwrap_or(Value::Null);
            let setting_info = get_field(&cf, 51, Some(2))
                .and_then(Field::as_bytes)
                .and_then(parse_setting_info_bytes)
                .unwrap_or(Value::Null);
            conversations.push(json!({
                "conversation_id": text_value(get_field(&cf, 1, Some(2))),
                "conversation_short_id": get_field(&cf, 2, Some(0)).and_then(Field::as_varint).map(|v| v.to_string()),
                "conversation_type": get_field(&cf, 3, Some(0)).and_then(Field::as_varint),
                "ticket": text_value(get_field(&cf, 4, Some(2))),
                "participants": participants,
                "participants_count": get_field(&cf, 7, Some(0)).and_then(Field::as_varint),
                "is_participant": get_field(&cf, 8, Some(0)).and_then(Field::as_varint).map(|v| v != 0),
                "inbox_type": get_field(&cf, 9, Some(0)).and_then(Field::as_varint),
                "badge_count": get_field(&cf, 10, Some(0)).and_then(Field::as_varint),
                "core_info": core_info,
                "setting_info": setting_info,
            }));
        }
    }
    Ok(json!({
        "protobuf_status": resp.status,
        "status_text": resp.status_text,
        "gateway": Value::Null,
        "conversations": conversations,
    }))
}

/// Encode `901 GET_CONVERSATION_CORE_INFO`.
pub fn build_get_conversation_core_info_request(
    envelope: &[u8],
    conversation: &ConversationRef<'_>,
    sequence: Option<u64>,
) -> Result<Vec<u8>> {
    let body = encode_fields(&[
        string_field(1, conversation.conversation_id),
        varint_field(2, conversation.conversation_short_id),
        varint_field(3, conversation.conversation_type),
    ]);
    build_command_request(envelope, GET_CONVERSATION_CORE_INFO_CMD, &body, sequence)
}

/// Parse `901 GET_CONVERSATION_CORE_INFO` response.
pub fn parse_conversation_core_info_response(data: &[u8]) -> Result<Value> {
    let resp = response_body(data, GET_CONVERSATION_CORE_INFO_CMD)?;
    if let Some(gw) = resp.gateway {
        return Ok(json!({
            "protobuf_status": resp.status,
            "status_text": resp.status_text,
            "gateway": gw,
            "core_info": Value::Null,
        }));
    }
    let core_info = resp
        .body
        .as_deref()
        .and_then(|b| decode_fields(b).ok())
        .and_then(|fields| {
            let raw = get_field(&fields, 1, Some(2))?.as_bytes()?;
            parse_core_info_bytes(raw)
        });
    Ok(json!({
        "protobuf_status": resp.status,
        "status_text": resp.status_text,
        "gateway": Value::Null,
        "core_info": core_info,
    }))
}

/// Encode `921 SET_CONVERSATION_SETTING_INFO`.
pub fn build_set_conversation_setting_request(
    envelope: &[u8],
    params: &SetConversationSettingParams<'_>,
    sequence: Option<u64>,
) -> Result<Vec<u8>> {
    let mut fields = vec![
        string_field(1, params.conversation.conversation_id),
        varint_field(2, params.conversation.conversation_short_id),
        varint_field(3, params.conversation.conversation_type),
    ];
    if let Some(stick) = params.stick_on_top {
        fields.push(varint_field(4, u64::from(stick)));
    }
    if let Some(mute) = params.mute {
        fields.push(varint_field(5, u64::from(mute)));
    }
    if let Some(fav) = params.favorite {
        fields.push(varint_field(6, u64::from(fav)));
    }
    if let Some(push) = params.push_status {
        fields.push(varint_field(7, push));
    }
    build_command_request(
        envelope,
        SET_CONVERSATION_SETTING_CMD,
        &encode_fields(&fields),
        sequence,
    )
}

/// Parse `921 SET_CONVERSATION_SETTING_INFO` response.
pub fn parse_set_conversation_setting_response(data: &[u8]) -> Result<Value> {
    let resp = response_body(data, SET_CONVERSATION_SETTING_CMD)?;
    if let Some(gw) = resp.gateway {
        return Ok(
            json!({ "protobuf_status": resp.status, "gateway": gw, "business_status": Value::Null }),
        );
    }
    let mut business_status = Value::Null;
    let mut check_code = Value::Null;
    let mut check_message = Value::Null;
    let mut setting_info = Value::Null;
    if let Some(body) = resp.body.as_deref() {
        let fields = decode_fields(body)?;
        business_status = json!(
            get_field(&fields, 2, Some(0))
                .and_then(Field::as_varint)
                .unwrap_or(0)
        );
        check_code = json!(get_field(&fields, 3, Some(0)).and_then(Field::as_varint));
        check_message = json!(text_value(get_field(&fields, 4, Some(2))));
        if let Some(raw) = get_field(&fields, 1, Some(2)).and_then(Field::as_bytes)
            && let Some(parsed) = parse_setting_info_bytes(raw)
        {
            setting_info = parsed;
        }
    }
    Ok(json!({
        "protobuf_status": resp.status,
        "status_text": resp.status_text,
        "gateway": Value::Null,
        "business_status": business_status,
        "check_code": check_code,
        "check_message": check_message,
        "setting_info": setting_info,
    }))
}

/// Encode `609 CREATE_CONVERSATION_V2` (`CreateConversationV2RequestBody`).
pub fn build_create_conversation_request(
    envelope: &[u8],
    params: &CreateConversationParams<'_>,
    sequence: Option<u64>,
) -> Result<Vec<u8>> {
    let mut fields = vec![varint_field(1, params.conversation_type)];
    for &uid in params.participants {
        fields.push(varint_field(2, uid));
    }
    if params.persistent {
        fields.push(varint_field(3, 1));
    }
    if !params.idempotent_id.is_empty() {
        fields.push(string_field(4, params.idempotent_id));
    }
    if let Some(name) = params.name.filter(|s| !s.is_empty()) {
        fields.push(string_field(6, name));
    }
    if let Some(avatar) = params.avatar_url.filter(|s| !s.is_empty()) {
        fields.push(string_field(7, avatar));
    }
    if let Some(desc) = params.description.filter(|s| !s.is_empty()) {
        fields.push(string_field(8, desc));
    }
    for (k, v) in params.biz_ext {
        fields.push(map_entry_field(11, k, v));
    }
    build_command_request(
        envelope,
        CREATE_CONVERSATION_V2_CMD,
        &encode_fields(&fields),
        sequence,
    )
}

/// Parse `609 CREATE_CONVERSATION_V2` response.
pub fn parse_create_conversation_response(data: &[u8]) -> Result<Value> {
    let resp = response_body(data, CREATE_CONVERSATION_V2_CMD)?;
    if let Some(gw) = resp.gateway {
        return Ok(
            json!({ "protobuf_status": resp.status, "gateway": gw, "business_status": Value::Null }),
        );
    }
    let mut conversation = Value::Null;
    let mut check_code = Value::Null;
    let mut check_message = Value::Null;
    let mut business_status = Value::Null;
    if let Some(body) = resp.body.as_deref() {
        let fields = decode_fields(body)?;
        check_code = json!(get_field(&fields, 2, Some(0)).and_then(Field::as_varint));
        check_message = json!(text_value(get_field(&fields, 3, Some(2))));
        business_status = json!(
            get_field(&fields, 5, Some(0))
                .and_then(Field::as_varint)
                .unwrap_or(0)
        );
        if let Some(raw) = get_field(&fields, 1, Some(2)).and_then(Field::as_bytes)
            && let Ok(cf) = decode_fields(raw)
        {
            conversation = json!({
                "conversation_id": text_value(get_field(&cf, 1, Some(2))),
                "conversation_short_id": get_field(&cf, 2, Some(0)).and_then(Field::as_varint).map(|v| v.to_string()),
                "conversation_type": get_field(&cf, 3, Some(0)).and_then(Field::as_varint),
                "ticket": text_value(get_field(&cf, 4, Some(2))),
            });
        }
    }
    Ok(json!({
        "protobuf_status": resp.status,
        "status_text": resp.status_text,
        "gateway": Value::Null,
        "business_status": business_status,
        "check_code": check_code,
        "check_message": check_message,
        "conversation": conversation,
    }))
}

/// Encode `650 ADD_CONVERSATION_PARTICIPANTS`.
pub fn build_add_participants_request(
    envelope: &[u8],
    conversation: &ConversationRef<'_>,
    participants: &[u64],
    biz_ext: &[(String, String)],
    sequence: Option<u64>,
) -> Result<Vec<u8>> {
    let mut fields = vec![
        string_field(1, conversation.conversation_id),
        varint_field(2, conversation.conversation_short_id),
        varint_field(3, conversation.conversation_type),
    ];
    for &uid in participants {
        fields.push(varint_field(4, uid));
    }
    for (k, v) in biz_ext {
        fields.push(map_entry_field(5, k, v));
    }
    build_command_request(
        envelope,
        ADD_PARTICIPANTS_CMD,
        &encode_fields(&fields),
        sequence,
    )
}

/// Parse `650 ADD_CONVERSATION_PARTICIPANTS` response.
pub fn parse_add_participants_response(data: &[u8]) -> Result<Value> {
    let resp = response_body(data, ADD_PARTICIPANTS_CMD)?;
    if let Some(gw) = resp.gateway {
        return Ok(
            json!({ "protobuf_status": resp.status, "gateway": gw, "business_status": Value::Null }),
        );
    }
    let mut success_uids = Vec::new();
    let mut failed_uids = Vec::new();
    let mut business_status = Value::Null;
    let mut check_code = Value::Null;
    let mut check_message = Value::Null;
    if let Some(body) = resp.body.as_deref() {
        let fields = decode_fields(body)?;
        for f in get_fields(&fields, 1, None) {
            collect_packed_or_varint_u64(f, &mut success_uids);
        }
        for f in get_fields(&fields, 2, None) {
            collect_packed_or_varint_u64(f, &mut failed_uids);
        }
        business_status = json!(
            get_field(&fields, 3, Some(0))
                .and_then(Field::as_varint)
                .unwrap_or(0)
        );
        check_code = json!(get_field(&fields, 5, Some(0)).and_then(Field::as_varint));
        check_message = json!(text_value(get_field(&fields, 6, Some(2))));
    }
    Ok(json!({
        "protobuf_status": resp.status,
        "status_text": resp.status_text,
        "gateway": Value::Null,
        "business_status": business_status,
        "check_code": check_code,
        "check_message": check_message,
        "success_participants": success_uids.into_iter().map(|v| v.to_string()).collect::<Vec<_>>(),
        "failed_participants": failed_uids.into_iter().map(|v| v.to_string()).collect::<Vec<_>>(),
    }))
}

fn collect_packed_or_varint_u64(field: &Field, out: &mut Vec<u64>) {
    if let Some(v) = field.as_varint() {
        out.push(v);
    } else if let Some(bytes) = field.as_bytes() {
        let mut offset = 0;
        while offset < bytes.len() {
            let Ok((v, next)) = crate::protobuf::read_varint(bytes, offset) else {
                break;
            };
            out.push(v);
            offset = next;
        }
    }
}

/// Encode `652 LEAVE_CONVERSATION`.
pub fn build_leave_conversation_request(
    envelope: &[u8],
    conversation: &ConversationRef<'_>,
    sequence: Option<u64>,
) -> Result<Vec<u8>> {
    let body = encode_fields(&[
        string_field(1, conversation.conversation_id),
        varint_field(2, conversation.conversation_short_id),
        varint_field(3, conversation.conversation_type),
    ]);
    build_command_request(envelope, LEAVE_CONVERSATION_CMD, &body, sequence)
}

/// Encode `614 DISSOLVE_CONVERSATION`.
pub fn build_dissolve_conversation_request(
    envelope: &[u8],
    conversation: &ConversationRef<'_>,
    sequence: Option<u64>,
) -> Result<Vec<u8>> {
    let body = encode_fields(&[
        string_field(1, conversation.conversation_id),
        varint_field(2, conversation.conversation_short_id),
        varint_field(3, conversation.conversation_type),
    ]);
    build_command_request(envelope, DISSOLVE_CONVERSATION_CMD, &body, sequence)
}

/// Parse an IM command response whose body carries no business status field (status is envelope `status == 0`).
pub fn parse_im_ack_response(data: &[u8], command: u32) -> Result<Value> {
    let resp = response_body(data, command)?;
    Ok(json!({
        "protobuf_status": resp.status,
        "status_text": resp.status_text,
        "gateway": resp.gateway,
        "business_status": if resp.gateway.is_none() && resp.status == 0 { json!(0) } else { Value::Null },
    }))
}

/// Parameters for Douyin Web IM voice-to-text (`/aweme/v1/web/im/message/audio/recognition/`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AudioRecognitionParams<'a> {
    pub uri: &'a str,
    pub sec_uid: &'a str,
    pub uuid: &'a str,
    pub message_id: &'a str,
    pub message_type: u64,
    pub skey: &'a str,
    pub conv_short_id: &'a str,
}

/// Build the JSON POST body for `/aweme/v1/web/im/message/audio/recognition/`.
pub fn build_audio_recognition_request_json(params: &AudioRecognitionParams<'_>) -> Value {
    json!({
        "req_list": [{
            "uri": params.uri,
            "sec_uid": params.sec_uid,
            "uuid": params.uuid,
            "message_id": params.message_id,
            "message_type": params.message_type,
            "skey": params.skey,
            "conv_short_id": params.conv_short_id,
        }]
    })
}

/// Extract recognized text from `/aweme/v1/web/im/message/audio/recognition/` response JSON.
pub fn parse_audio_recognition_response(body: &Value) -> Result<Value> {
    let status_code = body.get("status_code").and_then(Value::as_i64).unwrap_or(0);
    if status_code != 0 {
        return Err(DoudouError::new(
            "AUDIO_RECOGNITION_FAILED",
            "Douyin audio recognition returned a non-zero status code.",
        )
        .with_details(json!({
            "status_code": status_code,
            "status_msg": body.get("status_msg").cloned().unwrap_or(Value::Null),
        })));
    }
    let items = body
        .get("res_list")
        .or_else(|| body.get("data").and_then(|d| d.get("res_list")))
        .or_else(|| body.get("audio_text"))
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    let text = items
        .first()
        .and_then(|item| {
            item.get("text")
                .or_else(|| item.get("asr_text"))
                .or_else(|| item.get("content"))
                .and_then(Value::as_str)
        })
        .or_else(|| body.get("text").and_then(Value::as_str))
        .unwrap_or_default()
        .to_owned();
    Ok(json!({
        "status_code": status_code,
        "text": text,
        "items": items,
    }))
}

/// Decoded Douyin Frontier WebSocket `Frame` (`wss://frontier-im.douyin.com/ws/v2`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FrontierFrame {
    pub seqid: u64,
    pub logid: u64,
    pub service: i32,
    pub method: i32,
    pub headers: BTreeMap<String, String>,
    pub payload_encoding: String,
    pub payload_type: String,
    pub payload: Vec<u8>,
}

/// Maximum decompressed payload size accepted for a single Frontier WebSocket `Frame` (4 MiB).
const MAX_FRONTIER_DECOMPRESSED_BYTES: usize = 4 * 1024 * 1024;

/// Standard LZ4 Frame Format magic number (`0x184D2204` little-endian).
///
/// Note: `0x04` has literal-length nibble `0`, which is mathematically impossible at byte 0 of any
/// valid raw LZ4 block (`offset > 0` requires at least 1 preceding literal), making LZ4 Frame
/// auto-detection 100% disjoint from `@pc-im/im`'s raw LZ4 block format.
const LZ4_FRAME_MAGIC: [u8; 4] = [0x04, 0x22, 0x4D, 0x18];

/// Douyin Web IM Frontier service identifier (`service: 5, method: 1` on `wss://frontier-im.douyin.com/ws/v2`).
pub const IM_FRONTIER_SERVICE_ID: i32 = 5;

/// Douyin Web IM Frontier data push method identifier (`method: 1`).
pub const IM_FRONTIER_DATA_METHOD_ID: i32 = 1;

fn decompress_lz4_block_into(
    input: &[u8],
    out: &mut Vec<u8>,
    max_output_bytes: usize,
    min_backref_floor: usize,
) -> Result<()> {
    let malformed = || {
        DoudouError::new(
            "PROTOCOL_SCHEMA_DRIFTED",
            "Invalid LZ4 block in Frontier WebSocket frame.",
        )
    };
    let mut pos = 0;
    while pos < input.len() {
        let token = input[pos];
        pos += 1;
        let mut lit_len = usize::from(token >> 4);
        if lit_len == 15 {
            loop {
                let &extra = input.get(pos).ok_or_else(malformed)?;
                pos += 1;
                lit_len = lit_len
                    .checked_add(usize::from(extra))
                    .ok_or_else(malformed)?;
                if extra != 255 {
                    break;
                }
            }
        }
        let lit_end = pos.checked_add(lit_len).ok_or_else(malformed)?;
        if lit_end > input.len()
            || out
                .len()
                .checked_add(lit_len)
                .is_none_or(|n| n > max_output_bytes)
        {
            return Err(malformed());
        }
        out.extend_from_slice(&input[pos..lit_end]);
        pos = lit_end;
        if pos == input.len() {
            break;
        }
        if pos + 2 > input.len() {
            return Err(malformed());
        }
        let offset = usize::from(u16::from_le_bytes([input[pos], input[pos + 1]]));
        pos += 2;
        let available_window = out.len().saturating_sub(min_backref_floor);
        if offset == 0 || offset > available_window {
            return Err(malformed());
        }
        let mut match_len = usize::from(token & 0x0f) + 4;
        if (token & 0x0f) == 15 {
            loop {
                let &extra = input.get(pos).ok_or_else(malformed)?;
                pos += 1;
                match_len = match_len
                    .checked_add(usize::from(extra))
                    .ok_or_else(malformed)?;
                if extra != 255 {
                    break;
                }
            }
        }
        if out
            .len()
            .checked_add(match_len)
            .is_none_or(|n| n > max_output_bytes)
        {
            return Err(malformed());
        }
        for _ in 0..match_len {
            let b = out[out.len() - offset];
            out.push(b);
        }
    }
    Ok(())
}

/// Pure safe Rust LZ4 raw block decompressor (for Frontier frames with `payload_encoding == "__lz4"`).
///
/// Caps output at `max_output_bytes` to prevent decompression bombs on untrusted frames.
pub fn decompress_lz4_block(input: &[u8], max_output_bytes: usize) -> Result<Vec<u8>> {
    let mut out = Vec::with_capacity(input.len().saturating_mul(3).min(max_output_bytes));
    decompress_lz4_block_into(input, &mut out, max_output_bytes, 0)?;
    Ok(out)
}

/// Pure safe Rust standard LZ4 Frame (`04 22 4D 18`) decompressor supporting independent and
/// dependent blocks, uncompressed blocks, optional content size, and block/content checksums.
pub fn decompress_lz4_frame(input: &[u8], max_output_bytes: usize) -> Result<Vec<u8>> {
    let malformed = || {
        DoudouError::new(
            "PROTOCOL_SCHEMA_DRIFTED",
            "Invalid LZ4 frame in Frontier WebSocket payload.",
        )
    };
    if input.len() < 11 || input[..4] != LZ4_FRAME_MAGIC {
        return Err(malformed());
    }
    let flg = input[4];
    let bd = input[5];
    // Version bits [7:6] must be 0b01; reserved bit 1 must be 0; preset DictID (bit 0) unsupported.
    if (flg & 0xC2) != 0x40 || (flg & 0x01) != 0 {
        return Err(malformed());
    }
    // BD reserved bits [7] and [3:0] must be 0; BlockMaxSize [6:4] must be in 4..=7.
    let block_max_id = (bd >> 4) & 0x07;
    if (bd & 0x8F) != 0 || !(4..=7).contains(&block_max_id) {
        return Err(malformed());
    }
    let block_independent = (flg & 0x20) != 0;
    let has_block_checksum = (flg & 0x10) != 0;
    let has_content_size = (flg & 0x08) != 0;
    let has_content_checksum = (flg & 0x04) != 0;

    let mut pos = 6usize;
    let declared_size = if has_content_size {
        if pos + 8 > input.len() {
            return Err(malformed());
        }
        let sz = u64::from_le_bytes(input[pos..pos + 8].try_into().expect("8-byte slice"));
        pos += 8;
        let sz_usize = usize::try_from(sz).map_err(|_| malformed())?;
        if sz_usize > max_output_bytes {
            return Err(malformed());
        }
        Some(sz_usize)
    } else {
        None
    };

    // 1-byte Header Checksum (HC)
    if pos >= input.len() {
        return Err(malformed());
    }
    pos += 1;

    let initial_cap = declared_size
        .unwrap_or_else(|| input.len().saturating_mul(2))
        .min(64 * 1024)
        .min(max_output_bytes);
    let mut out = Vec::with_capacity(initial_cap);
    let mut saw_end_mark = false;

    while pos + 4 <= input.len() {
        let header = u32::from_le_bytes(input[pos..pos + 4].try_into().expect("4-byte slice"));
        pos += 4;
        if header == 0 {
            saw_end_mark = true;
            if has_content_checksum {
                if pos + 4 > input.len() {
                    return Err(malformed());
                }
                pos += 4;
            }
            break;
        }
        let uncompressed = (header & 0x8000_0000) != 0;
        let block_len = (header & 0x7FFF_FFFF) as usize;
        let block_end = pos.checked_add(block_len).ok_or_else(malformed)?;
        if block_end > input.len() {
            return Err(malformed());
        }
        let block = &input[pos..block_end];
        pos = block_end;
        if has_block_checksum {
            if pos + 4 > input.len() {
                return Err(malformed());
            }
            pos += 4;
        }
        if uncompressed {
            if out
                .len()
                .checked_add(block.len())
                .is_none_or(|n| n > max_output_bytes)
            {
                return Err(malformed());
            }
            out.extend_from_slice(block);
        } else {
            let floor = if block_independent { out.len() } else { 0 };
            decompress_lz4_block_into(block, &mut out, max_output_bytes, floor)?;
        }
    }

    if !saw_end_mark || pos != input.len() {
        return Err(malformed());
    }
    if let Some(expected) = declared_size
        && out.len() != expected
    {
        return Err(malformed());
    }
    Ok(out)
}

fn decompress_frontier_lz4(input: &[u8], max_output_bytes: usize) -> Result<Vec<u8>> {
    if input.is_empty() {
        return Ok(Vec::new());
    }
    if input.starts_with(&LZ4_FRAME_MAGIC) {
        decompress_lz4_frame(input, max_output_bytes)
    } else {
        decompress_lz4_block(input, max_output_bytes)
    }
}

fn decompress_frontier_gzip(input: &[u8], max_output_bytes: usize) -> Result<Vec<u8>> {
    use std::io::Read as _;
    let malformed = || {
        DoudouError::new(
            "PROTOCOL_SCHEMA_DRIFTED",
            "Invalid or oversized GZIP payload in Frontier WebSocket frame.",
        )
    };
    if input.is_empty() {
        return Ok(Vec::new());
    }
    if input.len() < 10 || input[0] != 0x1f || input[1] != 0x8b {
        return Err(malformed());
    }
    let cap = (max_output_bytes as u64).saturating_add(1);
    let mut decoder = flate2::read::MultiGzDecoder::new(input).take(cap);
    let mut out = Vec::with_capacity(
        input
            .len()
            .saturating_mul(2)
            .min(64 * 1024)
            .min(max_output_bytes),
    );
    decoder.read_to_end(&mut out).map_err(|_| malformed())?;
    if out.len() > max_output_bytes {
        return Err(malformed());
    }
    Ok(out)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum FrontierCompression {
    None,
    Lz4,
    Gzip,
}

fn parse_frontier_compression_tag(raw: &str, source: &str) -> Result<FrontierCompression> {
    let tag = raw.trim();
    if tag.is_empty()
        || tag.eq_ignore_ascii_case("pb")
        || tag.eq_ignore_ascii_case("protobuf")
        || tag.eq_ignore_ascii_case("none")
        || tag.eq_ignore_ascii_case("identity")
        || tag.eq_ignore_ascii_case("raw")
    {
        Ok(FrontierCompression::None)
    } else if tag.eq_ignore_ascii_case("__lz4") || tag.eq_ignore_ascii_case("lz4") {
        Ok(FrontierCompression::Lz4)
    } else if tag.eq_ignore_ascii_case("gzip") || tag.eq_ignore_ascii_case("x-gzip") {
        Ok(FrontierCompression::Gzip)
    } else {
        Err(DoudouError::new(
            "PROTOCOL_SCHEMA_DRIFTED",
            format!("Unsupported Frontier WebSocket {source}: `{tag}`."),
        ))
    }
}

fn resolve_frontier_compression(
    payload_encoding: &str,
    headers: &BTreeMap<String, String>,
) -> Result<FrontierCompression> {
    let enc = parse_frontier_compression_tag(payload_encoding, "payload_encoding")?;
    let hdr = headers
        .iter()
        .find(|(k, _)| k.trim().eq_ignore_ascii_case("compress_type"))
        .map_or(Ok(FrontierCompression::None), |(_, v)| {
            parse_frontier_compression_tag(v, "compress_type")
        })?;
    match (enc, hdr) {
        (FrontierCompression::None, codec) | (codec, FrontierCompression::None) => Ok(codec),
        (a, b) if a == b => Ok(a),
        _ => Err(DoudouError::new(
            "PROTOCOL_SCHEMA_DRIFTED",
            "Conflicting Frontier WebSocket payload_encoding and compress_type header.",
        )),
    }
}

/// Return `true` when raw WebSocket frame bytes represent a Douyin Frontier keepalive heartbeat
/// (e.g. `@pc-im/im`'s literal 2-byte `"hi"` heartbeat in `receiveRaw`).
#[must_use]
pub fn is_frontier_heartbeat_bytes(data: &[u8]) -> bool {
    let trimmed = data.trim_ascii();
    trimmed.is_empty()
        || trimmed.eq_ignore_ascii_case(b"hi")
        || trimmed.eq_ignore_ascii_case(b"ping")
        || trimmed.eq_ignore_ascii_case(b"pong")
}

fn is_frontier_control_payload_type(payload_type: &str) -> bool {
    let pt = payload_type.trim();
    [
        "hb",
        "ack",
        "ping",
        "pong",
        "close",
        "reconnect",
        "subscribe",
        "subscribe_ack",
    ]
    .iter()
    .any(|ctrl| pt.eq_ignore_ascii_case(ctrl))
}

struct RawFrontierEnvelope {
    seqid: u64,
    logid: u64,
    service: i32,
    method: i32,
    headers: BTreeMap<String, String>,
    payload_encoding: String,
    payload_type: String,
    raw_payload: Vec<u8>,
}

fn parse_raw_frontier_envelope(data: &[u8]) -> Result<RawFrontierEnvelope> {
    let fields = decode_fields(data)?;
    let seqid = get_field(&fields, 1, Some(0))
        .and_then(Field::as_varint)
        .unwrap_or(0);
    let logid = get_field(&fields, 2, Some(0))
        .and_then(Field::as_varint)
        .unwrap_or(0);
    let service = get_field(&fields, 3, Some(0))
        .and_then(Field::as_varint)
        .unwrap_or(0) as i32;
    let method = get_field(&fields, 4, Some(0))
        .and_then(Field::as_varint)
        .unwrap_or(0) as i32;
    let mut headers = BTreeMap::new();
    for h in get_fields(&fields, 5, Some(2)) {
        if let Some(hb) = h.as_bytes()
            && let Ok(hf) = decode_fields(hb)
            && let Some(k) = text_value(get_field(&hf, 1, Some(2)))
        {
            headers.insert(
                k,
                text_value(get_field(&hf, 2, Some(2))).unwrap_or_default(),
            );
        }
    }
    let payload_encoding = text_value(get_field(&fields, 6, Some(2))).unwrap_or_default();
    let payload_type = text_value(get_field(&fields, 7, Some(2))).unwrap_or_default();
    let raw_payload = fields
        .into_iter()
        .rev()
        .find_map(|f| match (f.number, f.wire, f.value) {
            (8, 2, crate::protobuf::FieldValue::Bytes(bytes)) => Some(bytes),
            _ => None,
        })
        .unwrap_or_default();
    Ok(RawFrontierEnvelope {
        seqid,
        logid,
        service,
        method,
        headers,
        payload_encoding,
        payload_type,
        raw_payload,
    })
}

fn decode_frontier_payload(
    payload_encoding: &str,
    headers: &BTreeMap<String, String>,
    raw_payload: Vec<u8>,
) -> Result<Vec<u8>> {
    match resolve_frontier_compression(payload_encoding, headers)? {
        FrontierCompression::None => Ok(raw_payload),
        FrontierCompression::Lz4 => {
            decompress_frontier_lz4(&raw_payload, MAX_FRONTIER_DECOMPRESSED_BYTES)
        }
        FrontierCompression::Gzip => {
            decompress_frontier_gzip(&raw_payload, MAX_FRONTIER_DECOMPRESSED_BYTES)
        }
    }
}

/// Decode a binary Frontier WebSocket `Frame` protobuf, decompressing `__lz4` (raw block or LZ4
/// Frame `04 22 4D 18`) and `gzip` (`payload_encoding` or `headers["compress_type"]`).
pub fn parse_frontier_frame(data: &[u8]) -> Result<FrontierFrame> {
    let env = parse_raw_frontier_envelope(data)?;
    let payload = decode_frontier_payload(&env.payload_encoding, &env.headers, env.raw_payload)?;
    Ok(FrontierFrame {
        seqid: env.seqid,
        logid: env.logid,
        service: env.service,
        method: env.method,
        headers: env.headers,
        payload_encoding: env.payload_encoding,
        payload_type: env.payload_type,
        payload,
    })
}

fn im_command_subtype_name(cmd_type: u64) -> &'static str {
    match cmd_type {
        1 => "mark_conversation_read",
        2 => "delete_message",
        3 => "delete_conversation",
        4 => "setting_info_update",
        6 => "core_info_update",
        7 => "participant_update",
        8 => "first_message",
        14 => "new_mark_conversation_read",
        _ => "unknown_command",
    }
}

fn classify_notify_event(
    cmd: u32,
    message: Option<&Value>,
) -> (&'static str, Option<u64>, Option<&'static str>) {
    if cmd == STRANGER_NEW_MSG_NOTIFY_CMD {
        return ("stranger_new_message", None, None);
    }
    let Some(msg) = message else {
        return ("new_message", None, None);
    };
    let msg_type = msg.get("message_type").and_then(Value::as_u64).unwrap_or(0);
    match msg_type {
        50001 => {
            let sub = msg
                .pointer("/content/type")
                .or_else(|| msg.pointer("/content/command_type"))
                .or_else(|| msg.pointer("/ext/s:command_type"))
                .and_then(|v| v.as_u64().or_else(|| v.as_str()?.parse().ok()));
            let sub_name = sub.map(im_command_subtype_name);
            ("command", sub, sub_name)
        }
        50002 => {
            let recalled = msg
                .pointer("/ext/s:is_recalled")
                .and_then(Value::as_str)
                .is_some_and(|v| v.eq_ignore_ascii_case("true") || v == "1");
            if recalled {
                ("message_recalled", None, None)
            } else {
                ("message_ext_updated", None, None)
            }
        }
        50003 => ("min_index_updated", None, None),
        50005 => ("conversation_dissolved", None, None),
        50010 => ("stranger_upgraded", None, None),
        50011 => ("block_updated", None, None),
        50012 => ("message_marked", None, None),
        50013 => ("read_receipt", None, None),
        50016 => ("message_unmarked", None, None),
        70001 | 70002 => ("message_property_updated", None, None),
        _ => ("new_message", None, None),
    }
}

/// Decode a Frontier binary WebSocket frame into a normalized push event.
///
/// Filters out:
/// - Raw keepalive heartbeats (`b"hi"`, `b"ping"`, `b"pong"`, empty frames)
/// - Frontier / `ByteLink` control `payload_type`s (`"hb"`, `"ack"`, `"close"`, `"reconnect"`, `"subscribe"`, `"subscribe_ack"`)
/// - Non-IM Frontier `service` IDs (`service != 0 && service != 5`, e.g. `ByteLink` `service == 9999`)
///   and non-data `method` IDs (`method != 0 && method != 1`)
/// - Client-initiated WebSocket RPC responses (`Response.sequence_id != 0`; server pushes always use `0`)
///
/// Supports:
/// - `500 NEW_MSG_NOTIFY` (normal messages, `50001` command subtypes, `50002` recall/ext updates,
///   `50005` conversation dissolved, `50013` read receipts, `70001`/`70002` property/reaction updates)
/// - `504 NEW_P2P_MSG_NOTIFY` (typing / transient P2P signals)
/// - `1099 STRANGER_NEW_MSG_NOTIFY` (stranger inbox push messages, carried in `ResponseBody.f500`)
pub fn parse_frontier_push_notify(data: &[u8]) -> Result<Option<Value>> {
    if is_frontier_heartbeat_bytes(data) {
        return Ok(None);
    }
    let env = parse_raw_frontier_envelope(data)?;
    if is_frontier_control_payload_type(&env.payload_type) {
        return Ok(None);
    }
    if env.service != 0 && env.service != IM_FRONTIER_SERVICE_ID {
        return Ok(None);
    }
    if env.method != 0 && env.method != IM_FRONTIER_DATA_METHOD_ID {
        return Ok(None);
    }
    if env.raw_payload.is_empty() {
        return Ok(None);
    }
    let payload = decode_frontier_payload(&env.payload_encoding, &env.headers, env.raw_payload)?;
    if payload.is_empty() {
        return Ok(None);
    }
    let frame = FrontierFrame {
        seqid: env.seqid,
        logid: env.logid,
        service: env.service,
        method: env.method,
        headers: env.headers,
        payload_encoding: env.payload_encoding,
        payload_type: env.payload_type,
        payload,
    };
    let outer = decode_fields(&frame.payload)?;
    let sequence_id = get_field(&outer, 2, Some(0))
        .and_then(Field::as_varint)
        .unwrap_or(0);
    if sequence_id != 0 {
        return Ok(None);
    }
    let cmd = get_field(&outer, 1, Some(0))
        .and_then(Field::as_varint)
        .unwrap_or(0) as u32;
    let inbox_type = get_field(&outer, 5, Some(0)).and_then(Field::as_varint);
    let im_log_id = text_value(get_field(&outer, 7, Some(2)));
    let Some(body_bytes) = get_field(&outer, 6, Some(2)).and_then(Field::as_bytes) else {
        return Ok(None);
    };
    let wrapper = decode_fields(body_bytes)?;

    match cmd {
        NEW_MSG_NOTIFY_CMD | STRANGER_NEW_MSG_NOTIFY_CMD => {
            // Verified in Douyin `@pc-im/im`: both 500 and 1099 carry `NewMessageNotify` in
            // `ResponseBody` field 500 (`has_new_message_notify`). Also tolerate field 1099 defensively.
            let Some(notify_bytes) = get_field(&wrapper, NEW_MSG_NOTIFY_CMD, Some(2))
                .or_else(|| {
                    (cmd == STRANGER_NEW_MSG_NOTIFY_CMD)
                        .then(|| get_field(&wrapper, STRANGER_NEW_MSG_NOTIFY_CMD, Some(2)))
                        .flatten()
                })
                .and_then(Field::as_bytes)
            else {
                return Ok(None);
            };
            let nf = decode_fields(notify_bytes)?;
            let mut conv_id = text_value(get_field(&nf, 2, Some(2)));
            let message = get_field(&nf, 5, Some(2))
                .and_then(Field::as_bytes)
                .and_then(normalize_message_any);
            if conv_id.as_deref().is_none_or(str::is_empty) {
                conv_id = message
                    .as_ref()
                    .and_then(|m| m.get("conversation_id"))
                    .and_then(Value::as_str)
                    .map(str::to_owned);
            }
            let message_id = message
                .as_ref()
                .and_then(|m| m.get("message_id"))
                .cloned()
                .unwrap_or(Value::Null);
            let sender = message
                .as_ref()
                .and_then(|m| m.get("sender"))
                .cloned()
                .unwrap_or(Value::Null);
            let text = message
                .as_ref()
                .and_then(|m| m.get("text"))
                .cloned()
                .unwrap_or(Value::Null);
            let create_time_ms = message
                .as_ref()
                .and_then(|m| m.get("create_time_ms"))
                .cloned()
                .unwrap_or(Value::Null);
            let (event_name, command_type, command_name) =
                classify_notify_event(cmd, message.as_ref());
            let mut out = json!({
                "cmd": cmd,
                "event": event_name,
                "service": frame.service,
                "seqid": frame.seqid,
                "logid": frame.logid,
                "im_log_id": im_log_id,
                "inbox_type": inbox_type,
                "conversation_id": conv_id,
                "conversation_type": get_field(&nf, 3, Some(0)).and_then(Field::as_varint),
                "notify_type": get_field(&nf, 4, Some(0)).and_then(Field::as_varint),
                "index_in_conversation": get_field(&nf, 8, Some(0)).and_then(Field::as_varint).map(|v| v.to_string()),
                "index_in_conversation_v2": get_field(&nf, 9, Some(0)).and_then(Field::as_varint).map(|v| v.to_string()),
                "conversation_version": get_field(&nf, 10, Some(0)).and_then(Field::as_varint).map(|v| v.to_string()),
                "cmd_message_index": get_field(&nf, 12, Some(0)).and_then(Field::as_varint).map(|v| v.to_string()),
                "badge_count": get_field(&nf, 13, Some(0)).and_then(Field::as_varint),
                "ref_msg_info": parse_reference_info(get_field(&nf, 15, Some(2))),
                "to_user_id": get_field(&nf, 23, Some(0)).and_then(Field::as_varint).map(|v| v.to_string()),
                "message_id": message_id,
                "sender": sender,
                "text": text,
                "create_time_ms": create_time_ms,
                "message": message,
            });
            if let Some(obj) = out.as_object_mut() {
                if let Some(ct) = command_type {
                    obj.insert("command_type".to_owned(), json!(ct));
                }
                if let Some(cn) = command_name {
                    obj.insert("command_name".to_owned(), json!(cn));
                }
            }
            Ok(Some(out))
        }
        NEW_P2P_MSG_NOTIFY_CMD => {
            let Some(p2p_bytes) =
                get_field(&wrapper, NEW_P2P_MSG_NOTIFY_CMD, Some(2)).and_then(Field::as_bytes)
            else {
                return Ok(None);
            };
            let pf = decode_fields(p2p_bytes)?;
            let content_raw = text_value(get_field(&pf, 8, Some(2))).unwrap_or_default();
            let content: Value =
                serde_json::from_str(&content_raw).unwrap_or(Value::String(content_raw));
            Ok(Some(json!({
                "cmd": cmd,
                "event": "p2p_message",
                "service": frame.service,
                "seqid": frame.seqid,
                "logid": frame.logid,
                "im_log_id": im_log_id,
                "inbox_type": inbox_type,
                "send_type": get_field(&pf, 1, Some(0)).and_then(Field::as_varint),
                "sender_uid": get_field(&pf, 2, Some(0)).and_then(Field::as_varint).map(|v| v.to_string()),
                "sec_sender": text_value(get_field(&pf, 3, Some(2))),
                "conversation_id": text_value(get_field(&pf, 4, Some(2))),
                "conversation_short_id": get_field(&pf, 5, Some(0)).and_then(Field::as_varint).map(|v| v.to_string()),
                "conversation_type": get_field(&pf, 6, Some(0)).and_then(Field::as_varint),
                "message_type": get_field(&pf, 7, Some(0)).and_then(Field::as_varint),
                "content": content,
                "ext": parse_map_entries(&pf, 9),
                "create_time_ms": get_field(&pf, 10, Some(0)).and_then(Field::as_varint),
            })))
        }
        _ => Ok(None),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::protobuf::decode_fields;

    fn template() -> Vec<u8> {
        encode_fields(&[varint_field(1, 203), string_field(3, "web-sdk")])
    }

    fn conv() -> ConversationRef<'static> {
        ConversationRef {
            conversation_id: "group-1",
            conversation_short_id: 987_654,
            conversation_type: 2,
        }
    }

    fn extract_inner(req: &[u8], expected_cmd: u32, expected_body_field: u32) -> Vec<Field> {
        let outer = decode_fields(req).unwrap();
        assert_eq!(
            get_field(&outer, 1, Some(0)).and_then(Field::as_varint),
            Some(u64::from(expected_cmd))
        );
        let wrapper =
            decode_fields(get_field(&outer, 8, Some(2)).unwrap().as_bytes().unwrap()).unwrap();
        decode_fields(
            get_field(&wrapper, expected_body_field, Some(2))
                .unwrap()
                .as_bytes()
                .unwrap(),
        )
        .unwrap()
    }

    #[test]
    fn recall_delete_and_stranger_requests_use_exact_body_fields() {
        let recall = build_recall_message_request(&template(), &conv(), 777, Some(1)).unwrap();
        let rf = extract_inner(&recall, RECALL_MESSAGE_CMD, RECALL_MESSAGE_CMD);
        assert_eq!(
            text_value(get_field(&rf, 1, Some(2))).as_deref(),
            Some("group-1")
        );
        assert_eq!(
            get_field(&rf, 2, Some(0)).and_then(Field::as_varint),
            Some(987_654)
        );
        assert_eq!(
            get_field(&rf, 4, Some(0)).and_then(Field::as_varint),
            Some(777)
        );

        let del_stranger =
            build_delete_stranger_message_request(&template(), 555, 888, Some(2)).unwrap();
        let dsf = extract_inner(&del_stranger, 1003, 1002);
        assert_eq!(
            get_field(&dsf, 1, Some(0)).and_then(Field::as_varint),
            Some(888)
        );
        assert_eq!(
            get_field(&dsf, 2, Some(0)).and_then(Field::as_varint),
            Some(555)
        );

        let mark_read = build_mark_conversation_read_request(
            &template(),
            &MarkConversationReadParams {
                conversation: conv(),
                read_message_index: 42,
                conv_unread_count: 0,
                total_unread_count: 0,
                read_message_index_v2: 42,
                read_badge_count: 1,
            },
            Some(3),
        )
        .unwrap();
        let mrf = extract_inner(&mark_read, 2002, 604);
        assert_eq!(
            get_field(&mrf, 4, Some(0)).and_then(Field::as_varint),
            Some(42)
        );
        assert_eq!(
            get_field(&mrf, 8, Some(0)).and_then(Field::as_varint),
            Some(1)
        );

        let batch = build_batch_mark_conversation_read_request(
            &template(),
            &[MarkConversationReadParams {
                conversation: conv(),
                read_message_index: 99,
                conv_unread_count: 0,
                total_unread_count: 0,
                read_message_index_v2: 99,
                read_badge_count: 0,
            }],
            Some(4),
        )
        .unwrap();
        let bf = extract_inner(&batch, 2105, 613);
        assert_eq!(get_fields(&bf, 1, Some(2)).len(), 1);

        let mark_stranger = build_mark_stranger_read_request(&template(), 321, Some(5)).unwrap();
        let msf = extract_inner(&mark_stranger, 1006, 1005);
        assert_eq!(
            get_field(&msf, 1, Some(0)).and_then(Field::as_varint),
            Some(321)
        );
    }

    #[test]
    fn conversation_settings_group_ops_and_read_index_round_trip() {
        let setting_req = build_set_conversation_setting_request(
            &template(),
            &SetConversationSettingParams {
                conversation: conv(),
                stick_on_top: Some(true),
                mute: Some(false),
                favorite: None,
                push_status: None,
            },
            Some(10),
        )
        .unwrap();
        let sf = extract_inner(&setting_req, 921, 921);
        assert_eq!(
            get_field(&sf, 4, Some(0)).and_then(Field::as_varint),
            Some(1)
        );
        assert_eq!(
            get_field(&sf, 5, Some(0)).and_then(Field::as_varint),
            Some(0)
        );
        assert!(get_field(&sf, 6, None).is_none());

        let create_req = build_create_conversation_request(
            &template(),
            &CreateConversationParams {
                conversation_type: 2,
                participants: &[101, 202],
                persistent: true,
                idempotent_id: "idem-1",
                name: Some("Raid Group"),
                avatar_url: None,
                description: Some("Notes"),
                biz_ext: &[],
            },
            Some(11),
        )
        .unwrap();
        let cf = extract_inner(&create_req, 609, 609);
        assert_eq!(get_fields(&cf, 2, Some(0)).len(), 2);
        assert_eq!(
            text_value(get_field(&cf, 6, Some(2))).as_deref(),
            Some("Raid Group")
        );

        // Parse 2038 read index response
        let participant = encode_fields(&[
            varint_field(1, 1001),
            string_field(2, "sec-1"),
            varint_field(3, 500),
            varint_field(4, 501),
            varint_field(5, 1),
        ]);
        let conv_entry = encode_fields(&[
            string_field(1, "group-1"),
            varint_field(2, 987_654),
            bytes_field(3, participant),
        ]);
        let resp = encode_fields(&[
            varint_field(1, 2038),
            varint_field(3, 0),
            bytes_field(
                6,
                encode_fields(&[bytes_field(
                    2038,
                    encode_fields(&[bytes_field(1, conv_entry)]),
                )]),
            ),
        ]);
        let parsed = parse_batch_get_read_index_response(&resp).unwrap();
        assert_eq!(parsed["conversations"][0]["conversation_id"], "group-1");
        assert_eq!(parsed["conversations"][0]["participants"][0]["uid"], "1001");
        assert_eq!(
            parsed["conversations"][0]["participants"][0]["read_index"],
            "500"
        );
    }

    #[test]
    fn lz4_block_decompression_and_frontier_new_message_notify_decode() {
        // Compress "ABCDABCDABCD" as 4 literals "ABCD" + match offset=4, len=8 (4 + 4)
        let lz4 = [0x44, b'A', b'B', b'C', b'D', 0x04, 0x00];
        assert_eq!(decompress_lz4_block(&lz4, 1024).unwrap(), b"ABCDABCDABCD");

        let msg_body = encode_fields(&[
            string_field(1, "group-1"),
            varint_field(3, 55_555),
            varint_field(6, 7),
            string_field(8, r#"{"text":"live ping"}"#),
            varint_field(10, 1_700_000_000_000),
        ]);
        let notify = encode_fields(&[
            string_field(2, "group-1"),
            varint_field(3, 2),
            varint_field(4, 0),
            bytes_field(5, msg_body),
            varint_field(8, 123),
            varint_field(13, 1),
        ]);
        let im_resp = encode_fields(&[
            varint_field(1, u64::from(NEW_MSG_NOTIFY_CMD)),
            varint_field(3, 0),
            bytes_field(6, encode_fields(&[bytes_field(NEW_MSG_NOTIFY_CMD, notify)])),
        ]);
        let frame = encode_fields(&[
            varint_field(1, 1),
            varint_field(2, 2),
            varint_field(3, 5),
            varint_field(4, 1),
            string_field(6, "pb"),
            bytes_field(8, im_resp),
        ]);
        let event = parse_frontier_push_notify(&frame).unwrap().unwrap();
        assert_eq!(event["event"], "new_message");
        assert_eq!(event["conversation_id"], "group-1");
        assert_eq!(event["message"]["message_id"], "55555");
        assert_eq!(event["message"]["text"], "live ping");
    }

    #[test]
    fn info_list_v2_read_index_v3_and_get_ticket_round_trip() {
        let env = template();
        let conv = ConversationRef {
            conversation_id: "group-1",
            conversation_short_id: 123_456,
            conversation_type: 2,
        };

        // 610 GET_CONVERSATION_INFO_LIST_V2
        let req_610 =
            build_get_conversation_info_list_v2_request(&env, std::slice::from_ref(&conv), Some(1))
                .unwrap();
        let outer = decode_fields(&req_610).unwrap();
        assert_eq!(
            get_field(&outer, 1, Some(0)).and_then(Field::as_varint),
            Some(610)
        );
        let core = encode_fields(&[
            string_field(1, "group-1"),
            varint_field(2, 123_456),
            varint_field(3, 2),
            string_field(5, "Raid Team"),
            varint_field(8, 0),
            string_field(9, "Notice"),
        ]);
        let conv_v2 = encode_fields(&[
            string_field(1, "group-1"),
            varint_field(2, 123_456),
            varint_field(3, 2),
            string_field(4, "live-ticket-610"),
            varint_field(7, 42),
            varint_field(8, 1),
            varint_field(9, 0),
            bytes_field(50, core),
        ]);
        let resp_610 = encode_fields(&[
            varint_field(1, 610),
            varint_field(3, 0),
            bytes_field(
                6,
                encode_fields(&[bytes_field(610, encode_fields(&[bytes_field(1, conv_v2)]))]),
            ),
        ]);
        let parsed_610 = parse_get_conversation_info_list_v2_response(&resp_610).unwrap();
        assert_eq!(parsed_610["conversations"][0]["ticket"], "live-ticket-610");
        assert_eq!(parsed_610["conversations"][0]["participants_count"], 42);
        assert_eq!(
            parsed_610["conversations"][0]["core_info"]["name"],
            "Raid Team"
        );
        assert_eq!(parsed_610["conversations"][0]["inbox_type"], 0);

        // 2000 GET_CONVERSATION_PARTICIPANTS_READ_INDEX_V3
        let req_2000 = build_get_read_index_v3_request(&env, &conv, Some(2)).unwrap();
        let outer_2000 = decode_fields(&req_2000).unwrap();
        assert_eq!(
            get_field(&outer_2000, 1, Some(0)).and_then(Field::as_varint),
            Some(2000)
        );
        let p_idx = encode_fields(&[
            varint_field(1, 1001),
            varint_field(3, 999_000),
            varint_field(4, 13),
        ]);
        let resp_2000 = encode_fields(&[
            varint_field(1, 2000),
            varint_field(3, 0),
            bytes_field(
                6,
                encode_fields(&[bytes_field(2000, encode_fields(&[bytes_field(1, p_idx)]))]),
            ),
        ]);
        let parsed_2000 = parse_get_read_index_v3_response(&resp_2000).unwrap();
        assert_eq!(parsed_2000["participants"][0]["uid"], "1001");
        assert_eq!(parsed_2000["participants"][0]["read_index"], "999000");

        // 2005 GET_TICKET (must use ticket_type = 3 TICKET_TYPE_WEB)
        let req_2005 = build_get_ticket_request(&env, &conv, 1002, Some(3)).unwrap();
        let outer_2005 = decode_fields(&req_2005).unwrap();
        assert_eq!(
            get_field(&outer_2005, 1, Some(0)).and_then(Field::as_varint),
            Some(2005)
        );
        let body_2005 = extract_inner(&req_2005, 2005, 2005);
        assert_eq!(
            get_field(&body_2005, 1, Some(0)).and_then(Field::as_varint),
            Some(3)
        );
        let resp_2005 = encode_fields(&[
            varint_field(1, 2005),
            varint_field(3, 0),
            bytes_field(
                6,
                encode_fields(&[bytes_field(
                    2005,
                    encode_fields(&[string_field(1, "ticket-2005")]),
                )]),
            ),
        ]);
        let parsed_2005 = parse_get_ticket_response(&resp_2005).unwrap();
        assert_eq!(parsed_2005["ticket"], "ticket-2005");
    }

    #[test]
    fn get_message_by_id_and_recall_toast_decode_properly() {
        let msg = encode_fields(&[
            string_field(1, "group-77"),
            varint_field(2, 2),
            varint_field(3, 999_001),
            varint_field(6, 7),
            string_field(8, r#"{"text":"rechecked"}"#),
            varint_field(10, 1_700_000_005_000),
        ]);
        let msg_info = encode_fields(&[varint_field(1, 1), bytes_field(2, msg)]);
        let resp_211 = encode_fields(&[
            varint_field(1, u64::from(GET_MESSAGE_BY_ID_CMD)),
            varint_field(3, 0),
            bytes_field(
                6,
                encode_fields(&[bytes_field(
                    GET_MESSAGE_BY_ID_CMD,
                    encode_fields(&[bytes_field(1, msg_info)]),
                )]),
            ),
        ]);
        let parsed_211 = parse_get_message_by_id_response(&resp_211).unwrap();
        assert_eq!(parsed_211["message"]["message_id"], "999001");
        assert_eq!(parsed_211["message"]["conversation_id"], "group-77");
        assert_eq!(parsed_211["message"]["text"], "rechecked");
        assert_eq!(parsed_211["message"]["message_info_status"], 1);

        let resp_702 = encode_fields(&[
            varint_field(1, u64::from(RECALL_MESSAGE_CMD)),
            varint_field(3, 0),
            bytes_field(
                6,
                encode_fields(&[bytes_field(
                    RECALL_MESSAGE_CMD,
                    encode_fields(&[string_field(1, "你撤回了一条消息")]),
                )]),
            ),
        ]);
        let parsed_702 = parse_recall_message_response(&resp_702).unwrap();
        assert_eq!(parsed_702["business_status"], 0);
        assert_eq!(parsed_702["toast"], "你撤回了一条消息");
    }

    #[test]
    fn frontier_push_decodes_commands_recalls_properties_p2p_and_stranger() {
        let wrap = |cmd: u32, body_field: u32, inner: Vec<u8>| {
            let im_resp = encode_fields(&[
                varint_field(1, u64::from(cmd)),
                varint_field(3, 0),
                varint_field(5, 1),
                bytes_field(6, encode_fields(&[bytes_field(body_field, inner)])),
                string_field(7, "log-abc"),
            ]);
            encode_fields(&[
                varint_field(1, 10),
                varint_field(2, 20),
                varint_field(3, 5),
                varint_field(4, 1),
                bytes_field(8, im_resp),
            ])
        };

        // 500 + 50001 command (mark_conversation_read)
        let cmd_msg = encode_fields(&[
            string_field(1, "conv-1"),
            varint_field(3, 101),
            varint_field(6, 50001),
            string_field(
                8,
                r#"{"type":1,"conversation_id":"conv-1","read_index":55}"#,
            ),
            varint_field(10, 1_700_000_010_000),
        ]);
        let cmd_frame = wrap(
            NEW_MSG_NOTIFY_CMD,
            NEW_MSG_NOTIFY_CMD,
            encode_fields(&[
                string_field(2, "conv-1"),
                varint_field(3, 1),
                bytes_field(5, cmd_msg),
                varint_field(9, 55),
                varint_field(10, 7),
            ]),
        );
        let ev_cmd = parse_frontier_push_notify(&cmd_frame).unwrap().unwrap();
        assert_eq!(ev_cmd["event"], "command");
        assert_eq!(ev_cmd["command_type"], 1);
        assert_eq!(ev_cmd["command_name"], "mark_conversation_read");
        assert_eq!(ev_cmd["im_log_id"], "log-abc");
        assert_eq!(ev_cmd["index_in_conversation_v2"], "55");

        // 500 + 50002 recall
        let recall_msg = encode_fields(&[
            string_field(1, "conv-1"),
            varint_field(3, 102),
            varint_field(6, 50002),
            string_field(8, "{}"),
            map_entry_field(9, "s:is_recalled", "true"),
            varint_field(10, 1_700_000_011_000),
        ]);
        let recall_frame = wrap(
            NEW_MSG_NOTIFY_CMD,
            NEW_MSG_NOTIFY_CMD,
            encode_fields(&[string_field(2, "conv-1"), bytes_field(5, recall_msg)]),
        );
        let ev_recall = parse_frontier_push_notify(&recall_frame).unwrap().unwrap();
        assert_eq!(ev_recall["event"], "message_recalled");

        // 500 + 70002 property update
        let prop_msg = encode_fields(&[
            string_field(1, "conv-1"),
            varint_field(3, 103),
            varint_field(6, 70002),
            string_field(8, "{}"),
            varint_field(10, 1_700_000_012_000),
        ]);
        let prop_frame = wrap(
            NEW_MSG_NOTIFY_CMD,
            NEW_MSG_NOTIFY_CMD,
            encode_fields(&[string_field(2, "conv-1"), bytes_field(5, prop_msg)]),
        );
        assert_eq!(
            parse_frontier_push_notify(&prop_frame).unwrap().unwrap()["event"],
            "message_property_updated"
        );

        // 504 P2P push (typing)
        let p2p_body = encode_fields(&[
            varint_field(1, 0),
            varint_field(2, 8888),
            string_field(3, "sec-peer"),
            string_field(4, "conv-1"),
            varint_field(5, 777),
            varint_field(6, 1),
            varint_field(7, 100),
            string_field(8, r#"{"typing":true}"#),
            map_entry_field(9, "a:p2p", "1"),
            varint_field(10, 1_700_000_013_000),
        ]);
        let p2p_frame = wrap(NEW_P2P_MSG_NOTIFY_CMD, NEW_P2P_MSG_NOTIFY_CMD, p2p_body);
        let ev_p2p = parse_frontier_push_notify(&p2p_frame).unwrap().unwrap();
        assert_eq!(ev_p2p["event"], "p2p_message");
        assert_eq!(ev_p2p["sender_uid"], "8888");
        assert_eq!(ev_p2p["conversation_id"], "conv-1");
        assert_eq!(ev_p2p["content"]["typing"], true);

        // 1099 stranger push (carried inside ResponseBody.f500!)
        let stranger_msg = encode_fields(&[
            string_field(1, "stranger-conv-9"),
            varint_field(3, 104),
            varint_field(6, 7),
            string_field(8, r#"{"text":"hi stranger"}"#),
            varint_field(10, 1_700_000_014_000),
        ]);
        let stranger_frame = wrap(
            STRANGER_NEW_MSG_NOTIFY_CMD,
            NEW_MSG_NOTIFY_CMD,
            encode_fields(&[bytes_field(5, stranger_msg)]),
        );
        let ev_stranger = parse_frontier_push_notify(&stranger_frame)
            .unwrap()
            .unwrap();
        assert_eq!(ev_stranger["event"], "stranger_new_message");
        assert_eq!(ev_stranger["conversation_id"], "stranger-conv-9");
        assert_eq!(ev_stranger["message"]["text"], "hi stranger");
    }

    fn build_sample_im_push_response(sequence_id: u64, text: &str) -> Vec<u8> {
        let msg_body = encode_fields(&[
            string_field(1, "group-1"),
            varint_field(3, 88_888),
            varint_field(6, 7),
            string_field(8, &json!({ "text": text }).to_string()),
            varint_field(10, 1_700_000_020_000),
        ]);
        let notify = encode_fields(&[
            string_field(2, "group-1"),
            varint_field(3, 2),
            bytes_field(5, msg_body),
        ]);
        let mut fields = vec![
            varint_field(1, u64::from(NEW_MSG_NOTIFY_CMD)),
            varint_field(3, 0),
            bytes_field(6, encode_fields(&[bytes_field(NEW_MSG_NOTIFY_CMD, notify)])),
        ];
        if sequence_id != 0 {
            fields.push(varint_field(2, sequence_id));
        }
        encode_fields(&fields)
    }

    fn encode_lz4_literal_only_block(raw: &[u8]) -> Vec<u8> {
        let mut out = Vec::new();
        if raw.len() < 15 {
            out.push((raw.len() as u8) << 4);
        } else {
            out.push(0xF0);
            let mut rem = raw.len() - 15;
            while rem >= 255 {
                out.push(255);
                rem -= 255;
            }
            out.push(rem as u8);
        }
        out.extend_from_slice(raw);
        out
    }

    #[test]
    fn frontier_ws_lz4_frame_gzip_and_control_filtering_boundaries() {
        use flate2::Compression;
        use flate2::write::GzEncoder;
        use std::io::Write as _;

        // 1. Raw keepalive heartbeats ("hi", "ping", "pong", empty) return Ok(None) cleanly
        for hb in [&b""[..], b"hi", b"HI", b" hi\n", b"ping", b"pong"] {
            assert_eq!(parse_frontier_push_notify(hb).unwrap(), None);
        }

        let push_resp = build_sample_im_push_response(0, "compressed hello");

        // 2. Raw LZ4 block in payload_encoding = "__lz4"
        let lz4_raw = encode_lz4_literal_only_block(&push_resp);
        let raw_lz4_frame = encode_fields(&[
            varint_field(1, 10),
            varint_field(2, 20),
            varint_field(3, 5),
            varint_field(4, 1),
            string_field(6, "__lz4"),
            bytes_field(8, lz4_raw.clone()),
        ]);
        let ev_lz4_raw = parse_frontier_push_notify(&raw_lz4_frame).unwrap().unwrap();
        assert_eq!(ev_lz4_raw["message"]["text"], "compressed hello");

        // 3. Standard LZ4 Frame magic (04 22 4D 18) with Content Size + compressed block + EndMark
        let mut lz4_framed = Vec::new();
        lz4_framed.extend_from_slice(&LZ4_FRAME_MAGIC);
        // FLG: Version=01 (0x40) | B.Independence=1 (0x20) | C.Size=1 (0x08) = 0x68; BD: 4MB (0x70)
        lz4_framed.push(0x68);
        lz4_framed.push(0x70);
        lz4_framed.extend_from_slice(&(push_resp.len() as u64).to_le_bytes());
        lz4_framed.push(0x00); // HC
        lz4_framed.extend_from_slice(&(lz4_raw.len() as u32).to_le_bytes());
        lz4_framed.extend_from_slice(&lz4_raw);
        lz4_framed.extend_from_slice(&0u32.to_le_bytes()); // EndMark
        assert_eq!(
            decompress_lz4_frame(&lz4_framed, 64 * 1024).unwrap(),
            push_resp
        );

        let framed_ws = encode_fields(&[
            varint_field(1, 11),
            varint_field(2, 21),
            varint_field(3, 5),
            varint_field(4, 1),
            string_field(6, "__lz4"),
            bytes_field(8, lz4_framed.clone()),
        ]);
        let ev_framed = parse_frontier_push_notify(&framed_ws).unwrap().unwrap();
        assert_eq!(ev_framed["message"]["text"], "compressed hello");

        // LZ4 Frame dependent second block back-referencing first block + mismatched C.Size rejection
        let mut dep_frame = Vec::new();
        dep_frame.extend_from_slice(&LZ4_FRAME_MAGIC);
        dep_frame.push(0x40); // Version=01, B.Independence=0 (dependent blocks)
        dep_frame.push(0x40); // BD: 64KB
        dep_frame.push(0x00); // HC
        let blk1 = b"ABCD";
        dep_frame.extend_from_slice(&(0x8000_0000u32 | (blk1.len() as u32)).to_le_bytes());
        dep_frame.extend_from_slice(blk1);
        // Block 2: 0 literals, match offset = 4 (into blk1!), match len = 4 (token = 0x00)
        let blk2 = [0x00u8, 0x04, 0x00];
        dep_frame.extend_from_slice(&(blk2.len() as u32).to_le_bytes());
        dep_frame.extend_from_slice(&blk2);
        dep_frame.extend_from_slice(&0u32.to_le_bytes());
        assert_eq!(decompress_lz4_frame(&dep_frame, 1024).unwrap(), b"ABCDABCD");
        // Same blocks marked independent (0x60) must reject cross-block back-reference!
        let mut indep_bad = dep_frame.clone();
        indep_bad[4] = 0x60;
        assert_eq!(
            decompress_lz4_frame(&indep_bad, 1024).unwrap_err().code,
            "PROTOCOL_SCHEMA_DRIFTED"
        );

        // 4. GZIP via headers["compress_type"] = "gzip" (and payload_encoding = "pb")
        let mut gz = GzEncoder::new(Vec::new(), Compression::fast());
        gz.write_all(&push_resp).unwrap();
        let gz_bytes = gz.finish().unwrap();
        let gzip_hdr = encode_fields(&[string_field(1, "compress_type"), string_field(2, "gzip")]);
        let gzip_frame = encode_fields(&[
            varint_field(1, 12),
            varint_field(2, 22),
            varint_field(3, 5),
            varint_field(4, 1),
            bytes_field(5, gzip_hdr),
            string_field(6, "pb"),
            string_field(7, "msg"),
            bytes_field(8, gz_bytes.clone()),
        ]);
        let ev_gzip = parse_frontier_push_notify(&gzip_frame).unwrap().unwrap();
        assert_eq!(ev_gzip["message"]["text"], "compressed hello");

        // GZIP decompression bomb exceeding cap must fail closed
        let mut bomb_enc = GzEncoder::new(Vec::new(), Compression::fast());
        bomb_enc.write_all(&vec![b'Z'; 8192]).unwrap();
        let bomb_gz = bomb_enc.finish().unwrap();
        assert_eq!(
            decompress_frontier_gzip(&bomb_gz, 4096).unwrap_err().code,
            "PROTOCOL_SCHEMA_DRIFTED"
        );

        // Unknown encoding or conflicting encodings fail closed
        let unknown_enc_frame = encode_fields(&[
            varint_field(1, 1),
            varint_field(2, 1),
            varint_field(3, 5),
            varint_field(4, 1),
            string_field(6, "brotli"),
            bytes_field(8, push_resp.clone()),
        ]);
        assert_eq!(
            parse_frontier_push_notify(&unknown_enc_frame)
                .unwrap_err()
                .code,
            "PROTOCOL_SCHEMA_DRIFTED"
        );
        let conflict_hdr =
            encode_fields(&[string_field(1, "compress_type"), string_field(2, "gzip")]);
        let conflict_frame = encode_fields(&[
            varint_field(1, 1),
            varint_field(2, 1),
            varint_field(3, 5),
            varint_field(4, 1),
            bytes_field(5, conflict_hdr),
            string_field(6, "__lz4"),
            bytes_field(8, gz_bytes),
        ]);
        assert_eq!(
            parse_frontier_push_notify(&conflict_frame)
                .unwrap_err()
                .code,
            "PROTOCOL_SCHEMA_DRIFTED"
        );

        // 5. Filtering: ByteLink service=9999, non-data method=2, control payload_types, and RPC sequence_id != 0
        for non_push in [
            // ByteLink service 9999 even if payload looks like IM push
            encode_fields(&[
                varint_field(1, 1),
                varint_field(2, 1),
                varint_field(3, 9999),
                varint_field(4, 1),
                bytes_field(8, push_resp.clone()),
            ]),
            // Non-data method
            encode_fields(&[
                varint_field(1, 1),
                varint_field(2, 1),
                varint_field(3, 5),
                varint_field(4, 2),
                bytes_field(8, push_resp.clone()),
            ]),
            // Control payload_type = "hb" / "ack" / "subscribe_ack"
            encode_fields(&[
                varint_field(1, 1),
                varint_field(2, 1),
                varint_field(3, 5),
                varint_field(4, 1),
                string_field(7, "hb"),
                bytes_field(8, push_resp.clone()),
            ]),
            encode_fields(&[
                varint_field(1, 1),
                varint_field(2, 1),
                varint_field(3, 5),
                varint_field(4, 1),
                string_field(7, "subscribe_ack"),
                bytes_field(8, push_resp),
            ]),
            // RPC reply (Response.sequence_id = 42 != 0)
            encode_fields(&[
                varint_field(1, 1),
                varint_field(2, 1),
                varint_field(3, 5),
                varint_field(4, 1),
                bytes_field(8, build_sample_im_push_response(42, "rpc reply")),
            ]),
            // ByteLink service=9999 or control payload_type with non-IM encoding (`json` / `zstd`) must short-circuit Ok(None) before codec validation!
            encode_fields(&[
                varint_field(1, 1),
                varint_field(2, 1),
                varint_field(3, 9999),
                varint_field(4, 1),
                string_field(6, "json"),
                bytes_field(8, br#"{"event":"ping"}"#.to_vec()),
            ]),
            encode_fields(&[
                varint_field(1, 1),
                varint_field(2, 1),
                varint_field(3, 5),
                varint_field(4, 1),
                string_field(6, "zstd"),
                string_field(7, "subscribe_ack"),
                bytes_field(8, vec![0x28, 0xb5, 0x2f, 0xfd]),
            ]),
        ] {
            assert_eq!(parse_frontier_push_notify(&non_push).unwrap(), None);
        }
    }

    #[test]
    fn frontier_push_exposes_top_level_fields_stranger_and_command_subtypes() {
        // 1. Standard 500 text push mirrors top-level message_id/sender/text/create_time_ms
        let text_msg = encode_fields(&[
            string_field(1, "0:1:99:100"),
            varint_field(2, 1),
            varint_field(3, 9101),
            varint_field(6, 7),
            varint_field(7, 100),
            string_field(8, r#"{"text":"hello private"}"#),
            varint_field(10, 1_700_000_555_000),
            string_field(14, "MS4wLjAB_peer"),
        ]);
        let notify = encode_fields(&[
            string_field(1, "0:1:99:100"),
            varint_field(2, 1),
            bytes_field(5, text_msg.clone()),
        ]);
        let resp_500 = encode_fields(&[
            varint_field(1, u64::from(NEW_MSG_NOTIFY_CMD)),
            varint_field(2, 0),
            varint_field(3, 0),
            bytes_field(
                6,
                encode_fields(&[bytes_field(NEW_MSG_NOTIFY_CMD, notify.clone())]),
            ),
        ]);
        let frame_500 = encode_fields(&[
            varint_field(1, 1),
            varint_field(2, 1),
            varint_field(3, 5),
            varint_field(4, 1),
            bytes_field(8, resp_500),
        ]);
        let ev = parse_frontier_push_notify(&frame_500).unwrap().unwrap();
        assert_eq!(ev["event"], "new_message");
        assert_eq!(ev["conversation_id"], "0:1:99:100");
        assert_eq!(ev["message_id"], "9101");
        assert_eq!(ev["text"], "hello private");
        assert_eq!(ev["create_time_ms"], 1_700_000_555_000_i64);
        assert_eq!(ev["sender"]["uid"], "100");
        assert_eq!(ev["sender"]["sec_uid"], "MS4wLjAB_peer");
        assert_eq!(ev["message"]["text"], "hello private");

        // 2. Stranger 1099 push (carrying NewMessageNotify in f500) preserves top-level fields
        let resp_1099 = encode_fields(&[
            varint_field(1, u64::from(STRANGER_NEW_MSG_NOTIFY_CMD)),
            varint_field(2, 0),
            varint_field(3, 0),
            bytes_field(6, encode_fields(&[bytes_field(NEW_MSG_NOTIFY_CMD, notify)])),
        ]);
        let frame_1099 = encode_fields(&[
            varint_field(1, 1),
            varint_field(2, 1),
            varint_field(3, 5),
            varint_field(4, 1),
            bytes_field(8, resp_1099),
        ]);
        let ev_stranger = parse_frontier_push_notify(&frame_1099).unwrap().unwrap();
        assert_eq!(ev_stranger["event"], "stranger_new_message");
        assert_eq!(ev_stranger["conversation_id"], "0:1:99:100");
        assert_eq!(ev_stranger["message_id"], "9101");
        assert_eq!(ev_stranger["text"], "hello private");
        assert_eq!(ev_stranger["sender"]["uid"], "100");

        // 3. Special command types: 50001 with content.command_type=7 (mark_read) & 50010 (stranger_upgraded)
        let cmd_read = encode_fields(&[
            string_field(1, "0:1:99:100"),
            varint_field(3, 9102),
            varint_field(6, 50001),
            string_field(8, r#"{"command_type":7,"read_index":123}"#),
            varint_field(10, 1_700_000_556_000),
        ]);
        let frame_read = encode_fields(&[
            varint_field(1, 1),
            varint_field(2, 1),
            varint_field(3, 5),
            varint_field(4, 1),
            bytes_field(
                8,
                encode_fields(&[
                    varint_field(1, u64::from(NEW_MSG_NOTIFY_CMD)),
                    varint_field(2, 0),
                    varint_field(3, 0),
                    bytes_field(
                        6,
                        encode_fields(&[bytes_field(
                            NEW_MSG_NOTIFY_CMD,
                            encode_fields(&[
                                string_field(1, "0:1:99:100"),
                                bytes_field(5, cmd_read),
                            ]),
                        )]),
                    ),
                ]),
            ),
        ]);
        let ev_read = parse_frontier_push_notify(&frame_read).unwrap().unwrap();
        assert_eq!(ev_read["event"], "command");
        assert_eq!(ev_read["command_type"], 7);
        assert_eq!(ev_read["command_name"], "participant_update");

        let mode_change = encode_fields(&[
            string_field(1, "0:1:99:100"),
            varint_field(3, 9103),
            varint_field(6, 50010),
            string_field(8, r#"{"mode":0}"#),
            varint_field(10, 1_700_000_557_000),
        ]);
        let frame_upgrade = encode_fields(&[
            varint_field(1, 1),
            varint_field(2, 1),
            varint_field(3, 5),
            varint_field(4, 1),
            bytes_field(
                8,
                encode_fields(&[
                    varint_field(1, u64::from(NEW_MSG_NOTIFY_CMD)),
                    varint_field(2, 0),
                    varint_field(3, 0),
                    bytes_field(
                        6,
                        encode_fields(&[bytes_field(
                            NEW_MSG_NOTIFY_CMD,
                            encode_fields(&[
                                string_field(1, "0:1:99:100"),
                                bytes_field(5, mode_change),
                            ]),
                        )]),
                    ),
                ]),
            ),
        ]);
        let ev_upgrade = parse_frontier_push_notify(&frame_upgrade).unwrap().unwrap();
        assert_eq!(ev_upgrade["event"], "stranger_upgraded");
    }
}
