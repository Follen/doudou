//! Douyin live-stream notification protocol parsers, URL builders, special-follow checks,
//! and deduplicated live/offline state transitions.
//!
//! Verified against Douyin Web production bundles and live read-only responses:
//! - Fast path 1: `wss://frontier-pc.douyin.com/ws/v2` (`fpid=32`, `service=1777` JSON push)
//! - Fast path 2: `wss://bytelink100-ws.douyin.com/bytelink/wss/v1/` (`service=8888` protobuf
//!   `WebcastDistributionStatusMessage`, `distribution_status`: `1` = started, `0` = ended)
//! - Fast path 3: `wss://frontier-im.douyin.com/ws/v2` (`fpid=9`, IM live cards
//!   `message_type` in `[21, 76, 84, 1013, 1021]`)
//! - Fallback 1: `https://live.douyin.com/webcast/distribution/check_user_live_status/`
//!   (max 50 UIDs per call, `distribution_scenes` must have identical arity to `user_ids`,
//!   active `live_status` in `[1, 2, 5, 7]`)
//! - Fallback 2: `https://www.douyin.com/webcast/web/feed/follow/` (all followed live anchors)
//! - Enrichment: `https://www.douyin.com/webcast/room/info_by_user/` (title, `web_rid`, viewer count)
//! - Special-follow & push-readiness check: `/aweme/v1/web/user/profile/other/`
//!   (`follow_status`, `special_follow_status`, `is_top`), `https://live.douyin.com/webcast/user/`
//!   (`follow_info.push_status`), and `/aweme/v1/web/user/appointment/list/`.

use std::collections::{BTreeMap, BTreeSet, HashSet};

use doudou_core::{DoudouError, Result};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use url::Url;

use crate::im_ops::{is_frontier_heartbeat_bytes, parse_frontier_frame};
use crate::protobuf::{Field, decode_fields, get_field, get_fields, text_value};
use crate::web::first_url;
use crate::write_responses::build_web_api_url;

/// Frontier PC WebSocket general notification service (`wss://frontier-pc.douyin.com/ws/v2`).
pub const FRONTIER_PC_SERVICE_GENERAL: i32 = 1777;

/// Frontier PC WebSocket watch-on-PC handoff service (`open_live_from_aweme_app`).
pub const FRONTIER_PC_SERVICE_WATCH_ON_PC: i32 = 20361;

/// Frontier PC WebSocket multicast sync service.
pub const FRONTIER_PC_SERVICE_MULTICAST: i32 = 33_554_576;

/// `ByteLink` distribution status WebSocket service (`wss://bytelink100-ws.douyin.com/bytelink/wss/v1/`).
pub const BYTELINK_SERVICE_ID: i32 = 8888;

/// Verified hard server limit for `user_ids` in one `check_user_live_status` call
/// (50 returns `status_code = 0`; 51 returns `status_code = 10011 "Request params error"`).
pub const CHECK_USER_LIVE_STATUS_MAX_BATCH: usize = 50;

/// Default `ByteLink` / `check_user_live_status` distribution scene (`aweme_follow_below`).
pub const DEFAULT_DISTRIBUTION_SCENE: u32 = 254;

/// Active `live_status` values recognized as currently live by Douyin Web (`[1, 2, 5, 7]`).
pub const LIVE_ACTIVE_STATUS_CODES: &[i64] = &[1, 2, 5, 7];

/// IM message types that carry live-room share or live-start advance notice cards.
///
/// Verified from Douyin Web IM enum:
/// - `21`: `SHARE_LIVE`
/// - `76`: `SHARE_VS_LIVE`
/// - `84`: `LIVE_ADVANCED_NOTICE_MESSAGE`
/// - `1013`: `FEED_LIVE_SHARE_INVITE_MESSAGE`
/// - `1021`: `SHARE_MT_LIVE`
pub const IM_LIVE_CARD_MESSAGE_TYPES: &[u64] = &[21, 76, 84, 1013, 1021];

/// Schema version for emitted live monitoring events.
pub const LIVE_EVENT_SCHEMA: &str = "doudou.live-event.v1";

/// Schema version for per-target follow and live-push readiness checks.
pub const LIVE_TARGET_CHECK_SCHEMA: &str = "doudou.live-target-check.v1";

/// Check whether a `check_user_live_status` `live_status` integer denotes an active broadcast.
#[must_use]
pub fn is_live_status_active(live_status: i64) -> bool {
    LIVE_ACTIVE_STATUS_CODES.contains(&live_status)
}

/// Build the direct Douyin Web live room URL from a `web_rid`.
#[must_use]
pub fn live_room_url(web_rid: Option<&str>) -> Option<String> {
    web_rid
        .map(str::trim)
        .filter(|s| !s.is_empty() && *s != "0")
        .map(|rid| format!("https://live.douyin.com/{rid}"))
}

/// Split target UIDs into verified server-safe batches of at most [`CHECK_USER_LIVE_STATUS_MAX_BATCH`].
#[must_use]
pub fn chunk_live_status_uids(uids: &[String]) -> Vec<&[String]> {
    if uids.is_empty() {
        return Vec::new();
    }
    uids.chunks(CHECK_USER_LIVE_STATUS_MAX_BATCH).collect()
}

/// Build `https://live.douyin.com/webcast/distribution/check_user_live_status/` with exact
/// 1:1 paired `distribution_scenes` arity required by Douyin's server.
///
/// # Errors
/// Returns `INVALID_PARAMS` when `uids` is empty or exceeds [`CHECK_USER_LIVE_STATUS_MAX_BATCH`].
pub fn build_check_user_live_status_url(uids: &[String], scene: u32) -> Result<String> {
    let cleaned: Vec<&str> = uids
        .iter()
        .map(|s| s.trim())
        .filter(|s| !s.is_empty())
        .collect();
    if cleaned.is_empty() {
        return Err(DoudouError::new(
            "INVALID_PARAMS",
            "check_user_live_status requires at least one user_id.",
        ));
    }
    if cleaned.len() > CHECK_USER_LIVE_STATUS_MAX_BATCH {
        return Err(DoudouError::new(
            "INVALID_PARAMS",
            format!(
                "check_user_live_status accepts at most {CHECK_USER_LIVE_STATUS_MAX_BATCH} user_ids per request (got {}).",
                cleaned.len()
            ),
        ));
    }
    let user_ids = cleaned.join(",");
    let scene_str = scene.to_string();
    let scenes = std::iter::repeat_n(scene_str.as_str(), cleaned.len())
        .collect::<Vec<_>>()
        .join(",");
    let mut url =
        Url::parse("https://live.douyin.com/webcast/distribution/check_user_live_status/")
            .expect("static webcast URL parses");
    url.query_pairs_mut()
        .append_pair("user_ids", &user_ids)
        .append_pair("aid", "6383")
        .append_pair("distribution_scenes", &scenes)
        .append_pair("channel", "channel_pc_web")
        .append_pair("device_platform", "webapp");
    Ok(url.to_string())
}

/// Build `https://www.douyin.com/aweme/v1/web/user/profile/other/` for a target `sec_uid`.
#[must_use]
pub fn build_user_profile_other_url(sec_uid: &str) -> String {
    build_web_api_url(
        "/aweme/v1/web/user/profile/other/",
        &[
            ("source", "channel_pc_web"),
            ("sec_user_id", sec_uid),
            ("personal_center_strategy", "1"),
        ],
    )
}

/// Build `https://live.douyin.com/webcast/user/` for a target numeric `uid`.
#[must_use]
pub fn build_webcast_user_url(uid: &str) -> String {
    let mut url = Url::parse("https://live.douyin.com/webcast/user/")
        .expect("static webcast user URL parses");
    url.query_pairs_mut()
        .append_pair("aid", "6383")
        .append_pair("target_uid", uid.trim())
        .append_pair("packed_level", "2")
        .append_pair("channel", "channel_pc_web")
        .append_pair("device_platform", "webapp");
    url.to_string()
}

/// Build `https://www.douyin.com/aweme/v1/web/user/appointment/list/`.
#[must_use]
pub fn build_user_appointment_list_url() -> String {
    build_web_api_url(
        "/aweme/v1/web/user/appointment/list/",
        &[("appointment_type", "100"), ("count", "-1")],
    )
}

