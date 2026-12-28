//! Douyin IM Protobuf command builders and response parsers (established + stranger inboxes).

use std::collections::{BTreeMap, HashSet};
use std::time::{SystemTime, UNIX_EPOCH};

use doudou_core::{DoudouError, Result, conversation_kind, infer_self_uid, normalize_identity};
use serde_json::{Map, Value, json};

use crate::protobuf::{
    Field, bytes_field, decode_fields, encode_fields, get_field, get_fields, replace_field,
    string_field, text_value, varint_field,
};

const MAX_NESTED_PROTOBUF_BYTES: usize = 10 * 1024 * 1024;

pub const SEND_MESSAGE_CMD: u32 = 100;
pub const INIT_V2_CMD: u32 = 203;
pub const SET_PROPERTY_CMD: u32 = 705;
pub const GET_MESSAGE_BY_INIT_CMD: u32 = 2043;
pub const DEFAULT_LIKE_PROPERTY_KEY: &str = "se:[爱心]";

/// Reference attached to an outgoing reply (`SendMessageRequestBody` field 11: `ReferencedMessageInfo`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SendMessageReference {
    pub referenced_message_id: u64,
    pub hint: String,
    pub root_message_id: Option<u64>,
    pub root_message_conv_index: Option<u64>,
    pub ext: Vec<(String, String)>,
}

/// One `@mention` span inside an outgoing group text message.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MentionSpan {
    pub uid: u64,
    pub location: usize,
    pub length: usize,
}

/// Fields for one text message in an established conversation.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SendTextMessageParams<'a> {
    pub conversation_id: &'a str,
    pub conversation_type: u64,
    pub conversation_short_id: u64,
    pub text: &'a str,
    pub ticket: &'a str,
    pub client_message_id: &'a str,
    pub reference: Option<SendMessageReference>,
}

/// Uploaded encrypted video metadata carried in a `message_type = 30` (`STORY_VIDEO`) payload.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SendVideoPayload<'a> {
    pub tkey: &'a str,
    pub skey: &'a str,
    pub md5: &'a str,
    pub poster_oid: &'a str,
    pub poster_skey: &'a str,
    pub poster_md5: &'a str,
    pub width: Option<u64>,
    pub height: Option<u64>,
    pub check_pics: &'a [String],
}

/// Fields for one encrypted video message (`message_type = 30`) in an established conversation.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SendVideoMessageParams<'a> {
    pub conversation_id: &'a str,
    pub conversation_type: u64,
    pub conversation_short_id: u64,
    pub video: SendVideoPayload<'a>,
    pub ticket: &'a str,
    pub client_message_id: &'a str,
    pub reference: Option<SendMessageReference>,
}

/// Uploaded encrypted image metadata carried in a `message_type = 27` IM payload.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SendImagePayload<'a> {
    pub oid: &'a str,
    pub skey: &'a str,
    pub md5: &'a str,
    pub data_size: u64,
    pub cover_width: Option<u64>,
    pub cover_height: Option<u64>,
    pub awe_type: u64,
}

/// Fields for one encrypted image message (`message_type = 27`) in an established conversation.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SendImageMessageParams<'a> {
    pub conversation_id: &'a str,
    pub conversation_type: u64,
    pub conversation_short_id: u64,
    pub image: SendImagePayload<'a>,
    pub ticket: &'a str,
    pub client_message_id: &'a str,
    pub reference: Option<SendMessageReference>,
}

/// Fields for adding or removing a property on one server message.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SetPropertyParams<'a> {
    pub conversation_id: &'a str,
    pub conversation_type: u64,
    pub conversation_short_id: u64,
    pub server_message_id: u64,
    pub client_message_id: &'a str,
    pub ticket: &'a str,
    pub property_key: &'a str,
    pub idempotent_id: &'a str,
    pub remove: bool,
}

/// Map stranger-inbox command ID (`1001` or `1002`) to its body field number (`1000` or `1001`).
pub fn stranger_body_field(command: u32) -> Result<u32> {
    match command {
        1001 => Ok(1000),
        1002 => Ok(1001),
        _ => Err(DoudouError::new(
            "UNSUPPORTED_COMMAND",
            format!("unsupported stranger command: {command}"),
        )),
    }
}

fn now_micros() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_micros() as u64)
}

/// Build an IM command envelope using the stranger command/body mapping.
pub fn stranger_request(
    init_request: &[u8],
    command: u32,
    body: &[u8],
    sequence: Option<u64>,
) -> Result<Vec<u8>> {
    let body_field = stranger_body_field(command)?;
    let outer = decode_fields(init_request)?;
    let outer = replace_field(outer, 1, varint_field(1, u64::from(command)));
    let outer = replace_field(
        outer,
        2,
        varint_field(2, sequence.unwrap_or_else(now_micros)),
    );
    let inner = encode_fields(&[bytes_field(body_field, body.to_vec())]);
    let outer = replace_field(outer, 8, bytes_field(8, inner));
    Ok(encode_fields(&outer))
}

/// Encode command 1001 (`get_stranger_conversation_list`) body.
pub fn stranger_conversations_request(cursor: u64, count: u64, show_total_unread: bool) -> Vec<u8> {
    encode_fields(&[
        varint_field(1, cursor),
        varint_field(2, count.max(1)),
        varint_field(3, u64::from(show_total_unread)),
    ])
}

/// Encode command 1002 (`get_stranger_messages`) body.
pub fn stranger_messages_request(conversation_short_id: u64, reset_unread_count: bool) -> Vec<u8> {
    encode_fields(&[
        varint_field(1, conversation_short_id),
        varint_field(2, u64::from(reset_unread_count)),
    ])
}

/// Parsed outer IM response envelope.
#[derive(Debug, Clone)]
pub struct ImResponse {
    pub status: i64,
    pub status_text: String,
    pub body: Option<Vec<u8>>,
    pub gateway: Option<Value>,
}

/// Parse a stranger-inbox response envelope using its mapped body field.
pub fn stranger_response_body(data: &[u8], command: u32) -> Result<ImResponse> {
    let field = stranger_body_field(command)?;
    response_body(data, field)
}

/// Build an IM command request envelope where the `RequestBody` field number may differ from `command`.
pub fn build_command_request_with_body_field(
    init_request: &[u8],
    command: u32,
    body_field: u32,
    body: &[u8],
    sequence: Option<u64>,
) -> Result<Vec<u8>> {
    let outer = decode_fields(init_request)?;
    let outer = replace_field(outer, 1, varint_field(1, u64::from(command)));
    let outer = replace_field(
        outer,
        2,
        varint_field(2, sequence.unwrap_or_else(now_micros)),
    );
    let inner = encode_fields(&[bytes_field(body_field, body.to_vec())]);
    let outer = replace_field(outer, 8, bytes_field(8, inner));
    Ok(encode_fields(&outer))
}

/// Build a standard IM command request envelope from a captured `init_request`.
pub fn build_command_request(
    init_request: &[u8],
    command: u32,
    body: &[u8],
    sequence: Option<u64>,
) -> Result<Vec<u8>> {
    build_command_request_with_body_field(init_request, command, command, body, sequence)
}

/// Set outer `Request.inbox_type` (field `6`) on an encoded IM Protobuf envelope.
pub fn with_envelope_inbox_type(envelope: &[u8], inbox_type: u64) -> Result<Vec<u8>> {
    let outer = decode_fields(envelope)?;
    let outer = replace_field(outer, 6, varint_field(6, inbox_type));
    Ok(encode_fields(&outer))
}

/// Encode the JSON hint carried alongside the referenced server message ID.
pub fn build_reference_hint(
    text: &str,
    refmsg_content: &str,
    refmsg_type: u64,
    refmsg_uid: &str,
    refmsg_sec_uid: &str,
    nickname: &str,
) -> String {
    json!({
        "content": text,
        "is_edit": false,
        "itemId": "",
        "nickname": nickname,
        "refmsg_content": refmsg_content,
        "refmsg_sec_uid": refmsg_sec_uid,
        "refmsg_type": refmsg_type,
        "refmsg_uid": refmsg_uid,
        "scene_type": 1,
        "version": 1,
    })
    .to_string()
}

#[allow(clippy::too_many_arguments)]
fn build_send_message_request(
    envelope_template: &[u8],
    conversation_id: &str,
    conversation_type: u64,
    conversation_short_id: u64,
    content_json: &str,
    message_type: u64,
    ticket: &str,
    client_message_id: &str,
    mentioned_users: &[u64],
    reference: Option<&SendMessageReference>,
    sequence: Option<u64>,
) -> Result<Vec<u8>> {
    let mut fields = vec![
        string_field(1, conversation_id),
        varint_field(2, conversation_type),
        varint_field(3, conversation_short_id),
        string_field(4, content_json),
        map_entry_field(5, "a:biz", "douyin_web"),
        map_entry_field(5, "a:access", "web_sdk"),
        map_entry_field(5, "a:plv", "0"),
        map_entry_field(5, "a:sync2dx", "1"),
        map_entry_field(5, "a:msg_scene", "1"),
        map_entry_field(5, "source_aid", "1128"),
        map_entry_field(5, "chat_scene", "normal"),
        map_entry_field(5, "s:client_message_id", client_message_id),
        varint_field(6, message_type),
    ];
    if !ticket.is_empty() {
        fields.push(string_field(7, ticket));
    }
    fields.push(string_field(8, client_message_id));
    for &uid in mentioned_users {
        fields.push(varint_field(9, uid));
    }
    if let Some(reference) = reference {
        let mut ref_fields = vec![
            varint_field(1, reference.referenced_message_id),
            string_field(2, &reference.hint),
        ];
        if let Some(root_id) = reference.root_message_id.filter(|&v| v > 0) {
            ref_fields.push(varint_field(3, root_id));
        }
        if let Some(root_idx) = reference.root_message_conv_index.filter(|&v| v > 0) {
            ref_fields.push(varint_field(4, root_idx));
        }
        for (k, v) in &reference.ext {
            ref_fields.push(map_entry_field(5, k, v));
        }
        fields.push(bytes_field(11, encode_fields(&ref_fields)));
    }
    build_command_request(
        envelope_template,
        SEND_MESSAGE_CMD,
        &encode_fields(&fields),
        sequence,
    )
}

/// Encode a text send or reply in the supplied IM envelope.
pub fn build_send_text_message_request(
    envelope_template: &[u8],
    params: &SendTextMessageParams<'_>,
    sequence: Option<u64>,
) -> Result<Vec<u8>> {
    build_send_text_message_with_mentions_request(envelope_template, params, &[], sequence)
}

