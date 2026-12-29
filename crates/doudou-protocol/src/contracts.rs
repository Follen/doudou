//! Versioned Douyin Web API endpoint paths and field alias contracts.

use doudou_core::{DoudouError, Result};
use serde_json::{Map, Value, json};

pub const WEB_PROTOCOL_VERSION: &str = "2026-08-02.1";

/// Versioned Web API endpoint lookup.
pub fn web_path(key: &str) -> Option<&'static str> {
    match key {
        "creator_user_info" => Some("/web/api/media/user/info/"),
        "creator_upload_auth" => Some("/web/api/media/upload/auth/v5/"),
        "creator_video_enable" => Some("/web/api/media/video/enable/"),
        "creator_video_transend" => Some("/web/api/media/video/transend/"),
        "creator_aweme_create_v2" => Some("/web/api/media/aweme/create_v2/"),
        "creator_aweme_delete" => Some("/web/api/media/aweme/delete/"),
        "creator_work_list" => Some("/janus/douyin/creator/pc/work_list"),
        "creator_mix_list" => Some("/web/api/mix/list/"),
        "creator_mix_detail" => Some("/web/api/mix/detail/"),
        "creator_mix_item_list" => Some("/web/api/mix/item/list/"),
        "creator_mix_create" => Some("/web/api/mix/create/"),
        "creator_mix_update" => Some("/web/api/mix/update/"),
        "creator_mix_item_editlist" => Some("/web/api/mix/item/editlist/"),
        "creator_mix_order_update" => Some("/web/api/mix/order/update/"),
        "creator_mix_destroy" => Some("/web/api/mix/destroy/"),
        "creator_csrf_token_probe" => Some("/web/api/media/anchor/search"),
        "creator_game_search" => Some("/webcast/gamecp/mount_page/search"),
        "creator_game_list" => Some("/webcast/gamecp/mount_page/game_list"),
        "creator_poi_search" => Some("/aweme/v1/poi/search/"),
        "creator_comment_select" => {
            Some("/web/api/third_party/aweme/api/comment/read/aweme/v1/web/comment/list/select/")
        }
        "creator_comment_reply" => {
            Some("/web/api/third_party/aweme/api/comment/read/aweme/v1/web/comment/list/reply/")
        }
        "creator_comment_publish" => Some("/aweme/janus/creator/comment/aweme/v1/comment/publish/"),
        "creator_comment_digg" => Some("/aweme/janus/creator/comment/aweme/v1/web/comment/digg/"),
        "creator_comment_multi_delete" => {
            Some("/aweme/janus/creator/comment/aweme/v1/web/comment/multi_delete/")
        }
        "creator_item_info" => Some("/web/api/media/item/info/"),
        "creator_hashtag_sug" => Some("/aweme/v1/search/challengesug/"),
        "video_list" => Some("/aweme/v1/web/aweme/post/"),
        "video_detail" => Some("/aweme/v1/web/aweme/detail/"),
        "video_digg" => Some("/aweme/v1/web/commit/item/digg"),
        "video_collect" => Some("/aweme/v1/web/aweme/collect/"),
        "comment_root" => Some("/aweme/v1/web/comment/list/"),
        "comment_reply" => Some("/aweme/v1/web/comment/list/reply/"),
        "comment_publish" => Some("/aweme/v1/web/comment/publish"),
        "comment_upload_auth" => Some("/aweme/v1/web/comment/upload/auth/"),
        "comment_digg" => Some("/aweme/v1/web/comment/digg"),
        "comment_delete" => Some("/aweme/v1/web/comment/delete"),
        "im_upload_config" => Some("/aweme/v1/web/im/upload/config/v2"),
        "im_audio_recognition" => Some("/aweme/v1/web/im/message/audio/recognition/"),
        "user_info" => Some("/aweme/v1/web/im/user/info/"),
        "user_profile_other" => Some("/aweme/v1/web/user/profile/other/"),
        "user_profile_self" => Some("/aweme/v1/web/user/profile/self/"),
        "user_following_list" => Some("/aweme/v1/web/user/following/list/"),
        "user_appointment_list" => Some("/aweme/v1/web/user/appointment/list/"),
        "webcast_feed_follow" => Some("/webcast/web/feed/follow/"),
        "webcast_room_info_by_user" => Some("/webcast/room/info_by_user/"),
        "webcast_check_user_live_status" => Some("/webcast/distribution/check_user_live_status/"),
        "webcast_user" => Some("/webcast/user/"),
        _ => None,
    }
}

/// Field aliases registered in the versioned Web protocol contract.
pub fn field_aliases(key: &str) -> &'static [&'static str] {
    match key {
        "status_code" => &["status_code", "statusCode"],
        "video_items" => &["aweme_list", "awemeList"],
        "video_cursor" => &["max_cursor", "maxCursor"],
        "has_more" => &["has_more", "hasMore"],
        "video_detail" => &["aweme_detail", "awemeDetail"],
        "comments" => &["comments"],
        "comment_cursor" => &["cursor"],
        "embedded_replies" => &["reply_comment", "reply_comments"],
        _ => &[],
    }
}

/// Extract the first present aliased field from a JSON object payload.
pub fn contract_value<'a>(payload: &'a Map<String, Value>, key: &str) -> Option<&'a Value> {
    for alias in field_aliases(key) {
        if let Some(val) = payload.get(*alias) {
            return Some(val);
        }
    }
    None
}

/// Extract a list field under the versioned contract, failing with `PROTOCOL_SCHEMA_DRIFTED` on type drift.
pub fn contract_list<'a>(
    payload: &'a Map<String, Value>,
    key: &str,
    operation: &str,
) -> Result<&'a [Value]> {
    match contract_value(payload, key) {
        Some(Value::Null) => Ok(&[]),
        Some(Value::Array(items)) => Ok(items.as_slice()),
        other => {
            let actual_type = match other {
                None => "missing",
                Some(Value::Bool(_)) => "bool",
                Some(Value::Number(_)) => "number",
                Some(Value::String(_)) => "str",
                Some(Value::Object(_)) => "dict",
                Some(Value::Array(_) | Value::Null) => unreachable!(),
            };
            let mut keys: Vec<&String> = payload.keys().collect();
            keys.sort();
            Err(DoudouError::new(
                "PROTOCOL_SCHEMA_DRIFTED",
                "A versioned protocol response no longer matches the expected field contract.",
            )
            .with_details(json!({
                "contract_version": WEB_PROTOCOL_VERSION,
                "operation": operation,
                "field": key,
                "aliases": field_aliases(key),
                "response_keys": keys,
                "actual_type": actual_type,
            })))
        }
    }
}