/// Build `https://www.douyin.com/webcast/web/feed/follow/` for all currently-live followed anchors.
#[must_use]
pub fn build_webcast_feed_follow_url() -> String {
    build_web_api_url(
        "/webcast/web/feed/follow/",
        &[("scene", "aweme_pc_follow_top")],
    )
}

/// Build `https://www.douyin.com/webcast/room/info_by_user/` to enrich a live anchor's room metadata.
#[must_use]
pub fn build_webcast_room_info_by_user_url(uid: &str) -> String {
    build_web_api_url(
        "/webcast/room/info_by_user/",
        &[("user_id", uid.trim()), ("scene", "aweme_pc_category")],
    )
}

fn non_empty_id_str(val: Option<&Value>) -> Option<String> {
    match val? {
        Value::String(s) => {
            let trimmed = s.trim();
            if trimmed.is_empty() || trimmed == "0" {
                None
            } else {
                Some(trimmed.to_owned())
            }
        }
        Value::Number(n) => {
            if n.as_i64() == Some(0) || n.as_u64() == Some(0) {
                None
            } else {
                Some(n.to_string())
            }
        }
        _ => None,
    }
}

fn non_empty_text(val: Option<&Value>) -> Option<String> {
    val.and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(ToOwned::to_owned)
}

fn opt_i64(val: Option<&Value>) -> Option<i64> {
    match val? {
        Value::Number(n) => n.as_i64(),
        Value::String(s) => s.trim().parse::<i64>().ok(),
        Value::Bool(b) => Some(i64::from(*b)),
        _ => None,
    }
}

/// Parsed subset of `/aweme/v1/web/user/profile/other/` relevant to special follow and live state.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct ProfileOtherFollowInfo {
    pub uid: Option<String>,
    pub sec_uid: Option<String>,
    pub unique_id: Option<String>,
    pub nickname: Option<String>,
    pub follow_status: Option<i64>,
    pub follower_status: Option<i64>,
    pub special_follow_status: Option<i64>,
    pub is_top: Option<i64>,
    pub live_status: Option<i64>,
    pub room_id: Option<String>,
    pub web_rid: Option<String>,
    pub viewer_count: Option<i64>,
}

/// Parse `/aweme/v1/web/user/profile/other/` response JSON.
///
/// Always prefers lossless `room_id_str` over floating-point `room_id`.
pub fn parse_profile_other_follow_info(payload: &Value) -> Result<ProfileOtherFollowInfo> {
    let status_code = opt_i64(payload.get("status_code")).unwrap_or(0);
    if status_code != 0 {
        return Err(DoudouError::new(
            "LIVE_PROFILE_FAILED",
            format!("user/profile/other returned status_code={status_code}"),
        )
        .with_details(json!({
            "status_code": status_code,
            "status_msg": payload.get("status_msg").cloned().unwrap_or(Value::Null),
        })));
    }
    let Some(user) = payload.get("user").and_then(Value::as_object) else {
        return Err(DoudouError::new(
            "LIVE_PROFILE_MISSING",
            "user/profile/other response did not include a user object.",
        ));
    };
    let room_data_json: Option<Value> = user
        .get("room_data")
        .and_then(Value::as_str)
        .filter(|s| !s.trim().is_empty())
        .and_then(|raw| serde_json::from_str::<Value>(raw).ok());
    let web_rid = room_data_json.as_ref().and_then(|rd| {
        non_empty_id_str(rd.pointer("/owner/web_rid"))
            .or_else(|| non_empty_id_str(rd.get("web_rid")))
    });
    let viewer_count = room_data_json
        .as_ref()
        .and_then(|rd| opt_i64(rd.get("user_count")));
    let room_id =
        non_empty_id_str(user.get("room_id_str")).or_else(|| non_empty_id_str(user.get("room_id")));
    let unique_id =
        non_empty_text(user.get("unique_id")).or_else(|| non_empty_text(user.get("short_id")));
    Ok(ProfileOtherFollowInfo {
        uid: non_empty_id_str(user.get("uid")),
        sec_uid: non_empty_text(user.get("sec_uid")),
        unique_id,
        nickname: non_empty_text(user.get("nickname")),
        follow_status: opt_i64(user.get("follow_status")),
        follower_status: opt_i64(user.get("follower_status")),
        special_follow_status: opt_i64(user.get("special_follow_status")),
        is_top: opt_i64(user.get("is_top")),
        live_status: opt_i64(user.get("live_status")),
        room_id,
        web_rid,
        viewer_count,
    })
}

/// Parsed subset of `https://live.douyin.com/webcast/user/` relevant to live push settings.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct WebcastUserFollowInfo {
    pub uid: Option<String>,
    pub sec_uid: Option<String>,
    pub nickname: Option<String>,
    pub display_id: Option<String>,
    pub follow_status: Option<i64>,
    pub push_status: Option<i64>,
    pub remark_name: Option<String>,
    pub own_room_id: Option<String>,
    pub web_rid: Option<String>,
}

/// Parse `https://live.douyin.com/webcast/user/` response JSON.
pub fn parse_webcast_user_info(payload: &Value) -> Result<WebcastUserFollowInfo> {
    let status_code = opt_i64(payload.get("status_code")).unwrap_or(0);
    if status_code != 0 {
        return Err(DoudouError::new(
            "WEBCAST_USER_FAILED",
            format!("webcast/user returned status_code={status_code}"),
        )
        .with_details(json!({
            "status_code": status_code,
            "message": payload.pointer("/data/message").cloned().unwrap_or(Value::Null),
        })));
    }
    let Some(data) = payload.get("data").and_then(Value::as_object) else {
        return Err(DoudouError::new(
            "WEBCAST_USER_MISSING",
            "webcast/user response did not include a data object.",
        ));
    };
    let follow_info = data.get("follow_info");
    let own_room = data.get("own_room");
    let own_room_id = own_room
        .and_then(|r| r.pointer("/room_ids_str/0"))
        .and_then(|v| non_empty_id_str(Some(v)))
        .or_else(|| {
            own_room
                .and_then(|r| r.pointer("/room_ids/0"))
                .and_then(|v| non_empty_id_str(Some(v)))
        });
    Ok(WebcastUserFollowInfo {
        uid: non_empty_id_str(data.get("id_str")).or_else(|| non_empty_id_str(data.get("id"))),
        sec_uid: non_empty_text(data.get("sec_uid")),
        nickname: non_empty_text(data.get("nickname")),
        display_id: non_empty_text(data.get("display_id")),
        follow_status: follow_info.and_then(|fi| opt_i64(fi.get("follow_status"))),
        push_status: follow_info.and_then(|fi| opt_i64(fi.get("push_status"))),
        remark_name: follow_info.and_then(|fi| non_empty_text(fi.get("remark_name"))),
        own_room_id,
        web_rid: non_empty_id_str(data.get("web_rid")),
    })
}

/// Extract anchor UIDs and `sec_uid`s that have active live appointments in
/// `/aweme/v1/web/user/appointment/list/`.
#[must_use]
pub fn parse_appointment_list_owners(payload: &Value) -> BTreeSet<String> {
    let mut owners = BTreeSet::new();
    let Some(list) = payload
        .get("appointment_list")
        .or_else(|| payload.get("live_list"))
        .and_then(Value::as_array)
    else {
        return owners;
    };
    for item in list {
        for key in [
            "owner_id_str",
            "owner_id",
            "anchor_id_str",
            "anchor_id",
            "user_id_str",
            "user_id",
            "uid",
            "owner_sec_uid",
            "anchor_sec_uid",
            "sec_uid",
        ] {
            if let Some(val) = non_empty_id_str(item.get(key)) {
                owners.insert(val);
            }
        }
        if let Some(anchor) = item.get("anchor").or_else(|| item.get("owner")) {
            for key in ["id_str", "uid", "sec_uid"] {
                if let Some(val) = non_empty_id_str(anchor.get(key)) {
                    owners.insert(val);
                }
            }
        }
    }
    owners
}

