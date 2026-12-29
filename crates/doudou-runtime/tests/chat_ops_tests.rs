use std::collections::BTreeMap;
use std::path::PathBuf;
use std::sync::Arc;

use base64::{Engine as _, engine::general_purpose::STANDARD};
use doudou_cdp::{
    CapturedNetworkExchange, CapturedWebSocketFrame, CdpPageOps as _, FakeBrowserSession,
    FakeCdpPage, FetchResponse,
};
use doudou_core::{profile_paths, utc_now};
use doudou_protocol::{
    ADD_PARTICIPANTS_CMD, BATCH_GET_READ_INDEX_CMD, BATCH_MARK_CONVERSATION_READ_CMD,
    CREATE_CONVERSATION_V2_CMD, DELETE_CONVERSATION_CMD, DELETE_MESSAGE_CMD,
    DELETE_STRANGER_CONVERSATION_CMD, DELETE_STRANGER_MESSAGE_CMD, DISSOLVE_CONVERSATION_CMD,
    Field, GET_CONVERSATION_CORE_INFO_CMD, GET_MESSAGE_BY_ID_CMD, INIT_V2_CMD,
    LEAVE_CONVERSATION_CMD, MARK_ALL_STRANGER_READ_CMD, MARK_CONVERSATION_READ_CMD,
    MARK_STRANGER_READ_CMD, NEW_MSG_NOTIFY_CMD, RECALL_MESSAGE_CMD, SEND_MESSAGE_CMD,
    SET_CONVERSATION_SETTING_CMD, SET_PROPERTY_CMD, bytes_field, encode_fields, im_endpoint,
    parse_send_request, string_field, varint_field,
};
use doudou_runtime::features::chat::{
    audio_text, core_info, execute_conversation_setting, execute_delete_conversation,
    execute_delete_message, execute_group_add, execute_group_create, execute_group_leave,
    execute_like, execute_mark_read, execute_recall, execute_send, plan_conversation_setting,
    plan_delete_conversation, plan_delete_message, plan_group_add, plan_group_create,
    plan_group_leave, plan_like_for_conversation, plan_mark_read, plan_recall, plan_send,
    plan_send_for_conversation, read_index, watch,
};
use doudou_storage::{
    PlanStatus, create_profile, load_plan, merge_messages, write_conversation_index,
    write_session_index_snapshot,
};
use serde_json::{Value, json};
use tempfile::TempDir;
use tokio::sync::Mutex as AsyncMutex;

fn wire_response(cmd: u32, fields: &[Field]) -> Vec<u8> {
    encode_fields(&[
        varint_field(1, u64::from(cmd)),
        varint_field(3, 0),
        bytes_field(6, encode_fields(&[bytes_field(cmd, encode_fields(fields))])),
    ])
}

fn ticket_response(id: &str) -> Vec<u8> {
    wire_response(
        INIT_V2_CMD,
        &[bytes_field(
            1,
            encode_fields(&[
                string_field(1, id),
                varint_field(2, 123_456),
                varint_field(3, 2),
                string_field(4, "group-ticket"),
            ]),
        )],
    )
}

struct Harness {
    _dir: TempDir,
    home: PathBuf,
    root: PathBuf,
    session: Arc<AsyncMutex<doudou_cdp::ChromeSession>>,
    page: Arc<FakeCdpPage>,
}

impl Harness {
    fn new() -> Self {
        let dir = TempDir::new().unwrap();
        let home = dir.path().join("home");
        let root = dir.path().join("data");
        create_profile(&home, &root, "work", None).unwrap();
        let convs = vec![Self::group_conv(), Self::stranger_conv()];
        write_conversation_index(&home, &root, "work", &convs).unwrap();
        write_session_index_snapshot(
            &home,
            &root,
            "work",
            &json!({"completed_at": utc_now(), "inbox_count": 2}),
        )
        .unwrap();
        let fake = FakeBrowserSession::authenticated(profile_paths(&home, &root, "work").unwrap());
        let page = Arc::clone(fake.fake_page());
        page.push_captured_exchange(CapturedNetworkExchange {
            request_id: "init-1".into(),
            url: "https://imapi.douyin.com/v2/message/get_by_user_init".into(),
            method: "POST".into(),
            status: Some(200),
            request_body: Some(encode_fields(&[
                varint_field(1, 500),
                string_field(3, "web-sdk"),
            ])),
            response_body: Some(ticket_response("group-1")),
            timestamp: utc_now(),
            mime_type: None,
            resource_type: None,
            request_headers: BTreeMap::new(),
            response_headers: BTreeMap::new(),
        });
        Self {
            _dir: dir,
            home,
            root,
            page,
            session: Arc::new(AsyncMutex::new(fake.into_chrome_session())),
        }
    }

    fn group_conv() -> Value {
        json!({
            "conversation_id": "group-1",
            "conversation_short_id": "123456",
            "conversation_type": 2,
            "kind": "group",
            "inbox": "established",
            "display_name": "Raid Team",
            "participants": {
                "participants": [
                    {"uid": "99", "nickname": "Self"},
                    {"uid": "1001", "nickname": "Alice", "alias": "猫德"},
                    {"uid": "1002", "nickname": "Bob"}
                ]
            }
        })
    }

    fn stranger_conv() -> Value {
        json!({
            "conversation_id": "stranger-1",
            "conversation_short_id": "777888",
            "conversation_type": 1,
            "kind": "direct",
            "inbox": "request",
            "display_name": "New Player",
            "participants": {"participants": [{"uid": "99"}, {"uid": "2001"}]}
        })
    }

    fn respond_proto(&self, cmd: u32, body_bytes: &[u8]) {
        let url = im_endpoint(cmd).unwrap();
        self.page.push_fetch_result(
            url,
            Ok(FetchResponse {
                status: 200,
                ok: true,
                headers: BTreeMap::new(),
                body_text: None,
                body_base64: Some(STANDARD.encode(body_bytes)),
            }),
        );
    }

    fn requests_for(&self, cmd: u32) -> Vec<Vec<u8>> {
        let url = im_endpoint(cmd).unwrap();
        self.page
            .fetches()
            .into_iter()
            .filter(|r| r.url == url)
            .map(|r| STANDARD.decode(r.body_base64.unwrap()).unwrap())
            .collect()
    }
}

