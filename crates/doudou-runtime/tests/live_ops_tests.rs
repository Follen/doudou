use std::collections::BTreeMap;
use std::path::PathBuf;
use std::sync::Arc;

use doudou_cdp::{
    CapturedWebSocketFrame, CdpPageOps as _, FakeBrowserSession, FakeCdpPage, FetchResponse,
};
use doudou_core::{profile_paths, utc_now};
use doudou_protocol::{
    BYTELINK_SERVICE_ID, FRONTIER_PC_SERVICE_GENERAL, NEW_MSG_NOTIFY_CMD, bytes_field,
    encode_fields, string_field, varint_field,
};
use doudou_runtime::features::live;
use doudou_storage::create_profile;
use serde_json::{Value, json};
use tempfile::TempDir;
use tokio::sync::Mutex as AsyncMutex;
use url::Url;

struct LiveHarness {
    _dir: TempDir,
    home: PathBuf,
    root: PathBuf,
    session: Arc<AsyncMutex<doudou_cdp::ChromeSession>>,
    page: Arc<FakeCdpPage>,
}

impl LiveHarness {
    fn new() -> Self {
        let dir = TempDir::new().unwrap();
        let home = dir.path().join("home");
        let root = dir.path().join("data");
        create_profile(&home, &root, "work", None).unwrap();
        let fake = FakeBrowserSession::authenticated(profile_paths(&home, &root, "work").unwrap());
        let page = Arc::clone(fake.fake_page());
        page.set_url("https://www.douyin.com/jingxuan");
        Self {
            _dir: dir,
            home,
            root,
            session: Arc::new(AsyncMutex::new(fake.into_chrome_session())),
            page,
        }
    }
}

fn json_ok(body: &Value) -> FetchResponse {
    let mut headers = BTreeMap::new();
    headers.insert("content-type".to_owned(), "application/json".to_owned());
    FetchResponse {
        status: 200,
        ok: true,
        headers,
        body_text: Some(body.to_string()),
        body_base64: None,
    }
}

fn encode_frontier(
    service: i32,
    method: i32,
    payload_encoding: &str,
    payload_type: &str,
    payload: Vec<u8>,
) -> Vec<u8> {
    encode_fields(&[
        varint_field(1, 1),
        varint_field(2, 1),
        varint_field(3, service as u64),
        varint_field(4, method as u64),
        string_field(6, payload_encoding),
        string_field(7, payload_type),
        bytes_field(8, payload),
    ])
}

fn encode_bytelink_distribution_frame(
    anchor_uid: u64,
    room_id: u64,
    distribution_status: u64,
    event_src: &str,
) -> Vec<u8> {
    let kv = encode_fields(&[string_field(1, "event_src"), string_field(2, event_src)]);
    let dist_msg = encode_fields(&[
        varint_field(1, anchor_uid),
        varint_field(2, room_id),
        varint_field(3, distribution_status),
        varint_field(4, 1),
        varint_field(5, if distribution_status == 1 { 2 } else { 4 }),
        varint_field(6, 1_798_546_700_000),
        bytes_field(7, kv),
    ]);
    let wrapper = encode_fields(&[
        string_field(1, "WebcastDistributionStatusMessage"),
        bytes_field(2, dist_msg),
    ]);
    let resp = encode_fields(&[bytes_field(1, wrapper)]);
    encode_frontier(BYTELINK_SERVICE_ID, 1, "pb", "msg", resp)
}

fn encode_im_share_live_frame(
    conv_id: &str,
    msg_id: u64,
    anchor_uid: &str,
    room_id: &str,
    web_rid: &str,
) -> Vec<u8> {
    let content = json!({
        "room_id": room_id,
        "room_owner_id": anchor_uid,
        "room_owner_name": "AnchorIM",
        "room_title": "IM Live Title",
        "web_rid": web_rid,
        "push_detail": "正在直播"
    })
    .to_string();
    let msg = encode_fields(&[
        string_field(1, conv_id),
        varint_field(2, 2),
        varint_field(3, msg_id),
        varint_field(6, 21), // SHARE_LIVE
        varint_field(7, 1_798_546_700_000),
        string_field(8, &content),
        varint_field(10, 9999),
    ]);
    let notify = encode_fields(&[bytes_field(5, msg)]);
    let im_push = encode_fields(&[
        varint_field(1, u64::from(NEW_MSG_NOTIFY_CMD)),
        varint_field(3, 0),
        bytes_field(6, encode_fields(&[bytes_field(NEW_MSG_NOTIFY_CMD, notify)])),
    ]);
    encode_frontier(5, 1, "pb", "", im_push)
}