/// Normalized follow, special-follow, live-push, and current-live readiness report for one target.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TargetFollowCheck {
    pub schema: String,
    pub uid: String,
    pub sec_uid: Option<String>,
    pub unique_id: Option<String>,
    pub nickname: Option<String>,
    pub follow_status: Option<i64>,
    pub follow_status_label: String,
    pub follower_status: Option<i64>,
    pub special_follow_status: Option<i64>,
    pub is_special_follow: Option<bool>,
    pub is_top: Option<bool>,
    pub live_push_status: Option<i64>,
    pub live_push_enabled: Option<bool>,
    pub appointed: bool,
    pub frontier_pc_push_likely: bool,
    pub frontier_pc_push_reason: String,
    pub currently_live: bool,
    pub room_id: Option<String>,
    pub web_rid: Option<String>,
    pub live_title: Option<String>,
    pub live_url: Option<String>,
    pub viewer_count: Option<i64>,
}

/// Human-readable label for Douyin `follow_status` integers.
#[must_use]
pub fn follow_status_label(status: Option<i64>) -> &'static str {
    match status {
        Some(0) => "not_following",
        Some(1) => "following",
        Some(2) => "mutual",
        _ => "unknown",
    }
}

/// Combine profile, webcast user, appointment, and current live snapshot data into a
/// [`TargetFollowCheck`] readiness report.
#[must_use]
pub fn build_target_follow_check(
    uid: &str,
    profile: Option<&ProfileOtherFollowInfo>,
    webcast: Option<&WebcastUserFollowInfo>,
    appointed_owners: &BTreeSet<String>,
    live_snapshot: Option<&LiveRoomSnapshot>,
) -> TargetFollowCheck {
    let sec_uid = profile
        .and_then(|p| p.sec_uid.clone())
        .or_else(|| webcast.and_then(|w| w.sec_uid.clone()))
        .or_else(|| live_snapshot.and_then(|s| s.anchor_sec_uid.clone()));
    let unique_id = profile
        .and_then(|p| p.unique_id.clone())
        .or_else(|| webcast.and_then(|w| w.display_id.clone()));
    let nickname = profile
        .and_then(|p| p.nickname.clone())
        .or_else(|| webcast.and_then(|w| w.nickname.clone()))
        .or_else(|| live_snapshot.and_then(|s| s.anchor_nickname.clone()));

    let follow_status = profile
        .and_then(|p| p.follow_status)
        .or_else(|| webcast.and_then(|w| w.follow_status))
        .or_else(|| live_snapshot.and_then(|s| s.follow_status));
    let follower_status = profile.and_then(|p| p.follower_status);
    let special_follow_status = profile.and_then(|p| p.special_follow_status);
    let is_special_follow = special_follow_status.map(|v| v > 0);
    let is_top = profile.and_then(|p| p.is_top).map(|v| v > 0);
    let live_push_status = webcast.and_then(|w| w.push_status);
    let live_push_enabled = live_push_status.map(|v| v > 0);
    let appointed = appointed_owners.contains(uid)
        || sec_uid
            .as_deref()
            .is_some_and(|sec| appointed_owners.contains(sec));

    let (frontier_pc_push_likely, frontier_pc_push_reason) = if is_special_follow == Some(true) {
        (true, "special_follow_enabled")
    } else if live_push_enabled == Some(true) {
        (true, "live_push_enabled")
    } else if appointed {
        (true, "live_appointed")
    } else if follow_status == Some(0) {
        (false, "not_following_fallback_required")
    } else if matches!(follow_status, Some(1 | 2)) {
        (false, "normal_follow_only_fallback_recommended")
    } else {
        (false, "follow_status_unknown_fallback_required")
    };

    let room_id = live_snapshot
        .and_then(|s| s.room_id.clone())
        .or_else(|| profile.and_then(|p| p.room_id.clone()))
        .or_else(|| webcast.and_then(|w| w.own_room_id.clone()));
    let web_rid = live_snapshot
        .and_then(|s| s.web_rid.clone())
        .or_else(|| profile.and_then(|p| p.web_rid.clone()))
        .or_else(|| webcast.and_then(|w| w.web_rid.clone()));
    let currently_live = live_snapshot.is_some()
        || profile.and_then(|p| p.live_status).is_some_and(|s| s > 0)
        || webcast.and_then(|w| w.own_room_id.as_ref()).is_some();
    let live_title = live_snapshot.and_then(|s| s.title.clone());
    let live_url = live_room_url(web_rid.as_deref());
    let viewer_count = live_snapshot
        .and_then(|s| s.viewer_count)
        .or_else(|| profile.and_then(|p| p.viewer_count));

    TargetFollowCheck {
        schema: LIVE_TARGET_CHECK_SCHEMA.to_owned(),
        uid: uid.to_owned(),
        sec_uid,
        unique_id,
        nickname,
        follow_status,
        follow_status_label: follow_status_label(follow_status).to_owned(),
        follower_status,
        special_follow_status,
        is_special_follow,
        is_top,
        live_push_status,
        live_push_enabled,
        appointed,
        frontier_pc_push_likely,
        frontier_pc_push_reason: frontier_pc_push_reason.to_owned(),
        currently_live,
        room_id,
        web_rid,
        live_title,
        live_url,
        viewer_count,
    }
}

/// Direction of a normalized live status signal.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum LiveSignalKind {
    Started,
    Ended,
}

/// Normalized live room snapshot returned by fallback APIs or room enrichment.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct LiveRoomSnapshot {
    pub anchor_uid: String,
    pub anchor_sec_uid: Option<String>,
    pub anchor_nickname: Option<String>,
    pub room_id: Option<String>,
    pub web_rid: Option<String>,
    pub live_url: Option<String>,
    pub title: Option<String>,
    pub live_status: Option<i64>,
    pub room_status: Option<i64>,
    pub viewer_count: Option<i64>,
    pub user_count_str: Option<String>,
    pub cover_url: Option<String>,
    pub follow_status: Option<i64>,
}

/// Single parsed signal from any fast-path WebSocket channel (`frontier_pc`, `bytelink`, `im_live_card`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LivePushSignal {
    pub source: String,
    pub kind: LiveSignalKind,
    pub anchor_uid: Option<String>,
    pub anchor_sec_uid: Option<String>,
    pub anchor_nickname: Option<String>,
    pub room_id: Option<String>,
    pub web_rid: Option<String>,
    pub title: Option<String>,
    pub text: Option<String>,
    pub image_url: Option<String>,
    pub push_type: Option<String>,
    pub raw_event_type: Option<String>,
    pub event_src: Option<String>,
    pub live_status: Option<i64>,
    pub event_time_ms: Option<i64>,
    pub open_url: Option<String>,
    pub conversation_id: Option<String>,
    pub message_id: Option<String>,
}

/// Parse `web_rid`, `room_id`, and `user_id` from a Douyin Frontier PC `open_url`.
///
/// Supports both query-parameter URLs (`?web_rid=...&room_id=...&user_id=...`) and
/// direct path URLs (`https://live.douyin.com/<web_rid>`).
#[must_use]
pub fn parse_frontier_live_open_url(
    open_url: &str,
) -> (Option<String>, Option<String>, Option<String>) {
    let trimmed = open_url.trim();
    if trimmed.is_empty() {
        return (None, None, None);
    }
    let mut web_rid: Option<String> = None;
    let mut room_id: Option<String> = None;
    let mut user_id: Option<String> = None;

    if let Ok(parsed) = Url::parse(trimmed) {
        for (k, v) in parsed.query_pairs() {
            let val = v.trim();
            if val.is_empty() || val == "0" {
                continue;
            }
            match k.as_ref() {
                "web_rid" | "webRid" => web_rid = Some(val.to_owned()),
                "room_id" | "roomId" => room_id = Some(val.to_owned()),
                "user_id" | "anchor_id" | "author_id" | "uid" => user_id = Some(val.to_owned()),
                _ => {}
            }
        }
        if web_rid.is_none()
            && parsed.host_str() == Some("live.douyin.com")
            && let Some(seg) = parsed.path_segments().and_then(|mut s| s.next())
            && !seg.is_empty()
            && seg.bytes().all(|b| b.is_ascii_digit())
        {
            web_rid = Some(seg.to_owned());
        }
    } else if let Some(idx) = trimmed.find("live.douyin.com/") {
        let rest = &trimmed[idx + "live.douyin.com/".len()..];
        let digits: String = rest.chars().take_while(char::is_ascii_digit).collect();
        if !digits.is_empty() {
            web_rid = Some(digits);
        }
    }

    (web_rid, room_id, user_id)
}