/// Encode a text send or reply with optional group `@mention` spans (`mentioned_users` field 9 + `richTextInfos`).
pub fn build_send_text_message_with_mentions_request(
    envelope_template: &[u8],
    params: &SendTextMessageParams<'_>,
    mentions: &[MentionSpan],
    sequence: Option<u64>,
) -> Result<Vec<u8>> {
    let mut mentioned_users = Vec::new();
    let mut rich_text_infos = Vec::new();
    for span in mentions {
        if !mentioned_users.contains(&span.uid) {
            mentioned_users.push(span.uid);
        }
        rich_text_infos.push(json!({
            "info": {
                "con_id": params.conversation_id,
                "uid": span.uid.to_string(),
            },
            "infoType": 1,
            "location": span.location,
            "length": span.length,
        }));
        rich_text_infos.push(json!({
            "info": {
                "font_weight": "2",
            },
            "infoType": 2,
            "location": span.location,
            "length": span.length,
        }));
    }
    let awe_type: u64 = if params.reference.is_some() { 703 } else { 700 };
    let mut content = json!({
        "text": params.text,
        "aweType": awe_type,
        "type": 0,
        "richTextInfos": rich_text_infos,
    });
    if !mentioned_users.is_empty()
        && let Some(obj) = content.as_object_mut()
    {
        obj.insert("mention_users".to_owned(), json!(mentioned_users));
    }
    build_send_message_request(
        envelope_template,
        params.conversation_id,
        params.conversation_type,
        params.conversation_short_id,
        &content.to_string(),
        7,
        params.ticket,
        params.client_message_id,
        &mentioned_users,
        params.reference.as_ref(),
        sequence,
    )
}

/// Encode an encrypted image send or image reply (`message_type = 27`) in the supplied IM envelope.
pub fn build_send_image_message_request(
    envelope_template: &[u8],
    params: &SendImageMessageParams<'_>,
    sequence: Option<u64>,
) -> Result<Vec<u8>> {
    let mut content = Map::new();
    content.insert(
        "resource_url".to_owned(),
        json!({
            "oid": params.image.oid,
            "skey": params.image.skey,
            "data_size": params.image.data_size,
            "md5": params.image.md5,
        }),
    );
    if let Some(height) = params.image.cover_height {
        content.insert("cover_height".to_owned(), json!(height));
    }
    if let Some(width) = params.image.cover_width {
        content.insert("cover_width".to_owned(), json!(width));
    }
    content.insert("check_pics".to_owned(), json!([]));
    content.insert("md5".to_owned(), json!(params.image.md5));
    content.insert("from_gallery".to_owned(), json!(1));
    content.insert("aweType".to_owned(), json!(params.image.awe_type));
    build_send_message_request(
        envelope_template,
        params.conversation_id,
        params.conversation_type,
        params.conversation_short_id,
        &Value::Object(content).to_string(),
        27,
        params.ticket,
        params.client_message_id,
        &[],
        params.reference.as_ref(),
        sequence,
    )
}

/// Encode an encrypted video send or video reply (`message_type = 30`, `STORY_VIDEO`) in the supplied IM envelope.
pub fn build_send_video_message_request(
    envelope_template: &[u8],
    params: &SendVideoMessageParams<'_>,
    sequence: Option<u64>,
) -> Result<Vec<u8>> {
    let mut content = Map::new();
    content.insert(
        "video".to_owned(),
        json!({
            "tkey": params.video.tkey,
            "md5": params.video.md5,
            "skey": params.video.skey,
        }),
    );
    content.insert(
        "poster".to_owned(),
        json!({
            "oid": params.video.poster_oid,
            "md5": params.video.poster_md5,
            "skey": params.video.poster_skey,
        }),
    );
    if let Some(height) = params.video.height {
        content.insert("height".to_owned(), json!(height));
    }
    if let Some(width) = params.video.width {
        content.insert("width".to_owned(), json!(width));
    }
    content.insert("check_pics".to_owned(), json!(params.video.check_pics));
    build_send_message_request(
        envelope_template,
        params.conversation_id,
        params.conversation_type,
        params.conversation_short_id,
        &Value::Object(content).to_string(),
        30,
        params.ticket,
        params.client_message_id,
        &[],
        params.reference.as_ref(),
        sequence,
    )
}

/// Encode an add/remove operation for a message reaction.
pub fn build_set_property_request(
    envelope_template: &[u8],
    params: &SetPropertyParams<'_>,
    sequence: Option<u64>,
) -> Result<Vec<u8>> {
    let content = encode_fields(&[
        varint_field(1, u64::from(params.remove)),
        string_field(2, params.property_key),
        string_field(4, params.idempotent_id),
    ]);
    let property = encode_fields(&[
        string_field(1, params.conversation_id),
        varint_field(2, params.conversation_type),
        varint_field(3, params.conversation_short_id),
        varint_field(4, params.server_message_id),
        string_field(5, params.client_message_id),
        bytes_field(6, content),
    ]);
    let body = encode_fields(&[bytes_field(1, property), string_field(2, params.ticket)]);
    build_command_request(envelope_template, SET_PROPERTY_CMD, &body, sequence)
}

/// Request the IM init page starting at `cursor` (`203 GET_MESSAGES_BY_USER_INIT_V2`).
pub fn build_init_v2_request(
    envelope_template: &[u8],
    cursor: u64,
    sequence: Option<u64>,
) -> Result<Vec<u8>> {
    let body = encode_fields(&[varint_field(1, cursor)]);
    build_command_request(envelope_template, INIT_V2_CMD, &body, sequence)
}

/// Request one page of `2043 GET_MESSAGE_BY_INIT` (`MessageByInitRequestBody`).
///
/// Matches Douyin Web's `AwemeHybridLinkPlugin.getInitMesages` pagination:
/// `field 1 = version` (omitted on page 0), `field 2 = page`, `field 3 = conv_limit`, `field 4 = msg_limit`.
pub fn build_message_by_init_request(
    envelope_template: &[u8],
    version: Option<u64>,
    page: u64,
    conv_limit: Option<u64>,
    msg_limit: Option<u64>,
    sequence: Option<u64>,
) -> Result<Vec<u8>> {
    let mut fields = Vec::new();
    if let Some(v) = version.filter(|&v| v > 0) {
        fields.push(varint_field(1, v));
    }
    fields.push(varint_field(2, page));
    if let Some(cl) = conv_limit.filter(|&v| v > 0) {
        fields.push(varint_field(3, cl));
    }
    if let Some(ml) = msg_limit.filter(|&v| v > 0) {
        fields.push(varint_field(4, ml));
    }
    build_command_request(
        envelope_template,
        GET_MESSAGE_BY_INIT_CMD,
        &encode_fields(&fields),
        sequence,
    )
}

/// Pagination metadata parsed from `2043 MessageByInitResponseBody` or `203 MessagesPerUserInitV2ResponseBody`.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct InitPageMeta {
    pub has_more: bool,
    pub next_cursor: u64,
}

/// Parse pagination fields from a `2043` (`MessageByInitResponseBody`) response envelope.
pub fn parse_message_by_init_meta(data: &[u8]) -> Result<InitPageMeta> {
    let resp = response_body(data, GET_MESSAGE_BY_INIT_CMD)?;
    let Some(body) = resp.body.as_deref() else {
        return Ok(InitPageMeta::default());
    };
    let fields = decode_fields(body)?;
    Ok(InitPageMeta {
        has_more: get_field(&fields, 2, Some(0))
            .and_then(Field::as_varint)
            .is_some_and(|v| v != 0),
        next_cursor: get_field(&fields, 3, Some(0))
            .and_then(Field::as_varint)
            .unwrap_or(0),
    })
}

/// Parse pagination fields from a `203` (`MessagesPerUserInitV2ResponseBody`) response envelope.
pub fn parse_init_v2_meta(data: &[u8]) -> Result<InitPageMeta> {
    let resp = response_body(data, INIT_V2_CMD)?;
    let Some(body) = resp.body.as_deref() else {
        return Ok(InitPageMeta::default());
    };
    let fields = decode_fields(body)?;
    Ok(InitPageMeta {
        has_more: get_field(&fields, 5, Some(0))
            .and_then(Field::as_varint)
            .is_some_and(|v| v != 0),
        next_cursor: get_field(&fields, 4, Some(0))
            .and_then(Field::as_varint)
            .unwrap_or(0),
    })
}

/// Parse an outer IM Protobuf (or JSON gateway) response for `command`.
pub fn response_body(data: &[u8], command: u32) -> Result<ImResponse> {
    let trimmed = trim_leading_ascii_whitespace(data);
    if trimmed.starts_with(b"{") || trimmed.starts_with(b"[") {
        let gateway = serde_json::from_slice::<Value>(data)
            .unwrap_or_else(|_| json!({ "invalid_json": true }));
        return Ok(ImResponse {
            status: -1,
            status_text: "json gateway".to_owned(),
            body: None,
            gateway: Some(gateway),
        });
    }
    let outer = decode_fields(data)?;
    let status = get_field(&outer, 3, Some(0))
        .and_then(Field::as_varint)
        .map_or(-1, |v| v as i64);
    let status_text = text_value(get_field(&outer, 4, Some(2))).unwrap_or_default();
    let Some(payload) = get_field(&outer, 6, Some(2)).and_then(Field::as_bytes) else {
        return Ok(ImResponse {
            status,
            status_text,
            body: None,
            gateway: None,
        });
    };
    let wrapper = decode_fields(payload)?;
    let body = get_field(&wrapper, command, Some(2))
        .and_then(Field::as_bytes)
        .map(ToOwned::to_owned);
    Ok(ImResponse {
        status,
        status_text,
        body,
        gateway: None,
    })
}

fn trim_leading_ascii_whitespace(data: &[u8]) -> &[u8] {
    let idx = data
        .iter()
        .position(|b| !b.is_ascii_whitespace())
        .unwrap_or(data.len());
    &data[idx..]
}

/// Encode one length-delimited `map<string, string>` entry.
pub fn map_entry_field(field_number: u32, key: &str, value: &str) -> Field {
    bytes_field(
        field_number,
        encode_fields(&[string_field(1, key), string_field(2, value)]),
    )
}

/// Parse repeated `map<string, string>` entries at `field_number`.
pub fn parse_map_entries(fields: &[Field], field_number: u32) -> BTreeMap<String, String> {
    let mut out = BTreeMap::new();
    for item in get_fields(fields, field_number, Some(2)) {
        let Some(bytes) = item.as_bytes() else {
            continue;
        };
        let Ok(entry) = decode_fields(bytes) else {
            continue;
        };
        if let (Some(key), Some(val)) = (
            text_value(get_field(&entry, 1, Some(2))),
            text_value(get_field(&entry, 2, Some(2))),
        ) {
            out.insert(key, val);
        }
    }
    out
}