#[tokio::test]
async fn group_mention_encodes_field_9_and_rich_text_infos_and_unlike_removes_reaction() {
    let h = Harness::new();
    let group = Harness::group_conv();

    // 1. Group @mention send via pure IM protocol
    let planned = plan_send_for_conversation(
        &h.home,
        &h.root,
        "work",
        &group,
        &json!({
            "text": "今晚开荒",
            "at": ["猫德", "1002"]
        }),
    )
    .unwrap();
    let plan_id = planned["plan"]["plan_id"].as_str().unwrap();
    assert_eq!(planned["plan"]["payload"]["text"], "@猫德 @Bob 今晚开荒");
    assert_eq!(
        planned["plan"]["payload"]["mentions"]
            .as_array()
            .unwrap()
            .len(),
        2
    );

    h.respond_proto(
        SEND_MESSAGE_CMD,
        &wire_response(
            SEND_MESSAGE_CMD,
            &[varint_field(1, 501), varint_field(3, 0)],
        ),
    );
    let readback_msg = encode_fields(&[
        string_field(1, "group-1"),
        varint_field(3, 501),
        varint_field(6, 7),
        string_field(8, r#"{"text":"@猫德 @Bob 今晚开荒"}"#),
        varint_field(10, 1_700_000_000_000),
    ]);
    h.page.push_fetch_result(
        doudou_runtime::reads::chat::GET_MESSAGES_ENDPOINT,
        Ok(FetchResponse {
            status: 200,
            ok: true,
            headers: BTreeMap::new(),
            body_text: None,
            body_base64: Some(STANDARD.encode(wire_response(301, &[bytes_field(1, readback_msg)]))),
        }),
    );

    let res = execute_send(
        &h.session,
        &h.home,
        &h.root,
        "work",
        &json!({"plan_id": plan_id}),
    )
    .await
    .unwrap();
    assert_eq!(res["status"], "sent");
    assert_eq!(res["protocol_direct"], true);

    let sent_reqs = h.requests_for(SEND_MESSAGE_CMD);
    assert_eq!(sent_reqs.len(), 1);
    let wire = parse_send_request(&sent_reqs[0]).unwrap();
    assert_eq!(wire["content"]["mention_users"], json!([1001, 1002]));
    assert_eq!(wire["content"]["richTextInfos"][0]["info"]["uid"], "1001");
    assert_eq!(wire["content"]["richTextInfos"][0]["infoType"], 1);
    assert_eq!(wire["content"]["richTextInfos"][0]["location"], 0);
    assert_eq!(wire["content"]["richTextInfos"][0]["length"], 4);
    assert_eq!(wire["content"]["richTextInfos"][1]["infoType"], 2);
    assert_eq!(
        wire["content"]["richTextInfos"][1]["info"]["font_weight"],
        "2"
    );

    // 2. Unlike (`remove = true`) with custom reaction key
    merge_messages(
        &h.home,
        &h.root,
        "work",
        &group,
        &[json!({
            "message_id": "501",
            "index_in_conversation": "10",
            "text": "hello",
            "ext": {"s:client_message_id": "cid-501"},
            "property_list": {"se:[赞]": {"items": [{"uid": "99"}]}}
        })],
    )
    .unwrap();
    let unlike_plan = plan_like_for_conversation(
        &h.home,
        &h.root,
        "work",
        std::slice::from_ref(&group),
        &group,
        &json!({
            "message": "501",
            "self_uid": "99",
            "remove": true,
            "property_key": "se:[赞]"
        }),
    )
    .unwrap();
    let unlike_id = unlike_plan["plan"]["plan_id"].as_str().unwrap();
    h.respond_proto(
        SET_PROPERTY_CMD,
        &wire_response(SET_PROPERTY_CMD, &[varint_field(1, 0)]),
    );
    let after_unlike_msg = encode_fields(&[
        string_field(1, "group-1"),
        varint_field(3, 501),
        varint_field(6, 7),
        string_field(8, r#"{"text":"hello"}"#),
        varint_field(10, 1_700_000_000_000),
    ]);
    h.page.push_fetch_result(
        doudou_runtime::reads::chat::GET_MESSAGES_ENDPOINT,
        Ok(FetchResponse {
            status: 200,
            ok: true,
            headers: BTreeMap::new(),
            body_text: None,
            body_base64: Some(
                STANDARD.encode(wire_response(301, &[bytes_field(1, after_unlike_msg)])),
            ),
        }),
    );
    let unlike_res = execute_like(
        &h.session,
        &h.home,
        &h.root,
        "work",
        &json!({"plan_id": unlike_id}),
    )
    .await
    .unwrap();
    assert_eq!(unlike_res["status"], "unliked");
    assert_eq!(unlike_res["verification"]["passed"], true);
}

#[tokio::test]
async fn recall_delete_mark_read_settings_and_group_ops_work_two_phase() {
    let h = Harness::new();
    let group = Harness::group_conv();
    let stranger = Harness::stranger_conv();
    merge_messages(
        &h.home,
        &h.root,
        "work",
        &group,
        &[json!({"message_id": "900", "index_in_conversation": "50", "text": "oops", "message_type": 7})],
    )
    .unwrap();
    merge_messages(
        &h.home,
        &h.root,
        "work",
        &stranger,
        &[json!({"message_id": "901", "index_in_conversation": "1", "text": "hi", "message_type": 7})],
    )
    .unwrap();

    // Recall (702)
    let p = plan_recall(
        &h.session,
        &h.home,
        &h.root,
        "work",
        &json!({"target": "group-1", "target_by_id": true, "message": "900"}),
    )
    .await
    .unwrap();
    let pid = p["plan"]["plan_id"].as_str().unwrap();
    h.respond_proto(RECALL_MESSAGE_CMD, &wire_response(RECALL_MESSAGE_CMD, &[]));
    h.respond_proto(
        GET_MESSAGE_BY_ID_CMD,
        &wire_response(GET_MESSAGE_BY_ID_CMD, &[]),
    );
    let r = execute_recall(
        &h.session,
        &h.home,
        &h.root,
        "work",
        &json!({"plan_id": pid}),
    )
    .await
    .unwrap();
    assert_eq!(r["status"], "recalled");
    assert_eq!(
        load_plan(&h.home, &h.root, "work", pid, None)
            .unwrap()
            .status,
        PlanStatus::Sent
    );

    // Delete established (701) & stranger message (1003)
    for (cid, mid, cmd) in [
        ("group-1", "900", DELETE_MESSAGE_CMD),
        ("stranger-1", "901", DELETE_STRANGER_MESSAGE_CMD),
    ] {
        let dp = plan_delete_message(
            &h.session,
            &h.home,
            &h.root,
            "work",
            &json!({"target": cid, "target_by_id": true, "message": mid}),
        )
        .await
        .unwrap();
        let dpid = dp["plan"]["plan_id"].as_str().unwrap();
        h.respond_proto(cmd, &wire_response(cmd, &[]));
        let dr = execute_delete_message(
            &h.session,
            &h.home,
            &h.root,
            "work",
            &json!({"plan_id": dpid}),
        )
        .await
        .unwrap();
        assert_eq!(dr["status"], "deleted");
        assert_eq!(h.requests_for(cmd).len(), 1);
    }

    // Delete conversation (603 & 1004)
    for (cid, cmd) in [
        ("group-1", DELETE_CONVERSATION_CMD),
        ("stranger-1", DELETE_STRANGER_CONVERSATION_CMD),
    ] {
        let cp = plan_delete_conversation(
            &h.session,
            &h.home,
            &h.root,
            "work",
            &json!({"target": cid, "target_by_id": true}),
        )
        .await
        .unwrap();
        let cpid = cp["plan"]["plan_id"].as_str().unwrap();
        h.respond_proto(cmd, &wire_response(cmd, &[]));
        let cr = execute_delete_conversation(
            &h.session,
            &h.home,
            &h.root,
            "work",
            &json!({"plan_id": cpid}),
        )
        .await
        .unwrap();
        assert_eq!(cr["status"], "deleted");
    }

    // Mark read: single (2002), batch (2105), stranger (1006), all strangers (1007)
    for (params, cmd) in [
        (
            json!({"targets": ["group-1"], "targets_by_id": true}),
            MARK_CONVERSATION_READ_CMD,
        ),
        (
            json!({"targets": ["group-1", "group-1"], "targets_by_id": true}),
            BATCH_MARK_CONVERSATION_READ_CMD,
        ),
        (
            json!({"targets": ["stranger-1"], "targets_by_id": true}),
            MARK_STRANGER_READ_CMD,
        ),
        (json!({"all_strangers": true}), MARK_ALL_STRANGER_READ_CMD),
    ] {
        let mp = plan_mark_read(&h.session, &h.home, &h.root, "work", &params)
            .await
            .unwrap();
        let mpid = mp["plan"]["plan_id"].as_str().unwrap();
        h.respond_proto(cmd, &wire_response(cmd, &[]));
        let mr = execute_mark_read(
            &h.session,
            &h.home,
            &h.root,
            "work",
            &json!({"plan_id": mpid}),
        )
        .await
        .unwrap();
        assert_eq!(mr["status"], "marked_read");
        assert_eq!(h.requests_for(cmd).len(), 1);
    }

    // Conversation setting (921)
    let sp = plan_conversation_setting(
        &h.session,
        &h.home,
        &h.root,
        "work",
        &json!({"target": "group-1", "target_by_id": true, "stick_on_top": true, "mute": false}),
    )
    .await
    .unwrap();
    let spid = sp["plan"]["plan_id"].as_str().unwrap();
    let setting_info = encode_fields(&[
        string_field(1, "group-1"),
        varint_field(2, 123_456),
        varint_field(3, 2),
        varint_field(6, 0),
        varint_field(7, 1),
    ]);
    h.respond_proto(
        SET_CONVERSATION_SETTING_CMD,
        &wire_response(
            SET_CONVERSATION_SETTING_CMD,
            &[bytes_field(1, setting_info), varint_field(2, 0)],
        ),
    );
    let sr = execute_conversation_setting(
        &h.session,
        &h.home,
        &h.root,
        "work",
        &json!({"plan_id": spid}),
    )
    .await
    .unwrap();
    assert_eq!(sr["status"], "updated");
    assert_eq!(sr["setting_info"]["stick_on_top"], true);

    // Group create (609), add (650), leave (652), dissolve (614)
    let gp = plan_group_create(
        &h.home,
        &h.root,
        "work",
        &json!({"members": ["1001", "1002"], "name": "New Squad"}),
    )
    .unwrap();
    let gpid = gp["plan"]["plan_id"].as_str().unwrap();
    let created_conv = encode_fields(&[
        string_field(1, "group-new"),
        varint_field(2, 999_001),
        varint_field(3, 2),
    ]);
    h.respond_proto(
        CREATE_CONVERSATION_V2_CMD,
        &wire_response(
            CREATE_CONVERSATION_V2_CMD,
            &[bytes_field(1, created_conv), varint_field(5, 0)],
        ),
    );
    let gr = execute_group_create(
        &h.session,
        &h.home,
        &h.root,
        "work",
        &json!({"plan_id": gpid}),
    )
    .await
    .unwrap();
    assert_eq!(gr["status"], "created");
    assert_eq!(gr["conversation"]["conversation_id"], "group-new");

    let ap = plan_group_add(
        &h.session,
        &h.home,
        &h.root,
        "work",
        &json!({"target": "group-1", "target_by_id": true, "members": ["1003"]}),
    )
    .await
    .unwrap();
    let apid = ap["plan"]["plan_id"].as_str().unwrap();
    h.respond_proto(
        ADD_PARTICIPANTS_CMD,
        &wire_response(
            ADD_PARTICIPANTS_CMD,
            &[varint_field(1, 1003), varint_field(3, 0)],
        ),
    );
    let ar = execute_group_add(
        &h.session,
        &h.home,
        &h.root,
        "work",
        &json!({"plan_id": apid}),
    )
    .await
    .unwrap();
    assert_eq!(ar["status"], "added");
    assert_eq!(ar["success_participants"], json!(["1003"]));

    for (dissolve, cmd, want_status) in [
        (false, LEAVE_CONVERSATION_CMD, "left"),
        (true, DISSOLVE_CONVERSATION_CMD, "dissolved"),
    ] {
        let lp = plan_group_leave(
            &h.session,
            &h.home,
            &h.root,
            "work",
            &json!({"target": "group-1", "target_by_id": true, "dissolve": dissolve}),
        )
        .await
        .unwrap();
        let lpid = lp["plan"]["plan_id"].as_str().unwrap();
        h.respond_proto(cmd, &wire_response(cmd, &[]));
        let lr = execute_group_leave(
            &h.session,
            &h.home,
            &h.root,
            "work",
            &json!({"plan_id": lpid}),
        )
        .await
        .unwrap();
        assert_eq!(lr["status"], want_status);
    }
}

#[tokio::test]
async fn audio_text_read_index_core_info_and_ws_watch_work() {
    let h = Harness::new();
    let group = Harness::group_conv();
    merge_messages(
        &h.home,
        &h.root,
        "work",
        &group,
        &[json!({
            "message_id": "880",
            "message_type": 109,
            "sender": {"sec_uid": "MS4w_test"},
            "content": {"resource_url": {"uri": "tos-audio/1"}, "skey": "sk1"}
        })],
    )
    .unwrap();

    // Audio recognition
    h.page.push_fetch_result(
        "audio/recognition",
        Ok(FetchResponse {
            status: 200,
            ok: true,
            headers: BTreeMap::new(),
            body_text: Some(
                json!({"status_code": 0, "res_list": [{"text": "今晚八点集合"}]}).to_string(),
            ),
            body_base64: None,
        }),
    );
    let asr = audio_text(
        &h.session,
        &h.home,
        &h.root,
        "work",
        &json!({"target": "group-1", "target_by_id": true, "message": "880"}),
    )
    .await
    .unwrap();
    assert_eq!(asr["text"], "今晚八点集合");

    // Read index (2038)
    let p_entry = encode_fields(&[varint_field(1, 1001), varint_field(3, 77)]);
    let c_entry = encode_fields(&[
        string_field(1, "group-1"),
        varint_field(2, 123_456),
        bytes_field(3, p_entry),
    ]);
    h.respond_proto(
        BATCH_GET_READ_INDEX_CMD,
        &wire_response(BATCH_GET_READ_INDEX_CMD, &[bytes_field(1, c_entry)]),
    );
    let ri = read_index(
        &h.session,
        &h.home,
        &h.root,
        "work",
        &json!({"target": "group-1", "target_by_id": true}),
    )
    .await
    .unwrap();
    assert_eq!(
        ri["conversations"][0]["participants"][0]["read_index"],
        "77"
    );

    // Core info (901)
    let core = encode_fields(&[
        string_field(1, "group-1"),
        varint_field(2, 123_456),
        varint_field(3, 2),
        string_field(5, "Raid Team"),
        string_field(9, "今晚开荒"),
        varint_field(12, 99),
    ]);
    h.respond_proto(
        GET_CONVERSATION_CORE_INFO_CMD,
        &wire_response(GET_CONVERSATION_CORE_INFO_CMD, &[bytes_field(1, core)]),
    );
    let ci = core_info(
        &h.session,
        &h.home,
        &h.root,
        "work",
        &json!({"target": "group-1", "target_by_id": true}),
    )
    .await
    .unwrap();
    assert_eq!(ci["core_info"]["name"], "Raid Team");
    assert_eq!(ci["core_info"]["notice"], "今晚开荒");
    assert_eq!(ci["core_info"]["owner_uid"], "99");

    // Real-time Frontier WS watch (500 NEW_MSG_NOTIFY)
    let msg_body = encode_fields(&[
        string_field(1, "group-1"),
        varint_field(3, 99_999),
        varint_field(6, 7),
        string_field(8, r#"{"text":"realtime hello"}"#),
        varint_field(10, 1_700_000_000_000),
    ]);
    let notify = encode_fields(&[
        string_field(2, "group-1"),
        varint_field(3, 2),
        bytes_field(5, msg_body),
    ]);
    let im_push = encode_fields(&[
        varint_field(1, u64::from(NEW_MSG_NOTIFY_CMD)),
        varint_field(3, 0),
        bytes_field(6, encode_fields(&[bytes_field(NEW_MSG_NOTIFY_CMD, notify)])),
    ]);
    let frame = encode_fields(&[
        varint_field(1, 1),
        varint_field(3, 5),
        varint_field(4, 1),
        string_field(6, "pb"),
        bytes_field(8, im_push),
    ]);
    h.page
        .capture_buffer()
        .push_ws_frame(CapturedWebSocketFrame {
            request_id: "ws-1".into(),
            url: "wss://frontier-im.douyin.com/ws/v2".into(),
            opcode: 2,
            payload: frame,
            timestamp: utc_now(),
        });
    let watched = watch(
        &h.session,
        &json!({"conversation_id": "group-1", "timeout_seconds": 1.0, "limit": 1, "include_buffered": true}),
    )
    .await
    .unwrap();
    assert_eq!(watched["event_count"], 1);
    assert_eq!(watched["events"][0]["message"]["text"], "realtime hello");
}

#[test]
fn unlike_readback_ignores_other_coexisting_reaction_keys() {
    let payload = json!({
        "message": { "message_id": "9001" },
        "self_uid": "110257710863",
        "remove": true,
        "property_key": "se:[爱心]",
    });
    let messages = vec![json!({
        "message_id": "9001",
        "property_list": {
            "e:nice": { "items": [{ "uid": "110257710863", "idempotent_id": "110257710863" }] },
            "se:[赞]": { "items": [{ "uid": "110257710863", "idempotent_id": "110257710863" }] }
        }
    })];
    let recheck =
        doudou_runtime::features::chat::service::verify_like_readback(&payload, &messages);
    assert_eq!(recheck["passed"], true);
    assert_eq!(recheck["user_liked"], false);
}

#[tokio::test]
async fn plan_send_hydrates_multipage_group_participants_and_enforces_group_mentions() {
    let h = Harness::new();
    let large_group = json!({
        "conversation_id": "group-1",
        "conversation_short_id": "123456",
        "conversation_type": 2,
        "kind": "group",
        "inbox": "established",
        "display_name": "Raid Team",
        "participants": {
            "participants": [
                {"uid": "99", "nickname": "Self"},
                {"uid": "1001", "nickname": "Alice", "alias": "猫德"}
            ],
            "has_more": true,
            "cursor": "10"
        }
    });
    let direct = json!({
        "conversation_id": "0:1:99:2002",
        "conversation_short_id": "222333",
        "conversation_type": 1,
        "kind": "direct",
        "inbox": "established",
        "display_name": "Direct Buddy",
        "participants": {
            "participants": [
                {"uid": "99", "nickname": "Self"},
                {"uid": "2002", "nickname": "Direct Buddy"}
            ],
            "has_more": false,
            "cursor": "0"
        }
    });
    write_conversation_index(&h.home, &h.root, "work", &[large_group, direct]).unwrap();
    write_session_index_snapshot(
        &h.home,
        &h.root,
        "work",
        &json!({"completed_at": utc_now(), "inbox_count": 2}),
    )
    .unwrap();

    // Direct chat with --at fails with MENTION_REQUIRES_GROUP.
    let direct_err = plan_send(
        &h.session,
        &h.home,
        &h.root,
        "work",
        &json!({
            "target": "Direct Buddy",
            "text": "hi",
            "at": ["Direct Buddy"]
        }),
    )
    .await
    .unwrap_err();
    assert_eq!(direct_err.code, "MENTION_REQUIRES_GROUP");

    // Mock 2 pages of cmd 605 (`participants_by_conversation`) + user/info nickname lookup.
    let page1_member = encode_fields(&[
        varint_field(1, 1003),
        varint_field(2, 1),
        varint_field(3, 0),
        string_field(4, "熊坦"),
        string_field(5, "MS4w_1003"),
    ]);
    let page1 = encode_fields(&[
        bytes_field(1, page1_member),
        varint_field(2, 1),
        varint_field(3, 20),
    ]);
    let page2_member = encode_fields(&[
        varint_field(1, 1004),
        varint_field(2, 2),
        varint_field(3, 0),
        string_field(4, ""),
        string_field(5, "MS4w_1004"),
    ]);
    let page2 = encode_fields(&[
        bytes_field(1, page2_member),
        varint_field(2, 0),
        varint_field(3, 0),
    ]);
    h.page.push_fetch_result(
        doudou_runtime::PARTICIPANTS_ENDPOINT,
        Ok(FetchResponse {
            status: 200,
            ok: true,
            headers: BTreeMap::new(),
            body_text: None,
            body_base64: Some(STANDARD.encode(wire_response(605, &[bytes_field(1, page1)]))),
        }),
    );
    h.page.push_fetch_result(
        doudou_runtime::PARTICIPANTS_ENDPOINT,
        Ok(FetchResponse {
            status: 200,
            ok: true,
            headers: BTreeMap::new(),
            body_text: None,
            body_base64: Some(STANDARD.encode(wire_response(605, &[bytes_field(1, page2)]))),
        }),
    );
    h.page.push_fetch_result(
        "https://www.douyin.com/aweme/v1/web/im/user/info/",
        Ok(FetchResponse {
            status: 200,
            ok: true,
            headers: BTreeMap::new(),
            body_text: Some(
                json!({
                    "status_code": 0,
                    "data": [
                        {
                            "uid": "1003",
                            "sec_uid": "MS4w_1003",
                            "nickname": "Charlie",
                            "unique_id": "charlie_dy"
                        },
                        {
                            "uid": "1004",
                            "sec_uid": "MS4w_1004",
                            "nickname": "奶萨小王",
                            "unique_id": "shaman_wang"
                        }
                    ]
                })
                .to_string(),
            ),
            body_base64: None,
        }),
    );

    let planned = plan_send(
        &h.session,
        &h.home,
        &h.root,
        "work",
        &json!({
            "target": "Raid Team",
            "text": "集合啦",
            "at": ["熊坦", "奶萨小王"]
        }),
    )
    .await
    .unwrap();
    assert_eq!(planned["plan"]["payload"]["text"], "@熊坦 @奶萨小王 集合啦");
    let mentions = planned["plan"]["payload"]["mentions"].as_array().unwrap();
    assert_eq!(mentions.len(), 2);
    assert_eq!(mentions[0]["uid"], "1003");
    assert_eq!(mentions[0]["nickname"], "熊坦");
    assert_eq!(mentions[1]["uid"], "1004");
    assert_eq!(mentions[1]["nickname"], "奶萨小王");
}

#[tokio::test]
async fn mention_span_matching_protects_prefixes_duplicates_and_nested_reply_roots() {
    let h = Harness::new();
    let group = json!({
        "conversation_id": "group-1",
        "conversation_short_id": "123456",
        "conversation_type": 2,
        "kind": "group",
        "inbox": "established",
        "display_name": "Raid Team",
        "participants": {
            "participants": [
                {"uid": "99", "nickname": "Self"},
                {"uid": "1001", "nickname": "小王"},
                {"uid": "1002", "nickname": "小王总"},
                {"uid": "1003", "nickname": "Alice"},
                {"uid": "1004", "nickname": "Alice"}
            ],
            "has_more": false,
            "cursor": "0"
        }
    });

    // 1. Shorter prefix `@小王` never hijacks `@小王总` in text.
    let prefix_only = plan_send_for_conversation(
        &h.home,
        &h.root,
        "work",
        &group,
        &json!({
            "text": "@小王总 开会",
            "at": ["小王"]
        }),
    )
    .unwrap();
    assert_eq!(prefix_only["plan"]["payload"]["text"], "@小王 @小王总 开会");
    assert_eq!(
        prefix_only["plan"]["payload"]["mentions"],
        json!([{"uid": "1001", "nickname": "小王", "location": 0, "length": 4}])
    );

    // 2. Both `--at 小王,小王总` with `@小王总 @小王 开会` bind to their own exact UTF-16 spans.
    let both_prefixes = plan_send_for_conversation(
        &h.home,
        &h.root,
        "work",
        &group,
        &json!({
            "text": "@小王总 @小王 开会",
            "at": ["小王", "小王总"]
        }),
    )
    .unwrap();
    assert_eq!(
        both_prefixes["plan"]["payload"]["text"],
        "@小王总 @小王 开会"
    );
    assert_eq!(
        both_prefixes["plan"]["payload"]["mentions"],
        json!([
            {"uid": "1001", "nickname": "小王", "location": 5, "length": 4},
            {"uid": "1002", "nickname": "小王总", "location": 0, "length": 5}
        ])
    );

    // 3. Duplicate nicknames addressed by UID (`1003`, `1004`) claim distinct `@Alice` spans
    //    and skip mid-email `bob@Alice.com`.
    let dup_nicks = plan_send_for_conversation(
        &h.home,
        &h.root,
        "work",
        &group,
        &json!({
            "text": "mail bob@Alice.com @Alice @Alice go",
            "at": ["1003", "1004"]
        }),
    )
    .unwrap();
    assert_eq!(
        dup_nicks["plan"]["payload"]["text"],
        "mail bob@Alice.com @Alice @Alice go"
    );
    assert_eq!(
        dup_nicks["plan"]["payload"]["mentions"],
        json!([
            {"uid": "1003", "nickname": "Alice", "location": 19, "length": 7},
            {"uid": "1004", "nickname": "Alice", "location": 26, "length": 7}
        ])
    );

    // 4. Non-member numeric UID in a hydrated group roster fails closed with MENTION_TARGET_NOT_FOUND.
    let unknown_uid = plan_send_for_conversation(
        &h.home,
        &h.root,
        "work",
        &group,
        &json!({
            "text": "hello",
            "at": ["999999"]
        }),
    )
    .unwrap_err();
    assert_eq!(unknown_uid.code, "MENTION_TARGET_NOT_FOUND");

    // 5. Nested reply preserves `reference_info.root_message_id` and `root_message_conv_index` on wire.
    merge_messages(
        &h.home,
        &h.root,
        "work",
        &group,
        &[json!({
            "message_id": "601",
            "text": "first reply",
            "message_type": 7,
            "content": {"text": "first reply"},
            "sender": {"uid": "1001", "sec_uid": "s1001", "nickname": "小王"},
            "reference_info": {
                "referenced_message_id": "600",
                "root_message_id": "600",
                "root_message_conv_index": "42"
            }
        })],
    )
    .unwrap();
    let nested_plan = plan_send_for_conversation(
        &h.home,
        &h.root,
        "work",
        &group,
        &json!({
            "text": "second reply",
            "reply": "601"
        }),
    )
    .unwrap();
    let nested_id = nested_plan["plan"]["plan_id"].as_str().unwrap();
    h.respond_proto(
        SEND_MESSAGE_CMD,
        &wire_response(
            SEND_MESSAGE_CMD,
            &[varint_field(1, 602), varint_field(3, 0)],
        ),
    );
    let readback_nested = encode_fields(&[
        string_field(1, "group-1"),
        varint_field(3, 602),
        varint_field(6, 7),
        string_field(8, r#"{"text":"second reply"}"#),
        varint_field(10, 1_700_000_000_000),
        bytes_field(18, encode_fields(&[varint_field(1, 601)])),
    ]);
    h.page.push_fetch_result(
        doudou_runtime::reads::chat::GET_MESSAGES_ENDPOINT,
        Ok(FetchResponse {
            status: 200,
            ok: true,
            headers: BTreeMap::new(),
            body_text: None,
            body_base64: Some(
                STANDARD.encode(wire_response(301, &[bytes_field(1, readback_nested)])),
            ),
        }),
    );
    let exec_res = execute_send(
        &h.session,
        &h.home,
        &h.root,
        "work",
        &json!({"plan_id": nested_id}),
    )
    .await
    .unwrap();
    assert_eq!(exec_res["status"], "sent");
    let sent_reqs = h.requests_for(SEND_MESSAGE_CMD);
    let wire = parse_send_request(sent_reqs.last().unwrap()).unwrap();
    assert_eq!(wire["referenced_message_id"], "601");
    assert_eq!(wire["reference_info"]["root_message_id"], "600");
    assert_eq!(wire["reference_info"]["root_message_conv_index"], "42");
}

#[tokio::test]
async fn reply_to_collected_image_compacts_signed_cdn_urls_and_populates_first_level_root_index() {
    let h = Harness::new();
    let group = Harness::group_conv();
    let long_signed_url = format!(
        "https://p11-sign.douyinpic.com/tos-cn-o-00061/27f74406d0ee446787b521ca6ab66f4c~tplv-x-get:large.image?x-signature={}",
        "A".repeat(480)
    );
    merge_messages(
        &h.home,
        &h.root,
        "work",
        &group,
        &[json!({
            "message_id": "701",
            "index_in_conversation": "1672502400150000",
            "text": Value::Null,
            "message_type": 27,
            "content": {
                "aweType": 2702,
                "cover_width": 160,
                "cover_height": 120,
                "from_gallery": 1,
                "md5": "d3cec47829442633e802d642e056389c",
                "resource_url": {
                    "oid": "tos-cn-o-00061/27f74406d0ee446787b521ca6ab66f4c",
                    "skey": "cb42a90ea72511209f5f62a7e7969d234549a764693e65f2db4b9ab84d51f574",
                    "data_size": 439,
                    "md5": "d3cec47829442633e802d642e056389c",
                    "large_url_list": [long_signed_url, long_signed_url],
                    "medium_url_list": [long_signed_url],
                    "origin_url_list": [long_signed_url],
                    "thumb_url_list": [long_signed_url]
                }
            },
            "sender": {"uid": "1001", "sec_uid": "s1001", "nickname": "Alice"},
            "reference_info": Value::Null
        })],
    )
    .unwrap();

    let planned = plan_send_for_conversation(
        &h.home,
        &h.root,
        "work",
        &group,
        &json!({
            "text": "nice picture",
            "reply": "701"
        }),
    )
    .unwrap();
    let plan_id = planned["plan"]["plan_id"].as_str().unwrap();

    h.respond_proto(
        SEND_MESSAGE_CMD,
        &wire_response(
            SEND_MESSAGE_CMD,
            &[varint_field(1, 702), varint_field(3, 0)],
        ),
    );
    let readback = encode_fields(&[
        string_field(1, "group-1"),
        varint_field(3, 702),
        varint_field(6, 7),
        string_field(8, r#"{"text":"nice picture"}"#),
        varint_field(10, 1_700_000_000_000),
        bytes_field(18, encode_fields(&[varint_field(1, 701)])),
    ]);
    h.page.push_fetch_result(
        doudou_runtime::reads::chat::GET_MESSAGES_ENDPOINT,
        Ok(FetchResponse {
            status: 200,
            ok: true,
            headers: BTreeMap::new(),
            body_text: None,
            body_base64: Some(STANDARD.encode(wire_response(301, &[bytes_field(1, readback)]))),
        }),
    );

    let res = execute_send(
        &h.session,
        &h.home,
        &h.root,
        "work",
        &json!({"plan_id": plan_id}),
    )
    .await
    .unwrap();
    assert_eq!(res["status"], "sent");

    let sent_reqs = h.requests_for(SEND_MESSAGE_CMD);
    let wire = parse_send_request(sent_reqs.last().unwrap()).unwrap();
    assert_eq!(wire["referenced_message_id"], "701");
    assert_eq!(wire["reference_info"]["root_message_id"], "701");
    assert_eq!(
        wire["reference_info"]["root_message_conv_index"],
        "1672502400150000"
    );
    assert_eq!(wire["reference_info"]["hint"]["content"], "[图片]");
    let hint_raw = wire["reference_info"]["hint_raw"].as_str().unwrap();
    assert!(
        hint_raw.len() < 700,
        "compacted image reply hint must stay well below Douyin IM 1KB check_code=2 limit, got {} bytes",
        hint_raw.len()
    );
    let refmsg: Value = serde_json::from_str(
        wire["reference_info"]["hint"]["refmsg_content"]
            .as_str()
            .unwrap(),
    )
    .unwrap();
    assert_eq!(
        refmsg["resource_url"]["oid"],
        "tos-cn-o-00061/27f74406d0ee446787b521ca6ab66f4c"
    );
    assert!(refmsg["resource_url"].get("large_url_list").is_none());
}

#[tokio::test]
async fn stranger_request_send_and_reply_work_without_ticket_and_verify_via_211_and_301() {
    use doudou_protocol::{decode_fields, get_field};
    use doudou_runtime::reads::chat::STRANGER_MESSAGES_ENDPOINT;

    // Case A: Stranger text send with empty ticket fallback + cmd 1002 empty -> cmd 211 readback succeeds
    let h = Harness::new();
    let mut stranger = Harness::stranger_conv();
    stranger["last_message"] = json!({
        "message_id": "8800",
        "conversation_id": "stranger-1",
        "message_type": 7,
        "text": "求拉群",
        "content": {"text": "求拉群"},
        "sender": {"uid": "2001", "sec_uid": "sec-2001", "nickname": "New Player"},
    });

    let planned = plan_send_for_conversation(
        &h.home,
        &h.root,
        "work",
        &stranger,
        &json!({
            "text": "你好，请看群公告",
            "reply": "8800",
        }),
    )
    .expect("stranger reply plan succeeds using last_message");
    assert_eq!(planned["status"], "confirmation_required");
    assert_eq!(planned["plan"]["payload"]["mode"], "reply");
    assert_eq!(planned["plan"]["payload"]["stranger_request"], true);
    let plan_id = planned["plan"]["plan_id"].as_str().unwrap();

    // Ticket lookups (610 / 2005) return no ticket; stranger send must still proceed omitting field 7.
    h.respond_proto(
        SEND_MESSAGE_CMD,
        &wire_response(
            SEND_MESSAGE_CMD,
            &[varint_field(1, 8801), varint_field(3, 0)],
        ),
    );
    // Stranger cmd 1002 returns empty payload (real Douyin behavior for upgraded/certain strangers)
    h.page.push_fetch_result(
        STRANGER_MESSAGES_ENDPOINT,
        Ok(FetchResponse {
            status: 200,
            ok: true,
            headers: BTreeMap::new(),
            body_text: None,
            body_base64: Some(STANDARD.encode(encode_fields(&[
                varint_field(1, 1002),
                varint_field(3, 0),
                bytes_field(6, encode_fields(&[bytes_field(1001, vec![])])),
            ]))),
        }),
    );
    // Fallback cmd 211 returns the confirmed message
    let msg_8801 = encode_fields(&[
        string_field(1, "stranger-1"),
        varint_field(2, 1),
        varint_field(3, 8801),
        varint_field(6, 7),
        varint_field(7, 99),
        string_field(8, r#"{"text":"你好，请看群公告"}"#),
        varint_field(10, 1_700_000_900_000),
        bytes_field(18, encode_fields(&[varint_field(1, 8800)])),
    ]);
    let msg_info = encode_fields(&[varint_field(1, 0), bytes_field(2, msg_8801)]);
    h.respond_proto(
        GET_MESSAGE_BY_ID_CMD,
        &wire_response(GET_MESSAGE_BY_ID_CMD, &[bytes_field(1, msg_info)]),
    );

    let res = execute_send(
        &h.session,
        &h.home,
        &h.root,
        "work",
        &json!({ "plan_id": plan_id }),
    )
    .await
    .expect("stranger send verified via cmd 211");
    assert_eq!(res["status"], "sent");
    assert_eq!(res["verification"]["protocol_recheck"]["passed"], true);
    assert_eq!(
        res["verification"]["protocol_recheck"]["reference_match"],
        true
    );

    let sent_reqs = h.requests_for(SEND_MESSAGE_CMD);
    assert_eq!(sent_reqs.len(), 1);
    let outer = decode_fields(&sent_reqs[0]).unwrap();
    let wrapper =
        decode_fields(get_field(&outer, 8, Some(2)).unwrap().as_bytes().unwrap()).unwrap();
    let send_body = decode_fields(
        get_field(&wrapper, SEND_MESSAGE_CMD, Some(2))
            .unwrap()
            .as_bytes()
            .unwrap(),
    )
    .unwrap();
    assert!(
        get_field(&send_body, 7, Some(2)).is_none(),
        "stranger send without ticket must omit field 7"
    );

    // Case B: cmd 1002 empty AND cmd 211 unavailable -> falls back to cmd 301 (upgraded thread)
    let h2 = Harness::new();
    let planned2 = plan_send_for_conversation(
        &h2.home,
        &h2.root,
        "work",
        &Harness::stranger_conv(),
        &json!({ "text": "已升级到普通私聊" }),
    )
    .unwrap();
    let plan_id2 = planned2["plan"]["plan_id"].as_str().unwrap();
    h2.respond_proto(
        SEND_MESSAGE_CMD,
        &wire_response(
            SEND_MESSAGE_CMD,
            &[varint_field(1, 8802), varint_field(3, 0)],
        ),
    );
    h2.page.push_fetch_result(
        STRANGER_MESSAGES_ENDPOINT,
        Ok(FetchResponse {
            status: 200,
            ok: true,
            headers: BTreeMap::new(),
            body_text: None,
            body_base64: Some(STANDARD.encode(encode_fields(&[
                varint_field(1, 1002),
                varint_field(3, 0),
                bytes_field(6, encode_fields(&[bytes_field(1001, vec![])])),
            ]))),
        }),
    );
    let msg_8802 = encode_fields(&[
        string_field(1, "stranger-1"),
        varint_field(2, 1),
        varint_field(3, 8802),
        varint_field(6, 7),
        varint_field(7, 99),
        string_field(8, r#"{"text":"已升级到普通私聊"}"#),
        varint_field(10, 1_700_000_901_000),
    ]);
    h2.page.push_fetch_result(
        doudou_runtime::reads::chat::GET_MESSAGES_ENDPOINT,
        Ok(FetchResponse {
            status: 200,
            ok: true,
            headers: BTreeMap::new(),
            body_text: None,
            body_base64: Some(STANDARD.encode(wire_response(301, &[bytes_field(1, msg_8802)]))),
        }),
    );
    let res2 = execute_send(
        &h2.session,
        &h2.home,
        &h2.root,
        "work",
        &json!({ "plan_id": plan_id2 }),
    )
    .await
    .expect("stranger send verified via cmd 301 fallback");
    assert_eq!(res2["status"], "sent");
    assert_eq!(res2["verification"]["protocol_recheck"]["passed"], true);
}

#[tokio::test]
async fn refresh_session_index_uses_2043_in_page_populates_last_message_unread_and_dedups_upgraded_stranger()
 {
    use doudou_protocol::GET_MESSAGE_BY_INIT_CMD;
    use doudou_runtime::reads::chat::{STRANGER_CONVERSATIONS_ENDPOINT, refresh_session_index};

    // Page 0 of 2043: established direct chat (upgraded from stranger) with badge_count=10, read_badge_count=8
    let conv_direct = encode_fields(&[
        string_field(1, "0:1:99:3001"),
        varint_field(2, 30010),
        varint_field(3, 1),
        string_field(4, "ticket-direct"),
        varint_field(10, 10),
        bytes_field(
            51,
            encode_fields(&[
                string_field(1, "0:1:99:3001"),
                varint_field(5, 50),
                varint_field(16, 8),
            ]),
        ),
    ]);
    let msg_direct = encode_fields(&[
        string_field(1, "0:1:99:3001"),
        varint_field(2, 1),
        varint_field(3, 7001),
        varint_field(4, 51),
        varint_field(6, 7),
        varint_field(7, 3001),
        string_field(8, r#"{"text":"你好在吗"}"#),
        varint_field(10, 1_700_000_100_000),
    ]);
    let page0_body = encode_fields(&[
        bytes_field(
            1,
            encode_fields(&[bytes_field(1, conv_direct), bytes_field(2, msg_direct)]),
        ),
        varint_field(2, 1),     // has_more = true
        varint_field(3, 12345), // next_init_version
    ]);
    // Page 1 of 2043: group chat with badge_count=20, read_badge_count=19
    let conv_group = encode_fields(&[
        string_field(1, "90001"),
        varint_field(2, 90001),
        varint_field(3, 2),
        string_field(4, "ticket-group"),
        varint_field(10, 20),
        bytes_field(
            50,
            encode_fields(&[string_field(1, "90001"), string_field(5, "粉丝群")]),
        ),
        bytes_field(
            51,
            encode_fields(&[string_field(1, "90001"), varint_field(16, 19)]),
        ),
    ]);
    let msg_group = encode_fields(&[
        string_field(1, "90001"),
        varint_field(2, 2),
        varint_field(3, 7002),
        varint_field(4, 99),
        varint_field(6, 7),
        varint_field(7, 4001),
        string_field(8, r#"{"text":"群里开团了"}"#),
        varint_field(10, 1_700_000_200_000),
    ]);
    let page1_body = encode_fields(&[
        bytes_field(
            1,
            encode_fields(&[bytes_field(1, conv_group), bytes_field(2, msg_group)]),
        ),
        varint_field(2, 0),
    ]);

    let h_clean = Harness::new();
    {
        let session = h_clean.session.lock().await;
        session.capture_buffer().clear();
    }
    h_clean
        .page
        .push_captured_exchange(CapturedNetworkExchange {
            request_id: "warm-sync-1".into(),
            url: "https://imapi.douyin.com/v3/message/get_user_message".into(),
            method: "POST".into(),
            status: Some(200),
            request_body: Some(encode_fields(&[
                varint_field(1, 2048),
                string_field(3, "web-sdk"),
                varint_field(6, 1),
            ])),
            response_body: Some(encode_fields(&[varint_field(1, 2048), varint_field(3, 0)])),
            timestamp: utc_now(),
            mime_type: None,
            resource_type: None,
            request_headers: BTreeMap::new(),
            response_headers: BTreeMap::new(),
        });
    let wrap_2043 = |body: Vec<u8>| {
        encode_fields(&[
            varint_field(1, u64::from(GET_MESSAGE_BY_INIT_CMD)),
            varint_field(3, 0),
            bytes_field(
                6,
                encode_fields(&[bytes_field(GET_MESSAGE_BY_INIT_CMD, body)]),
            ),
        ])
    };
    h_clean.respond_proto(GET_MESSAGE_BY_INIT_CMD, &wrap_2043(page0_body));
    h_clean.respond_proto(GET_MESSAGE_BY_INIT_CMD, &wrap_2043(page1_body));

    // Stranger 1001 returns BOTH the already-upgraded 0:1:99:3001 AND an active stranger 0:1:99:5005
    let stranger_dup = encode_fields(&[
        varint_field(1, 30010),
        varint_field(2, 1),
        string_field(4, "0:1:99:3001"),
    ]);
    let stranger_active = encode_fields(&[
        varint_field(1, 50050),
        varint_field(2, 2),
        string_field(4, "0:1:99:5005"),
    ]);
    let stranger_body = encode_fields(&[
        varint_field(1, 0),
        varint_field(2, 0),
        bytes_field(4, stranger_dup),
        bytes_field(4, stranger_active),
    ]);
    h_clean.page.push_fetch_result(
        STRANGER_CONVERSATIONS_ENDPOINT,
        Ok(FetchResponse {
            status: 200,
            ok: true,
            headers: BTreeMap::new(),
            body_text: None,
            body_base64: Some(STANDARD.encode(encode_fields(&[
                varint_field(1, 1001),
                varint_field(3, 0),
                bytes_field(6, encode_fields(&[bytes_field(1000, stranger_body)])),
            ]))),
        }),
    );

    let mut session = h_clean.session.lock().await;
    let refreshed = refresh_session_index(&mut session, &h_clean.home, &h_clean.root, "work", true)
        .await
        .expect("refresh succeeds via 2043");
    let convs = refreshed["index"]["conversations"].as_array().unwrap();
    // 2 established (direct + group) + 1 non-duplicate active stranger = 3 total!
    assert_eq!(convs.len(), 3);
    let c_direct = convs
        .iter()
        .find(|c| c["conversation_id"] == "0:1:99:3001")
        .unwrap();
    assert_eq!(c_direct["inbox"], "established");
    assert_eq!(c_direct["unread_count"], 2);
    assert_eq!(c_direct["last_message"]["text"], "你好在吗");

    let c_group = convs
        .iter()
        .find(|c| c["conversation_id"] == "90001")
        .unwrap();
    assert_eq!(c_group["inbox"], "established");
    assert_eq!(c_group["unread_count"], 1);
    assert_eq!(c_group["last_message"]["text"], "群里开团了");

    let c_stranger = convs
        .iter()
        .find(|c| c["conversation_id"] == "0:1:99:5005")
        .unwrap();
    assert_eq!(c_stranger["inbox"], "request");
    assert_eq!(c_stranger["unread_count"], 2);
    assert_eq!(h_clean.page.navigations().len(), 0);
}

#[tokio::test]
async fn watch_with_context_enriches_private_and_stranger_push_senders_from_identity_cache() {
    use doudou_core::IdentityCache;
    use doudou_protocol::STRANGER_NEW_MSG_NOTIFY_CMD;
    use doudou_runtime::features::chat::watch_with_context;

    let h = Harness::new();
    let mut cache = IdentityCache::load(&h.home, &h.root, "work").unwrap();
    cache.merge(
        &json!({
            "uid": "2001",
            "sec_uid": "MS4wLjAB_peer_2001",
            "nickname": "晚安橙",
            "display_name": "晚安橙",
            "unique_id": "wanancheng",
        }),
        "test",
    );
    cache.save().unwrap();

    let msg = encode_fields(&[
        string_field(1, "0:1:2001:99"),
        varint_field(2, 1),
        varint_field(3, 99001),
        varint_field(6, 7),
        varint_field(7, 2001),
        string_field(8, r#"{"text":"有v群吗"}"#),
        varint_field(10, 1_700_001_000_000),
        string_field(14, "MS4wLjAB_peer_2001"),
    ]);
    let notify = encode_fields(&[
        string_field(1, "0:1:2001:99"),
        varint_field(2, 1),
        bytes_field(5, msg),
    ]);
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
    h.page
        .capture_buffer()
        .push_ws_frame(CapturedWebSocketFrame {
            request_id: "ws-1".into(),
            url: "wss://frontier-im.douyin.com/ws/v2".into(),
            opcode: 2,
            payload: frame_1099,
            timestamp: utc_now(),
        });

    let out = watch_with_context(
        &h.session,
        None,
        Some((&h.home, &h.root, "work")),
        &json!({ "include_buffered": true, "timeout_seconds": 1.0, "limit": 5 }),
    )
    .await
    .unwrap();
    assert_eq!(out["event_count"], 1);
    let ev = &out["events"][0];
    assert_eq!(ev["event"], "stranger_new_message");
    assert_eq!(ev["conversation_id"], "0:1:2001:99");
    assert_eq!(ev["message_id"], "99001");
    assert_eq!(ev["text"], "有v群吗");
    assert_eq!(ev["create_time_ms"], 1_700_001_000_000_i64);
    assert_eq!(ev["sender"]["uid"], "2001");
    assert_eq!(ev["sender"]["nickname"], "晚安橙");
    assert_eq!(ev["sender"]["display_name"], "晚安橙");
    assert_eq!(ev["message"]["sender"]["nickname"], "晚安橙");
}

#[tokio::test]
async fn shadow_muted_group_send_surfaces_sent_self_only_and_never_reports_passed_true() {
    use doudou_protocol::map_entry_field;

    let h = Harness::new();
    let group = Harness::group_conv();
    let planned = plan_send_for_conversation(
        &h.home,
        &h.root,
        "work",
        &group,
        &json!({ "text": "高级兑换码测试" }),
    )
    .unwrap();
    let plan_id = planned["plan"]["plan_id"].as_str().unwrap();

    // Douyin returns business_status=0, check_code=0, with status_code=7523 inside check_message JSON
    let check_msg = json!({
        "status_code": 7523,
        "raw_check_code": 1,
        "tips": "",
    })
    .to_string();
    h.respond_proto(
        SEND_MESSAGE_CMD,
        &wire_response(
            SEND_MESSAGE_CMD,
            &[
                varint_field(1, 99101),
                varint_field(3, 0),
                varint_field(5, 0),
                string_field(6, &check_msg),
            ],
        ),
    );
    // Persisted server MessageBody carries im_callback_status_code=7523, s:visible=99, visible_code=1
    let shadow_msg = encode_fields(&[
        string_field(1, "group-1"),
        varint_field(2, 2),
        varint_field(3, 99101),
        varint_field(6, 7),
        varint_field(7, 99),
        string_field(8, r#"{"text":"高级兑换码测试"}"#),
        map_entry_field(9, "im_callback_status_code", "7523"),
        map_entry_field(9, "s:visible", "99"),
        map_entry_field(9, "visible_code", "1"),
        varint_field(10, 1_700_002_000_000),
    ]);
    h.page.push_fetch_result(
        doudou_runtime::reads::chat::GET_MESSAGES_ENDPOINT,
        Ok(FetchResponse {
            status: 200,
            ok: true,
            headers: BTreeMap::new(),
            body_text: None,
            body_base64: Some(STANDARD.encode(wire_response(301, &[bytes_field(1, shadow_msg)]))),
        }),
    );

    let res = execute_send(
        &h.session,
        &h.home,
        &h.root,
        "work",
        &json!({ "plan_id": plan_id }),
    )
    .await
    .expect("shadow-muted send returns explicit warning receipt");

    assert_eq!(res["status"], "sent_self_only");
    assert_eq!(res["warning_code"], "MESSAGE_VISIBLE_TO_SELF_ONLY");
    assert_eq!(res["verification"]["passed"], false);
    assert_eq!(res["verification"]["self_only"], true);
    assert_eq!(res["verification"]["im_callback_status_code"], 7523);
    assert_eq!(res["verification"]["visible_code"], "1");
    assert_eq!(res["verification"]["s_visible"], "99");
    assert_eq!(res["verification"]["protocol_recheck"]["passed"], false);
    assert_eq!(res["verification"]["protocol_recheck"]["self_only"], true);
    assert_eq!(
        res["verification"]["protocol_recheck"]["delivery_matched"],
        true
    );
    // Plan must still finalize as Sent (single-use, never replayable).
    let stored = load_plan(&h.home, &h.root, "work", plan_id, Some("chat.send")).unwrap();
    assert_eq!(stored.status, PlanStatus::Sent);

    // Non-7523 non-zero callback status without s:visible reports sent_restricted + passed=false
    let h2 = Harness::new();
    let planned2 = plan_send_for_conversation(
        &h2.home,
        &h2.root,
        "work",
        &group,
        &json!({ "text": "受限消息测试" }),
    )
    .unwrap();
    let plan_id2 = planned2["plan"]["plan_id"].as_str().unwrap();
    h2.respond_proto(
        SEND_MESSAGE_CMD,
        &wire_response(
            SEND_MESSAGE_CMD,
            &[varint_field(1, 99102), varint_field(3, 0)],
        ),
    );
    let restricted_msg = encode_fields(&[
        string_field(1, "group-1"),
        varint_field(2, 2),
        varint_field(3, 99102),
        varint_field(6, 7),
        varint_field(7, 99),
        string_field(8, r#"{"text":"受限消息测试"}"#),
        map_entry_field(9, "im_callback_status_code", "31005"),
        varint_field(10, 1_700_002_001_000),
    ]);
    h2.page.push_fetch_result(
        doudou_runtime::reads::chat::GET_MESSAGES_ENDPOINT,
        Ok(FetchResponse {
            status: 200,
            ok: true,
            headers: BTreeMap::new(),
            body_text: None,
            body_base64: Some(
                STANDARD.encode(wire_response(301, &[bytes_field(1, restricted_msg)])),
            ),
        }),
    );
    let res2 = execute_send(
        &h2.session,
        &h2.home,
        &h2.root,
        "work",
        &json!({ "plan_id": plan_id2 }),
    )
    .await
    .expect("restricted send returns explicit warning receipt");
    assert_eq!(res2["status"], "sent_restricted");
    assert_eq!(res2["warning_code"], "MESSAGE_CALLBACK_RESTRICTED");
    assert_eq!(res2["verification"]["passed"], false);
    assert_eq!(res2["verification"]["self_only"], false);
    assert_eq!(res2["verification"]["im_callback_status_code"], 31005);
}