/// Decode a binary `wss://frontier-pc.douyin.com/ws/v2` WebSocket frame into a live-start signal
/// if it carries a live notification (`service == 1777`).
///
/// Non-live `1777` notifications (IM / interactive notices), non-`1777` services, and heartbeats
/// cleanly return `Ok(None)`.
pub fn parse_frontier_pc_live_push(frame_bytes: &[u8]) -> Result<Option<LivePushSignal>> {
    if is_frontier_heartbeat_bytes(frame_bytes) {
        return Ok(None);
    }
    let frame = parse_frontier_frame(frame_bytes)?;
    if frame.service != FRONTIER_PC_SERVICE_GENERAL {
        return Ok(None);
    }
    if frame.payload.is_empty() {
        return Ok(None);
    }
    let Ok(payload_json) = serde_json::from_slice::<Value>(&frame.payload) else {
        return Ok(None);
    };
    let extra: Value = payload_json
        .get("extra_str")
        .and_then(Value::as_str)
        .and_then(|raw| serde_json::from_str::<Value>(raw).ok())
        .unwrap_or(Value::Null);

    // Explicitly skip IM and interactive notices handled by Douyin Web's `C` and `x` branches.
    if extra.get("source").and_then(Value::as_str) == Some("IM")
        || extra.get("event_type").and_then(Value::as_str) == Some("notice")
    {
        return Ok(None);
    }

    let push_type = payload_json
        .pointer("/ttpush_event_extra/push_type")
        .and_then(Value::as_str)
        .or_else(|| extra.get("push_type").and_then(Value::as_str))
        .map(ToOwned::to_owned);
    let event_type = payload_json
        .pointer("/ttpush_event_extra/event_type")
        .and_then(Value::as_str)
        .or_else(|| extra.get("event_type").and_then(Value::as_str))
        .map(ToOwned::to_owned);
    let business_type = payload_json
        .get("business_type")
        .and_then(Value::as_str)
        .unwrap_or_default();
    let push_show_type = opt_i64(payload_json.get("push_show_type"));
    let open_url = non_empty_text(payload_json.get("open_url"));

    let (url_web_rid, url_room_id, url_user_id) = open_url
        .as_deref()
        .map_or((None, None, None), parse_frontier_live_open_url);

    let is_known_live_event = matches!(
        (push_type.as_deref(), event_type.as_deref()),
        (
            Some("appointment"),
            Some("live_start_appointed" | "paid_live_start_push")
        )
    ) || (business_type == "live" && push_show_type != Some(0))
        || event_type
            .as_deref()
            .is_some_and(|e| e.contains("live_start") || e.contains("live_push"))
        || (url_web_rid.is_some()
            && (url_room_id.is_some()
                || open_url
                    .as_deref()
                    .is_some_and(|u| u.contains("live.douyin.com"))));

    if !is_known_live_event {
        return Ok(None);
    }

    let room_id = url_room_id
        .or_else(|| non_empty_id_str(extra.get("room_id")))
        .or_else(|| non_empty_id_str(payload_json.get("room_id")));
    let anchor_uid = url_user_id
        .or_else(|| non_empty_id_str(extra.get("author_id")))
        .or_else(|| non_empty_id_str(extra.get("anchor_id")))
        .or_else(|| non_empty_id_str(extra.get("user_id")));
    let web_rid = url_web_rid.or_else(|| non_empty_id_str(extra.get("web_rid")));

    if anchor_uid.is_none() && room_id.is_none() && web_rid.is_none() {
        return Ok(None);
    }

    Ok(Some(LivePushSignal {
        source: "frontier_pc".to_owned(),
        kind: LiveSignalKind::Started,
        anchor_uid,
        anchor_sec_uid: non_empty_text(extra.get("sec_uid")),
        anchor_nickname: non_empty_text(extra.get("nickname")),
        room_id,
        web_rid,
        title: non_empty_text(payload_json.get("title")),
        text: non_empty_text(payload_json.get("text")),
        image_url: non_empty_text(payload_json.get("image_url")),
        push_type,
        raw_event_type: event_type,
        event_src: Some("frontier_pc_push".to_owned()),
        live_status: Some(1),
        event_time_ms: opt_i64(payload_json.get("timestamp"))
            .or_else(|| opt_i64(extra.get("timestamp"))),
        open_url,
        conversation_id: None,
        message_id: non_empty_id_str(payload_json.get("rid64"))
            .or_else(|| non_empty_id_str(payload_json.get("id"))),
    }))
}

fn decode_string_map(fields: &[Field], field_num: u32) -> BTreeMap<String, String> {
    let mut map = BTreeMap::new();
    for entry in get_fields(fields, field_num, Some(2)) {
        let Some(bytes) = entry.as_bytes() else {
            continue;
        };
        let Ok(kv) = decode_fields(bytes) else {
            continue;
        };
        let k = text_value(get_field(&kv, 1, Some(2))).unwrap_or_default();
        let v = text_value(get_field(&kv, 2, Some(2))).unwrap_or_default();
        if !k.is_empty() {
            map.insert(k, v);
        }
    }
    map
}

/// Decode a binary `wss://bytelink100-ws.douyin.com/bytelink/wss/v1/` WebSocket frame and extract
/// all `WebcastDistributionStatusMessage` entries.
///
/// Verified protobuf schema (`async/live-schema.f7ad303c.js`):
/// - Outer envelope: standard `FrontierFrame` (`service = 8888`, `payload_type = "msg"`, gzip/raw)
/// - Inner `Response`: repeated field `1` = `Message` (`1: method`, `2: payload`)
/// - `DistributionStatusMessage`:
///   - `1`: `anchor_uid` (int64)
///   - `2`: `room_id` (int64)
///   - `3`: `distribution_status` (int32: `0` = ended, `1` = started)
///   - `4`: `notify_type` (int32)
///   - `5`: `live_status` (int32)
///   - `6`: `event_time_ms` (int64)
///   - `7`: `extra` (`map<string, string>`, e.g. `event_src = subscribe_resp`)
///   - `8`: `event_type` (string)
///   - `5000`: `anchor_open_id` (string)
pub fn parse_bytelink_distribution_status(frame_bytes: &[u8]) -> Result<Vec<LivePushSignal>> {
    if is_frontier_heartbeat_bytes(frame_bytes) {
        return Ok(Vec::new());
    }
    let frame = parse_frontier_frame(frame_bytes)?;
    if frame.service != BYTELINK_SERVICE_ID
        || frame.payload_type != "msg"
        || frame.payload.is_empty()
    {
        return Ok(Vec::new());
    }
    let resp_fields = decode_fields(&frame.payload)?;
    let mut signals = Vec::new();
    for msg_field in get_fields(&resp_fields, 1, Some(2)) {
        let Some(msg_bytes) = msg_field.as_bytes() else {
            continue;
        };
        let Ok(mf) = decode_fields(msg_bytes) else {
            continue;
        };
        let method = text_value(get_field(&mf, 1, Some(2))).unwrap_or_default();
        if method != "WebcastDistributionStatusMessage" && method != "DistributionStatusMessage" {
            continue;
        }
        let Some(payload_bytes) = get_field(&mf, 2, Some(2)).and_then(Field::as_bytes) else {
            continue;
        };
        let Ok(df) = decode_fields(payload_bytes) else {
            continue;
        };
        let anchor_uid = get_field(&df, 1, Some(0))
            .and_then(Field::as_varint)
            .filter(|&v| v != 0)
            .map(|v| (v as i64).to_string());
        let room_id = get_field(&df, 2, Some(0))
            .and_then(Field::as_varint)
            .filter(|&v| v != 0)
            .map(|v| (v as i64).to_string());
        let dist_status = get_field(&df, 3, Some(0))
            .and_then(Field::as_varint)
            .map_or(0, |v| v as i32);
        let live_status = get_field(&df, 5, Some(0))
            .and_then(Field::as_varint)
            .map(|v| v as i64);
        let event_time_ms = get_field(&df, 6, Some(0))
            .and_then(Field::as_varint)
            .filter(|&v| v != 0)
            .map(|v| v as i64);
        let extra = decode_string_map(&df, 7);
        let event_type = text_value(get_field(&df, 8, Some(2))).filter(|s| !s.is_empty());

        let kind = match dist_status {
            1 => LiveSignalKind::Started,
            0 => LiveSignalKind::Ended,
            _ => continue,
        };
        if anchor_uid.is_none() && room_id.is_none() {
            continue;
        }
        signals.push(LivePushSignal {
            source: "bytelink".to_owned(),
            kind,
            anchor_uid,
            anchor_sec_uid: None,
            anchor_nickname: None,
            room_id,
            web_rid: None,
            title: None,
            text: None,
            image_url: None,
            push_type: Some("distribution_status".to_owned()),
            raw_event_type: event_type.or(Some(method)),
            event_src: extra.get("event_src").cloned(),
            live_status,
            event_time_ms,
            open_url: None,
            conversation_id: None,
            message_id: None,
        });
    }
    Ok(signals)
}