#[tokio::test]
async fn live_status_checks_special_follow_push_readiness_and_enriches_live_targets() {
    let h = LiveHarness::new();
    h.page.push_fetch_result(
        "/aweme/v1/web/user/appointment/list/",
        Ok(json_ok(&json!({
            "status_code": 0,
            "appointment_list": [{ "owner_id_str": "1003" }]
        }))),
    );
    for (uid, sec, follow, push, special, is_top, live_status) in [
        ("1001", "MS4w_1001", 1, 0, 1, 1, 1),
        ("1002", "MS4w_1002", 1, 1, 0, 0, 0),
        ("1003", "MS4w_1003", 1, 0, 0, 0, 0),
        ("1004", "MS4w_1004", 0, 0, 0, 0, 0),
    ] {
        h.page.push_fetch_result(
            format!("target_uid={uid}"),
            Ok(json_ok(&json!({
                "status_code": 0,
                "data": {
                    "id_str": uid,
                    "sec_uid": sec,
                    "nickname": format!("Anchor_{uid}"),
                    "follow_info": { "follow_status": follow, "push_status": push }
                }
            }))),
        );
        h.page.push_fetch_result(
            format!("sec_user_id={sec}"),
            Ok(json_ok(&json!({
                "status_code": 0,
                "user": {
                    "uid": uid,
                    "sec_uid": sec,
                    "nickname": format!("Anchor_{uid}"),
                    "follow_status": follow,
                    "follower_status": 0,
                    "special_follow_status": special,
                    "is_top": is_top,
                    "live_status": live_status,
                    "room_id_str": if live_status == 1 { "7724678338115029786" } else { "0" }
                }
            }))),
        );
    }
    h.page.push_fetch_result(
        "/webcast/distribution/check_user_live_status/",
        Ok(json_ok(&json!({
            "status_code": 0,
            "data": [{
                "scene_id": 254,
                "user_live": [{
                    "live_status": 1,
                    "room_id_str": "7724678338115029786",
                    "user_id_str": "1001"
                }]
            }]
        }))),
    );
    h.page.push_fetch_result(
        "/webcast/room/info_by_user/",
        Ok(json_ok(&json!({
            "status_code": 0,
            "data": {
                "id_str": "7724678338115029786",
                "status": 2,
                "title": "特别关注直播间标题",
                "room_view_stats": { "display_value": 1280, "display_short": "1280" },
                "owner": {
                    "id_str": "1001",
                    "sec_uid": "MS4w_1001",
                    "nickname": "Anchor_1001",
                    "web_rid": "198547211275"
                }
            }
        }))),
    );

    let res = live::status(
        &h.session,
        &h.home,
        &h.root,
        "work",
        &json!({ "uids": ["1001", "1002", "1003", "1004"] }),
    )
    .await
    .unwrap();

    assert_eq!(res["scope"], "targets");
    assert_eq!(res["target_count"], 4);
    assert_eq!(res["live_count"], 1);
    assert_eq!(res["special_follow_count"], 1);
    assert_eq!(res["live_push_enabled_count"], 1);
    assert_eq!(res["frontier_pc_push_ready_count"], 3);

    let targets = res["targets"].as_array().unwrap();
    assert_eq!(targets[0]["is_special_follow"], true);
    assert_eq!(targets[0]["is_top"], true);
    assert_eq!(
        targets[0]["frontier_pc_push_reason"],
        "special_follow_enabled"
    );
    assert_eq!(targets[0]["currently_live"], true);
    assert_eq!(targets[0]["web_rid"], "198547211275");
    assert_eq!(
        targets[0]["live_url"],
        "https://live.douyin.com/198547211275"
    );
    assert_eq!(targets[0]["live_title"], "特别关注直播间标题");

    assert_eq!(targets[1]["frontier_pc_push_reason"], "live_push_enabled");
    assert_eq!(targets[2]["frontier_pc_push_reason"], "live_appointed");
    assert_eq!(targets[3]["frontier_pc_push_likely"], false);
    assert_eq!(
        targets[3]["frontier_pc_push_reason"],
        "not_following_fallback_required"
    );
}