/// Format an unknown Protobuf field for diagnostic inventory without dumping unbounded binary.
pub fn structured_field(item: &Field) -> Value {
    if item.wire == 0 {
        let val = item.as_varint().unwrap_or(0);
        return json!({
            "field": item.number,
            "wire": 0,
            "value": val.to_string(),
        });
    }
    let bytes = item.as_bytes().unwrap_or(&[]);
    let mut map = Map::new();
    map.insert("field".to_owned(), json!(item.number));
    map.insert("wire".to_owned(), json!(item.wire));
    if let Some(text) = text_value(Some(item)) {
        let truncated: String = text.chars().take(500).collect();
        map.insert("text".to_owned(), json!(truncated));
    } else {
        let prefix = &bytes[..bytes.len().min(16)];
        map.insert("prefix_hex".to_owned(), json!(hex::encode(prefix)));
    }
    map.insert("bytes".to_owned(), json!(bytes.len()));
    Value::Object(map)
}

fn stranger_record(fields: &[Field]) -> Option<Value> {
    let short = get_field(fields, 1, Some(0))?.as_varint()?;
    let identity = text_value(get_field(fields, 4, Some(2)))?;
    let mut participants: Vec<Value> = Vec::new();
    for item in get_fields(fields, 5, Some(2)) {
        if let Some(bytes) = item.as_bytes() {
            let wrapped = encode_fields(&[bytes_field(1, bytes.to_vec())]);
            let page = parse_participants_page(&wrapped);
            if let Some(arr) = page.get("participants").and_then(Value::as_array) {
                participants.extend(arr.iter().cloned());
            }
        }
    }
    let last_message = get_field(fields, 3, Some(2))
        .and_then(Field::as_bytes)
        .and_then(|b| normalize_message(b, &identity));
    let unread = get_field(fields, 2, Some(0))
        .and_then(Field::as_varint)
        .unwrap_or(0);
    let mut names: HashSet<String> = HashSet::new();
    for item in &participants {
        let candidate = item
            .get("display_name")
            .and_then(Value::as_str)
            .or_else(|| item.get("alias").and_then(Value::as_str))
            .unwrap_or("")
            .trim();
        if !candidate.is_empty() {
            names.insert(candidate.to_owned());
        }
    }
    let display_name = if names.len() == 1 {
        names.into_iter().next().unwrap_or_else(|| identity.clone())
    } else {
        identity.clone()
    };
    Some(json!({
        "conversation_id": identity,
        "conversation_short_id": short.to_string(),
        "conversation_type": 1,
        "kind": "direct",
        "inbox": "request",
        "display_name": display_name,
        "unread_count": unread,
        "participants": {
            "participants": participants,
            "has_more": false,
            "cursor": "0",
        },
        "last_message": last_message,
        "ext": parse_map_entries(fields, 7),
    }))
}

/// Normalize command 1001 stranger conversations response body.
pub fn parse_stranger_conversations(body: &[u8]) -> Value {
    let Ok(fields) = decode_fields(body) else {
        return json!({
            "conversations": [],
            "next_cursor": "0",
            "has_more": false,
            "total_unread": 0,
        });
    };
    let mut conversations = Vec::new();
    for item in get_fields(&fields, 4, Some(2)) {
        if let Some(bytes) = item.as_bytes()
            && let Ok(sub) = decode_fields(bytes)
            && let Some(rec) = stranger_record(&sub)
        {
            conversations.push(rec);
        }
    }
    let next_cursor = get_field(&fields, 1, Some(0))
        .and_then(Field::as_varint)
        .map_or_else(|| "0".to_owned(), |v| v.to_string());
    let has_more = get_field(&fields, 2, Some(0))
        .and_then(Field::as_varint)
        .is_some_and(|v| v != 0);
    let total_unread = get_field(&fields, 3, Some(0))
        .and_then(Field::as_varint)
        .unwrap_or(0);
    json!({
        "conversations": conversations,
        "next_cursor": next_cursor,
        "has_more": has_more,
        "total_unread": total_unread,
    })
}

/// Extract normalized message records from a command 1002 stranger messages response.
pub fn parse_stranger_messages(data: &[u8], conversation_id: Option<&str>) -> Vec<Value> {
    let mut out = Vec::new();
    collect_stranger_messages_bounded(data, conversation_id, 0, &mut out);
    out
}

fn collect_stranger_messages_bounded(
    data: &[u8],
    conversation_id: Option<&str>,
    depth: usize,
    out: &mut Vec<Value>,
) {
    const MAX_STRANGER_DEPTH: usize = 8;
    const MAX_STRANGER_NESTED_BYTES: usize = 16 * 1024 * 1024;
    if depth > MAX_STRANGER_DEPTH || data.len() > MAX_STRANGER_NESTED_BYTES {
        return;
    }
    let Ok(fields) = decode_fields(data) else {
        return;
    };
    for field_num in [3u32, 1, 2] {
        for item in get_fields(&fields, field_num, Some(2)) {
            let Some(bytes) = item.as_bytes() else {
                continue;
            };
            if bytes.len() > MAX_STRANGER_NESTED_BYTES {
                continue;
            }
            let matched_msg = match conversation_id {
                Some(cid) => normalize_message(bytes, cid),
                None => crate::im::normalize_message_any(bytes),
            };
            if let Some(msg) = matched_msg {
                out.push(msg);
            } else {
                collect_stranger_messages_bounded(bytes, conversation_id, depth + 1, out);
            }
        }
    }
}

fn value_as_u64_field(msg: &Value, key: &str) -> u64 {
    msg.get(key)
        .and_then(|v| v.as_u64().or_else(|| v.as_str()?.parse().ok()))
        .unwrap_or(0)
}

/// Match Douyin Web `@pc-im/im` `Message.visible`:
/// excludes disabled (`status == 1`), special/command (`message_type >= 50000`), and
/// `s:visible` / `s:invisible` messages hidden from `self_uid`.
pub fn is_im_message_visible(msg: &Value, self_uid: Option<&str>) -> bool {
    let status = msg.get("status").and_then(Value::as_u64).unwrap_or(0);
    if status == 1 {
        return false;
    }
    let msg_type = msg.get("message_type").and_then(Value::as_u64).unwrap_or(0);
    if msg_type >= 50_000 {
        return false;
    }
    if let Some(uid) = self_uid.filter(|s| !s.is_empty())
        && let Some(ext) = msg.get("ext").and_then(Value::as_object)
    {
        if let Some(vis) = ext
            .get("s:visible")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
        {
            return vis.split(',').any(|entry| entry.trim() == uid);
        }
        if let Some(invis) = ext
            .get("s:invisible")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
        {
            return !invis.split(',').any(|entry| entry.trim() == uid);
        }
    }
    true
}

/// Match Douyin Web `@pc-im/im` `Message.increaseUnread`.
pub fn im_message_increases_unread(msg: &Value, self_uid: Option<&str>) -> bool {
    if !is_im_message_visible(msg, self_uid) {
        return false;
    }
    if let Some(uid) = self_uid.filter(|s| !s.is_empty()) {
        let sender_uid = msg.pointer("/sender/uid").and_then(Value::as_str);
        if sender_uid == Some(uid) {
            return false;
        }
    }
    !msg.pointer("/ext/s:do_not_increase_unread")
        .and_then(Value::as_str)
        .is_some_and(|v| v.eq_ignore_ascii_case("true") || v == "1")
}

/// Sort key for selecting the latest message in a conversation (prefers visible messages first).
pub fn im_message_recency_key(msg: &Value, self_uid: Option<&str>) -> (bool, u64, u64, u64, u128) {
    let visible = is_im_message_visible(msg, self_uid);
    let order = value_as_u64_field(msg, "order_in_conversation");
    let idx = value_as_u64_field(msg, "index_in_conversation");
    let ts = msg
        .get("create_time_ms")
        .and_then(Value::as_u64)
        .unwrap_or(0);
    let mid = msg
        .get("message_id")
        .and_then(|v| {
            v.as_str()
                .and_then(|s| s.parse::<u128>().ok())
                .or_else(|| v.as_u64().map(u128::from))
        })
        .unwrap_or(0);
    (visible, ts, order, idx, mid)
}

/// Compute `unread_count` matching Douyin Web `@pc-im/im` `Conversation.unreadCount`
/// (`useBadgeCountForUnread: true`):
/// - If `read_badge_count` (`ConversationSettingInfo.f16`) > 0 and `badge_count` (`ConversationInfoV2.f10`) is present:
///   `badge_count.saturating_sub(read_badge_count)`.
/// - Otherwise, when `has_setting_info` is true, count `increaseUnread` messages with
///   `index_in_conversation > read_index && index_in_conversation > min_index`; if no messages
///   were delivered and `read_index == 0`, fall back to `badge_count`.
/// - Returns `None` when neither setting info nor badge info is available.
pub fn compute_conversation_unread_count(
    has_setting_info: bool,
    badge_count: Option<u64>,
    read_badge_count: Option<u64>,
    read_index: u64,
    min_index: u64,
    messages: &[Value],
    self_uid: Option<&str>,
) -> Option<u64> {
    if let (Some(badge), Some(read_badge)) = (badge_count, read_badge_count.filter(|&v| v > 0)) {
        return Some(badge.saturating_sub(read_badge));
    }
    if !has_setting_info {
        return None;
    }
    let unread_by_index = messages
        .iter()
        .filter(|msg| {
            let idx = value_as_u64_field(msg, "index_in_conversation");
            idx > read_index && idx > min_index && im_message_increases_unread(msg, self_uid)
        })
        .count() as u64;
    if unread_by_index > 0 || read_index > 0 || !messages.is_empty() {
        return Some(unread_by_index);
    }
    badge_count.or(Some(0))
}

/// Recursively collect all `MessageBody` records grouped by `conversation_id` from an IM init
/// payload (`2043 MessageByInitResponseBody` or `203 MessagesPerUserInitV2ResponseBody`).
pub fn find_init_messages_by_conversation(data: &[u8]) -> BTreeMap<String, Vec<Value>> {
    fn visit(bytes: &[u8], depth: usize, out: &mut BTreeMap<String, BTreeMap<String, Value>>) {
        if depth > 10 || bytes.is_empty() {
            return;
        }
        if let Some(msg) = normalize_message_any(bytes)
            && let Some(cid) = msg
                .get("conversation_id")
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
            && let Some(mid) = msg
                .get("message_id")
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
        {
            out.entry(cid.to_owned())
                .or_default()
                .insert(mid.to_owned(), msg);
            return;
        }
        let Ok(fields) = decode_fields(bytes) else {
            return;
        };
        for item in fields {
            if item.wire == 2
                && let Some(sub) = item.as_bytes()
                && sub.len() <= MAX_NESTED_PROTOBUF_BYTES
            {
                visit(sub, depth + 1, out);
            }
        }
    }
    let mut grouped: BTreeMap<String, BTreeMap<String, Value>> = BTreeMap::new();
    visit(data, 0, &mut grouped);
    grouped
        .into_iter()
        .map(|(cid, msgs)| (cid, msgs.into_values().collect()))
        .collect()
}