/// Extract a live-start signal from a decoded IM push notification event
/// (`parse_frontier_push_notify` output) when it carries a live share or advance notice card.
#[must_use]
pub fn parse_im_live_share_signal(im_event: &Value) -> Option<LivePushSignal> {
    let msg = im_event.get("message")?;
    let message_type = msg.get("message_type").and_then(Value::as_u64)?;
    if !IM_LIVE_CARD_MESSAGE_TYPES.contains(&message_type) {
        return None;
    }
    let content = msg.get("content")?;
    let content_obj = content.as_object()?;

    let room_id = ["room_id_str", "room_id", "roomId", "live_room_id"]
        .iter()
        .find_map(|k| non_empty_id_str(content_obj.get(*k)));
    let anchor_uid = [
        "room_owner_id",
        "room_owner_uid",
        "anchor_id",
        "owner_id",
        "uid",
        "user_id",
    ]
    .iter()
    .find_map(|k| non_empty_id_str(content_obj.get(*k)));
    let anchor_sec_uid = [
        "room_owner_sec_id",
        "room_owner_sec_uid",
        "sec_uid",
        "anchor_sec_uid",
    ]
    .iter()
    .find_map(|k| non_empty_text(content_obj.get(*k)));
    let anchor_nickname = ["room_owner_name", "anchor_name", "nickname", "owner_name"]
        .iter()
        .find_map(|k| non_empty_text(content_obj.get(*k)));
    let web_rid = ["web_rid", "webRid"]
        .iter()
        .find_map(|k| non_empty_id_str(content_obj.get(*k)));
    let title = ["room_title", "title", "push_detail", "desc"]
        .iter()
        .find_map(|k| non_empty_text(content_obj.get(*k)));
    let image_url = first_url(
        content_obj
            .get("room_cover")
            .or_else(|| content_obj.get("cover_url"))
            .or_else(|| content_obj.get("cover")),
    );

    if anchor_uid.is_none() && room_id.is_none() && web_rid.is_none() {
        return None;
    }

    let raw_event_type = match message_type {
        21 => "im_share_live",
        76 => "im_share_vs_live",
        84 => "im_live_advanced_notice",
        1013 => "im_feed_live_share_invite",
        1021 => "im_share_mt_live",
        _ => "im_live_card",
    };

    Some(LivePushSignal {
        source: "im_live_card".to_owned(),
        kind: LiveSignalKind::Started,
        anchor_uid,
        anchor_sec_uid,
        anchor_nickname,
        room_id,
        web_rid,
        title,
        text: non_empty_text(content_obj.get("push_detail")),
        image_url,
        push_type: Some("im_card".to_owned()),
        raw_event_type: Some(raw_event_type.to_owned()),
        event_src: Some(format!("im_message_type_{message_type}")),
        live_status: Some(1),
        event_time_ms: opt_i64(im_event.get("create_time_ms"))
            .or_else(|| opt_i64(msg.get("create_time_ms"))),
        open_url: live_room_url(
            ["web_rid", "webRid"]
                .iter()
                .find_map(|k| non_empty_id_str(content_obj.get(*k)))
                .as_deref(),
        ),
        conversation_id: non_empty_text(im_event.get("conversation_id")),
        message_id: non_empty_id_str(im_event.get("message_id")),
    })
}

/// Parse `/webcast/distribution/check_user_live_status/` response JSON.
///
/// Only entries with active `live_status` in `[1, 2, 5, 7]` are returned.
pub fn parse_check_user_live_status_response(payload: &Value) -> Result<Vec<LiveRoomSnapshot>> {
    let status_code = opt_i64(payload.get("status_code")).unwrap_or(0);
    if status_code != 0 {
        return Err(DoudouError::new(
            "LIVE_STATUS_CHECK_FAILED",
            format!("check_user_live_status returned status_code={status_code}"),
        )
        .with_details(json!({
            "status_code": status_code,
            "message": payload.pointer("/data/message").cloned().unwrap_or(Value::Null),
            "prompts": payload.pointer("/data/prompts").cloned().unwrap_or(Value::Null),
        })));
    }
    let Some(groups) = payload.get("data").and_then(Value::as_array) else {
        return Ok(Vec::new());
    };
    let mut rooms = Vec::new();
    let mut seen_uids = HashSet::new();
    for group in groups {
        let Some(user_live) = group.get("user_live").and_then(Value::as_array) else {
            continue;
        };
        for item in user_live {
            let live_status = opt_i64(item.get("live_status")).unwrap_or(0);
            if !is_live_status_active(live_status) {
                continue;
            }
            let Some(uid) = non_empty_id_str(item.get("user_id_str"))
                .or_else(|| non_empty_id_str(item.get("user_id")))
            else {
                continue;
            };
            if !seen_uids.insert(uid.clone()) {
                continue;
            }
            let room_id = non_empty_id_str(item.get("room_id_str"))
                .or_else(|| non_empty_id_str(item.get("room_id")));
            rooms.push(LiveRoomSnapshot {
                anchor_uid: uid,
                room_id,
                live_status: Some(live_status),
                ..Default::default()
            });
        }
    }
    Ok(rooms)
}

/// Parse `/webcast/web/feed/follow/` response JSON into active followed live rooms.
pub fn parse_webcast_feed_follow_response(payload: &Value) -> Result<Vec<LiveRoomSnapshot>> {
    let status_code = opt_i64(payload.get("status_code")).unwrap_or(0);
    if status_code != 0 {
        return Err(DoudouError::new(
            "LIVE_FEED_FOLLOW_FAILED",
            format!("webcast/web/feed/follow returned status_code={status_code}"),
        )
        .with_details(json!({
            "status_code": status_code,
            "message": payload.pointer("/data/message").cloned().unwrap_or(Value::Null),
        })));
    }
    let items = payload
        .pointer("/data/data")
        .and_then(Value::as_array)
        .or_else(|| payload.get("data").and_then(Value::as_array))
        .map_or(&[][..], Vec::as_slice);

    let mut out = Vec::new();
    let mut seen = HashSet::new();
    for item in items {
        let Some(room) = item.get("room") else {
            continue;
        };
        let owner = room.get("owner");
        let Some(anchor_uid) = non_empty_id_str(owner.and_then(|o| o.get("id_str")))
            .or_else(|| non_empty_id_str(room.get("owner_user_id_str")))
            .or_else(|| non_empty_id_str(room.get("owner_user_id")))
        else {
            continue;
        };
        if !seen.insert(anchor_uid.clone()) {
            continue;
        }
        let room_id =
            non_empty_id_str(room.get("id_str")).or_else(|| non_empty_id_str(room.get("id")));
        let web_rid = non_empty_id_str(item.get("web_rid"))
            .or_else(|| non_empty_id_str(owner.and_then(|o| o.get("web_rid"))));
        let viewer_count = opt_i64(room.pointer("/room_view_stats/display_value"))
            .or_else(|| opt_i64(room.get("user_count")));
        out.push(LiveRoomSnapshot {
            anchor_uid,
            anchor_sec_uid: non_empty_text(owner.and_then(|o| o.get("sec_uid"))),
            anchor_nickname: non_empty_text(owner.and_then(|o| o.get("nickname"))),
            room_id,
            live_url: live_room_url(web_rid.as_deref()),
            web_rid,
            title: non_empty_text(room.get("title")),
            live_status: Some(1),
            room_status: opt_i64(room.get("status")),
            viewer_count,
            user_count_str: non_empty_text(room.get("user_count_str")),
            cover_url: first_url(room.get("cover")),
            follow_status: opt_i64(owner.and_then(|o| o.pointer("/follow_info/follow_status"))),
        });
    }
    Ok(out)
}