#[tokio::test]
async fn live_status_chunks_more_than_50_uids_with_paired_distribution_scenes() {
    let h = LiveHarness::new();
    h.page.push_fetch_result(
        "/aweme/v1/web/user/appointment/list/",
        Ok(json_ok(
            &json!({ "status_code": 0, "appointment_list": [] }),
        )),
    );
    let uids: Vec<String> = (1..=52).map(|i| format!("{}", 200_000 + i)).collect();
    for uid in &uids {
        h.page.push_fetch_result(
            format!("target_uid={uid}"),
            Ok(json_ok(&json!({ "status_code": 0, "data": {} }))),
        );
    }
    // 52 UIDs -> 2 chunked requests (50 + 2)
    for _ in 0..2 {
        h.page.push_fetch_result(
            "/webcast/distribution/check_user_live_status/",
            Ok(json_ok(&json!({
                "status_code": 0,
                "data": [{ "scene_id": 254, "user_live": [] }]
            }))),
        );
    }

    let res = live::status(
        &h.session,
        &h.home,
        &h.root,
        "work",
        &json!({ "uids": uids }),
    )
    .await
    .unwrap();

    assert_eq!(res["target_count"], 52);
    assert_eq!(res["live_count"], 0);

    let batches: Vec<(usize, usize)> = h
        .page
        .fetches()
        .into_iter()
        .filter(|req| {
            req.url
                .contains("/webcast/distribution/check_user_live_status/")
        })
        .map(|req| {
            let parsed = Url::parse(&req.url).unwrap();
            let uids_cnt = parsed
                .query_pairs()
                .find(|(k, _)| k == "user_ids")
                .map_or(0, |(_, v)| v.split(',').count());
            let scenes_cnt = parsed
                .query_pairs()
                .find(|(k, _)| k == "distribution_scenes")
                .map_or(0, |(_, v)| v.split(',').count());
            (uids_cnt, scenes_cnt)
        })
        .collect();
    assert_eq!(batches, vec![(50, 50), (2, 2)]);
}