/// Walk an IM init response payload (`2043` or `203`) and extract all established direct/group
/// conversations, enriched with `last_message`, `unread_count`, `badge_count`, `read_badge_count`,
/// `read_index`, `read_index_v2`, and `min_index`.
pub fn find_conversations(data: &[u8]) -> Vec<Value> {
    find_conversations_with_self_uid(data, None)
}

/// Same as [`find_conversations`], using `self_uid` when known (or inferring it from direct
/// conversation participants when absent) to accurately filter visible `last_message` and
/// `increaseUnread` (`!isFromMe`) messages.
pub fn find_conversations_with_self_uid(data: &[u8], self_uid: Option<&str>) -> Vec<Value> {
    struct ParsedConversationEntry {
        record: Value,
        has_setting: bool,
        badge_count: Option<u64>,
        read_badge_count: Option<u64>,
        read_index: u64,
        min_index: u64,
    }

    let messages_by_conv = find_init_messages_by_conversation(data);
    let mut found: BTreeMap<String, ParsedConversationEntry> = BTreeMap::new();
    visit_conversations(data, 0, &mut |fields, id, short_id, kind, _ticket| {
        let core_fields = get_field(fields, 50, Some(2))
            .and_then(Field::as_bytes)
            .and_then(|bytes| decode_fields(bytes).ok())
            .filter(|core| text_value(get_field(core, 1, Some(2))).as_deref() == Some(&id));
        let setting_fields = get_field(fields, 51, Some(2))
            .and_then(Field::as_bytes)
            .and_then(|bytes| decode_fields(bytes).ok());
        let display_name = core_fields
            .as_deref()
            .and_then(|core| text_value(get_field(core, 5, Some(2))));
        let inbox_type = get_field(fields, 9, Some(0))
            .and_then(Field::as_varint)
            .or_else(|| {
                core_fields
                    .as_deref()
                    .and_then(|core| get_field(core, 8, Some(0)))
                    .and_then(Field::as_varint)
            })
            .filter(|&v| v > 0);
        let badge_count = get_field(fields, 10, Some(0)).and_then(Field::as_varint);
        let min_index = setting_fields
            .as_deref()
            .and_then(|sf| get_field(sf, 4, Some(0)))
            .and_then(Field::as_varint)
            .unwrap_or(0);
        let read_index = setting_fields
            .as_deref()
            .and_then(|sf| get_field(sf, 5, Some(0)))
            .and_then(Field::as_varint)
            .unwrap_or(0);
        let read_index_v2 = setting_fields
            .as_deref()
            .and_then(|sf| get_field(sf, 14, Some(0)))
            .and_then(Field::as_varint);
        let min_index_v2 = setting_fields
            .as_deref()
            .and_then(|sf| get_field(sf, 15, Some(0)))
            .and_then(Field::as_varint);
        let read_badge_count = setting_fields
            .as_deref()
            .and_then(|sf| get_field(sf, 16, Some(0)))
            .and_then(Field::as_varint);
        let participants = get_field(fields, 6, Some(2))
            .and_then(Field::as_bytes)
            .unwrap_or_default();

        let mut record = json!({
            "conversation_id": id,
            "conversation_short_id": short_id.to_string(),
            "conversation_type": kind,
            "kind": conversation_kind(kind as i64),
            "inbox": "established",
            "display_name": display_name.as_ref().unwrap_or(&id),
            "participants": parse_participants_page(participants),
            "last_message": Value::Null,
            "unread_count": Value::Null,
        });
        if let Some(obj) = record.as_object_mut() {
            if let Some(inbox) = inbox_type {
                obj.insert("inbox_type".to_owned(), json!(inbox));
            }
            if let Some(badge) = badge_count {
                obj.insert("badge_count".to_owned(), json!(badge));
            }
            if let Some(rb) = read_badge_count {
                obj.insert("read_badge_count".to_owned(), json!(rb));
            }
            if read_index > 0 {
                obj.insert("read_index".to_owned(), json!(read_index.to_string()));
            }
            if let Some(ri2) = read_index_v2.filter(|&v| v > 0) {
                obj.insert("read_index_v2".to_owned(), json!(ri2.to_string()));
            }
            if min_index > 0 {
                obj.insert("min_index".to_owned(), json!(min_index.to_string()));
            }
            if let Some(mi2) = min_index_v2.filter(|&v| v > 0) {
                obj.insert("min_index_v2".to_owned(), json!(mi2.to_string()));
            }
            if let Some(sf) = setting_fields.as_deref() {
                obj.insert(
                    "mute".to_owned(),
                    json!(
                        get_field(sf, 6, Some(0))
                            .and_then(Field::as_varint)
                            .is_some_and(|v| v != 0)
                    ),
                );
                obj.insert(
                    "stick_on_top".to_owned(),
                    json!(
                        get_field(sf, 7, Some(0))
                            .and_then(Field::as_varint)
                            .is_some_and(|v| v != 0)
                    ),
                );
                obj.insert(
                    "favorite".to_owned(),
                    json!(
                        get_field(sf, 11, Some(0))
                            .and_then(Field::as_varint)
                            .is_some_and(|v| v != 0)
                    ),
                );
            }
        }
        found.insert(
            id,
            ParsedConversationEntry {
                record,
                has_setting: setting_fields.is_some(),
                badge_count,
                read_badge_count,
                read_index,
                min_index,
            },
        );
    });

    let mut records: Vec<ParsedConversationEntry> = found.into_values().collect();
    let inferred_self = self_uid
        .map(str::trim)
        .filter(|s| !s.is_empty() && *s != "0")
        .map(ToOwned::to_owned)
        .or_else(|| {
            let preview: Vec<Value> = records.iter().map(|e| e.record.clone()).collect();
            infer_self_uid(&preview)
        });
    let effective_self = inferred_self.as_deref();

    for entry in &mut records {
        let cid = entry
            .record
            .get("conversation_id")
            .and_then(Value::as_str)
            .unwrap_or_default();
        let conv_msgs = messages_by_conv.get(cid).map_or(&[][..], Vec::as_slice);
        let last_message = conv_msgs
            .iter()
            .max_by_key(|m| im_message_recency_key(m, effective_self))
            .cloned();
        let unread_count = compute_conversation_unread_count(
            entry.has_setting,
            entry.badge_count,
            entry.read_badge_count,
            entry.read_index,
            entry.min_index,
            conv_msgs,
            effective_self,
        );
        if let Some(obj) = entry.record.as_object_mut() {
            obj.insert(
                "last_message".to_owned(),
                last_message.unwrap_or(Value::Null),
            );
            obj.insert(
                "unread_count".to_owned(),
                unread_count.map_or(Value::Null, |v| json!(v)),
            );
        }
    }
    records.into_iter().map(|e| e.record).collect()
}

/// Extract transient tickets separately from the JSON records used by the index.
pub fn find_conversation_tickets(data: &[u8]) -> BTreeMap<String, String> {
    let mut tickets = BTreeMap::new();
    visit_conversations(data, 0, &mut |_, id, _, _, ticket| {
        tickets.insert(id, ticket);
    });
    tickets
}

fn visit_conversations(
    data: &[u8],
    depth: usize,
    visit: &mut impl FnMut(&[Field], String, u64, u64, String),
) {
    if depth > 10 || data.is_empty() {
        return;
    }
    let Ok(fields) = decode_fields(data) else {
        return;
    };
    if let Some(kind @ (1 | 2)) = get_field(&fields, 3, Some(0)).and_then(Field::as_varint)
        && let Some(short_id) = get_field(&fields, 2, Some(0)).and_then(Field::as_varint)
        && let Some(id) = text_value(get_field(&fields, 1, Some(2)))
        && let Some(ticket) = text_value(get_field(&fields, 4, Some(2)))
    {
        visit(&fields, id, short_id, kind, ticket);
    }
    for item in fields {
        if item.wire == 2
            && let Some(bytes) = item.as_bytes()
            && bytes.len() <= MAX_NESTED_PROTOBUF_BYTES
        {
            visit_conversations(bytes, depth + 1, visit);
        }
    }
}

/// Parse one page of conversation participants.
pub fn parse_participants_page(data: &[u8]) -> Value {
    if data.is_empty() {
        return json!({"participants": [], "has_more": false, "cursor": "0"});
    }
    let Ok(fields) = decode_fields(data) else {
        return json!({"participants": [], "has_more": false, "cursor": "0"});
    };
    let mut participants = Vec::new();
    for item in get_fields(&fields, 1, Some(2)) {
        let Some(bytes) = item.as_bytes() else {
            continue;
        };
        let Ok(record) = decode_fields(bytes) else {
            continue;
        };
        let Some(uid) = get_field(&record, 1, Some(0)).and_then(Field::as_varint) else {
            continue;
        };
        let alias = text_value(get_field(&record, 4, Some(2))).unwrap_or_default();
        let sec_uid = text_value(get_field(&record, 5, Some(2))).unwrap_or_default();
        let mut norm = normalize_identity(
            Some(&json!({
                "uid": uid.to_string(),
                "sec_uid": sec_uid,
                "remark_name": alias,
            })),
            "im-participant",
        );
        if let Some(obj) = norm.as_object_mut() {
            obj.insert(
                "sort_order".to_owned(),
                get_field(&record, 2, Some(0))
                    .and_then(Field::as_varint)
                    .map_or(Value::Null, |v| json!(v.to_string())),
            );
            obj.insert(
                "role".to_owned(),
                json!(
                    get_field(&record, 3, Some(0))
                        .and_then(Field::as_varint)
                        .unwrap_or(0)
                ),
            );
            obj.insert("alias".to_owned(), json!(alias));
            obj.insert("ext".to_owned(), json!(parse_map_entries(&record, 8)));
        }
        participants.push(norm);
    }
    let has_more = get_field(&fields, 2, Some(0))
        .and_then(Field::as_varint)
        .is_some_and(|v| v != 0);
    let cursor = get_field(&fields, 3, Some(0))
        .and_then(Field::as_varint)
        .map_or_else(|| "0".to_owned(), |v| v.to_string());
    json!({
        "participants": participants,
        "has_more": has_more,
        "cursor": cursor,
    })
}