/// Parse `/webcast/room/info_by_user/` response JSON.
///
/// Returns `Ok(None)` when the anchor is currently offline (`data: {}` or `status == 4`).
pub fn parse_room_info_by_user_response(
    payload: &Value,
    fallback_uid: &str,
) -> Result<Option<LiveRoomSnapshot>> {
    let status_code = opt_i64(payload.get("status_code")).unwrap_or(0);
    if status_code != 0 {
        return Err(DoudouError::new(
            "LIVE_ROOM_INFO_FAILED",
            format!("webcast/room/info_by_user returned status_code={status_code}"),
        )
        .with_details(json!({
            "status_code": status_code,
            "message": payload.pointer("/data/message").cloned().unwrap_or(Value::Null),
        })));
    }
    let Some(data) = payload.get("data").and_then(Value::as_object) else {
        return Ok(None);
    };
    if data.is_empty() {
        return Ok(None);
    }
    let room_id = non_empty_id_str(data.get("id_str")).or_else(|| non_empty_id_str(data.get("id")));
    let room_status = opt_i64(data.get("status"));
    // Room status 4 indicates finished/ended broadcast; empty room_id indicates offline.
    if room_id.is_none() || room_status == Some(4) {
        return Ok(None);
    }
    let owner = data.get("owner");
    let anchor_uid = non_empty_id_str(owner.and_then(|o| o.get("id_str")))
        .or_else(|| non_empty_id_str(data.get("owner_user_id_str")))
        .or_else(|| non_empty_id_str(data.get("owner_user_id")))
        .unwrap_or_else(|| fallback_uid.to_owned());
    let web_rid = non_empty_id_str(owner.and_then(|o| o.get("web_rid")))
        .or_else(|| non_empty_id_str(data.get("web_rid")));
    let viewer_count = opt_i64(
        data.get("room_view_stats")
            .and_then(|v| v.get("display_value")),
    )
    .or_else(|| opt_i64(data.get("user_count")).filter(|&v| v > 0));
    Ok(Some(LiveRoomSnapshot {
        anchor_uid,
        anchor_sec_uid: non_empty_text(owner.and_then(|o| o.get("sec_uid"))),
        anchor_nickname: non_empty_text(owner.and_then(|o| o.get("nickname"))),
        room_id,
        live_url: live_room_url(web_rid.as_deref()),
        web_rid,
        title: non_empty_text(data.get("title")),
        live_status: Some(1),
        room_status,
        viewer_count,
        user_count_str: non_empty_text(
            data.get("room_view_stats")
                .and_then(|v| v.get("display_short")),
        ),
        cover_url: first_url(data.get("cover")),
        follow_status: opt_i64(owner.and_then(|o| o.pointer("/follow_info/follow_status"))),
    }))
}

/// Serializable active live-room entry preserved across `--follow` watch RPC windows.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct KnownLiveRoom {
    pub room_id: String,
    pub web_rid: Option<String>,
    pub title: Option<String>,
    pub anchor_nickname: Option<String>,
    pub anchor_sec_uid: Option<String>,
}

/// Stateful deduplicator and live/offline transition tracker shared across fast-path WS pushes
/// and fallback HTTP polls.
#[derive(Debug, Default, Clone)]
pub struct LiveMonitorState {
    active_by_anchor: BTreeMap<String, KnownLiveRoom>,
    emitted_starts: HashSet<(String, String)>,
}

impl LiveMonitorState {
    /// Create a fresh empty monitor state.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Restore active live rooms from a previous `--follow` watch window so already-reported
    /// broadcasts are not re-emitted while live-end transitions remain tracked.
    #[must_use]
    pub fn from_known_rooms(known: BTreeMap<String, KnownLiveRoom>) -> Self {
        let mut emitted_starts = HashSet::with_capacity(known.len());
        for (uid, room) in &known {
            emitted_starts.insert((uid.clone(), room.room_id.clone()));
        }
        Self {
            active_by_anchor: known,
            emitted_starts,
        }
    }

    /// Export current active live rooms for seamless handoff to the next `--follow` window.
    #[must_use]
    pub fn known_rooms(&self) -> BTreeMap<String, KnownLiveRoom> {
        self.active_by_anchor.clone()
    }

    /// Seed an initially-live anchor as baseline state without emitting a `live_started` event.
    pub fn seed_baseline(&mut self, snapshot: &LiveRoomSnapshot) {
        let room_key = snapshot
            .room_id
            .clone()
            .or_else(|| snapshot.web_rid.clone())
            .unwrap_or_else(|| "unknown".to_owned());
        self.emitted_starts
            .insert((snapshot.anchor_uid.clone(), room_key.clone()));
        self.active_by_anchor.insert(
            snapshot.anchor_uid.clone(),
            KnownLiveRoom {
                room_id: room_key,
                web_rid: snapshot.web_rid.clone(),
                title: snapshot.title.clone(),
                anchor_nickname: snapshot.anchor_nickname.clone(),
                anchor_sec_uid: snapshot.anchor_sec_uid.clone(),
            },
        );
    }

    /// Record an observed live-start signal and return `Some(event_json)` strictly once per
    /// `(anchor_uid, room_id)`.
    #[allow(clippy::too_many_arguments)]
    pub fn observe_started(
        &mut self,
        snapshot: &LiveRoomSnapshot,
        source: &str,
        detected_at: &str,
        event_time_ms: Option<i64>,
        raw_event_type: Option<&str>,
        follow_check: Option<&TargetFollowCheck>,
    ) -> Option<Value> {
        let uid = snapshot.anchor_uid.trim();
        if uid.is_empty() {
            return None;
        }
        let room_key = snapshot
            .room_id
            .clone()
            .or_else(|| snapshot.web_rid.clone())?;

        let dedup_key = (uid.to_owned(), room_key.clone());
        let is_new = self.emitted_starts.insert(dedup_key);
        let entry = KnownLiveRoom {
            room_id: room_key.clone(),
            web_rid: snapshot.web_rid.clone(),
            title: snapshot.title.clone(),
            anchor_nickname: snapshot
                .anchor_nickname
                .clone()
                .or_else(|| follow_check.and_then(|c| c.nickname.clone())),
            anchor_sec_uid: snapshot
                .anchor_sec_uid
                .clone()
                .or_else(|| follow_check.and_then(|c| c.sec_uid.clone())),
        };
        self.active_by_anchor.insert(uid.to_owned(), entry.clone());

        if !is_new {
            return None;
        }

        let live_url = snapshot
            .live_url
            .clone()
            .or_else(|| live_room_url(snapshot.web_rid.as_deref()));

        Some(json!({
            "schema": LIVE_EVENT_SCHEMA,
            "event": "live_started",
            "source": source,
            "anchor_uid": uid,
            "anchor_sec_uid": entry.anchor_sec_uid,
            "anchor_nickname": entry.anchor_nickname,
            "room_id": snapshot.room_id.as_deref().unwrap_or(room_key.as_str()),
            "web_rid": snapshot.web_rid,
            "live_url": live_url,
            "title": snapshot.title,
            "viewer_count": snapshot.viewer_count,
            "user_count_str": snapshot.user_count_str,
            "cover_url": snapshot.cover_url,
            "live_status": snapshot.live_status,
            "detected_at": detected_at,
            "event_time_ms": event_time_ms,
            "raw_event_type": raw_event_type,
            "special_follow_status": follow_check.and_then(|c| c.special_follow_status),
            "is_special_follow": follow_check.and_then(|c| c.is_special_follow),
            "live_push_status": follow_check.and_then(|c| c.live_push_status),
            "frontier_pc_push_likely": follow_check.map(|c| c.frontier_pc_push_likely),
        }))
    }