#[tokio::test]
async fn live_watch_deduplicates_fast_ws_and_fallback_and_rejects_stale_im_card() {
    let h = LiveHarness::new();
    h.page.push_fetch_result(
        "/aweme/v1/web/user/appointment/list/",
        Ok(json_ok(
            &json!({ "status_code": 0, "appointment_list": [] }),
        )),
    );
    for (uid, special) in [("77559066785", 1), ("888888", 0), ("999999", 0)] {
        let sec = format!("MS4w_{uid}");
        h.page.push_fetch_result(
            format!("target_uid={uid}"),
            Ok(json_ok(&json!({
                "status_code": 0,
                "data": {
                    "id_str": uid,
                    "sec_uid": sec,
                    "nickname": format!("Anchor_{uid}"),
                    "follow_info": { "follow_status": 1, "push_status": 0 }
                }
            }))),
        );
        h.page.push_fetch_result(
            format!("sec_user_id={sec}"),
            Ok(json_ok(&json!({
                "status_code": 0,
                "user": {
                    "uid": uid,
                    "sec_uid": sec,
                    "nickname": format!("Anchor_{uid}"),
                    "follow_status": 1,
                    "special_follow_status": special,
                    "is_top": 0,
                    "live_status": 0,
                    "room_id_str": "0"
                }
            }))),
        );
    }

    // 1st check_user_live_status (initial preflight): all offline.
    h.page.push_fetch_result(
        "/webcast/distribution/check_user_live_status/",
        Ok(json_ok(&json!({
            "status_code": 0,
            "data": [{ "scene_id": 254, "user_live": [] }]
        }))),
    );
    // 2nd+ check_user_live_status (fallback polls): BOTH 77559066785 (already seen via frontier_pc)
    // and 888888 (missed by WS) are live!
    for _ in 0..8 {
        h.page.push_fetch_result(
            "/webcast/distribution/check_user_live_status/",
            Ok(json_ok(&json!({
                "status_code": 0,
                "data": [{
                    "scene_id": 254,
                    "user_live": [
                        {
                            "live_status": 1,
                            "room_id_str": "7724678338115029786",
                            "user_id_str": "77559066785"
                        },
                        {
                            "live_status": 2,
                            "room_id_str": "7724699999999999999",
                            "user_id_str": "888888"
                        }
                    ]
                }]
            }))),
        );
    }

    // Enrich responses by target UID
    h.page.push_fetch_result(
        "user_id=77559066785",
        Ok(json_ok(&json!({
            "status_code": 0,
            "data": {
                "id_str": "7724678338115029786",
                "status": 2,
                "title": "评书开播了",
                "room_view_stats": { "display_value": 512 },
                "owner": {
                    "id_str": "77559066785",
                    "sec_uid": "MS4w_77559066785",
                    "nickname": "Anchor_77559066785",
                    "web_rid": "198547211275"
                }
            }
        }))),
    );
    h.page.push_fetch_result(
        "user_id=888888",
        Ok(json_ok(&json!({
            "status_code": 0,
            "data": {
                "id_str": "7724699999999999999",
                "status": 2,
                "title": "兜底捕获开播",
                "room_view_stats": { "display_value": 256 },
                "owner": {
                    "id_str": "888888",
                    "sec_uid": "MS4w_888888",
                    "nickname": "Anchor_888888",
                    "web_rid": "555555555555"
                }
            }
        }))),
    );
    // Stale IM card anchor 999999 is offline!
    h.page.push_fetch_result(
        "user_id=999999",
        Ok(json_ok(&json!({ "status_code": 0, "data": {} }))),
    );

    // Push 1: Frontier PC fast push for 77559066785
    let fpc_payload = json!({
        "id": 123,
        "title": "主播开播",
        "text": "Anchor_77559066785 开播了",
        "open_url": "https://live.douyin.com/?web_rid=198547211275&room_id=7724678338115029786&user_id=77559066785",
        "push_show_type": 1,
        "business_type": "live",
        "ttpush_event_extra": {
            "push_type": "appointment",
            "event_type": "live_start_appointed"
        }
    });
    h.page.capture_buffer().record_ws_created(
        "ws-fpc",
        "wss://frontier-pc.douyin.com/ws/v2?fpid=32&aid=6383&conn_tag=aweme_pc_web",
    );
    h.page
        .capture_buffer()
        .push_ws_frame(CapturedWebSocketFrame {
            request_id: "ws-fpc".into(),
            url: "wss://frontier-pc.douyin.com/ws/v2".into(),
            opcode: 2,
            payload: encode_frontier(
                FRONTIER_PC_SERVICE_GENERAL,
                1,
                "",
                "application/json",
                fpc_payload.to_string().into_bytes(),
            ),
            timestamp: utc_now(),
        });

    // Push 2: Stale IM live card for 999999 (must be rejected because info_by_user returns offline!)
    h.page
        .capture_buffer()
        .push_ws_frame(CapturedWebSocketFrame {
            request_id: "ws-im".into(),
            url: "wss://frontier-im.douyin.com/ws/v2".into(),
            opcode: 2,
            payload: encode_im_share_live_frame(
                "grp-1",
                5001,
                "999999",
                "7700000000000000000",
                "111",
            ),
            timestamp: utc_now(),
        });

    let watched = live::watch_with_context(
        &h.session,
        None,
        Some((&h.home, &h.root, "work")),
        &json!({
            "uids": ["77559066785", "888888", "999999"],
            "timeout_seconds": 0.35,
            "poll_interval_seconds": 0.08,
            "include_buffered": true,
            "eager": false,
            "limit": 10
        }),
    )
    .await
    .unwrap();

    assert_eq!(watched["channels"]["frontier_pc_connected"], true);
    let events = watched["events"].as_array().unwrap();
    // Expect EXACTLY 2 events: 77559066785 via frontier_pc (NOT duplicated by fallback poll!)
    // and 888888 via poll_check_user_live_status. 999999 stale IM card rejected!
    assert_eq!(events.len(), 2, "events={events:?}");
    assert_eq!(events[0]["anchor_uid"], "77559066785");
    assert_eq!(events[0]["source"], "frontier_pc");
    assert_eq!(events[0]["is_special_follow"], true);
    assert_eq!(events[1]["anchor_uid"], "888888");
    assert_eq!(events[1]["source"], "poll_check_user_live_status");
    assert_eq!(events[1]["web_rid"], "555555555555");

    // Push 3: ByteLink live_ended for 77559066785 on the next follow window using `known_live_rooms`!
    h.page
        .capture_buffer()
        .push_ws_frame(CapturedWebSocketFrame {
            request_id: "ws-bl".into(),
            url: "wss://bytelink100-ws.douyin.com/bytelink/wss/v1/".into(),
            opcode: 2,
            payload: encode_bytelink_distribution_frame(
                77_559_066_785,
                7_724_678_338_115_029_786,
                0,
                "live_end",
            ),
            timestamp: utc_now(),
        });
    let next_cursor = watched["next_cursor"].as_u64().unwrap();
    let window2 = live::watch_with_context(
        &h.session,
        None,
        Some((&h.home, &h.root, "work")),
        &json!({
            "uids": ["77559066785", "888888", "999999"],
            "timeout_seconds": 0.2,
            "poll_interval_seconds": 10.0,
            "since_cursor": next_cursor,
            "skip_follow_check": true,
            "resolved_targets": watched["target_checks"],
            "known_live_rooms": watched["known_live_rooms"],
            "eager": true,
            "limit": 5
        }),
    )
    .await
    .unwrap();
    let evs2 = window2["events"].as_array().unwrap();
    assert_eq!(evs2.len(), 1, "window2 events={evs2:?}");
    assert_eq!(evs2[0]["event"], "live_ended");
    assert_eq!(evs2[0]["source"], "bytelink");
    assert_eq!(evs2[0]["anchor_uid"], "77559066785");
}
