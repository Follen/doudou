//! Douyin IM Protobuf, Web API contracts, response classifiers, and AES-GCM media verification.

pub mod contracts;
pub mod creator;
pub use creator::*;
pub mod im;
pub mod im_ops;
pub mod live;
pub mod media;
pub mod protobuf;
pub mod responses;
pub mod web;
pub mod write_responses;

pub use contracts::{WEB_PROTOCOL_VERSION, contract_list, contract_value, field_aliases, web_path};
pub use im::{
    DEFAULT_LIKE_PROPERTY_KEY, GET_MESSAGE_BY_INIT_CMD, INIT_V2_CMD, ImResponse, InitPageMeta,
    MentionSpan, SEND_MESSAGE_CMD, SET_PROPERTY_CMD, SendImageMessageParams, SendImagePayload,
    SendMessageReference, SendTextMessageParams, SendVideoMessageParams, SendVideoPayload,
    SetPropertyParams, build_command_request, build_command_request_with_body_field,
    build_init_v2_request, build_message_by_init_request, build_reference_hint,
    build_send_image_message_request, build_send_text_message_request,
    build_send_text_message_with_mentions_request, build_send_video_message_request,
    build_set_property_request, compute_conversation_unread_count, extract_messages,
    find_conversation_tickets, find_conversations, find_conversations_with_self_uid,
    find_init_messages_by_conversation, im_message_increases_unread, im_message_recency_key,
    is_im_message_visible, map_entry_field, messages_request, normalize_message,
    normalize_message_any, normalize_system_event, parse_init_v2_meta, parse_map_entries,
    parse_message_by_init_meta, parse_participants_page, parse_property_list, parse_reference_info,
    parse_referenced_message_info, parse_send_request, parse_send_response,
    parse_set_property_response, parse_stranger_conversations, parse_stranger_messages,
    participants_request, property_has_user, response_body, stranger_body_field,
    stranger_conversations_request, stranger_messages_request, stranger_request,
    stranger_response_body, structured_field, with_envelope_inbox_type,
};
pub use im_ops::{
    ADD_PARTICIPANTS_CMD, AudioRecognitionParams, BATCH_GET_READ_INDEX_CMD,
    BATCH_MARK_CONVERSATION_READ_CMD, CREATE_CONVERSATION_V2_CMD, ConversationRef,
    CreateConversationParams, DELETE_CONVERSATION_CMD, DELETE_MESSAGE_CMD,
    DELETE_STRANGER_CONVERSATION_CMD, DELETE_STRANGER_MESSAGE_CMD, DISSOLVE_CONVERSATION_CMD,
    FrontierFrame, GET_CONVERSATION_CORE_INFO_CMD, GET_CONVERSATION_INFO_LIST_V2_CMD,
    GET_MESSAGE_BY_ID_CMD, GET_READ_INDEX_V3_CMD, GET_TICKET_CMD, IM_FRONTIER_DATA_METHOD_ID,
    IM_FRONTIER_SERVICE_ID, LEAVE_CONVERSATION_CMD, MARK_ALL_STRANGER_READ_CMD,
    MARK_CONVERSATION_READ_CMD, MARK_STRANGER_READ_CMD, MarkConversationReadParams,
    NEW_MSG_NOTIFY_CMD, NEW_P2P_MSG_NOTIFY_CMD, RECALL_MESSAGE_CMD, SET_CONVERSATION_SETTING_CMD,
    STRANGER_NEW_MSG_NOTIFY_CMD, SetConversationSettingParams, build_add_participants_request,
    build_audio_recognition_request_json, build_batch_get_read_index_request,
    build_batch_mark_conversation_read_request, build_create_conversation_request,
    build_delete_conversation_request, build_delete_message_request,
    build_delete_stranger_conversation_request, build_delete_stranger_message_request,
    build_dissolve_conversation_request, build_get_conversation_core_info_request,
    build_get_conversation_info_list_v2_request, build_get_message_by_id_request,
    build_get_read_index_v3_request, build_get_ticket_request, build_leave_conversation_request,
    build_mark_all_stranger_read_request, build_mark_conversation_read_request,
    build_mark_stranger_read_request, build_recall_message_request,
    build_set_conversation_setting_request, decompress_lz4_block, decompress_lz4_frame,
    im_endpoint, is_frontier_heartbeat_bytes, parse_add_participants_response,
    parse_audio_recognition_response, parse_batch_get_read_index_response,
    parse_conversation_core_info_response, parse_create_conversation_response,
    parse_frontier_frame, parse_frontier_push_notify, parse_get_conversation_info_list_v2_response,
    parse_get_message_by_id_response, parse_get_read_index_v3_response, parse_get_ticket_response,
    parse_im_ack_response, parse_recall_message_response, parse_set_conversation_setting_response,
};
pub use live::{
    BYTELINK_SERVICE_ID, CHECK_USER_LIVE_STATUS_MAX_BATCH, DEFAULT_DISTRIBUTION_SCENE,
    FRONTIER_PC_SERVICE_GENERAL, FRONTIER_PC_SERVICE_MULTICAST, FRONTIER_PC_SERVICE_WATCH_ON_PC,
    IM_LIVE_CARD_MESSAGE_TYPES, KnownLiveRoom, LIVE_ACTIVE_STATUS_CODES, LIVE_EVENT_SCHEMA,
    LIVE_TARGET_CHECK_SCHEMA, LiveMonitorState, LivePushSignal, LiveRoomSnapshot, LiveSignalKind,
    ProfileOtherFollowInfo, TargetFollowCheck, WebcastUserFollowInfo,
    build_check_user_live_status_url, build_target_follow_check, build_user_appointment_list_url,
    build_user_profile_other_url, build_webcast_feed_follow_url,
    build_webcast_room_info_by_user_url, build_webcast_user_url, chunk_live_status_uids,
    follow_status_label, is_live_status_active, live_room_url, parse_appointment_list_owners,
    parse_bytelink_distribution_status, parse_check_user_live_status_response,
    parse_frontier_live_open_url, parse_frontier_pc_live_push, parse_im_live_share_signal,
    parse_profile_other_follow_info, parse_room_info_by_user_response,
    parse_webcast_feed_follow_response, parse_webcast_user_info,
};
pub use media::{
    MAX_MEDIA_DOWNLOAD_BYTES, decrypt_image, detect_image, download_message_images, exact_md5,
    fetch_bounded_media_bytes, first_image_url, is_allowed_douyin_media_url, match_image_md5,
    process_downloaded_image,
};
pub use protobuf::{
    Field, FieldValue, bytes_field, decode_fields, encode_fields, encode_signed_varint,
    encode_varint, get_field, get_fields, read_varint, replace_field, string_field, text_value,
    varint_field,
};
pub use responses::{FetchResponse, ResponseCodes, parse_json_response, response_metadata};
pub use web::{
    first_url, identities_in, identity_from, normalize_comment, normalize_video,
    normalize_video_detail, parse_render_data, resolve_comment_parents,
};
pub use write_responses::{
    CommentImageAttachment, PageWriteResponseContext, WEB_COMMON_QUERY, build_comment_delete_form,
    build_comment_digg_form, build_comment_publish_form, build_comment_publish_form_with_image,
    build_video_collect_form, build_video_digg_form, build_web_api_url, parse_page_write_response,
    parse_page_write_response_with_context, parse_secsdk_csrf_token, request_fields,
    response_comment, validate_comment_request, validate_comment_request_with_parent,
};