    /// Record an observed live-end signal for an anchor. Only emits `live_ended` if the anchor
    /// was previously tracked as live (and matches `room_id` if provided).
    pub fn observe_ended(
        &mut self,
        anchor_uid: &str,
        room_id: Option<&str>,
        source: &str,
        detected_at: &str,
        event_time_ms: Option<i64>,
        raw_event_type: Option<&str>,
    ) -> Option<Value> {
        let uid = anchor_uid.trim();
        let active = self.active_by_anchor.get(uid)?;
        if let Some(ended_room) = room_id.filter(|r| !r.is_empty() && *r != "0")
            && active.room_id != ended_room
        {
            return None;
        }
        let ended = self.active_by_anchor.remove(uid)?;
        Some(json!({
            "schema": LIVE_EVENT_SCHEMA,
            "event": "live_ended",
            "source": source,
            "anchor_uid": uid,
            "anchor_sec_uid": ended.anchor_sec_uid,
            "anchor_nickname": ended.anchor_nickname,
            "room_id": ended.room_id,
            "web_rid": ended.web_rid,
            "live_url": live_room_url(ended.web_rid.as_deref()),
            "title": ended.title,
            "detected_at": detected_at,
            "event_time_ms": event_time_ms,
            "raw_event_type": raw_event_type,
        }))
    }

    /// Reconcile a complete polled snapshot of currently-live anchors within the watched universe,
    /// returning `live_ended` events for previously-live anchors that have gone offline.
    pub fn reconcile_offline(
        &mut self,
        currently_live_uids: &HashSet<String>,
        watched_scope_uids: Option<&HashSet<String>>,
        source: &str,
        detected_at: &str,
    ) -> Vec<Value> {
        let gone_uids: Vec<String> = self
            .active_by_anchor
            .keys()
            .filter(|uid| {
                !currently_live_uids.contains(*uid)
                    && watched_scope_uids.is_none_or(|scope| scope.contains(*uid))
            })
            .cloned()
            .collect();
        let mut events = Vec::new();
        for uid in gone_uids {
            if let Some(ev) = self.observe_ended(
                &uid,
                None,
                source,
                detected_at,
                None,
                Some("poll_offline_transition"),
            ) {
                events.push(ev);
            }
        }
        events
    }
}

#[cfg(test)]
mod tests {
    use crate::protobuf::{bytes_field, encode_fields, string_field, varint_field};

    use super::*;

    fn encode_frontier_frame(
        service: i32,
        method: i32,
        payload_encoding: &str,
        payload_type: &str,
        payload: &[u8],
    ) -> Vec<u8> {
        encode_fields(&[
            varint_field(1, 1),
            varint_field(2, 1),
            varint_field(3, service as u64),
            varint_field(4, method as u64),
            string_field(6, payload_encoding),
            string_field(7, payload_type),
            bytes_field(8, payload.to_vec()),
        ])
    }

    #[test]
    fn check_user_live_status_url_pairs_scenes_and_enforces_50_limit() {
        let uids: Vec<String> = (1..=3).map(|i| format!("1000{i}")).collect();
        let url = build_check_user_live_status_url(&uids, DEFAULT_DISTRIBUTION_SCENE)
            .expect("3 UIDs should build valid URL");
        assert!(url.contains("user_ids=10001%2C10002%2C10003"));
        assert!(url.contains("distribution_scenes=254%2C254%2C254"));

        let fifty: Vec<String> = (0..50).map(|i| format!("{}", 100_000 + i)).collect();
        assert!(build_check_user_live_status_url(&fifty, 254).is_ok());

        let fifty_one: Vec<String> = (0..51).map(|i| format!("{}", 100_000 + i)).collect();
        let err = build_check_user_live_status_url(&fifty_one, 254)
            .expect_err("51 UIDs must fail before hitting server 10011");
        assert_eq!(err.code, "INVALID_PARAMS");

        let chunks = chunk_live_status_uids(&fifty_one);
        assert_eq!(chunks.len(), 2);
        assert_eq!(chunks[0].len(), 50);
        assert_eq!(chunks[1].len(), 1);
    }

    #[test]
    fn parses_frontier_pc_live_start_appointed_and_paid_live_push() {
        let appointed_json = json!({
            "id": 999_991,
            "title": "主播开播了",
            "text": "齐景川正在直播《海贼王》评书版",
            "image_url": "https://p3.douyinpic.com/avatar.jpg",
            "open_url": "https://live.douyin.com/?web_rid=198547211275&room_id=7724678338115029786&user_id=77559066785",
            "push_show_type": 1,
            "business_type": "live",
            "rid64": "999991",
            "ttpush_event_extra": {
                "push_type": "appointment",
                "event_type": "live_start_appointed"
            }
        });
        let frame = encode_frontier_frame(
            FRONTIER_PC_SERVICE_GENERAL,
            1,
            "",
            "application/json",
            appointed_json.to_string().as_bytes(),
        );
        let sig = parse_frontier_pc_live_push(&frame)
            .expect("decode ok")
            .expect("should produce live signal");
        assert_eq!(sig.source, "frontier_pc");
        assert_eq!(sig.kind, LiveSignalKind::Started);
        assert_eq!(sig.anchor_uid.as_deref(), Some("77559066785"));
        assert_eq!(sig.room_id.as_deref(), Some("7724678338115029786"));
        assert_eq!(sig.web_rid.as_deref(), Some("198547211275"));
        assert_eq!(sig.raw_event_type.as_deref(), Some("live_start_appointed"));

        let paid_json = json!({
            "id": 999_992,
            "title": "付费场开播",
            "text": "点击进入直播间",
            "open_url": "https://live.douyin.com/480140594256?enter_from=push",
            "push_show_type": 1,
            "business_type": "live",
            "ttpush_event_extra": {
                "push_type": "appointment",
                "event_type": "paid_live_start_push"
            }
        });
        let paid_frame = encode_frontier_frame(
            FRONTIER_PC_SERVICE_GENERAL,
            1,
            "",
            "application/json",
            paid_json.to_string().as_bytes(),
        );
        let paid_sig = parse_frontier_pc_live_push(&paid_frame)
            .expect("decode ok")
            .expect("paid live push should parse");
        assert_eq!(paid_sig.web_rid.as_deref(), Some("480140594256"));

        // Non-live IM notice on service 1777 must be ignored.
        let im_notice = json!({
            "title": "新私信",
            "text": "hello",
            "extra_str": "{\"source\":\"IM\",\"messageType\":42}"
        });
        let im_frame = encode_frontier_frame(
            FRONTIER_PC_SERVICE_GENERAL,
            1,
            "",
            "application/json",
            im_notice.to_string().as_bytes(),
        );
        assert!(
            parse_frontier_pc_live_push(&im_frame)
                .expect("decode ok")
                .is_none()
        );
    }

    #[test]
    fn parses_bytelink_distribution_status_started_and_ended_and_skips_subscribe_ack() {
        // Real subscribe_ack frame bytes captured from wss://bytelink100-ws.douyin.com/bytelink/wss/v1/
        // (base64: CAEQARi4RSABMgJwYjoNc3Vic2NyaWJlX2Fjaw==)
        let ack_bytes: Vec<u8> = vec![
            0x08, 0x01, 0x10, 0x01, 0x18, 0xb8, 0x45, 0x20, 0x01, 0x32, 0x02, b'p', b'b', 0x3a,
            0x0d, b's', b'u', b'b', b's', b'c', b'r', b'i', b'b', b'e', b'_', b'a', b'c', b'k',
        ];
        assert_eq!(
            parse_bytelink_distribution_status(&ack_bytes).expect("ack decodes cleanly"),
            Vec::<LivePushSignal>::new()
        );

        let build_dist_frame = |dist_status: u64, live_status: u64, event_src: &str| {
            let kv = encode_fields(&[string_field(1, "event_src"), string_field(2, event_src)]);
            let dist_msg = encode_fields(&[
                varint_field(1, 7_462_613_997_373_539_387),
                varint_field(2, 7_724_685_969_072_589_631),
                varint_field(3, dist_status),
                varint_field(4, 1),
                varint_field(5, live_status),
                varint_field(6, 1_798_546_684_701),
                bytes_field(7, kv),
            ]);
            let msg_wrapper = encode_fields(&[
                string_field(1, "WebcastDistributionStatusMessage"),
                bytes_field(2, dist_msg),
            ]);
            let resp = encode_fields(&[bytes_field(1, msg_wrapper)]);
            encode_frontier_frame(BYTELINK_SERVICE_ID, 1, "pb", "msg", &resp)
        };

        let started = parse_bytelink_distribution_status(&build_dist_frame(1, 2, "live_push"))
            .expect("decode started");
        assert_eq!(started.len(), 1);
        assert_eq!(started[0].kind, LiveSignalKind::Started);
        assert_eq!(
            started[0].anchor_uid.as_deref(),
            Some("7462613997373539387")
        );
        assert_eq!(started[0].room_id.as_deref(), Some("7724685969072589631"));
        assert_eq!(started[0].live_status, Some(2));
        assert_eq!(started[0].event_src.as_deref(), Some("live_push"));

        let ended = parse_bytelink_distribution_status(&build_dist_frame(0, 4, "live_end"))
            .expect("decode ended");
        assert_eq!(ended.len(), 1);
        assert_eq!(ended[0].kind, LiveSignalKind::Ended);
        assert_eq!(ended[0].room_id.as_deref(), Some("7724685969072589631"));
    }