/// Encode command 605 (`participants_by_conversation`) request body.
pub fn participants_request(
    conversation_id: &str,
    conversation_short_id: u64,
    conversation_type: u64,
    cursor: u64,
    limit: u64,
) -> Vec<u8> {
    encode_fields(&[
        string_field(1, conversation_id),
        varint_field(2, conversation_short_id),
        varint_field(3, conversation_type),
        varint_field(4, cursor),
        varint_field(5, limit),
    ])
}

/// Normalize system event messages (types `1001` and `50001`).
pub fn normalize_system_event(content: &Value, message_type: u64) -> Option<Value> {
    if !matches!(message_type, 1001 | 50001) {
        return None;
    }
    let obj = content.as_object();
    let awe_type = obj.and_then(|m| m.get("aweType")).and_then(Value::as_i64);
    if awe_type != Some(100_140) {
        let shape = match obj {
            Some(m) => {
                let mut keys: Vec<&String> = m.keys().collect();
                keys.sort();
                json!(keys)
            }
            None => json!(json_type_name(content)),
        };
        return Some(json!({
            "kind": "unknown",
            "protocol": {
                "message_type": message_type,
                "awe_type": awe_type,
            },
            "content_shape": shape,
        }));
    }
    let map = obj?;
    let users = |key: &str| -> Vec<Value> {
        map.get(key)
            .and_then(Value::as_array)
            .map(|arr| {
                arr.iter()
                    .map(|item| normalize_identity(Some(item), &format!("member-joined-{key}")))
                    .collect()
            })
            .unwrap_or_default()
    };
    Some(json!({
        "kind": "member_joined",
        "protocol": {"message_type": 1001, "awe_type": 100_140},
        "join_method": "profile_homepage",
        "history_visible": true,
        "source_users": users("active_users"),
        "joined_users": users("passive_users"),
        "locale_resources": map.get("locale_resources").cloned().unwrap_or_else(|| json!([])),
        "template_actions": map.get("template").cloned().unwrap_or_else(|| json!([])),
        "content_ext": map.get("content_ext").cloned().unwrap_or(Value::Null),
    }))
}

fn json_type_name(v: &Value) -> &'static str {
    match v {
        Value::Null => "NoneType",
        Value::Bool(_) => "bool",
        Value::Number(_) => "int",
        Value::String(_) => "str",
        Value::Array(_) => "list",
        Value::Object(_) => "dict",
    }
}

/// Parse `SendMessageRequestBody` field 11 (`ReferencedMessageInfo`).
pub fn parse_referenced_message_info(item: Option<&Field>) -> Option<Value> {
    let field = item?;
    if field.wire != 2 {
        return None;
    }
    let fields = decode_fields(field.as_bytes()?).ok()?;
    let raw = text_value(get_field(&fields, 2, Some(2)));
    let hint = match &raw {
        Some(text) => {
            serde_json::from_str::<Value>(text).unwrap_or_else(|_| Value::String(text.clone()))
        }
        None => Value::Null,
    };
    let unknown: Vec<Value> = fields
        .iter()
        .filter(|f| !(1..=5).contains(&f.number))
        .map(structured_field)
        .collect();
    Some(json!({
        "referenced_message_id": get_field(&fields, 1, Some(0)).and_then(Field::as_varint).map(|v| v.to_string()),
        "hint": hint,
        "hint_raw": raw,
        "root_message_id": get_field(&fields, 3, Some(0)).and_then(Field::as_varint).map(|v| v.to_string()),
        "root_message_conv_index": get_field(&fields, 4, Some(0)).and_then(Field::as_varint).map(|v| v.to_string()),
        "ext": parse_map_entries(&fields, 5),
        "unknown_fields": unknown,
    }))
}

/// Parse the reference attached to a received `MessageBody` (field 18: `ReferenceInfo`).
pub fn parse_reference_info(item: Option<&Field>) -> Option<Value> {
    let field = item?;
    if field.wire != 2 {
        return None;
    }
    let fields = decode_fields(field.as_bytes()?).ok()?;
    let raw = text_value(get_field(&fields, 2, Some(2)));
    let hint = match &raw {
        Some(text) => {
            serde_json::from_str::<Value>(text).unwrap_or_else(|_| Value::String(text.clone()))
        }
        None => Value::Null,
    };
    let unknown: Vec<Value> = fields
        .iter()
        .filter(|f| !(1..=7).contains(&f.number))
        .map(structured_field)
        .collect();
    Some(json!({
        "referenced_message_id": get_field(&fields, 1, Some(0)).and_then(Field::as_varint).map(|v| v.to_string()),
        "hint": hint,
        "hint_raw": raw,
        "ref_message_type": get_field(&fields, 3, Some(0)).and_then(Field::as_varint),
        "referenced_message_status": get_field(&fields, 4, Some(0)).and_then(Field::as_varint),
        "root_message_id": get_field(&fields, 5, Some(0)).and_then(Field::as_varint).map(|v| v.to_string()),
        "root_message_conv_index": get_field(&fields, 6, Some(0)).and_then(Field::as_varint).map(|v| v.to_string()),
        "ext": parse_map_entries(&fields, 7),
        "unknown_fields": unknown,
    }))
}

/// Parse field 15 (`property_list`, e.g., chat likes/reactions) of an IM message.
pub fn parse_property_list(fields: &[Field]) -> Map<String, Value> {
    let mut output = Map::new();
    for item in get_fields(fields, 15, Some(2)) {
        let Some(bytes) = item.as_bytes() else {
            continue;
        };
        let Ok(entry) = decode_fields(bytes) else {
            continue;
        };
        let Some(key) = text_value(get_field(&entry, 1, Some(2))) else {
            continue;
        };
        let Some(val_bytes) = get_field(&entry, 2, Some(2)).and_then(Field::as_bytes) else {
            continue;
        };
        let Ok(list_fields) = decode_fields(val_bytes) else {
            continue;
        };
        let mut items = Vec::new();
        for child in get_fields(&list_fields, 1, Some(2)) {
            let Some(child_bytes) = child.as_bytes() else {
                continue;
            };
            let Ok(f2) = decode_fields(child_bytes) else {
                continue;
            };
            let uid = get_field(&f2, 1, Some(0))
                .and_then(Field::as_varint)
                .map(|v| v.to_string());
            let sec_uid = text_value(get_field(&f2, 2, Some(2)));
            let mut identity = normalize_identity(
                Some(&json!({"uid": uid, "sec_uid": sec_uid})),
                &format!("message-property-{key}"),
            );
            if let Some(obj) = identity.as_object_mut() {
                obj.insert(
                    "create_time".to_owned(),
                    get_field(&f2, 3, Some(0))
                        .and_then(Field::as_varint)
                        .map_or(Value::Null, |v| json!(v.to_string())),
                );
                obj.insert(
                    "idempotent_id".to_owned(),
                    json!(text_value(get_field(&f2, 4, Some(2)))),
                );
                obj.insert(
                    "value".to_owned(),
                    json!(text_value(get_field(&f2, 5, Some(2)))),
                );
            }
            items.push(identity);
        }
        output.insert(key, json!({ "items": items }));
    }
    output
}

/// Check whether `property_list` contains an entry attributed to `uid`.
pub fn property_has_user(property_list: Option<&Value>, uid: &str) -> bool {
    let Some(map) = property_list.and_then(Value::as_object) else {
        return false;
    };
    map.values().any(|group| {
        group
            .get("items")
            .and_then(Value::as_array)
            .is_some_and(|items| {
                items.iter().any(|item| {
                    item.get("uid")
                        .and_then(|u| {
                            u.as_str()
                                .map(ToOwned::to_owned)
                                .or_else(|| u.as_i64().map(|n| n.to_string()))
                        })
                        .as_deref()
                        == Some(uid)
                })
            })
    })
}

/// Decode one Protobuf IM `MessageBody` belonging to `expected_conversation` into `doudou.message.v2`.
pub fn normalize_message(data: &[u8], expected_conversation: &str) -> Option<Value> {
    normalize_message_inner(data, Some(expected_conversation))
}

/// Decode one Protobuf IM `MessageBody` regardless of conversation ID into `doudou.message.v2`.
pub fn normalize_message_any(data: &[u8]) -> Option<Value> {
    normalize_message_inner(data, None)
}

fn normalize_message_inner(data: &[u8], expected_conversation: Option<&str>) -> Option<Value> {
    let fields = decode_fields(data).ok()?;
    let conversation_id = text_value(get_field(&fields, 1, Some(2)))?;
    if let Some(expected) = expected_conversation
        && conversation_id != expected
    {
        return None;
    }
    let message_id = get_field(&fields, 3, Some(0))?.as_varint()?;
    let message_type = get_field(&fields, 6, Some(0))?.as_varint()?;
    let create_time = get_field(&fields, 10, Some(0))?.as_varint()?;
    let content_text = text_value(get_field(&fields, 8, Some(2)))?;

    let content: Value =
        serde_json::from_str(&content_text).unwrap_or_else(|_| Value::String(content_text.clone()));
    let reference = parse_reference_info(get_field(&fields, 18, Some(2)));
    let kind = match message_type {
        1001 | 50001 => "system",
        27 => "image",
        30 => "video",
        17 | 109 | 501 => "audio",
        7 => "text",
        _ => "unsupported",
    };
    let text: Value = if let Some(obj) = content.as_object() {
        obj.get("text").cloned().unwrap_or(Value::Null)
    } else if kind == "text" && content.is_string() {
        content.clone()
    } else {
        Value::Null
    };
    let sender = normalize_identity(
        Some(&json!({
            "uid": get_field(&fields, 7, Some(0)).and_then(Field::as_varint).map(|v| v.to_string()),
            "sec_uid": text_value(get_field(&fields, 14, Some(2))),
        })),
        "im-message",
    );
    let reply_to = reference
        .as_ref()
        .and_then(|r| r.get("referenced_message_id"))
        .cloned()
        .unwrap_or(Value::Null);
    let unknown: Vec<Value> = fields
        .iter()
        .filter(|f| !((1..=15).contains(&f.number) || matches!(f.number, 17 | 18)))
        .map(structured_field)
        .collect();

    Some(json!({
        "schema": "doudou.message.v2",
        "message_id": message_id.to_string(),
        "index_in_conversation": get_field(&fields, 4, Some(0)).and_then(Field::as_varint).map(|v| v.to_string()),
        "index_in_conversation_v2": get_field(&fields, 17, Some(0)).and_then(Field::as_varint).map(|v| v.to_string()),
        "order_in_conversation": get_field(&fields, 13, Some(0)).and_then(Field::as_varint).map(|v| v.to_string()),
        "version": get_field(&fields, 11, Some(0)).and_then(Field::as_varint).map(|v| v.to_string()),
        "status": get_field(&fields, 12, Some(0)).and_then(Field::as_varint),
        "conversation_id": conversation_id,
        "conversation_type": get_field(&fields, 2, Some(0)).and_then(Field::as_varint),
        "conversation_short_id": get_field(&fields, 5, Some(0)).and_then(Field::as_varint).map(|v| v.to_string()),
        "message_type": message_type,
        "type": kind,
        "sender": sender,
        "create_time_ms": create_time,
        "text": text,
        "content": content,
        "system_event": normalize_system_event(&content, message_type),
        "reference_info": reference,
        "reply_to_message_id": reply_to,
        "ext": parse_map_entries(&fields, 9),
        "property_list": parse_property_list(&fields),
        "unknown_fields": unknown,
        "images": [],
    }))
}