#[cfg(test)]
mod tests {
    use aes_gcm::aead::{Aead as _, KeyInit as _};
    use aes_gcm::{Aes256Gcm, Nonce};
    use md5::{Digest as _, Md5};
    use serde_json::json;
    use tempfile::TempDir;

    use super::*;

    #[test]
    fn protobuf_round_trip_and_stranger_envelope_mapping() {
        let init = encode_fields(&[
            varint_field(1, 200),
            varint_field(2, 1),
            string_field(3, "token"),
        ]);
        let req = stranger_request(
            &init,
            1001,
            &stranger_conversations_request(0, 50, true),
            Some(42),
        )
        .unwrap();
        let outer = decode_fields(&req).unwrap();
        assert_eq!(
            get_field(&outer, 1, Some(0)).unwrap().as_varint(),
            Some(1001)
        );
        assert_eq!(get_field(&outer, 2, Some(0)).unwrap().as_varint(), Some(42));
        let wrapper =
            decode_fields(get_field(&outer, 8, Some(2)).unwrap().as_bytes().unwrap()).unwrap();
        assert!(get_field(&wrapper, 1000, Some(2)).is_some());
    }

    #[test]
    fn im_send_request_and_response_round_trip() {
        let body = encode_fields(&[
            string_field(1, "0:1:10:20"),
            varint_field(2, 1),
            varint_field(3, 999),
            string_field(4, r#"{"text":"晚上好"}"#),
            varint_field(6, 7),
            string_field(8, "client-uuid-1"),
        ]);
        let envelope = encode_fields(&[
            varint_field(1, 100),
            bytes_field(8, encode_fields(&[bytes_field(100, body)])),
        ]);
        let parsed = parse_send_request(&envelope).unwrap();
        assert_eq!(parsed["conversation_id"], "0:1:10:20");
        assert_eq!(parsed["content"]["text"], "晚上好");
        assert_eq!(parsed["client_message_id"], "client-uuid-1");

        let resp_body = encode_fields(&[
            varint_field(1, 7_711_059_380_192_314_917),
            varint_field(3, 0),
            string_field(4, "client-uuid-1"),
        ]);
        let resp_env = encode_fields(&[
            varint_field(3, 0),
            string_field(4, "OK"),
            bytes_field(6, encode_fields(&[bytes_field(100, resp_body)])),
        ]);
        let parsed_resp = parse_send_response(&resp_env).unwrap();
        assert_eq!(parsed_resp["protobuf_status"], 0);
        assert_eq!(parsed_resp["business_status"], 0);
        assert_eq!(parsed_resp["server_message_id"], "7711059380192314917");
    }

    #[test]
    fn response_classifier_separates_rate_limit_kick_and_schema_drift() {
        let codes = ResponseCodes {
            empty: "EMPTY",
            invalid: "INVALID",
            failed: "FAILED",
        };
        let r429 = FetchResponse {
            http_status: 429,
            content_type: "application/json".to_owned(),
            retry_after: Some("5".to_owned()),
            text: "{}".to_owned(),
        };
        assert_eq!(
            parse_json_response(&r429, codes, true, false, "test")
                .unwrap_err()
                .code,
            "RATE_LIMITED"
        );

        let kick = FetchResponse {
            http_status: 200,
            content_type: "application/json".to_owned(),
            retry_after: None,
            text: r#"{"data":{"decision":"KICK"}}"#.to_owned(),
        };
        assert_eq!(
            parse_json_response(&kick, codes, true, false, "test")
                .unwrap_err()
                .code,
            "VERIFICATION_REQUIRED"
        );

        let payload = serde_json::from_str::<serde_json::Map<String, serde_json::Value>>(
            r#"{"status_code":0,"aweme_list":"wrong"}"#,
        )
        .unwrap();
        assert_eq!(
            contract_list(&payload, "video_items", "videos.collect")
                .unwrap_err()
                .code,
            "PROTOCOL_SCHEMA_DRIFTED"
        );
    }

    #[test]
    fn aes_gcm_image_decryption_and_md5_verification_pass_and_fail_closed() {
        let key = [0x42u8; 32];
        let nonce_bytes = [0x11u8; 12];
        let mut png = b"\x89PNG\r\n\x1a\n".to_vec();
        png.extend_from_slice(b"fake-png-body");
        let cipher = Aes256Gcm::new_from_slice(&key).unwrap();
        let ciphertext = cipher
            .encrypt(Nonce::from_slice(&nonce_bytes), png.as_ref())
            .unwrap();
        let mut envelope = nonce_bytes.to_vec();
        envelope.extend_from_slice(&ciphertext);

        let clear_md5 = hex::encode(Md5::digest(&png));
        let enc_md5 = hex::encode(Md5::digest(&envelope));
        let dir = TempDir::new().unwrap();
        let msg = json!({
            "message_id": "m100",
            "message_type": 27,
            "content": {
                "md5": clear_md5,
                "resource_url": {
                    "skey": hex::encode(key),
                    "md5": enc_md5,
                    "data_size": png.len(),
                    "origin_url_list": ["https://example.invalid/img.bin"]
                }
            }
        });
        let saved = process_downloaded_image(
            &msg,
            &envelope,
            "https://example.invalid/img.bin",
            dir.path(),
        )
        .unwrap();
        assert_eq!(saved["status"], "downloaded");
        assert_eq!(saved["format"], "png");
        assert_eq!(saved["resource_md5_scope"], "encrypted");

        let bad_msg = json!({
            "message_id": "m101",
            "message_type": 27,
            "content": {
                "md5": "00000000000000000000000000000000",
                "resource_url": {
                    "skey": hex::encode(key),
                    "origin_url_list": ["https://example.invalid/img.bin"]
                }
            }
        });
        assert_eq!(
            process_downloaded_image(
                &bad_msg,
                &envelope,
                "https://example.invalid/img.bin",
                dir.path()
            )
            .unwrap_err()
            .code,
            "MEDIA_MD5_MISMATCH"
        );
    }

    #[test]
    fn identities_in_extracts_search_sug_rich_identity() {
        let payload = json!({
            "status_code": 0,
            "sug_list": [
                {
                    "content": "Rurutia.wow",
                    "extra_info": {
                        "rich_sug_sec_uid": "MS4wLjABAAAA_test_sec_uid",
                        "rich_sug_user_id": "123456789",
                        "rich_sug_nickname": "Rurutia",
                        "rich_sug_short_id": "Rurutia.wow"
                    }
                }
            ]
        });
        let found = identities_in(&payload);
        assert_eq!(found.len(), 1);
        assert_eq!(found[0]["unique_id"], "Rurutia.wow");
        assert_eq!(found[0]["sec_uid"], "MS4wLjABAAAA_test_sec_uid");
        assert_eq!(found[0]["uid"], "123456789");
        assert_eq!(found[0]["nickname"], "Rurutia");
    }

    #[test]
    fn normalize_video_detail_extracts_camel_and_snake_case_hashtags() {
        let ssr = json!({
            "awemeId": "7001",
            "itemTitle": "SSR Video",
            "textExtra": [
                { "hashtagName": "rust" },
                { "hashtagName": "" },
                { "hashtagName": "douyin" }
            ]
        });
        assert_eq!(
            normalize_video_detail(&ssr)["hashtags"],
            json!(["rust", "douyin"])
        );

        let api = json!({
            "aweme_id": "7002",
            "desc": "API Video",
            "text_extra": [
                { "hashtag_name": "vlog" },
                { "hashtag_name": "" },
                { "hashtag_name": "cli" }
            ]
        });
        assert_eq!(
            normalize_video_detail(&api)["hashtags"],
            json!(["vlog", "cli"])
        );
    }
}