    #[test]
    fn parses_im_live_share_card_and_ignores_plain_text() {
        let im_ev = json!({
            "event": "new_message",
            "conversation_id": "7719388708297867833",
            "message_id": "7724680545368410161",
            "create_time_ms": 1_798_546_700_000_i64,
            "message": {
                "message_type": 21,
                "content": {
                    "room_id": "7724678338115029786",
                    "room_owner_id": "77559066785",
                    "room_owner_name": "齐景川",
                    "room_title": "评书有新番",
                    "web_rid": "198547211275",
                    "push_detail": "正在直播"
                }
            }
        });
        let sig = parse_im_live_share_signal(&im_ev).expect("should parse SHARE_LIVE");
        assert_eq!(sig.source, "im_live_card");
        assert_eq!(sig.anchor_uid.as_deref(), Some("77559066785"));
        assert_eq!(sig.room_id.as_deref(), Some("7724678338115029786"));
        assert_eq!(sig.web_rid.as_deref(), Some("198547211275"));
        assert_eq!(sig.conversation_id.as_deref(), Some("7719388708297867833"));

        let text_ev = json!({
            "event": "new_message",
            "message": { "message_type": 7, "content": { "text": "hello" } }
        });
        assert!(parse_im_live_share_signal(&text_ev).is_none());
    }

    #[test]
    fn parses_check_user_live_status_and_feed_follow_and_room_info() {
        let check_resp = json!({
            "status_code": 0,
            "data": [{
                "scene_id": 254,
                "user_live": [
                    {
                        "live_status": 1,
                        "room_id": 7_724_678_338_115_030_016_i64,
                        "room_id_str": "7724678338115029786",
                        "user_id": 77_559_066_785_i64,
                        "user_id_str": "77559066785"
                    },
                    {
                        "live_status": 0,
                        "room_id_str": "0",
                        "user_id_str": "2654688078989259"
                    }
                ]
            }]
        });
        let live = parse_check_user_live_status_response(&check_resp).expect("parse ok");
        assert_eq!(live.len(), 1);
        assert_eq!(live[0].anchor_uid, "77559066785");
        // Must preserve exact 64-bit string ID, NOT float-rounded `room_id`.
        assert_eq!(live[0].room_id.as_deref(), Some("7724678338115029786"));

        let feed_resp = json!({
            "status_code": 0,
            "data": {
                "data": [{
                    "web_rid": "198547211275",
                    "room": {
                        "id_str": "7724678338115029786",
                        "status": 0,
                        "title": "评书有新番",
                        "user_count_str": "400+",
                        "room_view_stats": { "display_value": 402 },
                        "owner": {
                            "id_str": "77559066785",
                            "sec_uid": "MS4wLjABAAAA_demo",
                            "nickname": "齐景川",
                            "follow_info": { "follow_status": 1 }
                        }
                    }
                }]
            }
        });
        let followed = parse_webcast_feed_follow_response(&feed_resp).expect("feed parse ok");
        assert_eq!(followed.len(), 1);
        assert_eq!(followed[0].web_rid.as_deref(), Some("198547211275"));
        assert_eq!(
            followed[0].live_url.as_deref(),
            Some("https://live.douyin.com/198547211275")
        );

        let offline_info = json!({ "status_code": 0, "data": {} });
        assert!(
            parse_room_info_by_user_response(&offline_info, "77559066785")
                .expect("offline ok")
                .is_none()
        );
    }

    #[test]
    fn evaluates_special_follow_and_push_readiness_matrix() {
        let normal_prof = parse_profile_other_follow_info(&json!({
            "status_code": 0,
            "user": {
                "uid": "1001",
                "sec_uid": "MS4w_1001",
                "nickname": "AnchorA",
                "follow_status": 1,
                "follower_status": 0,
                "special_follow_status": 0,
                "is_top": 0,
                "live_status": 0,
                "room_id_str": "0"
            }
        }))
        .expect("profile ok");
        let wc_off = parse_webcast_user_info(&json!({
            "status_code": 0,
            "data": {
                "id_str": "1001",
                "sec_uid": "MS4w_1001",
                "follow_info": { "follow_status": 1, "push_status": 0 }
            }
        }))
        .expect("webcast user ok");
        let no_appts = BTreeSet::new();
        let normal_check =
            build_target_follow_check("1001", Some(&normal_prof), Some(&wc_off), &no_appts, None);
        assert_eq!(normal_check.is_special_follow, Some(false));
        assert_eq!(normal_check.live_push_enabled, Some(false));
        assert!(!normal_check.frontier_pc_push_likely);
        assert_eq!(
            normal_check.frontier_pc_push_reason,
            "normal_follow_only_fallback_recommended"
        );

        let mut special_prof = normal_prof.clone();
        special_prof.special_follow_status = Some(1);
        let special_check =
            build_target_follow_check("1001", Some(&special_prof), Some(&wc_off), &no_appts, None);
        assert_eq!(special_check.is_special_follow, Some(true));
        assert!(special_check.frontier_pc_push_likely);
        assert_eq!(
            special_check.frontier_pc_push_reason,
            "special_follow_enabled"
        );
    }

    #[test]
    fn monitor_state_deduplicates_across_channels_and_tracks_restart_and_offline() {
        let mut state = LiveMonitorState::new();
        let snap1 = LiveRoomSnapshot {
            anchor_uid: "77559066785".to_owned(),
            anchor_nickname: Some("齐景川".to_owned()),
            room_id: Some("7724678338115029786".to_owned()),
            web_rid: Some("198547211275".to_owned()),
            title: Some("第一场".to_owned()),
            ..Default::default()
        };

        // 1. Fast path arrives -> emits once.
        let ev1 = state
            .observe_started(
                &snap1,
                "frontier_pc",
                "2026-12-29T12:00:00Z",
                None,
                None,
                None,
            )
            .expect("first start must emit");
        assert_eq!(ev1["event"], "live_started");
        assert_eq!(ev1["source"], "frontier_pc");

        // 2. Fallback poll sees the same room_id -> deduplicated!
        assert!(
            state
                .observe_started(
                    &snap1,
                    "poll_check_user_live_status",
                    "2026-12-29T12:00:15Z",
                    None,
                    None,
                    None
                )
                .is_none()
        );

        // 3. Offline transition -> emits live_ended once.
        let empty = HashSet::new();
        let ended = state.reconcile_offline(
            &empty,
            None,
            "poll_check_user_live_status",
            "2026-12-29T12:30:00Z",
        );
        assert_eq!(ended.len(), 1);
        assert_eq!(ended[0]["event"], "live_ended");

        // 4. New stream (new room_id) -> emits live_started again!
        let mut snap2 = snap1.clone();
        snap2.room_id = Some("7724699999999999999".to_owned());
        let ev2 = state
            .observe_started(&snap2, "bytelink", "2026-12-29T13:00:00Z", None, None, None)
            .expect("new room_id must emit");
        assert_eq!(ev2["room_id"], "7724699999999999999");
    }
}