/// Recursively extract and sort all messages matching `conversation_id` from a command 301 response body.
pub fn extract_messages(body: &[u8], conversation_id: &str) -> Vec<Value> {
    fn visit(value: &[u8], depth: usize, conversation_id: &str, out: &mut BTreeMap<String, Value>) {
        if depth > 8 || value.is_empty() {
            return;
        }
        if let Some(msg) = normalize_message(value, conversation_id)
            && let Some(mid) = msg.get("message_id").and_then(Value::as_str)
        {
            out.insert(mid.to_owned(), msg);
        }
        let Ok(fields) = decode_fields(value) else {
            return;
        };
        for item in fields {
            if item.wire == 2
                && let Some(bytes) = item.as_bytes()
                && bytes.len() <= MAX_NESTED_PROTOBUF_BYTES
            {
                visit(bytes, depth + 1, conversation_id, out);
            }
        }
    }

    let mut out = BTreeMap::new();
    visit(body, 0, conversation_id, &mut out);
    let mut values: Vec<Value> = out.into_values().collect();
    values.sort_by_key(|item| {
        let ts = item
            .get("create_time_ms")
            .and_then(Value::as_u64)
            .unwrap_or(0);
        let mid = item
            .get("message_id")
            .and_then(Value::as_str)
            .and_then(|s| s.parse::<u128>().ok())
            .unwrap_or(0);
        (ts, mid)
    });
    values
}

/// Encode command 301 (`get_by_conversation`) request body.
pub fn messages_request(
    conversation_id: &str,
    conversation_type: u64,
    conversation_short_id: u64,
    anchor_index: u64,
    limit: u64,
    direction: u64,
) -> Vec<u8> {
    encode_fields(&[
        string_field(1, conversation_id),
        varint_field(2, conversation_type),
        varint_field(3, conversation_short_id),
        varint_field(4, direction),
        varint_field(5, anchor_index),
        varint_field(6, limit),
    ])
}

/// Parse an outgoing `/v1/message/send` Protobuf request envelope for receipt verification.
pub fn parse_send_request(data: &[u8]) -> Result<Value> {
    let outer = decode_fields(data)?;
    let command_wrapper = get_field(&outer, 8, Some(2))
        .and_then(Field::as_bytes)
        .ok_or_else(|| {
            DoudouError::new(
                "INVALID_PROTOBUF",
                "send request command wrapper is missing",
            )
        })?;
    let command_fields = decode_fields(command_wrapper)?;
    let body = get_field(&command_fields, SEND_MESSAGE_CMD, Some(2))
        .and_then(Field::as_bytes)
        .ok_or_else(|| DoudouError::new("INVALID_PROTOBUF", "send request body is missing"))?;
    let fields = decode_fields(body)?;
    let content_text = text_value(get_field(&fields, 4, Some(2)));
    let content = match content_text {
        Some(text) => serde_json::from_str::<Value>(&text).unwrap_or(Value::String(text)),
        None => Value::Null,
    };
    let reference = parse_referenced_message_info(get_field(&fields, 11, Some(2)));
    let mentioned: Vec<String> = get_fields(&fields, 9, Some(0))
        .into_iter()
        .filter_map(Field::as_varint)
        .map(|v| v.to_string())
        .collect();
    Ok(json!({
        "conversation_id": text_value(get_field(&fields, 1, Some(2))),
        "conversation_type": get_field(&fields, 2, Some(0)).and_then(Field::as_varint),
        "conversation_short_id": get_field(&fields, 3, Some(0)).and_then(Field::as_varint).map(|v| v.to_string()),
        "content": content,
        "ext": parse_map_entries(&fields, 5),
        "message_type": get_field(&fields, 6, Some(0)).and_then(Field::as_varint),
        "client_message_id": text_value(get_field(&fields, 8, Some(2))),
        "mentioned_users": mentioned,
        "referenced_message_id": reference.as_ref().and_then(|r| r.get("referenced_message_id")),
        "reference_info": reference,
    }))
}

/// Parse a `/v1/message/send` Protobuf (or JSON gateway) response envelope.
pub fn parse_send_response(data: &[u8]) -> Result<Value> {
    let resp = response_body(data, SEND_MESSAGE_CMD)?;
    if let Some(gateway) = resp.gateway {
        return Ok(json!({
            "protobuf_status": resp.status,
            "status_text": resp.status_text,
            "gateway": gateway,
        }));
    }
    let body_fields = match resp.body {
        Some(bytes) => decode_fields(&bytes)?,
        None => Vec::new(),
    };
    Ok(json!({
        "protobuf_status": resp.status,
        "status_text": resp.status_text,
        "gateway": Value::Null,
        "server_message_id": get_field(&body_fields, 1, Some(0)).and_then(Field::as_varint).map(|v| v.to_string()),
        "extra_info": text_value(get_field(&body_fields, 2, Some(2))),
        "business_status": get_field(&body_fields, 3, Some(0)).and_then(Field::as_varint),
        "client_message_id": text_value(get_field(&body_fields, 4, Some(2))),
        "check_code": get_field(&body_fields, 5, Some(0)).and_then(Field::as_varint),
        "check_message": text_value(get_field(&body_fields, 6, Some(2))),
    }))
}

/// Decode the gateway response or the IM status for a message property update.
pub fn parse_set_property_response(data: &[u8]) -> Result<Value> {
    let resp = response_body(data, SET_PROPERTY_CMD)?;
    let mut result = json!({
        "protobuf_status": resp.status,
        "status_text": resp.status_text,
        "gateway": resp.gateway,
    });
    if resp.gateway.is_none() {
        let fields = decode_fields(resp.body.as_deref().unwrap_or_default())?;
        result["modify_status"] = json!(get_field(&fields, 1, Some(0)).and_then(Field::as_varint));
    }
    Ok(result)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn template() -> Vec<u8> {
        encode_fields(&[
            varint_field(1, 99),
            varint_field(2, 1),
            string_field(3, "test-sdk"),
            bytes_field(8, encode_fields(&[bytes_field(99, vec![])])),
        ])
    }

    fn submessage(fields: &[Field], number: u32) -> Vec<Field> {
        let field = get_field(fields, number, Some(2)).expect("missing submessage");
        decode_fields(field.as_bytes().unwrap()).unwrap()
    }

    fn request_body(request: &[u8], command: u32) -> Vec<Field> {
        let outer = decode_fields(request).unwrap();
        assert_eq!(
            get_fields(&outer, 1, None),
            vec![&varint_field(1, u64::from(command))]
        );
        assert_eq!(get_fields(&outer, 2, None), vec![&varint_field(2, 42)]);
        assert_eq!(
            text_value(get_field(&outer, 3, Some(2))).as_deref(),
            Some("test-sdk")
        );
        let wrapper = submessage(&outer, 8);
        assert_eq!(wrapper.len(), 1);
        submessage(&wrapper, command)
    }

    #[test]
    fn text_and_reply_round_trip_through_send_receipt_parser() {
        let text = "hello \"世界\"\n🦀";
        let quoted = r#"{"text":"原文"}"#;
        let mut params = SendTextMessageParams {
            conversation_id: "chat",
            conversation_type: 2,
            conversation_short_id: 123,
            text,
            ticket: "test-ticket",
            client_message_id: "client-id",
            reference: None,
        };
        let request = build_send_text_message_request(&template(), &params, Some(42)).unwrap();
        let plain = parse_send_request(&request).unwrap();
        assert_eq!(plain["conversation_id"], "chat");
        assert_eq!(plain["conversation_type"], 2);
        assert_eq!(plain["conversation_short_id"], "123");
        assert_eq!(plain["message_type"], 7);
        assert_eq!(plain["client_message_id"], "client-id");
        assert_eq!(
            plain["content"],
            json!({"text": text, "aweType": 700, "type": 0, "richTextInfos": []})
        );
        assert_eq!(
            plain["ext"],
            json!({
                "a:biz": "douyin_web", "a:access": "web_sdk", "a:plv": "0",
                "a:sync2dx": "1", "a:msg_scene": "1", "source_aid": "1128",
                "chat_scene": "normal", "s:client_message_id": "client-id",
            })
        );
        let body = request_body(&request, 100);
        assert_eq!(
            text_value(get_field(&body, 7, Some(2))).as_deref(),
            Some("test-ticket")
        );
        assert!(get_field(&body, 11, None).is_none());
        assert!(plain["reference_info"].is_null());

        params.reference = Some(SendMessageReference {
            referenced_message_id: u64::MAX,
            hint: build_reference_hint(text, quoted, 7, "u", "s", "小李"),
            root_message_id: Some(9_001),
            root_message_conv_index: Some(42),
            ext: vec![("s:ref_is_edited".to_owned(), "0".to_owned())],
        });
        let request = build_send_text_message_request(&template(), &params, Some(42)).unwrap();
        let reply = parse_send_request(&request).unwrap();
        let reference = &reply["reference_info"];
        assert_eq!(reply["referenced_message_id"], u64::MAX.to_string());
        assert_eq!(
            reference["referenced_message_id"],
            reply["referenced_message_id"]
        );
        assert_eq!(reference["root_message_id"], "9001");
        assert_eq!(reference["root_message_conv_index"], "42");
        assert_eq!(reference["ext"]["s:ref_is_edited"], "0");
        assert_eq!(
            reference["hint"],
            json!({
                "content": text, "is_edit": false, "itemId": "", "nickname": "小李",
                "refmsg_content": quoted, "refmsg_sec_uid": "s", "refmsg_type": 7,
                "refmsg_uid": "u", "scene_type": 1, "version": 1,
            })
        );
    }

    #[test]
    fn image_and_image_reply_round_trip_through_send_receipt_parser() {
        let mut params = SendImageMessageParams {
            conversation_id: "group-chat-1",
            conversation_type: 2,
            conversation_short_id: 123_456_789,
            image: SendImagePayload {
                oid: "tos-cn-o-00061/abc123",
                skey: "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef",
                md5: "90a7ae7c440191e4848b2576939e5e61",
                data_size: 982_394,
                cover_width: Some(2416),
                cover_height: Some(1800),
                awe_type: 2702,
            },
            ticket: "group-ticket",
            client_message_id: "img-client-id",
            reference: None,
        };
        let request = build_send_image_message_request(&template(), &params, Some(99)).unwrap();
        let plain = parse_send_request(&request).unwrap();
        assert_eq!(plain["conversation_id"], "group-chat-1");
        assert_eq!(plain["conversation_type"], 2);
        assert_eq!(plain["message_type"], 27);
        assert_eq!(plain["client_message_id"], "img-client-id");
        assert_eq!(
            plain["content"],
            json!({
                "resource_url": {
                    "oid": "tos-cn-o-00061/abc123",
                    "skey": "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef",
                    "data_size": 982_394,
                    "md5": "90a7ae7c440191e4848b2576939e5e61",
                },
                "cover_height": 1800,
                "cover_width": 2416,
                "check_pics": [],
                "md5": "90a7ae7c440191e4848b2576939e5e61",
                "from_gallery": 1,
                "aweType": 2702,
            })
        );
        assert!(plain["referenced_message_id"].is_null());
        assert!(plain["reference_info"].is_null());

        params.image.awe_type = 2703;
        params.reference = Some(SendMessageReference {
            referenced_message_id: 777_888_999,
            hint: build_reference_hint("原消息", r#"{"text":"原消息"}"#, 7, "u1", "s1", "玩家"),
            root_message_id: None,
            root_message_conv_index: None,
            ext: Vec::new(),
        });
        let reply_req = build_send_image_message_request(&template(), &params, Some(100)).unwrap();
        let reply = parse_send_request(&reply_req).unwrap();
        assert_eq!(reply["message_type"], 27);
        assert_eq!(reply["content"]["aweType"], 2703);
        assert_eq!(reply["referenced_message_id"], "777888999");
        assert_eq!(reply["reference_info"]["hint"]["refmsg_uid"], "u1");
        assert!(reply["reference_info"]["root_message_id"].is_null());
    }

    #[test]
    fn property_add_and_remove_encode_message_identity_and_operation() {
        for (remove, operation) in [(false, 0), (true, 1)] {
            let params = SetPropertyParams {
                conversation_id: "group",
                conversation_type: 2,
                conversation_short_id: 321,
                server_message_id: 9876,
                client_message_id: "client-msg",
                ticket: "test-ticket",
                property_key: DEFAULT_LIKE_PROPERTY_KEY,
                idempotent_id: "reaction-id",
                remove,
            };
            let request = build_set_property_request(&template(), &params, Some(42)).unwrap();
            let body = request_body(&request, 705);
            assert_eq!(
                text_value(get_field(&body, 2, Some(2))).as_deref(),
                Some("test-ticket")
            );
            let property = submessage(&body, 1);
            assert!(property.contains(&string_field(1, "group")));
            assert!(property.contains(&varint_field(2, 2)));
            assert!(property.contains(&varint_field(3, 321)));
            assert!(property.contains(&varint_field(4, 9876)));
            assert!(property.contains(&string_field(5, "client-msg")));
            let content = submessage(&property, 6);
            assert!(content.contains(&varint_field(1, operation)));
            assert!(content.contains(&string_field(2, "se:[爱心]")));
            assert!(content.contains(&string_field(4, "reaction-id")));
        }
    }

    #[test]
    fn property_response_distinguishes_modify_status_absence_and_gateway() {
        for status in [Some(0), Some(3), None] {
            let body = status.map_or_else(Vec::new, |s| encode_fields(&[varint_field(1, s)]));
            let response = encode_fields(&[
                varint_field(3, 0),
                string_field(4, "OK"),
                bytes_field(6, encode_fields(&[bytes_field(705, body)])),
            ]);
            assert_eq!(
                parse_set_property_response(&response).unwrap(),
                json!({
                    "protobuf_status": 0, "status_text": "OK", "gateway": null, "modify_status": status,
                })
            );
        }
        let gateway = br#" {"decision":"KICK"}"#;
        assert_eq!(
            parse_set_property_response(gateway).unwrap(),
            json!({
                "protobuf_status": -1, "status_text": "json gateway", "gateway": {"decision": "KICK"},
            })
        );
    }

    fn conversation(id: &str, kind: u64, ticket: &str) -> Vec<u8> {
        encode_fields(&[
            string_field(1, id),
            varint_field(2, 246),
            varint_field(3, kind),
            string_field(4, ticket),
            bytes_field(
                50,
                encode_fields(&[string_field(1, id), string_field(5, "display")]),
            ),
        ])
    }

    #[test]
    fn init_cursor_and_embedded_tickets_are_separate_from_conversation_indexes() {
        let request = build_init_v2_request(&template(), 8193, Some(42)).unwrap();
        assert_eq!(request_body(&request, 203), [varint_field(1, 8193)]);

        let page = encode_fields(&[
            bytes_field(1, conversation("group", 2, "ticket-g")),
            bytes_field(1, conversation("direct", 1, "ticket-d")),
            bytes_field(1, conversation("unknown", 3, "ticket-u")),
            bytes_field(1, conversation("empty", 1, "")),
            bytes_field(1, vec![0x80]),
        ]);
        let payload = encode_fields(&[bytes_field(6, encode_fields(&[bytes_field(203, page)]))]);
        assert_eq!(
            find_conversation_tickets(&payload),
            BTreeMap::from([
                ("group".to_owned(), "ticket-g".to_owned()),
                ("direct".to_owned(), "ticket-d".to_owned()),
            ])
        );
        let records = find_conversations(&payload);
        assert_eq!(records.len(), 2);
        assert_eq!(records[0]["conversation_id"], "direct");
        assert_eq!(records[1]["conversation_id"], "group");
        assert_eq!(records[1]["display_name"], "display");
        assert!(!serde_json::to_string(&records).unwrap().contains("ticket"));
    }

    #[test]
    fn ticket_search_obeys_conversation_nesting_limits() {
        let mut nested = conversation("nested", 2, "ticket");
        for _ in 0..10 {
            nested = encode_fields(&[bytes_field(1, nested)]);
        }
        assert_eq!(find_conversation_tickets(&nested)["nested"], "ticket");
        nested = encode_fields(&[bytes_field(1, nested)]);
        assert!(find_conversation_tickets(&nested).is_empty());

        let mut oversized = conversation("oversized", 2, "ticket");
        oversized.extend(encode_fields(&[bytes_field(
            90,
            vec![0; MAX_NESTED_PROTOBUF_BYTES],
        )]));
        let payload = encode_fields(&[bytes_field(1, oversized)]);
        assert!(find_conversation_tickets(&payload).is_empty());
    }

    #[test]
    fn normalize_message_any_classifies_video_audio_and_preserves_v2_metadata() {
        let video_msg = encode_fields(&[
            string_field(1, "group-99"),
            varint_field(2, 2),
            varint_field(3, 8001),
            varint_field(4, 100),
            varint_field(5, 999),
            varint_field(6, 30),
            varint_field(7, 111),
            string_field(8, r#"{"video":{"tkey":"v1"}}"#),
            varint_field(10, 1_700_000_001_000),
            varint_field(11, 3),
            varint_field(12, 0),
            varint_field(13, 100_000),
            varint_field(17, 105),
        ]);
        let parsed_v = normalize_message_any(&video_msg).expect("video message");
        assert_eq!(parsed_v["type"], "video");
        assert_eq!(parsed_v["conversation_id"], "group-99");
        assert_eq!(parsed_v["version"], "3");
        assert_eq!(parsed_v["status"], 0);
        assert_eq!(parsed_v["order_in_conversation"], "100000");
        assert_eq!(parsed_v["index_in_conversation_v2"], "105");
        assert!(normalize_message(&video_msg, "other-conv").is_none());

        for voice_type in [17, 109, 501] {
            let audio_msg = encode_fields(&[
                string_field(1, "direct-1"),
                varint_field(3, 8002),
                varint_field(6, voice_type),
                string_field(8, r#"{"resource_url":{"uri":"tos-audio"}}"#),
                varint_field(10, 1_700_000_002_000),
            ]);
            assert_eq!(
                normalize_message_any(&audio_msg).unwrap()["type"],
                "audio",
                "voice message_type {voice_type}"
            );
        }
    }

    #[test]
    fn send_response_parses_extra_info_and_check_message() {
        let body = encode_fields(&[
            varint_field(1, 0),
            string_field(2, "extra-diagnostic"),
            varint_field(3, 4),
            string_field(4, "cid-1"),
            varint_field(5, 1001),
            string_field(6, "blocked by anti-spam"),
        ]);
        let resp = encode_fields(&[
            varint_field(1, u64::from(SEND_MESSAGE_CMD)),
            varint_field(3, 0),
            bytes_field(6, encode_fields(&[bytes_field(SEND_MESSAGE_CMD, body)])),
        ]);
        let parsed = parse_send_response(&resp).unwrap();
        assert_eq!(parsed["business_status"], 4);
        assert_eq!(parsed["extra_info"], "extra-diagnostic");
        assert_eq!(parsed["check_code"], 1001);
        assert_eq!(parsed["check_message"], "blocked by anti-spam");
    }

    #[test]
    fn parse_stranger_messages_handles_none_filter_bounds_recursion_and_encode_skips_bad_wire() {
        use crate::protobuf::{Field, FieldValue};

        let msg = encode_fields(&[
            string_field(1, "0:1:100:200"),
            varint_field(3, 9001),
            varint_field(6, 7),
            string_field(8, r#"{"text":"stranger hi"}"#),
            varint_field(10, 1_700_000_003_000),
        ]);
        let wrapped = encode_fields(&[bytes_field(3, msg.clone())]);
        let unfiltered = parse_stranger_messages(&wrapped, None);
        assert_eq!(unfiltered.len(), 1);
        assert_eq!(unfiltered[0]["conversation_id"], "0:1:100:200");
        assert_eq!(unfiltered[0]["text"], "stranger hi");

        let mut deep = msg;
        for _ in 0..48 {
            deep = encode_fields(&[bytes_field(3, deep)]);
        }
        assert_eq!(parse_stranger_messages(&deep, None), Vec::<Value>::new());

        let mixed = encode_fields(&[
            Field {
                number: 1,
                wire: 2,
                value: FieldValue::Varint(42),
            },
            varint_field(2, 99),
        ]);
        let decoded = decode_fields(&mixed).expect("valid protobuf without dangling tag");
        assert_eq!(decoded.len(), 1);
        assert_eq!(decoded[0].number, 2);
        assert_eq!(decoded[0].as_varint(), Some(99));
    }

    #[test]
    fn init_2043_extracts_last_message_unread_and_setting_fields() {
        let setting_badge = encode_fields(&[
            string_field(1, "0:1:99:100"),
            varint_field(2, 1001),
            varint_field(3, 1),
            varint_field(4, 10),   // min_index
            varint_field(5, 20),   // read_index
            varint_field(6, 1),    // mute
            varint_field(7, 1),    // stick_on_top
            varint_field(11, 1),   // favorite
            varint_field(14, 200), // read_index_v2
            varint_field(15, 100), // min_index_v2
            varint_field(16, 12),  // read_badge_count
        ]);
        let conv_badge = encode_fields(&[
            string_field(1, "0:1:99:100"),
            varint_field(2, 1001),
            varint_field(3, 1),
            string_field(4, "ticket-1"),
            varint_field(9, 1),
            varint_field(10, 15), // badge_count -> unread = 15 - 12 = 3
            bytes_field(51, setting_badge),
        ]);
        let msg_older = encode_fields(&[
            string_field(1, "0:1:99:100"),
            varint_field(2, 1),
            varint_field(3, 5001),
            varint_field(4, 21),
            varint_field(6, 7),
            varint_field(7, 100),
            string_field(8, r#"{"text":"earlier"}"#),
            varint_field(10, 1_700_000_001_000),
        ]);
        let msg_latest = encode_fields(&[
            string_field(1, "0:1:99:100"),
            varint_field(2, 1),
            varint_field(3, 5002),
            varint_field(4, 22),
            varint_field(6, 7),
            varint_field(7, 100),
            string_field(8, r#"{"text":"newest"}"#),
            varint_field(10, 1_700_000_002_000),
        ]);
        let msg_cmd_newer = encode_fields(&[
            string_field(1, "0:1:99:100"),
            varint_field(2, 1),
            varint_field(3, 5003),
            varint_field(4, 23),
            varint_field(6, 50001),
            varint_field(7, 100),
            string_field(8, r#"{"command_type":7}"#),
            varint_field(10, 1_700_000_003_000),
        ]);

        // Second conversation without read_badge_count falls back to read_index + !isFromMe + !do_not_increase_unread
        let setting_idx = encode_fields(&[
            string_field(1, "0:1:99:200"),
            varint_field(2, 2002),
            varint_field(3, 1),
            varint_field(4, 1),
            varint_field(5, 50),
        ]);
        let conv_idx = encode_fields(&[
            string_field(1, "0:1:99:200"),
            varint_field(2, 2002),
            varint_field(3, 1),
            string_field(4, "ticket-2"),
            bytes_field(51, setting_idx),
        ]);
        let msg_self = encode_fields(&[
            string_field(1, "0:1:99:200"),
            varint_field(3, 6001),
            varint_field(4, 51),
            varint_field(6, 7),
            varint_field(7, 99), // self_uid
            string_field(8, r#"{"text":"from me"}"#),
            varint_field(10, 1_700_000_010_000),
        ]);
        let msg_silent = encode_fields(&[
            string_field(1, "0:1:99:200"),
            varint_field(3, 6002),
            varint_field(4, 52),
            varint_field(6, 7),
            varint_field(7, 200),
            string_field(8, r#"{"text":"silent"}"#),
            map_entry_field(9, "s:do_not_increase_unread", "true"),
            varint_field(10, 1_700_000_011_000),
        ]);
        let msg_peer = encode_fields(&[
            string_field(1, "0:1:99:200"),
            varint_field(3, 6003),
            varint_field(4, 53),
            varint_field(6, 7),
            varint_field(7, 200),
            string_field(8, r#"{"text":"hello there"}"#),
            varint_field(10, 1_700_000_012_000),
        ]);

        let cm1 = encode_fields(&[
            bytes_field(1, conv_badge),
            bytes_field(2, msg_older),
            bytes_field(2, msg_latest),
            bytes_field(2, msg_cmd_newer),
        ]);
        let cm2 = encode_fields(&[
            bytes_field(1, conv_idx),
            bytes_field(2, msg_self),
            bytes_field(2, msg_silent),
            bytes_field(2, msg_peer),
        ]);
        let body_2043 = encode_fields(&[
            bytes_field(1, cm1),
            bytes_field(1, cm2),
            varint_field(2, 1),           // has_more
            varint_field(3, 987_654_321), // next_init_version
        ]);
        let resp_2043 = encode_fields(&[
            varint_field(1, u64::from(GET_MESSAGE_BY_INIT_CMD)),
            varint_field(3, 0),
            bytes_field(
                6,
                encode_fields(&[bytes_field(GET_MESSAGE_BY_INIT_CMD, body_2043)]),
            ),
        ]);

        let meta = parse_message_by_init_meta(&resp_2043).unwrap();
        assert_eq!(
            meta,
            InitPageMeta {
                has_more: true,
                next_cursor: 987_654_321
            }
        );

        let convs = find_conversations_with_self_uid(&resp_2043, Some("99"));
        assert_eq!(convs.len(), 2);
        let c1 = convs
            .iter()
            .find(|c| c["conversation_id"] == "0:1:99:100")
            .unwrap();
        assert_eq!(c1["badge_count"], 15);
        assert_eq!(c1["read_badge_count"], 12);
        assert_eq!(c1["unread_count"], 3);
        assert_eq!(c1["read_index"], "20");
        assert_eq!(c1["read_index_v2"], "200");
        assert_eq!(c1["min_index"], "10");
        assert_eq!(c1["min_index_v2"], "100");
        assert_eq!(c1["mute"], true);
        assert_eq!(c1["stick_on_top"], true);
        assert_eq!(c1["favorite"], true);
        // Must pick visible message 5002 rather than newer command message 5003
        assert_eq!(c1["last_message"]["message_id"], "5002");
        assert_eq!(c1["last_message"]["text"], "newest");

        let c2 = convs
            .iter()
            .find(|c| c["conversation_id"] == "0:1:99:200")
            .unwrap();
        assert_eq!(c2["unread_count"], 1);
        assert_eq!(c2["last_message"]["message_id"], "6003");
        assert_eq!(c2["last_message"]["text"], "hello there");
    }

    #[test]
    fn find_conversations_infers_self_uid_so_self_sent_messages_never_count_unread() {
        let participants_for = |peer: u64| {
            encode_fields(&[
                bytes_field(1, encode_fields(&[varint_field(1, 99)])),
                bytes_field(1, encode_fields(&[varint_field(1, peer)])),
            ])
        };
        let make_conv = |cid: &str, short_id: u64, peer: u64, read_idx: u64| {
            encode_fields(&[
                string_field(1, cid),
                varint_field(2, short_id),
                varint_field(3, 1),
                string_field(4, "ticket"),
                bytes_field(6, participants_for(peer)),
                varint_field(10, 0),
                bytes_field(
                    51,
                    encode_fields(&[
                        string_field(1, cid),
                        varint_field(5, read_idx),
                        varint_field(16, 0),
                    ]),
                ),
            ])
        };
        let msg_self_1 = encode_fields(&[
            string_field(1, "0:1:99:100"),
            varint_field(3, 7001),
            varint_field(4, 10),
            varint_field(6, 7),
            varint_field(7, 99),
            string_field(8, r#"{"text":"self reply"}"#),
            varint_field(10, 1_700_000_001_000),
        ]);
        let msg_peer_2 = encode_fields(&[
            string_field(1, "0:1:99:200"),
            varint_field(3, 7002),
            varint_field(4, 20),
            varint_field(6, 7),
            varint_field(7, 200),
            string_field(8, r#"{"text":"peer ping"}"#),
            varint_field(10, 1_700_000_002_000),
        ]);
        let body = encode_fields(&[
            bytes_field(
                1,
                encode_fields(&[
                    bytes_field(1, make_conv("0:1:99:100", 1001, 100, 9)),
                    bytes_field(2, msg_self_1),
                ]),
            ),
            bytes_field(
                1,
                encode_fields(&[
                    bytes_field(1, make_conv("0:1:99:200", 1002, 200, 19)),
                    bytes_field(2, msg_peer_2),
                ]),
            ),
        ]);
        let resp = encode_fields(&[
            varint_field(1, u64::from(GET_MESSAGE_BY_INIT_CMD)),
            varint_field(3, 0),
            bytes_field(
                6,
                encode_fields(&[bytes_field(GET_MESSAGE_BY_INIT_CMD, body)]),
            ),
        ]);

        let convs = find_conversations(&resp);
        let c1 = convs
            .iter()
            .find(|c| c["conversation_id"] == "0:1:99:100")
            .unwrap();
        assert_eq!(c1["unread_count"], 0);
        let c2 = convs
            .iter()
            .find(|c| c["conversation_id"] == "0:1:99:200")
            .unwrap();
        assert_eq!(c2["unread_count"], 1);
    }

    #[test]
    fn send_message_omits_ticket_field_when_empty_for_strangers() {
        let env = encode_fields(&[varint_field(1, 203), varint_field(6, 1)]);
        let req = build_send_text_message_request(
            &env,
            &SendTextMessageParams {
                conversation_id: "0:1:99:777",
                conversation_type: 1,
                conversation_short_id: 12345,
                text: "hi stranger",
                ticket: "",
                client_message_id: "cid-stranger",
                reference: None,
            },
            Some(42),
        )
        .unwrap();
        let outer = decode_fields(&req).unwrap();
        let body_wrapper = get_field(&outer, 8, Some(2)).unwrap().as_bytes().unwrap();
        let body_fields = decode_fields(body_wrapper).unwrap();
        let send_body = get_field(&body_fields, SEND_MESSAGE_CMD, Some(2))
            .unwrap()
            .as_bytes()
            .unwrap();
        let send_fields = decode_fields(send_body).unwrap();
        assert!(
            get_field(&send_fields, 7, Some(2)).is_none(),
            "empty ticket must omit SendMessageRequestBody field 7"
        );
        assert_eq!(
            text_value(get_field(&send_fields, 8, Some(2))).as_deref(),
            Some("cid-stranger")
        );
    }
}
